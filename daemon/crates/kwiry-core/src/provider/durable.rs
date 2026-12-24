// SPDX-License-Identifier: MIT OR Apache-2.0
//! What a partition keeps across a restart (trial only).
//!
//! Each partition directory holds one small record, replaced atomically,
//! that names the last commit: its `asOf` and, for both Tantivy indexes, the
//! exact segment list and files of that commit. Nothing else on disk is
//! authoritative. Files a feed wrote after that commit are deleted when the
//! partition is reopened, so an uncommitted note can neither be served nor
//! left behind, and one record describes both indexes, so they cannot be
//! reopened at two different commits.
//!
//! A directory without a record holds nothing the host was ever told about:
//! a partition being created, or one being retired. It is deleted. A record
//! or file that is not exactly what was written discards the partition.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};
use tantivy::directory::{Directory, META_LOCK};
use tantivy::index::SegmentComponent;
use tantivy::{Index, IndexMeta};

use super::{NoteOutcome, ProviderError, ProviderResult, body_words, hex_sha256};
use crate::index::build_schema;

const RECORD: &str = "partition.json";
const RECORD_TEMPORARY: &str = "partition.json.new";
/// Layout of the record and of the stored note entries.
const STORE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PartitionRecord {
    /// Everything that decides how notes are indexed ([`format_identity`]).
    pub format: String,
    pub partition: String,
    /// Highest epoch any `begin(full)` has opened.
    pub highest_epoch: u64,
    /// `None` until the first commit.
    pub commit: Option<CommitRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CommitRecord {
    /// Directory name of the committed generation.
    pub generation: String,
    pub epoch: u64,
    pub n: u64,
    /// Notes recorded at this commit, excluded ones included.
    pub notes: u64,
    /// Passages in the ranking index at this commit.
    pub chunks: u64,
    pub ranking: IndexRecord,
    pub words: IndexRecord,
}

/// One Tantivy index at one commit.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct IndexRecord {
    /// Tantivy's own `meta.json` for that commit.
    meta: String,
    /// Every segment file it needs.
    pub files: Vec<String>,
}

/// One note as stored beside its body words, so the note list belongs to the
/// same commit as the index it describes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredNote {
    pub slot: u64,
    pub id: String,
    pub version: String,
    pub path: String,
    pub outcome: NoteOutcome,
}

/// Identifies how this build prepares, tokenizes and stores notes. A
/// partition written under any other identity is discarded.
pub(super) fn format_identity() -> ProviderResult<String> {
    let schema = serde_json::to_vec(&build_schema()).map_err(ProviderError::internal)?;
    let (major, minor, patch) = super::PROVIDER_MATCHER_UNICODE_VERSION;
    Ok(format!(
        "store {STORE_VERSION}; kwiry {}; index {}; source {}; schema {}; matcher {}; nfd {major}.{minor}.{patch}; {}",
        env!("CARGO_PKG_VERSION"),
        crate::manifest::INDEX_FORMAT_VERSION,
        crate::source::SOURCE_PREPARATION_SCHEMA_VERSION,
        hex_sha256(&schema),
        body_words::MATCHER_VERSION,
        tantivy::version_string(),
    ))
}

