//! Load `.tzip/vectors.v1.parquet` into a scannable in-memory index.
//!
//! Row shape (per `tzip-rag::store::parquet`): `chunk_id`, `source_uri`,
//! `vector` (FixedSizeList<Float32, EMBEDDING_DIM>), `model`. File-level
//! metadata carries `tzip.model`, `tzip.embedding_dim`, `tzip.archive_sha256`.
//!
//! The index slurps all rows into dense `Vec<f32>` slabs (one big allocation
//! for vectors, parallel string vecs for chunk_id + source_uri). For
//! corpora with 500k chunks × 384-dim f32, that's ~750 MiB — fits on
//! laptops; above that, pull in LanceDB (feature `rag-lancedb`).

use std::collections::HashMap;
use std::io::Read;

use arrow_array::{Array, FixedSizeListArray, Float32Array, StringArray};
use bytes::Bytes;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use thiserror::Error;

use crate::embed::EMBEDDING_DIM;

/// Failure modes when loading `.tzip/vectors.v1.parquet`.
#[derive(Debug, Error)]
pub enum VectorsLoadError {
    #[error("read sidecar body: {0}")]
    Io(#[from] std::io::Error),
    #[error("parquet open: {0}")]
    Parquet(#[from] parquet::errors::ParquetError),
    #[error("arrow decode: {0}")]
    Arrow(#[from] arrow_schema::ArrowError),
    #[error("vectors sidecar missing required column `{0}`")]
    MissingColumn(&'static str),
    #[error("vectors sidecar `{0}` column has unexpected type")]
    WrongColumnType(&'static str),
    #[error(
        "vectors sidecar embedding dim is {got} but tzip-rag is built against \
         EMBEDDING_DIM={expected}; rebuild with matching dim"
    )]
    DimMismatch { got: usize, expected: usize },
    #[error("vectors sidecar row {row} has null vector")]
    NullVector { row: usize },
    #[error("vectors sidecar schema/version: {0}")]
    SchemaVersion(#[from] crate::schema_version::SchemaVersionError),
}

/// Per-row metadata on an embedded chunk, plus the in-memory vector offset.
#[derive(Debug, Clone)]
pub struct VectorRow {
    /// SHA-256 hex of chunk text — joins with chunks sidecar.
    pub chunk_id: String,
    /// Full `tzip://…` URI — self-citing retrieval result.
    pub source_uri: String,
}

/// A vector hit from `scan_cosine` — index into the loaded rows plus score.
#[derive(Debug, Clone, Copy)]
pub struct VectorHit {
    /// Row index into [`VectorIndex::rows`].
    pub row: usize,
    /// Cosine similarity in `[-1.0, 1.0]`; higher = closer.
    pub score: f32,
}

/// In-memory vector index for brute-force cosine scan.
#[derive(Debug)]
pub struct VectorIndex {
    /// Embedder model identifier from file-level metadata
    /// (e.g. `"mock-blake3-384"`, `"openai/text-embedding-3-small"`).
    pub model: String,
    /// Archive SHA-256 from file-level metadata; `None` if absent.
    pub archive_sha256: Option<String>,
    /// Per-row metadata, in on-disk row order.
    pub rows: Vec<VectorRow>,
    /// Flat `N * EMBEDDING_DIM` buffer. Row `i`'s vector is
    /// `vectors[i*EMBEDDING_DIM..(i+1)*EMBEDDING_DIM]`. Already L2-normalized
    /// by the embedder, so cosine reduces to dot product.
    vectors: Vec<f32>,
}

impl VectorIndex {
    /// Load a sidecar from any `Read`er (typically a `Vec<u8>` cursor
    /// over bytes extracted from the archive via `stream_entry_to`).
    pub fn load<R: Read>(mut reader: R) -> Result<Self, VectorsLoadError> {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf)?;
        Self::load_bytes(buf)
    }

    /// Load from an already-buffered byte vector. Preferred when the caller
    /// already has the sidecar body in memory — avoids a redundant copy.
    pub fn load_bytes(bytes: Vec<u8>) -> Result<Self, VectorsLoadError> {
        let builder = ParquetRecordBatchReaderBuilder::try_new(Bytes::from(bytes))?;

        // File-level metadata lives under the parquet file's key_value_metadata.
        // Validate `tzip.schema` + `tzip.version` first so a future v2
        // sidecar doesn't silently misread through a v1 reader. #301.
        let kv_pairs: Vec<(String, String)> = builder
            .metadata()
            .file_metadata()
            .key_value_metadata()
            .map(|kv| {
                kv.iter()
                    .filter_map(|p| p.value.as_ref().map(|v| (p.key.clone(), v.clone())))
                    .collect()
            })
            .unwrap_or_default();
        crate::schema_version::check_schema_version(
            kv_pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())),
            "tzip-vectors",
            ".tzip/vectors.v1.parquet",
        )?;

        let (model, archive_sha256) = extract_file_metadata(&builder);

        let reader = builder.build()?;

        let mut rows: Vec<VectorRow> = Vec::new();
        let mut vectors: Vec<f32> = Vec::new();

        for batch in reader {
            let batch = batch?;

            let chunk_ids = batch
                .column_by_name("chunk_id")
                .ok_or(VectorsLoadError::MissingColumn("chunk_id"))?
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or(VectorsLoadError::WrongColumnType("chunk_id"))?;
            let sources = batch
                .column_by_name("source_uri")
                .ok_or(VectorsLoadError::MissingColumn("source_uri"))?
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or(VectorsLoadError::WrongColumnType("source_uri"))?;
            let vector_col = batch
                .column_by_name("vector")
                .ok_or(VectorsLoadError::MissingColumn("vector"))?
                .as_any()
                .downcast_ref::<FixedSizeListArray>()
                .ok_or(VectorsLoadError::WrongColumnType("vector"))?;

            let dim = vector_col.value_length() as usize;
            if dim != EMBEDDING_DIM {
                return Err(VectorsLoadError::DimMismatch {
                    got: dim,
                    expected: EMBEDDING_DIM,
                });
            }

            // The inner values buffer is a Float32Array of total length
            // batch_rows * dim.
            let values = vector_col
                .values()
                .as_any()
                .downcast_ref::<Float32Array>()
                .ok_or(VectorsLoadError::WrongColumnType("vector.item"))?;

            let n = batch.num_rows();
            vectors.reserve(n * EMBEDDING_DIM);
            for i in 0..n {
                if vector_col.is_null(i) {
                    return Err(VectorsLoadError::NullVector {
                        row: rows.len() + i,
                    });
                }
                let start = i * EMBEDDING_DIM;
                for j in 0..EMBEDDING_DIM {
                    vectors.push(values.value(start + j));
                }
                rows.push(VectorRow {
                    chunk_id: chunk_ids.value(i).to_string(),
                    source_uri: sources.value(i).to_string(),
                });
            }
        }

        Ok(Self {
            model,
            archive_sha256,
            rows,
            vectors,
        })
    }

    /// Build an index directly from raw parts. For tests, and for
    /// downstream code that already has vectors in memory (the
    /// classifier and clusterer in `tzip_rag::classify` /
    /// `tzip_rag::cluster`). Does not validate L2-normalization;
    /// caller is responsible.
    pub fn from_parts(
        model: String,
        archive_sha256: Option<String>,
        rows: Vec<VectorRow>,
        vectors: Vec<f32>,
    ) -> Self {
        debug_assert_eq!(
            vectors.len(),
            rows.len() * EMBEDDING_DIM,
            "from_parts: vector slab size doesn't match row count"
        );
        Self {
            model,
            archive_sha256,
            rows,
            vectors,
        }
    }

    /// Number of embedded chunks in the index.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// `true` iff no rows were loaded.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Fetch the raw vector slab for a row (useful for tests).
    pub fn vector(&self, row: usize) -> &[f32] {
        &self.vectors[row * EMBEDDING_DIM..(row + 1) * EMBEDDING_DIM]
    }

    /// Brute-force cosine scan. Returns top-`k` hits with score ≥ `min_score`,
    /// sorted descending by score. Ties break lexically by chunk_id for
    /// determinism.
    ///
    /// Assumes `query` is L2-normalized (matches the index's vectors);
    /// callers get the right behavior by passing the output of
    /// [`Embedder::embed_one`][crate::embed::Embedder::embed_one] on the
    /// same embedder that produced the sidecar.
    pub fn scan_cosine(&self, query: &[f32], k: usize, min_score: f32) -> Vec<VectorHit> {
        if query.len() != EMBEDDING_DIM || self.rows.is_empty() || k == 0 {
            return Vec::new();
        }
        let mut hits: Vec<VectorHit> = Vec::with_capacity(self.rows.len());
        for row in 0..self.rows.len() {
            let v = self.vector(row);
            // Both query and stored vectors are L2-normalized, so cosine
            // similarity is just the dot product. Loop (not iter.fold)
            // because the compiler vectorizes this cleanly.
            let mut dot: f32 = 0.0;
            for j in 0..EMBEDDING_DIM {
                dot += query[j] * v[j];
            }
            if dot >= min_score {
                hits.push(VectorHit { row, score: dot });
            }
        }
        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| self.rows[a.row].chunk_id.cmp(&self.rows[b.row].chunk_id))
        });
        hits.truncate(k);
        hits
    }

    /// Row-index lookup by chunk_id. Used by graph expansion to go from
    /// text_unit → candidate chunk → score boost.
    pub fn row_by_chunk_id(&self) -> HashMap<&str, usize> {
        self.rows
            .iter()
            .enumerate()
            .map(|(i, r)| (r.chunk_id.as_str(), i))
            .collect()
    }

    /// Row-index lookup by source URI. Used by the hybrid ranker to go
    /// from a graph-surfaced URI back to its chunk_id via the vector
    /// side (URIs are the shared key between the two sidecars).
    pub fn row_by_source_uri(&self) -> HashMap<&str, usize> {
        self.rows
            .iter()
            .enumerate()
            .map(|(i, r)| (r.source_uri.as_str(), i))
            .collect()
    }

    /// Row accessor by index — used by the ranker to materialise a hit.
    /// Panics on an out-of-range index to match `Vec`'s indexing
    /// contract (`scan_cosine` only returns in-range hits).
    pub fn row(&self, idx: usize) -> &VectorRow {
        &self.rows[idx]
    }
}

