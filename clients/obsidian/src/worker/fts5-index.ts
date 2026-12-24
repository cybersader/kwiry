// SPDX-FileCopyrightText: 2026 cybersader
// SPDX-License-Identifier: GPL-3.0-only

import { FORMAT_IDENTITIES, formatIdentity } from "../source-formats";
import { openPlainBlockVfs, type BlockVfsHandle } from "./block-vfs";
import { encodeExactIdentifierMatch, encodeExactIdentifierToken } from "./exact-identifier-token";
import {
  CACHE_SCHEMA_VERSION,
  LEXICAL_CANDIDATE_LIMIT,
  MAX_EXPORT_BLOB_BYTES,
  MAX_LEXICAL_OBSERVATION_COUNT,
  MAX_RECONCILIATION_SOURCES,
  SOURCE_FORMATS,
  emptySourceFormatCounts,
  emptySourceFormatTally,
  isExtractionCoverage,
  isPublicHeadingPath,
  isSourceFormat,
  isSourceLocator,
  isWorkerLexicalExecution,
  locatorMatchesFormat,
} from "./protocol";
import type {
  ExtractionCoverage,
  ReconciliationPlanResult,
  RestoreEvictionReport,
  SourceFormatTally,
  ReconciliationSourceMetadata,
  SourceFormat,
  SourceFormatCounts,
  SourceLocator,
  SourceRemoval,
  WorkerCandidateWindow,
  WorkerFrontmatter,
  WorkerLexicalExecution,
  WorkerLexicalExecutionAggregate,
  WorkerLexicalLaneKind,
  WorkerLexicalMatchQuality,
  WorkerLexicalProofField,
  WorkerSearchHit,
  WorkerSourceGeneration,
} from "./protocol";
import { isPreparedPropertyBag } from "./source-defect";
import {
  LEXICAL_V2_RANK_SCHEMA_VERSION,
  finalizeLexicalV2RankWithRust,
} from "./rust-adapter";
import {
  bindEvidenceProbe,
  bindSearchStage,
  requireExecutionPlanIdentity,
} from "./query-binder";
import type {
  EvidenceProbePlan,
  ExecutionPlan,
  LexicalV2Candidate,
  LexicalV2Proof,
  LexicalV2ProofKind,
  QueryEvidenceObservation,
  StagePlan,
  PreparedChunk,
  PreparedFrontmatter,
  PreparedPropertyValue,
  SourcePreparation,
} from "./rust-adapter";

export const MAX_INDEX_CHUNKS = 100_000;
export const DEFAULT_DATABASE_BYTE_LIMIT = 320 * 1024 * 1024;
const MAX_LEXICAL_V2_PROOFS_PER_CANDIDATE = 32;

export type InternalLexicalTraceStageKind =
  | "evidence_support"
  | "evidence_prefix"
  | WorkerLexicalLaneKind;

export interface InternalLexicalTraceStage {
  kind: InternalLexicalTraceStageKind;
  mandatory: boolean;
  status: "completed" | "skipped";
  duration_ms: number;
  input_count: number;
  output_count: number;
  candidate_count: number;
}

export interface InternalLexicalTrace extends WorkerLexicalExecution {
  outcome: "complete";
  total_duration_ms: number;
  optional_duration_ms: number;
  stage_count: number;
  candidate_count: number;
  result_count: number;
  stages: InternalLexicalTraceStage[];
}

type MutableLexicalExecutionAggregate = Omit<WorkerLexicalExecutionAggregate, "key">;

export interface InternalLexicalTraceHandle {
  readonly clock: () => number;
  readonly startedAtMs: number;
  optionalDurationMs: number;
  disposition: WorkerLexicalExecution["disposition"];
  evidenceProbeCount: number;
  matchedEvidenceProbeCount: number;
  prefixProbeCount: number;
  prefixExpansionCount: number;
  plannedLaneCount: number;
  executedLaneCount: number;
  zeroObservationLaneCount: number;
  saturatedLaneCount: number;
  observationCount: number;
  duplicateObservationCount: number;
  collectionCapDiscardedObservationCount: number;
  candidateCount: number;
  resultCount: number;
  resultLimit: number;
  retainedCandidateTruncationCount: number;
  candidateLimit: typeof LEXICAL_CANDIDATE_LIMIT;
  uniqueCandidateLimitReached: boolean;
  laneKinds: Map<WorkerLexicalLaneKind, MutableLexicalExecutionAggregate>;
  proofFields: Map<WorkerLexicalProofField, MutableLexicalExecutionAggregate>;
  outcome: InternalLexicalTrace["outcome"];
  stages: InternalLexicalTraceStage[];
  finished: boolean;
}

// A skipped source costs no chunks, so chunk bounds cannot constrain how many
// source rows a generation accumulates. The freshness table needs its own ceiling.
const MAX_INDEX_SOURCES = 200_000;
const SQLITE_FULL = 13;

export interface Fts5IndexLimits {
  maxChunks: number;
  maxDatabaseBytes: number;
  maxSources?: number;
  maxExportBytes?: number;
}

export interface Fts5SearchResult {
  hits: WorkerSearchHit[];
  candidate_window: WorkerCandidateWindow;
  lexical_match_quality: WorkerLexicalMatchQuality;
}

export function projectInternalLexicalTrace(trace: InternalLexicalTrace): WorkerLexicalExecution {
  return {
    schema_version: trace.schema_version,
    disposition: trace.disposition,
    evidence_probe_count: trace.evidence_probe_count,
    matched_evidence_probe_count: trace.matched_evidence_probe_count,
    prefix_probe_count: trace.prefix_probe_count,
    prefix_expansion_count: trace.prefix_expansion_count,
    planned_lane_count: trace.planned_lane_count,
    executed_lane_count: trace.executed_lane_count,
    zero_observation_lane_count: trace.zero_observation_lane_count,
    saturated_lane_count: trace.saturated_lane_count,
    observation_count: trace.observation_count,
    duplicate_observation_count: trace.duplicate_observation_count,
    collection_cap_discarded_observation_count:
      trace.collection_cap_discarded_observation_count,
    unique_candidate_count: trace.unique_candidate_count,
    returned_count: trace.returned_count,
    result_limit: trace.result_limit,
    retained_candidate_truncation_count: trace.retained_candidate_truncation_count,
    candidate_limit: trace.candidate_limit,
    unique_candidate_limit_reached: trace.unique_candidate_limit_reached,
    lane_kinds: trace.lane_kinds.map((aggregate) => ({ ...aggregate })),
    proof_fields: trace.proof_fields.map((aggregate) => ({ ...aggregate })),
  };
}

interface ResolvedFts5IndexLimits {
  maxChunks: number;
  maxDatabaseBytes: number;
  maxSources: number;
  maxExportBytes: number;
}

const DEFAULT_INDEX_LIMITS: Fts5IndexLimits = {
  maxChunks: MAX_INDEX_CHUNKS,
  maxDatabaseBytes: DEFAULT_DATABASE_BYTE_LIMIT,
  maxSources: MAX_INDEX_SOURCES,
  maxExportBytes: MAX_EXPORT_BLOB_BYTES,
};

export class IndexCapacityError extends Error {
  constructor() {
    super("in-memory corpus limit exceeded");
    this.name = "IndexCapacityError";
  }
}

/**
 * Raised when `chunks` and `chunks_fts` disagree. Distinct from a rejected
 * source so the Worker can report a divergence as `integrity_failed` instead
 * of blaming the batch that merely revealed it.
 */
export class IndexIntegrityError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "IndexIntegrityError";
  }
}

export class CacheImageInvalidError extends Error {
  constructor(message = "cache image is invalid") {
    super(message);
    this.name = "CacheImageInvalidError";
  }
}

export class CacheVersionMismatchError extends Error {
  constructor() {
    super("cache schema version does not match this build");
    this.name = "CacheVersionMismatchError";
  }
}

export interface SQLiteDatabase {
  readonly filename: string;
  readonly pointer: unknown | undefined;
  exec(sql: string, options?: { bind?: readonly unknown[] }): unknown;
  selectValue(sql: string, bind?: readonly unknown[]): unknown;
  selectObjects(sql: string, bind?: readonly unknown[]): Record<string, unknown>[];
  transaction<T>(qualifier: "IMMEDIATE", callback: () => T): T;
  close(): void;
}

export interface SQLiteStruct {
  readonly pointer: number;
  dispose(): void;
  $iVersion?: number;
  $szOsFile?: number;
  $mxPathname?: number;
  $pMethods?: number;
  $xRandomness?: number;
  $xSleep?: number;
}

interface SQLiteStructConstructor {
  new (pointer?: number): SQLiteStruct;
}

interface SQLiteFileConstructor extends SQLiteStructConstructor {
  readonly structInfo: { readonly sizeof: number };
}

interface SQLiteDatabaseConstructor {
  new (filename: string, flags: string): SQLiteDatabase;
  new (options: { filename: string; flags: string }): SQLiteDatabase;
}

export interface SQLiteApi {
  oo1: { DB: SQLiteDatabaseConstructor };
  capi: {
    /**
     * Serializes the database into a fresh JS-heap buffer copied out of WASM
     * memory. The live database is untouched, so the returned bytes may be
     * transferred without disturbing the serving generation.
     */
    sqlite3_js_db_export(db: unknown, schema?: string): Uint8Array;
    sqlite3_vfs_find(name: string | null): number;
    sqlite3_vfs_unregister(pointer: number): number;
    sqlite3_vfs: SQLiteStructConstructor;
    sqlite3_io_methods: SQLiteStructConstructor;
    sqlite3_file: SQLiteFileConstructor;
    SQLITE_OK: number;
    SQLITE_IOERR: number;
    SQLITE_IOERR_READ: number;
    SQLITE_IOERR_SHORT_READ: number;
    SQLITE_IOERR_WRITE: number;
    SQLITE_IOERR_TRUNCATE: number;
    SQLITE_IOERR_FSYNC: number;
    SQLITE_IOERR_FSTAT: number;
    SQLITE_IOERR_LOCK: number;
    SQLITE_IOERR_UNLOCK: number;
    SQLITE_IOERR_CHECKRESERVEDLOCK: number;
    SQLITE_IOERR_DELETE: number;
    SQLITE_IOERR_ACCESS: number;
    SQLITE_NOTFOUND: number;
    SQLITE_CANTOPEN: number;
    SQLITE_OPEN_CREATE: number;
    SQLITE_OPEN_DELETEONCLOSE: number;
    SQLITE_IOCAP_ATOMIC: number;
    SQLITE_IOCAP_SAFE_APPEND: number;
    SQLITE_IOCAP_SEQUENTIAL: number;
    SQLITE_IOCAP_POWERSAFE_OVERWRITE: number;
  };
  wasm: {
    readonly memory: WebAssembly.Memory;
    heap8u(): Uint8Array;
    cstrToJs(pointer: number): string | null;
    cstrncpy(target: number, source: number, maximum: number): number;
    poke(pointer: number, value: number, type: "i32" | "double"): void;
    poke64(pointer: number, value: number | bigint): void;
  };
  vfs: {
    installVfs(options: {
      io: { struct: SQLiteStruct; methods: object };
      vfs: { struct: SQLiteStruct; methods: object; name: string; asDefault: boolean };
    }): void;
  };
}

// Any edit to the tables below changes the cache image format and must bump
// `CACHE_SCHEMA_VERSION` in ./protocol, which the export identity envelope
// carries: an image whose value differs from the running build's is not
// restorable. `PRAGMA user_version` stamps the same number into the SQLite
// header, so a restored image declares its own schema version before anything
// outside it has to be trusted.
//
// `sources` is the freshness table a later restore reconciles against, so it
// records every prepared source — including the ones the chunker skipped —
// with the facts the Rust adapter produced. It never records a fact the host
// or TypeScript derived.
//
// `mtime_nanos` is TEXT, not INTEGER: it is a u128 of up to 39 digits, which a
// 64-bit SQLite INTEGER would silently truncate, corrupting exactly the
// comparison the restore path depends on.
//
// `content_hash` is nullable because one skip outcome genuinely has no hash:
// a source over the 10 MiB file ceiling is refused before it is read, and that
// length is reachable through the Worker protocol.
const SCHEMA_SQL = `
PRAGMA user_version = ${requireSchemaVersionLiteral(CACHE_SCHEMA_VERSION)};

CREATE TABLE generation_identity (
  singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
  vault_id TEXT NOT NULL,
  source_policy_hash TEXT NOT NULL
    CHECK(length(source_policy_hash) = 64 AND source_policy_hash NOT GLOB '*[^0-9a-f]*')
);

CREATE TABLE sources (
  source_key TEXT PRIMARY KEY,
  vault_id TEXT NOT NULL,
  path TEXT NOT NULL,
  source_format TEXT NOT NULL
    CHECK(source_format IN ('markdown','text','base','canvas','docx','pdf','excalidraw','excel','html')),
  format_identity TEXT NOT NULL
    CHECK(length(format_identity) = 64 AND format_identity NOT GLOB '*[^0-9a-f]*'),
  extraction_coverage TEXT NOT NULL
    CHECK(extraction_coverage IN (
      'indexed-complete','indexed-partial','skipped-no-extractable-text','unreadable','quarantined'
    )),
  outcome TEXT NOT NULL CHECK(outcome IN ('indexed','skipped')),
  content_hash TEXT,
  byte_length INTEGER NOT NULL CHECK(byte_length >= 0),
  mtime_nanos TEXT NOT NULL
    CHECK(mtime_nanos <> '' AND mtime_nanos NOT GLOB '*[^0-9]*'),
  retrieval_json TEXT NOT NULL CHECK(json_valid(retrieval_json)),
  exact_filename TEXT,
  exact_stem TEXT,
  exact_aliases_json TEXT NOT NULL CHECK(json_valid(exact_aliases_json)),
  exact_title TEXT,
  aliases_text TEXT NOT NULL,
  title_text TEXT NOT NULL,
  tags_text TEXT NOT NULL,
  chunk_count INTEGER NOT NULL CHECK(chunk_count >= 0),
  property_count INTEGER NOT NULL CHECK(property_count >= 0),
  property_scalar_count INTEGER NOT NULL CHECK(property_scalar_count >= 0),
  CHECK(outcome = 'skipped' OR content_hash IS NOT NULL),
  CHECK(
    (outcome = 'indexed' AND extraction_coverage IN ('indexed-complete','indexed-partial'))
    OR (outcome = 'skipped' AND extraction_coverage IN (
      'skipped-no-extractable-text','unreadable','quarantined'
    ))
  ),
  CHECK(outcome = 'indexed' OR (
    chunk_count = 0 AND property_count = 0 AND property_scalar_count = 0
  )),
  UNIQUE(vault_id, path)
);

-- The legacy column name remains because the frozen lexical binder selects it,
-- but it stores only compact display metadata, never the open property bag.
CREATE TABLE chunks (
  rowid INTEGER PRIMARY KEY CHECK(rowid > 0),
  source_key TEXT NOT NULL,
  chunk_id TEXT NOT NULL UNIQUE,
  vault_id TEXT NOT NULL,
  path TEXT NOT NULL,
  heading_path_json TEXT NOT NULL,
  locator_json TEXT CHECK(locator_json IS NULL OR json_valid(locator_json)),
  frontmatter_json TEXT NOT NULL CHECK(json_valid(frontmatter_json)),
  heading_text TEXT NOT NULL,
  exact_heading TEXT,
  content TEXT NOT NULL,
  identifiers_json TEXT NOT NULL CHECK(json_valid(identifiers_json))
);

CREATE INDEX chunks_by_source ON chunks(source_key);
CREATE INDEX chunks_exact_heading ON chunks(exact_heading)
  WHERE exact_heading IS NOT NULL;
CREATE INDEX sources_exact_filename ON sources(exact_filename, source_key)
  WHERE exact_filename IS NOT NULL;
CREATE INDEX sources_exact_stem ON sources(exact_stem, source_key)
  WHERE exact_stem IS NOT NULL;
CREATE INDEX sources_exact_title ON sources(exact_title, source_key)
  WHERE exact_title IS NOT NULL;

-- Exact aliases remain a relational projection because there are few per source.
-- Technical identifiers are much denser: one contentless detail-none FTS row per
-- chunk stores lossless single-token encodings without positions or a reverse
-- relational index. Canonical JSON remains in chunks for restore validation.
CREATE TABLE source_exact_aliases (
  value TEXT NOT NULL,
  source_key TEXT NOT NULL,
  PRIMARY KEY(value, source_key)
) WITHOUT ROWID;
CREATE INDEX source_exact_aliases_by_source
  ON source_exact_aliases(source_key, value);

CREATE VIRTUAL TABLE chunk_exact_identifier_fts USING fts5(
  token,
  content='',
  contentless_delete=1,
  detail=none,
  tokenize='ascii'
);

-- One row per top-level property is the durable source-level projection. The
-- canonical JSON is sufficient to rebuild a returned property bag; the root
-- scalar columns avoid reparsing for rules that address the property itself.
CREATE TABLE source_properties (
  rowid INTEGER PRIMARY KEY CHECK(rowid > 0),
  source_key TEXT NOT NULL,
  property_name TEXT NOT NULL,
  value_json TEXT NOT NULL CHECK(json_valid(value_json)),
  root_type TEXT NOT NULL
    CHECK(root_type IN ('null','boolean','i64','u64','real','string','date','array','object')),
  exact_value TEXT,
  numeric_value REAL,
  date_value TEXT,
  CHECK(root_type IN ('array','object') OR exact_value IS NOT NULL),
  CHECK(root_type NOT IN ('array','object') OR (
    exact_value IS NULL AND numeric_value IS NULL AND date_value IS NULL
  )),
  CHECK(root_type IN ('i64','u64','real') OR numeric_value IS NULL),
  CHECK(root_type = 'date' OR date_value IS NULL),
  UNIQUE(source_key, property_name)
);

-- Presence never opens an FTS cursor. The property name leads this B-tree so a
-- common property remains a single bounded lookup rather than a source scan.
CREATE INDEX source_properties_presence
  ON source_properties(property_name, source_key);

-- Every scalar occurrence contributes exactly once per source. Root scalars use
-- the empty JSON Pointer; array/map leaves use deterministic escaped pointers.
CREATE TABLE source_property_scalars (
  rowid INTEGER PRIMARY KEY CHECK(rowid > 0),
  source_key TEXT NOT NULL,
  property_name TEXT NOT NULL,
  json_pointer TEXT NOT NULL,
  scalar_type TEXT NOT NULL
    CHECK(scalar_type IN ('null','boolean','i64','u64','real','string','date')),
  exact_value TEXT NOT NULL,
  numeric_value REAL,
  date_value TEXT,
  CHECK(scalar_type IN ('i64','u64','real') OR numeric_value IS NULL),
  CHECK(scalar_type = 'date' OR date_value IS NULL),
  UNIQUE(source_key, property_name, json_pointer)
);

CREATE INDEX source_property_scalars_exact
  ON source_property_scalars(property_name, scalar_type, exact_value, source_key);
CREATE INDEX source_property_scalars_path_exact
  ON source_property_scalars(
    property_name, json_pointer, scalar_type, exact_value, source_key
  );
CREATE INDEX source_property_scalars_numeric
  ON source_property_scalars(property_name, numeric_value, source_key)
  WHERE numeric_value IS NOT NULL;
CREATE INDEX source_property_scalars_date
  ON source_property_scalars(property_name, date_value, source_key)
  WHERE date_value IS NOT NULL;

-- The lexical index remains separate and contentless. Property text has its own
-- contentless table so exact/presence rules never pay FTS cost. Types occupy
-- distinct columns: the same glyphs in a string, integer, real, boolean, or ISO
-- date cannot collide. One FTS document per top-level property deduplicates
-- repeated leaves before ranking; a later deadline manager can issue, count,
-- limit, and drop one property-text query per configured rule.
CREATE VIRTUAL TABLE source_property_text_fts USING fts5(
  string_value,
  integer_value,
  real_value,
  boolean_value,
  date_value,
  content='',
  contentless_delete=1,
  tokenize='unicode61 remove_diacritics 2'
);

-- Canonical lexical inputs are source-owned or chunk-local and occur once in
-- ordinary tables. The external-content view joins them without repeating an
-- unbounded title/tag/alias projection per chunk in durable canonical state.
CREATE VIEW chunk_search AS
SELECT
  c.rowid AS rowid,
  json_extract(s.retrieval_json, '$.filename') AS filename,
  json_extract(s.retrieval_json, '$.stem') AS stem,
  s.aliases_text AS aliases,
  s.title_text AS title,
  c.heading_text AS heading_text,
  s.path AS path_text,
  s.tags_text AS tags,
  c.content AS content
FROM chunks c JOIN sources s ON s.source_key = c.source_key;

-- External content lets FTS5's rank-1 integrity check compare every posting to
-- canonical source/chunk text. Ordinary queries still select only compact chunk
-- metadata and never hydrate the canonical content or open property rows.
CREATE VIRTUAL TABLE chunks_fts USING fts5(
  filename,
  stem,
  aliases,
  title,
  heading_text,
  path_text,
  tags,
  content,
  content='chunk_search',
  content_rowid='rowid',
  tokenize='unicode61 remove_diacritics 2'
);

`;

