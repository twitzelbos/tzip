//! Parquet writers for the three cluster sidecars:
//!   `.tzip/cluster.v1.chunks.parquet`
//!   `.tzip/cluster.v1.entries.parquet`
//!   `.tzip/cluster.v1.clusters.parquet`
//!
//! Row schemas (match issue #294):
//!
//! chunks:
//!   | chunk_id   | Utf8      |
//!   | source_uri | Utf8      |
//!   | cluster_id | UInt32    |
//!   | score      | Float32   |
//!
//! entries:
//!   | entry       | Utf8     |
//!   | cluster_id  | UInt32   |
//!   | score       | Float32  |
//!
//! clusters:
//!   | cluster_id | UInt32                           |
//!   | size       | UInt32                           |
//!   | centroid   | FixedSizeList<Float32, EMBEDDING_DIM> |
//!   | title      | Utf8 (nullable — only filled by --label-via llm) |
//!   | summary    | Utf8 (nullable)                  |

use std::io::Write;
use std::sync::Arc;

use arrow_array::{
    builder::{FixedSizeListBuilder, Float32Builder, StringBuilder, UInt32Builder},
    ArrayRef, Float32Array, RecordBatch,
};
use arrow_schema::{DataType, Field, Schema};
use parquet::arrow::arrow_writer::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
use thiserror::Error;

use crate::cluster::{ChunkCluster, Cluster, EntryCluster};
use crate::embed::EMBEDDING_DIM;

#[derive(Debug, Clone)]
pub struct ClusterParquetMeta {
    pub archive_sha256: String,
    pub produced_at: String,
    pub model: String,
    /// Algorithm identifier — "kmeans" today; future variants (e.g.
    /// "hdbscan") can set this differently without breaking readers.
    pub cluster_algo: String,
    pub k: u32,
}

#[derive(Debug, Error)]
pub enum ClusterWriteError {
    #[error("arrow build error: {0}")]
    Arrow(#[from] arrow_schema::ArrowError),
    #[error("parquet write error: {0}")]
    Parquet(#[from] parquet::errors::ParquetError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("cluster {cluster_id} centroid length {got} != EMBEDDING_DIM ({EMBEDDING_DIM})")]
    BadCentroid { cluster_id: u32, got: usize },
}

pub fn write_cluster_chunks_parquet<W: Write + Send>(
    mut w: W,
    chunks: &[ChunkCluster],
    meta: &ClusterParquetMeta,
) -> Result<(), ClusterWriteError> {
    let schema = Arc::new(chunks_schema());

    let mut chunk_ids = StringBuilder::new();
    let mut sources = StringBuilder::new();
    let mut cids = UInt32Builder::with_capacity(chunks.len());
    let mut scores = Float32Builder::with_capacity(chunks.len());

    for c in chunks {
        chunk_ids.append_value(&c.chunk_id);
        sources.append_value(&c.source_uri);
        cids.append_value(c.cluster_id);
        scores.append_value(c.score);
    }

    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(chunk_ids.finish()) as ArrayRef,
            Arc::new(sources.finish()) as ArrayRef,
            Arc::new(cids.finish()) as ArrayRef,
            Arc::new(scores.finish()) as ArrayRef,
        ],
    )?;

    write_batch(&mut w, schema, &batch, meta, "tzip-cluster-chunks")
}

pub fn write_cluster_entries_parquet<W: Write + Send>(
    mut w: W,
    entries: &[EntryCluster],
    meta: &ClusterParquetMeta,
) -> Result<(), ClusterWriteError> {
    let schema = Arc::new(entries_schema());

    let mut names = StringBuilder::new();
    let mut cids = UInt32Builder::with_capacity(entries.len());
    let mut scores = Float32Builder::with_capacity(entries.len());

    for e in entries {
        names.append_value(&e.entry);
        cids.append_value(e.cluster_id);
        scores.append_value(e.score);
    }

    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(names.finish()) as ArrayRef,
            Arc::new(cids.finish()) as ArrayRef,
            Arc::new(scores.finish()) as ArrayRef,
        ],
    )?;

    write_batch(&mut w, schema, &batch, meta, "tzip-cluster-entries")
}