fn extract_file_metadata<R: parquet::file::reader::ChunkReader>(
    builder: &ParquetRecordBatchReaderBuilder<R>,
) -> (String, Option<String>) {
    let mut model = String::from("unknown");
    let mut archive_sha = None;
    let kv = builder.metadata().file_metadata().key_value_metadata();
    if let Some(kv) = kv {
        for pair in kv {
            match pair.key.as_str() {
                "tzip.model" => {
                    if let Some(v) = &pair.value {
                        model = v.clone();
                    }
                }
                "tzip.archive_sha256" => {
                    if let Some(v) = &pair.value {
                        if !v.is_empty() {
                            archive_sha = Some(v.clone());
                        }
                    }
                }
                _ => {}
            }
        }
    }
    (model, archive_sha)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embed::{Embedder, Embedding, MockEmbedder};
    use crate::store::{write_vectors_parquet, VectorsParquetMeta};
    use crate::uri::{ArchiveRef, TzipUri};

    fn mk_embedding(id: &str, text: &str) -> Embedding {
        let e = MockEmbedder::new();
        let v = e.embed_one(text).unwrap();
        Embedding {
            chunk_id: id.to_string(),
            source: TzipUri::new(
                ArchiveRef::Ca {
                    sha256_hex: "a".repeat(64),
                },
                format!("{id}.txt"),
            ),
            vector: v,
            model: MockEmbedder::MODEL_NAME.to_string(),
        }
    }

    fn mk_sidecar(embs: &[Embedding]) -> Vec<u8> {
        let meta = VectorsParquetMeta {
            archive_sha256: "deadbeef".into(),
            produced_at: "2026-12-20T00:00:00Z".into(),
            model: MockEmbedder::MODEL_NAME.to_string(),
        };
        let mut buf = Vec::new();
        write_vectors_parquet(&mut buf, embs, &meta).unwrap();
        buf
    }

    #[test]
    fn load_preserves_rows_and_metadata() {
        let embs = vec![
            mk_embedding("aaa", "hello"),
            mk_embedding("bbb", "world"),
            mk_embedding("ccc", "goodbye"),
        ];
        let idx = VectorIndex::load_bytes(mk_sidecar(&embs)).unwrap();
        assert_eq!(idx.len(), 3);
        assert_eq!(idx.model, MockEmbedder::MODEL_NAME);
        assert_eq!(idx.archive_sha256.as_deref(), Some("deadbeef"));
        assert_eq!(idx.rows[0].chunk_id, "aaa");
        assert_eq!(idx.rows[1].chunk_id, "bbb");
        assert_eq!(idx.rows[2].chunk_id, "ccc");
    }

    #[test]
    fn scan_self_is_top_hit() {
        let embs = vec![
            mk_embedding("aaa", "the quick brown fox"),
            mk_embedding("bbb", "jumps over"),
            mk_embedding("ccc", "the lazy dog"),
        ];
        let idx = VectorIndex::load_bytes(mk_sidecar(&embs)).unwrap();
        let e = MockEmbedder::new();
        let q = e.embed_one("the quick brown fox").unwrap();
        let hits = idx.scan_cosine(&q, 3, -1.0);
        assert_eq!(hits.len(), 3);
        assert_eq!(idx.rows[hits[0].row].chunk_id, "aaa");
        // Self-match on L2-normalized vectors is score 1.0.
        assert!((hits[0].score - 1.0).abs() < 1e-5, "top score {}", hits[0].score);
    }

    #[test]
    fn scan_respects_top_k_and_min_score() {
        let embs = vec![
            mk_embedding("aaa", "alpha"),
            mk_embedding("bbb", "beta"),
            mk_embedding("ccc", "gamma"),
            mk_embedding("ddd", "delta"),
        ];
        let idx = VectorIndex::load_bytes(mk_sidecar(&embs)).unwrap();
        let e = MockEmbedder::new();
        let q = e.embed_one("alpha").unwrap();
        let hits = idx.scan_cosine(&q, 2, -1.0);
        assert_eq!(hits.len(), 2);
        let strict = idx.scan_cosine(&q, 10, 0.999);
        // Only the self-match is above 0.999 (orthogonal mock vectors
        // for other items).
        assert_eq!(strict.len(), 1);
        assert_eq!(idx.rows[strict[0].row].chunk_id, "aaa");
    }

    #[test]
    fn scan_deterministic_tie_break_by_chunk_id() {
        // Same text → same vector → identical scores. Tie-break must
        // be lexical by chunk_id for byte-identical output across runs.
        let embs = vec![
            mk_embedding("zzz", "same"),
            mk_embedding("aaa", "same"),
            mk_embedding("mmm", "same"),
        ];
        let idx = VectorIndex::load_bytes(mk_sidecar(&embs)).unwrap();
        let e = MockEmbedder::new();
        let q = e.embed_one("same").unwrap();
        let hits = idx.scan_cosine(&q, 3, -1.0);
        assert_eq!(idx.rows[hits[0].row].chunk_id, "aaa");
        assert_eq!(idx.rows[hits[1].row].chunk_id, "mmm");
        assert_eq!(idx.rows[hits[2].row].chunk_id, "zzz");
    }

    #[test]
    fn scan_empty_index_returns_empty() {
        let idx = VectorIndex {
            model: "x".into(),
            archive_sha256: None,
            rows: Vec::new(),
            vectors: Vec::new(),
        };
        let q = vec![0.0; EMBEDDING_DIM];
        assert!(idx.scan_cosine(&q, 5, 0.0).is_empty());
    }

    #[test]
    fn scan_wrong_dim_query_returns_empty() {
        let embs = vec![mk_embedding("aaa", "x")];
        let idx = VectorIndex::load_bytes(mk_sidecar(&embs)).unwrap();
        let q = vec![0.0; 10];
        assert!(idx.scan_cosine(&q, 5, 0.0).is_empty());
    }

    /// Builds a well-formed vectors parquet, then rewrites its file-
    /// level kv metadata with a bogus schema/version, and verifies
    /// the reader refuses to load it. Guards against a future-v2
    /// sidecar silently misreading through a v1 reader. #301.
    fn mk_sidecar_with_bad_meta(embs: &[Embedding], schema: &str, version: &str) -> Vec<u8> {
        use ::parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
        use ::parquet::arrow::ArrowWriter;
        use ::parquet::file::metadata::KeyValue;
        use ::parquet::file::properties::WriterProperties;
        use bytes::Bytes;
        let good = mk_sidecar(embs);
        let builder = ParquetRecordBatchReaderBuilder::try_new(Bytes::from(good)).unwrap();
        let schema_arrow = builder.schema().clone();
        let reader = builder.build().unwrap();
        let batches: Vec<_> = reader.map(|b| b.unwrap()).collect();
        let props = WriterProperties::builder()
            .set_key_value_metadata(Some(vec![
                KeyValue::new("tzip.schema".into(), Some(schema.into())),
                KeyValue::new("tzip.version".into(), Some(version.into())),
                KeyValue::new("tzip.archive_sha256".into(), Some("deadbeef".into())),
                KeyValue::new("tzip.embedding_dim".into(), Some(EMBEDDING_DIM.to_string())),
            ]))
            .build();
        let mut out = Vec::new();
        {
            let mut w = ArrowWriter::try_new(&mut out, schema_arrow, Some(props)).unwrap();
            for b in batches {
                w.write(&b).unwrap();
            }
            w.close().unwrap();
        }
        out
    }

    #[test]
    fn load_rejects_wrong_schema() {
        let embs = vec![mk_embedding("aaa", "x")];
        let bytes = mk_sidecar_with_bad_meta(&embs, "tzip-cluster", "v1");
        let err = VectorIndex::load_bytes(bytes).unwrap_err();
        assert!(
            matches!(err, VectorsLoadError::SchemaVersion(_)),
            "expected SchemaVersion error, got: {err:?}"
        );
    }

    #[test]
    fn load_rejects_future_version() {
        let embs = vec![mk_embedding("aaa", "x")];
        let bytes = mk_sidecar_with_bad_meta(&embs, "tzip-vectors", "v2");
        let err = VectorIndex::load_bytes(bytes).unwrap_err();
        assert!(
            matches!(err, VectorsLoadError::SchemaVersion(_)),
            "expected SchemaVersion error, got: {err:?}"
        );
    }
}