interface ExpectedSchemaObject {
  type: "index" | "table" | "view";
  name: string;
  table: string;
  sql: string | null;
}

// Exact objects emitted by the pinned 3.53.0 runtime for SCHEMA_SQL. Comparing
// names alone would accept a semantically different FTS declaration or an
// added trigger/table; comparing normalized SQL keeps the check fail-able.
const EXPECTED_SCHEMA_OBJECTS: readonly ExpectedSchemaObject[] = [
  { type: "index", name: "chunks_by_source", table: "chunks", sql: "CREATE INDEX chunks_by_source ON chunks(source_key)" },
  { type: "index", name: "chunks_exact_heading", table: "chunks", sql: "CREATE INDEX chunks_exact_heading ON chunks(exact_heading) WHERE exact_heading IS NOT NULL" },
  { type: "index", name: "source_exact_aliases_by_source", table: "source_exact_aliases", sql: "CREATE INDEX source_exact_aliases_by_source ON source_exact_aliases(source_key, value)" },
  { type: "index", name: "source_properties_presence", table: "source_properties", sql: "CREATE INDEX source_properties_presence ON source_properties(property_name, source_key)" },
  { type: "index", name: "source_property_scalars_date", table: "source_property_scalars", sql: "CREATE INDEX source_property_scalars_date ON source_property_scalars(property_name, date_value, source_key) WHERE date_value IS NOT NULL" },
  { type: "index", name: "source_property_scalars_exact", table: "source_property_scalars", sql: "CREATE INDEX source_property_scalars_exact ON source_property_scalars(property_name, scalar_type, exact_value, source_key)" },
  { type: "index", name: "source_property_scalars_numeric", table: "source_property_scalars", sql: "CREATE INDEX source_property_scalars_numeric ON source_property_scalars(property_name, numeric_value, source_key) WHERE numeric_value IS NOT NULL" },
  { type: "index", name: "source_property_scalars_path_exact", table: "source_property_scalars", sql: "CREATE INDEX source_property_scalars_path_exact ON source_property_scalars(property_name, json_pointer, scalar_type, exact_value, source_key)" },
  { type: "index", name: "sources_exact_filename", table: "sources", sql: "CREATE INDEX sources_exact_filename ON sources(exact_filename, source_key) WHERE exact_filename IS NOT NULL" },
  { type: "index", name: "sources_exact_stem", table: "sources", sql: "CREATE INDEX sources_exact_stem ON sources(exact_stem, source_key) WHERE exact_stem IS NOT NULL" },
  { type: "index", name: "sources_exact_title", table: "sources", sql: "CREATE INDEX sources_exact_title ON sources(exact_title, source_key) WHERE exact_title IS NOT NULL" },
  { type: "index", name: "sqlite_autoindex_chunks_1", table: "chunks", sql: null },
  { type: "index", name: "sqlite_autoindex_source_properties_1", table: "source_properties", sql: null },
  { type: "index", name: "sqlite_autoindex_source_property_scalars_1", table: "source_property_scalars", sql: null },
  { type: "index", name: "sqlite_autoindex_sources_1", table: "sources", sql: null },
  { type: "index", name: "sqlite_autoindex_sources_2", table: "sources", sql: null },
  { type: "table", name: "chunk_exact_identifier_fts", table: "chunk_exact_identifier_fts", sql: "CREATE VIRTUAL TABLE chunk_exact_identifier_fts USING fts5(token,content='',contentless_delete=1,detail=none,tokenize='ascii')" },
  { type: "table", name: "chunk_exact_identifier_fts_config", table: "chunk_exact_identifier_fts_config", sql: "CREATE TABLE 'chunk_exact_identifier_fts_config'(k PRIMARY KEY, v) WITHOUT ROWID" },
  { type: "table", name: "chunk_exact_identifier_fts_data", table: "chunk_exact_identifier_fts_data", sql: "CREATE TABLE 'chunk_exact_identifier_fts_data'(id INTEGER PRIMARY KEY, block BLOB)" },
  { type: "table", name: "chunk_exact_identifier_fts_docsize", table: "chunk_exact_identifier_fts_docsize", sql: "CREATE TABLE 'chunk_exact_identifier_fts_docsize'(id INTEGER PRIMARY KEY, sz BLOB, origin INTEGER)" },
  { type: "table", name: "chunk_exact_identifier_fts_idx", table: "chunk_exact_identifier_fts_idx", sql: "CREATE TABLE 'chunk_exact_identifier_fts_idx'(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID" },
  { type: "table", name: "chunks", table: "chunks", sql: "CREATE TABLE chunks (rowid INTEGER PRIMARY KEY CHECK(rowid > 0),source_key TEXT NOT NULL,chunk_id TEXT NOT NULL UNIQUE,vault_id TEXT NOT NULL,path TEXT NOT NULL,heading_path_json TEXT NOT NULL,locator_json TEXT CHECK(locator_json IS NULL OR json_valid(locator_json)),frontmatter_json TEXT NOT NULL CHECK(json_valid(frontmatter_json)),heading_text TEXT NOT NULL,exact_heading TEXT,content TEXT NOT NULL,identifiers_json TEXT NOT NULL CHECK(json_valid(identifiers_json)))" },
  { type: "table", name: "chunks_fts", table: "chunks_fts", sql: "CREATE VIRTUAL TABLE chunks_fts USING fts5(filename,stem,aliases,title,heading_text,path_text,tags,content,content='chunk_search',content_rowid='rowid',tokenize='unicode61 remove_diacritics 2')" },
  { type: "table", name: "chunks_fts_config", table: "chunks_fts_config", sql: "CREATE TABLE 'chunks_fts_config'(k PRIMARY KEY, v) WITHOUT ROWID" },
  { type: "table", name: "chunks_fts_data", table: "chunks_fts_data", sql: "CREATE TABLE 'chunks_fts_data'(id INTEGER PRIMARY KEY, block BLOB)" },
  { type: "table", name: "chunks_fts_docsize", table: "chunks_fts_docsize", sql: "CREATE TABLE 'chunks_fts_docsize'(id INTEGER PRIMARY KEY, sz BLOB)" },
  { type: "table", name: "chunks_fts_idx", table: "chunks_fts_idx", sql: "CREATE TABLE 'chunks_fts_idx'(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID" },
  { type: "table", name: "generation_identity", table: "generation_identity", sql: "CREATE TABLE generation_identity (singleton INTEGER PRIMARY KEY CHECK(singleton = 1),vault_id TEXT NOT NULL,source_policy_hash TEXT NOT NULL CHECK(length(source_policy_hash) = 64 AND source_policy_hash NOT GLOB '*[^0-9a-f]*'))" },
  { type: "table", name: "source_exact_aliases", table: "source_exact_aliases", sql: "CREATE TABLE source_exact_aliases (value TEXT NOT NULL,source_key TEXT NOT NULL,PRIMARY KEY(value, source_key)) WITHOUT ROWID" },
  { type: "table", name: "source_properties", table: "source_properties", sql: "CREATE TABLE source_properties (rowid INTEGER PRIMARY KEY CHECK(rowid > 0),source_key TEXT NOT NULL,property_name TEXT NOT NULL,value_json TEXT NOT NULL CHECK(json_valid(value_json)),root_type TEXT NOT NULL CHECK(root_type IN ('null','boolean','i64','u64','real','string','date','array','object')),exact_value TEXT,numeric_value REAL,date_value TEXT,CHECK(root_type IN ('array','object') OR exact_value IS NOT NULL),CHECK(root_type NOT IN ('array','object') OR (exact_value IS NULL AND numeric_value IS NULL AND date_value IS NULL)),CHECK(root_type IN ('i64','u64','real') OR numeric_value IS NULL),CHECK(root_type = 'date' OR date_value IS NULL),UNIQUE(source_key, property_name))" },
  { type: "table", name: "source_property_scalars", table: "source_property_scalars", sql: "CREATE TABLE source_property_scalars (rowid INTEGER PRIMARY KEY CHECK(rowid > 0),source_key TEXT NOT NULL,property_name TEXT NOT NULL,json_pointer TEXT NOT NULL,scalar_type TEXT NOT NULL CHECK(scalar_type IN ('null','boolean','i64','u64','real','string','date')),exact_value TEXT NOT NULL,numeric_value REAL,date_value TEXT,CHECK(scalar_type IN ('i64','u64','real') OR numeric_value IS NULL),CHECK(scalar_type = 'date' OR date_value IS NULL),UNIQUE(source_key, property_name, json_pointer))" },
  { type: "table", name: "source_property_text_fts", table: "source_property_text_fts", sql: "CREATE VIRTUAL TABLE source_property_text_fts USING fts5(string_value,integer_value,real_value,boolean_value,date_value,content='',contentless_delete=1,tokenize='unicode61 remove_diacritics 2')" },
  { type: "table", name: "source_property_text_fts_config", table: "source_property_text_fts_config", sql: "CREATE TABLE 'source_property_text_fts_config'(k PRIMARY KEY, v) WITHOUT ROWID" },
  { type: "table", name: "source_property_text_fts_data", table: "source_property_text_fts_data", sql: "CREATE TABLE 'source_property_text_fts_data'(id INTEGER PRIMARY KEY, block BLOB)" },
  { type: "table", name: "source_property_text_fts_docsize", table: "source_property_text_fts_docsize", sql: "CREATE TABLE 'source_property_text_fts_docsize'(id INTEGER PRIMARY KEY, sz BLOB, origin INTEGER)" },
  { type: "table", name: "source_property_text_fts_idx", table: "source_property_text_fts_idx", sql: "CREATE TABLE 'source_property_text_fts_idx'(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID" },
  { type: "table", name: "sources", table: "sources", sql: "CREATE TABLE sources (source_key TEXT PRIMARY KEY,vault_id TEXT NOT NULL,path TEXT NOT NULL,source_format TEXT NOT NULL CHECK(source_format IN ('markdown','text','base','canvas','docx','pdf','excalidraw','excel','html')),format_identity TEXT NOT NULL CHECK(length(format_identity) = 64 AND format_identity NOT GLOB '*[^0-9a-f]*'),extraction_coverage TEXT NOT NULL CHECK(extraction_coverage IN ('indexed-complete','indexed-partial','skipped-no-extractable-text','unreadable','quarantined')),outcome TEXT NOT NULL CHECK(outcome IN ('indexed','skipped')),content_hash TEXT,byte_length INTEGER NOT NULL CHECK(byte_length >= 0),mtime_nanos TEXT NOT NULL CHECK(mtime_nanos <> '' AND mtime_nanos NOT GLOB '*[^0-9]*'),retrieval_json TEXT NOT NULL CHECK(json_valid(retrieval_json)),exact_filename TEXT,exact_stem TEXT,exact_aliases_json TEXT NOT NULL CHECK(json_valid(exact_aliases_json)),exact_title TEXT,aliases_text TEXT NOT NULL,title_text TEXT NOT NULL,tags_text TEXT NOT NULL,chunk_count INTEGER NOT NULL CHECK(chunk_count >= 0),property_count INTEGER NOT NULL CHECK(property_count >= 0),property_scalar_count INTEGER NOT NULL CHECK(property_scalar_count >= 0),CHECK(outcome = 'skipped' OR content_hash IS NOT NULL),CHECK((outcome = 'indexed' AND extraction_coverage IN ('indexed-complete','indexed-partial')) OR (outcome = 'skipped' AND extraction_coverage IN ('skipped-no-extractable-text','unreadable','quarantined'))),CHECK(outcome = 'indexed' OR (chunk_count = 0 AND property_count = 0 AND property_scalar_count = 0)),UNIQUE(vault_id, path))" },
  { type: "view", name: "chunk_search", table: "chunk_search", sql: "CREATE VIEW chunk_search AS SELECT c.rowid AS rowid,json_extract(s.retrieval_json,'$.filename') AS filename,json_extract(s.retrieval_json,'$.stem') AS stem,s.aliases_text AS aliases,s.title_text AS title,c.heading_text AS heading_text,s.path AS path_text,s.tags_text AS tags,c.content AS content FROM chunks c JOIN sources s ON s.source_key = c.source_key" },
];

const SOURCE_COLUMNS_SQL = `
source_key, vault_id, path, source_format, format_identity, extraction_coverage, outcome,
content_hash, byte_length,
mtime_nanos, retrieval_json, exact_filename, exact_stem, exact_aliases_json, exact_title,
aliases_text, title_text, tags_text, chunk_count, property_count, property_scalar_count
`;

const SELECT_SOURCE_BY_KEY_SQL = `
SELECT ${SOURCE_COLUMNS_SQL}
FROM sources
WHERE source_key = ?
`;

const SELECT_SOURCE_BY_IDENTITY_SQL = `
SELECT ${SOURCE_COLUMNS_SQL}
FROM sources
WHERE vault_id = ? AND path = ?
`;

const SELECT_SOURCES_BY_VAULT_SQL = `
SELECT ${SOURCE_COLUMNS_SQL}
FROM sources
WHERE vault_id = ?
ORDER BY path
LIMIT ?
`;

const INSERT_SOURCE_SQL = `
INSERT INTO sources(${SOURCE_COLUMNS_SQL})
VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
`;

const INSERT_PROPERTY_SQL = `
INSERT INTO source_properties(
  rowid, source_key, property_name, value_json, root_type,
  exact_value, numeric_value, date_value
) VALUES(?, ?, ?, ?, ?, ?, ?, ?)
`;

const INSERT_PROPERTY_SCALAR_SQL = `
INSERT INTO source_property_scalars(
  source_key, property_name, json_pointer, scalar_type,
  exact_value, numeric_value, date_value
) VALUES(?, ?, ?, ?, ?, ?, ?)
`;

const INSERT_PROPERTY_TEXT_FTS_SQL = `
INSERT INTO source_property_text_fts(
  rowid, string_value, integer_value, real_value, boolean_value, date_value
) VALUES(?, ?, ?, ?, ?, ?)
`;

const INSERT_CHUNK_SQL = `
INSERT INTO chunks(
  rowid, source_key, chunk_id, vault_id, path, heading_path_json, locator_json, frontmatter_json,
  heading_text, exact_heading, content, identifiers_json
) VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
`;

const INSERT_CHUNK_FTS_SQL = `
INSERT INTO chunks_fts(
  rowid, filename, stem, aliases, title, heading_text,
  path_text, tags, content
) VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?)
`;

const INSERT_EXACT_ALIAS_SQL =
  "INSERT INTO source_exact_aliases(value, source_key) VALUES(?, ?)";
const INSERT_EXACT_IDENTIFIER_FTS_SQL =
  "INSERT INTO chunk_exact_identifier_fts(rowid, token) VALUES(?, ?)";

// Must run BEFORE the matching DELETE FROM chunks: the subquery reads the
// rowids out of `chunks`, so deleting the metadata rows first would silently
// orphan every FTS posting for that source.
const DELETE_SOURCE_FTS_SQL = `
DELETE FROM chunks_fts WHERE rowid IN (SELECT rowid FROM chunks WHERE source_key = ?)
`;

const DELETE_SOURCE_PROPERTY_FTS_SQL = `
DELETE FROM source_property_text_fts
WHERE rowid IN (SELECT rowid FROM source_properties WHERE source_key = ?)
`;

const DELETE_SOURCE_EXACT_IDENTIFIERS_SQL = `
DELETE FROM chunk_exact_identifier_fts
WHERE rowid IN (SELECT rowid FROM chunks WHERE source_key = ?)
`;
const DELETE_SOURCE_EXACT_ALIASES_SQL =
  "DELETE FROM source_exact_aliases WHERE source_key = ?";
const DELETE_SOURCE_CHUNKS_SQL = "DELETE FROM chunks WHERE source_key = ?";
const DELETE_SOURCE_PROPERTY_SCALARS_SQL =
  "DELETE FROM source_property_scalars WHERE source_key = ?";
const DELETE_SOURCE_PROPERTIES_SQL = "DELETE FROM source_properties WHERE source_key = ?";
const DELETE_SOURCE_SQL = "DELETE FROM sources WHERE source_key = ?";

// Seeded from BOTH tables. `chunks` alone is not enough: a posting that exists
// in `chunks_fts` without a matching metadata row is exactly the state the
// allocator has to route around, and such a posting is invisible to
// `MAX(rowid) FROM chunks`. Reusing its rowid would shadow it — the contentless
// index accepts the duplicate silently, keeps the shadowed posting alive across
// the next delete, and reconciliation would then see matching counts and no
// orphan. Allocating above both tables keeps any such posting visible as an
// orphan, which `runReconciliationCheck` does fail on.
const SELECT_MAX_CHUNK_ROWID_SQL = `
SELECT MAX(
  (SELECT COALESCE(MAX(rowid), 0) FROM chunks),
  (SELECT COALESCE(MAX(id), 0) FROM chunks_fts_docsize),
  (SELECT COALESCE(MAX(id), 0) FROM chunk_exact_identifier_fts_docsize)
)
`;

const SELECT_MAX_PROPERTY_ROWID_SQL = `
SELECT MAX(
  (SELECT COALESCE(MAX(rowid), 0) FROM source_properties),
  (SELECT COALESCE(MAX(rowid), 0) FROM source_property_text_fts)
)
`;

