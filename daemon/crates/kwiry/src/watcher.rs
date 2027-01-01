use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use notify::event::{AccessKind, AccessMode};
use notify::{Event, EventKind, RecursiveMode, Watcher};
use tokio::sync::{RwLock, mpsc, oneshot, watch};
use tokio::time::{Instant, MissedTickBehavior};

use kwiry_core::{Config, DaemonState, DaemonStatus, Paths, ReconcileScope, load_config_for_paths};

use crate::runtime::ManagerHandle;
use crate::server::{VaultStatusNotes, status_from_manifest};

const DEBOUNCE: Duration = Duration::from_millis(300);
const MAX_DEBOUNCE: Duration = Duration::from_secs(2);
const SAFETY_RECONCILE: Duration = Duration::from_secs(60);
/// Distinct pending watcher paths before escalating to one full pass.
const MAX_PENDING_PATHS: usize = 4_096;

/// Even epochs are closed. An event received during a reload invalidates its
/// ticket, so an older read can never reopen the gate over a newer notification.
#[derive(Default)]
pub(crate) struct ConfigGate(AtomicU64);
impl ConfigGate {
    pub(crate) fn open(&self) -> bool {
        self.ticket() & 1 == 1
    }
    fn ticket(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn invalidations(&self) -> u64 {
        self.ticket() >> 1
    }
    fn invalidate(&self) {
        self.0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                Some((n | 1).wrapping_add(1))
            })
            .unwrap();
    }
    pub(crate) fn validated(&self, ticket: u64) {
        let _ = self
            .0
            .compare_exchange(ticket, ticket | 1, Ordering::AcqRel, Ordering::Acquire);
    }
}

fn config_may_have_changed(event: &notify::Result<Event>, path: &Path) -> bool {
    matches!(
        classify_event(event, &[], path),
        EventEffect::ConfigChanged | EventEffect::Rescan(_)
    )
}

#[cfg(test)]
pub(crate) type ArmingHook =
    Box<dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send>;

#[cfg(test)]
pub(crate) static BEFORE_ARMING: std::sync::Mutex<Option<ArmingHook>> = std::sync::Mutex::new(None);

pub(crate) struct WatcherHandle {
    shutdown: watch::Sender<bool>,
    armed: Option<oneshot::Receiver<bool>>,
    task: tokio::task::JoinHandle<()>,
}

impl WatcherHandle {
    /// Waits for the first attempt to watch the config file and every
    /// configured folder. Returns whether any initial watch failed.
    pub(crate) async fn wait_armed(&mut self) -> bool {
        let failed = match self.armed.as_mut() {
            Some(armed) => armed.await.unwrap_or(true),
            None => false,
        };
        self.armed = None;
        failed
    }

    pub(crate) async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        let _ = self.task.await;
    }
}

struct WatcherContext {
    live_gate: Option<Arc<ConfigGate>>,
    #[cfg(test)]
    safety_ticks: Option<mpsc::Receiver<()>>,
    #[cfg(test)]
    before_reconcile: Option<Box<dyn FnMut() + Send>>,
    initial_check: Option<(bool, bool)>, // config watch armed, bootstrap config still current
    armed: Option<oneshot::Sender<bool>>,
    paths: Paths,
    config: Config,
    manager: ManagerHandle,
    status: Arc<RwLock<DaemonStatus>>,
}

/// Why a batch must escalate to one full authoritative pass instead of a
/// path-scoped one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RescanCause {
    ChannelOverflow,
    BackendRescan,
    WatcherError,
    WatchRootFailed,
    PathCapacity,
    ConfigChanged,
    FailedPass,
}

