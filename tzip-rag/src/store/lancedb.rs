//! LanceDB mirror writer — optional query-time index alongside the
//! canonical `.tzip/vectors.v1.parquet` sidecar.
//!
//! The parquet sidecar remains the source of truth for provenance; this
//! writer just materializes the same rows into a Lance dataset so
//! downstream retrieval can serve approximate-nearest-neighbor queries
//! without re-parsing the parquet. See `super` module docs for the row
//! schema.
//!
//! One Lance *database* is created per invocation at the user-supplied
//! path (a directory on disk — Lance stores its manifest + fragments
//! there). The vectors live in a single table named [`TABLE_NAME`]. If
//! the database already exists, the table is overwritten via
//! [`CreateTableMode::Overwrite`] so repeat embed runs don't accumulate
//! stale fragments.
//!
//! LanceDB's native Rust API is async; this writer owns a single-thread
//! Tokio runtime and `block_on`s it so the public surface stays
//! blocking — matching [`write_vectors_parquet`].
//!
//! [`write_vectors_parquet`]: super::write_vectors_parquet

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

// Use lancedb's re-exported arrow crates — lancedb 0.42 pins arrow 59
// while tzip-rag's direct dep is arrow 60 (for parquet 60 compat).
// Different crate versions are distinct Rust types; mixing them trips
// `trait Scannable not implemented`. The parquet writer still uses the
// top-level `arrow_array` / `arrow_schema` (version 60) — the two
// writers are independent.
use lancedb::arrow::arrow_array::{
    builder::{FixedSizeListBuilder, Float32Builder, StringBuilder},
    ArrayRef, RecordBatch,
};
use lancedb::arrow::arrow_schema::{self, DataType, Field, Fields, Schema};
use lancedb::database::CreateTableMode;
use thiserror::Error;

use crate::embed::{Embedding, EMBEDDING_DIM};
use crate::store::VectorsParquetMeta;

/// Name of the table inside the Lance database. Fixed so downstream
/// readers don't need to guess it; the parquet sidecar's schema name
/// (`tzip-vectors`) would be a legal table name but isn't valid as a
/// filesystem path segment on every target, so we use a simpler slug.
pub const TABLE_NAME: &str = "vectors";

/// LanceDB-writer failure modes. Mirrors [`ParquetWriteError`]'s shape
/// so the CLI can collapse both paths into a single error channel.
///
/// [`ParquetWriteError`]: super::ParquetWriteError
#[derive(Debug, Error)]
pub enum LancedbWriteError {
    /// An embedding's vector length didn't match [`EMBEDDING_DIM`].
    #[error("embedding for chunk {chunk_id} had vector length {got}, expected {EMBEDDING_DIM}")]
    WrongDim { chunk_id: String, got: usize },