/// Flushes the directory entries of `dir` to stable storage.
pub(super) fn sync_dir(dir: &Path) -> ProviderResult<()> {
    #[cfg(unix)]
    fs::File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(ProviderError::internal)?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

impl PartitionRecord {
    /// Replaces the record of the partition in `dir`. When this returns, a
    /// restart sees this record; when it fails, a restart sees either this
    /// one or the one before.
    pub fn save(&self, dir: &Path) -> ProviderResult<()> {
        let body = serde_json::to_string(self).map_err(ProviderError::internal)?;
        let temporary = dir.join(RECORD_TEMPORARY);
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options
            .open(&temporary)
            .and_then(|mut file| {
                write!(file, "{}\n{body}", hex_sha256(body.as_bytes()))?;
                file.sync_all()
            })
            .and_then(|()| fs::rename(&temporary, dir.join(RECORD)))
            .map_err(ProviderError::internal)?;
        sync_dir(dir)
    }

    /// `Ok(None)` when there is no record at all.
    pub fn load(dir: &Path) -> ProviderResult<Option<Self>> {
        let text = match fs::read_to_string(dir.join(RECORD)) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(ProviderError::internal(error)),
        };
        let body = text
            .split_once('\n')
            .filter(|(digest, body)| hex_sha256(body.as_bytes()) == *digest)
            .map(|(_, body)| body)
            .ok_or_else(|| ProviderError::internal("the partition record is damaged"))?;
        serde_json::from_str(body)
            .map(Some)
            .map_err(ProviderError::internal)
    }
}

/// Deletes a partition so that it cannot come back: its record goes first,
/// and durably, then its data. Idempotent.
pub(super) fn forget(dir: &Path) -> ProviderResult<()> {
    let absent = |result: std::io::Result<()>| match result {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(ProviderError::internal(error))
        }
        _ => Ok(()),
    };
    if !dir.exists() {
        return Ok(());
    }
    absent(fs::remove_file(dir.join(RECORD)))?;
    sync_dir(dir)?;
    absent(fs::remove_dir_all(dir))?;
    dir.parent().map_or(Ok(()), sync_dir)
}

impl IndexRecord {
    /// Describes the last commit of `index`. While the returned [`IndexMeta`]
    /// is alive Tantivy keeps every file of that commit, whatever later
    /// commits and merges stop using.
    pub fn of(index: &Index) -> ProviderResult<(Self, IndexMeta)> {
        // Garbage collection takes this lock too, so no file can go between
        // reading the segment list and holding on to it.
        let _no_gc = index
            .directory()
            .acquire_lock(&META_LOCK)
            .map_err(ProviderError::internal)?;
        let metas = index.load_metas().map_err(ProviderError::internal)?;
        let mut files = Vec::new();
        for segment in &metas.segments {
            for component in SegmentComponent::iterator() {
                if *component != SegmentComponent::Delete || segment.has_deletes() {
                    files.push(segment.relative_path(*component).display().to_string());
                }
            }
        }
        let meta = serde_json::to_string(&metas).map_err(ProviderError::internal)?;
        Ok((Self { meta, files }, metas))
    }

    /// Puts the index in `dir` back to this commit: every file of another
    /// state is deleted (also because a later commit could need its name),
    /// and every file of this one must be there with an intact checksum.
    pub fn reopen(&self, dir: &Path) -> ProviderResult<Index> {
        const META: &str = "meta.json";
        const MANAGED: &str = ".managed.json";
        let wanted: HashSet<&str> = self.files.iter().map(String::as_str).collect();
        for entry in fs::read_dir(dir).map_err(ProviderError::internal)? {
            let entry = entry.map_err(ProviderError::internal)?;
            let is_dir = entry.file_type().map_err(ProviderError::internal)?.is_dir();
            if !is_dir
                && !entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| wanted.contains(name))
            {
                fs::remove_file(entry.path()).map_err(ProviderError::internal)?;
            }
        }
        let managed: Vec<&str> = wanted.iter().copied().chain([META]).collect();
        let managed = serde_json::to_vec(&managed).map_err(ProviderError::internal)?;
        super::write_private_file(&dir.join(MANAGED), &managed)?;
        super::write_private_file(&dir.join(META), self.meta.as_bytes())?;
        let index = Index::open_in_dir(dir).map_err(ProviderError::internal)?;
        for file in &self.files {
            if !index
                .directory()
                .validate_checksum(Path::new(file))
                .map_err(ProviderError::internal)?
            {
                return Err(ProviderError::internal("an index file is damaged"));
            }
        }
        Ok(index)
    }
}