// A contentless FTS5 index accepts a duplicate rowid without complaint and
// keeps the shadowed posting alive across the next delete, and no
// integrity check can see it. Reconciling `chunks` against `chunks_fts` is
// the only check that can fail once the external-content cross-check is gone.
//
// The `sources` half is new with the freshness table: the per-source chunk
// tallies are the numbers a restore diff will trust, so they are checked
// against the real chunk rows rather than assumed.
const RECONCILE_SQL = `
SELECT
  (SELECT count(*) FROM generation_identity
     WHERE singleton = 1 AND vault_id = ? AND source_policy_hash = ?) AS identity,
  (SELECT count(*) FROM chunks) AS chunks,
  (SELECT count(*) FROM chunks WHERE rowid <= 0) AS nonpositive_chunks,
  (SELECT count(*) FROM chunks_fts_docsize) AS fts,
  (SELECT count(*) FROM chunks_fts_docsize WHERE id <= 0) AS nonpositive_fts,
  (SELECT count(*) FROM chunks_fts_docsize f LEFT JOIN chunks c ON c.rowid = f.id
     WHERE c.rowid IS NULL) AS orphan_fts,
  (SELECT count(*) FROM chunks c LEFT JOIN chunks_fts_docsize f ON f.id = c.rowid
     WHERE f.id IS NULL) AS missing_fts,
  (SELECT count(*) FROM source_properties) AS properties,
  (SELECT count(*) FROM source_properties WHERE rowid <= 0) AS nonpositive_properties,
  (SELECT count(*) FROM source_property_scalars) AS property_scalars,
  (SELECT count(*) FROM source_property_scalars WHERE rowid <= 0) AS nonpositive_property_scalars,
  (SELECT count(*) FROM source_property_text_fts) AS property_fts,
  (SELECT count(*) FROM source_property_text_fts WHERE rowid <= 0) AS nonpositive_property_fts,
  (SELECT count(*) FROM source_property_text_fts f
     LEFT JOIN source_properties p ON p.rowid = f.rowid
     WHERE p.rowid IS NULL) AS orphan_property_fts,
  (SELECT count(*) FROM source_properties p
     LEFT JOIN source_property_text_fts f ON f.rowid = p.rowid
     WHERE f.rowid IS NULL) AS missing_property_fts,
  (SELECT count(*) FROM sources) AS sources,
  (SELECT count(*) FROM sources WHERE outcome = 'indexed') AS indexed_sources,
  (SELECT COALESCE(SUM(chunk_count), 0) FROM sources) AS source_chunks,
  (SELECT COALESCE(SUM(property_count), 0) FROM sources) AS source_properties,
  (SELECT COALESCE(SUM(property_scalar_count), 0) FROM sources) AS source_property_scalars,
  (SELECT count(*) FROM source_exact_aliases) AS exact_aliases,
  (SELECT COALESCE(SUM(json_array_length(exact_aliases_json)), 0) FROM sources) AS source_exact_aliases,
  (SELECT count(*) FROM chunk_exact_identifier_fts_docsize) AS exact_identifier_fts,
  (SELECT count(*) FROM chunk_exact_identifier_fts_docsize WHERE id <= 0)
    AS nonpositive_exact_identifier_fts,
  (SELECT count(*) FROM chunk_exact_identifier_fts_docsize f
     LEFT JOIN chunks c ON c.rowid = f.id WHERE c.rowid IS NULL)
    AS orphan_exact_identifier_fts,
  (SELECT count(*) FROM chunks c
     LEFT JOIN chunk_exact_identifier_fts_docsize f ON f.id = c.rowid WHERE f.id IS NULL)
    AS missing_exact_identifier_fts,
  (SELECT count(*) FROM source_exact_aliases a LEFT JOIN sources s ON s.source_key = a.source_key
     WHERE s.source_key IS NULL) AS orphan_exact_aliases,
  (SELECT count(*) FROM chunks c LEFT JOIN sources s ON s.source_key = c.source_key
     WHERE s.source_key IS NULL) AS orphan_chunks,
  (SELECT count(*) FROM source_properties p LEFT JOIN sources s ON s.source_key = p.source_key
     WHERE s.source_key IS NULL OR s.outcome <> 'indexed') AS orphan_properties,
  (SELECT count(*) FROM source_property_scalars p
     LEFT JOIN source_properties r
       ON r.source_key = p.source_key AND r.property_name = p.property_name
     WHERE r.rowid IS NULL) AS orphan_property_scalars,
  (SELECT count(*) FROM sources s WHERE s.outcome = 'skipped' AND (
     EXISTS(SELECT 1 FROM chunks c WHERE c.source_key = s.source_key)
     OR EXISTS(SELECT 1 FROM source_properties p WHERE p.source_key = s.source_key)
     OR EXISTS(SELECT 1 FROM source_property_scalars p WHERE p.source_key = s.source_key)
  )) AS skipped_with_rows,
  (SELECT count(*) FROM sources s WHERE
     s.chunk_count <> (SELECT count(*) FROM chunks c WHERE c.source_key = s.source_key)
     OR s.property_count <>
       (SELECT count(*) FROM source_properties p WHERE p.source_key = s.source_key)
     OR s.property_scalar_count <>
       (SELECT count(*) FROM source_property_scalars p WHERE p.source_key = s.source_key)
  ) AS source_tally_mismatches,
  -- Post-eviction invariant. Every surviving row must carry the identity this
  -- build compiles for its own format. IS NOT rather than <> so a format
  -- missing from the bound identity map counts as a mismatch instead of
  -- evaluating to NULL and being dropped by the comparison.
  (SELECT count(*) FROM sources
     WHERE format_identity IS NOT json_extract(?, '$.' || source_format))
    AS foreign_format_identities
`;

interface ExistingGenerationState {
  documents: number;
  chunks: number;
  zeroChunkSources: number;
  sources: number;
  sourceFormatCounts: SourceFormatCounts;
  chunkingVersion: number;
  vaultId: string;
  sourcePolicyHash: string;
  exportImage: () => Uint8Array;
  close: () => void;
}

export class Fts5GenerationIndex {
  private documentCount = 0;
  private chunkCount = 0;
  private zeroChunkSourceCount = 0;
  private sourceCount = 0;
  private formatCounts = emptySourceFormatCounts();
  private observedChunkingVersion: number | null = null;
  private closed = false;
  private readonly limits: ResolvedFts5IndexLimits;
  private readonly effectiveDatabaseByteLimit: number;
  private readonly exportStrategy: (api: SQLiteApi) => Uint8Array;
  private readonly closeStrategy: () => void;
  private readonly compactOnExport: boolean;
  private latestLexicalTrace: InternalLexicalTrace | null = null;
  private restoreEvictions: RestoreEvictionReport = {
    stale_identity: emptySourceFormatTally(),
    disabled_format: emptySourceFormatTally(),
  };

  constructor(
    private readonly db: SQLiteDatabase,
    limits: Fts5IndexLimits = DEFAULT_INDEX_LIMITS,
    existing?: ExistingGenerationState,
    private readonly vaultId = "active",
    private readonly sourcePolicyHash = "629adc7dd37b09cc9e452f5307199d3b5a6965fa0078f7a2b372aa397ae536a8",
  ) {
    this.limits = resolveIndexLimits(limits);
    this.effectiveDatabaseByteLimit = configureDatabasePageLimit(db, this.limits);
    if (existing === undefined) {
      if (db.filename !== ":memory:") throw new Error("FTS5 generation is not in memory");
      try {
        db.exec(SCHEMA_SQL);
        db.exec(
          "INSERT INTO generation_identity(singleton, vault_id, source_policy_hash) VALUES(1, ?, ?)",
          { bind: [vaultId, sourcePolicyHash] },
        );
        installVocabularyTable(db);
      } catch (error) {
        throw translateSqliteCapacityError(error);
      }
      requireDatabaseWithinLimit(db, this.effectiveDatabaseByteLimit);
      this.exportStrategy = (api) => api.capi.sqlite3_js_db_export(this.db.pointer);
      this.closeStrategy = () => this.db.close();
      this.compactOnExport = true;
      return;
    }

    installVocabularyTable(db);
    if (existing.vaultId !== vaultId) throw new CacheImageInvalidError("cache vault identity differs");
    if (existing.sourcePolicyHash !== sourcePolicyHash) {
      throw new CacheImageInvalidError("cache source policy differs");
    }
    requireProjectedCounts(
      existing.documents,
      existing.chunks,
      existing.sources,
      this.limits,
    );
    requireDatabaseWithinLimit(db, this.effectiveDatabaseByteLimit);
    this.documentCount = existing.documents;
    this.chunkCount = existing.chunks;
    this.zeroChunkSourceCount = existing.zeroChunkSources;
    this.sourceCount = existing.sources;
    this.formatCounts = cloneSourceFormatCounts(existing.sourceFormatCounts);
    this.observedChunkingVersion = existing.chunks === 0 ? null : existing.chunkingVersion;
    this.exportStrategy = () => existing.exportImage();
    this.closeStrategy = existing.close;
    // The selected mechanism exports directly from JS blocks. Running VACUUM
    // before that export grows the non-shrinking WASM heap and defeats the
    // mechanism; restored images are already compact at the point they enter.
    this.compactOnExport = false;
  }

  get requiresPreExportCompaction(): boolean {
    return this.compactOnExport;
  }

  /** Indexed sources only. Skipped sources are recorded but are not documents. */
  get documents(): number {
    return this.documentCount;
  }

  get chunks(): number {
    return this.chunkCount;
  }

  /** Indexed source rows that produced no searchable chunks. */
  get zeroChunkSources(): number {
    return this.zeroChunkSourceCount;
  }

  get sourceGeneration(): WorkerSourceGeneration {
    return {
      documents: this.documentCount,
      chunks: this.chunkCount,
      zero_chunk_sources: this.zeroChunkSourceCount,
      source_format_counts: cloneSourceFormatCounts(this.formatCounts),
    };
  }

  /** Full durable SQLite footprint, including schema, indexes, FTS, and freelist pages. */
  get databaseBytes(): number {
    this.requireOpen();
    return measuredDatabaseBytes(this.db);
  }

  get databaseByteLimit(): number {
    return this.effectiveDatabaseByteLimit;
  }

  /** Every prepared source recorded in the freshness table, skips included. */
  get sources(): number {
    return this.sourceCount;
  }

  get sourceFormatCounts(): SourceFormatCounts {
    this.requireOpen();
    return cloneSourceFormatCounts(this.formatCounts);
  }

  /**
   * The single chunking contract every chunk in this generation was produced
   * under, or `null` while the generation holds no chunks. A generation that
   * mixed two chunkers would produce a cache image no single chunking version
   * could describe, so `applySourceChanges` refuses the batch that would do it.
   */
  get chunkingVersion(): number | null {
    return this.observedChunkingVersion;
  }

  replaceSource(preparation: SourcePreparation): void {
    this.applySourceChanges([preparation], []);
  }

  /**
   * `verifyIntegrity` reconciles `chunks` against `chunks_fts` inside the same
   * transaction. It defaults to off because a staging build runs many batches
   * and is gated once at `commitBuild`; callers that mutate a generation which
   * is already published have no later gate and must pass `true`.
   */
  applySourceChanges(
    preparations: readonly SourcePreparation[],
    removals: readonly SourceRemoval[],
    verifyIntegrity = false,
  ): void {
    this.requireOpen();
    if (preparations.length === 0 && removals.length === 0) {
      throw new Error("source change batch is empty");
    }

    const authoredChunkCount = sumSafe(preparations
      .filter((preparation) => preparation.kind === "indexed")
      .map((preparation) => preparation.chunks.length));
    if (authoredChunkCount > this.limits.maxChunks) throw new IndexCapacityError();
    const projected = preparations.map(projectPreparation);
    validateChangeIdentities(projected, removals);
    if (projected.some((change) => change.preparation.vault_id !== this.vaultId)
      || removals.some((removal) => removal.vault_id !== this.vaultId)) {
      throw new Error("source change belongs to a different vault");
    }

    const touched = new Map<string, StoredSource>();
    for (const removal of removals) {
      const stored = this.selectSourceByIdentity(removal.vault_id, removal.path);
      if (stored) touched.set(stored.source_key, stored);
    }
    for (const change of projected) {
      const byIdentity = this.selectSourceByIdentity(
        change.preparation.vault_id,
        change.preparation.path,
      );
      const byKey = this.selectSourceByKey(change.preparation.source_key);
      if (byIdentity && byIdentity.source_key !== change.preparation.source_key) {
        throw new Error("stored source identity does not match its prepared key");
      }
      if (byKey && (byKey.vault_id !== change.preparation.vault_id
        || byKey.path !== change.preparation.path)) {
        throw new Error("stored source key does not match its prepared identity");
      }
      if (byIdentity) touched.set(byIdentity.source_key, byIdentity);
      if (byKey) touched.set(byKey.source_key, byKey);
    }

    const stored = [...touched.values()];
    const indexed = projected.filter((change) => change.preparation.kind === "indexed");
    // Only indexed rows are documents. Counting every touched row here would
    // drive `documents` negative the second time an already-recorded skipped
    // source is re-prepared, turning a benign re-scan into a rejected batch.
    const removedDocuments = stored.filter((source) => source.outcome === "indexed").length;
    const removedChunks = sumSafe(stored.map((source) => source.chunk_count));
    const removedZeroChunkSources = stored.filter((source) =>
      source.outcome === "indexed" && source.chunk_count === 0).length;
    const addedChunks = sumSafe(indexed.map((change) => change.rows.length));
    const addedZeroChunkSources = indexed.filter((change) => change.rows.length === 0).length;
    const nextDocuments = this.documentCount - removedDocuments + indexed.length;
    const nextChunks = this.chunkCount - removedChunks + addedChunks;
    const nextZeroChunkSources = this.zeroChunkSourceCount
      - removedZeroChunkSources
      + addedZeroChunkSources;
    const nextSources = this.sourceCount - touched.size + projected.length;
    const nextFormatCounts = updatedSourceFormatCounts(this.formatCounts, stored, projected);
    const nextChunkingVersion = requireSingleChunkingVersion(
      this.observedChunkingVersion,
      projected,
    );
    requireProjectedCounts(nextDocuments, nextChunks, nextSources, this.limits);
    if (!Number.isSafeInteger(nextZeroChunkSources)
      || nextZeroChunkSources < 0
      || nextZeroChunkSources > nextDocuments) {
      throw new Error("projected zero-chunk source count is invalid");
    }

    let mutationError: unknown;
    try {
      this.db.transaction("IMMEDIATE", () => {
        try {
          // Each allocator is seeded from its metadata and contentless tables before
          // any delete, so a freed rowid can never shadow a surviving posting.
          let nextChunkRowid = requireRowidSeed(
            this.db.selectValue(SELECT_MAX_CHUNK_ROWID_SQL),
          );
          let nextPropertyRowid = requireRowidSeed(
            this.db.selectValue(SELECT_MAX_PROPERTY_ROWID_SQL),
          );
          for (const stored of touched.values()) {
            // Contentless postings must be cleared before their metadata rows.
            this.db.exec(DELETE_SOURCE_FTS_SQL, { bind: [stored.source_key] });
            this.db.exec(DELETE_SOURCE_PROPERTY_FTS_SQL, { bind: [stored.source_key] });
            this.db.exec(DELETE_SOURCE_EXACT_IDENTIFIERS_SQL, { bind: [stored.source_key] });
            this.db.exec(DELETE_SOURCE_EXACT_ALIASES_SQL, { bind: [stored.source_key] });
            this.db.exec(DELETE_SOURCE_CHUNKS_SQL, { bind: [stored.source_key] });
            this.db.exec(DELETE_SOURCE_PROPERTY_SCALARS_SQL, { bind: [stored.source_key] });
            this.db.exec(DELETE_SOURCE_PROPERTIES_SQL, { bind: [stored.source_key] });
            this.db.exec(DELETE_SOURCE_SQL, { bind: [stored.source_key] });
          }
          for (const change of projected) {
            let propertyCount = 0;
            let propertyScalarCount = 0;
            if (change.preparation.kind === "indexed") {
              for (const propertyName of Object.keys(change.frontmatter).sort(comparePaths)) {
                const value = change.frontmatter[propertyName]!;
                const rowid = ++nextPropertyRowid;
                if (!Number.isSafeInteger(rowid)) {
                  throw new Error("property rowid space exhausted");
                }
                const root = projectRoot(value);
                this.db.exec(INSERT_PROPERTY_SQL, {
                  bind: [
                    rowid,
                    change.preparation.source_key,
                    propertyName,
                    canonicalJson(value),
                    root.type,
                    root.exactValue,
                    root.numericValue,
                    root.dateValue,
                  ],
                });
                const aggregate = emptyPropertyTextAggregate();
                if (projectsSourcePropertySignals(change.preparation.format)) {
                  for (const leaf of iteratePropertyScalars(value)) {
                    addPropertyText(aggregate, leaf.scalar);
                    this.db.exec(INSERT_PROPERTY_SCALAR_SQL, {
                      bind: [
                        change.preparation.source_key,
                        propertyName,
                        leaf.jsonPointer,
                        leaf.scalar.type,
                        leaf.scalar.exactValue,
                        leaf.scalar.numericValue,
                        leaf.scalar.dateValue,
                      ],
                    });
                    propertyScalarCount += 1;
                  }
                }
                this.db.exec(INSERT_PROPERTY_TEXT_FTS_SQL, {
                  bind: [rowid, ...finishPropertyTextAggregate(aggregate)],
                });
                propertyCount += 1;
              }
            }
            for (const row of change.rows) {
              const rowid = ++nextChunkRowid;
              if (!Number.isSafeInteger(rowid)) throw new Error("chunk rowid space exhausted");
              this.db.exec(INSERT_CHUNK_SQL, {
                bind: [rowid, change.preparation.source_key, ...row.metadataBind],
              });
              this.db.exec(INSERT_CHUNK_FTS_SQL, { bind: [rowid, ...row.ftsBind] });
              this.db.exec(INSERT_EXACT_IDENTIFIER_FTS_SQL, {
                bind: [rowid, row.exactIdentifierMatch],
              });
            }
            for (const alias of change.preparation.normalized_exact.aliases) {
              this.db.exec(INSERT_EXACT_ALIAS_SQL, {
                bind: [alias, change.preparation.source_key],
              });
            }
            // The owning source row lands last, after its final deterministic tallies
            // are known. A SQLITE_FULL anywhere above rolls the complete source batch back.
            this.db.exec(INSERT_SOURCE_SQL, {
              bind: [
                change.preparation.source_key,
                change.preparation.vault_id,
                change.preparation.path,
                change.preparation.format,
                // Never a fallback: a format with no compiled identity must
                // fail the whole source batch rather than persist a row whose
                // reusability could never be proven.
                formatIdentity(change.preparation.format),
                change.preparation.coverage,
                change.preparation.kind,
                change.preparation.content_hash,
                change.preparation.byte_length,
                change.preparation.mtime_nanos,
                retrievalJson(change.preparation),
                change.preparation.normalized_exact.filename,
                change.preparation.normalized_exact.stem,
                JSON.stringify(change.preparation.normalized_exact.aliases),
                change.preparation.normalized_exact.title,
                change.preparation.kind === "indexed"
                  ? change.preparation.retrieval.aliases.join(" ")
                  : "",
                change.preparation.kind === "indexed"
                  ? sourceTitle(change.preparation, change.frontmatter)
                  : "",
                change.preparation.kind === "indexed" ? legacyTags(change.frontmatter) : "",
                change.rows.length,
                propertyCount,
                propertyScalarCount,
              ],
            });
          }
          if (verifyIntegrity) {
            this.runIntegrityCheck();
            // A published generation already passed the full canonical posting
            // comparison. This transaction changes only allocator-owned rows;
            // structural reconciliation catches incomplete deletion/insertion
            // without rescanning millions of unchanged terms on every update.
            this.runReconciliationCheck(
              nextChunks,
              nextDocuments,
              nextSources,
              false,
            );
          }
          requireDatabaseWithinLimit(this.db, this.effectiveDatabaseByteLimit);
        } catch (error) {
          mutationError = error;
          throw error;
        }
      });
    } catch (error) {
      throw translateSqliteCapacityError(mutationError ?? error);
    }

    this.documentCount = nextDocuments;
    this.chunkCount = nextChunks;
    this.zeroChunkSourceCount = nextZeroChunkSources;
    this.sourceCount = nextSources;
    this.formatCounts = nextFormatCounts;
    this.observedChunkingVersion = nextChunkingVersion;
  }

