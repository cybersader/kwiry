//! The holder directory and its single, fsynced writer (v2 Part I §3.4
//! rule 6, §3.7; Annex K.2 §13 "Holder state" and "Keys").
//!
//! The directory lives next to the operator configuration and never inside
//! a disposable data or index directory. It holds:
//!
//! ```text
//! holder.key         Ed25519 private JWK (0600)
//! holder.json        enrollment: holder id, kind, issuer, pinned authority keys
//! holder-state.json  high-water, last list ref, grow-only tombstones, the
//!                    reset flag, and the engine profile's section (S.4, S.6)
//! holder.lock        flock held by the one writer for its whole lifetime
//! ```
//!
//! Every file is replaced whole: temporary file, write, fsync, rename, fsync
//! the directory. A failed commit leaves the previous durable state in force
//! and the in-memory copy unchanged. The state only ever refuses: no field
//! can authorise serving, building or deleting.

use crate::clock::Clock;
use crate::engine::{EngineState, PinPair};
use crate::keys::PinnedKeys;
use crate::obligations::ObligationBook;
use crate::reserve::DiskReserve;
use crate::wire::{ListRef, Rev};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const KEY_FILE: &str = "holder.key";
pub const ENROLLMENT_FILE: &str = "holder.json";
pub const STATE_FILE: &str = "holder-state.json";
pub const LOCK_FILE: &str = "holder.lock";

pub const STATE_SCHEMA: &str = "holdings-holder-state/1";
pub const ENROLLMENT_SCHEMA: &str = "holdings-holder/1";
/// Holder-state backups older than this are refused on recovery.
pub const DEFAULT_RETENTION_WINDOW_SECONDS: u64 = 30 * 24 * 3600;

/// Durable file replacement. Production uses [`FsIo`]; tests inject faults.
pub trait DurableIo: Send {
    fn write_atomic(&self, dir: &Path, name: &str, bytes: &[u8]) -> Result<(), WriteFailure>;

    /// Removes a file and syncs its directory; a missing file is success.
    fn remove(&self, dir: &Path, name: &str) -> io::Result<()> {
        match fs::remove_file(dir.join(name)) {
            Ok(()) => sync_dir(dir),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// A failed durable replacement. `replaced` is true when the rename already
/// happened (only the directory fsync failed): the file may now hold the new
/// bytes even though the write never became durable.
#[derive(Debug)]
pub struct WriteFailure {
    pub replaced: bool,
    pub error: io::Error,
}

impl WriteFailure {
    pub fn before_rename(error: io::Error) -> Self {
        Self {
            replaced: false,
            error,
        }
    }
}

impl From<WriteFailure> for io::Error {
    fn from(failure: WriteFailure) -> Self {
        failure.error
    }
}

pub struct FsIo;

#[cfg(unix)]
fn private_options() -> OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    options
}

#[cfg(not(unix))]
fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    options
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no durable directory sync on this platform",
        ))
    }
}

/// Holder state relies on directory fsync to order its writes (the cleared
/// record before its seal, a rename before the next write). Platforms
/// without a real directory sync are refused rather than given a weaker
/// guarantee.
pub fn require_directory_sync(available: bool) -> Result<(), DirError> {
    if available {
        Ok(())
    } else {
        Err(DirError::NoDirectorySync)
    }
}

/// Whether this build has a real directory sync.
pub const DIRECTORY_SYNC: bool = cfg!(unix);

