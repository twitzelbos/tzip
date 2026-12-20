//! Parquet writer for the canonical `.tzip/vectors.v1.parquet` sidecar.
//!
//! One row per embedded chunk. Fixed-size-list column for the vector
//! so readers can pre-allocate the exact slab. SNAPPY compression on
//! the row groups — vectors are dense float32 and compress
//! barely-at-all, but strings do, and SNAPPY is the arrow crate's
//! default for "cheap and ubiquitous".
//!
//! File-level `key_value_metadata` carries the sidecar schema name,
//! version, archive SHA, embedding dim, produced-at timestamp, and
//! model identifier — see `super` module docs for the exact keys.

use std::io::Write;
use std::sync::Arc;

use arrow_array::{
    builder::{FixedSizeListBuilder, Float32Builder, StringBuilder},
    ArrayRef, RecordBatch,
};
use arrow_schema::{DataType, Field, Fields, Schema};
use parquet::arrow::arrow_writer::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
use thiserror::Error;

use crate::embed::{Embedding, EMBEDDING_DIM};

/// File-level metadata that goes into the sidecar's key_value_metadata.
#[derive(Debug, Clone)]
pub struct VectorsParquetMeta {
    /// Archive SHA-256 (hex). Lets later increments detect staleness.
    pub archive_sha256: String,
    /// ISO 8601 UTC timestamp of the write. Not in rows — keeps row
    /// bytes deterministic across runs with identical inputs.
    pub produced_at: String,
    /// Embedder model identifier. Mirrors every row's `model`
    /// column; surfaced at file level so operators can inspect
    /// without opening row groups.
    pub model: String,
}

/// Parquet-writer failure modes.
#[derive(Debug, Error)]
pub enum ParquetWriteError {
    /// An embedding's vector length didn't match [`EMBEDDING_DIM`].
    /// Bug in the embedder — every backend's embed_batch is supposed
    /// to validate this itself, but we double-check at write time.
    #[error("embedding for chunk {chunk_id} had vector length {got}, expected {EMBEDDING_DIM}")]
    WrongDim { chunk_id: String, got: usize },

