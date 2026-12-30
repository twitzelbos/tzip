// Column-aligned continuation lines in the metadata table below trip
// clippy's doc-list heuristic (the formatter would collapse them to
// 2-space indents and lose the vertical alignment).
#![allow(clippy::doc_overindented_list_items)]

//! Sidecar storage for embeddings.
//!
//! Increment 2 ships ONE canonical sidecar format — a parquet file at
//! `.tzip/vectors.v1.parquet` inside the archive. Opt-in sub-features
//! (behind `lancedb`) can additionally mirror the data into an
//! external store; the parquet is the always-present source of truth
//! for provenance.
//!
//! Row schema:
//!
//! | column       | type                             |
//! |--------------|----------------------------------|
//! | chunk_id     | Utf8 (SHA-256 hex of chunk text) |
//! | source_uri   | Utf8 (tzip://…)                  |
//! | vector       | FixedSizeList<Float32, 384>      |
//! | model        | Utf8 (embedder identifier)       |
//!
//! File-level metadata (parquet `key_value_metadata`):
//!
//! * `tzip.schema`         — `"tzip-vectors"`
//! * `tzip.version`        — `"v1"`
//! * `tzip.archive_sha256` — the archive's SHA-256 hex, so a later
//!                           re-chunk can detect staleness without
//!                           opening the archive
//! * `tzip.embedding_dim`  — `"384"` (string, for forward-compat)
//! * `tzip.produced_at`    — ISO 8601 UTC timestamp. Isolated here so
//!                           the row data stays byte-identical across
//!                           runs with the same input.
//! * `tzip.model`          — embedder model identifier (also on every
//!                           row, but surfaced at the file level so
//!                           operators can inspect without opening
//!                           row groups)

pub mod parquet;
pub mod classify;
pub mod cluster;
#[cfg(feature = "lancedb")]
pub mod lancedb;

pub use parquet::{write_vectors_parquet, ParquetWriteError, VectorsParquetMeta};
pub use classify::{
    write_classify_chunks_parquet, write_classify_entries_parquet, ClassifyParquetMeta,
    ClassifyWriteError,
};
pub use cluster::{
    write_cluster_chunks_parquet, write_cluster_clusters_parquet, write_cluster_entries_parquet,
    ClusterParquetMeta, ClusterWriteError,
};
#[cfg(feature = "lancedb")]
pub use self::lancedb::{write_vectors_lancedb, LancedbWriteError, TABLE_NAME as LANCEDB_TABLE_NAME};

// Schema+version helper lives in `tzip_rag::schema_version` (a leaf
// module) so it doesn't create a module cycle: `query::vectors` uses
// it, and store writers are already downstream of classify/cluster
// which depend on query. #301.
