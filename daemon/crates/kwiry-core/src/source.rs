// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::HashSet;
use std::sync::Arc;

use serde::ser::SerializeSeq;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};

use crate::extract::{
    ContentRole, ExtractionCoverage, MAX_EXTRACTED_HEADING_BYTES_PER_SOURCE,
    MAX_EXTRACTED_SECTIONS_PER_SOURCE,
};
use crate::format::SourceFormat;
use crate::formats::extract_source;
use crate::frontmatter::fit_passage_metadata;
use crate::lexical::{normalize_raw, technical_identifiers};
use crate::model::{
    CHUNK_OVERLAP_CHARS, CHUNKING_VERSION, Chunk, Frontmatter, MAX_CHUNK_CHARS, MAX_FILE_BYTES,
    PreparedChunk, PropertyBag, RetrievalMetadata, SharedList,
};
use crate::policy::{ExtractionProfile, extraction_profile_for};

#[cfg(feature = "native")]
const ROOM_INCLUSIVE_INDEX_FORMAT: u32 = 13;
/// The identity scheme and every native capability/registration gate must
/// agree. A legacy build uses format 12 and preserves v1 identity.
pub const ROOM_INCLUSIVE_IDS: bool = true;
#[cfg(feature = "native")]
pub(crate) const NATIVE_INDEX_FORMAT: u32 = if ROOM_INCLUSIVE_IDS {
    ROOM_INCLUSIVE_INDEX_FORMAT
} else {
    12
};
pub const SOURCE_PREPARATION_SCHEMA_VERSION: u32 = if ROOM_INCLUSIVE_IDS { 11 } else { 10 };
pub const MAX_PREPARED_CHUNKS_PER_SOURCE: usize = MAX_EXTRACTED_SECTIONS_PER_SOURCE;
pub const MAX_PREPARED_HEADING_BYTES_PER_SOURCE: usize = MAX_EXTRACTED_HEADING_BYTES_PER_SOURCE;
/// Titles, aliases and tags rank every passage, so each passage carries them
/// all. This bounds one note's total: that text times its passages.
pub const MAX_PASSAGE_METADATA_BYTES_PER_SOURCE: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SourceExactMetadata {
    pub filename: Option<String>,
    pub stem: Option<String>,
    pub aliases: Vec<String>,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SourceDescriptor {
    pub vault_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    pub path: String,
    pub format: SourceFormat,
    pub byte_length: u64,
    pub mtime: u64,
    #[serde(with = "decimal_u128")]
    pub mtime_nanos: u128,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SourcePreparationKind {
    Indexed,
    Skipped,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SourcePreparation {
    pub schema_version: u32,
    pub source_key: String,
    pub vault_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    pub path: String,
    pub format: SourceFormat,
    /// Which extractor set produced this preparation. Recorded rather than
    /// inferred: without it no downstream store can honestly answer "what
    /// produced this row", and two tiers that segment the same source
    /// differently would mint colliding chunk identities.
    pub extraction_profile: ExtractionProfile,
    pub coverage: ExtractionCoverage,
    pub content_hash: Option<String>,
    pub byte_length: u64,
    pub mtime: u64,
    #[serde(with = "decimal_u128")]
    pub mtime_nanos: u128,
    pub retrieval: RetrievalMetadata,
    pub normalized_exact: SourceExactMetadata,
    /// Canonical source-level properties. The Obsidian ABI serializes this bag
    /// with explicit numeric variants so JavaScript cannot round unsafe integers
    /// or reclassify integral floats before the durable projection is built.
    #[serde(with = "frontmatter_abi")]
    pub frontmatter: PropertyBag,
    /// Compact canonical metadata that is not representable as an authored
    /// property bag. Omitted for every pre-HTML format so their preparation
    /// bytes remain unchanged; HTML uses it only for its canonical title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_frontmatter: Option<Frontmatter>,
    /// The note's links are written with its first passage only. Reading a
    /// preparation back gives every passage the same shared list again.
    #[serde(serialize_with = "serialize_chunks")]
    pub chunks: Vec<PreparedChunk>,
    pub kind: SourcePreparationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Deserialize)]
struct SourcePreparationWire {
    schema_version: u32,
    source_key: String,
    vault_id: String,
    #[serde(default)]
    room: Option<String>,
    path: String,
    format: SourceFormat,
    extraction_profile: ExtractionProfile,
    coverage: ExtractionCoverage,
    content_hash: Option<String>,
    byte_length: u64,
    mtime: u64,
    #[serde(with = "decimal_u128")]
    mtime_nanos: u128,
    retrieval: RetrievalMetadata,
    normalized_exact: SourceExactMetadata,
    #[serde(with = "frontmatter_abi")]
    frontmatter: PropertyBag,
    #[serde(default)]
    canonical_frontmatter: Option<Frontmatter>,
    chunks: Vec<PreparedChunk>,
    kind: SourcePreparationKind,
    #[serde(default)]
    warning: Option<String>,
}

impl<'de> Deserialize<'de> for SourcePreparation {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let mut wire = SourcePreparationWire::deserialize(deserializer)?;
        let source_frontmatter = Arc::new(
            wire.canonical_frontmatter
                .clone()
                .unwrap_or_else(|| Frontmatter::from_properties(&wire.frontmatter)),
        );
        let links_out = wire
            .chunks
            .first()
            .map(|chunk| chunk.chunk.links_out.clone())
            .unwrap_or_default();
        share_source_metadata(
            &mut wire.chunks,
            wire.format,
            wire.coverage,
            &wire.frontmatter,
            &source_frontmatter,
            &links_out,
        );
        Ok(Self {
            schema_version: wire.schema_version,
            source_key: wire.source_key,
            vault_id: wire.vault_id,
            room: wire.room,
            path: wire.path,
            format: wire.format,
            extraction_profile: wire.extraction_profile,
            coverage: wire.coverage,
            content_hash: wire.content_hash,
            byte_length: wire.byte_length,
            mtime: wire.mtime,
            mtime_nanos: wire.mtime_nanos,
            retrieval: wire.retrieval,
            normalized_exact: wire.normalized_exact,
            frontmatter: wire.frontmatter,
            canonical_frontmatter: wire.canonical_frontmatter,
            chunks: wire.chunks,
            kind: wire.kind,
            warning: wire.warning,
        })
    }
}

/// Points every passage at the note's own metadata without copying it.
fn share_source_metadata(
    chunks: &mut [PreparedChunk],
    format: SourceFormat,
    coverage: ExtractionCoverage,
    properties: &PropertyBag,
    frontmatter: &Arc<Frontmatter>,
    links_out: &SharedList,
) {
    for chunk in chunks {
        chunk.source_format = Some(format);
        chunk.extraction_coverage = Some(coverage);
        chunk.source_properties = properties.clone();
        chunk.source_frontmatter = Arc::clone(frontmatter);
        chunk.chunk.links_out = links_out.clone();
    }
}

fn serialize_chunks<S>(chunks: &[PreparedChunk], serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let mut sequence = serializer.serialize_seq(Some(chunks.len()))?;
    for (index, chunk) in chunks.iter().enumerate() {
        if index == 0 || chunk.links_out.is_empty() {
            sequence.serialize_element(chunk)?;
        } else {
            let mut chunk = chunk.clone();
            chunk.chunk.links_out = SharedList::default();
            sequence.serialize_element(&chunk)?;
        }
    }
    sequence.end()
}

impl SourcePreparation {
    /// Refuse a preparation this build did not produce.
    ///
    /// A preparation is only reusable by a build that would have produced the
    /// same one. Two things can make that false: the preparation schema itself
    /// changed, or the same format was prepared by a different extractor tier.
    /// The second is the dangerous one, because it is invisible everywhere
    /// else — chunk identity is path-derived and freshness is byte-shaped, so a
    /// preparation from the other tier reuses without a single mismatch to
    /// notice. Refusing here means a tier switch re-reads the source instead of
    /// serving rows one tier minted under the other tier's segmentation.
    pub fn ensure_current_policy(&self) -> Result<(), SourcePreparationError> {
        if self.schema_version != SOURCE_PREPARATION_SCHEMA_VERSION {
            return Err(SourcePreparationError {
                code: "preparation_schema_mismatch".to_owned(),
                message: format!(
                    "source preparation schema {} is not schema {SOURCE_PREPARATION_SCHEMA_VERSION}",
                    self.schema_version
                ),
            });
        }
        let active = extraction_profile_for(self.format);
        if self.extraction_profile != active {
            return Err(SourcePreparationError {
                code: "extraction_profile_mismatch".to_owned(),
                message: format!(
                    "source preparation was produced by the {} extraction profile for {}; this build compiled {}",
                    self.extraction_profile.as_str(),
                    self.format.as_str(),
                    active.as_str()
                ),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct SourcePreparationError {
    pub code: String,
    pub message: String,
}

/// Records an oversized source from trusted host metadata without reading or
/// transferring its contents. The same descriptor validation and Rust-authored
/// identity path as ordinary preparation are used; only the content-dependent
/// work is deliberately absent.
pub fn prepare_oversized_source(
    descriptor: &SourceDescriptor,
) -> Result<SourcePreparation, SourcePreparationError> {
    validate_descriptor(descriptor)?;
    if descriptor.byte_length <= MAX_FILE_BYTES {
        return Err(validation_error(
            "oversized source does not exceed the file limit",
        ));
    }
    let retrieval = retrieval_metadata(&descriptor.path, Vec::new());
    Ok(SourcePreparation {
        schema_version: SOURCE_PREPARATION_SCHEMA_VERSION,
        source_key: room_source_key(
            &descriptor.vault_id,
            descriptor.room.as_deref(),
            &descriptor.path,
        ),
        vault_id: descriptor.vault_id.clone(),
        room: descriptor.room.clone(),
        path: descriptor.path.clone(),
        format: descriptor.format,
        extraction_profile: extraction_profile_for(descriptor.format),
        coverage: if descriptor.format == SourceFormat::Html {
            ExtractionCoverage::Quarantined
        } else {
            ExtractionCoverage::Unreadable
        },
        content_hash: None,
        byte_length: descriptor.byte_length,
        mtime: descriptor.mtime,
        mtime_nanos: descriptor.mtime_nanos,
        normalized_exact: source_exact_metadata(&retrieval, &Frontmatter::default()),
        retrieval,
        frontmatter: Default::default(),
        canonical_frontmatter: None,
        chunks: Vec::new(),
        kind: SourcePreparationKind::Skipped,
        warning: Some(if descriptor.format == SourceFormat::Html {
            "HTML extraction exceeded a mandatory budget".to_owned()
        } else {
            format!(
                "skipped file larger than {MAX_FILE_BYTES} bytes ({})",
                descriptor.byte_length
            )
        }),
    })
}

pub fn prepare_source_buffer(
    descriptor: &SourceDescriptor,
    bytes: &[u8],
) -> Result<SourcePreparation, SourcePreparationError> {
    validate_descriptor(descriptor)?;
    let actual_byte_length = bytes.len() as u64;
    if descriptor.byte_length != actual_byte_length {
        return Err(validation_error(&format!(
            "byte_length {} does not match source buffer length {actual_byte_length}",
            descriptor.byte_length
        )));
    }
    if actual_byte_length > MAX_FILE_BYTES {
        return prepare_oversized_source(descriptor);
    }

    let source_key = room_source_key(
        &descriptor.vault_id,
        descriptor.room.as_deref(),
        &descriptor.path,
    );
    let empty_retrieval = retrieval_metadata(&descriptor.path, Vec::new());
    let content_hash = hex_digest(bytes);
    // An extractor that hits its own budget describes one source, never the
    // batch. Propagating the error here rejects every source sent alongside it,
    // so a single oversized drawing or note stops an entire vault from
    // indexing. The coverage vocabulary already has a per-source outcome for
    // this, so quarantine the source and let its neighbours through.
    let extracted = match extract_source(descriptor.format, bytes) {
        Ok(extracted) => extracted,
        Err(error) => {
            return Ok(skipped_preparation(
                descriptor,
                source_key,
                empty_retrieval,
                Some(content_hash),
                ExtractionCoverage::Quarantined,
                error.message,
            ));
        }
    };
    let mut warning = extracted.warning();
    if !extracted.coverage.is_indexed() {
        return Ok(skipped_preparation(
            descriptor,
            source_key,
            empty_retrieval,
            Some(content_hash),
            extracted.coverage,
            warning.expect("skipped extraction outcomes carry a notice"),
        ));
    }

    let mut aliases = extracted.aliases;
    let mut frontmatter = extracted.frontmatter;
    let mut properties = extracted.properties;
    let mut coverage = extracted.coverage;

    let format_policy = descriptor.format.spec().policy;
    let metadata_only_carrier =
        format_policy.metadata_only_carrier && frontmatter.title().is_some();
    let chunks_result = (|| -> Result<Vec<PreparedChunk>, SourcePreparationError> {
        let mut chunks = Vec::new();
        let mut chunk_ix = 0_u64;
        let mut prepared_heading_bytes = 0_usize;
        for section in extracted.sections {
            for part in split_oversized(&section.content) {
                if part.trim().is_empty() {
                    continue;
                }
                if chunks.len() == MAX_PREPARED_CHUNKS_PER_SOURCE {
                    return Err(chunk_inventory_error());
                }
                let heading_text = section.heading_path.join(" ");
                let normalized_heading = normalize_raw(&heading_text);
                let heading_cost = heading_path_bytes(&section.heading_path)
                    .saturating_add(heading_text.len())
                    .saturating_add(normalized_heading.as_ref().map_or(0, String::len));
                prepared_heading_bytes = prepared_heading_bytes
                    .checked_add(heading_cost)
                    .filter(|total| *total <= MAX_PREPARED_HEADING_BYTES_PER_SOURCE)
                    .ok_or_else(heading_inventory_error)?;
                let content = part.trim().to_owned();
                let chunk = Chunk {
                    chunk_id: chunk_id(
                        &descriptor.vault_id,
                        descriptor.room.as_deref(),
                        &descriptor.path,
                        &section.heading_path,
                        chunk_ix,
                        format_policy.role_tagged_chunk_ids.then_some(section.role),
                    ),
                    vault_id: descriptor.vault_id.clone(),
                    room: descriptor.room.clone(),
                    path: descriptor.path.clone(),
                    heading_path: section.heading_path.clone(),
                    content,
                    frontmatter: Frontmatter::default(),
                    links_out: SharedList::default(),
                    mtime: descriptor.mtime,
                    content_hash: content_hash.clone(),
                    chunking_version: CHUNKING_VERSION,
                };
                let boosted_fields =
                    !format_policy.suppress_non_primary_boosts || section.role.is_primary();
                chunks.push(PreparedChunk {
                    normalized_heading: boosted_fields.then_some(normalized_heading).flatten(),
                    heading_text: if boosted_fields {
                        heading_text
                    } else {
                        String::new()
                    },
                    technical_identifiers: if boosted_fields {
                        technical_identifiers(&chunk.content)
                    } else {
                        Vec::new()
                    },
                    content_role: section.role,
                    source_locator: section.locator.clone(),
                    source_format: None,
                    extraction_coverage: None,
                    source_properties: PropertyBag::default(),
                    source_frontmatter: Arc::default(),
                    chunk,
                });
                chunk_ix += 1;
            }
        }

        // Source-owned metadata may need a deterministic empty carrier without
        // copying canonical metadata into body content. HTML uses this for a
        // title-only document; existing property-only sources retain their
        // current behavior.
        if chunks.is_empty() && (!properties.is_empty() || metadata_only_carrier) {
            let chunk = Chunk {
                chunk_id: chunk_id(
                    &descriptor.vault_id,
                    descriptor.room.as_deref(),
                    &descriptor.path,
                    &[],
                    0,
                    format_policy
                        .role_tagged_chunk_ids
                        .then_some(ContentRole::Primary),
                ),
                vault_id: descriptor.vault_id.clone(),
                room: descriptor.room.clone(),
                path: descriptor.path.clone(),
                heading_path: Vec::new(),
                content: String::new(),
                frontmatter: Frontmatter::default(),
                links_out: SharedList::default(),
                mtime: descriptor.mtime,
                content_hash: content_hash.clone(),
                chunking_version: CHUNKING_VERSION,
            };
            chunks.push(PreparedChunk {
                heading_text: String::new(),
                normalized_heading: None,
                technical_identifiers: Vec::new(),
                content_role: ContentRole::Primary,
                source_locator: None,
                source_format: None,
                extraction_coverage: None,
                source_properties: PropertyBag::default(),
                source_frontmatter: Arc::default(),
                chunk,
            });
        }
        Ok(chunks)
    })();
    let mut chunks = match chunks_result {
        Ok(chunks) => chunks,
        Err(error) => {
            return Ok(skipped_preparation(
                descriptor,
                source_key,
                empty_retrieval,
                Some(content_hash),
                ExtractionCoverage::Quarantined,
                error.message,
            ));
        }
    };

    if fit_passage_metadata(
        &mut properties,
        &mut frontmatter,
        &mut aliases,
        MAX_PASSAGE_METADATA_BYTES_PER_SOURCE / chunks.len().max(1),
    ) {
        coverage = ExtractionCoverage::IndexedPartial;
        let notice = "some aliases, tags or other note details were left out because they are \
                      too long to repeat for every section; all of the text is searchable";
        warning = Some(warning.map_or_else(
            || notice.to_owned(),
            |warning| format!("{warning}; {notice}"),
        ));
    }
    let retrieval = retrieval_metadata(&descriptor.path, aliases);
    let normalized_exact = source_exact_metadata(&retrieval, &frontmatter);
    let canonical_frontmatter = (descriptor.format == SourceFormat::Html
        && frontmatter != Frontmatter::from_properties(&properties))
    .then(|| frontmatter.clone());
    share_source_metadata(
        &mut chunks,
        descriptor.format,
        coverage,
        &properties,
        &Arc::new(frontmatter),
        &SharedList::from(extracted.links_out),
    );

    Ok(SourcePreparation {
        schema_version: SOURCE_PREPARATION_SCHEMA_VERSION,
        source_key,
        vault_id: descriptor.vault_id.clone(),
        room: descriptor.room.clone(),
        path: descriptor.path.clone(),
        format: descriptor.format,
        extraction_profile: extraction_profile_for(descriptor.format),
        coverage,
        content_hash: Some(content_hash),
        byte_length: descriptor.byte_length,
        mtime: descriptor.mtime,
        mtime_nanos: descriptor.mtime_nanos,
        retrieval,
        normalized_exact,
        frontmatter: properties,
        canonical_frontmatter,
        chunks,
        kind: SourcePreparationKind::Indexed,
        warning,
    })
}

pub fn source_key(vault_id: &str, path: &str) -> String {
    room_source_key(vault_id, None, path)
}

pub fn room_source_key(vault_id: &str, room: Option<&str>, path: &str) -> String {
    crate::encode_lower_hex(&identity_digest(vault_id, room, path, None).finalize())
}

fn identity_digest(
    vault_id: &str,
    room: Option<&str>,
    path: &str,
    chunk: Option<(&[String], u64)>,
) -> Sha256 {
    let mut digest = Sha256::new();
    let domain: &[u8] = match (ROOM_INCLUSIVE_IDS, chunk.is_some()) {
        (true, true) => b"kwiry-chunk-v2\0",
        (true, false) => b"kwiry-source-v2\0",
        (false, true) => b"kwiry-chunk-v1\0",
        (false, false) => b"kwiry-source-v1\0",
    };
    digest.update(domain);
    update_component(&mut digest, vault_id.as_bytes());
    if ROOM_INCLUSIVE_IDS {
        update_component(&mut digest, room.unwrap_or_default().as_bytes());
    }
    update_component(&mut digest, path.as_bytes());
    if let Some((heading, index)) = chunk {
        let heading = serde_json::to_vec(heading).expect("heading paths serialize");
        update_component(&mut digest, &heading);
        digest.update(index.to_le_bytes());
    }
    digest
}

fn validate_descriptor(descriptor: &SourceDescriptor) -> Result<(), SourcePreparationError> {
    if descriptor.vault_id.trim().is_empty() {
        return Err(validation_error("vault_id must not be empty"));
    }
    if descriptor
        .room
        .as_ref()
        .is_some_and(|room| room.trim().is_empty())
    {
        return Err(validation_error("room must not be empty when provided"));
    }
    if descriptor.path.is_empty()
        || descriptor.path.starts_with('/')
        || descriptor.path.ends_with('/')
        || descriptor.path.contains('\\')
        || descriptor.path.contains('\0')
        || descriptor
            .path
            .split('/')
            .any(|component| component.is_empty() || matches!(component, "." | ".."))
    {
        return Err(validation_error(
            "path must be a normalized vault-relative forward-slash file path",
        ));
    }
    let Some(path_format) = SourceFormat::from_path(&descriptor.path) else {
        return Err(validation_error(
            "path extension is not registered as a supported source format",
        ));
    };
    if path_format != descriptor.format {
        return Err(validation_error(&format!(
            "descriptor format {} does not match path extension format {}",
            descriptor.format.as_str(),
            path_format.as_str()
        )));
    }
    Ok(())
}

fn validation_error(message: &str) -> SourcePreparationError {
    SourcePreparationError {
        code: "invalid_source".to_owned(),
        message: message.to_owned(),
    }
}

fn skipped_preparation(
    descriptor: &SourceDescriptor,
    source_key: String,
    retrieval: RetrievalMetadata,
    content_hash: Option<String>,
    coverage: ExtractionCoverage,
    warning: String,
) -> SourcePreparation {
    SourcePreparation {
        schema_version: SOURCE_PREPARATION_SCHEMA_VERSION,
        source_key,
        vault_id: descriptor.vault_id.clone(),
        room: descriptor.room.clone(),
        path: descriptor.path.clone(),
        format: descriptor.format,
        extraction_profile: extraction_profile_for(descriptor.format),
        coverage,
        content_hash,
        byte_length: descriptor.byte_length,
        mtime: descriptor.mtime,
        mtime_nanos: descriptor.mtime_nanos,
        normalized_exact: source_exact_metadata(&retrieval, &Frontmatter::default()),
        retrieval,
        frontmatter: Default::default(),
        canonical_frontmatter: None,
        chunks: Vec::new(),
        kind: SourcePreparationKind::Skipped,
        warning: Some(warning),
    }
}

pub(crate) fn retrieval_metadata(path: &str, aliases: Vec<String>) -> RetrievalMetadata {
    let filename = path.rsplit('/').next().unwrap_or(path).to_owned();
    let stem = filename
        .rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty())
        .map_or_else(|| filename.clone(), |(stem, _)| stem.to_owned());
    RetrievalMetadata {
        filename,
        stem,
        aliases: aliases.into(),
    }
}

fn source_exact_metadata(
    retrieval: &RetrievalMetadata,
    frontmatter: &Frontmatter,
) -> SourceExactMetadata {
    SourceExactMetadata {
        filename: normalize_raw(&retrieval.filename),
        stem: normalize_raw(&retrieval.stem),
        aliases: {
            let mut seen = HashSet::new();
            retrieval
                .aliases
                .iter()
                .filter_map(|alias| normalize_raw(alias))
                .filter(|alias| seen.insert(alias.clone()))
                .collect()
        },
        title: frontmatter.title().and_then(normalize_raw),
    }
}

fn chunk_inventory_error() -> SourcePreparationError {
    SourcePreparationError {
        code: "index_limit_exceeded".to_owned(),
        message: "prepared source exceeds the chunk inventory limit".to_owned(),
    }
}

fn heading_inventory_error() -> SourcePreparationError {
    SourcePreparationError {
        code: "index_limit_exceeded".to_owned(),
        message: "prepared source exceeds the heading-path memory limit".to_owned(),
    }
}

fn heading_path_bytes(path: &[String]) -> usize {
    path.iter().map(String::len).sum::<usize>()
}

fn split_oversized(source: &str) -> Vec<&str> {
    let char_count = source.chars().count();
    if char_count <= MAX_CHUNK_CHARS {
        return vec![source];
    }

    // Keep preparation memory proportional to the emitted chunk inventory. The
    // old implementation materialized one usize per source character, which
    // alone consumed roughly 80 MiB for a maximum-size ASCII source. This scan
    // preserves the same split preference without retaining whole-source
    // boundary state.
    let mut parts = Vec::new();
    let mut start_byte = 0_usize;
    let mut start_char = 0_usize;
    while start_char < char_count {
        let remaining = char_count - start_char;
        let target_chars = remaining.min(MAX_CHUNK_CHARS);
        let target_byte = byte_after_chars(source, start_byte, target_chars);
        let end_byte = if target_chars == remaining {
            target_byte
        } else {
            find_split_byte(source, start_byte, target_byte)
        };
        parts.push(&source[start_byte..end_byte]);
        let emitted_chars = source[start_byte..end_byte].chars().count();
        let end_char = start_char + emitted_chars;
        if end_char == char_count {
            break;
        }
        if emitted_chars > CHUNK_OVERLAP_CHARS {
            start_byte = byte_before_end_chars(source, end_byte, CHUNK_OVERLAP_CHARS);
            start_char = end_char - CHUNK_OVERLAP_CHARS;
        } else {
            start_byte = end_byte;
            start_char = end_char;
        }
    }
    parts
}

fn byte_after_chars(source: &str, start_byte: usize, count: usize) -> usize {
    source[start_byte..]
        .char_indices()
        .nth(count)
        .map_or(source.len(), |(offset, _)| start_byte + offset)
}

fn byte_before_end_chars(source: &str, end_byte: usize, count: usize) -> usize {
    source[..end_byte]
        .char_indices()
        .rev()
        .nth(count.saturating_sub(1))
        .map_or(0, |(byte, _)| byte)
}

fn find_split_byte(source: &str, start_byte: usize, target_byte: usize) -> usize {
    let floor_chars = MAX_CHUNK_CHARS * 3 / 4;
    let mut paragraph = None;
    let mut whitespace = None;
    for (index, (offset, character)) in source[start_byte..target_byte].char_indices().enumerate() {
        if index < floor_chars {
            continue;
        }
        let byte = start_byte + offset;
        if source[..byte].ends_with("\n\n") {
            paragraph = Some(byte);
        }
        if character.is_whitespace() {
            whitespace = Some(byte);
        }
    }
    paragraph.or(whitespace).unwrap_or(target_byte)
}

pub(crate) fn chunk_id(
    vault_id: &str,
    room: Option<&str>,
    path: &str,
    heading_path: &[String],
    chunk_ix: u64,
    content_role_tag: Option<ContentRole>,
) -> String {
    let mut digest =
        identity_digest(vault_id, room, path, Some((heading_path, chunk_ix))).finalize();
    if let Some(role) = content_role_tag {
        let tag = match role {
            ContentRole::Primary => 0x00,
            ContentRole::Supporting => 0x40,
            ContentRole::Latent => 0x80,
        };
        digest[0] = (digest[0] & 0x3f) | tag;
    }
    crate::encode_lower_hex(&digest)
}

#[cfg(feature = "native")]
pub(crate) fn tagged_content_role_from_chunk_id(chunk_id: &str) -> Option<ContentRole> {
    let prefix = chunk_id.get(..2)?;
    let first = u8::from_str_radix(prefix, 16).ok()?;
    match first & 0xc0 {
        0x00 => Some(ContentRole::Primary),
        0x40 => Some(ContentRole::Supporting),
        0x80 => Some(ContentRole::Latent),
        _ => None,
    }
}

fn update_component(digest: &mut Sha256, bytes: &[u8]) {
    digest.update((bytes.len() as u64).to_le_bytes());
    digest.update(bytes);
}

pub(crate) fn hex_digest(bytes: &[u8]) -> String {
    crate::encode_lower_hex(&Sha256::digest(bytes))
}

mod frontmatter_abi {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

    use crate::model::{PropertyBag, PropertyValue};

    #[derive(Serialize, Deserialize)]
    #[serde(
        tag = "type",
        content = "value",
        rename_all = "snake_case",
        deny_unknown_fields
    )]
    enum AbiPropertyValue {
        Null,
        Boolean(bool),
        I64(String),
        U64(String),
        F64(String),
        String(String),
        Sequence(Vec<Self>),
        Map(BTreeMap<String, Self>),
    }

    impl From<&PropertyValue> for AbiPropertyValue {
        fn from(value: &PropertyValue) -> Self {
            match value {
                PropertyValue::Null => Self::Null,
                PropertyValue::Bool(value) => Self::Boolean(*value),
                PropertyValue::I64(value) => Self::I64(value.to_string()),
                PropertyValue::U64(value) => Self::U64(value.to_string()),
                PropertyValue::F64(value) => Self::F64(format!("{:016x}", value.to_bits())),
                PropertyValue::String(value) => Self::String(value.clone()),
                PropertyValue::Sequence(values) => {
                    Self::Sequence(values.iter().map(Self::from).collect())
                }
                PropertyValue::Map(values) => Self::Map(
                    values
                        .iter()
                        .map(|(name, value)| (name.clone(), Self::from(value)))
                        .collect(),
                ),
            }
        }
    }

    impl TryFrom<AbiPropertyValue> for PropertyValue {
        type Error = String;

        fn try_from(value: AbiPropertyValue) -> Result<Self, Self::Error> {
            match value {
                AbiPropertyValue::Null => Ok(Self::Null),
                AbiPropertyValue::Boolean(value) => Ok(Self::Bool(value)),
                AbiPropertyValue::I64(value) => value
                    .parse()
                    .map(Self::I64)
                    .map_err(|_| "invalid i64 property value".to_owned()),
                AbiPropertyValue::U64(value) => value
                    .parse()
                    .map(Self::U64)
                    .map_err(|_| "invalid u64 property value".to_owned()),
                AbiPropertyValue::F64(value) => {
                    if value.len() != 16 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                        return Err("invalid f64 property value".to_owned());
                    }
                    u64::from_str_radix(&value, 16)
                        .map(f64::from_bits)
                        .map(Self::F64)
                        .map_err(|_| "invalid f64 property value".to_owned())
                }
                AbiPropertyValue::String(value) => Ok(Self::String(value)),
                AbiPropertyValue::Sequence(values) => values
                    .into_iter()
                    .map(Self::try_from)
                    .collect::<Result<Vec<_>, _>>()
                    .map(Self::Sequence),
                AbiPropertyValue::Map(values) => values
                    .into_iter()
                    .map(|(name, value)| Self::try_from(value).map(|value| (name, value)))
                    .collect::<Result<BTreeMap<_, _>, _>>()
                    .map(Self::Map),
            }
        }
    }

    pub fn serialize<S>(frontmatter: &PropertyBag, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        frontmatter
            .iter()
            .map(|(name, value)| (name, AbiPropertyValue::from(value)))
            .collect::<BTreeMap<_, _>>()
            .serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<PropertyBag, D::Error>
    where
        D: Deserializer<'de>,
    {
        let values = BTreeMap::<String, AbiPropertyValue>::deserialize(deserializer)?;
        let properties = values
            .into_iter()
            .map(|(name, value)| {
                PropertyValue::try_from(value)
                    .map(|value| (name, value))
                    .map_err(de::Error::custom)
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        Ok(PropertyBag::from_properties(properties))
    }
}

mod decimal_u128 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(value: &u128, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<u128, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use crate::model::PropertyValue;

    use super::*;

    fn descriptor(path: &str, format: SourceFormat, bytes: &[u8]) -> SourceDescriptor {
        SourceDescriptor {
            vault_id: "fixture".into(),
            room: None,
            path: path.into(),
            format,
            byte_length: bytes.len() as u64,
            mtime: 42,
            mtime_nanos: 42_000_000_000,
        }
    }

    #[test]
    fn preserves_preamble_nested_and_repeated_headings() {
        let source = b"Preamble\n\n# One\nFirst\n\n## Two\nSecond\n\n## Two\nThird\n";
        let prepared = prepare_source_buffer(
            &descriptor("note.md", SourceFormat::Markdown, source),
            source,
        )
        .unwrap();

        assert!(prepared.warning.is_none());
        assert_eq!(prepared.chunks.len(), 4);
        assert_eq!(prepared.chunks[0].heading_path, Vec::<String>::new());
        assert_eq!(prepared.chunks[1].heading_path, ["One"]);
        assert_eq!(prepared.chunks[2].heading_path, ["One", "Two"]);
        assert_eq!(prepared.chunks[3].heading_path, ["One", "Two"]);
        assert_ne!(prepared.chunks[2].chunk_id, prepared.chunks[3].chunk_id);
    }

    #[test]
    fn skipped_heading_levels_do_not_add_empty_breadcrumbs() {
        let source = b"# One\nFirst\n\n### Three\nThird\n\n## Two\nSecond\n";
        let prepared = prepare_source_buffer(
            &descriptor("note.md", SourceFormat::Markdown, source),
            source,
        )
        .unwrap();

        assert_eq!(prepared.chunks[0].heading_path, ["One"]);
        assert_eq!(prepared.chunks[1].heading_path, ["One", "Three"]);
        assert_eq!(prepared.chunks[2].heading_path, ["One", "Two"]);
    }

    #[test]
    fn splits_oversized_sections_with_overlap() {
        let source = "word ".repeat(1_000);
        let parts = split_oversized(&source);

        assert!(parts.len() >= 2);
        assert!(
            parts
                .iter()
                .all(|part| part.chars().count() <= MAX_CHUNK_CHARS)
        );
        let first_tail: String = parts[0]
            .chars()
            .rev()
            .take(CHUNK_OVERLAP_CHARS)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        assert!(parts[1].starts_with(&first_tail));
    }

    #[test]
    fn preparation_quarantines_one_chunk_past_the_generation_ceiling() {
        let source = (0..=MAX_PREPARED_CHUNKS_PER_SOURCE)
            .map(|index| format!("# h{index}\nx\n"))
            .collect::<String>();
        let prepared = prepare_source_buffer(
            &descriptor("many.md", SourceFormat::Markdown, source.as_bytes()),
            source.as_bytes(),
        )
        .expect("an over-budget source is a per-source outcome, never a batch failure");

        assert_eq!(prepared.coverage, ExtractionCoverage::Quarantined);
        assert_eq!(prepared.kind, SourcePreparationKind::Skipped);
        assert!(prepared.chunks.is_empty());
        assert!(
            prepared
                .warning
                .as_deref()
                .is_some_and(|warning| warning.contains("chunk inventory limit"))
        );

        // The neighbour a real batch would carry alongside it still prepares:
        // one oversized note must not stop a vault from indexing.
        let neighbour = b"# ok\nbody\n";
        let prepared = prepare_source_buffer(
            &descriptor("ok.md", SourceFormat::Markdown, neighbour),
            neighbour,
        )
        .expect("a healthy neighbour still prepares");
        assert!(prepared.coverage.is_indexed());
    }

    #[test]
    fn preparation_quarantines_large_parent_heading_path_amplification_early() {
        let parent = "p".repeat(1024 * 1024);
        let mut source = format!("# {parent}\nparent body\n");
        for index in 0..12 {
            source.push_str(&format!("## child-{index}\nx\n"));
        }
        assert!((source.len() as u64) < MAX_FILE_BYTES);

        let prepared = prepare_source_buffer(
            &descriptor("large-parent.md", SourceFormat::Markdown, source.as_bytes()),
            source.as_bytes(),
        )
        .expect("an over-budget source is a per-source outcome, never a batch failure");

        assert_eq!(prepared.coverage, ExtractionCoverage::Quarantined);
        assert!(prepared.chunks.is_empty());
        assert!(
            prepared
                .warning
                .as_deref()
                .is_some_and(|warning| warning.contains("heading-path memory limit"))
        );
    }

    #[test]
    fn content_role_tag_bytes_order_primary_before_supporting_before_latent() {
        // The role byte leads the chunk ID, and both engines break score ties
        // by ascending chunk ID. This lexicographic property is therefore the
        // whole tie-break: at equal text evidence a primary cell outranks a
        // supporting one, which outranks a latent one. If the tag values or
        // their position ever change, ranking silently loses that guarantee,
        // so the ordering is pinned here rather than assumed.
        let id = |role| {
            chunk_id(
                "vault",
                None,
                "sheet.xlsx",
                &["Sheet1".to_owned()],
                0,
                Some(role),
            )
        };
        let primary = id(ContentRole::Primary);
        let supporting = id(ContentRole::Supporting);
        let latent = id(ContentRole::Latent);
        assert!(primary < supporting);
        assert!(supporting < latent);
    }

    #[test]
    fn chunk_ids_are_stable_but_change_with_path() {
        let source = b"# Heading\nBody";
        let first =
            prepare_source_buffer(&descriptor("a.md", SourceFormat::Markdown, source), source)
                .unwrap();
        let second =
            prepare_source_buffer(&descriptor("a.md", SourceFormat::Markdown, source), source)
                .unwrap();
        let moved =
            prepare_source_buffer(&descriptor("b.md", SourceFormat::Markdown, source), source)
                .unwrap();

        assert_eq!(first.chunks[0].chunk_id, second.chunks[0].chunk_id);
        assert_eq!(
            first.chunks[0].chunk_id,
            "d55eab3b9b7cfc214621a18e21f6cedf3d66df224b69d3a6f429353a5be40f3e"
        );
        assert_ne!(first.chunks[0].chunk_id, moved.chunks[0].chunk_id);
        let serialized = serde_json::to_value(&first).unwrap();
        assert!(serialized["chunks"][0].get("content_role").is_none());
    }

    #[test]
    fn excel_chunk_ids_carry_the_rust_authored_content_role() {
        let bytes = crate::formats::excel::tests::ranking_fixture();
        let prepared = prepare_source_buffer(
            &descriptor("roles.xlsx", SourceFormat::Excel, &bytes),
            &bytes,
        )
        .unwrap();

        let roles = prepared
            .chunks
            .iter()
            .map(|chunk| {
                let first = u8::from_str_radix(&chunk.chunk_id[..2], 16).unwrap();
                (chunk.content_role, first & 0xc0)
            })
            .collect::<Vec<_>>();
        assert!(roles.contains(&(ContentRole::Primary, 0x00)));
        assert!(roles.contains(&(ContentRole::Latent, 0x80)));
        assert!(!roles.iter().any(|(_, tag)| *tag == 0xc0));
    }

    #[test]
    fn plain_text_is_one_logical_section() {
        let source = b"Plain text without headings";
        let prepared =
            prepare_source_buffer(&descriptor("note.txt", SourceFormat::Text, source), source)
                .unwrap();
        assert_eq!(prepared.chunks.len(), 1);
        assert!(prepared.chunks[0].heading_path.is_empty());
    }

    #[test]
    fn base_uses_the_shared_chunk_and_property_pipeline() {
        let source = br#"title: Project dashboard
tags: [projects, active]
filters: file.inFolder("Projects")
views:
  - type: table
    name: Active
    order: [file.name, status]
  - type: cards
    name: Gallery
"#;
        let prepared = prepare_source_buffer(
            &descriptor("dashboard.base", SourceFormat::Base, source),
            source,
        )
        .unwrap();

        assert_eq!(prepared.kind, SourcePreparationKind::Indexed);
        assert_eq!(prepared.coverage, ExtractionCoverage::IndexedComplete);
        assert_eq!(prepared.chunks.len(), 3);
        assert!(prepared.chunks[0].content.contains("filters:"));
        assert_eq!(prepared.chunks[1].heading_path, ["Active"]);
        assert_eq!(
            prepared.chunks[1].source_locator,
            Some(crate::extract::SourceLocator::BaseView {
                view: "Active".to_owned()
            })
        );
        assert_eq!(prepared.chunks[2].heading_path, ["Gallery"]);
        assert_eq!(
            prepared.chunks[2].source_locator,
            Some(crate::extract::SourceLocator::BaseView {
                view: "Gallery".to_owned()
            })
        );
        assert_eq!(
            prepared.normalized_exact.title.as_deref(),
            Some("project dashboard")
        );
        assert!(matches!(
            prepared.frontmatter.get("base"),
            Some(PropertyValue::Map(_))
        ));
        assert_eq!(
            prepared.frontmatter.get("title"),
            Some(&PropertyValue::String("Project dashboard".to_owned()))
        );
    }

    /// This test previously asserted that PDF skipped as an unsupported format
    /// without its bytes being decoded. PDF is admitted, so the same bytes now
    /// reach the extractor and are quarantined as an invalid source — the same
    /// change DOCX made at its admission, asserted rather than deleted.
    #[test]
    fn malformed_pdf_is_quarantined_rather_than_skipped() {
        let bytes = [0xff, 0x00, 0xfe];
        let prepared =
            prepare_source_buffer(&descriptor("paper.pdf", SourceFormat::Pdf, &bytes), &bytes)
                .unwrap();
        assert_eq!(prepared.kind, SourcePreparationKind::Skipped);
        assert_eq!(prepared.coverage, ExtractionCoverage::Quarantined);
        assert!(prepared.chunks.is_empty());
    }

    #[test]
    fn malformed_docx_is_quarantined_rather_than_skipped() {
        // DOCX is admitted, so a malformed package must reach the extractor and
        // be quarantined as an invalid source rather than reported as a format
        // that carries no extractable text.
        let bytes = [0xff, 0x00, 0xfe];
        let prepared = prepare_source_buffer(
            &descriptor("report.docx", SourceFormat::Docx, &bytes),
            &bytes,
        )
        .unwrap();
        assert_eq!(prepared.kind, SourcePreparationKind::Skipped);
        assert_eq!(prepared.coverage, ExtractionCoverage::Quarantined);
        assert!(prepared.chunks.is_empty());
    }

    #[test]
    fn descriptor_format_must_agree_with_the_registered_extension() {
        let source = b"body";
        let error = prepare_source_buffer(
            &descriptor("note.txt", SourceFormat::Markdown, source),
            source,
        )
        .unwrap_err();
        assert_eq!(error.code, "invalid_source");
        assert!(error.message.contains("does not match"));

        let error =
            prepare_source_buffer(&descriptor("note.png", SourceFormat::Text, source), source)
                .unwrap_err();
        assert_eq!(error.code, "invalid_source");
        assert!(error.message.contains("not registered"));
    }

    #[test]
    fn markdown_metadata_warning_reports_partial_coverage() {
        let source = b"---\ntitle: [invalid\n---\nBody\n";
        let prepared = prepare_source_buffer(
            &descriptor("note.md", SourceFormat::Markdown, source),
            source,
        )
        .unwrap();

        assert_eq!(prepared.kind, SourcePreparationKind::Indexed);
        assert_eq!(prepared.coverage, ExtractionCoverage::IndexedPartial);
        assert_eq!(
            prepared.warning.as_deref(),
            Some("invalid YAML frontmatter")
        );
        assert_eq!(prepared.chunks[0].content, "Body");
    }

    #[test]
    fn projects_complete_rust_normalized_exact_metadata_with_utf8_byte_bounds() {
        let rockets = "🚀".repeat(260);
        let source = format!(
            "---\ntitle: 'RÉSUMÉ   Cache'\naliases:\n  - '  Mixed   Alias  '\n  - '{rockets}'\n---\n# API   Surface\nBody\n"
        );
        let prepared = prepare_source_buffer(
            &descriptor(
                "Folder/RÉSUMÉ   Cache.md",
                SourceFormat::Markdown,
                source.as_bytes(),
            ),
            source.as_bytes(),
        )
        .unwrap();

        assert_eq!(prepared.schema_version, SOURCE_PREPARATION_SCHEMA_VERSION);
        assert_eq!(
            prepared.normalized_exact,
            SourceExactMetadata {
                filename: Some("resume cache.md".to_owned()),
                stem: Some("resume cache".to_owned()),
                aliases: vec!["mixed alias".to_owned(), "🚀".repeat(260)],
                title: Some("resume cache".to_owned()),
            }
        );
        assert_eq!(
            prepared.chunks[0].normalized_heading.as_deref(),
            Some("api surface")
        );

        let bounded = normalize_raw(&rockets).unwrap();
        assert_eq!(bounded.chars().count(), 260);
        assert!(bounded.chars().all(|character| character == '🚀'));
    }

    #[test]
    fn carries_a_thousand_open_properties_without_truncation() {
        let mut source = String::from("---\n");
        for index in 0..1_000 {
            source.push_str(&format!("property_{index}: value_{index}\n"));
        }
        source.push_str("---\nBody\n");

        let prepared = prepare_source_buffer(
            &descriptor(
                "many-properties.md",
                SourceFormat::Markdown,
                source.as_bytes(),
            ),
            source.as_bytes(),
        )
        .unwrap();
        let frontmatter = &prepared.frontmatter;

        assert_eq!(frontmatter.len(), 1_000);
        assert_eq!(
            frontmatter.get("property_999"),
            Some(&PropertyValue::String("value_999".to_owned()))
        );
    }

    #[test]
    fn carries_deep_property_maps_within_the_corruption_boundary() {
        // Thirty-two levels is adversarially deep while remaining below the explicit 64-level
        // corruption/call-stack boundary shared by property construction and alias replay.
        const DEPTH: usize = 32;
        let mut source = String::from("---\nnested:\n");
        for depth in 0..DEPTH {
            source.push_str(&"  ".repeat(depth + 1));
            source.push_str(&format!("level_{depth}:\n"));
        }
        source.push_str(&"  ".repeat(DEPTH + 1));
        source.push_str("leaf: value\n---\nBody\n");

        let prepared = prepare_source_buffer(
            &descriptor(
                "deep-properties.md",
                SourceFormat::Markdown,
                source.as_bytes(),
            ),
            source.as_bytes(),
        )
        .unwrap();
        let mut value = prepared.frontmatter.get("nested").expect("nested property");
        for depth in 0..DEPTH {
            let PropertyValue::Map(map) = value else {
                panic!("level {depth} must remain a map");
            };
            value = map.get(&format!("level_{depth}")).expect("nested level");
        }
        let PropertyValue::Map(leaf) = value else {
            panic!("deepest value must remain a map");
        };
        assert_eq!(
            leaf.get("leaf"),
            Some(&PropertyValue::String("value".to_owned()))
        );
    }

    #[test]
    fn carries_a_twelve_hundred_element_property_array_once_per_source() {
        let values = (0..1_200)
            .map(|index| index.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let source = format!("---\nitems: [{values}]\n---\nBody\n");

        let prepared = prepare_source_buffer(
            &descriptor("large-array.md", SourceFormat::Markdown, source.as_bytes()),
            source.as_bytes(),
        )
        .unwrap();
        let Some(PropertyValue::Sequence(items)) = prepared.frontmatter.get("items") else {
            panic!("items must remain a sequence");
        };

        assert_eq!(items.len(), 1_200);
        assert_eq!(items.first(), Some(&PropertyValue::I64(0)));
        assert_eq!(items.last(), Some(&PropertyValue::I64(1_199)));
    }

    #[test]
    fn permits_the_same_property_key_to_have_different_types_across_notes() {
        let cases = [
            ("integer.md", "signal: 7", PropertyValue::I64(7)),
            (
                "string.md",
                "signal: '7'",
                PropertyValue::String("7".to_owned()),
            ),
            ("boolean.md", "signal: true", PropertyValue::Bool(true)),
        ];

        for (path, yaml, expected) in cases {
            let source = format!("---\n{yaml}\n---\nBody\n");
            let prepared = prepare_source_buffer(
                &descriptor(path, SourceFormat::Markdown, source.as_bytes()),
                source.as_bytes(),
            )
            .unwrap();
            assert_eq!(prepared.frontmatter.get("signal"), Some(&expected));
        }
    }

    #[test]
    fn frontmatter_only_sources_emit_one_compact_search_chunk() {
        let source = b"---\npriority: 7\naliases: [Only Alias]\n---\n";
        let prepared = prepare_source_buffer(
            &descriptor("frontmatter-only.md", SourceFormat::Markdown, source),
            source,
        )
        .unwrap();

        assert_eq!(prepared.chunks.len(), 1);
        assert_eq!(prepared.chunks[0].chunking_version, 2);
        assert!(prepared.chunks[0].content.is_empty());
        assert_eq!(prepared.chunks[0].frontmatter, Frontmatter::default());
        assert_eq!(prepared.chunks[0].source_properties, prepared.frontmatter);
        assert_eq!(
            prepared.frontmatter.get("priority"),
            Some(&PropertyValue::I64(7))
        );
    }

    #[test]
    fn source_property_abi_preserves_numeric_variants_exactly() {
        let source = b"---\ni64_value: -9007199254740993\nu64_value: 18446744073709551615\nf64_value: 125.0\n---\nBody\n";
        let prepared = prepare_source_buffer(
            &descriptor("numeric.md", SourceFormat::Markdown, source),
            source,
        )
        .unwrap();
        let encoded = serde_json::to_value(&prepared).unwrap();

        assert_eq!(encoded["frontmatter"]["i64_value"]["type"], "i64");
        assert_eq!(
            encoded["frontmatter"]["i64_value"]["value"],
            "-9007199254740993"
        );
        assert_eq!(encoded["frontmatter"]["u64_value"]["type"], "u64");
        assert_eq!(
            encoded["frontmatter"]["u64_value"]["value"],
            "18446744073709551615"
        );
        assert_eq!(encoded["frontmatter"]["f64_value"]["type"], "f64");
        assert_eq!(
            encoded["frontmatter"]["f64_value"]["value"],
            "405f400000000000"
        );
        assert_eq!(
            encoded["chunks"][0]["chunk"]["frontmatter"],
            serde_json::json!({})
        );
        assert!(encoded["chunks"][0]["chunk"]["frontmatter"]["i64_value"].is_null());
        assert!(encoded["chunks"][0]["chunk"]["frontmatter"]["u64_value"].is_null());
        assert!(encoded["chunks"][0]["chunk"]["frontmatter"]["f64_value"].is_null());

        let restored: SourcePreparation = serde_json::from_value(encoded).unwrap();
        assert_eq!(restored, prepared);
        assert!(
            restored.chunks[0]
                .source_properties
                .shares_storage_with(&restored.frontmatter)
        );
    }

    #[test]
    fn serializes_one_source_bag_without_chunk_count_amplification() {
        let payload = "property-payload-marker-".repeat(12_000);
        let body = "bodyword ".repeat(120_000);
        let source = format!("---\npayload: {payload}\n---\n{body}");
        let prepared = prepare_source_buffer(
            &descriptor(
                "amplification.md",
                SourceFormat::Markdown,
                source.as_bytes(),
            ),
            source.as_bytes(),
        )
        .unwrap();

        assert!(prepared.chunks.len() > 250);
        assert!(prepared.chunks.iter().all(|chunk| {
            chunk
                .source_properties
                .shares_storage_with(&prepared.frontmatter)
        }));
        let encoded = serde_json::to_string(&prepared).unwrap();
        assert_eq!(encoded.matches(&payload).count(), 1);
        assert!(
            encoded.len() < source.len() * 2,
            "serialized preparation unexpectedly amplified from {} to {} bytes",
            source.len(),
            encoded.len()
        );
    }

    #[test]
    fn serializes_legacy_fields_once_without_chunk_count_amplification() {
        let title = "legacy-title-marker-".repeat(1_000);
        let first_tag = "legacy-tag-marker-".repeat(1_000);
        let body = "bodyword ".repeat(120_000);
        let source = format!("---\ntitle: {title}\ntags: [{first_tag}, second]\n---\n{body}");
        let prepared = prepare_source_buffer(
            &descriptor(
                "legacy-amplification.md",
                SourceFormat::Markdown,
                source.as_bytes(),
            ),
            source.as_bytes(),
        )
        .unwrap();

        assert!(prepared.chunks.len() > 250);
        assert!(prepared.chunks.iter().all(|chunk| {
            Arc::ptr_eq(
                &chunk.source_frontmatter,
                &prepared.chunks[0].source_frontmatter,
            )
        }));
        let encoded = serde_json::to_string(&prepared).unwrap();
        assert_eq!(encoded.matches(&title).count(), 1);
        assert_eq!(encoded.matches(&first_tag).count(), 1);
        assert!(
            encoded.len() < source.len() * 2,
            "serialized legacy projection unexpectedly amplified from {} to {} bytes",
            source.len(),
            encoded.len()
        );
    }

    #[test]
    fn a_long_index_note_keeps_one_copy_of_its_links() {
        let mut source = String::new();
        for topic in 0..500 {
            source.push_str(&format!("## Topic {topic}\n\n"));
            for note in 0..20 {
                source.push_str(&format!(
                    "- [[Projects/Area/Meeting notes {topic}-{note}]]\n"
                ));
            }
        }
        let prepared = prepare_source_buffer(
            &descriptor("index.md", SourceFormat::Markdown, source.as_bytes()),
            source.as_bytes(),
        )
        .unwrap();

        assert_eq!(prepared.coverage, ExtractionCoverage::IndexedComplete);
        assert_eq!(prepared.chunks.len(), 500);
        assert!(prepared.chunks.iter().all(|chunk| {
            chunk.links_out.len() == 10_000
                && chunk
                    .links_out
                    .shares_storage_with(&prepared.chunks[0].links_out)
        }));

        let encoded = serde_json::to_string(&prepared).unwrap();
        assert!(
            encoded.len() < source.len() * 4,
            "serialized links unexpectedly amplified from {} to {} bytes",
            source.len(),
            encoded.len()
        );
        let restored: SourcePreparation = serde_json::from_str(&encoded).unwrap();
        assert_eq!(restored, prepared);
        assert!(
            restored.chunks[499]
                .links_out
                .shares_storage_with(&restored.chunks[0].links_out)
        );
    }

    #[test]
    fn a_note_over_the_metadata_limit_keeps_its_text_and_reports_partial_coverage() {
        let aliases = (0..6_000)
            .map(|index| format!("  - Name {index:04}\n"))
            .collect::<String>();
        let body = (0..5_000)
            .map(|index| format!("# H{index}\n\nword{index}\n"))
            .collect::<String>();
        let source =
            format!("---\ntitle: Everyone\naliases:\n{aliases}tags: [people]\n---\n{body}");
        let prepared = prepare_source_buffer(
            &descriptor("people.md", SourceFormat::Markdown, source.as_bytes()),
            source.as_bytes(),
        )
        .unwrap();

        assert_eq!(prepared.kind, SourcePreparationKind::Indexed);
        assert_eq!(prepared.coverage, ExtractionCoverage::IndexedPartial);
        assert!(
            prepared
                .warning
                .as_deref()
                .unwrap()
                .contains("all of the text is searchable")
        );
        assert_eq!(prepared.chunks.len(), 5_000);
        assert!(prepared.chunks[4_999].content.contains("word4999"));
        assert_eq!(
            prepared.chunks[0].extraction_coverage,
            Some(ExtractionCoverage::IndexedPartial)
        );

        let kept = &prepared.retrieval.aliases;
        assert!(
            kept.len() > 100 && kept.len() < 6_000,
            "kept {}",
            kept.len()
        );
        assert_eq!(kept[0], "Name 0000");
        assert_eq!(prepared.normalized_exact.aliases.len(), kept.len());
        assert_eq!(prepared.normalized_exact.title.as_deref(), Some("everyone"));
        let carried = kept.iter().map(String::len).sum::<usize>();
        assert!(carried * prepared.chunks.len() <= MAX_PASSAGE_METADATA_BYTES_PER_SOURCE);

        // The plugin derives tags and aliases from the property bag, so the bag
        // has to agree with what the native index stores.
        let encoded = serde_json::to_string(&prepared).unwrap();
        let restored: SourcePreparation = serde_json::from_str(&encoded).unwrap();
        assert_eq!(restored, prepared);
    }

    #[test]
    fn a_very_long_title_over_the_metadata_limit_is_left_out_as_partial() {
        let title = "legacy-title-marker-".repeat(7_000);
        let first_tag = "legacy-tag-marker-".repeat(5_000);
        let body = "bodyword ".repeat(120_000);
        let source = format!("---\ntitle: {title}\ntags: [{first_tag}, second]\n---\n{body}");
        let prepared = prepare_source_buffer(
            &descriptor(
                "legacy-amplification.md",
                SourceFormat::Markdown,
                source.as_bytes(),
            ),
            source.as_bytes(),
        )
        .unwrap();

        assert_eq!(prepared.coverage, ExtractionCoverage::IndexedPartial);
        assert!(prepared.warning.is_some());
        assert!(prepared.chunks.len() > 250);
        assert!(prepared.chunks.iter().all(|chunk| {
            chunk.content.contains("bodyword")
                && chunk.source_frontmatter.title().is_none()
                && chunk.source_frontmatter.tags() == [first_tag.trim_end(), "second"]
        }));
        assert_eq!(prepared.normalized_exact.title, None);
        assert_eq!(prepared.frontmatter.get("title"), None);
        let encoded = serde_json::to_string(&prepared).unwrap();
        assert_eq!(encoded.matches(&title).count(), 0);
        assert_eq!(encoded.matches(&first_tag).count(), 1);
    }

    #[test]
    fn carries_a_megabyte_scale_property_value_without_truncation() {
        let payload = "x".repeat(2 * 1024 * 1024);
        let source = format!("---\npayload: {payload}\n---\nBody\n");

        let prepared = prepare_source_buffer(
            &descriptor(
                "large-property.md",
                SourceFormat::Markdown,
                source.as_bytes(),
            ),
            source.as_bytes(),
        )
        .unwrap();
        let Some(PropertyValue::String(actual)) = prepared.frontmatter.get("payload") else {
            panic!("payload must remain a string");
        };

        assert_eq!(actual.len(), payload.len());
        assert_eq!(actual, &payload);
    }

    #[test]
    fn rejects_invalid_paths_and_preserves_skipped_hashes() {
        let source = b"text\0binary";
        let invalid = descriptor("../note.md", SourceFormat::Markdown, source);
        assert_eq!(
            prepare_source_buffer(&invalid, source).unwrap_err().code,
            "invalid_source"
        );

        let prepared = prepare_source_buffer(
            &descriptor("note.md", SourceFormat::Markdown, source),
            source,
        )
        .unwrap();
        assert_eq!(prepared.kind, SourcePreparationKind::Skipped);
        assert_eq!(prepared.coverage, ExtractionCoverage::Unreadable);
        assert!(prepared.content_hash.is_some());
        assert!(prepared.warning.unwrap().contains("NUL"));
    }

    #[test]
    fn rejects_mismatched_lengths_and_sizes_actual_buffers() {
        let source = b"body";
        let mut underreported = descriptor("note.md", SourceFormat::Markdown, source);
        underreported.byte_length -= 1;
        let error = prepare_source_buffer(&underreported, source).unwrap_err();
        assert_eq!(error.code, "invalid_source");
        assert!(error.message.contains("does not match"));

        let mut overreported = descriptor("note.md", SourceFormat::Markdown, source);
        overreported.byte_length += 1;
        assert!(
            prepare_source_buffer(&overreported, source)
                .unwrap_err()
                .message
                .contains("does not match")
        );

        let oversized = vec![b'x'; MAX_FILE_BYTES as usize + 1];
        let prepared = prepare_source_buffer(
            &descriptor("large.md", SourceFormat::Markdown, &oversized),
            &oversized,
        )
        .unwrap();
        assert_eq!(prepared.kind, SourcePreparationKind::Skipped);
        assert_eq!(prepared.byte_length, MAX_FILE_BYTES + 1);
        assert!(prepared.content_hash.is_none());

        let html = prepare_source_buffer(
            &descriptor("large.html", SourceFormat::Html, &oversized),
            &oversized,
        )
        .unwrap();
        assert_eq!(html.kind, SourcePreparationKind::Skipped);
        assert_eq!(html.coverage, ExtractionCoverage::Quarantined);
        assert_eq!(
            html.warning.as_deref(),
            Some("HTML extraction exceeded a mandatory budget")
        );
        assert!(html.content_hash.is_none());
    }

    #[test]
    fn serializes_nanoseconds_without_javascript_precision_loss() {
        let descriptor = SourceDescriptor {
            vault_id: "fixture".into(),
            room: None,
            path: "note.md".into(),
            format: SourceFormat::Markdown,
            byte_length: 4,
            mtime: 1_700_000_000,
            mtime_nanos: 1_700_000_000_123_456_789,
        };
        let encoded = serde_json::to_string(&descriptor).unwrap();
        assert!(encoded.contains("\"mtime_nanos\":\"1700000000123456789\""));
        assert_eq!(
            serde_json::from_str::<SourceDescriptor>(&encoded).unwrap(),
            descriptor
        );
    }

    #[test]
    fn source_hashes_keys_and_chunk_ids_are_pinned() {
        assert_eq!(
            hex_digest(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_digest(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_digest(b"286"),
            "00328ce57bbc14b33bd6695bc8eb32cdf2fb5f3a7d89ec14a42825e15d39df60"
        );

        let empty =
            prepare_source_buffer(&descriptor("empty.md", SourceFormat::Markdown, b""), b"")
                .unwrap();
        assert_eq!(
            empty.content_hash.as_deref(),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
        let leading_zero = prepare_source_buffer(
            &descriptor("zero.md", SourceFormat::Markdown, b"286"),
            b"286",
        )
        .unwrap();
        assert_eq!(
            leading_zero.content_hash.as_deref(),
            Some("00328ce57bbc14b33bd6695bc8eb32cdf2fb5f3a7d89ec14a42825e15d39df60")
        );

        assert_eq!(
            source_key("a", "note.md"),
            "592000aef1aa6b5df19156a34feea7fd42edd28f240ee0ccaf538dd68ce26244"
        );
        assert_eq!(
            room_source_key("a", Some("room-1"), "note.md"),
            "0ac562aa8bfc8ec66d3a35f08ee2d4f8e958035f01d1fbd02bd8e7a57947da2a"
        );

        let heading = vec!["Heading".to_owned()];
        assert_eq!(
            chunk_id("vault", Some("room-1"), "a.md", &heading, 0, None),
            "1970a4b063c6502f7b02a86f85a677567dc67be73da4fe17ff902cf2e3df21ab"
        );
        assert_eq!(
            chunk_id(
                "vault",
                Some("room-1"),
                "a.md",
                &heading,
                0,
                Some(ContentRole::Primary)
            ),
            "1970a4b063c6502f7b02a86f85a677567dc67be73da4fe17ff902cf2e3df21ab"
        );
        assert_eq!(
            chunk_id(
                "vault",
                Some("room-1"),
                "a.md",
                &heading,
                0,
                Some(ContentRole::Supporting)
            ),
            "5970a4b063c6502f7b02a86f85a677567dc67be73da4fe17ff902cf2e3df21ab"
        );
        assert_eq!(
            chunk_id(
                "vault",
                Some("room-1"),
                "a.md",
                &heading,
                0,
                Some(ContentRole::Latent)
            ),
            "9970a4b063c6502f7b02a86f85a677567dc67be73da4fe17ff902cf2e3df21ab"
        );
        assert_eq!(
            chunk_id(
                "vault",
                None,
                "a.md",
                &heading,
                49,
                Some(ContentRole::Primary)
            ),
            "00cdfb32be08e535ec165196c3fc47f29cc6a2f3fce5c64dad25919b550a559a"
        );
    }
}