  planReconciliation(
    vaultId: string,
    current: readonly ReconciliationSourceMetadata[],
  ): Omit<ReconciliationPlanResult, "generation"> {
    this.requireOpen();
    if (vaultId !== this.vaultId) throw new IndexIntegrityError("vault identity is invalid");
    const rows = this.db.selectObjects(
      SELECT_SOURCES_BY_VAULT_SQL,
      [vaultId, onePastLimit(MAX_RECONCILIATION_SOURCES)],
    );
    if (rows.length > MAX_RECONCILIATION_SOURCES) throw new IndexCapacityError();
    const stored = new Map<string, StoredSource>();
    for (const row of rows) {
      const source = parseStoredSource([row]);
      if (source === null || source.vault_id !== vaultId || stored.has(source.path)) {
        throw new IndexIntegrityError("stored source inventory is invalid");
      }
      stored.set(source.path, source);
    }

    const storedSourceCount = stored.size;
    let matchedSourceCount = 0;
    const unchanged: string[] = [];
    const audit: Array<{ path: string; content_hash: string }> = [];
    const refresh: string[] = [];
    for (const source of current) {
      const previous = stored.get(source.path);
      if (previous) matchedSourceCount += 1;
      stored.delete(source.path);
      const previousWasOversized = previous?.outcome === "skipped"
        && previous.content_hash === null;
      if (previous
        && previous.byte_length === source.byte_length
        && previous.mtime_nanos === source.mtime_nanos
        && previousWasOversized === !source.indexable) {
        if (previousWasOversized) unchanged.push(source.path);
        else if (previous.content_hash !== null) {
          audit.push({ path: source.path, content_hash: previous.content_hash });
        } else {
          refresh.push(source.path);
        }
      } else {
        refresh.push(source.path);
      }
    }
    return {
      unchanged,
      audit,
      refresh,
      remove: [...stored.keys()].sort(comparePaths),
      stored_source_count: storedSourceCount,
      matched_source_count: matchedSourceCount,
    };
  }

  beginInternalLexicalTrace(
    clock: () => number = monotonicMilliseconds,
  ): InternalLexicalTraceHandle {
    const startedAtMs = checkedClock(clock);
    return {
      clock,
      startedAtMs,
      optionalDurationMs: 0,
      disposition: "empty_no_evidence",
      evidenceProbeCount: 0,
      matchedEvidenceProbeCount: 0,
      prefixProbeCount: 0,
      prefixExpansionCount: 0,
      plannedLaneCount: 0,
      executedLaneCount: 0,
      zeroObservationLaneCount: 0,
      saturatedLaneCount: 0,
      observationCount: 0,
      duplicateObservationCount: 0,
      collectionCapDiscardedObservationCount: 0,
      candidateCount: 0,
      resultCount: 0,
      resultLimit: 1,
      retainedCandidateTruncationCount: 0,
      candidateLimit: LEXICAL_CANDIDATE_LIMIT,
      uniqueCandidateLimitReached: false,
      laneKinds: new Map(),
      proofFields: new Map(),
      outcome: "complete",
      stages: [],
      finished: false,
    };
  }

  finishInternalLexicalTrace(handle: InternalLexicalTraceHandle): InternalLexicalTrace {
    if (handle.finished) throw new Error("internal lexical trace is already finished");
    handle.finished = true;
    const trace: InternalLexicalTrace = {
      schema_version: 1,
      disposition: handle.disposition,
      outcome: handle.outcome,
      total_duration_ms: elapsedMilliseconds(handle.startedAtMs, checkedClock(handle.clock)),
      optional_duration_ms: roundedMilliseconds(handle.optionalDurationMs),
      evidence_probe_count: handle.evidenceProbeCount,
      matched_evidence_probe_count: handle.matchedEvidenceProbeCount,
      prefix_probe_count: handle.prefixProbeCount,
      prefix_expansion_count: handle.prefixExpansionCount,
      planned_lane_count: handle.plannedLaneCount,
      executed_lane_count: handle.executedLaneCount,
      zero_observation_lane_count: handle.zeroObservationLaneCount,
      saturated_lane_count: handle.saturatedLaneCount,
      observation_count: handle.observationCount,
      duplicate_observation_count: handle.duplicateObservationCount,
      collection_cap_discarded_observation_count: handle.collectionCapDiscardedObservationCount,
      unique_candidate_count: handle.candidateCount,
      returned_count: handle.resultCount,
      result_limit: handle.resultLimit,
      retained_candidate_truncation_count: handle.retainedCandidateTruncationCount,
      candidate_limit: handle.candidateLimit,
      unique_candidate_limit_reached: handle.uniqueCandidateLimitReached,
      lane_kinds: finishLexicalAggregates(handle.laneKinds),
      proof_fields: finishLexicalAggregates(handle.proofFields),
      stage_count: handle.stages.length,
      candidate_count: handle.candidateCount,
      result_count: handle.resultCount,
      stages: handle.stages.map((stage) => ({ ...stage })),
    };
    const execution = projectInternalLexicalTrace(trace);
    if (!isWorkerLexicalExecution(execution)) {
      throw new Error("internal lexical execution is invalid");
    }
    const finishedTrace = isInternalLexicalTrace(trace as unknown)
      ? trace
      : {
          ...trace,
          optional_duration_ms: Math.min(trace.optional_duration_ms, trace.total_duration_ms),
          stage_count: 0,
          candidate_count: execution.unique_candidate_count,
          result_count: execution.returned_count,
          stages: [],
        };
    this.latestLexicalTrace = finishedTrace;
    return finishedTrace;
  }

  latestInternalLexicalTrace(): InternalLexicalTrace | null {
    return this.latestLexicalTrace === null
      ? null
      : {
          ...this.latestLexicalTrace,
          lane_kinds: this.latestLexicalTrace.lane_kinds.map((aggregate) => ({ ...aggregate })),
          proof_fields: this.latestLexicalTrace.proof_fields.map((aggregate) => ({ ...aggregate })),
          stages: this.latestLexicalTrace.stages.map((stage) => ({ ...stage })),
        };
  }

  observeQuery(
    probes: readonly EvidenceProbePlan[],
    trace?: InternalLexicalTraceHandle,
  ): QueryEvidenceObservation {
    this.requireOpen();
    requireActiveTrace(trace);
    const boundProbes = probes.map((probe) => ({ probe, bound: bindEvidenceProbe(probe) }));
    let identifierProbeMatched: boolean | null = null;
    const observedTerms: Array<{
      probe: Extract<EvidenceProbePlan, { plan_id: "term_support_v3" }>;
      bound: ReturnType<typeof bindEvidenceProbe>;
      matched: boolean;
    }> = [];
    const supportStarted = trace === undefined ? 0 : checkedClock(trace.clock);
    for (const { probe, bound } of boundProbes) {
      const matched = Number(this.db.selectValue(bound.exists.sql, bound.exists.bind)) === 1;
      if (probe.plan_id === "identifier_metadata_v3") {
        if (identifierProbeMatched !== null) throw new Error("duplicate identifier metadata probe");
        identifierProbeMatched = matched;
      } else {
        observedTerms.push({ probe, bound, matched });
      }
    }
    if (trace !== undefined) {
      trace.evidenceProbeCount += probes.length;
      trace.matchedEvidenceProbeCount += Number(identifierProbeMatched === true)
        + observedTerms.filter(({ matched }) => matched).length;
      pushTraceStage(trace, {
        kind: "evidence_support",
        mandatory: true,
        status: "completed",
        duration_ms: elapsedMilliseconds(supportStarted, checkedClock(trace.clock)),
        input_count: probes.length,
        output_count: Number(identifierProbeMatched === true)
          + observedTerms.filter(({ matched }) => matched).length,
        candidate_count: 0,
      });
    }

    const termSupport: QueryEvidenceObservation["term_support"] = [];
    const prefixExpansions: QueryEvidenceObservation["prefix_expansions"] = [];
    let prefixDuration = 0;
    let prefixProbeCount = 0;
    let prefixOutputCount = 0;
    for (const { probe, bound, matched } of observedTerms) {
      let terms: string[] = [];
      // Assistance no longer depends on the stem being absent from the vault.
      // A stem that exists somewhere else can still be an abbreviation of what
      // the reader meant here, and the binder only emits a prefix probe for
      // terms the planner considers eligible.
      if (bound.prefix !== null) {
        prefixProbeCount += 1;
        const started = trace === undefined ? 0 : checkedClock(trace.clock);
        terms = this.db.selectObjects(bound.prefix.sql, bound.prefix.bind).map((row) => {
          if (typeof row.term !== "string" || row.term.length === 0) {
            throw new Error("SQLite returned an invalid prefix expansion");
          }
          return row.term;
        });
        if (trace !== undefined) {
          const duration = elapsedMilliseconds(started, checkedClock(trace.clock));
          prefixDuration += duration;
          trace.optionalDurationMs += duration;
        }
      }
      if (terms.length > probe.max_prefix_expansions) terms.length = probe.max_prefix_expansions;
      // A stem that extends to nothing but itself needs no assistance: the
      // all-terms stage already requires it exactly. This mirrors the native
      // resolver so both engines plan the same stages for the same corpus.
      if (!terms.some((term) => term !== probe.prefix_stem)) terms = [];
      prefixOutputCount += terms.length;
      termSupport.push({
        probe_id: probe.probe_id,
        term_index: probe.term_index,
        document_frequency: matched ? 1 : 0,
        prefix_expansions: terms.length,
      });
      prefixExpansions.push({
        probe_id: probe.probe_id,
        term_index: probe.term_index,
        terms,
      });
    }
    if (trace !== undefined && prefixProbeCount > 0) {
      trace.prefixProbeCount += prefixProbeCount;
      trace.prefixExpansionCount += prefixOutputCount;
      pushTraceStage(trace, {
        kind: "evidence_prefix",
        mandatory: false,
        status: "completed",
        duration_ms: roundedMilliseconds(prefixDuration),
        input_count: prefixProbeCount,
        output_count: prefixOutputCount,
        candidate_count: 0,
      });
    }
    return {
      identifier_probe_matched: identifierProbeMatched,
      term_support: termSupport,
      prefix_expansions: prefixExpansions,
    };
  }

  search(
    plan: ExecutionPlan,
    limit: number,
    trace?: InternalLexicalTraceHandle,
  ): WorkerSearchHit[] {
    return this.searchWithCandidateWindow(plan, limit, trace).hits;
  }

  searchWithCandidateWindow(
    plan: ExecutionPlan,
    limit: number,
    trace?: InternalLexicalTraceHandle,
  ): Fts5SearchResult {
    this.requireOpen();
    requireActiveTrace(trace);
    requireExecutionPlanIdentity(plan);
    if (!Number.isSafeInteger(limit) || limit < 1 || limit > LEXICAL_CANDIDATE_LIMIT) {
      throw new RangeError("invalid FTS5 search limit");
    }
    if (trace !== undefined) {
      trace.disposition = plan.disposition;
      trace.plannedLaneCount = plan.stages.length;
      trace.resultLimit = limit;
      trace.candidateLimit = plan.max_total_candidates;
    }
    if (plan.disposition === "empty_no_evidence") {
      return {
        hits: [],
        candidate_window: {
          state: "exhausted",
          candidate_count: 0,
          candidate_limit: plan.max_total_candidates,
        },
        lexical_match_quality: "none",
      };
    }

    if (plan.disposition === "explicit_bypass") {
      const stage = plan.stages[0];
      if (stage === undefined) throw new Error("invalid explicit FTS5 execution plan");
      const started = trace === undefined ? 0 : checkedClock(trace.clock);
      const bound = bindSearchStage(stage, limit);
      const hits = this.db.selectObjects(bound.sql, bound.bind).map(parseSearchRow);
      const duration = trace === undefined
        ? 0
        : elapsedMilliseconds(started, checkedClock(trace.clock));
      if (trace !== undefined) {
        pushTraceStage(trace, {
          kind: stage.plan_id,
          mandatory: true,
          status: "completed",
          duration_ms: duration,
          input_count: limit,
          output_count: hits.length,
          candidate_count: hits.length,
        });
        recordLexicalLane(trace, stage, {
          observationCount: hits.length,
          addedUniqueCount: hits.length,
          duplicateObservationCount: 0,
          collectionCapDiscardedObservationCount: 0,
          saturated: hits.length === limit,
        });
        trace.candidateCount = hits.length;
        trace.resultCount = hits.length;
        trace.uniqueCandidateLimitReached = hits.length === plan.max_total_candidates;
      }
      return {
        hits: this.hydrateStoredExcerpts(hits),
        candidate_window: {
          state: hits.length === limit ? "unknown" : "exhausted",
          candidate_count: hits.length,
          candidate_limit: plan.max_total_candidates,
        },
        lexical_match_quality: hits.length === 0 ? "none" : "standard_only",
      };
    }

    const hits: SearchCandidate[] = [];
    const proofs: LexicalV2Proof[][] = [];
    const candidateByIdentity = new Map<string, number>();
    let anyLaneSaturated = false;
    const traceSummaries = new Map<InternalLexicalTraceStageKind, {
      mandatory: boolean;
      executed: boolean;
      duration: number;
      observed: Set<string>;
      added: Set<string>;
    }>();
    let fallbackEnabled: boolean | undefined;

    const skipLane = (stage: StagePlan, mandatory: boolean): void => {
      if (trace === undefined) return;
      let summary = traceSummaries.get(stage.plan_id);
      if (summary === undefined) {
        summary = {
          mandatory,
          executed: false,
          duration: 0,
          observed: new Set<string>(),
          added: new Set<string>(),
        };
        traceSummaries.set(stage.plan_id, summary);
      }
      recordSkippedLexicalLane(trace, stage);
    };

    for (const stage of plan.stages) {
      const stageLimit = stage.max_candidates;
      const mandatory = stage.plan_id !== "lexical_partial_coverage_v3"
        && stage.plan_id !== "lexical_prefix_metadata_v3"
        && stage.plan_id !== "lexical_prefix_v3";
      if (stage.condition === "if_fewer_than_minimum_standard_sources") {
        // Latched once against the distinct standard (non-exploratory) source
        // keys observed so far: this conditional lane always plans last, so
        // every prior hit at this point came from an unconditional lane.
        fallbackEnabled ??=
          new Set(hits.map((hit) => hit.source_key)).size < plan.min_standard_sources;
        if (!fallbackEnabled) {
          skipLane(stage, mandatory);
          continue;
        }
      }
      // Once the unique candidate window is already full, no further lane's
      // retrieval query can retain anything: skip its SQL entirely rather
      // than run it only to discard every row.
      if (hits.length === plan.max_total_candidates) {
        skipLane(stage, mandatory);
        continue;
      }
      const started = trace === undefined ? 0 : checkedClock(trace.clock);
      const bound = bindSearchStage(stage, stageLimit);
      const rows = this.db.selectObjects(bound.sql, bound.bind).map(parseSearchRow);
      const duration = trace === undefined
        ? 0
        : elapsedMilliseconds(started, checkedClock(trace.clock));
      if (!mandatory && trace !== undefined) trace.optionalDurationMs += duration;
      let summary: {
        mandatory: boolean;
        executed: boolean;
        duration: number;
        observed: Set<string>;
        added: Set<string>;
      } | undefined;
      if (trace !== undefined) {
        summary = traceSummaries.get(stage.plan_id);
        if (summary === undefined) {
          summary = {
            mandatory,
            executed: false,
            duration: 0,
            observed: new Set<string>(),
            added: new Set<string>(),
          };
          traceSummaries.set(stage.plan_id, summary);
        }
        summary.executed = true;
        summary.duration += duration;
      }
      const saturated = rows.length === stageLimit;
      anyLaneSaturated ||= saturated;
      let stageAddedUniqueCount = 0;
      let stageDuplicateObservationCount = 0;
      let stageCollectionCapDiscardedObservationCount = 0;
      for (const [engineOrdinal, hit] of rows.entries()) {
        const identity = `${hit.source_key}\0${hit.chunk_id}\0${hit.path}`;
        summary?.observed.add(identity);
        const proof: LexicalV2Proof = {
          field: stage.proof_field,
          kind: stage.proof_kind,
          lane_ordinal: stage.ordinal,
          engine_score: hit.score,
          engine_ordinal: engineOrdinal,
        };
        const known = candidateByIdentity.get(identity);
        if (known !== undefined) {
          stageDuplicateObservationCount += 1;
          const knownProofs = proofs[known];
          if (knownProofs !== undefined
            && knownProofs.length < MAX_LEXICAL_V2_PROOFS_PER_CANDIDATE
            && !knownProofs.some((candidateProof) =>
              candidateProof.field === proof.field
              && candidateProof.kind === proof.kind
              && candidateProof.lane_ordinal === proof.lane_ordinal)) {
            knownProofs.push(proof);
          }
          continue;
        }
        if (hits.length === plan.max_total_candidates) {
          stageCollectionCapDiscardedObservationCount += 1;
          continue;
        }
        candidateByIdentity.set(identity, hits.length);
        hits.push(hit);
        proofs.push([proof]);
        stageAddedUniqueCount += 1;
        summary?.added.add(identity);
      }
      if (trace !== undefined) {
        recordLexicalLane(trace, stage, {
          observationCount: rows.length,
          addedUniqueCount: stageAddedUniqueCount,
          duplicateObservationCount: stageDuplicateObservationCount,
          collectionCapDiscardedObservationCount:
            stageCollectionCapDiscardedObservationCount,
          saturated,
        });
      }
    }

    const rankCandidates: LexicalV2Candidate[] = hits.map((hit, index) => ({
      source: {
        authorization_scope: "in_plugin",
        source_key: hit.source_key,
      },
      chunk_id: hit.chunk_id,
      path: hit.path,
      proofs: proofs[index] ?? [],
    }));
    const ranked = finalizeLexicalV2RankWithRust({
      schema_version: LEXICAL_V2_RANK_SCHEMA_VERSION,
      profile_id: "lexical-v2",
      lane_count: plan.stages.length,
      ...(plan.emphasis === undefined ? {} : { emphasis: plan.emphasis }),
      candidates: rankCandidates,
    });
    const rankedHits = ranked.ordered_candidate_ordinals.map((ordinal, index) => {
      const hit = hits[ordinal];
      const score = ranked.selected_scores[index];
      if (hit === undefined || score === undefined) {
        throw new Error("Rust returned an invalid lexical-v2 rank order");
      }
      return { ...hit, score };
    });
    const visibleHits = rankedHits.slice(0, limit);
    const lexicalMatchQuality = lexicalMatchQualityFromProofKinds(
      ranked.selected_proof_kinds.slice(0, limit),
    );
    // `candidate_limit_reached` is true only when the 512-unique window is
    // actually full. A single lane saturating its own 256-row cap below that
    // total cannot claim the window is full, but also cannot claim there are
    // no more matches, so it reports `unknown` instead of a false positive.
    const candidateLimitReached = hits.length === plan.max_total_candidates;
    const state: WorkerCandidateWindow["state"] = candidateLimitReached
      ? "candidate_limit_reached"
      : anyLaneSaturated
        ? "unknown"
        : rankedHits.length > limit
          ? "more_available"
          : "exhausted";
    if (trace !== undefined) {
      for (const [kind, summary] of traceSummaries) {
        pushTraceStage(trace, {
          kind,
          mandatory: summary.mandatory,
          status: summary.executed ? "completed" : "skipped",
          duration_ms: summary.duration,
          input_count: plan.max_total_candidates,
          output_count: summary.added.size,
          candidate_count: summary.observed.size,
        });
      }
      trace.candidateCount = hits.length;
      trace.resultCount = visibleHits.length;
      trace.retainedCandidateTruncationCount = rankedHits.length - visibleHits.length;
      trace.uniqueCandidateLimitReached = hits.length === plan.max_total_candidates;
    }
    return {
      hits: this.hydrateStoredExcerpts(visibleHits),
      candidate_window: {
        state,
        candidate_count: hits.length,
        candidate_limit: plan.max_total_candidates,
      },
      lexical_match_quality: lexicalMatchQuality,
    };
  }

