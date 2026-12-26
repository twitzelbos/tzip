//! Zero-shot cosine classifier over a vectors sidecar.
//!
//! Given a user-supplied taxonomy (`Labels`) and a loaded vectors
//! sidecar (`VectorIndex`), embeds each label's description with the
//! same embedder that produced the sidecar, then ranks chunks by
//! cosine similarity. Per-chunk assignments aggregate up to per-entry
//! assignments by averaging label scores across each entry's chunks.
//!
//! Vectors are L2-normalized by every embedder in `tzip_rag::embed`,
//! so cosine reduces to a dot product.
//!
//! See `.claude/plans/` (none) + issue #294 for the full design.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::embed::{EmbedError, Embedder, EMBEDDING_DIM};
use crate::query::VectorIndex;
use crate::uri::TzipUri;

/// User-facing label taxonomy. Parsed from a YAML file at the CLI
/// layer; the classifier itself is YAML-free.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Labels {
    pub labels: Vec<Label>,
}

/// One label in the taxonomy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Label {
    /// Short identifier, becomes the sidecar's `labels[].name` value.
    pub name: String,
    /// Prose that gets embedded. Should read like a definition —
    /// the cosine ranker only has this text to match against.
    pub description: String,
}

/// Classifier failure modes. Kept small — this is a thin wrapper over
/// an embedder call plus a loop.
#[derive(Debug, Error)]
pub enum ClassifyError {
    #[error("labels taxonomy is empty")]
    EmptyLabels,
    #[error("duplicate label name: {0}")]
    DuplicateLabel(String),
    #[error("embedder failure: {0}")]
    Embed(#[from] EmbedError),
}

/// A classifier built from a label taxonomy + its embedded descriptions.
#[derive(Debug, Clone)]
pub struct Classifier {
    names: Vec<String>,
    /// Flat `n_labels * EMBEDDING_DIM`. Each slice is L2-normalized
    /// (every embedder guarantees this).
    vectors: Vec<f32>,
    /// Embedder model identifier — propagated to the sidecar so
    /// downstream readers can detect classify-vs-sidecar drift.
    pub model: String,
}

impl Classifier {
    /// Build a classifier by embedding each label's description.
    pub fn new(labels: &Labels, embedder: &dyn Embedder) -> Result<Self, ClassifyError> {
        if labels.labels.is_empty() {
            return Err(ClassifyError::EmptyLabels);
        }

        // Dedup check up front — writing a parquet with repeated label
        // names is legal but useless.
        let mut seen = BTreeMap::new();
        for l in &labels.labels {
            if seen.insert(l.name.clone(), ()).is_some() {
                return Err(ClassifyError::DuplicateLabel(l.name.clone()));
            }
        }

        let texts: Vec<&str> = labels.labels.iter().map(|l| l.description.as_str()).collect();
        let vecs = embedder.embed_batch(&texts)?;
        let mut flat = Vec::with_capacity(vecs.len() * EMBEDDING_DIM);
        for v in vecs {
            flat.extend_from_slice(&v);
        }

        Ok(Self {
            names: labels.labels.iter().map(|l| l.name.clone()).collect(),
            vectors: flat,
            model: embedder.model().to_string(),
        })
    }

    /// Number of labels in the classifier.
    pub fn len(&self) -> usize {
        self.names.len()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// Label name by index. Used by the parquet writer + tests.
    pub fn label(&self, i: usize) -> &str {
        &self.names[i]
    }

    /// Classify every chunk in `index`. For each chunk, keeps at most
    /// `top_k` labels with cosine ≥ `min_score`, sorted descending by
    /// score (ties break lexically by label name for determinism).
    pub fn classify_chunks(
        &self,
        index: &VectorIndex,
        top_k: usize,
        min_score: f32,
    ) -> Vec<ChunkAssignment> {
        let mut out = Vec::with_capacity(index.len());
        for row in 0..index.len() {
            let vec = index.vector(row);
            let mut scored: Vec<(usize, f32)> = (0..self.names.len())
                .filter_map(|li| {
                    let dot = dot(vec, &self.vectors[li * EMBEDDING_DIM..(li + 1) * EMBEDDING_DIM]);
                    (dot >= min_score).then_some((li, dot))
                })
                .collect();
            scored.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| self.names[a.0].cmp(&self.names[b.0]))
            });
            scored.truncate(top_k);

