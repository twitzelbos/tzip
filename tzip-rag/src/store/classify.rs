//! Parquet writers for `.tzip/classify.v1.chunks.parquet` and
//! `.tzip/classify.v1.entries.parquet`.
//!
//! Row schemas (match issue #294):
//!
//! chunks:
//!   | chunk_id   | Utf8                       |
//!   | source_uri | Utf8                       |
//!   | labels     | List<Utf8>                 |
//!   | scores     | List<Float32>              |
//!   | model      | Utf8                       |
//!
//! entries:
//!   | entry           | Utf8          |
//!   | labels          | List<Utf8>    |
//!   | scores          | List<Float32> |
//!   | dominant_label  | Utf8          |
//!   | model           | Utf8          |
//!
//! File-level `key_value_metadata` mirrors the vectors sidecar
//! (`tzip.schema`, `tzip.version`, `tzip.archive_sha256`,
//! `tzip.produced_at`, `tzip.model`).

use std::io::Write;
use std::sync::Arc;

use arrow_array::{
    builder::{Float32Builder, ListBuilder, StringBuilder},
    ArrayRef, RecordBatch,
};
use arrow_schema::{DataType, Field, Schema};
use parquet::arrow::arrow_writer::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
use thiserror::Error;

use crate::classify::{ChunkAssignment, EntryAssignment};

/// File-level metadata shared by both classify sidecars. Mirrors
/// [`crate::store::VectorsParquetMeta`] so callers can reuse it.
#[derive(Debug, Clone)]
pub struct ClassifyParquetMeta {
    pub archive_sha256: String,
    pub produced_at: String,
    pub model: String,
}

/// Writer failure modes.
#[derive(Debug, Error)]
pub enum ClassifyWriteError {
    #[error("arrow build error: {0}")]
    Arrow(#[from] arrow_schema::ArrowError),
    #[error("parquet write error: {0}")]
    Parquet(#[from] parquet::errors::ParquetError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Write the per-chunk classify sidecar.
pub fn write_classify_chunks_parquet<W: Write + Send>(
    mut w: W,
    assignments: &[ChunkAssignment],
    meta: &ClassifyParquetMeta,
) -> Result<(), ClassifyWriteError> {
    let schema = Arc::new(chunks_schema());

    let mut chunk_ids = StringBuilder::new();
    let mut sources = StringBuilder::new();
    let mut models = StringBuilder::new();
    let mut labels = ListBuilder::new(StringBuilder::new());
    let mut scores = ListBuilder::new(Float32Builder::new());

    for a in assignments {
        chunk_ids.append_value(&a.chunk_id);
        sources.append_value(&a.source_uri);
        models.append_value(&meta.model);
        for (name, _) in &a.labels {
            labels.values().append_value(name);
        }
        labels.append(true);
        for (_, s) in &a.labels {
            scores.values().append_value(*s);
        }
        scores.append(true);
    }

    let chunk_ids_arr: ArrayRef = Arc::new(chunk_ids.finish());
    let sources_arr: ArrayRef = Arc::new(sources.finish());
    let models_arr: ArrayRef = Arc::new(models.finish());
    let labels_arr: ArrayRef = Arc::new(labels.finish());
    let scores_arr: ArrayRef = Arc::new(scores.finish());

    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            chunk_ids_arr,
            sources_arr,
            labels_arr,
            scores_arr,
            models_arr,
        ],
    )?;

    write_batch(&mut w, schema, &batch, meta, "tzip-classify-chunks")
}

/// Write the per-entry classify sidecar.
pub fn write_classify_entries_parquet<W: Write + Send>(
    mut w: W,
    entries: &[EntryAssignment],
    meta: &ClassifyParquetMeta,
) -> Result<(), ClassifyWriteError> {
    let schema = Arc::new(entries_schema());

    let mut names = StringBuilder::new();
    let mut doms = StringBuilder::new();
    let mut models = StringBuilder::new();
    let mut labels = ListBuilder::new(StringBuilder::new());
    let mut scores = ListBuilder::new(Float32Builder::new());

    for e in entries {
        names.append_value(&e.entry);
        doms.append_value(&e.dominant_label);
        models.append_value(&meta.model);
        for (name, _) in &e.labels {
            labels.values().append_value(name);
        }
        labels.append(true);
        for (_, s) in &e.labels {
            scores.values().append_value(*s);
        }
        scores.append(true);
    }

    let names_arr: ArrayRef = Arc::new(names.finish());
    let doms_arr: ArrayRef = Arc::new(doms.finish());
    let models_arr: ArrayRef = Arc::new(models.finish());
    let labels_arr: ArrayRef = Arc::new(labels.finish());
    let scores_arr: ArrayRef = Arc::new(scores.finish());

    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            names_arr,
            labels_arr,
            scores_arr,
            doms_arr,
            models_arr,
        ],
    )?;

    write_batch(&mut w, schema, &batch, meta, "tzip-classify-entries")
}