  private hydrateStoredExcerpts(hits: readonly SearchCandidate[]): WorkerSearchHit[] {
    if (hits.length === 0) return [];
    const placeholders = hits.map(() => "?").join(", ");
    const rows = this.db.selectObjects(`
      SELECT c.chunk_id, c.content, c.locator_json, s.source_format, s.extraction_coverage
      FROM chunks c JOIN sources s ON s.source_key = c.source_key
      WHERE c.chunk_id IN (${placeholders})
    `, hits.map((hit) => hit.chunk_id));
    if (rows.length !== hits.length) throw new Error("stored search content is incomplete");

    const byChunkId = new Map<string, {
      excerpt: string;
      format: SourceFormat;
      coverage: ExtractionCoverage;
      locator: SourceLocator | null;
    }>();
    for (const row of rows) {
      const locator = parseSourceLocatorJson(row.locator_json);
      if (!isBoundedString(row.chunk_id, 128)
        || typeof row.content !== "string"
        || row.content.length > 16_384
        || !isSourceFormat(row.source_format)
        || !isExtractionCoverage(row.extraction_coverage)
        || locator === undefined
        || !locatorMatchesFormat(locator, row.source_format)
        || byChunkId.has(row.chunk_id)) {
        throw new Error("SQLite returned invalid stored search content");
      }
      byChunkId.set(row.chunk_id, {
        excerpt: row.content,
        format: row.source_format,
        coverage: row.extraction_coverage,
        locator,
      });
    }
    return hits.map((hit) => {
      const stored = byChunkId.get(hit.chunk_id);
      if (stored === undefined) throw new Error("stored search content is incomplete");
      return {
        chunk_id: hit.chunk_id,
        vault_id: hit.vault_id,
        path: hit.path,
        heading_path: isPublicHeadingPath(hit.heading_path) ? hit.heading_path : [],
        score: hit.score,
        frontmatter: hit.frontmatter,
        ...stored,
      };
    });
  }

  assertIntegrity(validateExactProjection = true): void {
    this.requireOpen();
    try {
      this.runIntegrityCheck();
      this.runReconciliationCheck(
        this.chunkCount,
        this.documentCount,
        this.sourceCount,
        validateExactProjection,
      );
      requireDatabaseWithinLimit(this.db, this.effectiveDatabaseByteLimit);
    } catch {
      throw new Error("FTS5 integrity check failed");
    }
  }

  /**
   * Serializes the generation into a detached buffer. `sqlite3_js_db_export`
   * copies out of WASM memory, so the returned bytes can be transferred to the
   * host without touching the live, serving database.
   */
  exportImage(api: SQLiteApi): Uint8Array {
    this.requireOpen();
    const image = this.exportStrategy(api);
    if (!(image instanceof Uint8Array) || image.byteLength === 0) {
      throw new IndexIntegrityError("FTS5 generation produced no exportable image");
    }
    if (image.byteLength > this.limits.maxExportBytes) throw new IndexCapacityError();
    return image;
  }

  /**
   * Pre-publication compaction. `optimize` merges the FTS b-tree segments and
   * `VACUUM` rebuilds the image without the freed pages. `VACUUM` cannot run
   * inside a transaction, so this must never be called from
   * `applySourceChanges`.
   */
  compact(): void {
    this.requireOpen();
    try {
      this.db.exec("INSERT INTO chunks_fts(chunks_fts) VALUES('optimize')");
      this.db.exec(
        "INSERT INTO chunk_exact_identifier_fts(chunk_exact_identifier_fts) VALUES('optimize')",
      );
      this.db.exec(
        "INSERT INTO source_property_text_fts(source_property_text_fts) VALUES('optimize')",
      );
      this.db.exec("VACUUM");
      configureDatabasePageLimit(this.db, this.limits);
      requireDatabaseWithinLimit(this.db, this.effectiveDatabaseByteLimit);
    } catch (error) {
      throw translateSqliteCapacityError(error);
    }
  }

  /**
   * What `openRestoredFts5Generation` refused to reuse. Set once, at open time;
   * a generation built from scratch reports zeros because it reused nothing.
   */
  get evictions(): RestoreEvictionReport {
    return this.restoreEvictions;
  }

  /** @internal Only the restore path may state this, and only once. */
  recordRestoreEvictions(report: RestoreEvictionReport): void {
    this.restoreEvictions = report;
  }

  close(): void {
    if (this.closed) return;
    this.closed = true;
    this.closeStrategy();
    if (this.db.pointer !== undefined) throw new Error("SQLite database remained open");
    this.documentCount = 0;
    this.chunkCount = 0;
    this.zeroChunkSourceCount = 0;
    this.sourceCount = 0;
    this.formatCounts = emptySourceFormatCounts();
    this.observedChunkingVersion = null;
  }

  private selectSourceByKey(sourceKey: string): StoredSource | null {
    return parseStoredSource(this.db.selectObjects(SELECT_SOURCE_BY_KEY_SQL, [sourceKey]));
  }

  private selectSourceByIdentity(vaultId: string, path: string): StoredSource | null {
    return parseStoredSource(this.db.selectObjects(
      SELECT_SOURCE_BY_IDENTITY_SQL,
      [vaultId, path],
    ));
  }

  /**
   * Internal FTS5 structure check only. On a contentless table there is no
   * content table to compare against, so this can never observe a `chunks` /
   * `chunks_fts` divergence — `runReconciliationCheck` is what can fail.
   */
  private runIntegrityCheck(): void {
    try {
      this.db.exec("INSERT INTO chunks_fts(chunks_fts, rank) VALUES('integrity-check', 1)");
      this.db.exec(
        "INSERT INTO chunk_exact_identifier_fts(chunk_exact_identifier_fts, rank) "
          + "VALUES('integrity-check', 1)",
      );
      this.db.exec(
        "INSERT INTO source_property_text_fts(source_property_text_fts, rank) "
          + "VALUES('integrity-check', 1)",
      );
    } catch {
      throw new IndexIntegrityError("FTS5 postings disagree with canonical content");
    }
  }

  /**
   * The expected counts are passed in rather than read from the committed
   * fields: the in-transaction caller runs before the counters are advanced,
   * and comparing against the projected counts also checks the projection
   * arithmetic itself.
   */
  private runReconciliationCheck(
    expectedChunks: number,
    expectedDocuments: number,
    expectedSources: number,
    validateExactProjection = true,
  ): void {
    const rows = this.db.selectObjects(
      RECONCILE_SQL,
      [this.vaultId, this.sourcePolicyHash, JSON.stringify(FORMAT_IDENTITIES)],
    );
    if (rows.length !== 1) {
      throw new IndexIntegrityError("FTS5 reconciliation query returned no row");
    }
    const row = rows[0]!;
    if (!isNonNegativeSafeInteger(row.identity)
      || !isNonNegativeSafeInteger(row.chunks)
      || !isNonNegativeSafeInteger(row.nonpositive_chunks)
      || !isNonNegativeSafeInteger(row.fts)
      || !isNonNegativeSafeInteger(row.nonpositive_fts)
      || !isNonNegativeSafeInteger(row.orphan_fts)
      || !isNonNegativeSafeInteger(row.missing_fts)
      || !isNonNegativeSafeInteger(row.properties)
      || !isNonNegativeSafeInteger(row.nonpositive_properties)
      || !isNonNegativeSafeInteger(row.property_scalars)
      || !isNonNegativeSafeInteger(row.nonpositive_property_scalars)
      || !isNonNegativeSafeInteger(row.property_fts)
      || !isNonNegativeSafeInteger(row.nonpositive_property_fts)
      || !isNonNegativeSafeInteger(row.orphan_property_fts)
      || !isNonNegativeSafeInteger(row.missing_property_fts)
      || !isNonNegativeSafeInteger(row.sources)
      || !isNonNegativeSafeInteger(row.indexed_sources)
      || !isNonNegativeSafeInteger(row.source_chunks)
      || !isNonNegativeSafeInteger(row.source_properties)
      || !isNonNegativeSafeInteger(row.source_property_scalars)
      || !isNonNegativeSafeInteger(row.exact_aliases)
      || !isNonNegativeSafeInteger(row.source_exact_aliases)
      || !isNonNegativeSafeInteger(row.exact_identifier_fts)
      || !isNonNegativeSafeInteger(row.nonpositive_exact_identifier_fts)
      || !isNonNegativeSafeInteger(row.orphan_exact_identifier_fts)
      || !isNonNegativeSafeInteger(row.missing_exact_identifier_fts)
      || !isNonNegativeSafeInteger(row.orphan_exact_aliases)
      || !isNonNegativeSafeInteger(row.orphan_chunks)
      || !isNonNegativeSafeInteger(row.orphan_properties)
      || !isNonNegativeSafeInteger(row.orphan_property_scalars)
      || !isNonNegativeSafeInteger(row.skipped_with_rows)
      || !isNonNegativeSafeInteger(row.source_tally_mismatches)
      || !isNonNegativeSafeInteger(row.foreign_format_identities)) {
      throw new IndexIntegrityError("FTS5 reconciliation query returned invalid counts");
    }
    if (row.identity !== 1
      || row.nonpositive_chunks !== 0
      || row.nonpositive_fts !== 0
      || row.nonpositive_properties !== 0
      || row.nonpositive_property_scalars !== 0
      || row.nonpositive_property_fts !== 0
      || row.orphan_fts !== 0
      || row.missing_fts !== 0
      || row.chunks !== row.fts
      || row.properties !== row.property_fts
      || row.chunks !== expectedChunks
      || row.sources !== expectedSources
      || row.indexed_sources !== expectedDocuments
      // Per-source tallies must sum to the real row counts. No chunk, property,
      // scalar, or contentless posting may outlive the source-level row that
      // owns it, and skipped sources may never own indexed rows.
      || row.source_chunks !== row.chunks
      || row.source_properties !== row.properties
      || row.source_property_scalars !== row.property_scalars
      || row.exact_aliases !== row.source_exact_aliases
      || row.exact_identifier_fts !== row.chunks
      || row.nonpositive_exact_identifier_fts !== 0
      || row.orphan_exact_identifier_fts !== 0
      || row.missing_exact_identifier_fts !== 0
      || row.orphan_exact_aliases !== 0
      || row.orphan_chunks !== 0
      || row.orphan_properties !== 0
      || row.orphan_property_scalars !== 0
      || row.orphan_property_fts !== 0
      || row.missing_property_fts !== 0
      || row.skipped_with_rows !== 0
      || row.source_tally_mismatches !== 0
      || row.foreign_format_identities !== 0) {
      throw new IndexIntegrityError("FTS5 index and chunk metadata disagree");
    }
    if (validateExactProjection) {
      validateExactIdentifierProjection(
        this.db,
        (message) => new IndexIntegrityError(message),
      );
    }
  }

  private requireOpen(): void {
    if (this.closed) throw new Error("FTS5 generation is closed");
  }
}

function installVocabularyTable(db: SQLiteDatabase): void {
  // The exact-posting validator orders millions of instance rows by document.
  // Keep SQLite's sorter file-backed and its page cache bounded instead of
  // growing the shared WASM heap with the corpus.
  db.exec("PRAGMA temp_store = FILE");
  db.exec(
    "CREATE VIRTUAL TABLE IF NOT EXISTS temp.chunks_fts_vocab "
      + "USING fts5vocab(main, chunks_fts, 'col')",
  );
  db.exec(
    "CREATE VIRTUAL TABLE IF NOT EXISTS temp.chunk_exact_identifier_fts_vocab "
      + "USING fts5vocab(main, chunk_exact_identifier_fts, 'instance')",
  );
}

export function openFts5Generation(
  sqlite: SQLiteApi,
  limits: Fts5IndexLimits = DEFAULT_INDEX_LIMITS,
  vaultId = "active",
  sourcePolicyHash = "629adc7dd37b09cc9e452f5307199d3b5a6965fa0078f7a2b372aa397ae536a8",
): Fts5GenerationIndex {
  return new Fts5GenerationIndex(
    new sqlite.oo1.DB(":memory:", "c"),
    limits,
    undefined,
    vaultId,
    sourcePolicyHash,
  );
}

/**
 * Opens an already-digest-verified image through the plain-block VFS, validates
 * every stored fact before hydrating counters, and returns an index which owns
 * the VFS registration and block store for its full lifetime.
 */
export function openRestoredFts5Generation(
  sqlite: SQLiteApi,
  bytes: Uint8Array,
  chunkingVersion: number,
  limits: Fts5IndexLimits = DEFAULT_INDEX_LIMITS,
  expectedVaultId = "active",
  expectedSourcePolicyHash = "629adc7dd37b09cc9e452f5307199d3b5a6965fa0078f7a2b372aa397ae536a8",
  enabledSourceFormats: readonly SourceFormat[] = SOURCE_FORMATS,
): Fts5GenerationIndex {
  let handle: BlockVfsHandle | null = null;
  try {
    handle = openPlainBlockVfs(sqlite, bytes);
    const db = handle.db;
    // Restore validation scans every canonical and derived row. Bound SQLite's
    // page cache so those reads do not grow the shared WASM heap with image size.
    db.exec("PRAGMA cache_size = -512");
    const storedVersion = Number(db.selectValue("PRAGMA user_version"));
    if (storedVersion !== CACHE_SCHEMA_VERSION) {
      throw new CacheVersionMismatchError();
    }
    validateExactSchema(db);
    installVocabularyTable(db);
    const resolvedLimits = resolveIndexLimits(limits);
    const effectiveDatabaseByteLimit = configureDatabasePageLimit(db, resolvedLimits);
    requireDatabaseWithinLimit(db, effectiveDatabaseByteLimit);
    let integrity: unknown;
    try {
      integrity = db.selectValue("PRAGMA integrity_check");
    } catch {
      throw new CacheImageInvalidError("cache image failed SQLite integrity validation");
    }
    if (integrity !== "ok") {
      throw new CacheImageInvalidError("cache image failed SQLite integrity validation");
    }
    try {
      db.exec("INSERT INTO chunks_fts(chunks_fts, rank) VALUES('integrity-check', 1)");
      db.exec(
        "INSERT INTO chunk_exact_identifier_fts(chunk_exact_identifier_fts, rank) "
          + "VALUES('integrity-check', 1)",
      );
      db.exec(
        "INSERT INTO source_property_text_fts(source_property_text_fts, rank) "
          + "VALUES('integrity-check', 1)",
      );
    } catch {
      throw new CacheImageInvalidError("cache image failed FTS5 integrity validation");
    }
    validatePositiveRestoredRowids(db);
    // Eviction happens here, before the inventory is read, so every count,
    // every reconciliation plan, and every query afterwards is computed from
    // surviving rows alone. Deriving the tallies from what is left is also why
    // no ledger arithmetic can go wrong: nothing is decremented.
    const evictions = projectRestoredSources(db, enabledSourceFormats);
    requireDatabaseWithinLimit(db, effectiveDatabaseByteLimit);
    const inventory = readRestoredInventory(
      db,
      limits,
      expectedVaultId,
      expectedSourcePolicyHash,
    );
    validateChunkFtsBijection(db);
    validateExactIdentifierFtsBijection(db);
    validatePropertyFtsBijection(db);
    rebuildCanonicalPropertyFts(db);
    try {
      db.exec("INSERT INTO chunks_fts(chunks_fts, rank) VALUES('integrity-check', 1)");
      db.exec(
        "INSERT INTO chunk_exact_identifier_fts(chunk_exact_identifier_fts, rank) "
          + "VALUES('integrity-check', 1)",
      );
      db.exec(
        "INSERT INTO source_property_text_fts(source_property_text_fts, rank) "
          + "VALUES('integrity-check', 1)",
      );
    } catch (error) {
      throw translateSqliteCapacityError(error);
    }
    requireDatabaseWithinLimit(db, effectiveDatabaseByteLimit);
    const ownedHandle = handle;
    const index = new Fts5GenerationIndex(db, limits, {
      ...inventory,
      chunkingVersion,
      vaultId: expectedVaultId,
      sourcePolicyHash: expectedSourcePolicyHash,
      exportImage: () => ownedHandle.exportImage(),
      close: () => ownedHandle.close(),
    }, expectedVaultId, expectedSourcePolicyHash);
    index.recordRestoreEvictions(evictions);
    try {
      index.assertIntegrity();
    } catch {
      index.close();
      throw new CacheImageInvalidError("cache image metadata and postings disagree");
    }
    handle = null;
    return index;
  } catch (error) {
    handle?.close();
    if (error instanceof CacheVersionMismatchError
      || error instanceof CacheImageInvalidError
      || error instanceof IndexCapacityError) {
      throw error;
    }
    throw error;
  }
}

/**
 * Deletes, before anything observes the restored image, every source row this
 * build refuses to reuse.
 *
 * Two independent reasons, deliberately kept apart because they are different
 * claims:
 *
 * * **Stale identity.** The row's format identity is not the one this build
 *   compiles for that format, so the extractor that produced it is gone. The
 *   row is evidence about a pipeline that no longer exists; it is removed and
 *   the source is re-read by the ordinary reconciliation that follows.
 * * **Disabled format.** The row is perfectly valid, but the user no longer
 *   wants that format indexed. Removal is justified by configuration, so it
 *   needs no filesystem probe: it involves no I/O and cannot be transiently
 *   wrong, unlike an absent file which might only be an unreachable vault.
 *
 * This is a mandatory transformation at open time, never a read-time filter.
 * Everything downstream — the inventory, the reconciliation plan, the search
 * path — then holds by construction instead of by remembering to check. The
 * restore path publishes the generation as searchable before reconciling, so a
 * filter applied any later would answer queries from rows this build has
 * already refused.
 */
function projectRestoredSources(
  db: SQLiteDatabase,
  enabledFormats: readonly SourceFormat[],
): RestoreEvictionReport {
  const identities = JSON.stringify(FORMAT_IDENTITIES);
  const enabled = JSON.stringify([...enabledFormats]);
  const report: RestoreEvictionReport = {
    stale_identity: emptySourceFormatTally(),
    disabled_format: emptySourceFormatTally(),
  };
  db.transaction("IMMEDIATE", () => {
    // `IS NOT` rather than `<>`: a format absent from the compiled identity map
    // yields NULL, and `<>` would evaluate to NULL and be dropped by the WHERE,
    // silently retaining exactly the row that can least prove itself.
    evictProjectedSources(
      db,
      `SELECT source_key, source_format FROM sources
       WHERE format_identity IS NOT json_extract(?, '$.' || source_format)
       ORDER BY source_key`,
      [identities],
      report.stale_identity,
    );
    evictProjectedSources(
      db,
      `SELECT source_key, source_format FROM sources
       WHERE source_format NOT IN (SELECT value FROM json_each(?))
       ORDER BY source_key`,
      [enabled],
      report.disabled_format,
    );
  });
  return report;
}

function evictProjectedSources(
  db: SQLiteDatabase,
  selectSql: string,
  bind: unknown[],
  tally: SourceFormatTally,
): void {
  const rows = db.selectObjects(selectSql, bind);
  for (const row of rows) {
    if (typeof row.source_key !== "string" || !isSourceFormat(row.source_format)) {
      throw new CacheImageInvalidError("cache source inventory is invalid");
    }
    // Same order as an ordinary source replacement: contentless postings must
    // be cleared while the metadata rows that name their rowids still exist.
    db.exec(DELETE_SOURCE_FTS_SQL, { bind: [row.source_key] });
    db.exec(DELETE_SOURCE_PROPERTY_FTS_SQL, { bind: [row.source_key] });
    db.exec(DELETE_SOURCE_EXACT_IDENTIFIERS_SQL, { bind: [row.source_key] });
    db.exec(DELETE_SOURCE_EXACT_ALIASES_SQL, { bind: [row.source_key] });
    db.exec(DELETE_SOURCE_CHUNKS_SQL, { bind: [row.source_key] });
    db.exec(DELETE_SOURCE_PROPERTY_SCALARS_SQL, { bind: [row.source_key] });
    db.exec(DELETE_SOURCE_PROPERTIES_SQL, { bind: [row.source_key] });
    db.exec(DELETE_SOURCE_SQL, { bind: [row.source_key] });
    tally[row.source_format] += 1;
  }
}

