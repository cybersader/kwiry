use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use tantivy::Index;

use crate::error::{Error, Result, io_error};
use crate::manifest::{INDEX_FORMAT_VERSION, Manifest};
use crate::partition::GenerationLayout;
use crate::state::{read_json, sync_directory, sync_tree, write_json_atomic};

// The CURRENT pointer format is independent of the per-partition layout.
pub(crate) const LAYOUT_VERSION: u32 = if crate::source::ROOM_INCLUSIVE_IDS {
    3
} else {
    2
};
const RETAINED_GENERATIONS: usize = 3;
static GENERATION_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[cfg(any(test, feature = "internal-storage-probe-test"))]
thread_local! {
    static STORAGE_PROBE_TEST_FAULT: std::cell::Cell<bool> = const {
        std::cell::Cell::new(false)
    };
}

#[cfg(any(test, feature = "internal-storage-probe-test"))]
fn inject_storage_probe_test_fault() -> Result<()> {
    STORAGE_PROBE_TEST_FAULT.with(|fault| {
        if fault.replace(false) {
            return Err(Error::State(
                "injected storage-probe checkpoint failure".to_owned(),
            ));
        }
        Ok(())
    })
}

#[derive(Debug, Clone)]
pub struct DataRoot {
    root: PathBuf,
    /// Published generations whose manifest this process has already parsed and
    /// checked, with that file's length and modification time. A generation is
    /// immutable once published, so publishing the next one need not parse every
    /// retained manifest again. Never persisted: each start checks from scratch.
    checked: Arc<Mutex<BTreeMap<String, (u64, SystemTime)>>>,
}

/// An active generation [`DataRoot::prepare`] refused and dropped, so the
/// caller can say *why* the rebuild that follows is happening.
///
/// `generation` is `None` only when the pointer itself could not be parsed, in
/// which case there is no ID to name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscardedGeneration {
    pub generation: Option<String>,
    pub reason: String,
}