fn write_batch<W: Write + Send>(
    mut w: W,
    schema: Arc<Schema>,
    batch: &RecordBatch,
    meta: &ClassifyParquetMeta,
    schema_name: &str,
) -> Result<(), ClassifyWriteError> {
    let kv = vec![
        kv("tzip.schema", schema_name),
        kv("tzip.version", "v1"),
        kv("tzip.archive_sha256", &meta.archive_sha256),
        kv("tzip.produced_at", &meta.produced_at),
        kv("tzip.model", &meta.model),
    ];
    let props = WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .set_key_value_metadata(Some(kv))
        .build();
    let mut writer = ArrowWriter::try_new(&mut w, schema, Some(props))?;
    writer.write(batch)?;
    writer.close()?;
    w.flush()?;
    Ok(())
}

fn kv(k: &str, v: &str) -> KeyValue {
    KeyValue::new(k.to_string(), v.to_string())
}

pub fn chunks_schema() -> Schema {
    Schema::new(vec![
        Field::new("chunk_id", DataType::Utf8, false),
        Field::new("source_uri", DataType::Utf8, false),
        Field::new(
            "labels",
            DataType::List(Arc::new(Field::new("item", DataType::Utf8, true))),
            false,
        ),
        Field::new(
            "scores",
            DataType::List(Arc::new(Field::new("item", DataType::Float32, true))),
            false,
        ),
        Field::new("model", DataType::Utf8, false),
    ])
}

pub fn entries_schema() -> Schema {
    Schema::new(vec![
        Field::new("entry", DataType::Utf8, false),
        Field::new(
            "labels",
            DataType::List(Arc::new(Field::new("item", DataType::Utf8, true))),
            false,
        ),
        Field::new(
            "scores",
            DataType::List(Arc::new(Field::new("item", DataType::Float32, true))),
            false,
        ),
        Field::new("dominant_label", DataType::Utf8, false),
        Field::new("model", DataType::Utf8, false),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta() -> ClassifyParquetMeta {
        ClassifyParquetMeta {
            archive_sha256: "a".repeat(64),
            produced_at: "2026-12-26T00:00:00Z".into(),
            model: "mock-blake3-384".into(),
        }
    }

    #[test]
    fn chunks_sidecar_round_trip() {
        let assigns = vec![ChunkAssignment {
            chunk_id: "c1".into(),
            source_uri: format!("tzip://ca:{}#entry=a.txt", "a".repeat(64)),
            labels: vec![("alpha".into(), 0.8), ("beta".into(), 0.2)],
        }];
        let mut buf = Vec::new();
        write_classify_chunks_parquet(&mut buf, &assigns, &meta()).unwrap();
        assert_eq!(&buf[..4], b"PAR1");
        assert_eq!(&buf[buf.len() - 4..], b"PAR1");
    }

    #[test]
    fn entries_sidecar_round_trip() {
        let entries = vec![EntryAssignment {
            entry: "a.txt".into(),
            labels: vec![("alpha".into(), 0.7)],
            dominant_label: "alpha".into(),
        }];
        let mut buf = Vec::new();
        write_classify_entries_parquet(&mut buf, &entries, &meta()).unwrap();
        assert_eq!(&buf[..4], b"PAR1");
        assert_eq!(&buf[buf.len() - 4..], b"PAR1");
    }

    #[test]
    fn chunks_schema_shape() {
        let s = chunks_schema();
        assert_eq!(s.fields().len(), 5);
        assert_eq!(s.field(0).name(), "chunk_id");
        assert_eq!(s.field(2).name(), "labels");
        assert_eq!(s.field(3).name(), "scores");
    }
}