function validateExactSchema(
  db: SQLiteDatabase,
  expectedObjects: readonly ExpectedSchemaObject[] = EXPECTED_SCHEMA_OBJECTS,
): void {
  const rows = db.selectObjects(`
    SELECT type, name, tbl_name, sql
    FROM sqlite_schema
    WHERE type IN ('table', 'index', 'view', 'trigger')
    ORDER BY type, name
  `);
  if (rows.length !== expectedObjects.length) {
    throw new CacheImageInvalidError("cache image schema object set differs");
  }
  for (let index = 0; index < expectedObjects.length; index += 1) {
    const actual = rows[index];
    const expected = expectedObjects[index];
    if (!actual
      || !expected
      || actual.type !== expected.type
      || actual.name !== expected.name
      || actual.tbl_name !== expected.table
      || !(actual.sql === null || typeof actual.sql === "string")
      || normalizeSchemaSql(actual.sql) !== normalizeSchemaSql(expected.sql)) {
      throw new CacheImageInvalidError("cache image schema object differs");
    }
  }
}

function normalizeSchemaSql(value: string | null): string | null {
  return value === null ? null : value.replace(/\s+/gu, " ").replace(/\s*([(),=])\s*/gu, "$1").trim();
}

function readRestoredInventory(
  db: SQLiteDatabase,
  limits: Fts5IndexLimits,
  expectedVaultId: string,
  expectedSourcePolicyHash: string,
): {
  documents: number;
  chunks: number;
  zeroChunkSources: number;
  sources: number;
  sourceFormatCounts: SourceFormatCounts;
} {
  const resolvedLimits = resolveIndexLimits(limits);
  const identityRows = db.selectObjects(
    "SELECT singleton, vault_id, source_policy_hash FROM generation_identity LIMIT 2",
  );
  if (identityRows.length !== 1
    || identityRows[0]?.singleton !== 1
    || identityRows[0]?.vault_id !== expectedVaultId
    || identityRows[0]?.source_policy_hash !== expectedSourcePolicyHash) {
    throw new CacheImageInvalidError("cache vault identity is invalid");
  }
  const sourceRows = db.selectObjects(
    `SELECT ${SOURCE_COLUMNS_SQL} FROM sources ORDER BY source_key LIMIT ?`,
    [onePastLimit(resolvedLimits.maxSources)],
  );
  if (sourceRows.length > resolvedLimits.maxSources) throw new IndexCapacityError();

  let documents = 0;
  let zeroChunkSources = 0;
  const sourceFormatCounts = emptySourceFormatCounts();
  const sourcesByKey = new Map<string, StoredSource>();
  for (const row of sourceRows) {
    let source: StoredSource | null;
    try {
      source = parseStoredSource([row]);
    } catch {
      throw new CacheImageInvalidError("cache source inventory is invalid");
    }
    if (source === null
      || source.vault_id !== expectedVaultId
      || sourcesByKey.has(source.source_key)) {
      throw new CacheImageInvalidError("cache source inventory is invalid");
    }
    sourcesByKey.set(source.source_key, source);
    sourceFormatCounts[source.source_format][source.extraction_coverage] += 1;
    if (source.outcome === "indexed") {
      documents += 1;
      if (source.chunk_count === 0) zeroChunkSources += 1;
    }
  }

  validateRestoredProperties(db, sourcesByKey);
  const legacyBySource = readCanonicalLegacyProjections(db, sourcesByKey);
  for (const source of sourcesByKey.values()) {
    const legacy = legacyBySource.get(source.source_key) ?? emptyLegacyProjection();
    const titleProjectionIsValid = source.source_format === "html"
      ? legacy.title === ""
        && (source.title_text.length !== 0 || source.exact_title === null)
      : source.title_text === legacy.title;
    if (JSON.stringify(source.retrieval) !== JSON.stringify(expectedRetrieval(source.path, legacy))
      || source.aliases_text !== legacy.aliases.join(" ")
      || !titleProjectionIsValid
      || source.tags_text !== legacy.tags) {
      throw new CacheImageInvalidError("cache source retrieval metadata is invalid");
    }
    const projectedAliases = readExactProjectionValues(
      db,
      "SELECT value FROM source_exact_aliases WHERE source_key = ? ORDER BY value",
      [source.source_key],
    );
    if (!sameStringSet(projectedAliases, source.exact_aliases)) {
      throw new CacheImageInvalidError("cache exact alias projection is invalid");
    }
  }

  // Do not count and trust chunk rows. Read at most one beyond the configured
  // ceiling, then validate every canonical chunk-local field before publication.
  const chunkRows = db.selectObjects(`
    SELECT rowid, source_key, chunk_id, vault_id, path, heading_path_json, locator_json,
      frontmatter_json, heading_text, exact_heading, content, identifiers_json
    FROM chunks
    ORDER BY rowid
    LIMIT ?
  `, [onePastLimit(resolvedLimits.maxChunks)]);
  if (chunkRows.length > resolvedLimits.maxChunks) throw new IndexCapacityError();
  for (const row of chunkRows) validateRestoredChunk(row, sourcesByKey, legacyBySource);

  return {
    documents,
    chunks: chunkRows.length,
    zeroChunkSources,
    sources: sourceRows.length,
    sourceFormatCounts,
  };
}

function validateRestoredChunk(
  row: Record<string, unknown>,
  sourcesByKey: ReadonlyMap<string, StoredSource>,
  legacyBySource: ReadonlyMap<string, LegacyProjection>,
): void {
  const identifiers = parseIdentifiersJson(row.identifiers_json);
  const locator = parseSourceLocatorJson(row.locator_json);
  if (!isPositiveSafeInteger(row.rowid)
    || !isBoundedString(row.source_key, 128)
    || !isBoundedString(row.chunk_id, 128)
    || !isBoundedString(row.vault_id, 1_024)
    || row.vault_id.trim().length === 0
    || !isNormalizedVaultRelativePath(row.path)
    || parseHeadingPathJson(row.heading_path_json) === null
    || locator === undefined
    || parseDisplayFrontmatterJson(row.frontmatter_json) === null
    || typeof row.heading_text !== "string"
    || !(row.exact_heading === null || isBoundedNormalizedExact(row.exact_heading))
    || typeof row.content !== "string"
    || identifiers === null) {
    throw new CacheImageInvalidError("cache chunk inventory is invalid");
  }
  const source = sourcesByKey.get(row.source_key);
  const legacy = legacyBySource.get(row.source_key) ?? emptyLegacyProjection();
  const displayTitle = source?.source_format === "html" ? source.title_text : legacy.title;
  if (!source
    || source.outcome !== "indexed"
    || row.vault_id !== source.vault_id
    || row.path !== source.path
    || !locatorMatchesFormat(locator, source.source_format)
    || row.frontmatter_json !== displayFrontmatterJsonFromTitle(displayTitle, source.source_format)) {
    throw new CacheImageInvalidError("cache chunk identity does not match its source");
  }
}

function readExactProjectionValues(
  db: SQLiteDatabase,
  sql: string,
  bind: readonly unknown[],
): string[] {
  const values = db.selectObjects(sql, bind).map((row) => row.value);
  if (!values.every(isBoundedNormalizedExact)
    || new Set(values).size !== values.length) {
    throw new CacheImageInvalidError("cache exact projection is invalid");
  }
  return values as string[];
}

function validatePositiveRestoredRowids(db: SQLiteDatabase): void {
  const row = db.selectObjects(`
    SELECT
      EXISTS(SELECT 1 FROM chunks WHERE rowid <= 0) AS chunks,
      EXISTS(SELECT 1 FROM chunks_fts_docsize WHERE id <= 0) AS chunks_fts,
      EXISTS(SELECT 1 FROM chunk_exact_identifier_fts_docsize WHERE id <= 0)
        AS exact_identifier_fts,
      EXISTS(SELECT 1 FROM source_properties WHERE rowid <= 0) AS properties,
      EXISTS(SELECT 1 FROM source_property_scalars WHERE rowid <= 0) AS scalars,
      EXISTS(SELECT 1 FROM source_property_text_fts WHERE rowid <= 0) AS property_fts
  `)[0];
  if (!row || Object.values(row).some((value) => value !== 0)) {
    throw new CacheImageInvalidError("cache contains nonpositive rowids");
  }
}

function validateChunkFtsBijection(db: SQLiteDatabase): void {
  const row = db.selectObjects(`
    SELECT
      (SELECT count(*) FROM chunks) AS chunks,
      (SELECT count(*) FROM chunks_fts_docsize) AS chunk_fts,
      (SELECT count(*) FROM chunks c
       LEFT JOIN chunks_fts_docsize f ON f.id = c.rowid
       WHERE f.id IS NULL) AS missing,
      (SELECT count(*) FROM chunks_fts_docsize f
       LEFT JOIN chunks c ON c.rowid = f.id
       WHERE c.rowid IS NULL) AS orphaned
  `)[0];
  if (!row
    || !isNonNegativeSafeInteger(row.chunks)
    || !isNonNegativeSafeInteger(row.chunk_fts)
    || !isNonNegativeSafeInteger(row.missing)
    || !isNonNegativeSafeInteger(row.orphaned)
    || row.chunks !== row.chunk_fts
    || row.missing !== 0
    || row.orphaned !== 0) {
    throw new CacheImageInvalidError("cache chunk postings do not match canonical rows");
  }
}

function validateExactIdentifierFtsBijection(db: SQLiteDatabase): void {
  const row = db.selectObjects(`
    SELECT
      (SELECT count(*) FROM chunks) AS chunks,
      (SELECT count(*) FROM chunk_exact_identifier_fts_docsize) AS exact_fts,
      (SELECT count(*) FROM chunks c
       LEFT JOIN chunk_exact_identifier_fts_docsize f ON f.id = c.rowid
       WHERE f.id IS NULL) AS missing,
      (SELECT count(*) FROM chunk_exact_identifier_fts_docsize f
       LEFT JOIN chunks c ON c.rowid = f.id
       WHERE c.rowid IS NULL) AS orphaned
  `)[0];
  if (!row
    || !isNonNegativeSafeInteger(row.chunks)
    || !isNonNegativeSafeInteger(row.exact_fts)
    || !isNonNegativeSafeInteger(row.missing)
    || !isNonNegativeSafeInteger(row.orphaned)
    || row.chunks !== row.exact_fts
    || row.missing !== 0
    || row.orphaned !== 0) {
    throw new CacheImageInvalidError("cache exact identifier rows do not match canonical chunks");
  }
}

function validatePropertyFtsBijection(db: SQLiteDatabase): void {
  const row = db.selectObjects(`
    SELECT
      (SELECT count(*) FROM source_properties) AS properties,
      (SELECT count(*) FROM source_property_text_fts) AS property_fts,
      (SELECT count(*) FROM source_properties p
       LEFT JOIN source_property_text_fts f ON f.rowid = p.rowid
       WHERE f.rowid IS NULL) AS missing,
      (SELECT count(*) FROM source_property_text_fts f
       LEFT JOIN source_properties p ON p.rowid = f.rowid
       WHERE p.rowid IS NULL) AS orphaned
  `)[0];
  if (!row
    || !isNonNegativeSafeInteger(row.properties)
    || !isNonNegativeSafeInteger(row.property_fts)
    || !isNonNegativeSafeInteger(row.missing)
    || !isNonNegativeSafeInteger(row.orphaned)
    || row.properties !== row.property_fts
    || row.missing !== 0
    || row.orphaned !== 0) {
    throw new CacheImageInvalidError("cache property postings do not match canonical rows");
  }
}

function rebuildCanonicalPropertyFts(db: SQLiteDatabase): void {
  try {
    db.transaction("IMMEDIATE", () => {
      db.exec("DELETE FROM source_property_text_fts");
      const pageSize = 100;
      let afterRowid = 0;
      while (true) {
        const rows = db.selectObjects(`
          SELECT p.rowid, p.value_json, s.source_format
          FROM source_properties AS p
          JOIN sources AS s ON s.source_key = p.source_key
          WHERE p.rowid > ?
          ORDER BY p.rowid
          LIMIT ?
        `, [afterRowid, pageSize]);
        if (rows.length === 0) break;
        for (const row of rows) {
          if (!isPositiveSafeInteger(row.rowid)
            || typeof row.value_json !== "string"
            || !isSourceFormat(row.source_format)) {
            throw new CacheImageInvalidError("cache property inventory is invalid");
          }
          const value = parsePropertyValueJson(row.value_json);
          if (value === undefined) {
            throw new CacheImageInvalidError("cache property inventory is invalid");
          }
          const aggregate = emptyPropertyTextAggregate();
          if (projectsSourcePropertySignals(row.source_format)) {
            for (const leaf of iteratePropertyScalars(value)) addPropertyText(aggregate, leaf.scalar);
          }
          db.exec(INSERT_PROPERTY_TEXT_FTS_SQL, {
            bind: [row.rowid, ...finishPropertyTextAggregate(aggregate)],
          });
          afterRowid = row.rowid;
        }
      }
    });
  } catch (error) {
    if (error instanceof CacheImageInvalidError) throw error;
    throw translateSqliteCapacityError(error);
  }
}

interface ExactIdentifierPosting {
  doc: number;
  term: string;
}

function validateExactIdentifierProjection(
  db: SQLiteDatabase,
  invalid: (message: string) => Error,
): void {
  const expectedTable = "expected_exact_identifier_fts";
  const expectedVocabulary = "expected_exact_identifier_fts_vocab";
  const preparedDb = db as SQLiteDatabase & {
    prepare(sql: string): {
      step(): boolean;
      get(target: Record<string, unknown>): Record<string, unknown>;
      finalize(): void;
    };
  };
  let actualStatement: ReturnType<typeof preparedDb.prepare> | null = null;
  let expectedStatement: ReturnType<typeof preparedDb.prepare> | null = null;
  try {
    db.exec(`
      CREATE VIRTUAL TABLE temp.${expectedTable} USING fts5(
        token,
        content='',
        contentless_delete=1,
        detail=none,
        tokenize='ascii'
      )
    `);
    let afterRowid = 0;
    while (true) {
      const rows = db.selectObjects(`
        SELECT rowid, identifiers_json
        FROM chunks
        WHERE rowid > ?
        ORDER BY rowid
        LIMIT 100
      `, [afterRowid]);
      if (rows.length === 0) break;
      for (const row of rows) {
        const identifiers = parseIdentifiersJson(row.identifiers_json);
        if (!isPositiveSafeInteger(row.rowid) || identifiers === null) {
          throw invalid("exact identifier canonical inventory is invalid");
        }
        db.exec(`INSERT INTO temp.${expectedTable}(rowid, token) VALUES(?, ?)`, {
          bind: [row.rowid, encodeExactIdentifierMatch(identifiers)],
        });
        afterRowid = row.rowid;
      }
    }
    db.exec(
      `CREATE VIRTUAL TABLE temp.${expectedVocabulary} `
        + `USING fts5vocab(temp, ${expectedTable}, 'instance')`,
    );

    actualStatement = preparedDb.prepare(
      "SELECT term, doc FROM chunk_exact_identifier_fts_vocab",
    );
    expectedStatement = preparedDb.prepare(
      `SELECT term, doc FROM temp.${expectedVocabulary}`,
    );
    while (true) {
      const hasActual = actualStatement.step();
      const hasExpected = expectedStatement.step();
      if (hasActual !== hasExpected) {
        throw invalid("exact identifier postings disagree with canonical chunks");
      }
      if (!hasActual) return;
      const actual = actualStatement.get({});
      const expected = expectedStatement.get({});
      if (!isExactIdentifierPosting(actual)
        || !isExactIdentifierPosting(expected)
        || actual.doc !== expected.doc
        || actual.term !== expected.term) {
        throw invalid("exact identifier postings disagree with canonical chunks");
      }
    }
  } finally {
    actualStatement?.finalize();
    expectedStatement?.finalize();
    db.exec(`DROP TABLE IF EXISTS temp.${expectedVocabulary}`);
    db.exec(`DROP TABLE IF EXISTS temp.${expectedTable}`);
  }
}

function isExactIdentifierPosting(
  value: Record<string, unknown>,
): value is Record<string, unknown> & ExactIdentifierPosting {
  return isPositiveSafeInteger(value.doc)
    && typeof value.term === "string"
    && /^z[a-z2-7]+$/u.test(value.term);
}

function parseIdentifiersJson(value: unknown): string[] | null {
  if (typeof value !== "string") return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(value);
  } catch {
    return null;
  }
  return Array.isArray(parsed)
    && parsed.every(isBoundedNormalizedExact)
    && new Set(parsed).size === parsed.length
    && JSON.stringify(parsed) === value
    ? parsed as string[]
    : null;
}

function validateRestoredProperties(
  db: SQLiteDatabase,
  sourcesByKey: ReadonlyMap<string, StoredSource>,
): void {
  const pageSize = 100;
  let afterRowid = 0;
  while (true) {
    const properties = db.selectObjects(`
      SELECT rowid, source_key, property_name, value_json, root_type,
        exact_value, numeric_value, date_value
      FROM source_properties
      WHERE rowid > ?
      ORDER BY rowid
      LIMIT ?
    `, [afterRowid, pageSize]);
    if (properties.length === 0) return;

    const expectedScalars = new Map<string, ScalarProjection>();
    const clauses: string[] = [];
    const bind: unknown[] = [];
    for (const row of properties) {
      if (!isPositiveSafeInteger(row.rowid)
        || !isBoundedString(row.source_key, 128)
        || typeof row.property_name !== "string"
        || typeof row.value_json !== "string") {
        throw new CacheImageInvalidError("cache property inventory is invalid");
      }
      const source = sourcesByKey.get(row.source_key);
      const value = parsePropertyValueJson(row.value_json);
      if (!source || source.outcome !== "indexed" || value === undefined
        || canonicalJson(value) !== row.value_json) {
        throw new CacheImageInvalidError("cache property inventory is invalid");
      }
      const root = projectRoot(value);
      if (row.root_type !== root.type
        || row.exact_value !== root.exactValue
        || row.numeric_value !== root.numericValue
        || row.date_value !== root.dateValue) {
        throw new CacheImageInvalidError("cache property projection is invalid");
      }
      if (projectsSourcePropertySignals(source.source_format)) {
        for (const leaf of iteratePropertyScalars(value)) {
          expectedScalars.set(
            propertyScalarIdentity(row.source_key, row.property_name, leaf.jsonPointer),
            leaf.scalar,
          );
        }
      }
      clauses.push("(source_key = ? AND property_name = ?)");
      bind.push(row.source_key, row.property_name);
      afterRowid = row.rowid;
    }

    const scalars = db.selectObjects(`
      SELECT rowid, source_key, property_name, json_pointer, scalar_type,
        exact_value, numeric_value, date_value
      FROM source_property_scalars
      WHERE ${clauses.join(" OR ")}
      ORDER BY source_key, property_name, json_pointer
    `, bind);
    if (scalars.length !== expectedScalars.size) {
      throw new CacheImageInvalidError("cache property scalar inventory is invalid");
    }
    for (const row of scalars) {
      if (!isPositiveSafeInteger(row.rowid)
        || typeof row.source_key !== "string"
        || typeof row.property_name !== "string"
        || typeof row.json_pointer !== "string") {
        throw new CacheImageInvalidError("cache property scalar inventory is invalid");
      }
      const key = propertyScalarIdentity(
        row.source_key,
        row.property_name,
        row.json_pointer,
      );
      const expected = expectedScalars.get(key);
      if (!expected
        || row.scalar_type !== expected.type
        || row.exact_value !== expected.exactValue
        || row.numeric_value !== expected.numericValue
        || row.date_value !== expected.dateValue) {
        throw new CacheImageInvalidError("cache property scalar projection is invalid");
      }
      expectedScalars.delete(key);
    }
    if (expectedScalars.size !== 0) {
      throw new CacheImageInvalidError("cache property scalar inventory is invalid");
    }
  }
}