impl DataRoot {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            checked: Arc::default(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    #[cfg(feature = "internal-storage-probe-test")]
    #[doc(hidden)]
    pub fn fail_next_storage_probe_for_test() {
        STORAGE_PROBE_TEST_FAULT.with(|fault| fault.set(true));
    }

    /// Host check: the storage suitability steps [`Self::lock_writer`] runs at
    /// startup (local filesystem, enforced exclusive locks, durable rename and
    /// atomic pointer replacement), without creating the root or taking the
    /// writer lock. The probe works in a `.storage-probe-*` directory that it
    /// removes, and that startup sweeps if this process is killed mid-probe.
    pub fn check_startup_storage(&self) -> Result<()> {
        if !fs::metadata(&self.root)
            .map_err(|error| io_error(&self.root, error))?
            .is_dir()
        {
            return Err(Error::State(format!(
                "data directory is not a directory: {}",
                self.root.display()
            )));
        }
        reject_known_network_filesystem(&self.root)?;
        probe_storage_semantics(&self.root)
    }

    /// Whether another process holds the writer lock that startup takes. Never
    /// creates the lock file; the lock is released before returning.
    pub fn writer_lock_held(&self) -> Result<bool> {
        let lock_path = self.root.join("daemon.lock");
        let file = match OpenOptions::new().read(true).write(true).open(&lock_path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(io_error(&lock_path, error)),
        };
        Ok(file.try_lock_exclusive().is_err())
    }

    /// Takes the writer lock and probes storage before returning it, without
    /// cleaning generations. Inspect the as-found index before calling
    /// [`DataRootLock::prepare`].
    pub fn lock_writer(&self) -> Result<DataRootLock> {
        fs::create_dir_all(&self.root).map_err(|error| io_error(&self.root, error))?;
        reject_known_network_filesystem(&self.root)?;

        let lock_path = self.root.join("daemon.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|error| io_error(&lock_path, error))?;
        file.try_lock_exclusive()
            .map_err(|_| Error::LockHeld(lock_path.clone()))?;
        probe_storage_semantics(&self.root)?;

        Ok(DataRootLock {
            file,
            root: self.clone(),
        })
    }

    pub fn acquire_writer_lock(&self) -> Result<DataRootLock> {
        let lock = self.lock_writer()?;
        lock.prepare_storage()?;
        Ok(lock)
    }

    /// Top-level entries that can hold a current, staged, or legacy index.
    pub const INDEX_ENTRIES: [&str; 4] = ["current.json", "generations", "meta.json", "semantic"];

    /// An empty generations directory, locks and other daemon state are not
    /// evidence of an index. Any entry inside generations (even staging) is.
    pub fn has_index_entries(&self) -> Result<bool> {
        for name in Self::INDEX_ENTRIES {
            let path = self.root.join(name);
            match fs::symlink_metadata(&path) {
                Ok(metadata) if name == "generations" && metadata.is_dir() => {
                    let mut entries =
                        fs::read_dir(&path).map_err(|error| io_error(&path, error))?;
                    if entries.next().is_some() {
                        return Ok(true);
                    }
                }
                Ok(_) => return Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(io_error(&path, error)),
            }
        }
        Ok(false)
    }

    /// Prepares the root and reports what it had to throw away.
    ///
    /// A core-incompatible generation is discarded here and rebuilt from
    /// scratch by the caller. That is correct, and it used to be silent: the
    /// gate that refused it produced a `run kwiry index` message which the
    /// classification in `read_current` then dropped on the floor, so an
    /// operator saw a full rebuild with no stated cause — while the *narrower*
    /// per-format eviction announces itself by name. Returning the reason makes
    /// the blunt instrument at least as explicable as the precise one.
    pub fn prepare(&self) -> Result<Option<DiscardedGeneration>> {
        self.lock_writer()?.prepare()
    }

    /// Why the active pointer is about to be discarded, when there is one and
    /// it is unusable. Derived by re-running the gate rather than by
    /// remembering its error, so it can never disagree with the decision.
    fn discarded_generation(&self) -> Option<DiscardedGeneration> {
        let current_path = self.root.join("current.json");
        if !current_path.is_file() {
            return None;
        }
        let current: CurrentGeneration = match read_json(&current_path) {
            Ok(current) => current,
            Err(error) => {
                return Some(DiscardedGeneration {
                    generation: None,
                    reason: error.to_string(),
                });
            }
        };
        // Mirrors `read_current`: an unsupported *layout* is retained, not
        // discarded — `active()` refuses it with its own remedy — so reporting
        // it here would name a rebuild that is not happening.
        if !current.has_supported_versions() {
            return None;
        }
        let paths = GenerationPaths::new(
            current.generation.clone(),
            self.root.join("generations").join(&current.generation),
        );
        let reason = current
            .validate()
            .and_then(|()| paths.validate())
            .err()?
            .to_string();
        Some(DiscardedGeneration {
            generation: Some(current.generation),
            reason,
        })
    }

    pub fn create_candidate(&self) -> Result<CandidateGeneration> {
        let id = generation_id()?;
        let generations = self.root.join("generations");
        fs::create_dir_all(&generations).map_err(|error| io_error(&generations, error))?;
        let staging_dir = generations.join(format!(".staging-{id}"));
        let index_dir = staging_dir.join("index");
        let partitions_dir = staging_dir.join("partitions");
        fs::create_dir_all(&index_dir).map_err(|error| io_error(&index_dir, error))?;
        fs::create_dir_all(&partitions_dir).map_err(|error| io_error(&partitions_dir, error))?;
        Ok(CandidateGeneration {
            id,
            staging_dir,
            index_dir,
            partitions_dir,
        })
    }

    pub fn create_candidate_from(&self, source: &GenerationPaths) -> Result<CandidateGeneration> {
        self.validate_once(source)?;
        let candidate = self.create_candidate()?;
        if let Err(error) = copy_tree_contents(&source.root, &candidate.staging_dir, true) {
            let _ = fs::remove_dir_all(&candidate.staging_dir);
            return Err(error);
        }
        Ok(candidate)
    }

    /// [`GenerationPaths::validate`], except that a manifest this process has
    /// already checked is not parsed again while the file is unchanged. The
    /// index directories are opened every time.
    fn validate_once(&self, paths: &GenerationPaths) -> Result<()> {
        let stamp = fs::metadata(&paths.manifest_path)
            .and_then(|metadata| Ok((metadata.len(), metadata.modified()?)))
            .map_err(|error| io_error(&paths.manifest_path, error))?;
        let known = self
            .checked
            .lock()
            .is_ok_and(|checked| checked.get(&paths.id) == Some(&stamp));
        if known {
            return paths.validate_indexes().map(drop);
        }
        paths.validate()?;
        if let Ok(mut checked) = self.checked.lock() {
            checked.insert(paths.id.clone(), stamp);
        }
        Ok(())
    }

    pub fn publish(&self, candidate: CandidateGeneration) -> Result<GenerationPaths> {
        self.publish_inner(candidate, None)
    }

    /// Only the immediate predecessor is eligible for an automatic sealed
    /// rebuild. Unknown/newer formats fail closed through `active()`.
    pub fn needs_room_identity_rebuild(&self) -> Result<bool> {
        if !crate::source::ROOM_INCLUSIVE_IDS {
            return Ok(false);
        }
        let path = self.root.join("current.json");
        if !path.is_file() {
            return Ok(false);
        }
        let current: CurrentGeneration = read_json(&path)?;
        Ok(current.layout_version == 2 && current.index_format_version == INDEX_FORMAT_VERSION - 1)
    }

    pub fn active(&self) -> Result<Option<GenerationPaths>> {
        Ok(self.active_with_layout()?.map(|(paths, _)| paths))
    }

    pub(crate) fn active_with_layout(
        &self,
    ) -> Result<Option<(GenerationPaths, Option<GenerationLayout>)>> {
        let current_path = self.root.join("current.json");
        if !current_path.is_file() {
            return Ok(None);
        }
        let current: CurrentGeneration = read_json(&current_path)?;
        current.validate()?;
        let paths = GenerationPaths::new(
            current.generation.clone(),
            self.root.join("generations").join(&current.generation),
        );
        let layout = paths.validated_layout()?;
        Ok(Some((paths, layout)))
    }

    /// The index directory a **reader** may open, or a refusal.
    ///
    /// `IndexManager::open` reaches a serveable state by evicting the rows this
    /// build cannot reuse; that publishes a generation and needs the writer
    /// lock, which no reader holds. So this door refuses instead. Without the
    /// check, every row the daemon would have evicted is served verbatim by
    /// `kwiry search` under an identity it was not built under — which is
    /// precisely the property the split identity is supposed to preserve, and
    /// which the whole-artifact policy gate used to enforce here for free.
    pub fn active_or_legacy_index(&self) -> Result<PathBuf> {
        if let Some(active) = self.active()? {
            Manifest::load(&active.manifest_path)?.require_every_row_reusable()?;
            return Ok(active.index_dir);
        }
        if self.root.join("meta.json").is_file() {
            return Err(Error::State(format!(
                "unsupported legacy index layout at {}; expected index format {INDEX_FORMAT_VERSION}; run `kwiry index` to rebuild the disposable index",
                self.root.display()
            )));
        }
        Err(Error::Index(format!(
            "no index found at {}; run `kwiry index` first",
            self.root.display()
        )))
    }

    fn publish_inner(
        &self,
        candidate: CandidateGeneration,
        fault: Option<PublishFault>,
    ) -> Result<GenerationPaths> {
        let candidate_paths =
            GenerationPaths::new(candidate.id.clone(), candidate.staging_dir.clone());
        self.validate_once(&candidate_paths)?;
        sync_tree(&candidate.staging_dir)?;
        inject_publish_fault(fault, PublishFault::CandidateSynced)?;

        let generations = self.root.join("generations");
        let final_dir = generations.join(&candidate.id);
        fs::rename(&candidate.staging_dir, &final_dir)
            .map_err(|error| io_error(&final_dir, error))?;
        sync_directory(&generations)?;
        inject_publish_fault(fault, PublishFault::GenerationRenamed)?;

        let current = CurrentGeneration {
            layout_version: LAYOUT_VERSION,
            index_format_version: INDEX_FORMAT_VERSION,
            generation: candidate.id.clone(),
        };
        write_json_atomic(&self.root.join("current.json"), &current)?;
        inject_publish_fault(fault, PublishFault::PointerWritten)?;

        let paths = GenerationPaths::new(candidate.id, final_dir);
        self.prune_generations(&paths.id);
        Ok(paths)
    }

    fn prepare_locked(&self) -> Result<()> {
        let generations = self.root.join("generations");
        fs::create_dir_all(&generations).map_err(|error| io_error(&generations, error))?;
        self.remove_abandoned_staging(&generations)?;

        match self.read_current() {
            CurrentState::Valid(active) => self.prune_generations(&active.id),
            CurrentState::Incompatible => {}
            CurrentState::MissingOrInvalid => {
                let valid = self.valid_generations()?;
                if let Some(active) = valid.first() {
                    let current = CurrentGeneration {
                        layout_version: LAYOUT_VERSION,
                        index_format_version: INDEX_FORMAT_VERSION,
                        generation: active.id.clone(),
                    };
                    write_json_atomic(&self.root.join("current.json"), &current)?;
                    self.prune_generations(&active.id);
                } else {
                    let current_path = self.root.join("current.json");
                    if current_path.exists() {
                        fs::remove_file(&current_path)
                            .map_err(|error| io_error(&current_path, error))?;
                        sync_directory(&self.root)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn read_current(&self) -> CurrentState {
        let current_path = self.root.join("current.json");
        if !current_path.is_file() {
            return CurrentState::MissingOrInvalid;
        }
        let Ok(current) = read_json::<CurrentGeneration>(&current_path) else {
            return CurrentState::MissingOrInvalid;
        };
        if !current.has_supported_versions() {
            return CurrentState::Incompatible;
        }
        if current.validate().is_err() {
            return CurrentState::MissingOrInvalid;
        }
        let paths = GenerationPaths::new(
            current.generation.clone(),
            self.root.join("generations").join(&current.generation),
        );
        if paths.validate().is_err() {
            return CurrentState::MissingOrInvalid;
        }
        CurrentState::Valid(paths)
    }

    fn valid_generations(&self) -> Result<Vec<GenerationPaths>> {
        let generations = self.root.join("generations");
        if !generations.is_dir() {
            return Ok(Vec::new());
        }
        let mut valid = Vec::new();
        let entries = fs::read_dir(&generations).map_err(|error| io_error(&generations, error))?;
        for entry in entries {
            let entry = entry.map_err(|error| io_error(&generations, error))?;
            let file_type = entry
                .file_type()
                .map_err(|error| io_error(entry.path(), error))?;
            if !file_type.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            if !is_generation_id(&id) {
                continue;
            }
            let paths = GenerationPaths::new(id, entry.path());
            if self.validate_once(&paths).is_ok() {
                valid.push(paths);
            }
        }
        if let Ok(mut checked) = self.checked.lock() {
            checked.retain(|id, _| valid.iter().any(|paths| paths.id == *id));
        }
        valid.sort_by(|left, right| generation_order(&right.id).cmp(&generation_order(&left.id)));
        Ok(valid)
    }

    fn remove_abandoned_probes(&self) -> Result<()> {
        let mut removed = false;
        let entries = fs::read_dir(&self.root).map_err(|error| io_error(&self.root, error))?;
        for entry in entries {
            let entry = entry.map_err(|error| io_error(&self.root, error))?;
            if !entry
                .file_name()
                .to_string_lossy()
                .starts_with(".storage-probe-")
            {
                continue;
            }
            let path = entry.path();
            if entry
                .file_type()
                .map_err(|error| io_error(&path, error))?
                .is_dir()
            {
                fs::remove_dir_all(&path).map_err(|error| io_error(&path, error))?;
            } else {
                fs::remove_file(&path).map_err(|error| io_error(&path, error))?;
            }
            removed = true;
        }
        if removed {
            sync_directory(&self.root)?;
        }
        Ok(())
    }

    fn remove_abandoned_staging(&self, generations: &Path) -> Result<()> {
        let mut removed = false;
        let entries = fs::read_dir(generations).map_err(|error| io_error(generations, error))?;
        for entry in entries {
            let entry = entry.map_err(|error| io_error(generations, error))?;
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(".staging-") {
                let path = entry.path();
                if entry
                    .file_type()
                    .map_err(|error| io_error(&path, error))?
                    .is_dir()
                {
                    fs::remove_dir_all(&path).map_err(|error| io_error(&path, error))?;
                } else {
                    fs::remove_file(&path).map_err(|error| io_error(&path, error))?;
                }
                removed = true;
            }
        }
        if removed {
            sync_directory(generations)?;
        }
        Ok(())
    }

    fn prune_generations(&self, active_id: &str) {
        let Ok(valid) = self.valid_generations() else {
            return;
        };
        let mut retained = BTreeSet::new();
        retained.insert(active_id.to_owned());
        for generation in valid
            .iter()
            .filter(|generation| generation.id != active_id)
            .filter(|generation| generation_order(&generation.id) < generation_order(active_id))
            .take(RETAINED_GENERATIONS.saturating_sub(1))
        {
            retained.insert(generation.id.clone());
        }

        let generations = self.root.join("generations");
        let Ok(entries) = fs::read_dir(&generations) else {
            return;
        };
        let mut removed = false;
        for entry in entries.flatten() {
            let id = entry.file_name().to_string_lossy().into_owned();
            if !is_generation_id(&id) || retained.contains(&id) {
                continue;
            }
            let path = entry.path();
            let result = match entry.file_type() {
                Ok(file_type) if file_type.is_dir() => fs::remove_dir_all(&path),
                Ok(_) => fs::remove_file(&path),
                Err(_) => continue,
            };
            if result.is_ok() {
                removed = true;
            }
        }
        if removed {
            let _ = sync_directory(&generations);
        }
    }

    #[cfg(test)]
    fn publish_with_fault(
        &self,
        candidate: CandidateGeneration,
        fault: PublishFault,
    ) -> Result<GenerationPaths> {
        self.publish_inner(candidate, Some(fault))
    }
}

#[derive(Debug)]
pub struct DataRootLock {
    file: File,
    root: DataRoot,
}

impl DataRootLock {
    /// Prepares the locked root and reports a discarded active generation.
    pub fn prepare(&self) -> Result<Option<DiscardedGeneration>> {
        let discarded = self.root.discarded_generation();
        self.prepare_storage()?;
        Ok(discarded)
    }

    fn prepare_storage(&self) -> Result<()> {
        self.root.remove_abandoned_probes()?;
        self.root.prepare_locked()
    }
}

impl Drop for DataRootLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

#[derive(Debug)]
pub struct CandidateGeneration {
    pub id: String,
    pub staging_dir: PathBuf,
    pub index_dir: PathBuf,
    pub partitions_dir: PathBuf,
}

impl CandidateGeneration {
    pub fn manifest_path(&self) -> PathBuf {
        self.staging_dir.join("manifest.json")
    }

    pub fn layout_path(&self) -> PathBuf {
        self.staging_dir.join("layout.json")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationPaths {
    pub id: String,
    pub root: PathBuf,
    pub index_dir: PathBuf,
    pub partitions_dir: PathBuf,
    pub manifest_path: PathBuf,
    pub layout_path: PathBuf,
}

impl GenerationPaths {
    fn new(id: String, root: PathBuf) -> Self {
        Self {
            id,
            index_dir: root.join("index"),
            partitions_dir: root.join("partitions"),
            manifest_path: root.join("manifest.json"),
            layout_path: root.join("layout.json"),
            root,
        }
    }

    fn validate(&self) -> Result<()> {
        self.validated_layout().map(drop)
    }

    fn validated_layout(&self) -> Result<Option<GenerationLayout>> {
        self.require_present()?;
        let manifest = Manifest::load(&self.manifest_path)?;
        let layout = self.validate_indexes()?;
        for file in manifest.recorded_files().values() {
            match (&file.resource, &layout) {
                (None, None) => {}
                (Some(_), None) => {
                    return Err(Error::State(format!(
                        "desktop generation contains resource-scoped manifest entries: {}",
                        self.root.display()
                    )));
                }
                (None, Some(_)) => {
                    return Err(Error::State(format!(
                        "OpenClast manifest entry is missing its resource: {}",
                        file.path
                    )));
                }
                // An entry whose resource is absent from the layout is retained
                // source state whose content is deliberately withheld until the
                // registration can be verified and reindexed.
                (Some(resource), Some(_)) if resource.vault_id != file.vault_id => {
                    return Err(Error::State(format!(
                        "OpenClast manifest entry does not match its vault: {}",
                        file.path
                    )));
                }
                (Some(_), Some(_)) => {}
            }
        }
        Ok(layout)
    }

    fn require_present(&self) -> Result<()> {
        if !is_generation_id(&self.id) || !self.root.is_dir() {
            return Err(Error::State(format!(
                "generation is missing or invalid: {}",
                self.root.display()
            )));
        }
        Ok(())
    }

    /// Everything about a generation except its manifest rows.
    fn validate_indexes(&self) -> Result<Option<GenerationLayout>> {
        self.require_present()?;
        let has_desktop_index = self.index_dir.join("meta.json").is_file();
        let has_partition_layout = self.layout_path.is_file();
        match (has_desktop_index, has_partition_layout) {
            (true, false) => {
                validate_index_dir(&self.index_dir)?;
                Ok(None)
            }
            (false, true) => {
                let layout = GenerationLayout::load(&self.layout_path)?;
                for partition in &layout.partitions {
                    let index_dir = self
                        .partitions_dir
                        .join(&partition.partition_id)
                        .join("index");
                    let meta = index_dir.join("meta.json");
                    if !meta.is_file() {
                        return Err(Error::State(format!(
                            "generation partition is incomplete: {}",
                            meta.display()
                        )));
                    }
                    validate_index_dir(&index_dir)?;
                }
                Ok(Some(layout))
            }
            _ => Err(Error::State(format!(
                "generation is incomplete or has ambiguous profile state: {}",
                self.root.display()
            ))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct CurrentGeneration {
    layout_version: u32,
    index_format_version: u32,
    generation: String,
}

impl CurrentGeneration {
    fn has_supported_versions(&self) -> bool {
        self.layout_version == LAYOUT_VERSION && self.index_format_version == INDEX_FORMAT_VERSION
    }

    fn validate(&self) -> Result<()> {
        if !self.has_supported_versions() {
            return Err(Error::State(format!(
                "unsupported data layout: found layout={}, index={}; expected layout={LAYOUT_VERSION}, index={INDEX_FORMAT_VERSION}; run `kwiry index` to rebuild the disposable index",
                self.layout_version, self.index_format_version
            )));
        }
        if !is_generation_id(&self.generation) {
            return Err(Error::State(
                "invalid generation ID in current pointer".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
enum CurrentState {
    Valid(GenerationPaths),
    Incompatible,
    MissingOrInvalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublishFault {
    CandidateSynced,
    GenerationRenamed,
    PointerWritten,
}

fn inject_publish_fault(fault: Option<PublishFault>, step: PublishFault) -> Result<()> {
    if fault == Some(step) {
        return Err(Error::State(format!(
            "injected publication interruption after {step:?}"
        )));
    }
    Ok(())
}

pub(crate) const GENERATED_ID_BYTES: usize = 94;

fn generation_id() -> Result<String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| Error::State(format!("system clock before Unix epoch: {error}")))?
        .as_nanos();
    let sequence = GENERATION_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut random = [0_u8; 8];
    getrandom::fill(&mut random)
        .map_err(|error| Error::State(format!("could not generate generation ID: {error}")))?;
    let id = format!(
        "g-{nanos:039}-{:010}-{sequence:020}-{:020}",
        std::process::id(),
        u64::from_le_bytes(random)
    );
    debug_assert_eq!(id.len(), GENERATED_ID_BYTES);
    Ok(id)
}

fn is_generation_id(id: &str) -> bool {
    id.starts_with("g-") && !id.contains(['/', '\\']) && id != "g-" && id.len() <= 128
}

fn generation_order(id: &str) -> (u128, u64, &str) {
    let mut components = id.strip_prefix("g-").unwrap_or_default().split('-');
    let nanos = components
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or_default();
    let sequence = components
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or_default();
    (nanos, sequence, id)
}

fn validate_index_dir(index_dir: &Path) -> Result<()> {
    Index::open_in_dir(index_dir).map_err(|error| {
        Error::State(format!(
            "generation index is invalid at {}: {error}",
            index_dir.display()
        ))
    })?;
    Ok(())
}

/// Tantivy names every file of a segment `<32 hex digits>.<component>`, creates
/// it with `create_new`, and never opens it for writing again. Everything else
/// in an index directory (`meta.json`, `.managed.json`, lock files) is mutable
/// or locked by inode and must stay private to its generation.
fn is_segment_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.split_once('.'))
        .is_some_and(|(id, component)| {
            id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) && !component.is_empty()
        })
}

#[cfg(all(test, unix))]
thread_local! { static REFUSE_LINKS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

/// Shares one immutable segment file with the next generation instead of
/// copying it. `false` means the caller must copy: the filesystem has no hard
/// links or refused this one.
#[cfg(unix)]
fn link_segment(source: &Path, destination: &Path) -> bool {
    #[cfg(test)]
    if REFUSE_LINKS.get() {
        return false;
    }
    fs::hard_link(source, destination).is_ok()
}

/// Windows refuses to delete a file that is mapped through any of its names, so
/// a segment shared with the generation being served would keep every retired
/// generation on disk. Copy there.
#[cfg(not(unix))]
fn link_segment(_: &Path, _: &Path) -> bool {
    false
}

fn copy_tree_contents(source: &Path, destination: &Path, generation_root: bool) -> Result<()> {
    let metadata = fs::symlink_metadata(source).map_err(|error| io_error(source, error))?;
    if metadata.file_type().is_symlink() {
        return Err(Error::State(format!(
            "cannot clone symbolic link from derived state: {}",
            source.display()
        )));
    }
    if metadata.is_file() {
        if !(is_segment_file(source) && link_segment(source, destination)) {
            fs::copy(source, destination).map_err(|error| io_error(destination, error))?;
        }
        return Ok(());
    }
    if !metadata.is_dir() {
        return Err(Error::State(format!(
            "cannot clone unsupported derived-state entry: {}",
            source.display()
        )));
    }

    fs::create_dir_all(destination).map_err(|error| io_error(destination, error))?;
    let mut entries = fs::read_dir(source)
        .map_err(|error| io_error(source, error))?
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|error| io_error(source, error))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if generation_root && entry.file_name() == crate::partition::LABEL_SIDECAR {
            continue;
        }
        copy_tree_contents(&entry.path(), &destination.join(entry.file_name()), false)?;
    }
    Ok(())
}

fn probe_storage_semantics(root: &Path) -> Result<()> {
    let probe_id = generation_id()?;
    let probe_dir = root.join(format!(".storage-probe-{probe_id}"));
    let result = (|| -> Result<()> {
        fs::create_dir(&probe_dir).map_err(|error| io_error(&probe_dir, error))?;
        #[cfg(any(test, feature = "internal-storage-probe-test"))]
        inject_storage_probe_test_fault()?;

        let lock_path = probe_dir.join("lock");
        let first = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|error| io_error(&lock_path, error))?;
        first
            .try_lock_exclusive()
            .map_err(|error| io_error(&lock_path, error))?;
        let second = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|error| io_error(&lock_path, error))?;
        if second.try_lock_exclusive().is_ok() {
            return Err(Error::State(
                "exclusive locks are not enforced by the data-root filesystem".to_owned(),
            ));
        }

        let staging = probe_dir.join("staging");
        fs::create_dir(&staging).map_err(|error| io_error(&staging, error))?;
        let payload = staging.join("payload");
        fs::write(&payload, b"kwiry-storage-probe").map_err(|error| io_error(&payload, error))?;
        sync_tree(&staging)?;
        let complete = probe_dir.join("complete");
        fs::rename(&staging, &complete).map_err(|error| io_error(&complete, error))?;
        sync_directory(&probe_dir)?;

        let pointer = probe_dir.join("current.json");
        write_json_atomic(&pointer, &1_u8)?;
        write_json_atomic(&pointer, &2_u8)?;
        let value: u8 = read_json(&pointer)?;
        if value != 2 {
            return Err(Error::State(
                "atomic pointer replacement did not preserve the newest value".to_owned(),
            ));
        }
        Ok(())
    })();

    let _ = fs::remove_dir_all(&probe_dir);
    let _ = sync_directory(root);
    result.map_err(|error| Error::UnsuitableDataRoot {
        path: root.to_path_buf(),
        reason: error.to_string(),
    })
}

#[cfg(target_os = "linux")]
fn reject_known_network_filesystem(root: &Path) -> Result<()> {
    let Ok(canonical) = fs::canonicalize(root) else {
        return Ok(());
    };
    let Ok(mountinfo) = fs::read_to_string("/proc/self/mountinfo") else {
        return Ok(());
    };
    let Some(filesystem) = filesystem_for_path(&canonical, &mountinfo) else {
        return Ok(());
    };
    if is_known_network_filesystem(&filesystem) {
        return Err(Error::UnsuitableDataRoot {
            path: root.to_path_buf(),
            reason: format!(
                "filesystem type {filesystem} is not supported for derived state; use machine-local or local-block storage"
            ),
        });
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn filesystem_for_path(path: &Path, mountinfo: &str) -> Option<String> {
    mountinfo
        .lines()
        .filter_map(|line| {
            let (mount, filesystem) = line.split_once(" - ")?;
            let mount_point = mount.split_whitespace().nth(4)?;
            let mount_point = PathBuf::from(decode_mount_path(mount_point));
            let filesystem = filesystem.split_whitespace().next()?.to_owned();
            path.starts_with(&mount_point)
                .then_some((mount_point.components().count(), filesystem))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, filesystem)| filesystem)
}

#[cfg(any(target_os = "linux", test))]
fn decode_mount_path(value: &str) -> String {
    value
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

#[cfg(any(target_os = "linux", test))]
fn is_known_network_filesystem(filesystem: &str) -> bool {
    matches!(
        filesystem,
        "9p" | "cifs" | "drvfs" | "fuse.sshfs" | "nfs" | "nfs4" | "smb3" | "sshfs"
    )
}

#[cfg(windows)]
fn reject_known_network_filesystem(root: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Prefix};
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;

    let canonical = fs::canonicalize(root).map_err(|error| io_error(root, error))?;
    let drive_root = match canonical.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                Some(PathBuf::from(format!("{}:\\", char::from(letter))))
            }
            Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _) => None,
            _ => Some(canonical.clone()),
        },
        _ => Some(canonical.clone()),
    };
    let remote = match drive_root {
        None => true,
        Some(drive_root) => {
            let mut wide: Vec<u16> = drive_root.as_os_str().encode_wide().collect();
            wide.push(0);
            unsafe { GetDriveTypeW(wide.as_ptr()) == DRIVE_REMOTE }
        }
    };
    if remote {
        return Err(Error::UnsuitableDataRoot {
            path: root.to_path_buf(),
            reason: "network drives are not supported for derived state; use machine-local or local-block storage".to_owned(),
        });
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn reject_known_network_filesystem(root: &Path) -> Result<()> {
    use std::ffi::{CStr, CString};
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;

    let canonical = fs::canonicalize(root).map_err(|error| io_error(root, error))?;
    let encoded =
        CString::new(canonical.as_os_str().as_bytes()).map_err(|_| Error::UnsuitableDataRoot {
            path: root.to_path_buf(),
            reason: "data-root path contains an embedded NUL byte".to_owned(),
        })?;
    let mut statistics = MaybeUninit::<libc::statfs>::zeroed();
    if unsafe { libc::statfs(encoded.as_ptr(), statistics.as_mut_ptr()) } != 0 {
        return Err(io_error(root, std::io::Error::last_os_error()));
    }
    let statistics = unsafe { statistics.assume_init() };
    if statistics.f_flags & libc::MNT_LOCAL as u32 == 0 {
        let filesystem =
            unsafe { CStr::from_ptr(statistics.f_fstypename.as_ptr()) }.to_string_lossy();
        return Err(Error::UnsuitableDataRoot {
            path: root.to_path_buf(),
            reason: format!(
                "filesystem type {filesystem} is not local; use machine-local or local-block storage"
            ),
        });
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn reject_known_network_filesystem(_root: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn complete_desktop_candidate(root: &DataRoot) -> CandidateGeneration {
        let candidate = root.create_candidate().unwrap();
        let schema = tantivy::schema::Schema::builder().build();
        Index::create_in_dir(&candidate.index_dir, schema).unwrap();
        Manifest::default()
            .save(&candidate.manifest_path())
            .unwrap();
        candidate
    }

    fn publish_complete_desktop(root: &DataRoot) -> GenerationPaths {
        root.publish(complete_desktop_candidate(root)).unwrap()
    }

    /// A core-identity mismatch discards the whole generation, and the rebuild
    /// that follows is far larger than a per-format eviction — so it must not
    /// be the quieter of the two. The refusal message was produced and then
    /// thrown away by the classification; `prepare` hands it back.
    #[test]
    fn prepare_reports_the_generation_it_discarded_and_why() {
        let temporary = tempdir().unwrap();
        let root = DataRoot::new(temporary.path());
        let active = {
            let _lock = root.acquire_writer_lock().unwrap();
            publish_complete_desktop(&root)
        };
        let mut document: serde_json::Value =
            serde_json::from_slice(&fs::read(&active.manifest_path).unwrap()).unwrap();
        document["chunking_version"] = serde_json::json!(crate::model::CHUNKING_VERSION + 1);
        fs::write(
            &active.manifest_path,
            serde_json::to_vec_pretty(&document).unwrap(),
        )
        .unwrap();

        let discarded = root.prepare().unwrap().expect("a discard must be reported");
        assert_eq!(discarded.generation.as_deref(), Some(active.id.as_str()));
        assert!(discarded.reason.contains("chunking="), "{discarded:?}");
        assert!(discarded.reason.contains("kwiry index"), "{discarded:?}");
        // And it really was discarded, not merely described.
        assert!(root.active().unwrap().is_none());
    }

    /// A usable generation is reported as nothing at all: a rebuild that is not
    /// happening must not be announced.
    #[test]
    fn prepare_reports_nothing_for_a_usable_generation() {
        let temporary = tempdir().unwrap();
        let root = DataRoot::new(temporary.path());
        {
            let _lock = root.acquire_writer_lock().unwrap();
            publish_complete_desktop(&root);
        }
        assert_eq!(root.prepare().unwrap(), None);
        assert!(root.active().unwrap().is_some());
        // Nor is an empty root a discard.
        let empty = tempdir().unwrap();
        assert_eq!(DataRoot::new(empty.path()).prepare().unwrap(), None);
    }

    #[test]
    fn writer_lock_is_exclusive_and_storage_probe_is_cleaned_up() {
        let temporary = tempdir().unwrap();
        fs::create_dir(temporary.path().join(".storage-probe-abandoned")).unwrap();
        let root = DataRoot::new(temporary.path());
        let _lock = root.acquire_writer_lock().unwrap();
        assert!(matches!(
            root.acquire_writer_lock(),
            Err(Error::LockHeld(_))
        ));
        assert!(fs::read_dir(temporary.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".storage-probe-")
        }));
    }

    #[test]
    fn native_local_data_root_passes_platform_suitability_and_storage_probes() {
        let temporary = tempdir().unwrap();
        let root = DataRoot::new(temporary.path());

        root.prepare().unwrap();

        assert!(temporary.path().join("generations").is_dir());
        assert!(temporary.path().join("daemon.lock").is_file());
        assert!(fs::read_dir(temporary.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".storage-probe-")
        }));
    }

    #[test]
    fn storage_probe_checkpoint_failure_is_observed_and_cleaned_up() {
        let temporary = tempdir().unwrap();
        let root = DataRoot::new(temporary.path());
        STORAGE_PROBE_TEST_FAULT.with(|fault| fault.set(true));

        let error = root.prepare().unwrap_err();

        assert!(matches!(
            error,
            Error::UnsuitableDataRoot { ref reason, .. }
                if reason.contains("injected storage-probe checkpoint failure")
        ));
        assert!(fs::read_dir(temporary.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".storage-probe-")
        }));
    }

    #[test]
    fn native_writer_lock_is_exclusive_across_processes() {
        const CHILD_ROOT: &str = "KWIRY_TEST_WRITER_LOCK_CHILD_ROOT";
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            assert!(matches!(
                DataRoot::new(root).acquire_writer_lock(),
                Err(Error::LockHeld(_))
            ));
            return;
        }

        let temporary = tempdir().unwrap();
        let root = DataRoot::new(temporary.path());
        let _lock = root.acquire_writer_lock().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("generation::tests::native_writer_lock_is_exclusive_across_processes")
            .arg("--nocapture")
            .env(CHILD_ROOT, temporary.path())
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "child lock assertion failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn incompatible_index_pointer_is_rejected_without_mutation() {
        let temporary = tempdir().unwrap();
        let current_path = temporary.path().join("current.json");
        let source = r#"{"layout_version":2,"index_format_version":10,"generation":"old"}"#;
        fs::write(&current_path, source).unwrap();
        let root = DataRoot::new(temporary.path());

        let error = root.active().unwrap_err();
        assert!(error.to_string().contains("found layout=2, index=10"));
        assert!(error.to_string().contains(&format!(
            "expected layout={LAYOUT_VERSION}, index={INDEX_FORMAT_VERSION}"
        )));
        assert!(error.to_string().contains("kwiry index"));
        assert_eq!(fs::read_to_string(current_path).unwrap(), source);
    }

    #[test]
    fn incompatible_layout_pointer_is_rejected_without_mutation() {
        let temporary = tempdir().unwrap();
        let current_path = temporary.path().join("current.json");
        let source = format!(
            r#"{{"layout_version":1,"index_format_version":{INDEX_FORMAT_VERSION},"generation":"old"}}"#
        );
        fs::write(&current_path, &source).unwrap();
        let root = DataRoot::new(temporary.path());

        let error = root.active().unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("found layout=1, index={INDEX_FORMAT_VERSION}"))
        );
        assert!(error.to_string().contains(&format!(
            "expected layout={LAYOUT_VERSION}, index={INDEX_FORMAT_VERSION}"
        )));
        assert!(error.to_string().contains("kwiry index"));
        assert_eq!(fs::read_to_string(current_path).unwrap(), source);
    }

    #[test]
    fn legacy_index_requires_an_explicit_rebuild() {
        let temporary = tempdir().unwrap();
        let meta_path = temporary.path().join("meta.json");
        fs::write(&meta_path, "{}").unwrap();
        let root = DataRoot::new(temporary.path());

        let error = root.active_or_legacy_index().unwrap_err();
        assert!(error.to_string().contains("legacy index layout"));
        assert!(
            error
                .to_string()
                .contains(&format!("expected index format {INDEX_FORMAT_VERSION}"))
        );
        assert!(error.to_string().contains("kwiry index"));
        assert_eq!(fs::read_to_string(meta_path).unwrap(), "{}");
    }

    #[test]
    fn publication_fault_before_rename_leaves_previous_generation_active() {
        let temporary = tempdir().unwrap();
        let root = DataRoot::new(temporary.path());
        let _lock = root.acquire_writer_lock().unwrap();
        let previous = publish_complete_desktop(&root);
        let candidate = complete_desktop_candidate(&root);

        assert!(
            root.publish_with_fault(candidate, PublishFault::CandidateSynced)
                .is_err()
        );
        root.prepare_locked().unwrap();

        assert_eq!(root.active().unwrap().unwrap().id, previous.id);
        assert!(
            fs::read_dir(temporary.path().join("generations"))
                .unwrap()
                .all(|entry| !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".staging-"))
        );
    }

    #[test]
    fn publication_fault_after_rename_keeps_valid_previous_pointer() {
        let temporary = tempdir().unwrap();
        let root = DataRoot::new(temporary.path());
        let _lock = root.acquire_writer_lock().unwrap();
        let previous = publish_complete_desktop(&root);
        let candidate = complete_desktop_candidate(&root);

        assert!(
            root.publish_with_fault(candidate, PublishFault::GenerationRenamed)
                .is_err()
        );
        root.prepare_locked().unwrap();

        assert_eq!(root.active().unwrap().unwrap().id, previous.id);
    }

    #[test]
    fn publication_fault_after_pointer_write_selects_new_generation() {
        let temporary = tempdir().unwrap();
        let root = DataRoot::new(temporary.path());
        let _lock = root.acquire_writer_lock().unwrap();
        let previous = publish_complete_desktop(&root);
        let candidate = complete_desktop_candidate(&root);
        let candidate_id = candidate.id.clone();

        assert!(
            root.publish_with_fault(candidate, PublishFault::PointerWritten)
                .is_err()
        );
        root.prepare_locked().unwrap();

        let active = root.active().unwrap().unwrap();
        assert_eq!(active.id, candidate_id);
        assert_ne!(active.id, previous.id);
    }

    #[test]
    fn native_publication_fault_instrument_proves_each_recovery_boundary() {
        for (fault, candidate_becomes_active) in [
            (PublishFault::CandidateSynced, false),
            (PublishFault::GenerationRenamed, false),
            (PublishFault::PointerWritten, true),
        ] {
            let temporary = tempdir().unwrap();
            let root = DataRoot::new(temporary.path());
            let _lock = root.acquire_writer_lock().unwrap();
            let previous = publish_complete_desktop(&root);
            let candidate = complete_desktop_candidate(&root);
            let candidate_id = candidate.id.clone();

            let error = root.publish_with_fault(candidate, fault).unwrap_err();
            assert!(error.to_string().contains(&format!(
                "injected publication interruption after {fault:?}"
            )));
            root.prepare_locked().unwrap();

            let active = root.active().unwrap().unwrap();
            let expected = if candidate_becomes_active {
                &candidate_id
            } else {
                &previous.id
            };
            assert_eq!(&active.id, expected, "recovery mismatch after {fault:?}");
        }
    }

    #[test]
    fn missing_pointer_recovers_newest_complete_generation() {
        let temporary = tempdir().unwrap();
        let root = DataRoot::new(temporary.path());
        let _lock = root.acquire_writer_lock().unwrap();
        let first = publish_complete_desktop(&root);
        let second = publish_complete_desktop(&root);
        fs::remove_file(temporary.path().join("current.json")).unwrap();

        root.prepare_locked().unwrap();

        let active = root.active().unwrap().unwrap();
        assert_eq!(active.id, second.id);
        assert_ne!(active.id, first.id);
    }

    #[test]
    fn corrupt_pointer_recovers_valid_predecessor() {
        let temporary = tempdir().unwrap();
        let root = DataRoot::new(temporary.path());
        let _lock = root.acquire_writer_lock().unwrap();
        let valid = publish_complete_desktop(&root);
        fs::write(temporary.path().join("current.json"), "not-json").unwrap();
        let incomplete = temporary
            .path()
            .join("generations/g-999999999999999999999999999999");
        fs::create_dir_all(incomplete.join("index")).unwrap();

        root.prepare_locked().unwrap();

        assert_eq!(root.active().unwrap().unwrap().id, valid.id);
    }

    #[test]
    fn invalid_current_generation_recovers_a_valid_predecessor() {
        let temporary = tempdir().unwrap();
        let root = DataRoot::new(temporary.path());
        let _lock = root.acquire_writer_lock().unwrap();
        let valid = publish_complete_desktop(&root);
        let invalid = complete_desktop_candidate(&root);
        fs::write(invalid.index_dir.join("meta.json"), "not-json").unwrap();
        let invalid_id = invalid.id.clone();
        let invalid_root = temporary.path().join("generations").join(&invalid_id);
        fs::rename(invalid.staging_dir, invalid_root).unwrap();
        write_json_atomic(
            &temporary.path().join("current.json"),
            &CurrentGeneration {
                layout_version: LAYOUT_VERSION,
                index_format_version: INDEX_FORMAT_VERSION,
                generation: invalid_id,
            },
        )
        .unwrap();

        root.prepare_locked().unwrap();

        assert_eq!(root.active().unwrap().unwrap().id, valid.id);
    }

    #[test]
    fn retains_active_generation_and_two_predecessors() {
        let temporary = tempdir().unwrap();
        let root = DataRoot::new(temporary.path());
        let _lock = root.acquire_writer_lock().unwrap();
        let mut published = Vec::new();
        for _ in 0..5 {
            published.push(publish_complete_desktop(&root).id);
        }

        let retained: BTreeSet<_> = fs::read_dir(temporary.path().join("generations"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| is_generation_id(name))
            .collect();
        let expected: BTreeSet<_> = published.into_iter().rev().take(3).collect();
        assert_eq!(retained, expected);
    }

    #[test]
    fn candidate_clone_is_independent_of_the_active_generation() {
        let temporary = tempdir().unwrap();
        let root = DataRoot::new(temporary.path());
        let _lock = root.acquire_writer_lock().unwrap();
        let candidate = complete_desktop_candidate(&root);
        fs::write(candidate.index_dir.join("segment"), "original").unwrap();
        let active = root.publish(candidate).unwrap();

        let clone = root.create_candidate_from(&active).unwrap();
        fs::write(clone.index_dir.join("segment"), "changed").unwrap();

        assert_eq!(
            fs::read_to_string(active.index_dir.join("segment")).unwrap(),
            "original"
        );
        assert_eq!(
            fs::read_to_string(clone.index_dir.join("segment")).unwrap(),
            "changed"
        );
    }

    const SEGMENT: &str = "0123456789abcdef0123456789abcdef.store";

    #[test]
    fn only_segment_files_are_shared() {
        for (name, shared) in [
            (SEGMENT, true),
            ("0123456789abcdef0123456789abcdef.12.del", true),
            ("meta.json", false),
            (".managed.json", false),
            (".tantivy-writer.lock", false),
            ("0123456789abcdef0123456789abcdef", false),
            ("0123456789abcdef0123456789abcdeg.store", false),
        ] {
            assert_eq!(is_segment_file(Path::new(name)), shared, "{name}");
        }
    }

    /// A shared file is one inode under two names. Removing or replacing either
    /// name must leave the other generation's bytes alone, and a filesystem that
    /// refuses links must end with the same contents by copying.
    #[cfg(unix)]
    #[test]
    fn segments_are_linked_or_copied_with_identical_contents() {
        use std::os::unix::fs::MetadataExt;
        for refuse in [false, true] {
            let temporary = tempdir().unwrap();
            let root = DataRoot::new(temporary.path());
            let _lock = root.acquire_writer_lock().unwrap();
            let candidate = complete_desktop_candidate(&root);
            fs::write(candidate.index_dir.join(SEGMENT), "immutable").unwrap();
            let active = root.publish(candidate).unwrap();

            REFUSE_LINKS.set(refuse);
            let clone = root.create_candidate_from(&active);
            REFUSE_LINKS.set(false);
            let clone = clone.unwrap();
            let inode = |dir: &Path, name: &str| fs::metadata(dir.join(name)).unwrap().ino();
            assert_eq!(
                inode(&active.index_dir, SEGMENT) == inode(&clone.index_dir, SEGMENT),
                !refuse
            );
            assert_ne!(
                inode(&active.index_dir, "meta.json"),
                inode(&clone.index_dir, "meta.json")
            );
            assert_eq!(
                fs::read(clone.index_dir.join(SEGMENT)).unwrap(),
                b"immutable"
            );
            fs::remove_file(clone.index_dir.join(SEGMENT)).unwrap();
            assert_eq!(
                fs::read(active.index_dir.join(SEGMENT)).unwrap(),
                b"immutable"
            );
        }
    }

    /// The per-process memo may not hide a manifest that changed on disk.
    #[test]
    fn a_checked_manifest_that_changes_is_checked_again() {
        let temporary = tempdir().unwrap();
        let root = DataRoot::new(temporary.path());
        let _lock = root.acquire_writer_lock().unwrap();
        let first = publish_complete_desktop(&root);
        let second = publish_complete_desktop(&root);
        assert_eq!(root.valid_generations().unwrap().len(), 2);
        fs::write(&first.manifest_path, "not-json").unwrap();
        assert_eq!(
            root.valid_generations().unwrap(),
            std::slice::from_ref(&second)
        );
        fs::write(&second.manifest_path, "not-json").unwrap();
        assert!(root.create_candidate_from(&second).is_err());
    }

    #[test]
    fn incomplete_partition_generation_is_rejected() {
        let temporary = tempdir().unwrap();
        let root = DataRoot::new(temporary.path());
        let candidate = root.create_candidate().unwrap();
        let resource = crate::model::ResourceKey::new("tenant", "vault", "room");
        GenerationLayout::openclast([resource])
            .unwrap()
            .save(&candidate.layout_path())
            .unwrap();
        Manifest::default()
            .save(&candidate.manifest_path())
            .unwrap();

        let error = root.publish(candidate).unwrap_err();
        assert!(error.to_string().contains("partition is incomplete"));
        assert!(root.active().unwrap().is_none());
    }

    #[test]
    fn network_filesystem_type_decision_logic_is_platform_independent() {
        for filesystem in [
            "9p",
            "cifs",
            "drvfs",
            "fuse.sshfs",
            "nfs",
            "nfs4",
            "smb3",
            "sshfs",
        ] {
            assert!(is_known_network_filesystem(filesystem));
        }
        for filesystem in ["btrfs", "ext4", "overlay", "tmpfs", "xfs"] {
            assert!(!is_known_network_filesystem(filesystem));
        }
    }

    #[test]
    fn mountinfo_decision_logic_uses_deepest_mount_and_decodes_paths() {
        let mountinfo = concat!(
            "1 0 0:1 / / rw - ext4 /dev/root rw\n",
            "2 1 0:2 / /mnt/shared\\040notes rw - cifs //server/share rw\n",
        );
        assert_eq!(
            filesystem_for_path(Path::new("/mnt/shared notes/vault"), mountinfo),
            Some("cifs".to_owned())
        );
        assert_eq!(
            filesystem_for_path(Path::new("/tmp/kwiry"), mountinfo),
            Some("ext4".to_owned())
        );
    }

    #[cfg(windows)]
    fn assert_windows_network_root_is_rejected(path: &Path) {
        let error = reject_known_network_filesystem(path).unwrap_err();
        assert!(matches!(
            error,
            Error::UnsuitableDataRoot { ref reason, .. }
                if reason.contains("network drives are not supported")
        ));
    }

    #[cfg(windows)]
    #[test]
    fn windows_local_temp_directory_exercises_drive_type_classification() {
        let temporary = tempdir().unwrap();
        reject_known_network_filesystem(temporary.path()).unwrap();
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires KWIRY_TEST_WINDOWS_UNC_ROOT on an accessible UNC share"]
    fn windows_unc_prefix_is_rejected_on_a_real_share() {
        use std::path::{Component, Prefix};

        let base = PathBuf::from(
            std::env::var_os("KWIRY_TEST_WINDOWS_UNC_ROOT").expect(
                "KWIRY_TEST_WINDOWS_UNC_ROOT is required when this ignored native validation test is explicitly run",
            ),
        );
        assert!(
            matches!(
                base.components().next(),
                Some(Component::Prefix(prefix))
                    if matches!(prefix.kind(), Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _))
            ),
            "KWIRY_TEST_WINDOWS_UNC_ROOT must be a UNC path, got {}",
            base.display()
        );
        let temporary = tempfile::Builder::new()
            .prefix("kwiry-platform-validation-")
            .tempdir_in(&base)
            .unwrap_or_else(|error| {
                panic!(
                    "could not create a validation directory in {}: {error}",
                    base.display()
                )
            });

        assert_windows_network_root_is_rejected(temporary.path());
    }

    #[cfg(windows)]
    fn windows_drive_type(path: &Path) -> (PathBuf, u32) {
        use std::os::windows::ffi::OsStrExt;
        use std::path::{Component, Prefix};
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;

        let canonical = fs::canonicalize(path).unwrap();
        let drive_root = match canonical.components().next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                    PathBuf::from(format!("{}:\\", char::from(letter)))
                }
                kind => panic!(
                    "mapped-drive validation canonicalized to non-drive prefix {kind:?}: {}",
                    canonical.display()
                ),
            },
            _ => panic!(
                "mapped-drive validation canonicalized without a Windows prefix: {}",
                canonical.display()
            ),
        };
        let mut wide: Vec<u16> = drive_root.as_os_str().encode_wide().collect();
        wide.push(0);
        let drive_type = unsafe { GetDriveTypeW(wide.as_ptr()) };
        (canonical, drive_type)
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires KWIRY_TEST_WINDOWS_REMOTE_DRIVE_ROOT on a mapped network drive"]
    fn windows_drive_remote_is_rejected_on_a_mapped_drive() {
        use std::path::{Component, Prefix};
        use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;

        let base = PathBuf::from(
            std::env::var_os("KWIRY_TEST_WINDOWS_REMOTE_DRIVE_ROOT").expect(
                "KWIRY_TEST_WINDOWS_REMOTE_DRIVE_ROOT is required when this ignored native validation test is explicitly run",
            ),
        );
        assert!(
            matches!(
                base.components().next(),
                Some(Component::Prefix(prefix))
                    if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            ),
            "KWIRY_TEST_WINDOWS_REMOTE_DRIVE_ROOT must be a drive-letter path, got {}",
            base.display()
        );
        let temporary = tempfile::Builder::new()
            .prefix("kwiry-platform-validation-")
            .tempdir_in(&base)
            .unwrap_or_else(|error| {
                panic!(
                    "could not create a validation directory in {}: {error}",
                    base.display()
                )
            });
        let (canonical, drive_type) = windows_drive_type(temporary.path());
        assert!(
            matches!(
                canonical.components().next(),
                Some(Component::Prefix(prefix))
                    if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            ),
            "mapped-drive temporary directory canonicalized away from a drive prefix: {}",
            canonical.display()
        );
        assert_eq!(
            drive_type,
            DRIVE_REMOTE,
            "GetDriveTypeW did not classify {} as DRIVE_REMOTE",
            canonical.display()
        );

        assert_windows_network_root_is_rejected(temporary.path());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_local_temp_directory_exercises_statfs_mnt_local() {
        let temporary = tempdir().unwrap();
        reject_known_network_filesystem(temporary.path()).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires KWIRY_TEST_MACOS_NETWORK_ROOT on a mount without MNT_LOCAL"]
    fn macos_nonlocal_mount_is_rejected() {
        let base = PathBuf::from(
            std::env::var_os("KWIRY_TEST_MACOS_NETWORK_ROOT").expect(
                "KWIRY_TEST_MACOS_NETWORK_ROOT is required when this ignored native validation test is explicitly run",
            ),
        );
        let temporary = tempfile::Builder::new()
            .prefix("kwiry-platform-validation-")
            .tempdir_in(&base)
            .unwrap_or_else(|error| {
                panic!(
                    "could not create a validation directory in {}: {error}",
                    base.display()
                )
            });
        let error = reject_known_network_filesystem(temporary.path()).unwrap_err();
        assert!(matches!(
            error,
            Error::UnsuitableDataRoot { ref reason, .. }
                if reason.contains("is not local")
        ));
    }
}