/// One event's contribution to the pending batch.
#[derive(Debug, PartialEq, Eq)]
enum EventEffect {
    ConfigChanged,
    Rescan(RescanCause),
    Touched(Vec<(String, String)>),
    TouchedRooms(Vec<(kwiry_core::ResourceKey, String)>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WatchRoot {
    vault_id: String,
    resource: Option<kwiry_core::ResourceKey>,
    root: PathBuf,
}

/// Bounded accumulator of watcher evidence between passes. The rescan
/// latch is one-way for a batch: once any signal is untrustworthy, the
/// whole batch escalates to a full pass and path accumulation stops.
#[derive(Debug, Default)]
struct PendingPaths {
    touched: BTreeSet<(String, String)>,
    touched_rooms: BTreeSet<(kwiry_core::ResourceKey, String)>,
    rescan: Option<RescanCause>,
}

impl PendingPaths {
    fn note_rescan(&mut self, cause: RescanCause) {
        if self.rescan.is_none() {
            self.rescan = Some(cause);
        }
        self.touched.clear();
        self.touched_rooms.clear();
    }

    fn insert(&mut self, key: (String, String)) {
        if self.rescan.is_some() {
            return;
        }
        self.touched.insert(key);
        if self.touched.len() + self.touched_rooms.len() > MAX_PENDING_PATHS {
            self.note_rescan(RescanCause::PathCapacity);
        }
    }

    fn insert_room(&mut self, key: (kwiry_core::ResourceKey, String)) {
        if self.rescan.is_some() {
            return;
        }
        self.touched_rooms.insert(key);
        if self.touched.len() + self.touched_rooms.len() > MAX_PENDING_PATHS {
            self.note_rescan(RescanCause::PathCapacity);
        }
    }

    fn is_empty(&self) -> bool {
        self.touched.is_empty() && self.touched_rooms.is_empty() && self.rescan.is_none()
    }

    fn take_scope(&mut self) -> ReconcileScope {
        if self.rescan.take().is_some() {
            self.touched.clear();
            self.touched_rooms.clear();
            ReconcileScope::Full
        } else if !self.touched_rooms.is_empty() {
            debug_assert!(self.touched.is_empty(), "one host profile per watcher");
            ReconcileScope::RoomPaths(std::mem::take(&mut self.touched_rooms))
        } else {
            ReconcileScope::Paths(std::mem::take(&mut self.touched))
        }
    }

    /// Requeues the batch a failed pass consumed so retry happens at the
    /// next debounce window rather than the next safety tick.
    fn merge_back(&mut self, scope: ReconcileScope) {
        match scope {
            ReconcileScope::Full => self.note_rescan(RescanCause::FailedPass),
            ReconcileScope::RoomPaths(paths) => {
                for path in paths {
                    self.insert_room(path);
                }
            }
            ReconcileScope::Paths(paths) => {
                for path in paths {
                    self.insert(path);
                }
            }
        }
    }
}

/// Maps one raw watcher delivery onto the pending batch. Any signal that
/// cannot be classified trustworthily escalates; nothing is silently
/// dropped in the unsafe direction.
fn classify_event(
    event: &notify::Result<Event>,
    roots: &[WatchRoot],
    config_path: &Path,
) -> EventEffect {
    let event = match event {
        Ok(event) => event,
        Err(_) => return EventEffect::Rescan(RescanCause::WatcherError),
    };
    if event.need_rescan() {
        return EventEffect::Rescan(RescanCause::BackendRescan);
    }
    if is_read_only_access(&event.kind) {
        // Opening, reading, or closing without writing cannot change bytes.
        // Treating them as changes made reconciliation's own source reads
        // re-dirty the corpus, so freshness never settled to current.
        return EventEffect::Touched(Vec::new());
    }
    if event
        .paths
        .iter()
        .any(|path| path == config_path || is_projected_config_swap(path, config_path))
    {
        return EventEffect::ConfigChanged;
    }
    let mut touched = Vec::new();
    let mut touched_rooms = Vec::new();
    for path in &event.paths {
        // A path may fall under several nested registered roots; each
        // registered vault enumerates independently, so record all.
        for root in roots {
            let Ok(relative) = path.strip_prefix(&root.root) else {
                continue;
            };
            match normalize_relative(relative) {
                Some(relative) => match &root.resource {
                    Some(resource) => touched_rooms.push((resource.clone(), relative)),
                    None => touched.push((root.vault_id.clone(), relative)),
                },
                // Byte-identical to walk.rs normalization: a component
                // that is not valid UTF-8 cannot be matched to a source
                // key, so the batch must escalate.
                None => return EventEffect::Rescan(RescanCause::WatcherError),
            }
        }
    }
    if touched_rooms.is_empty() {
        EventEffect::Touched(touched)
    } else {
        EventEffect::TouchedRooms(touched_rooms)
    }
}

/// A projected-volume config directory (for example a Kubernetes ConfigMap)
/// publishes a new revision by atomically replacing its `..data` symlink; no
/// event names the config file itself. Only that exact sibling counts, not the
/// timestamped revision directories created beside it.
fn is_projected_config_swap(path: &Path, config_path: &Path) -> bool {
    config_path
        .parent()
        .is_some_and(|dir| path == dir.join("..data"))
}

/// Access notifications that cannot have changed file contents.
///
/// inotify reports every `IN_OPEN` as `Open(Any)`, and truncation or writes
/// after an open arrive as their own modify or close-after-write events. Read,
/// execute, and close-without-write are likewise inert. An explicit
/// `Open(Write)` or `Open(Other)` from another backend, a close-after-write
/// (some backends report the completed write only that way), a close of
/// unknown mode, or any unclassified access still counts as a possible change.
fn is_read_only_access(kind: &EventKind) -> bool {
    match kind {
        EventKind::Access(AccessKind::Read) => true,
        EventKind::Access(AccessKind::Open(mode)) => {
            matches!(
                mode,
                AccessMode::Any | AccessMode::Read | AccessMode::Execute
            )
        }
        EventKind::Access(AccessKind::Close(mode)) => {
            matches!(mode, AccessMode::Read | AccessMode::Execute)
        }
        _ => false,
    }
}

/// Must match `walk.rs` exactly: forward-slash join of UTF-8 components.
fn normalize_relative(relative: &Path) -> Option<String> {
    let components: Option<Vec<_>> = relative
        .components()
        .map(|component| component.as_os_str().to_str())
        .collect();
    Some(components?.join("/"))
}

fn watch_roots(config: &Config) -> Vec<WatchRoot> {
    config
        .vaults
        .iter()
        .map(|vault| WatchRoot {
            vault_id: vault.id.clone(),
            resource: config.resource_key(vault),
            root: vault.path.clone(),
        })
        .collect()
}

fn deliver_event(
    events: mpsc::Sender<notify::Result<Event>>,
    overflow: Arc<AtomicBool>,
    gate: Option<Arc<ConfigGate>>,
    config_path: PathBuf,
) -> impl FnMut(notify::Result<Event>) {
    move |event| {
        // Read-only access cannot change bytes, and `classify_event` would
        // discard it anyway. Drop it before the bounded queue: a full pass
        // opens every file it reads (notify subscribes to `IN_OPEN` with no
        // opt-out), and while the pass runs nothing drains the queue, so those
        // self-inflicted opens overflowed it, closed the gate and scheduled
        // the next full pass, forever. Rescan-flagged events still escalate.
        if let Ok(inner) = &event
            && !inner.need_rescan()
            && is_read_only_access(&inner.kind)
        {
            return;
        }
        if let Some(gate) = &gate
            && config_may_have_changed(&event, &config_path)
        {
            gate.invalidate();
        }
        if events.try_send(event).is_err() {
            if let Some(gate) = &gate {
                gate.invalidate();
            }
            overflow.store(true, Ordering::Release);
        }
    }
}

fn watch_config_parent(watcher: &mut impl Watcher, config_path: &Path) -> bool {
    watcher
        .watch(
            config_path.parent().unwrap_or(Path::new(".")),
            RecursiveMode::NonRecursive,
        )
        .is_ok()
}

fn arm_config_watch(
    watcher: &mut impl Watcher,
    gate: &ConfigGate,
    paths: &Paths,
    boot: &Config,
) -> (bool, bool) {
    let armed = watch_config_parent(watcher, &paths.config);
    let ticket = gate.ticket();
    let unchanged = load_config_for_paths(paths).is_ok_and(|now| now == *boot);
    if armed && unchanged {
        gate.validated(ticket);
    }
    (armed, unchanged)
}

pub(crate) fn spawn_watcher(
    paths: Paths,
    initial_config: Config,
    manager: ManagerHandle,
    status: Arc<RwLock<DaemonStatus>>,
    live_gate: Option<Arc<ConfigGate>>,
) -> Result<WatcherHandle> {
    spawn_native_watcher(
        paths,
        initial_config,
        manager,
        status,
        live_gate,
        #[cfg(test)]
        None,
    )
}

/// Like [`spawn_watcher`], with native delivery, but safety ticks are driven by
/// the test instead of the 60 s interval.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn spawn_native_watcher_with_test_ticks(
    paths: Paths,
    config: Config,
    manager: ManagerHandle,
    status: Arc<RwLock<DaemonStatus>>,
    gate: Arc<ConfigGate>,
) -> (WatcherHandle, mpsc::Sender<()>) {
    let (ticks, safety_ticks) = mpsc::channel(1);
    let handle = spawn_native_watcher(
        paths,
        config,
        manager,
        status,
        Some(gate),
        Some(safety_ticks),
    )
    .unwrap();
    (handle, ticks)
}

fn spawn_native_watcher(
    paths: Paths,
    initial_config: Config,
    manager: ManagerHandle,
    status: Arc<RwLock<DaemonStatus>>,
    live_gate: Option<Arc<ConfigGate>>,
    #[cfg(test)] safety_ticks: Option<mpsc::Receiver<()>>,
) -> Result<WatcherHandle> {
    let (events, receiver) = mpsc::channel(1_024);
    let overflow = Arc::new(AtomicBool::new(false));
    let mut watcher = notify::recommended_watcher(deliver_event(
        events,
        overflow.clone(),
        live_gate.clone(),
        paths.config.clone(),
    ))
    .context("failed to create filesystem watcher")?;
    let initial_check = live_gate
        .as_ref()
        .map(|gate| arm_config_watch(&mut watcher, gate, &paths, &initial_config));
    let (shutdown, shutdown_receiver) = watch::channel(false);
    let (armed_tx, armed_rx) = oneshot::channel();
    let task = tokio::spawn(run_watcher(
        watcher,
        receiver,
        overflow,
        shutdown_receiver,
        WatcherContext {
            live_gate,
            #[cfg(test)]
            safety_ticks,
            #[cfg(test)]
            before_reconcile: None,
            initial_check,
            armed: Some(armed_tx),
            paths,
            config: initial_config,
            manager,
            status,
        },
    ));
    Ok(WatcherHandle {
        shutdown,
        armed: Some(armed_rx),
        task,
    })
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn spawn_watcher_with_test_ticks(
    paths: Paths,
    config: Config,
    manager: ManagerHandle,
    status: Arc<RwLock<DaemonStatus>>,
    gate: Arc<ConfigGate>,
) -> (WatcherHandle, mpsc::Sender<()>) {
    // Install real watches, but deliver neither config nor room notifications.
    let mut watcher = notify::recommended_watcher(|_| {}).unwrap();
    let initial_check = arm_config_watch(&mut watcher, &gate, &paths, &config);
    let (_events, receiver) = mpsc::channel(1);
    let (ticks, safety_ticks) = mpsc::channel(1);
    let (shutdown, receiver_shutdown) = watch::channel(false);
    let task = tokio::spawn(run_watcher(
        watcher,
        receiver,
        Arc::new(AtomicBool::new(false)),
        receiver_shutdown,
        WatcherContext {
            live_gate: Some(gate),
            safety_ticks: Some(safety_ticks),
            before_reconcile: None,
            initial_check: Some(initial_check),
            armed: None,
            paths,
            config,
            manager,
            status,
        },
    ));
    (
        WatcherHandle {
            shutdown,
            armed: None,
            task,
        },
        ticks,
    )
}

async fn run_watcher<W: Watcher + Send + 'static>(
    mut watcher: W,
    mut events: mpsc::Receiver<notify::Result<Event>>,
    overflow: Arc<AtomicBool>,
    mut shutdown: watch::Receiver<bool>,
    context: WatcherContext,
) {
    let WatcherContext {
        live_gate,
        #[cfg(test)]
        mut safety_ticks,
        #[cfg(test)]
        mut before_reconcile,
        initial_check,
        armed,
        paths,
        mut config,
        manager,
        status,
    } = context;
    #[cfg(test)]
    let arming_hook = BEFORE_ARMING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    #[cfg(test)]
    if let Some(hook) = arming_hook {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return;
                }
            }
            () = hook() => {}
        }
    }
    if *shutdown.borrow() {
        return;
    }
    let startup_config = config.clone();
    let mut config_watch_ok = initial_check.map_or_else(
        || watch_config_parent(&mut watcher, &paths.config),
        |(armed, _)| armed,
    );
    if !config_watch_ok {
        if let Some(gate) = &live_gate {
            gate.invalidate();
        }
        mark_degraded(&status).await;
    }
    let mut pending = PendingPaths::default();
    let mut watched_roots = BTreeMap::new();
    let initial_sync = sync_watched_roots(&mut watcher, &config, &mut watched_roots);
    let mut unwatched_roots = initial_sync.unwatched_existing;
    if unwatched_roots {
        pending.note_rescan(RescanCause::WatchRootFailed);
        mark_degraded(&status).await;
    }
    if let Some(armed) = armed {
        let _ = armed.send(!config_watch_ok || unwatched_roots);
    }
    let mut roots = watch_roots(&config);

    let mut config_dirty = initial_check.is_some_and(|(_, unchanged)| !unchanged);
    if config_dirty {
        pending.note_rescan(RescanCause::ConfigChanged);
    }
    let mut config_invalid = false;
    let mut restart_required = false;
    let mut rewatch_requeued = false;
    let mut first_dirty = config_dirty.then(Instant::now);
    let mut last_dirty = first_dirty;
    let mut debounce = tokio::time::interval(Duration::from_millis(100));
    debounce.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut safety = tokio::time::interval(SAFETY_RECONCILE);
    safety.set_missed_tick_behavior(MissedTickBehavior::Skip);
    safety.tick().await;

    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            Some(event) = events.recv() => {
                let effect = classify_event(&event, &roots, &paths.config);
                if matches!(effect, EventEffect::Touched(ref touched) if touched.is_empty()) {
                    // Outside every registered root and not the config:
                    // nothing this daemon indexes can have changed.
                    continue;
                }
                let now = Instant::now();
                first_dirty.get_or_insert(now);
                last_dirty = Some(now);
                let dirty_scope = match &effect {
                    EventEffect::Touched(paths) => ReconcileScope::Paths(paths.iter().cloned().collect()),
                    EventEffect::TouchedRooms(paths) => ReconcileScope::RoomPaths(paths.iter().cloned().collect()),
                    _ => ReconcileScope::Full,
                };
                manager.mark_resources_dirty(&config, &dirty_scope);
                match effect {
                    EventEffect::ConfigChanged => {
                        config_dirty = true;
                        pending.note_rescan(RescanCause::ConfigChanged);
                    }
                    EventEffect::Rescan(cause) => {
                        config_dirty |= live_gate.is_some();
                        pending.note_rescan(cause);
                    }
                    EventEffect::TouchedRooms(touched) => {
                        for key in touched { pending.insert_room(key); }
                    }
                    EventEffect::Touched(touched) => {
                        for key in touched {
                            pending.insert(key);
                        }
                    }
                }
                status.write().await.dirty = true;
            }
            _ = debounce.tick() => {
                let now = Instant::now();
                if overflow.swap(false, Ordering::AcqRel) {
                    // A dropped delivery may have been anything, including
                    // a config write.
                    manager.mark_resources_dirty(&config, &ReconcileScope::Full);
                    config_dirty = true;
                    pending.note_rescan(RescanCause::ChannelOverflow);
                    first_dirty.get_or_insert(now);
                    last_dirty = Some(now);
                    status.write().await.dirty = true;
                }
                if pending.is_empty() && !config_dirty {
                    continue;
                }
                let quiet = last_dirty.is_some_and(|last| now.duration_since(last) >= DEBOUNCE);
                let overdue = first_dirty.is_some_and(|first| now.duration_since(first) >= MAX_DEBOUNCE);
                if quiet || overdue {
                    let ticket = live_gate.as_ref().map(|gate| gate.ticket());
                    if config_dirty {
                        match load_config_for_paths(&paths) {
                            Ok(next) => {
                                config_invalid = false;
                                if startup_config.requires_restart_for(&next) {
                                    if let Some(gate) = &live_gate { gate.invalidate(); }
                                    restart_required = true;
                                    mark_degraded(&status).await;
                                } else {
                                    restart_required = false;
                                    if next != config {
                                        manager.update_openclast_registrations(&next);
                                        config = next;
                                        roots = watch_roots(&config);
                                    }
                                }
                            }
                            Err(_) => {
                                if let Some(gate) = &live_gate { gate.invalidate(); }
                                config_invalid = true;
                                mark_degraded(&status).await;
                                pending = PendingPaths::default();
                                config_dirty = false;
                                first_dirty = None;
                                last_dirty = None;
                                continue;
                            }
                        }
                    }
                    let sync = sync_watched_roots(&mut watcher, &config, &mut watched_roots);
                    unwatched_roots = sync.unwatched_existing;
                    if unwatched_roots || sync.newly_watched {
                        // Events for an unwatched or newly re-watched root may
                        // have been missed before the watch armed, so run a
                        // full pass after watching.
                        pending.note_rescan(RescanCause::WatchRootFailed);
                    }
                    let scope = pending.take_scope();
                    let validating = config_dirty;
                    config_dirty = false;
                    first_dirty = None;
                    last_dirty = None;
                    #[cfg(test)]
                    if let Some(hook) = &mut before_reconcile {
                        hook();
                    }
                    let outcome = reconcile_and_update(
                        &manager,
                        &config,
                        &status,
                        &watched_roots,
                        scope.clone(),
                        config_invalid || restart_required || unwatched_roots
                            || (live_gate.is_some() && !config_watch_ok),
                    )
                    .await;
                    if validating && outcome.succeeded && !outcome.needs_rewatch && !restart_required && !config_invalid && config_watch_ok && let (Some(gate), Some(ticket)) = (&live_gate, ticket) { gate.validated(ticket); }
                    let requeue_rewatch = outcome.succeeded && outcome.needs_rewatch && !rewatch_requeued;
                    if outcome.succeeded {
                        rewatch_requeued = requeue_rewatch;
                    }
                    if !outcome.succeeded || requeue_rewatch {
                        config_dirty |= validating && live_gate.is_some();
                        // Requeue so the retry or single rewatch happens at the next
                        // quiet debounce window, not the next safety tick.
                        if requeue_rewatch {
                            pending.note_rescan(RescanCause::WatchRootFailed);
                        } else {
                            pending.merge_back(scope);
                        }
                        let retry = Instant::now();
                        first_dirty = Some(retry);
                        last_dirty = Some(retry);
                        status.write().await.dirty = true;
                    }
                }
            }
            _ = async {
                #[cfg(test)]
                if let Some(ticks) = &mut safety_ticks && ticks.recv().await.is_some() {
                    return;
                }
                safety.tick().await;
            } => {
                if let Some(gate) = &live_gate {
                    if !config_watch_ok {
                        config_watch_ok = watch_config_parent(&mut watcher, &paths.config);
                    }
                    if !load_config_for_paths(&paths).is_ok_and(|next| next == config) {
                        gate.invalidate();
                    }
                    if config_dirty || !gate.open() {
                        // Reopen only through the normal reload and reconcile path,
                        // including when an initially missing watch is now armed.
                        config_dirty = true;
                        pending.note_rescan(RescanCause::ConfigChanged);
                        let now = Instant::now();
                        first_dirty.get_or_insert(now);
                        last_dirty.get_or_insert(now);
                        continue;
                    }
                }
                let sync = sync_watched_roots(&mut watcher, &config, &mut watched_roots);
                unwatched_roots = sync.unwatched_existing;
                rewatch_requeued = false;
                #[cfg(test)]
                if let Some(hook) = &mut before_reconcile {
                    hook();
                }
                let outcome = reconcile_and_update(
                    &manager,
                    &config,
                    &status,
                    &watched_roots,
                    ReconcileScope::Full,
                    config_invalid || restart_required || unwatched_roots,
                )
                .await;
                if outcome.needs_rewatch {
                    rewatch_requeued = true;
                    pending.note_rescan(RescanCause::WatchRootFailed);
                    let retry = Instant::now();
                    first_dirty.get_or_insert(retry);
                    last_dirty = Some(retry);
                    status.write().await.dirty = true;
                }
            }
        }
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RootIdentity {
    dev: u64,
    ino: u64,
}