pub fn write_cluster_clusters_parquet<W: Write + Send>(
    mut w: W,
    clusters: &[Cluster],
    meta: &ClusterParquetMeta,
) -> Result<(), ClusterWriteError> {
    for c in clusters {
        if c.centroid.len() != EMBEDDING_DIM {
            return Err(ClusterWriteError::BadCentroid {
                cluster_id: c.cluster_id,
                got: c.centroid.len(),
            });
        }
    }

    let schema = Arc::new(clusters_schema());

    let mut cids = UInt32Builder::with_capacity(clusters.len());
    let mut sizes = UInt32Builder::with_capacity(clusters.len());
    let mut titles = StringBuilder::new();
    let mut summaries = StringBuilder::new();
    let value_builder = Float32Builder::with_capacity(clusters.len() * EMBEDDING_DIM);
    let mut centroid_builder = FixedSizeListBuilder::with_capacity(
        value_builder,
        EMBEDDING_DIM as i32,
        clusters.len(),
    );

    for c in clusters {
        cids.append_value(c.cluster_id);
        sizes.append_value(c.size);
        match &c.title {
            Some(t) => titles.append_value(t),
            None => titles.append_null(),
        }
        match &c.summary {
            Some(s) => summaries.append_value(s),
            None => summaries.append_null(),
        }
        for v in &c.centroid {
            centroid_builder.values().append_value(*v);
        }
        centroid_builder.append(true);
    }

    let centroid_arr = centroid_builder.finish();
    // Verify builder produced the expected layout; downcast proves the
    // inner type matches the schema.
    let _: &Float32Array = centroid_arr
        .values()
        .as_any()
        .downcast_ref::<Float32Array>()
        .expect("FixedSizeListBuilder<Float32Builder> produces Float32Array values");

    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(cids.finish()) as ArrayRef,
            Arc::new(sizes.finish()) as ArrayRef,
            Arc::new(centroid_arr) as ArrayRef,
            Arc::new(titles.finish()) as ArrayRef,
            Arc::new(summaries.finish()) as ArrayRef,
        ],
    )?;

    write_batch(&mut w, schema, &batch, meta, "tzip-cluster-clusters")
}

fn write_batch<W: Write + Send>(
    mut w: W,
    schema: Arc<Schema>,
    batch: &RecordBatch,
    meta: &ClusterParquetMeta,
    schema_name: &str,
) -> Result<(), ClusterWriteError> {
    let kv = vec![
        kv_pair("tzip.schema", schema_name),
        kv_pair("tzip.version", "v1"),
        kv_pair("tzip.archive_sha256", &meta.archive_sha256),
        kv_pair("tzip.produced_at", &meta.produced_at),
        kv_pair("tzip.model", &meta.model),
        kv_pair("tzip.cluster_algo", &meta.cluster_algo),
        kv_pair("tzip.k", &meta.k.to_string()),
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

fn kv_pair(k: &str, v: &str) -> KeyValue {
    KeyValue::new(k.to_string(), v.to_string())
}

pub fn chunks_schema() -> Schema {
    Schema::new(vec![
        Field::new("chunk_id", DataType::Utf8, false),
        Field::new("source_uri", DataType::Utf8, false),
        Field::new("cluster_id", DataType::UInt32, false),
        Field::new("score", DataType::Float32, false),
    ])
}

pub fn entries_schema() -> Schema {
    Schema::new(vec![
        Field::new("entry", DataType::Utf8, false),
        Field::new("cluster_id", DataType::UInt32, false),
        Field::new("score", DataType::Float32, false),
    ])
}

pub fn clusters_schema() -> Schema {
    Schema::new(vec![
        Field::new("cluster_id", DataType::UInt32, false),
        Field::new("size", DataType::UInt32, false),
        Field::new(
            "centroid",
            DataType::FixedSizeList(
                Arc::new(Field::new("item", DataType::Float32, true)),
                EMBEDDING_DIM as i32,
            ),
            false,
        ),
        Field::new("title", DataType::Utf8, true),
        Field::new("summary", DataType::Utf8, true),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta() -> ClusterParquetMeta {
        ClusterParquetMeta {
            archive_sha256: "a".repeat(64),
            produced_at: "2026-12-26T00:00:00Z".into(),
            model: "mock-blake3-384".into(),
            cluster_algo: "kmeans".into(),
            k: 3,
        }
    }

    #[test]
    fn chunks_round_trip() {
        let v = vec![ChunkCluster {
            chunk_id: "c1".into(),
            source_uri: format!("tzip://ca:{}#entry=a.txt", "a".repeat(64)),
            cluster_id: 2,
            score: 0.87,
        }];
        let mut buf = Vec::new();
        write_cluster_chunks_parquet(&mut buf, &v, &meta()).unwrap();
        assert_eq!(&buf[..4], b"PAR1");
    }

    #[test]
    fn clusters_rejects_bad_centroid() {
        let c = vec![Cluster {
            cluster_id: 0,
            size: 1,
            centroid: vec![0.0; 10],
            title: None,
            summary: None,
        }];
        let err = write_cluster_clusters_parquet(&mut Vec::new(), &c, &meta()).unwrap_err();
        assert!(matches!(err, ClusterWriteError::BadCentroid { got: 10, .. }));
    }

    #[test]
    fn clusters_round_trip_with_null_title() {
        let c = vec![
            Cluster {
                cluster_id: 0,
                size: 10,
                centroid: vec![0.1; EMBEDDING_DIM],
                title: Some("the alphas".into()),
                summary: Some("stuff about alpha".into()),
            },
            Cluster {
                cluster_id: 1,
                size: 7,
                centroid: vec![0.2; EMBEDDING_DIM],
                title: None,
                summary: None,
            },
        ];
        let mut buf = Vec::new();
        write_cluster_clusters_parquet(&mut buf, &c, &meta()).unwrap();
        assert_eq!(&buf[..4], b"PAR1");
    }
}