interface LegacyProjection {
  title: string;
  tags: string;
  aliases: string[];
}

function emptyLegacyProjection(): LegacyProjection {
  return { title: "", tags: "", aliases: [] };
}

function readCanonicalLegacyProjections(
  db: SQLiteDatabase,
  sourcesByKey: ReadonlyMap<string, StoredSource>,
): Map<string, LegacyProjection> {
  const valuesBySource = new Map<string, PreparedFrontmatter>();
  let afterRowid = 0;
  while (true) {
    const rows = db.selectObjects(`
      SELECT rowid, source_key, property_name, value_json
      FROM source_properties
      WHERE rowid > ? AND property_name IN ('title', 'tags', 'aliases')
      ORDER BY rowid
      LIMIT 100
    `, [afterRowid]);
    if (rows.length === 0) break;
    for (const row of rows) {
      if (!isPositiveSafeInteger(row.rowid)
        || typeof row.source_key !== "string"
        || typeof row.property_name !== "string"
        || typeof row.value_json !== "string"
        || !sourcesByKey.has(row.source_key)) {
        throw new CacheImageInvalidError("cache legacy property projection is invalid");
      }
      const value = parsePropertyValueJson(row.value_json);
      if (value === undefined) {
        throw new CacheImageInvalidError("cache legacy property projection is invalid");
      }
      const values = valuesBySource.get(row.source_key) ?? {};
      values[row.property_name] = value;
      valuesBySource.set(row.source_key, values);
      afterRowid = row.rowid;
    }
  }

  const projections = new Map<string, LegacyProjection>();
  for (const source of sourcesByKey.values()) {
    const values = valuesBySource.get(source.source_key) ?? {};
    projections.set(source.source_key, {
      title: legacyTitle(values),
      tags: legacyTags(values),
      aliases: legacyAliases(values),
    });
  }
  return projections;
}

function expectedRetrieval(path: string, legacy: LegacyProjection): StoredSource["retrieval"] {
  const filename = path.split("/").at(-1) ?? path;
  const separator = filename.lastIndexOf(".");
  const stem = separator > 0 ? filename.slice(0, separator) : filename;
  return { filename, stem, aliases: legacy.aliases };
}

function propertyScalarIdentity(
  sourceKey: string,
  propertyName: string,
  jsonPointer: string,
): string {
  return JSON.stringify([sourceKey, propertyName, jsonPointer]);
}

function isPositiveSafeInteger(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value > 0;
}

function onePastLimit(limit: number): number {
  return limit === Number.MAX_SAFE_INTEGER ? limit : limit + 1;
}

type SearchCandidate = Omit<WorkerSearchHit, "format" | "coverage" | "locator" | "excerpt"> & {
  source_key: string;
};

interface ProjectedChunk {
  /** Chunk identity, display metadata, and canonical chunk-local lexical inputs. */
  metadataBind: readonly unknown[];
  /** The eight ordinary FTS field values, in declared column order. */
  ftsBind: readonly string[];
  /** Space-separated lossless single-token encodings, or empty for no identifiers. */
  exactIdentifierMatch: string;
  chunkId: string;
  chunkingVersion: number;
}

interface ProjectedPreparation {
  preparation: SourcePreparation;
  frontmatter: PreparedFrontmatter;
  rows: ProjectedChunk[];
}

interface StoredSource {
  source_key: string;
  vault_id: string;
  path: string;
  source_format: SourceFormat;
  /**
   * The per-format identity this row was built under. Always the running
   * build's by the time a row is observed: `openRestoredFts5Generation`
   * evicts every foreign row before anything reads the inventory.
   */
  format_identity: string;
  extraction_coverage: ExtractionCoverage;
  outcome: "indexed" | "skipped";
  content_hash: string | null;
  byte_length: number;
  mtime_nanos: string;
  retrieval: {
    filename: string;
    stem: string;
    aliases: string[];
  };
  exact_filename: string | null;
  exact_stem: string | null;
  exact_aliases: string[];
  exact_title: string | null;
  aliases_text: string;
  title_text: string;
  tags_text: string;
  chunk_count: number;
  property_count: number;
  property_scalar_count: number;
}

function projectsSourcePropertySignals(format: SourceFormat): boolean {
  // Canvas keeps its complete authored JSON for display and cache fidelity, but
  // IDs, geometry, and other structural metadata are not lexical or D5C evidence.
  return format !== "canvas";
}

function projectPreparation(preparation: SourcePreparation): ProjectedPreparation {
  const frontmatter = requireSourceFrontmatter(preparation);
  if (preparation.kind !== "indexed") {
    return { preparation, frontmatter, rows: [] };
  }

  // Every row carries these, so they are built once and shared by all rows.
  const shared = {
    aliases: preparation.retrieval.aliases.join(" "),
    title: sourceTitle(preparation, frontmatter),
    tags: legacyTags(frontmatter),
  };
  const rows = preparation.chunks.map((chunk) => projectChunk(preparation, chunk, shared));
  return { preparation, frontmatter, rows };
}

/**
 * A generation whose chunks came from two different chunkers cannot be
 * described by one chunking version, so its exported image could not be
 * validated on restore. The divergence is refused before the transaction opens.
 */
function requireSingleChunkingVersion(
  current: number | null,
  projected: readonly ProjectedPreparation[],
): number | null {
  let version = current;
  for (const change of projected) {
    for (const row of change.rows) {
      if (version === null) version = row.chunkingVersion;
      else if (version !== row.chunkingVersion) {
        throw new Error("source change batch mixes chunking versions");
      }
    }
  }
  return version;
}

function validateChangeIdentities(
  projected: readonly ProjectedPreparation[],
  removals: readonly SourceRemoval[],
): void {
  const preparationIdentities = new Set<string>();
  const preparationKeys = new Set<string>();
  const chunkIds = new Set<string>();
  for (const change of projected) {
    const identity = sourceIdentity(change.preparation.vault_id, change.preparation.path);
    if (preparationIdentities.has(identity) || preparationKeys.has(change.preparation.source_key)) {
      throw new Error("source change batch contains duplicate preparations");
    }
    preparationIdentities.add(identity);
    preparationKeys.add(change.preparation.source_key);
    for (const row of change.rows) {
      if (chunkIds.has(row.chunkId)) {
        throw new Error("source change batch contains duplicate chunk IDs");
      }
      chunkIds.add(row.chunkId);
    }
  }

  const removalIdentities = new Set<string>();
  for (const removal of removals) {
    const identity = sourceIdentity(removal.vault_id, removal.path);
    if (removalIdentities.has(identity) || preparationIdentities.has(identity)) {
      throw new Error("source change batch contains duplicate identities");
    }
    removalIdentities.add(identity);
  }
}

function projectChunk(
  preparation: SourcePreparation,
  prepared: PreparedChunk,
  { aliases, title, tags }: { aliases: string; title: string; tags: string },
): ProjectedChunk {
  const chunk = prepared.chunk;
  if (chunk.vault_id !== preparation.vault_id
    || chunk.room !== (preparation.room ?? null)
    || chunk.path !== preparation.path
    || chunk.mtime !== preparation.mtime
    || chunk.content_hash !== preparation.content_hash) {
    throw new Error("prepared chunk does not match its source");
  }
  if (isRoleTaggedFormat(preparation.format)) {
    const encodedRole = taggedContentRoleFromChunkId(chunk.chunk_id);
    const declaredRole = prepared.content_role ?? "primary";
    if (encodedRole === null || encodedRole !== declaredRole) {
      throw new Error("prepared role-tagged chunk has an invalid content-role tag");
    }
  }
  const fields = [
    preparation.retrieval.filename,
    preparation.retrieval.stem,
    aliases,
    title,
    prepared.heading_text,
    chunk.path,
    tags,
    chunk.content,
  ];
  return {
    metadataBind: [
      chunk.chunk_id,
      chunk.vault_id,
      chunk.path,
      JSON.stringify(chunk.heading_path),
      prepared.source_locator === undefined ? null : JSON.stringify(prepared.source_locator),
      displayFrontmatterJsonFromTitle(title, preparation.format),
      prepared.heading_text,
      prepared.normalized_heading,
      chunk.content,
      JSON.stringify(prepared.technical_identifiers),
    ],
    ftsBind: fields,
    exactIdentifierMatch: encodeExactIdentifierMatch(prepared.technical_identifiers),
    chunkId: chunk.chunk_id,
    chunkingVersion: chunk.chunking_version,
  };
}

function isRoleTaggedFormat(format: SourceFormat): boolean {
  return format === "excel" || format === "html";
}

function taggedContentRoleFromChunkId(
  chunkId: string,
): "primary" | "supporting" | "latent" | null {
  if (!/^[0-9a-f]{64}$/u.test(chunkId)) return null;
  const nibble = Number.parseInt(chunkId[0]!, 16);
  if (nibble <= 3) return "primary";
  if (nibble <= 7) return "supporting";
  if (nibble <= 11) return "latent";
  return null;
}

type ScalarType = "null" | "boolean" | "i64" | "u64" | "real" | "string" | "date";
type RootType = ScalarType | "array" | "object";

interface ScalarProjection {
  type: ScalarType;
  exactValue: string;
  numericValue: number | null;
  dateValue: string | null;
  ftsValues: readonly [string, string, string, string, string];
}

function requireSourceFrontmatter(preparation: SourcePreparation): PreparedFrontmatter {
  const frontmatter = preparation.frontmatter;
  if (!isPreparedPropertyBag(frontmatter)) {
    throw new Error("prepared source properties are invalid");
  }
  return frontmatter as PreparedFrontmatter;
}

function projectRoot(value: PreparedPropertyValue): {
  type: RootType;
  exactValue: string | null;
  numericValue: number | null;
  dateValue: string | null;
} {
  if (value.type === "sequence") {
    return { type: "array", exactValue: null, numericValue: null, dateValue: null };
  }
  if (value.type === "map") {
    return { type: "object", exactValue: null, numericValue: null, dateValue: null };
  }
  const scalar = projectScalar(value);
  return {
    type: scalar.type,
    exactValue: scalar.exactValue,
    numericValue: scalar.numericValue,
    dateValue: scalar.dateValue,
  };
}

function* iteratePropertyScalars(value: PreparedPropertyValue): Generator<{
  jsonPointer: string;
  scalar: ScalarProjection;
}> {
  const pending: Array<{ value: PreparedPropertyValue; jsonPointer: string }> = [
    { value, jsonPointer: "" },
  ];
  while (pending.length > 0) {
    const item = pending.pop();
    if (!item) break;
    if (item.value.type === "sequence") {
      for (let index = item.value.value.length - 1; index >= 0; index -= 1) {
        pending.push({
          value: item.value.value[index]!,
          jsonPointer: `${item.jsonPointer}/${index}`,
        });
      }
      continue;
    }
    if (item.value.type === "map") {
      const names = Object.keys(item.value.value).sort(comparePaths);
      for (let index = names.length - 1; index >= 0; index -= 1) {
        const name = names[index]!;
        pending.push({
          value: item.value.value[name]!,
          jsonPointer: `${item.jsonPointer}/${escapeJsonPointer(name)}`,
        });
      }
      continue;
    }
    yield { jsonPointer: item.jsonPointer, scalar: projectScalar(item.value) };
  }
}

type PropertyTextAggregate = [Set<string>, Set<string>, Set<string>, Set<string>, Set<string>];

function emptyPropertyTextAggregate(): PropertyTextAggregate {
  return [new Set(), new Set(), new Set(), new Set(), new Set()];
}

function addPropertyText(values: PropertyTextAggregate, scalar: ScalarProjection): void {
  for (let index = 0; index < scalar.ftsValues.length; index += 1) {
    const value = scalar.ftsValues[index]!;
    if (value.length > 0) values[index]!.add(value);
  }
}

function finishPropertyTextAggregate(
  values: PropertyTextAggregate,
): readonly [string, string, string, string, string] {
  return [
    [...values[0]].join("\n"),
    [...values[1]].join("\n"),
    [...values[2]].join("\n"),
    [...values[3]].join("\n"),
    [...values[4]].join("\n"),
  ];
}

function projectScalar(value: Exclude<PreparedPropertyValue, {
  type: "sequence" | "map";
}>): ScalarProjection {
  if (value.type === "null") {
    return {
      type: "null",
      exactValue: "null",
      numericValue: null,
      dateValue: null,
      ftsValues: ["", "", "", "", ""],
    };
  }
  if (value.type === "boolean") {
    const exactValue = value.value ? "true" : "false";
    return {
      type: "boolean",
      exactValue,
      numericValue: null,
      dateValue: null,
      ftsValues: ["", "", "", exactValue, ""],
    };
  }
  if (value.type === "i64" || value.type === "u64") {
    const numeric = BigInt(value.value);
    const numericValue = numeric >= BigInt(Number.MIN_SAFE_INTEGER)
      && numeric <= BigInt(Number.MAX_SAFE_INTEGER)
      ? Number(numeric)
      : null;
    return {
      type: value.type,
      exactValue: value.value,
      numericValue,
      dateValue: null,
      ftsValues: ["", value.value, "", "", ""],
    };
  }
  if (value.type === "f64") {
    const numericValue = f64FromHex(value.value);
    const textValue = Number.isFinite(numericValue) ? String(numericValue) : "";
    return {
      type: "real",
      exactValue: value.value,
      numericValue: Number.isFinite(numericValue) ? numericValue : null,
      dateValue: null,
      ftsValues: ["", "", textValue, "", ""],
    };
  }
  if (isIsoCalendarDate(value.value)) {
    return {
      type: "date",
      exactValue: value.value,
      numericValue: null,
      dateValue: value.value,
      ftsValues: ["", "", "", "", value.value],
    };
  }
  return {
    type: "string",
    exactValue: value.value,
    numericValue: null,
    dateValue: null,
    ftsValues: [value.value, "", "", "", ""],
  };
}

function f64FromHex(value: string): number {
  const bytes = new ArrayBuffer(8);
  const view = new DataView(bytes);
  view.setBigUint64(0, BigInt(`0x${value}`), false);
  return view.getFloat64(0, false);
}

function isIsoCalendarDate(value: string): boolean {
  const match = /^(\d{4})-(\d{2})-(\d{2})$/u.exec(value);
  if (!match) return false;
  const year = Number(match[1]);
  const month = Number(match[2]);
  const day = Number(match[3]);
  if (month < 1 || month > 12 || day < 1) return false;
  const leap = year % 4 === 0 && (year % 100 !== 0 || year % 400 === 0);
  const days = [31, leap ? 29 : 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
  return day <= days[month - 1]!;
}

function escapeJsonPointer(value: string): string {
  return value.replace(/~/gu, "~0").replace(/\//gu, "~1");
}

function retrievalJson(preparation: SourcePreparation): string {
  return JSON.stringify({
    filename: preparation.retrieval.filename,
    stem: preparation.retrieval.stem,
    aliases: preparation.retrieval.aliases,
  });
}

function parseRetrievalJson(value: unknown): StoredSource["retrieval"] | null {
  if (typeof value !== "string") return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(value);
  } catch {
    return null;
  }
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) return null;
  const record = parsed as Record<string, unknown>;
  if (Object.keys(record).sort(comparePaths).join(",") !== "aliases,filename,stem"
    || typeof record.filename !== "string"
    || typeof record.stem !== "string"
    || !Array.isArray(record.aliases)
    || !record.aliases.every((alias) => typeof alias === "string")) {
    return null;
  }
  const retrieval = {
    filename: record.filename,
    stem: record.stem,
    aliases: record.aliases as string[],
  };
  return JSON.stringify(retrieval) === value ? retrieval : null;
}

function parseExactAliasesJson(value: unknown): string[] | null {
  if (typeof value !== "string") return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(value);
  } catch {
    return null;
  }
  if (!Array.isArray(parsed)
    || !parsed.every(isBoundedNormalizedExact)
    || new Set(parsed).size !== parsed.length) {
    return null;
  }
  return JSON.stringify(parsed) === value ? parsed : null;
}

function canonicalJson(value: PreparedPropertyValue): string {
  if (value.type === "null") return '{"type":"null"}';
  if (value.type === "sequence") {
    return `{"type":"sequence","value":[${value.value.map(canonicalJson).join(",")}]}`;
  }
  if (value.type === "map") {
    const entries = Object.keys(value.value).sort(comparePaths).map((name) => (
      `${JSON.stringify(name)}:${canonicalJson(value.value[name]!)}`
    ));
    return `{"type":"map","value":{${entries.join(",")}}}`;
  }
  return `{"type":${JSON.stringify(value.type)},"value":${JSON.stringify(value.value)}}`;
}

function sourceTitle(
  preparation: SourcePreparation,
  authoredFrontmatter: PreparedFrontmatter,
): string {
  return preparation.canonical_frontmatter?.title ?? legacyTitle(authoredFrontmatter);
}

function legacyTitle(frontmatter: PreparedFrontmatter): string {
  return legacyScalarString(frontmatter.title) ?? "";
}

function legacyTags(frontmatter: PreparedFrontmatter): string {
  return legacyPropertyStrings(frontmatter.tags).join(" ");
}

function legacyAliases(frontmatter: PreparedFrontmatter): string[] {
  const aliases: string[] = [];
  const seen = new Set<string>();
  for (const authored of legacyPropertyStrings(frontmatter.aliases)) {
    const alias = authored.trim();
    if (alias.length > 0 && !seen.has(alias)) {
      seen.add(alias);
      aliases.push(alias);
    }
  }
  return aliases;
}

function legacyPropertyStrings(value: PreparedPropertyValue | undefined): string[] {
  if (value?.type === "sequence") {
    return value.value.flatMap((item) => {
      const scalar = legacyScalarString(item);
      return scalar === null ? [] : [scalar];
    });
  }
  const scalar = legacyScalarString(value);
  return scalar === null ? [] : [scalar];
}

function legacyScalarString(value: PreparedPropertyValue | undefined): string | null {
  if (!value || value.type === "null" || value.type === "sequence" || value.type === "map") {
    return null;
  }
  if (value.type === "boolean") return value.value ? "true" : "false";
  if (value.type === "f64") return String(f64FromHex(value.value));
  return value.value;
}


function displayFrontmatterJsonFromTitle(title: string, format: SourceFormat): string {
  const withinDisplayLimit = format === "html"
    ? new TextEncoder().encode(title).byteLength <= 1_048_576
    : title.length <= 1_024;
  return withinDisplayLimit ? JSON.stringify(title.length > 0 ? { title } : {}) : "{}";
}

/**
 * `PRAGMA user_version` takes a literal, not a bind parameter, so the value is
 * interpolated. It is a build constant, but interpolating anything into SQL
 * without proving its shape is exactly how an injection is introduced later.
 */
function requireSchemaVersionLiteral(version: number): string {
  if (!Number.isSafeInteger(version) || version < 1 || version > 2_147_483_647) {
    throw new Error("cache schema version must be a positive 32-bit integer");
  }
  return String(version);
}

function requireRowidSeed(value: unknown): number {
  const seed = Number(value);
  if (!Number.isSafeInteger(seed) || seed < 0) throw new Error("chunk rowid seed is invalid");
  return seed;
}

/**
 * The read side of the freshness table. It is exact rather than permissive
 * because a restore diff reads exactly these columns: a row that survives this
 * check is a row a later slice is entitled to trust.
 */