#[cfg(not(unix))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RootIdentity;

fn root_identity(path: &Path) -> Option<RootIdentity> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_dir() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(RootIdentity {
            dev: metadata.dev(),
            ino: metadata.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(RootIdentity)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchState {
    Watched(RootIdentity),
    /// `watcher.watch` was tried on this directory identity and refused; wait
    /// for the 60 s safety pass (degraded) instead of tight-looping on debounce.
    Refused(RootIdentity),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct RootSync {
    unwatched_existing: bool,
    newly_watched: bool,
}

/// Synchronizes filesystem watches with the current vault roots: drops watches
/// for removed or unavailable roots, re-watches roots whose directory identity
/// changed in place, and watches newly available roots.
fn sync_watched_roots(
    watcher: &mut impl Watcher,
    config: &Config,
    watched_roots: &mut BTreeMap<PathBuf, WatchState>,
) -> RootSync {
    let configured: BTreeSet<&PathBuf> = config.vaults.iter().map(|vault| &vault.path).collect();
    let stale_paths: Vec<PathBuf> = watched_roots
        .keys()
        .filter(|path| !configured.contains(path))
        .cloned()
        .collect();
    for path in stale_paths {
        if matches!(watched_roots.remove(&path), Some(WatchState::Watched(_))) {
            let _ = watcher.unwatch(&path);
        }
    }

    let mut sync = RootSync::default();
    for vault in &config.vaults {
        let Some(current_id) = root_identity(&vault.path) else {
            if matches!(
                watched_roots.remove(&vault.path),
                Some(WatchState::Watched(_))
            ) {
                let _ = watcher.unwatch(&vault.path);
            }
            continue;
        };
        if watched_roots.get(&vault.path) == Some(&WatchState::Watched(current_id)) {
            continue;
        }
        if matches!(
            watched_roots.remove(&vault.path),
            Some(WatchState::Watched(_))
        ) {
            let _ = watcher.unwatch(&vault.path);
        }
        if watcher.watch(&vault.path, RecursiveMode::Recursive).is_ok() {
            let watched_id = root_identity(&vault.path).unwrap_or(current_id);
            watched_roots.insert(vault.path.clone(), WatchState::Watched(watched_id));
            sync.newly_watched = true;
        } else {
            watched_roots.insert(vault.path.clone(), WatchState::Refused(current_id));
            sync.unwatched_existing = true;
        }
    }
    sync
}

fn roots_need_rewatch(
    config: &Config,
    watched_roots: &BTreeMap<PathBuf, WatchState>,
    unavailable_vaults: &[String],
) -> bool {
    config.vaults.iter().any(|vault| {
        if unavailable_vaults.iter().any(|id| id == &vault.id) {
            return false;
        }
        match (root_identity(&vault.path), watched_roots.get(&vault.path)) {
            (
                Some(current_id),
                Some(WatchState::Watched(recorded_id) | WatchState::Refused(recorded_id)),
            ) => current_id != *recorded_id,
            (Some(_), None) => true,
            (None, _) => false,
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReconcileOutcome {
    succeeded: bool,
    needs_rewatch: bool,
}

async fn reconcile_and_update(
    manager: &ManagerHandle,
    config: &Config,
    status: &Arc<RwLock<DaemonStatus>>,
    watched_roots: &BTreeMap<PathBuf, WatchState>,
    scope: ReconcileScope,
    force_degraded: bool,
) -> ReconcileOutcome {
    {
        let mut current = status.write().await;
        current.rebuilding = true;
        current.dirty = true;
    }
    match manager.reconcile_scoped(config.clone(), scope).await {
        Ok(report) => {
            let needs_rewatch =
                roots_need_rewatch(config, watched_roots, &report.unavailable_vaults);
            let mut next = status_from_manifest(
                config,
                &report.manifest,
                &VaultStatusNotes {
                    unavailable: &report.unavailable_vaults,
                    incomplete: &report.incomplete_vaults,
                    skipped_files: Some(&report.skipped_files),
                    unrecorded_warnings: Some(&report.unrecorded_warnings),
                    extra_format_counts: Some(&report.extra_format_counts),
                    ignore_rules: &report.ignore_rules_vaults,
                },
                report.generation,
            );
            if force_degraded || needs_rewatch {
                next.state = DaemonState::Degraded;
                next.dirty = true;
            }
            let mut current = status.write().await;
            // The model identity never changes while the daemon runs.
            next.model = current.model.clone();
            *current = next;
            ReconcileOutcome {
                succeeded: true,
                needs_rewatch,
            }
        }
        Err(_) => {
            mark_degraded(status).await;
            ReconcileOutcome {
                succeeded: false,
                needs_rewatch: false,
            }
        }
    }
}

async fn mark_degraded(status: &Arc<RwLock<DaemonStatus>>) {
    let mut status = status.write().await;
    status.state = DaemonState::Degraded;
    status.dirty = true;
    status.rebuilding = false;
}

#[cfg(test)]
mod tests {
    use notify::EventKind;
    use notify::event::{CreateKind, Flag};

    use super::*;

    fn roots() -> Vec<WatchRoot> {
        vec![
            WatchRoot {
                vault_id: "outer".into(),
                resource: None,
                root: PathBuf::from("/vaults/outer"),
            },
            WatchRoot {
                vault_id: "inner".into(),
                resource: None,
                root: PathBuf::from("/vaults/outer/inner"),
            },
        ]
    }

    fn config_path() -> PathBuf {
        PathBuf::from("/state/config.toml")
    }

    #[tokio::test]
    async fn governed_search_live_check_config_watch_reloads_after_uncertain_delivery() {
        use kwiry_core::{IndexManager, SearchRuntime, build_index, save_config};
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::resolve(
            Some(tmp.path().join("config.toml")),
            Some(tmp.path().join("data")),
        )
        .unwrap();
        let mut boot = Config::default();
        let root = tmp.path().join("room");
        std::fs::create_dir(&root).unwrap();
        boot.vaults.push(kwiry_core::VaultRegistration {
            id: "test".into(),
            path: root,
            room: None,
            snapshot_id: None,
        });
        save_config(&paths.config, &boot).unwrap();
        let runtime = SearchRuntime::new();
        build_index(&boot, &paths.data_dir).unwrap();
        let (manager, actor) = crate::runtime::spawn_manager(
            IndexManager::open(boot.clone(), &paths.data_dir, runtime.clone()).unwrap(),
            runtime,
        );
        let gate = Arc::new(ConfigGate::default());
        let status = Arc::new(RwLock::new(DaemonStatus::starting("test")));
        // Boot saw a valid config. Change it before arming; this event will
        // never be delivered. Subsequent backend notifications are injected
        // through the same delivery function as the native watcher.
        std::fs::write(&paths.config, "[invalid").unwrap();
        let mut watcher = notify::recommended_watcher(|_| {}).unwrap();
        let check = arm_config_watch(&mut watcher, &gate, &paths, &boot);
        assert_eq!(check, (true, false));
        assert!(!gate.open());
        let (events, rx) = mpsc::channel(1);
        let overflow = Arc::new(AtomicBool::new(false));
        let mut deliver = deliver_event(
            events,
            overflow.clone(),
            Some(gate.clone()),
            paths.config.clone(),
        );
        let (stop, shutdown) = watch::channel(false);
        let task = tokio::spawn(run_watcher(
            watcher,
            rx,
            overflow,
            shutdown,
            WatcherContext {
                live_gate: Some(gate.clone()),
                safety_ticks: None,
                before_reconcile: None,
                initial_check: Some(check),
                armed: None,
                paths: paths.clone(),
                config: boot.clone(),
                manager: manager.clone(),
                status: status.clone(),
            },
        ));
        let wait = |open| {
            let gate = gate.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while gate.open() != open {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
            }
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while status.read().await.state != DaemonState::Degraded {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        // No file notification accompanies the repair. Only backend error or
        // rescan evidence can cause the watcher to reread and reopen.
        for event in [
            Err(notify::Error::generic("synthetic")),
            Ok(Event::new(EventKind::Any).set_flag(Flag::Rescan)),
        ] {
            save_config(&paths.config, &boot).unwrap();
            deliver(event);
            wait(true).await;
            let old_ticket = gate.ticket();
            std::fs::write(&paths.config, "[invalid").unwrap();
            deliver(Ok(Event::new(EventKind::Any).add_path(paths.config.clone())));
            // Synchronous: the task has not even been scheduled for debounce.
            assert!(!gate.open());
            gate.validated(old_ticket);
            assert!(!gate.open());
            tokio::time::timeout(Duration::from_secs(5), async {
                while status.read().await.state != DaemonState::Degraded {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
        // Drop a delivery with no config path: overflow alone must also reread.
        save_config(&paths.config, &boot).unwrap();
        let unrelated = || Ok(Event::new(EventKind::Any));
        deliver(unrelated());
        deliver(unrelated());
        wait(true).await;
        stop.send(true).unwrap();
        task.await.unwrap();
        manager.shutdown().await.unwrap();
        actor.await.unwrap();
    }

    #[test]
    fn delivery_drops_only_read_only_access_before_the_bounded_queue() {
        use notify::event::{DataChange, MetadataKind, ModifyKind, RemoveKind, RenameMode};
        let config = config_path();
        let note = PathBuf::from("/vaults/outer/note.md");
        let fresh = || {
            let gate = Arc::new(ConfigGate::default());
            gate.validated(gate.ticket());
            assert!(gate.open());
            let (events, receiver) = mpsc::channel(1);
            let overflow = Arc::new(AtomicBool::new(false));
            let deliver =
                deliver_event(events, overflow.clone(), Some(gate.clone()), config.clone());
            (gate, receiver, overflow, deliver)
        };
        let inert = [
            EventKind::Access(AccessKind::Open(AccessMode::Any)),
            EventKind::Access(AccessKind::Open(AccessMode::Read)),
            EventKind::Access(AccessKind::Open(AccessMode::Execute)),
            EventKind::Access(AccessKind::Read),
            EventKind::Access(AccessKind::Close(AccessMode::Read)),
            EventKind::Access(AccessKind::Close(AccessMode::Execute)),
        ];
        let (gate, mut receiver, overflow, mut deliver) = fresh();
        for kind in inert {
            // Far more than the one-slot queue holds, and even on the config file.
            for _ in 0..2_000 {
                deliver(Ok(Event::new(kind).add_path(note.clone())));
            }
            deliver(Ok(Event::new(kind).add_path(config.clone())));
        }
        assert!(receiver.try_recv().is_err(), "nothing was queued");
        assert!(!overflow.load(Ordering::Acquire));
        assert!(gate.open());

        // Everything that could indicate a change still occupies the queue,
        // and a dropped one still closes the gate and is recorded.
        let changes: Vec<notify::Result<Event>> = vec![
            Ok(Event::new(EventKind::Access(AccessKind::Open(
                AccessMode::Write,
            )))),
            Ok(Event::new(EventKind::Access(AccessKind::Open(
                AccessMode::Other,
            )))),
            Ok(Event::new(EventKind::Access(AccessKind::Close(
                AccessMode::Write,
            )))),
            Ok(Event::new(EventKind::Access(AccessKind::Close(
                AccessMode::Any,
            )))),
            Ok(Event::new(EventKind::Access(AccessKind::Close(
                AccessMode::Other,
            )))),
            Ok(
                Event::new(EventKind::Access(AccessKind::Open(AccessMode::Any)))
                    .set_flag(Flag::Rescan),
            ),
            Ok(Event::new(EventKind::Access(AccessKind::Any))),
            Ok(Event::new(EventKind::Access(AccessKind::Other))),
            Ok(Event::new(EventKind::Create(CreateKind::File))),
            Ok(Event::new(EventKind::Modify(ModifyKind::Data(
                DataChange::Any,
            )))),
            Ok(Event::new(EventKind::Modify(ModifyKind::Metadata(
                MetadataKind::Any,
            )))),
            Ok(Event::new(EventKind::Modify(ModifyKind::Name(
                RenameMode::Both,
            )))),
            Ok(Event::new(EventKind::Remove(RemoveKind::File))),
            Ok(Event::new(EventKind::Any)),
            Ok(Event::new(EventKind::Other)),
            Err(notify::Error::generic("synthetic")),
        ];
        for change in changes {
            let (gate, mut receiver, overflow, mut deliver) = fresh();
            deliver(Ok(Event::new(EventKind::Any).add_path(note.clone())));
            assert!(gate.open());
            let described = format!("{change:?}");
            deliver(change.map(|event| event.add_path(note.clone())));
            assert!(
                overflow.load(Ordering::Acquire),
                "{described} was dropped silently"
            );
            assert!(!gate.open(), "{described} overflowed with the gate open");
            assert!(receiver.try_recv().is_ok());
        }
    }

    #[test]
    fn classify_event_maps_err_to_rescan() {
        let error: notify::Result<Event> = Err(notify::Error::generic("backend failure"));
        assert_eq!(
            classify_event(&error, &roots(), &config_path()),
            EventEffect::Rescan(RescanCause::WatcherError)
        );
    }

    #[test]
    fn classify_event_maps_backend_rescan_flag_to_rescan() {
        let mut event = Event::new(EventKind::Create(CreateKind::File));
        event = event.set_flag(Flag::Rescan);
        assert_eq!(
            classify_event(&Ok(event), &roots(), &config_path()),
            EventEffect::Rescan(RescanCause::BackendRescan)
        );
    }

    #[test]
    fn classify_event_detects_the_config_file() {
        let event = Event::new(EventKind::Create(CreateKind::File)).add_path(config_path());
        assert_eq!(
            classify_event(&Ok(event), &roots(), &config_path()),
            EventEffect::ConfigChanged
        );
    }

    #[test]
    fn classify_event_normalizes_rename_pairs_and_nested_roots() {
        let event = Event::new(EventKind::Create(CreateKind::File))
            .add_path(PathBuf::from("/vaults/outer/a/from.md"))
            .add_path(PathBuf::from("/vaults/outer/inner/to.md"));
        let EventEffect::Touched(mut touched) =
            classify_event(&Ok(event), &roots(), &config_path())
        else {
            panic!("expected touched paths");
        };
        touched.sort();
        assert_eq!(
            touched,
            vec![
                ("inner".to_owned(), "to.md".to_owned()),
                ("outer".to_owned(), "a/from.md".to_owned()),
                ("outer".to_owned(), "inner/to.md".to_owned()),
            ]
        );
    }

    #[test]
    fn classify_event_ignores_read_only_access_inside_roots_and_on_config() {
        let read_only = [
            AccessKind::Read,
            // inotify reports every IN_OPEN as Open(Any), including the
            // daemon's own reconciliation reads.
            AccessKind::Open(AccessMode::Any),
            AccessKind::Open(AccessMode::Read),
            AccessKind::Open(AccessMode::Execute),
            AccessKind::Close(AccessMode::Read),
            AccessKind::Close(AccessMode::Execute),
        ];
        for kind in read_only {
            let note = Event::new(EventKind::Access(kind))
                .add_path(PathBuf::from("/vaults/outer/note.md"));
            assert_eq!(
                classify_event(&Ok(note), &roots(), &config_path()),
                EventEffect::Touched(Vec::new()),
                "{kind:?} on a source must not dirty the corpus"
            );
            let config = Event::new(EventKind::Access(kind)).add_path(config_path());
            assert_eq!(
                classify_event(&Ok(config), &roots(), &config_path()),
                EventEffect::Touched(Vec::new()),
                "{kind:?} on the config must not trigger a reload"
            );
        }
    }

    #[test]
    fn classify_event_keeps_write_and_unknown_access_as_changes() {
        let changing = [
            AccessKind::Open(AccessMode::Write),
            AccessKind::Open(AccessMode::Other),
            AccessKind::Close(AccessMode::Write),
            AccessKind::Close(AccessMode::Any),
            AccessKind::Close(AccessMode::Other),
            AccessKind::Any,
            AccessKind::Other,
        ];
        for kind in changing {
            let event = Event::new(EventKind::Access(kind))
                .add_path(PathBuf::from("/vaults/outer/note.md"));
            assert_eq!(
                classify_event(&Ok(event), &roots(), &config_path()),
                EventEffect::Touched(vec![("outer".into(), "note.md".into())]),
                "{kind:?} must still be treated as a possible change"
            );
        }
    }

    #[test]
    fn classify_event_read_access_never_suppresses_backend_rescan() {
        let mut event = Event::new(EventKind::Access(AccessKind::Read));
        event = event.set_flag(Flag::Rescan);
        assert_eq!(
            classify_event(&Ok(event), &roots(), &config_path()),
            EventEffect::Rescan(RescanCause::BackendRescan)
        );
    }

    #[test]
    fn classify_event_treats_a_projected_config_swap_as_a_config_change() {
        // The atomic rename of `..data` onto the new revision's symlink.
        let event =
            Event::new(EventKind::Create(CreateKind::Any)).add_path(PathBuf::from("/state/..data"));
        assert_eq!(
            classify_event(&Ok(event.clone()), &roots(), &config_path()),
            EventEffect::ConfigChanged
        );
        // The same classification closes the private service's admission gate.
        assert!(config_may_have_changed(&Ok(event), &config_path()));
    }

    #[test]
    fn classify_event_ignores_projected_revision_siblings() {
        for sibling in [
            "/state/..2026_11_23_tmp",
            "/state/..data_tmp",
            "/elsewhere/..data",
        ] {
            let event =
                Event::new(EventKind::Create(CreateKind::Any)).add_path(PathBuf::from(sibling));
            assert_eq!(
                classify_event(&Ok(event.clone()), &roots(), &config_path()),
                EventEffect::Touched(Vec::new()),
                "{sibling}"
            );
            assert!(!config_may_have_changed(&Ok(event), &config_path()));
        }
    }

    #[test]
    fn classify_event_outside_every_root_touches_nothing() {
        let event = Event::new(EventKind::Create(CreateKind::File))
            .add_path(PathBuf::from("/elsewhere/note.md"));
        assert_eq!(
            classify_event(&Ok(event), &roots(), &config_path()),
            EventEffect::Touched(Vec::new())
        );
    }

    #[test]
    fn capacity_overflow_latches_rescan_and_stops_accumulating() {
        let mut pending = PendingPaths::default();
        for index in 0..=MAX_PENDING_PATHS {
            pending.insert(("vault".to_owned(), format!("note-{index}.md")));
        }
        assert_eq!(pending.rescan, Some(RescanCause::PathCapacity));
        assert!(pending.touched.is_empty());
        assert_eq!(pending.take_scope(), ReconcileScope::Full);
        assert!(pending.is_empty());
    }

    #[test]
    fn take_scope_drains_paths_and_merge_back_requeues_them() {
        let mut pending = PendingPaths::default();
        pending.insert(("vault".to_owned(), "note.md".to_owned()));
        let scope = pending.take_scope();
        assert_eq!(
            scope,
            ReconcileScope::Paths(BTreeSet::from([("vault".to_owned(), "note.md".to_owned())]))
        );
        assert!(pending.is_empty());

        pending.merge_back(scope);
        assert!(!pending.is_empty());
        assert_eq!(
            pending.take_scope(),
            ReconcileScope::Paths(BTreeSet::from([("vault".to_owned(), "note.md".to_owned())]))
        );

        pending.merge_back(ReconcileScope::Full);
        assert_eq!(pending.rescan, Some(RescanCause::FailedPass));
        assert_eq!(pending.take_scope(), ReconcileScope::Full);
    }

    #[derive(Default)]
    struct RecordingWatcher {
        watched: Vec<PathBuf>,
        unwatched: Vec<PathBuf>,
        fail_watch: bool,
        watch_attempts: Arc<std::sync::atomic::AtomicUsize>,
        vault_watch_attempts: Arc<std::sync::atomic::AtomicUsize>,
        vault_root: Option<PathBuf>,
    }

    impl Watcher for RecordingWatcher {
        fn new<F: notify::EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
            Ok(Self::default())
        }
        fn watch(&mut self, path: &Path, _: RecursiveMode) -> notify::Result<()> {
            self.watch_attempts.fetch_add(1, Ordering::Relaxed);
            if self.vault_root.as_deref() == Some(path) {
                self.vault_watch_attempts.fetch_add(1, Ordering::Relaxed);
            }
            if self.fail_watch {
                return Err(notify::Error::generic("simulated watch failure"));
            }
            self.watched.push(path.to_path_buf());
            Ok(())
        }
        fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
            self.unwatched.push(path.to_path_buf());
            Ok(())
        }
        fn kind() -> notify::WatcherKind {
            notify::WatcherKind::NullWatcher
        }
    }

    #[test]
    fn sync_watched_roots_drops_missing_rewatches_replaced_and_flags_unwatched() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let away = dir.path().join("vault-away");
        std::fs::create_dir(&vault).unwrap();
        let config = Config {
            vaults: vec![kwiry_core::VaultRegistration {
                snapshot_id: None,
                id: "solo".into(),
                path: vault.clone(),
                room: None,
            }],
            ..Config::default()
        };

        let mut watcher = RecordingWatcher::default();
        let mut watched_roots = BTreeMap::new();

        // Initial arming watches the existing vault.
        let first = sync_watched_roots(&mut watcher, &config, &mut watched_roots);
        assert_eq!(
            first,
            RootSync {
                unwatched_existing: false,
                newly_watched: true,
            }
        );
        assert_eq!(watcher.watched, vec![vault.clone()]);
        assert!(!roots_need_rewatch(&config, &watched_roots, &[]));

        // Moving the vault away drops its watch and removes it from watched_roots.
        std::fs::rename(&vault, &away).unwrap();
        let missing = sync_watched_roots(&mut watcher, &config, &mut watched_roots);
        assert_eq!(
            missing,
            RootSync {
                unwatched_existing: false,
                newly_watched: false,
            }
        );
        assert!(watched_roots.is_empty());
        assert_eq!(watcher.unwatched, vec![vault.clone()]);

        // Returning the vault before watching keeps needs_rewatch true so status cannot say current.
        std::fs::rename(&away, &vault).unwrap();
        assert!(roots_need_rewatch(&config, &watched_roots, &[]));

        // Failed re-watch records Refused so debounce does not tight-loop.
        watcher.fail_watch = true;
        let failed = sync_watched_roots(&mut watcher, &config, &mut watched_roots);
        assert_eq!(
            failed,
            RootSync {
                unwatched_existing: true,
                newly_watched: false,
            }
        );
        assert!(matches!(
            watched_roots.get(&vault),
            Some(WatchState::Refused(_))
        ));
        assert!(!roots_need_rewatch(&config, &watched_roots, &[]));

        // Succeeding re-watch marks newly_watched so a full pass runs.
        watcher.fail_watch = false;
        let returned = sync_watched_roots(&mut watcher, &config, &mut watched_roots);
        assert_eq!(
            returned,
            RootSync {
                unwatched_existing: false,
                newly_watched: true,
            }
        );
        assert_eq!(watcher.watched.len(), 2);

        // Replacing the directory in place changes dev/ino on Unix and triggers re-watch.
        #[cfg(unix)]
        {
            std::fs::rename(&vault, &away).unwrap();
            std::fs::create_dir(&vault).unwrap();
            assert!(roots_need_rewatch(&config, &watched_roots, &[]));
            let replaced = sync_watched_roots(&mut watcher, &config, &mut watched_roots);
            assert_eq!(
                replaced,
                RootSync {
                    unwatched_existing: false,
                    newly_watched: true,
                }
            );
            assert_eq!(watcher.unwatched.len(), 2);
            assert_eq!(watcher.watched.len(), 3);
            assert!(!roots_need_rewatch(&config, &watched_roots, &[]));
        }
    }

    #[cfg(target_os = "linux")]
    async fn wait_until<F>(timeout: Duration, mut pred: F)
    where
        F: FnMut() -> bool,
    {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("condition not met within {timeout:?}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn unavailable_and_replaced_vaults_rewatch_and_catch_live_edits() {
        use kwiry_core::{
            IndexManager, LexicalSearchRequest, SearchRuntime, VaultRegistration, build_index,
        };

        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let away = dir.path().join("vault-away");
        let data = dir.path().join("data");
        let config_path = dir.path().join("kwiry.toml");
        std::fs::create_dir(&vault).unwrap();
        std::fs::write(vault.join("seed.md"), "# Seed\nseedtoken001\n").unwrap();

        let config = Config {
            vaults: vec![VaultRegistration {
                snapshot_id: None,
                id: "solo".into(),
                path: vault.clone(),
                room: None,
            }],
            ..Config::default()
        };
        std::fs::write(&config_path, toml::to_string(&config).unwrap()).unwrap();
        build_index(&config, &data).unwrap();

        let runtime = SearchRuntime::new();
        let manager = IndexManager::open(config.clone(), &data, runtime.clone()).unwrap();
        let status = Arc::new(RwLock::new(status_from_manifest(
            &config,
            manager.manifest(),
            &VaultStatusNotes::default(),
            runtime.generation(),
        )));
        let (manager_handle, manager_task) =
            crate::runtime::spawn_manager(manager, runtime.clone());
        let paths = Paths::resolve(Some(config_path), Some(data)).unwrap();
        let (ticks, safety_ticks) = mpsc::channel(4);
        let mut handle = spawn_native_watcher(
            paths,
            config,
            manager_handle.clone(),
            status.clone(),
            None,
            Some(safety_ticks),
        )
        .unwrap();
        assert!(!handle.wait_armed().await);

        let hits_for = |query: &str| {
            runtime
                .search(&LexicalSearchRequest {
                    query: query.to_owned(),
                    limit: 10,
                    vault_id: None,
                })
                .unwrap()
                .into_iter()
                .map(|hit| hit.path)
                .collect::<Vec<_>>()
        };

        // 1. Move vault away -> daemon marks it degraded/unavailable and drops its watch.
        std::fs::rename(&vault, &away).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let st = status.read().await.clone();
            if st.state == DaemonState::Degraded
                && st.dirty
                && st.vaults[0].last_error.as_deref() == Some("vault root is unavailable")
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "did not mark vault unavailable: {st:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // 2. Return vault with a note created while unavailable; status stays non-current until safety tick.
        std::fs::rename(&away, &vault).unwrap();
        std::fs::write(vault.join("while-away.md"), "# Away\nawaytoken202\n").unwrap();
        assert!(status.read().await.dirty);

        // Trigger the safety tick -> re-watches vault and runs a full pass.
        ticks.send(()).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let st = status.read().await.clone();
            if st.state == DaemonState::Ready && !st.dirty && st.vaults[0].last_error.is_none() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "did not recover after return: {st:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(hits_for("awaytoken202"), vec!["while-away.md"]);

        // 3. Subsequent live edit with NO safety tick must be caught by the re-armed watcher.
        std::fs::write(vault.join("live-return.md"), "# Live\nlivereturntoken303\n").unwrap();
        wait_until(Duration::from_secs(10), || {
            hits_for("livereturntoken303") == vec!["live-return.md"]
        })
        .await;

        // 4. Replace the vault directory in place with a new directory (new inode) between passes.
        let replacement = dir.path().join("vault-new");
        std::fs::create_dir(&replacement).unwrap();
        std::fs::write(
            replacement.join("replaced-seed.md"),
            "# Replaced\nreplacedseed404\n",
        )
        .unwrap();
        std::fs::rename(&vault, &away).unwrap();
        std::fs::rename(&replacement, &vault).unwrap();
        std::fs::remove_dir_all(&away).unwrap();

        ticks.send(()).await.unwrap();
        wait_until(Duration::from_secs(10), || {
            hits_for("replacedseed404") == vec!["replaced-seed.md"]
        })
        .await;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let st = status.read().await.clone();
            if st.state == DaemonState::Ready && !st.dirty {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "did not settle after replacement: {st:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // 5. Subsequent live edit inside the replaced directory with NO safety tick must be caught.
        std::fs::write(
            vault.join("replaced-live.md"),
            "# Replaced Live\nreplacedlivetoken505\n",
        )
        .unwrap();
        wait_until(Duration::from_secs(10), || {
            hits_for("replacedlivetoken505") == vec!["replaced-live.md"]
        })
        .await;

        handle.shutdown().await;
        manager_handle.shutdown().await.unwrap();
        manager_task.await.unwrap();
    }

    #[tokio::test]
    async fn refusing_watcher_does_not_loop_between_safety_ticks() {
        use std::sync::atomic::AtomicUsize;

        use kwiry_core::{IndexManager, SearchRuntime, VaultRegistration, build_index};

        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let data = dir.path().join("data");
        let config_path = dir.path().join("kwiry.toml");
        std::fs::create_dir(&vault).unwrap();
        std::fs::write(vault.join("note.md"), "# Note\nrefusedwatchtoken\n").unwrap();

        let config = Config {
            vaults: vec![VaultRegistration {
                snapshot_id: None,
                id: "solo".into(),
                path: vault.clone(),
                room: None,
            }],
            ..Config::default()
        };
        std::fs::write(&config_path, toml::to_string(&config).unwrap()).unwrap();
        build_index(&config, &data).unwrap();

        let runtime = SearchRuntime::new();
        let manager = IndexManager::open(config.clone(), &data, runtime.clone()).unwrap();
        let status = Arc::new(RwLock::new(status_from_manifest(
            &config,
            manager.manifest(),
            &VaultStatusNotes::default(),
            runtime.generation(),
        )));
        let (manager_handle, manager_task) = crate::runtime::spawn_manager(manager, runtime);
        let paths = Paths::resolve(Some(config_path), Some(data)).unwrap();
        let (_events_tx, events_rx) = mpsc::channel(16);
        let (ticks_tx, safety_ticks) = mpsc::channel(4);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (armed_tx, armed_rx) = oneshot::channel();
        let vault_attempts = Arc::new(AtomicUsize::new(0));
        let watcher = RecordingWatcher {
            fail_watch: true,
            vault_watch_attempts: vault_attempts.clone(),
            vault_root: Some(vault),
            ..RecordingWatcher::default()
        };
        let task = tokio::spawn(run_watcher(
            watcher,
            events_rx,
            Arc::new(AtomicBool::new(false)),
            shutdown_rx,
            WatcherContext {
                live_gate: None,
                safety_ticks: Some(safety_ticks),
                before_reconcile: None,
                initial_check: None,
                armed: Some(armed_tx),
                paths,
                config,
                manager: manager_handle.clone(),
                status: status.clone(),
            },
        ));
        // Initial arming fails and marks the daemon degraded.
        assert!(armed_rx.await.unwrap());
        assert_eq!(vault_attempts.load(Ordering::Relaxed), 1);

        // One safety tick must run exactly one full pass and NOT tight-loop on debounce.
        ticks_tx.send(()).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            vault_attempts.load(Ordering::Relaxed),
            2,
            "refusing watcher must wait for the next safety tick instead of looping on debounce"
        );
        let st = status.read().await.clone();
        assert_eq!(st.state, DaemonState::Degraded);
        assert!(st.dirty);

        // A second safety tick runs exactly one more pass.
        ticks_tx.send(()).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(vault_attempts.load(Ordering::Relaxed), 3);

        // Even a debounce-triggered rescan event runs exactly one pass and stops.
        let mut rescan_event = Event::new(EventKind::Any);
        rescan_event = rescan_event.set_flag(Flag::Rescan);
        _events_tx.send(Ok(rescan_event)).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            vault_attempts.load(Ordering::Relaxed),
            4,
            "debounce pass with refusing watcher must not loop"
        );

        let _ = shutdown_tx.send(true);
        task.await.unwrap();
        manager_handle.shutdown().await.unwrap();
        manager_task.await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn flapping_folder_is_capped_to_one_quick_pass_per_safety_window() {
        use std::sync::atomic::AtomicUsize;

        use kwiry_core::{IndexManager, SearchRuntime, VaultRegistration, build_index};

        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let scratch = dir.path().join("scratch");
        let data = dir.path().join("data");
        let config_path = dir.path().join("kwiry.toml");
        std::fs::create_dir(&vault).unwrap();
        std::fs::create_dir(&scratch).unwrap();
        std::fs::write(vault.join("note.md"), "# Seed\n").unwrap();

        let config = Config {
            vaults: vec![VaultRegistration {
                snapshot_id: None,
                id: "solo".into(),
                path: vault.clone(),
                room: None,
            }],
            ..Config::default()
        };
        std::fs::write(&config_path, toml::to_string(&config).unwrap()).unwrap();
        build_index(&config, &data).unwrap();

        let runtime = SearchRuntime::new();
        let manager = IndexManager::open(config.clone(), &data, runtime.clone()).unwrap();
        let status = Arc::new(RwLock::new(status_from_manifest(
            &config,
            manager.manifest(),
            &VaultStatusNotes::default(),
            runtime.generation(),
        )));
        let (manager_handle, manager_task) = crate::runtime::spawn_manager(manager, runtime);
        let paths = Paths::resolve(Some(config_path), Some(data)).unwrap();
        let (_events_tx, events_rx) = mpsc::channel(16);
        let (ticks_tx, safety_ticks) = mpsc::channel(4);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (armed_tx, armed_rx) = oneshot::channel();
        let attempts = Arc::new(AtomicUsize::new(0));
        let watcher = RecordingWatcher {
            vault_watch_attempts: attempts.clone(),
            vault_root: Some(vault.clone()),
            ..RecordingWatcher::default()
        };
        let replace_vault = {
            let flap_vault = vault.clone();
            let flap_scratch = scratch.clone();
            let mut n = 0usize;
            move || {
                let old = flap_scratch.join(format!("old-{n}"));
                let next = flap_scratch.join(format!("next-{n}"));
                n += 1;
                std::fs::create_dir(&next).unwrap();
                std::fs::write(next.join("note.md"), format!("# Flap {n}\n")).unwrap();
                std::fs::rename(&flap_vault, &old).unwrap();
                std::fs::rename(&next, &flap_vault).unwrap();
                std::fs::remove_dir_all(&old).unwrap();
            }
        };
        let initial_replace = {
            let flap_vault = vault.clone();
            let flap_scratch = scratch.clone();
            move || {
                let old = flap_scratch.join("old-init");
                let next = flap_scratch.join("next-init");
                std::fs::create_dir(&next).unwrap();
                std::fs::write(next.join("note.md"), "# Flap init\n").unwrap();
                std::fs::rename(&flap_vault, &old).unwrap();
                std::fs::rename(&next, &flap_vault).unwrap();
                std::fs::remove_dir_all(&old).unwrap();
            }
        };
        let task = tokio::spawn(run_watcher(
            watcher,
            events_rx,
            Arc::new(AtomicBool::new(false)),
            shutdown_rx,
            WatcherContext {
                live_gate: None,
                safety_ticks: Some(safety_ticks),
                before_reconcile: Some(Box::new(replace_vault)),
                initial_check: None,
                armed: Some(armed_tx),
                paths,
                config,
                manager: manager_handle.clone(),
                status: status.clone(),
            },
        ));
        assert!(!armed_rx.await.unwrap());
        let before = attempts.load(Ordering::Relaxed);

        // Replace the vault before the safety tick so it must re-watch, and the
        // before_reconcile hook replaces it again on every pass so roots_need_rewatch
        // deterministically stays true after each pass without timing races.
        initial_replace();

        // One safety tick may trigger at most 1 quick rewatch pass (2 passes total), not a loop.
        ticks_tx.send(()).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;

        let delta = attempts.load(Ordering::Relaxed) - before;
        assert_eq!(
            delta, 2,
            "flapping folder must cap at 1 safety pass + 1 quick rewatch pass, got {delta}"
        );
        let st = status.read().await.clone();
        assert_eq!(st.state, DaemonState::Degraded);
        assert!(st.dirty);

        let _ = shutdown_tx.send(true);
        task.await.unwrap();
        manager_handle.shutdown().await.unwrap();
        manager_task.await.unwrap();
    }
}