impl DurableIo for FsIo {
    fn write_atomic(&self, dir: &Path, name: &str, bytes: &[u8]) -> Result<(), WriteFailure> {
        let suffix = crate::b64::random_token(9)
            .map_err(|e| WriteFailure::before_rename(io::Error::other(e.to_string())))?;
        let temporary = dir.join(format!(".{name}.{suffix}.tmp"));
        let staged = (|| {
            let mut file = private_options().open(&temporary)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, dir.join(name))
        })();
        if let Err(error) = staged {
            let _ = fs::remove_file(&temporary);
            return Err(WriteFailure::before_rename(error));
        }
        sync_dir(dir).map_err(|error| WriteFailure {
            replaced: true,
            error,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DirError {
    #[error("holder directory unusable: {0}")]
    Io(#[from] io::Error),
    #[error("holder directory overlaps a data or index directory")]
    Overlap,
    #[error("this platform has no durable directory sync; holder state is refused")]
    NoDirectorySync,
    #[error("another process holds the holder lock")]
    LockHeld,
}

/// An opened holder directory with its exclusive lock held.
pub struct HolderDir {
    root: PathBuf,
    lock: File,
}

impl Drop for HolderDir {
    /// Closing alone leaves the lock held while a child process being started
    /// still has its copy of the descriptor.
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.lock);
    }
}

impl HolderDir {
    /// Opens (creating with mode 0700 if needed) the holder directory and takes
    /// its exclusive lock. `forbidden` are the data and index directories: the
    /// holder directory may neither sit inside nor contain any of them.
    pub fn open(path: &Path, forbidden: &[&Path]) -> Result<Self, DirError> {
        require_directory_sync(DIRECTORY_SYNC)?;
        if !path.exists() {
            create_private_dir(path)?;
        }
        let root = Self::checked_root(path)?;
        for other in forbidden {
            let other = match fs::canonicalize(other) {
                Ok(canonical) => canonical,
                Err(error) if error.kind() == io::ErrorKind::NotFound => other.to_path_buf(),
                Err(error) => return Err(error.into()),
            };
            if root.starts_with(&other) || other.starts_with(&root) {
                return Err(DirError::Overlap);
            }
        }
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join(LOCK_FILE))?;
        fs2::FileExt::try_lock_exclusive(&lock).map_err(|_| DirError::LockHeld)?;
        Ok(Self { root, lock })
    }

    /// Resolves and checks an existing holder directory without creating or
    /// locking it. Use the returned path for subsequent holder I/O.
    pub fn checked_root(path: &Path) -> io::Result<PathBuf> {
        let root = fs::canonicalize(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            let metadata = fs::symlink_metadata(&root)?;
            if !metadata.is_dir()
                || !holder_dir_is_private(
                    metadata.uid(),
                    metadata.mode(),
                    rustix::process::geteuid().as_raw(),
                )
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unsafe holder directory permissions: the directory must be owned by the current user and not group- or other-writable",
                ));
            }
        }
        Ok(root)
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    pub fn file(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// Reads a holder file; `Ok(None)` when it does not exist.
    pub fn read(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        check_side_file_name(name)?;
        match fs::read(self.file(name)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

#[cfg(unix)]
fn holder_dir_is_private(owner: u32, mode: u32, effective_uid: u32) -> bool {
    owner == effective_uid && mode & 0o022 == 0
}

// Protocol-owned names are portable ASCII filename components. Validate at
// the I/O boundary as well as where persisted digests are deserialized.
fn check_side_file_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name.ends_with('.')
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid holder side-file name",
        ));
    }
    Ok(())
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tombstone {
    pub resource_id: String,
    pub resource_kind: String,
    pub holding_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HolderState {
    pub schema: String,
    pub holder_id: String,
    pub committed_at_ms: i64,
    pub high_water: Option<Rev>,
    pub last_list_ref: Option<ListRef>,
    /// Set by trust on first use; cleared only by a current-epoch status
    /// receipt for a report carrying `holder_state: "reset"` (`status`).
    pub reset_pending: bool,
    pub tombstones: BTreeSet<Tombstone>,
    /// v2 H.40: a list request got `400`/`413` and no list has applied
    /// since. The alert survives restarts.
    pub list_request_invalid: bool,
    /// Engine-profile fields; default for every other holder.
    pub engine: EngineState,
    /// Obligation report channels, purge progress and uncertain attempts.
    #[serde(default)]
    pub obligations: ObligationBook,
    /// The status report channel, release instructions and the manifest
    /// index (v2 §11).
    #[serde(default)]
    pub status: crate::status::StatusBook,
    /// Reserve files this holder created, by name: the nonce in each file's
    /// header is the only proof that a file is the holder's own.
    #[serde(default)]
    pub reserves: std::collections::BTreeMap<String, crate::reserve::ReserveRecord>,
}

impl HolderState {
    pub fn fresh(holder_id: &str, reset_pending: bool) -> Self {
        Self {
            schema: STATE_SCHEMA.to_owned(),
            holder_id: holder_id.to_owned(),
            committed_at_ms: 0,
            high_water: None,
            last_list_ref: None,
            reset_pending,
            tombstones: BTreeSet::new(),
            list_request_invalid: false,
            engine: EngineState::default(),
            obligations: ObligationBook::default(),
            status: crate::status::StatusBook::default(),
            reserves: std::collections::BTreeMap::new(),
        }
    }

    pub fn is_tombstoned(&self, resource_id: &str) -> bool {
        self.tombstones.iter().any(|t| t.resource_id == resource_id)
    }

    /// Parses a state file, refusing unknown fields and other schemas.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let value = crate::strict_json::parse(bytes).map_err(|e| e.to_string())?;
        let state: Self = serde_json::from_value(value).map_err(|e| e.to_string())?;
        if state.schema != STATE_SCHEMA {
            return Err(format!("unsupported schema {:?}", state.schema));
        }
        Ok(state)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Enrollment {
    pub schema: String,
    pub holder_id: String,
    pub holder_kind: String,
    /// Authority issuer and request audience, `https://…/v1`.
    pub issuer: String,
    /// RFC 7638 thumbprint of the enrolled holder key.
    pub holder_jkt: String,
    pub pinned: PinnedKeys,
    pub retention_window_seconds: u64,
    pub initialized_at_ms: i64,
}

impl Enrollment {
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let value = crate::strict_json::parse(bytes).map_err(|e| e.to_string())?;
        let enrollment: Self = serde_json::from_value(value).map_err(|e| e.to_string())?;
        if enrollment.schema != ENROLLMENT_SCHEMA {
            return Err(format!("unsupported schema {:?}", enrollment.schema));
        }
        if !crate::grammar::holder_id(&enrollment.holder_id) {
            return Err("holder_id".into());
        }
        Ok(enrollment)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error("holder-state write failed: {0}")]
    Io(#[from] io::Error),
    #[error("mutation refused: {0}")]
    Refused(&'static str),
    /// An earlier failure after a rename left the file possibly ahead of
    /// memory, and rewriting the committed state has not succeeded yet.
    /// v2 H.45: the holder fail-stopped; no lifecycle write runs again in
    /// this process.
    #[error("holder state unwritable: the holder fail-stopped")]
    Unwritable,
}

/// What the disk reserve did for a write (Annex K.1 K2, K2x).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReserveUse {
    /// A write got `ENOSPC`, consumed reserve bytes and succeeded on retry.
    Used,
    /// A write got `ENOSPC` and the reserve could not cover it.
    Exhausted,
}

/// What one admitted list adds to durable state (row A1).
pub struct ApplyMutation {
    pub rev: Rev,
    pub tombstones: Vec<Tombstone>,
    pub pin_pairs: Vec<PinPair>,
    /// The obligation records the list implies (floors, ended channels,
    /// resolved attempts), committed in the same write; `None` keeps them.
    pub obligations: Option<ObligationBook>,
}

/// Result of a committed A1 mutation.
#[derive(Debug, PartialEq, Eq)]
pub struct ApplyCommitted {
    pub ceiling_raised: Option<(u64, u64)>,
}

/// The only code that writes holder files. Each typed mutation checks its
/// guard against the durable copy, writes the whole merged file, and only
/// then updates the in-memory copy.
pub struct StateWriter {
    dir: HolderDir,
    io: Box<dyn DurableIo>,
    clock: Arc<dyn Clock>,
    state: HolderState,
    enrollment: Enrollment,
    /// Set when durable state may read less restrictive than memory and no
    /// write could correct it. The holder fail-stops.
    unwritable: bool,
    reserve: Option<Box<dyn DiskReserve>>,
    reserve_uses: Vec<ReserveUse>,
    /// Runs once, synchronously, the moment the writer becomes unwritable:
    /// the holder revokes every gate and raises `holder_state_unwritable`.
    fail_stop_hook: Option<Box<dyn Fn() + Send>>,
}

impl StateWriter {
    pub(crate) fn new(
        dir: HolderDir,
        io: Box<dyn DurableIo>,
        clock: Arc<dyn Clock>,
        state: HolderState,
        enrollment: Enrollment,
    ) -> Self {
        Self {
            dir,
            io,
            clock,
            state,
            enrollment,
            unwritable: false,
            reserve: None,
            reserve_uses: Vec::new(),
            fail_stop_hook: None,
        }
    }

    /// Installs what must happen the instant durable state can no longer be
    /// trusted (v2 H.45). It runs inside the write that discovered it.
    pub(crate) fn set_fail_stop_hook(&mut self, hook: Box<dyn Fn() + Send>) {
        self.fail_stop_hook = Some(hook);
    }

    /// Lets durable writes consume `reserve` on `ENOSPC` (K2).
    pub fn set_reserve(&mut self, reserve: Box<dyn DiskReserve>) {
        self.reserve = Some(reserve);
    }

    /// Refills the reserve as space allows (K4).
    pub(crate) fn replenish_reserve(&mut self) {
        if let Some(reserve) = &mut self.reserve {
            let _ = reserve.replenish();
        }
    }

    /// Reserve outcomes since the last call, in order.
    pub(crate) fn take_reserve_uses(&mut self) -> Vec<ReserveUse> {
        std::mem::take(&mut self.reserve_uses)
    }

    /// One durable replacement. On `ENOSPC` before the rename, the needed
    /// bytes come out of the reserve and the write is retried once (K2);
    /// otherwise the failure stands (K2x) and nothing changed.
    fn write_reserved(&mut self, name: &str, bytes: &[u8]) -> Result<(), WriteFailure> {
        let first = self.io.write_atomic(self.dir.path(), name, bytes);
        let Err(failure) = first else {
            return Ok(());
        };
        if failure.replaced || failure.error.kind() != io::ErrorKind::StorageFull {
            return Err(failure);
        }
        // Room for the temporary file, plus a page for directory metadata.
        let needed = u64::try_from(bytes.len())
            .unwrap_or(u64::MAX)
            .saturating_add(4096);
        let released = self
            .reserve
            .as_mut()
            .is_some_and(|reserve| reserve.release(needed).unwrap_or(false));
        if !released {
            self.reserve_uses.push(ReserveUse::Exhausted);
            return Err(failure);
        }
        match self.io.write_atomic(self.dir.path(), name, bytes) {
            Ok(()) => {
                self.reserve_uses.push(ReserveUse::Used);
                Ok(())
            }
            Err(retry) => {
                if retry.error.kind() == io::ErrorKind::StorageFull {
                    self.reserve_uses.push(ReserveUse::Exhausted);
                }
                Err(retry)
            }
        }
    }

    /// Durable state may differ from memory (an ambiguous write that could
    /// not be put back). Since v2 H.45 this is the fail-stop itself.
    pub fn poisoned(&self) -> bool {
        self.unwritable
    }

    /// Replaces a profile-owned side file in the holder directory, through
    /// the same durable replacement as the state file.
    pub(crate) fn write_side_file(&mut self, name: &str, bytes: &[u8]) -> Result<(), WriteFailure> {
        check_side_file_name(name).map_err(WriteFailure::before_rename)?;
        if self.unwritable {
            return Err(WriteFailure::before_rename(io::Error::other(
                "holder_state_unwritable",
            )));
        }
        self.write_reserved(name, bytes)
    }

    /// Removes the clock-hold seal even after a fail-stop: without the seal
    /// the hold reads raised, so this write can only narrow (H.34, H.45).
    pub(crate) fn remove_seal_narrowing(&self) -> io::Result<()> {
        self.io
            .remove(self.dir.path(), crate::engine::clock_hold::SEAL_FILE)
    }

    pub(crate) fn remove_side_file(&self, name: &str) -> io::Result<()> {
        check_side_file_name(name)?;
        // v2 H.45: no lifecycle write after a fail-stop.
        if self.unwritable {
            return Err(io::Error::other("holder_state_unwritable"));
        }
        self.io.remove(self.dir.path(), name)
    }

    /// Records that the durable state may claim more than memory and could
    /// not be corrected: the holder must fail-stop.
    pub(crate) fn mark_unwritable(&mut self) {
        if std::mem::replace(&mut self.unwritable, true) {
            return;
        }
        if let Some(hook) = &self.fail_stop_hook {
            hook();
        }
    }

    /// The holder state could not be made to agree with memory, and nothing
    /// may run on memory-only state: `holder_state_unwritable`.
    pub fn unwritable(&self) -> bool {
        self.unwritable
    }

    fn write_state(&mut self, state: &HolderState) -> Result<(), WriteFailure> {
        let bytes = serde_json::to_vec_pretty(state)
            .map_err(|e| WriteFailure::before_rename(io::Error::other(e)))?;
        self.write_reserved(STATE_FILE, &bytes)
    }

    pub fn state(&self) -> &HolderState {
        &self.state
    }

    pub fn enrollment(&self) -> &Enrollment {
        &self.enrollment
    }

    pub fn dir(&self) -> &HolderDir {
        &self.dir
    }

    /// Writes the in-memory state as-is (fresh state at enrollment or trust
    /// on first use).
    pub(crate) fn persist_initial(&mut self) -> Result<(), WriteError> {
        self.commit(self.state.clone())
    }

    /// Writes `next` whole and only then adopts it. If the write failed after
    /// its rename, the file may hold `next` although the commit never became
    /// durable: the committed state is written back at once. If that also
    /// fails, durable state is ambiguous and the holder fail-stops (v2 H.45):
    /// every later commit, side-file write and removal is refused.
    pub(crate) fn commit(&mut self, mut next: HolderState) -> Result<(), WriteError> {
        if self.unwritable {
            return Err(WriteError::Unwritable);
        }
        next.committed_at_ms = self.clock.wall_ms();
        match self.write_state(&next) {
            Ok(()) => {
                self.state = next;
                Ok(())
            }
            Err(failure) => {
                let committed = self.state.clone();
                if failure.replaced && self.write_state(&committed).is_err() {
                    self.mark_unwritable();
                }
                Err(WriteError::Io(failure.error))
            }
        }
    }

    /// Makes `nonce` durable for the reserve `name` before its file is
    /// created, so a crash after the header is written still lets the next
    /// start adopt that file. File reserves exist only on Unix.
    #[cfg(unix)]
    pub(crate) fn stage_reserve(&mut self, name: &str, nonce: &str) -> Result<(), WriteError> {
        let mut next = self.state.clone();
        next.reserves.entry(name.to_owned()).or_default().staged = Some(nonce.to_owned());
        self.commit(next)
    }

    /// Records the nonce of the reserve file `name` now holds.
    #[cfg(unix)]
    pub(crate) fn record_reserve(&mut self, name: &str, nonce: &str) -> Result<(), WriteError> {
        let record = crate::reserve::ReserveRecord {
            nonce: Some(nonce.to_owned()),
            staged: None,
        };
        if self.state.reserves.get(name) == Some(&record) {
            return Ok(());
        }
        let mut next = self.state.clone();
        next.reserves.insert(name.to_owned(), record);
        self.commit(next)
    }

    /// Replaces the obligation records in one commit.
    pub(crate) fn update_obligations(&mut self, book: ObligationBook) -> Result<(), WriteError> {
        if self.unwritable {
            return Err(WriteError::Unwritable);
        }
        if self.state.obligations == book {
            return Ok(());
        }
        let mut next = self.state.clone();
        next.obligations = book;
        self.commit(next)
    }

    /// Replaces the obligation records, the status book, or both, in one
    /// commit; `clear_reset` also clears `reset_pending` in it (a
    /// current-epoch receipt for a `reset` status, v2 §11.3).
    pub(crate) fn update_lifecycle(
        &mut self,
        obligations: Option<ObligationBook>,
        status: Option<crate::status::StatusBook>,
        clear_reset: bool,
    ) -> Result<(), WriteError> {
        if self.unwritable {
            return Err(WriteError::Unwritable);
        }
        let mut next = self.state.clone();
        if let Some(book) = obligations {
            next.obligations = book;
        }
        if let Some(status) = status {
            next.status = status;
        }
        if clear_reset {
            next.reset_pending = false;
        }
        if next == self.state {
            return Ok(());
        }
        self.commit(next)
    }

    /// Row A1: advance the high-water and union tombstones and (engine
    /// profile) pin-history pairs in one atomic commit. If the pairs would exceed the ceiling, the
    /// ceiling is raised in the same commit; nothing is ever evicted.
    pub fn apply_list(&mut self, mutation: ApplyMutation) -> Result<ApplyCommitted, WriteError> {
        if let Some(high_water) = &self.state.high_water {
            if mutation.rev.epoch != high_water.epoch {
                return Err(WriteError::Refused("epoch differs from the high-water"));
            }
            if mutation.rev.seq < high_water.seq {
                return Err(WriteError::Refused("revision below the high-water"));
            }
        }
        let mut next = self.state.clone();
        next.high_water = Some(mutation.rev);
        next.tombstones.extend(mutation.tombstones);
        if let Some(book) = mutation.obligations {
            next.obligations = book;
        }
        let engine = &mut next.engine;
        engine.pin_history.extend(mutation.pin_pairs);
        let size = u64::try_from(engine.pin_history.len()).unwrap_or(u64::MAX);
        let ceiling_raised =
            crate::engine::pin_history::raised_ceiling(size, engine.pin_history_ceiling)
                .map(|raised| (engine.pin_history_ceiling, raised));
        if let Some((_, raised)) = ceiling_raised {
            engine.pin_history_ceiling = raised;
        }
        self.commit(next)?;
        Ok(ApplyCommitted { ceiling_raised })
    }

    /// Row A4: record the list that was fully applied.
    pub fn record_applied(&mut self, reference: ListRef) -> Result<(), WriteError> {
        if self.state.high_water.as_ref() != Some(&reference.rev) {
            return Err(WriteError::Refused("applied list is not at the high-water"));
        }
        let mut next = self.state.clone();
        next.last_list_ref = Some(reference);
        next.list_request_invalid = false;
        self.commit(next)
    }

    /// v2 H.40: raises the durable `lifecycle_list_request_invalid` alert.
    pub fn raise_list_request_invalid(&mut self) -> Result<(), WriteError> {
        if self.state.list_request_invalid {
            return Ok(());
        }
        let mut next = self.state.clone();
        next.list_request_invalid = true;
        self.commit(next)
    }

    /// Persists an accepted key-set statement's pins before any key it adds
    /// is trusted.
    pub fn pin_keys(&mut self, pinned: PinnedKeys) -> Result<(), WriteError> {
        if self.unwritable {
            return Err(WriteError::Unwritable);
        }
        if let (Some(current), Some(next)) = (self.enrollment.pinned.keyset_seq, pinned.keyset_seq)
            && next <= current
        {
            return Err(WriteError::Refused("keyset_seq does not increase"));
        }
        let mut next = self.enrollment.clone();
        next.pinned = pinned;
        let bytes = serde_json::to_vec_pretty(&next).map_err(io::Error::other)?;
        if let Err(failure) = self
            .io
            .write_atomic(self.dir.path(), ENROLLMENT_FILE, &bytes)
        {
            if failure.replaced {
                // The file may hold the new pins: put the old ones back, or
                // fail-stop if that is impossible (v2 H.45).
                let restored = serde_json::to_vec_pretty(&self.enrollment)
                    .ok()
                    .is_some_and(|current| {
                        self.io
                            .write_atomic(self.dir.path(), ENROLLMENT_FILE, &current)
                            .is_ok()
                    });
                if !restored {
                    self.mark_unwritable();
                }
            }
            return Err(WriteError::Io(failure.error));
        }
        self.enrollment = next;
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::canonical::sha256_tagged;
    use crate::obligations::{Attempt, Uncertain};
    use crate::testkit::Rig;
    use crate::wire::ReportState;

    #[test]
    fn private_holder_directory_requires_current_owner_and_safe_mode() {
        assert!(holder_dir_is_private(1000, 0o755, 1000));
        assert!(!holder_dir_is_private(1001, 0o700, 1000));
        assert!(!holder_dir_is_private(1000, 0o720, 1000));
        assert!(!holder_dir_is_private(1000, 0o702, 1000));
    }

    /// A child process being started holds a copy of every descriptor until
    /// it runs its program. A duplicate stands in for that copy.
    #[test]
    fn dropping_the_directory_frees_its_lock_even_while_a_copy_is_open() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("holder");
        let first = HolderDir::open(&path, &[]).unwrap();
        let copy = first.lock.try_clone().unwrap();
        assert!(matches!(
            HolderDir::open(&path, &[]),
            Err(DirError::LockHeld)
        ));
        drop(first);
        let second = HolderDir::open(&path, &[]).expect("the lock is free");
        // Closing the old copy does not free the new holder's lock.
        drop(copy);
        assert!(matches!(
            HolderDir::open(&path, &[]),
            Err(DirError::LockHeld)
        ));
        drop(second);
    }

    #[test]
    fn invalid_persisted_attempt_digests_are_corrupt_state() {
        let temporary = tempfile::tempdir().unwrap();
        let dir = temporary.path().join("holder");
        let mut rig = Rig::new(&dir);
        let mut state = rig.holder().writer.state().clone();
        let attempt = Attempt {
            jti: "synthetic".into(),
            digest: sha256_tagged(b"synthetic attempt"),
            exp_s: 0,
        };
        state.obligations.uncertain.insert(
            "synthetic".into(),
            Uncertain {
                before_resume: false,
                obligation_id: "synthetic".into(),
                holding_id: "synthetic".into(),
                state: ReportState::Complete,
                epoch: "synthetic".into(),
                attempts: vec![attempt],
            },
        );
        let bytes = serde_json::to_vec(&state).unwrap();
        assert_eq!(HolderState::parse(&bytes).unwrap(), state);
        state
            .obligations
            .uncertain
            .get_mut("synthetic")
            .unwrap()
            .attempts[0]
            .digest = "sha256:not/a/digest".into();
        drop(rig.take_holder());
        fs::write(dir.join(STATE_FILE), serde_json::to_vec(&state).unwrap()).unwrap();
        assert_eq!(rig.restart().unwrap_err().code(), "holder_state_corrupt");
    }

    #[test]
    fn side_file_io_refuses_nonplain_names() {
        let temporary = tempfile::tempdir().unwrap();
        let mut rig = Rig::new(&temporary.path().join("holder"));
        let writer = &mut rig.holder().writer;
        for name in [
            "", ".", "..", "a/entry", r"a\entry", "entry:", "entry.", "entry ",
        ] {
            assert_eq!(
                writer.dir().read(name).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            assert_eq!(
                writer
                    .write_side_file(name, b"fixture")
                    .unwrap_err()
                    .error
                    .kind(),
                io::ErrorKind::InvalidInput
            );
            assert_eq!(
                writer.remove_side_file(name).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        writer.write_side_file("fixture.json", b"fixture").unwrap();
        assert_eq!(
            writer.dir().read("fixture.json").unwrap().unwrap(),
            b"fixture"
        );
        writer.remove_side_file("fixture.json").unwrap();
        assert!(writer.dir().read("fixture.json").unwrap().is_none());
    }
}
