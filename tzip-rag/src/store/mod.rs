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

/// Supported sidecar schema version. Readers refuse anything else
/// with a clear error, so a future `v2` doesn't silently misread
/// through a `v1` reader. See #301.
pub const SIDECAR_SCHEMA_VERSION: &str = "v1";

/// Failure modes when a sidecar's `tzip.schema` / `tzip.version`
/// doesn't match what the reader supports. Kept out of the Parquet/
/// LanceDB error enums so callers can tell "wrong schema" apart from
/// "Parquet decode failure".
#[derive(Debug, thiserror::Error)]
pub enum SchemaVersionError {
    #[error(
        "sidecar `{path}` is missing `tzip.schema` metadata — \
         not a tzip-produced sidecar, or written by a tool that \
         stripped file-level kv metadata"
    )]
    MissingSchema { path: String },
    #[error(
        "sidecar `{path}` has `tzip.schema={found}`, expected `{expected}`"
    )]
    WrongSchema {
        path: String,
        expected: &'static str,
        found: String,
    },
    #[error(
        "sidecar `{path}` is missing `tzip.version` metadata — \
         cannot verify it's compatible with this reader"
    )]
    MissingVersion { path: String },
    #[error(
        "sidecar `{path}` was written with `tzip.version={found}` but \
         this reader supports `{expected}` — upgrade tzip to read it"
    )]
    WrongVersion {
        path: String,
        expected: &'static str,
        found: String,
    },
}

/// Validate `tzip.schema` + `tzip.version` keys from an iterator of
/// (key, value) pairs. Used by every parquet-sidecar reader before
/// touching row data. `path` is for error reporting only — pass the
/// sidecar entry name (e.g. `".tzip/vectors.v1.parquet"`).
pub fn check_schema_version<'a, I, S1, S2>(
    kv: I,
    expected_schema: &'static str,
    path: &str,
) -> Result<(), SchemaVersionError>
where
    I: IntoIterator<Item = (S1, S2)>,
    S1: AsRef<str> + 'a,
    S2: AsRef<str> + 'a,
{
    let mut schema: Option<String> = None;
    let mut version: Option<String> = None;
    for (k, v) in kv {
        match k.as_ref() {
            "tzip.schema" => schema = Some(v.as_ref().to_string()),
            "tzip.version" => version = Some(v.as_ref().to_string()),
            _ => {}
        }
    }
    match schema {
        None => return Err(SchemaVersionError::MissingSchema { path: path.to_string() }),
        Some(s) if s != expected_schema => {
            return Err(SchemaVersionError::WrongSchema {
                path: path.to_string(),
                expected: expected_schema,
                found: s,
            });
        }
        Some(_) => {}
    }
    match version {
        None => Err(SchemaVersionError::MissingVersion { path: path.to_string() }),
        Some(v) if v != SIDECAR_SCHEMA_VERSION => Err(SchemaVersionError::WrongVersion {
            path: path.to_string(),
            expected: SIDECAR_SCHEMA_VERSION,
            found: v,
        }),
        Some(_) => Ok(()),
    }
}

#[cfg(test)]
mod schema_version_tests {
    use super::*;

    fn kv_pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn accepts_correct_schema_and_version() {
        let kv = kv_pairs(&[("tzip.schema", "tzip-vectors"), ("tzip.version", "v1")]);
        check_schema_version(kv, "tzip-vectors", ".tzip/vectors.v1.parquet").unwrap();
    }

    #[test]
    fn rejects_missing_schema() {
        let kv = kv_pairs(&[("tzip.version", "v1")]);
        let err = check_schema_version(kv, "tzip-vectors", "foo").unwrap_err();
        assert!(matches!(err, SchemaVersionError::MissingSchema { .. }));
    }

    #[test]
    fn rejects_wrong_schema() {
        let kv = kv_pairs(&[("tzip.schema", "tzip-cluster"), ("tzip.version", "v1")]);
        let err = check_schema_version(kv, "tzip-vectors", "foo").unwrap_err();
        assert!(matches!(err, SchemaVersionError::WrongSchema { .. }));
    }

    #[test]
    fn rejects_future_version() {
        let kv = kv_pairs(&[("tzip.schema", "tzip-vectors"), ("tzip.version", "v2")]);
        let err = check_schema_version(kv, "tzip-vectors", "foo").unwrap_err();
        assert!(matches!(err, SchemaVersionError::WrongVersion { .. }));
    }

    #[test]
    fn rejects_missing_version() {
        let kv = kv_pairs(&[("tzip.schema", "tzip-vectors")]);
        let err = check_schema_version(kv, "tzip-vectors", "foo").unwrap_err();
        assert!(matches!(err, SchemaVersionError::MissingVersion { .. }));
    }
}