            let r = index.row(row);
            out.push(ChunkAssignment {
                chunk_id: r.chunk_id.clone(),
                source_uri: r.source_uri.clone(),
                labels: scored
                    .into_iter()
                    .map(|(li, s)| (self.names[li].clone(), s))
                    .collect(),
            });
        }
        out
    }

    /// Aggregate chunk-level assignments into one assignment per archive
    /// entry (file). For each (entry, label) pair, averages the per-chunk
    /// scores. Chunks with no `entry` in their `tzip://` URI are skipped
    /// with a warning (shouldn't happen — every `tzip chunk`-emitted URI
    /// carries one).
    ///
    /// Then applies the same `top_k` / `min_score` filter as per chunk,
    /// and picks the top label as `dominant_label`.
    pub fn aggregate_entries(
        &self,
        chunk_assignments: &[ChunkAssignment],
        top_k: usize,
        min_score: f32,
    ) -> Vec<EntryAssignment> {
        // entry -> label_name -> (sum, count)
        let mut by_entry: BTreeMap<String, BTreeMap<String, (f64, usize)>> = BTreeMap::new();
        // entry -> total chunks seen (for averaging labels not present
        // on every chunk: the baseline is 0.0 for those).
        let mut chunk_counts: BTreeMap<String, usize> = BTreeMap::new();

        for ca in chunk_assignments {
            let Ok(uri) = TzipUri::parse(&ca.source_uri) else {
                continue;
            };
            let entry = uri.entry;
            *chunk_counts.entry(entry.clone()).or_default() += 1;
            let labels = by_entry.entry(entry).or_default();
            for (name, score) in &ca.labels {
                let slot = labels.entry(name.clone()).or_insert((0.0, 0));
                slot.0 += *score as f64;
                slot.1 += 1;
            }
        }

        let mut out = Vec::with_capacity(by_entry.len());
        for (entry, label_sums) in by_entry {
            let n_chunks = chunk_counts.get(&entry).copied().unwrap_or(1).max(1);
            let mut scored: Vec<(String, f32)> = label_sums
                .into_iter()
                // Divide by total chunks for this entry so entries with
                // one-off hits don't tie with entries where a label is
                // consistent. `(sum / n_chunks)` means label scores stay
                // comparable to per-chunk scores: a label present on
                // every chunk with cosine 0.7 gives an entry score of 0.7.
                .map(|(name, (sum, _count))| (name, (sum / n_chunks as f64) as f32))
                .filter(|(_, s)| *s >= min_score)
                .collect();
            scored.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });
            scored.truncate(top_k);

            let dominant = scored.first().map(|(n, _)| n.clone()).unwrap_or_default();
            out.push(EntryAssignment {
                entry,
                labels: scored,
                dominant_label: dominant,
            });
        }
        out
    }
}

/// One chunk's classification: up to `top_k` `(label, score)` pairs,
/// sorted descending by score.
#[derive(Debug, Clone, PartialEq)]
pub struct ChunkAssignment {
    pub chunk_id: String,
    pub source_uri: String,
    pub labels: Vec<(String, f32)>,
}