    /// Arrow-side failure building the record batch.
    #[error("arrow build error: {0}")]
    Arrow(#[from] arrow_schema::ArrowError),

    /// LanceDB-side failure opening the database or writing the table.
    #[error("lancedb error: {0}")]
    Lancedb(#[from] lancedb::Error),

    /// Failed to build the Tokio runtime used to drive lancedb's async
    /// API, or the target path couldn't be expressed as UTF-8 (lancedb's
    /// `connect` takes `&str`, so non-UTF-8 paths are rejected up front).
    #[error("runtime setup: {0}")]
    Runtime(String),
}

/// Write a LanceDB mirror of `embeddings` at `db_path`.
///
/// `db_path` is the directory LanceDB will create for the database
/// (typically `<archive>.lance/` next to the archive). It will be
/// created if missing. Inside it, a single table named [`TABLE_NAME`]
/// is written with the same column schema as the parquet sidecar —
/// `chunk_id`, `source_uri`, `vector` (FixedSizeList<f32, 384>),
/// `model` — so a query engine can hit either store with the same
/// SQL/expression.
///
/// Schema-level metadata carries the same `tzip.*` keys as the
/// parquet sidecar's `key_value_metadata`, including
/// `tzip.archive_sha256` and `tzip.produced_at`.
///
/// On repeat invocations, the table is overwritten; stale rows don't
/// accumulate.
pub fn write_vectors_lancedb(
    db_path: &Path,
    embeddings: &[Embedding],
    meta: &VectorsParquetMeta,
) -> Result<(), LancedbWriteError> {
    // Validate every vector length up front so we never create a
    // partially-written LanceDB table.
    for e in embeddings {
        if e.vector.len() != EMBEDDING_DIM {
            return Err(LancedbWriteError::WrongDim {
                chunk_id: e.chunk_id.clone(),
                got: e.vector.len(),
            });
        }
    }

    let batch = build_batch(embeddings, meta)?;

    let path_str = db_path
        .to_str()
        .ok_or_else(|| LancedbWriteError::Runtime("db_path is not valid UTF-8".to_string()))?
        .to_string();

    // Single-thread current-thread runtime: the writer is a one-shot
    // call, we're already on the caller's thread, and spinning up a
    // multi-thread pool for one table create is wasteful.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| LancedbWriteError::Runtime(format!("tokio runtime: {e}")))?;

    rt.block_on(async move {
        let db = lancedb::connect(&path_str).execute().await?;
        db.create_table(TABLE_NAME, batch)
            .mode(CreateTableMode::Overwrite)
            .execute()
            .await?;
        Ok::<(), lancedb::Error>(())
    })?;

    Ok(())
}

/// Build the single RecordBatch that seeds the Lance table. Mirrors
/// the column order used by [`super::write_vectors_parquet`], so the
/// two sidecars are schema-compatible slot-for-slot.
fn build_batch(
    embeddings: &[Embedding],
    meta: &VectorsParquetMeta,
) -> Result<RecordBatch, arrow_schema::ArrowError> {
    let schema = Arc::new(vectors_schema(meta));

    let mut chunk_ids = StringBuilder::new();
    let mut sources = StringBuilder::new();
    let mut models = StringBuilder::new();
    let value_builder = Float32Builder::with_capacity(embeddings.len() * EMBEDDING_DIM);
    let mut vectors = FixedSizeListBuilder::with_capacity(
        value_builder,
        EMBEDDING_DIM as i32,
        embeddings.len(),
    );

    for e in embeddings {
        chunk_ids.append_value(&e.chunk_id);
        sources.append_value(e.source.to_string());
        models.append_value(&e.model);
        for v in &e.vector {
            vectors.values().append_value(*v);
        }
        vectors.append(true);
    }

    let chunk_ids_arr: ArrayRef = Arc::new(chunk_ids.finish());
    let sources_arr: ArrayRef = Arc::new(sources.finish());
    let models_arr: ArrayRef = Arc::new(models.finish());
    let vectors_arr: ArrayRef = Arc::new(vectors.finish());

    RecordBatch::try_new(
        schema,
        vec![chunk_ids_arr, sources_arr, vectors_arr, models_arr],
    )
}

/// The arrow schema LanceDB sees. Same columns as the parquet sidecar;
/// the `tzip.*` keys land on the schema's metadata map so a Lance
/// reader can recover the same provenance keys as a parquet reader.
fn vectors_schema(meta: &VectorsParquetMeta) -> Schema {
    let mut metadata = HashMap::new();
    metadata.insert("tzip.schema".to_string(), "tzip-vectors".to_string());
    metadata.insert("tzip.version".to_string(), "v1".to_string());
    metadata.insert(
        "tzip.archive_sha256".to_string(),
        meta.archive_sha256.clone(),
    );
    metadata.insert(
        "tzip.embedding_dim".to_string(),
        EMBEDDING_DIM.to_string(),
    );
    metadata.insert("tzip.produced_at".to_string(), meta.produced_at.clone());
    metadata.insert("tzip.model".to_string(), meta.model.clone());

    Schema::new_with_metadata(
        Fields::from(vec![
            Field::new("chunk_id", DataType::Utf8, false),
            Field::new("source_uri", DataType::Utf8, false),
            Field::new(
                "vector",
                DataType::FixedSizeList(
                    Arc::new(Field::new("item", DataType::Float32, true)),
                    EMBEDDING_DIM as i32,
                ),
                false,
            ),
            Field::new("model", DataType::Utf8, false),
        ]),
        metadata,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embed::{Embedder, MockEmbedder};
    use crate::uri::{ArchiveRef, TzipUri};
    use tempfile::TempDir;

    fn embedding(id: &str, text: &str) -> Embedding {
        let v = MockEmbedder::new().embed_one(text).unwrap();
        Embedding {
            chunk_id: id.to_string(),
            source: TzipUri::new(
                ArchiveRef::Ca {
                    sha256_hex: "abc".into(),
                },
                "docs/a.txt",
            ),
            vector: v,
            model: MockEmbedder::MODEL_NAME.to_string(),
        }
    }

    fn meta() -> VectorsParquetMeta {
        VectorsParquetMeta {
            archive_sha256: "deadbeef".to_string(),
            produced_at: "2026-12-20T00:00:00Z".to_string(),
            model: MockEmbedder::MODEL_NAME.to_string(),
        }
    }

    #[test]
    fn write_single_row_round_trips() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("vectors.lance");
        let embeddings = vec![embedding("id-1", "hello world")];
        write_vectors_lancedb(&db_path, &embeddings, &meta()).unwrap();

        // LanceDB wrote a directory with at least one manifest and a
        // table subdirectory. Don't over-specify the layout — Lance
        // changes it between major versions. Just confirm the table
        // exists.
        let tbl_dir = db_path.join(format!("{TABLE_NAME}.lance"));
        assert!(
            tbl_dir.is_dir(),
            "expected table dir at {}",
            tbl_dir.display()
        );
    }

    #[test]
    fn wrong_dim_rejected() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("vectors.lance");
        let mut e = embedding("bad", "whatever");
        e.vector.truncate(10);
        let err = write_vectors_lancedb(&db_path, &[e], &meta()).unwrap_err();
        assert!(matches!(err, LancedbWriteError::WrongDim { got: 10, .. }));
        // Caller should not see a half-written db on error.
        assert!(
            !db_path.exists(),
            "no db dir should be created on validation failure"
        );
    }

    #[test]
    fn overwrite_on_second_write() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("vectors.lance");
        let first = vec![embedding("id-1", "alpha")];
        let second = vec![
            embedding("id-1", "alpha"),
            embedding("id-2", "beta"),
            embedding("id-3", "gamma"),
        ];
        write_vectors_lancedb(&db_path, &first, &meta()).unwrap();
        write_vectors_lancedb(&db_path, &second, &meta()).unwrap();
        // Table dir still present after overwrite.
        let tbl_dir = db_path.join(format!("{TABLE_NAME}.lance"));
        assert!(tbl_dir.is_dir());
    }
}