function parseStoredSource(rows: Record<string, unknown>[]): StoredSource | null {
  if (rows.length === 0) return null;
  if (rows.length !== 1) throw new Error("stored source identity is ambiguous");
  const row = rows[0];
  const retrieval = parseRetrievalJson(row?.retrieval_json);
  if (!row
    || !isBoundedString(row.source_key, 128)
    || typeof row.vault_id !== "string"
    || row.vault_id.trim().length < 1
    || row.vault_id.length > 1_024
    || !isNormalizedVaultRelativePath(row.path)
    || !isSourceFormat(row.source_format)
    // Exact equality against this build's identity for this row's format.
    // Never `row.a === other.b`, never a default: a row that cannot prove it
    // was built by the extractor now compiled is not observable at all.
    || row.format_identity !== formatIdentity(row.source_format)
    || !isExtractionCoverage(row.extraction_coverage)
    || (row.outcome !== "indexed" && row.outcome !== "skipped")
    || !coverageMatchesOutcome(row.extraction_coverage, row.outcome)
    || !(row.content_hash === null
      || (typeof row.content_hash === "string"
        && row.content_hash.length > 0
        && row.content_hash.length <= 128))
    || !isNonNegativeSafeInteger(row.byte_length)
    || typeof row.mtime_nanos !== "string"
    || !/^[0-9]{1,39}$/u.test(row.mtime_nanos)
    || retrieval === null
    || !(row.exact_filename === null || isBoundedNormalizedExact(row.exact_filename))
    || !(row.exact_stem === null || isBoundedNormalizedExact(row.exact_stem))
    || parseExactAliasesJson(row.exact_aliases_json) === null
    || !(row.exact_title === null || isBoundedNormalizedExact(row.exact_title))
    || typeof row.aliases_text !== "string"
    || typeof row.title_text !== "string"
    || typeof row.tags_text !== "string"
    || !isNonNegativeSafeInteger(row.chunk_count)
    || !isNonNegativeSafeInteger(row.property_count)
    || !isNonNegativeSafeInteger(row.property_scalar_count)
    || (row.outcome === "indexed" && row.content_hash === null)
    || (row.outcome === "skipped" && (
      row.chunk_count !== 0
      || row.property_count !== 0
      || row.property_scalar_count !== 0
    ))) {
    throw new Error("stored source metadata is invalid");
  }
  return {
    source_key: row.source_key,
    vault_id: row.vault_id,
    path: row.path,
    source_format: row.source_format,
    format_identity: row.format_identity,
    extraction_coverage: row.extraction_coverage,
    outcome: row.outcome,
    content_hash: row.content_hash,
    byte_length: row.byte_length,
    mtime_nanos: row.mtime_nanos,
    retrieval,
    exact_filename: row.exact_filename,
    exact_stem: row.exact_stem,
    exact_aliases: parseExactAliasesJson(row.exact_aliases_json)!,
    exact_title: row.exact_title,
    aliases_text: row.aliases_text,
    title_text: row.title_text,
    tags_text: row.tags_text,
    chunk_count: row.chunk_count,
    property_count: row.property_count,
    property_scalar_count: row.property_scalar_count,
  };
}

function coverageMatchesOutcome(
  coverage: ExtractionCoverage,
  outcome: StoredSource["outcome"],
): boolean {
  return outcome === "indexed"
    ? coverage === "indexed-complete" || coverage === "indexed-partial"
    : coverage === "skipped-no-extractable-text"
      || coverage === "unreadable"
      || coverage === "quarantined";
}

function cloneSourceFormatCounts(counts: SourceFormatCounts): SourceFormatCounts {
  return Object.fromEntries(Object.entries(counts).map(([format, coverageCounts]) => [
    format,
    { ...coverageCounts },
  ])) as SourceFormatCounts;
}

function updatedSourceFormatCounts(
  current: SourceFormatCounts,
  removed: readonly StoredSource[],
  added: readonly ProjectedPreparation[],
): SourceFormatCounts {
  const next = cloneSourceFormatCounts(current);
  for (const source of removed) {
    const count = next[source.source_format][source.extraction_coverage];
    if (count < 1) throw new Error("source format accounting is invalid");
    next[source.source_format][source.extraction_coverage] = count - 1;
  }
  for (const source of added) {
    const counts = next[source.preparation.format];
    const coverage = source.preparation.coverage;
    const count = counts[coverage];
    if (!Number.isSafeInteger(count + 1)) throw new Error("source format accounting is invalid");
    counts[coverage] = count + 1;
  }
  return next;
}

function requireProjectedCounts(
  documents: number,
  chunks: number,
  sources: number,
  limits: ResolvedFts5IndexLimits,
): void {
  if (!isNonNegativeSafeInteger(documents)
    || !isNonNegativeSafeInteger(chunks)
    || !isNonNegativeSafeInteger(sources)) {
    throw new Error("source accounting is invalid");
  }
  if (chunks > limits.maxChunks || sources > limits.maxSources) {
    throw new IndexCapacityError();
  }
}

function resolveIndexLimits(limits: Fts5IndexLimits): ResolvedFts5IndexLimits {
  const resolved: ResolvedFts5IndexLimits = {
    maxChunks: limits.maxChunks,
    maxDatabaseBytes: limits.maxDatabaseBytes,
    maxSources: limits.maxSources ?? MAX_INDEX_SOURCES,
    maxExportBytes: limits.maxExportBytes ?? MAX_EXPORT_BLOB_BYTES,
  };
  for (const limit of Object.values(resolved)) {
    if (!Number.isSafeInteger(limit) || limit < 1) {
      throw new Error("FTS5 index limits must be positive safe integers");
    }
  }
  if (resolved.maxDatabaseBytes > resolved.maxExportBytes) {
    throw new Error("database byte limit must not exceed export byte limit");
  }
  return resolved;
}

function configureDatabasePageLimit(
  db: SQLiteDatabase,
  limits: ResolvedFts5IndexLimits,
): number {
  const pageSize = Number(db.selectValue("PRAGMA page_size"));
  if (!Number.isSafeInteger(pageSize) || pageSize < 512) {
    throw new Error("SQLite page size is invalid");
  }
  const maxPageCount = Math.floor(limits.maxDatabaseBytes / pageSize);
  if (maxPageCount < 1) throw new IndexCapacityError();
  const applied = Number(db.selectValue(`PRAGMA max_page_count = ${maxPageCount}`));
  if (!Number.isSafeInteger(applied) || applied < 1) {
    throw new Error("SQLite page limit was not applied");
  }
  const effectiveBytes = maxPageCount * pageSize;
  if (!Number.isSafeInteger(effectiveBytes)) {
    throw new Error("SQLite page limit is invalid");
  }
  return effectiveBytes;
}

function measuredDatabaseBytes(db: SQLiteDatabase): number {
  const pageCount = Number(db.selectValue("PRAGMA page_count"));
  const pageSize = Number(db.selectValue("PRAGMA page_size"));
  const bytes = pageCount * pageSize;
  if (!isNonNegativeSafeInteger(pageCount)
    || !isNonNegativeSafeInteger(pageSize)
    || !isNonNegativeSafeInteger(bytes)) {
    throw new IndexIntegrityError("SQLite database size is invalid");
  }
  return bytes;
}

function requireDatabaseWithinLimit(db: SQLiteDatabase, limit: number): void {
  if (measuredDatabaseBytes(db) > limit) throw new IndexCapacityError();
}

function translateSqliteCapacityError(error: unknown): unknown {
  if (error instanceof IndexCapacityError) return error;
  if (typeof error === "object" && error !== null
    && (error as { resultCode?: unknown }).resultCode === SQLITE_FULL) {
    return new IndexCapacityError();
  }
  return error;
}

function sumSafe(values: readonly number[]): number {
  let total = 0;
  for (const value of values) {
    if (!isNonNegativeSafeInteger(value)) throw new Error("source accounting is invalid");
    total += value;
    if (!Number.isSafeInteger(total)) throw new Error("source accounting exceeded its limit");
  }
  return total;
}

function comparePaths(left: string, right: string): number {
  return left < right ? -1 : left > right ? 1 : 0;
}

function sameStringSet(left: readonly string[], right: readonly string[]): boolean {
  if (left.length !== right.length) return false;
  const values = new Set(left);
  return values.size === left.length && right.every((value) => values.has(value));
}

function sourceIdentity(vaultId: string, path: string): string {
  return JSON.stringify([vaultId, path]);
}

function isNonNegativeSafeInteger(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

function isNormalizedVaultRelativePath(value: unknown): value is string {
  return typeof value === "string"
    && value.length >= 1
    && value.length <= 4_096
    && !value.startsWith("/")
    && !value.endsWith("/")
    && !value.includes("\\")
    && !value.includes("\0")
    && value.split("/").every((component) => (
      component.length > 0 && component !== "." && component !== ".."
    ));
}

function monotonicMilliseconds(): number {
  return typeof performance === "object" && typeof performance.now === "function"
    ? performance.now()
    : Date.now();
}

function checkedClock(clock: () => number): number {
  const value = clock();
  if (!Number.isFinite(value) || value < 0) throw new Error("lexical trace clock is invalid");
  return value;
}

function elapsedMilliseconds(started: number, finished: number): number {
  if (finished < started) throw new Error("lexical trace clock moved backwards");
  return roundedMilliseconds(finished - started);
}

function roundedMilliseconds(value: number): number {
  if (!Number.isFinite(value) || value < 0) throw new Error("lexical trace duration is invalid");
  return Math.round(value * 1_000) / 1_000;
}

function requireActiveTrace(trace: InternalLexicalTraceHandle | undefined): void {
  if (trace?.finished) throw new Error("internal lexical trace is already finished");
}

function pushTraceStage(
  trace: InternalLexicalTraceHandle,
  stage: InternalLexicalTraceStage,
): void {
  if (trace.stages.length >= 8) throw new Error("internal lexical trace stage bound exceeded");
  trace.stages.push({ ...stage, duration_ms: roundedMilliseconds(stage.duration_ms) });
}

function lexicalMatchQualityFromProofKinds(
  kinds: readonly LexicalV2ProofKind[],
): WorkerLexicalMatchQuality {
  let standard = false;
  let partial = false;
  for (const kind of kinds) {
    if (kind === "partial_coverage") partial = true;
    else standard = true;
  }
  if (standard && partial) return "mixed";
  if (standard) return "standard_only";
  if (partial) return "partial_only";
  return "none";
}

function recordSkippedLexicalLane(
  trace: InternalLexicalTraceHandle,
  stage: StagePlan,
): void {
  updateSkippedLexicalAggregate(trace.laneKinds, stage.plan_id);
  updateSkippedLexicalAggregate(trace.proofFields, stage.proof_field);
}

function updateSkippedLexicalAggregate<
  K extends WorkerLexicalLaneKind | WorkerLexicalProofField,
>(aggregates: Map<K, MutableLexicalExecutionAggregate>, key: K): void {
  const aggregate = aggregates.get(key) ?? {
    planned_lane_count: 0,
    executed_lane_count: 0,
    zero_observation_lane_count: 0,
    saturated_lane_count: 0,
    observation_count: 0,
    added_unique_count: 0,
    duplicate_observation_count: 0,
    collection_cap_discarded_observation_count: 0,
  };
  aggregate.planned_lane_count += 1;
  aggregates.set(key, aggregate);
}

function recordLexicalLane(
  trace: InternalLexicalTraceHandle,
  stage: StagePlan,
  counts: {
    observationCount: number;
    addedUniqueCount: number;
    duplicateObservationCount: number;
    collectionCapDiscardedObservationCount: number;
    saturated: boolean;
  },
): void {
  trace.executedLaneCount += 1;
  trace.zeroObservationLaneCount += Number(counts.observationCount === 0);
  trace.saturatedLaneCount += Number(counts.saturated);
  trace.observationCount += counts.observationCount;
  trace.duplicateObservationCount += counts.duplicateObservationCount;
  trace.collectionCapDiscardedObservationCount +=
    counts.collectionCapDiscardedObservationCount;
  updateLexicalAggregate(trace.laneKinds, stage.plan_id, counts);
  updateLexicalAggregate(trace.proofFields, stage.proof_field, counts);
}

function updateLexicalAggregate<K extends WorkerLexicalLaneKind | WorkerLexicalProofField>(
  aggregates: Map<K, MutableLexicalExecutionAggregate>,
  key: K,
  counts: {
    observationCount: number;
    addedUniqueCount: number;
    duplicateObservationCount: number;
    collectionCapDiscardedObservationCount: number;
    saturated: boolean;
  },
): void {
  const aggregate = aggregates.get(key) ?? {
    planned_lane_count: 0,
    executed_lane_count: 0,
    zero_observation_lane_count: 0,
    saturated_lane_count: 0,
    observation_count: 0,
    added_unique_count: 0,
    duplicate_observation_count: 0,
    collection_cap_discarded_observation_count: 0,
  };
  aggregate.planned_lane_count += 1;
  aggregate.executed_lane_count += 1;
  aggregate.zero_observation_lane_count += Number(counts.observationCount === 0);
  aggregate.saturated_lane_count += Number(counts.saturated);
  aggregate.observation_count += counts.observationCount;
  aggregate.added_unique_count += counts.addedUniqueCount;
  aggregate.duplicate_observation_count += counts.duplicateObservationCount;
  aggregate.collection_cap_discarded_observation_count +=
    counts.collectionCapDiscardedObservationCount;
  aggregates.set(key, aggregate);
}

function finishLexicalAggregates<K extends WorkerLexicalLaneKind | WorkerLexicalProofField>(
  aggregates: ReadonlyMap<K, MutableLexicalExecutionAggregate>,
): WorkerLexicalExecutionAggregate<K>[] {
  return [...aggregates.entries()]
    .sort(([left], [right]) => left.localeCompare(right))
    .map(([key, aggregate]) => ({ key, ...aggregate }));
}

export function isInternalLexicalTrace(value: unknown): value is InternalLexicalTrace {
  if (typeof value !== "object" || value === null || Array.isArray(value)) return false;
  const trace = value as Record<string, unknown>;
  const executionKeys = [
    "schema_version", "disposition", "evidence_probe_count", "matched_evidence_probe_count",
    "prefix_probe_count", "prefix_expansion_count", "planned_lane_count",
    "executed_lane_count", "zero_observation_lane_count", "saturated_lane_count",
    "observation_count", "duplicate_observation_count",
    "collection_cap_discarded_observation_count", "unique_candidate_count", "returned_count",
    "result_limit", "retained_candidate_truncation_count", "candidate_limit",
    "unique_candidate_limit_reached", "lane_kinds", "proof_fields",
  ];
  const internalKeys = [
    ...executionKeys, "outcome", "total_duration_ms", "optional_duration_ms", "stage_count",
    "candidate_count", "result_count", "stages",
  ];
  if (Object.keys(trace).sort().join("\0") !== [...internalKeys].sort().join("\0")) return false;
  const {
    outcome,
    total_duration_ms: totalDurationMs,
    optional_duration_ms: optionalDurationMs,
    stage_count: stageCount,
    candidate_count: candidateCount,
    result_count: resultCount,
    stages,
    ...execution
  } = trace;
  return outcome === "complete"
    && isTraceNumber(totalDurationMs)
    && isTraceNumber(optionalDurationMs)
    && optionalDurationMs <= totalDurationMs
    && isTraceCount(stageCount, 8)
    && candidateCount === execution.unique_candidate_count
    && resultCount === execution.returned_count
    && Array.isArray(stages)
    && stages.length === stageCount
    && stages.every(isInternalLexicalTraceStage)
    && isWorkerLexicalExecution(execution);
}

function isInternalLexicalTraceStage(value: unknown): value is InternalLexicalTraceStage {
  if (typeof value !== "object" || value === null || Array.isArray(value)) return false;
  const stage = value as Record<string, unknown>;
  const keys = [
    "kind", "mandatory", "status", "duration_ms", "input_count", "output_count",
    "candidate_count",
  ];
  const kinds: readonly InternalLexicalTraceStageKind[] = [
    "evidence_support", "evidence_prefix", "lexical_explicit_v3",
    "lexical_exact_metadata_v3", "lexical_exact_phrase_v3", "lexical_all_terms_v3",
    "lexical_partial_coverage_v3", "lexical_prefix_metadata_v3", "lexical_prefix_v3",
  ];
  return Object.keys(stage).sort().join("\0") === [...keys].sort().join("\0")
    && kinds.includes(stage.kind as InternalLexicalTraceStageKind)
    && typeof stage.mandatory === "boolean"
    && (stage.status === "completed" || stage.status === "skipped")
    && (stage.status !== "skipped"
      || (stage.duration_ms === 0 && stage.output_count === 0 && stage.candidate_count === 0))
    && isTraceNumber(stage.duration_ms)
    && isTraceCount(stage.input_count, LEXICAL_CANDIDATE_LIMIT)
    && isTraceCount(stage.output_count, LEXICAL_CANDIDATE_LIMIT)
    && isTraceCount(stage.candidate_count, MAX_LEXICAL_OBSERVATION_COUNT);
}

function isTraceNumber(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value) && value >= 0;
}

function isTraceCount(value: unknown, maximum: number): value is number {
  return Number.isSafeInteger(value) && Number(value) >= 0 && Number(value) <= maximum;
}

function isBoundedString(value: unknown, maximum: number, allowEmpty = false): value is string {
  return typeof value === "string"
    && value.length <= maximum
    && (allowEmpty || value.length > 0);
}

function isBoundedNormalizedExact(value: unknown): value is string {
  return typeof value === "string"
    && value.length > 0
    && new TextEncoder().encode(value).byteLength <= 4_096;
}

function isBoundedUtf8String(value: unknown, maximumBytes: number, allowEmpty = false): value is string {
  return typeof value === "string"
    && (allowEmpty || value.length > 0)
    && new TextEncoder().encode(value).byteLength <= maximumBytes;
}

function parseHeadingPathJson(value: unknown): string[] | null {
  if (typeof value !== "string") return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(value);
  } catch {
    return null;
  }
  return Array.isArray(parsed)
    && parsed.every((heading) => typeof heading === "string")
    ? parsed
    : null;
}

function parseSourceLocatorJson(value: unknown): SourceLocator | null | undefined {
  if (value === null) return null;
  if (typeof value !== "string") return undefined;
  let parsed: unknown;
  try {
    parsed = JSON.parse(value);
  } catch {
    return undefined;
  }
  return isSourceLocator(parsed) ? parsed : undefined;
}

function parseDisplayFrontmatterJson(value: unknown): WorkerFrontmatter | null {
  if (typeof value !== "string") return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(value);
  } catch {
    return null;
  }
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) return null;
  const record = parsed as Record<string, unknown>;
  if (Object.keys(record).some((key) => key !== "title")) return null;
  if (record.title !== undefined
    && !isBoundedUtf8String(record.title, 1_048_576, true)) {
    return null;
  }
  return record as WorkerFrontmatter;
}

function parsePropertyValueJson(value: string): PreparedPropertyValue | undefined {
  let parsed: unknown;
  try {
    parsed = JSON.parse(value);
  } catch {
    return undefined;
  }
  return isPreparedPropertyBag({ value: parsed })
    ? parsed as PreparedPropertyValue
    : undefined;
}

function parseSearchRow(row: Record<string, unknown>): SearchCandidate {
  const headingPath = parseHeadingPathJson(row.heading_path_json);
  const frontmatter = parseDisplayFrontmatterJson(row.frontmatter_json);
  if (!isBoundedString(row.source_key, 128)
    || !isBoundedString(row.chunk_id, 128)
    || !isBoundedString(row.vault_id, 1_024)
    || row.vault_id.trim().length === 0
    || !isNormalizedVaultRelativePath(row.path)
    || frontmatter === null
    || headingPath === null
    || typeof row.score !== "number"
    || !Number.isFinite(row.score)) {
    throw new Error("SQLite returned invalid stored metadata");
  }
  return {
    source_key: row.source_key,
    chunk_id: row.chunk_id,
    vault_id: row.vault_id,
    path: row.path,
    heading_path: headingPath,
    score: row.score,
    frontmatter,
  };
}