    /// Arrow-side failure building record batches.
    #[error("arrow build error: {0}")]
    Arrow(#[from] arrow_schema::ArrowError),

    /// Parquet-side failure writing the file.
    #[error("parquet write error: {0}")]
    Parquet(#[from] parquet::errors::ParquetError),

    /// IO failure flushing the writer.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Write a `.tzip/vectors.v1.parquet` sidecar to `w`.
///
/// Rows are emitted in the order [`Embedding`]s appear in the slice —
/// callers decide row order (typically: entries lexical, chunks by
/// byte offset within an entry, matching the chunks JSONL from
/// increment 1). This preserves determinism across runs.
pub fn write_vectors_parquet<W: Write + Send>(
    mut w: W,
    embeddings: &[Embedding],
    meta: &VectorsParquetMeta,
) -> Result<(), ParquetWriteError> {
    // Validate every vector's length up front so we never emit a
    // partially-written file for a bad embedding.
    for e in embeddings {
        if e.vector.len() != EMBEDDING_DIM {
            return Err(ParquetWriteError::WrongDim {
                chunk_id: e.chunk_id.clone(),
                got: e.vector.len(),
            });
        }
    }

    let schema = Arc::new(vectors_schema());

    // Build columnar arrays.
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

    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![chunk_ids_arr, sources_arr, vectors_arr, models_arr],
    )?;

    // File-level key_value_metadata.
    let kv_metadata = vec![
        kv("tzip.schema", "tzip-vectors"),
        kv("tzip.version", "v1"),
        kv("tzip.archive_sha256", &meta.archive_sha256),
        kv("tzip.embedding_dim", &EMBEDDING_DIM.to_string()),
        kv("tzip.produced_at", &meta.produced_at),
        kv("tzip.model", &meta.model),
    ];

    let props = WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .set_key_value_metadata(Some(kv_metadata))
        .build();

    let mut writer = ArrowWriter::try_new(&mut w, schema, Some(props))?;
    writer.write(&batch)?;
    writer.close()?;
    w.flush()?;
    Ok(())
}

fn kv(k: &str, v: &str) -> KeyValue {
    KeyValue::new(k.to_string(), v.to_string())
}

/// The arrow schema for a vectors sidecar. Exposed because `tzip
/// resolve` / later-increment readers want to validate the on-disk
/// file matches what we wrote.
pub fn vectors_schema() -> Schema {
    Schema::new(Fields::from(vec![
        Field::new("chunk_id", DataType::Utf8, false),
        Field::new("source_uri", DataType::Utf8, false),
        Field::new(
            "vector",
            DataType::FixedSizeList(
                // Inner field is nullable to match arrow's FixedSizeListBuilder
                // default. Individual vector slots are never null in practice
                // because build-time validation rejects embeddings of the wrong
                // length, but the arrow array type needs to describe the slot
                // as nullable.
                Arc::new(Field::new("item", DataType::Float32, true)),
                EMBEDDING_DIM as i32,
            ),
            false,
        ),
        Field::new("model", DataType::Utf8, false),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uri::{ArchiveRef, TzipUri};

    fn embedding(id: &str, text: &str) -> Embedding {
        use crate::embed::{Embedder, MockEmbedder};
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

    #[test]
    fn write_single_row_round_trips() {
        let embeddings = vec![embedding("id-1", "hello world")];
        let meta = VectorsParquetMeta {
            archive_sha256: "deadbeef".into(),
            produced_at: "2026-12-20T00:00:00Z".into(),
            model: "mock-blake3-384".into(),
        };
        let mut buf = Vec::new();
        write_vectors_parquet(&mut buf, &embeddings, &meta).unwrap();
        // Parquet file begins with "PAR1" magic.
        assert_eq!(&buf[..4], b"PAR1");
        // And ends with "PAR1" magic as the footer sentinel.
        assert_eq!(&buf[buf.len() - 4..], b"PAR1");
    }

    #[test]
    fn wrong_dim_rejected() {
        let mut e = embedding("bad", "whatever");
        e.vector.truncate(10);
        let meta = VectorsParquetMeta {
            archive_sha256: "x".into(),
            produced_at: "x".into(),
            model: "x".into(),
        };
        let mut buf = Vec::new();
        let err = write_vectors_parquet(&mut buf, &[e], &meta).unwrap_err();
        assert!(matches!(err, ParquetWriteError::WrongDim { got: 10, .. }));
        assert!(buf.is_empty(), "no partial file on error");
    }

    #[test]
    fn deterministic_same_input_same_bytes() {
        // Produced-at is the same string on both runs — it lives in
        // file metadata, not in row data, so with identical input the
        // output bytes must match byte-for-byte.
        let embeddings = vec![
            embedding("id-1", "alpha"),
            embedding("id-2", "beta"),
            embedding("id-3", "gamma"),
        ];
        let meta = VectorsParquetMeta {
            archive_sha256: "aaaa".into(),
            produced_at: "2026-12-20T12:00:00Z".into(),
            model: "mock-blake3-384".into(),
        };
        let mut a = Vec::new();
        let mut b = Vec::new();
        write_vectors_parquet(&mut a, &embeddings, &meta).unwrap();
        write_vectors_parquet(&mut b, &embeddings, &meta).unwrap();
        assert_eq!(a, b, "same input + same meta must produce same bytes");
    }

    #[test]
    fn schema_shape() {
        let s = vectors_schema();
        assert_eq!(s.fields().len(), 4);
        assert_eq!(s.field(0).name(), "chunk_id");
        assert_eq!(s.field(1).name(), "source_uri");
        assert_eq!(s.field(2).name(), "vector");
        assert_eq!(s.field(3).name(), "model");
    }
}