/// One entry's classification: aggregated from the entry's chunks.
#[derive(Debug, Clone, PartialEq)]
pub struct EntryAssignment {
    pub entry: String,
    pub labels: Vec<(String, f32)>,
    /// Convenience field: `labels[0].0` if `labels` is non-empty,
    /// else the empty string. Keeps downstream queries' SQL simpler
    /// than unpacking a list column.
    pub dominant_label: String,
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut s: f32 = 0.0;
    for i in 0..a.len() {
        s += a[i] * b[i];
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embed::MockEmbedder;
    use crate::uri::{ArchiveRef, TzipUri};

    fn uri(entry: &str) -> String {
        TzipUri::new(
            ArchiveRef::Ca {
                sha256_hex: "d".repeat(64),
            },
            entry,
        )
        .to_string()
    }

    fn labels() -> Labels {
        Labels {
            labels: vec![
                Label {
                    name: "alpha".into(),
                    description: "the first greek letter, used for angles".into(),
                },
                Label {
                    name: "beta".into(),
                    description: "the second greek letter, used for beta testing".into(),
                },
            ],
        }
    }

    #[test]
    fn empty_labels_rejected() {
        let emb = MockEmbedder::new();
        let err = Classifier::new(
            &Labels {
                labels: Vec::new(),
            },
            &emb,
        )
        .unwrap_err();
        assert!(matches!(err, ClassifyError::EmptyLabels));
    }

    #[test]
    fn duplicate_label_rejected() {
        let emb = MockEmbedder::new();
        let dup = Labels {
            labels: vec![
                Label {
                    name: "x".into(),
                    description: "first".into(),
                },
                Label {
                    name: "x".into(),
                    description: "second".into(),
                },
            ],
        };
        let err = Classifier::new(&dup, &emb).unwrap_err();
        assert!(matches!(err, ClassifyError::DuplicateLabel(ref n) if n == "x"));
    }

    #[test]
    fn classify_chunks_respects_top_k_and_min_score() {
        // Build a toy VectorIndex by hand — one chunk whose vector
        // matches "alpha"'s description exactly, so `alpha` dominates.
        let emb = MockEmbedder::new();
        let alpha_vec = emb.embed_one("the first greek letter, used for angles").unwrap();
        let other_vec = emb.embed_one("completely unrelated string about databases").unwrap();

        let mut vectors = Vec::new();
        vectors.extend_from_slice(&alpha_vec);
        vectors.extend_from_slice(&other_vec);
        let rows = vec![
            crate::query::vectors::VectorRow {
                chunk_id: "c1".into(),
                source_uri: uri("docs/a.txt"),
            },
            crate::query::vectors::VectorRow {
                chunk_id: "c2".into(),
                source_uri: uri("docs/b.txt"),
            },
        ];
        let idx = VectorIndex::from_parts("mock-blake3-384".into(), None, rows, vectors);

        let clf = Classifier::new(&labels(), &emb).unwrap();
        let assigns = clf.classify_chunks(&idx, 2, 0.0);
        assert_eq!(assigns.len(), 2);
        // c1 should rank alpha first (exact match).
        assert_eq!(assigns[0].chunk_id, "c1");
        assert_eq!(assigns[0].labels[0].0, "alpha");
        // Pinch top_k to 1.
        let tight = clf.classify_chunks(&idx, 1, 0.0);
        assert!(tight.iter().all(|a| a.labels.len() <= 1));
        // min_score of 2.0 drops everything (cosine maxes at 1).
        let gated = clf.classify_chunks(&idx, 10, 2.0);
        assert!(gated.iter().all(|a| a.labels.is_empty()));
    }

    #[test]
    fn aggregate_entries_averages_across_chunks() {
        let emb = MockEmbedder::new();
        let clf = Classifier::new(&labels(), &emb).unwrap();
        let assigns = vec![
            ChunkAssignment {
                chunk_id: "c1".into(),
                source_uri: uri("docs/a.txt"),
                labels: vec![("alpha".into(), 0.8), ("beta".into(), 0.2)],
            },
            ChunkAssignment {
                chunk_id: "c2".into(),
                source_uri: uri("docs/a.txt"),
                labels: vec![("alpha".into(), 0.6), ("beta".into(), 0.4)],
            },
            ChunkAssignment {
                chunk_id: "c3".into(),
                source_uri: uri("docs/b.txt"),
                labels: vec![("beta".into(), 0.9)],
            },
        ];
        let entries = clf.aggregate_entries(&assigns, 10, 0.0);
        assert_eq!(entries.len(), 2);
        // Sorted by entry name, "docs/a.txt" first.
        let a = &entries[0];
        assert_eq!(a.entry, "docs/a.txt");
        // alpha avg: (0.8 + 0.6) / 2 = 0.7; beta avg: (0.2 + 0.4) / 2 = 0.3
        assert_eq!(a.dominant_label, "alpha");
        let (alpha_score, beta_score) = (
            a.labels.iter().find(|(n, _)| n == "alpha").unwrap().1,
            a.labels.iter().find(|(n, _)| n == "beta").unwrap().1,
        );
        assert!((alpha_score - 0.7).abs() < 1e-5);
        assert!((beta_score - 0.3).abs() < 1e-5);
        // docs/b.txt: only one chunk, dominant=beta.
        let b = &entries[1];
        assert_eq!(b.entry, "docs/b.txt");
        assert_eq!(b.dominant_label, "beta");
    }
}
