//! Unsupervised clustering over a vectors sidecar.
//!
//! Lloyd k-means on the L2-normalized vectors from
//! `.tzip/vectors.v1.parquet`. Deterministic given a seed: k-means++
//! initialization + stable tie-breaking in assignment. Optional
//! LLM-based auto-labeling of clusters lives in [`llm_label`] and is
//! driven by the CLI layer; the core algorithm here produces numeric
//! cluster ids only.

use std::collections::BTreeMap;

use thiserror::Error;

use crate::embed::EMBEDDING_DIM;
use crate::query::VectorIndex;
use crate::uri::TzipUri;

/// K-means failure modes.
#[derive(Debug, Error)]
pub enum ClusterError {
    #[error("k must be >= 1")]
    KTooSmall,
    #[error("k ({k}) exceeds number of chunks ({n})")]
    KExceedsRows { k: usize, n: usize },
    #[error("vectors sidecar is empty")]
    EmptyIndex,
}

/// One chunk's cluster membership.
#[derive(Debug, Clone, PartialEq)]
pub struct ChunkCluster {
    pub chunk_id: String,
    pub source_uri: String,
    pub cluster_id: u32,
    /// Cosine similarity between this chunk's vector and its cluster
    /// centroid. Higher = better fit.
    pub score: f32,
}

/// One entry's cluster membership: the cluster that most of its
/// chunks landed in, plus the fraction of chunks in that cluster.
#[derive(Debug, Clone, PartialEq)]
pub struct EntryCluster {
    pub entry: String,
    pub cluster_id: u32,
    /// Fraction of this entry's chunks that live in `cluster_id`.
    /// `1.0` means the entry's chunks are all in one cluster.
    pub score: f32,
}

/// One cluster: centroid, size, optional auto-generated title/summary.
#[derive(Debug, Clone, PartialEq)]
pub struct Cluster {
    pub cluster_id: u32,
    pub size: u32,
    /// Centroid (NOT re-normalized after averaging). Useful for
    /// re-ranking or for computing cosine against a new query without
    /// a model call.
    pub centroid: Vec<f32>,
    pub title: Option<String>,
    pub summary: Option<String>,
}

/// K-means++-seeded Lloyd iteration. Returns `(chunk_assignments, clusters)`.
///
/// Cosine semantics: vectors are L2-normalized so distance is
/// `1 - cosine_similarity`. We minimize the sum of `(1 - dot)` across
/// all chunks. Convergence declared when no chunk changes cluster or
/// `max_iters` is hit, whichever first.
// Index-based loops here are intentional: we're iterating over parallel
// buffers (assignments, centroids, min_d2, index.vector(i)) where the
// shared index `i` ties them together. The iterator form would require
// zip'ing three or four streams and reads worse than the direct form.
#[allow(clippy::needless_range_loop)]
pub fn kmeans(
    index: &VectorIndex,
    k: usize,
    max_iters: usize,
    seed: u64,
) -> Result<(Vec<ChunkCluster>, Vec<Cluster>), ClusterError> {
    if k == 0 {
        return Err(ClusterError::KTooSmall);
    }
    if index.is_empty() {
        return Err(ClusterError::EmptyIndex);
    }
    if k > index.len() {
        return Err(ClusterError::KExceedsRows {
            k,
            n: index.len(),
        });
    }

    let n = index.len();

    // K-means++: pick first centroid uniformly, subsequent by d^2
    // weighting. Deterministic given the seed.
    let mut rng = SplitMix64::new(seed);
    let mut centroid_rows: Vec<usize> = Vec::with_capacity(k);
    centroid_rows.push((rng.next_u64() as usize) % n);
    let mut min_d2: Vec<f32> = (0..n)
        .map(|i| 1.0 - dot(index.vector(i), index.vector(centroid_rows[0])))
        .map(|d| d * d)
        .collect();
    for _ in 1..k {
        // Weighted pick proportional to d^2. Use float in [0, sum).
        let sum: f32 = min_d2.iter().sum();
        let pick = if sum > 0.0 {
            let target = (rng.next_f32() * sum).min(sum - f32::EPSILON);
            let mut acc = 0.0f32;
            let mut idx = n - 1;
            for (i, d) in min_d2.iter().enumerate() {
                acc += *d;
                if acc >= target {
                    idx = i;
                    break;
                }
            }
            idx
        } else {
            // All distances zero (duplicate vectors). Pick any row not
            // yet taken.
            (0..n).find(|i| !centroid_rows.contains(i)).unwrap_or(0)
        };
        centroid_rows.push(pick);
        // Update min_d2 with distances to the newly-added centroid.
        for i in 0..n {
            let d = 1.0 - dot(index.vector(i), index.vector(pick));
            let d2 = d * d;
            if d2 < min_d2[i] {
                min_d2[i] = d2;
            }
        }
    }

    // Materialize centroids as f32 slabs.
    let mut centroids: Vec<Vec<f32>> = centroid_rows
        .iter()
        .map(|&r| index.vector(r).to_vec())
        .collect();

    let mut assignments: Vec<u32> = vec![0; n];
    for iter in 0..max_iters {
        let mut changed = 0usize;
        for i in 0..n {
            let vec = index.vector(i);
            let mut best = 0u32;
            let mut best_dot = f32::NEG_INFINITY;
            for (ci, c) in centroids.iter().enumerate() {
                let d = dot(vec, c);
                if d > best_dot {
                    best_dot = d;
                    best = ci as u32;
                }
            }
            if assignments[i] != best {
                changed += 1;
                assignments[i] = best;
            }
        }

        // Recompute centroids: mean of assigned vectors.
        let mut sums: Vec<Vec<f32>> = vec![vec![0.0; EMBEDDING_DIM]; k];
        let mut counts: Vec<u32> = vec![0; k];
        for i in 0..n {
            let ci = assignments[i] as usize;
            let v = index.vector(i);
            let s = &mut sums[ci];
            for j in 0..EMBEDDING_DIM {
                s[j] += v[j];
            }
            counts[ci] += 1;
        }
        for ci in 0..k {
            if counts[ci] == 0 {
                // Empty cluster: re-seed from the worst-fit chunk in
                // the largest cluster. Prevents empty-cluster collapse
                // when a bad init puts a centroid in a sparse region.
                let worst = (0..n)
                    .max_by(|a, b| {
                        let da = 1.0 - dot(index.vector(*a), &centroids[assignments[*a] as usize]);
                        let db = 1.0 - dot(index.vector(*b), &centroids[assignments[*b] as usize]);
                        da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .unwrap_or(0);
                centroids[ci] = index.vector(worst).to_vec();
                continue;
            }
            let inv = 1.0 / counts[ci] as f32;
            for j in 0..EMBEDDING_DIM {
                sums[ci][j] *= inv;
            }
            centroids[ci] = std::mem::take(&mut sums[ci]);
        }
        let _ = iter;
        if changed == 0 {
            break;
        }
    }

    // Materialize chunk-level output.
    let mut chunk_clusters = Vec::with_capacity(n);
    for i in 0..n {
        let cid = assignments[i];
        let r = index.row(i);
        let score = dot(index.vector(i), &centroids[cid as usize]);
        chunk_clusters.push(ChunkCluster {
            chunk_id: r.chunk_id.clone(),
            source_uri: r.source_uri.clone(),
            cluster_id: cid,
            score,
        });
    }

    let mut clusters = Vec::with_capacity(k);
    let mut sizes = vec![0u32; k];
    for cc in &chunk_clusters {
        sizes[cc.cluster_id as usize] += 1;
    }
    for ci in 0..k {
        clusters.push(Cluster {
            cluster_id: ci as u32,
            size: sizes[ci],
            centroid: centroids[ci].clone(),
            title: None,
            summary: None,
        });
    }

    Ok((chunk_clusters, clusters))
}

/// Aggregate per-chunk cluster assignments into one `EntryCluster`
/// per archive entry: pick the cluster the majority of the entry's
/// chunks fall into, with ties broken by lowest cluster id.
pub fn aggregate_entries(chunk_clusters: &[ChunkCluster]) -> Vec<EntryCluster> {
    // entry -> cluster_id -> count
    let mut by_entry: BTreeMap<String, BTreeMap<u32, u32>> = BTreeMap::new();
    for cc in chunk_clusters {
        let Ok(uri) = TzipUri::parse(&cc.source_uri) else {
            continue;
        };
        *by_entry
            .entry(uri.entry)
            .or_default()
            .entry(cc.cluster_id)
            .or_default() += 1;
    }
    let mut out = Vec::with_capacity(by_entry.len());
    for (entry, counts) in by_entry {
        let total: u32 = counts.values().sum();
        let (winner_id, winner_count) = counts
            .iter()
            .max_by(|(ai, ac), (bi, bc)| ac.cmp(bc).then_with(|| bi.cmp(ai)))
            .map(|(i, c)| (*i, *c))
            .unwrap_or((0, 0));
        let score = if total == 0 {
            0.0
        } else {
            winner_count as f32 / total as f32
        };
        out.push(EntryCluster {
            entry,
            cluster_id: winner_id,
            score,
        });
    }
    out
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut s = 0.0f32;
    for i in 0..a.len() {
        s += a[i] * b[i];
    }
    s
}

/// SplitMix64 — a tiny deterministic PRNG. 64-bit state, fast, no
/// external deps. Not cryptographic; perfect for seeded k-means++.
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }
    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    }
    fn next_f32(&mut self) -> f32 {
        // 24-bit mantissa — plenty for weighted picks.
        let bits = (self.next_u64() >> 40) as u32;
        bits as f32 / (1u32 << 24) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embed::{Embedder, MockEmbedder};
    use crate::query::vectors::VectorRow;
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

    fn index_from(texts: &[(&str, &str, &str)]) -> VectorIndex {
        let emb = MockEmbedder::new();
        let mut vectors = Vec::new();
        let mut rows = Vec::new();
        for (cid, entry, text) in texts {
            let v = emb.embed_one(text).unwrap();
            vectors.extend_from_slice(&v);
            rows.push(VectorRow {
                chunk_id: cid.to_string(),
                source_uri: uri(entry),
            });
        }
        VectorIndex::from_parts("mock-blake3-384".into(), None, rows, vectors)
    }

    #[test]
    fn k_zero_rejected() {
        let idx = index_from(&[("a", "e", "x")]);
        assert!(matches!(
            kmeans(&idx, 0, 10, 1),
            Err(ClusterError::KTooSmall)
        ));
    }

    #[test]
    fn k_larger_than_n_rejected() {
        let idx = index_from(&[("a", "e", "x")]);
        assert!(matches!(
            kmeans(&idx, 5, 10, 1),
            Err(ClusterError::KExceedsRows { k: 5, n: 1 })
        ));
    }

    #[test]
    fn deterministic_under_same_seed() {
        let idx = index_from(&[
            ("c1", "a", "alpha beta"),
            ("c2", "a", "gamma delta"),
            ("c3", "b", "epsilon zeta"),
            ("c4", "b", "eta theta"),
        ]);
        let (a, _) = kmeans(&idx, 2, 20, 42).unwrap();
        let (b, _) = kmeans(&idx, 2, 20, 42).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn covers_all_chunks_and_sizes_sum() {
        let idx = index_from(&[
            ("c1", "a", "one"),
            ("c2", "a", "two"),
            ("c3", "b", "three"),
            ("c4", "b", "four"),
            ("c5", "c", "five"),
        ]);
        let (chunks, clusters) = kmeans(&idx, 3, 20, 7).unwrap();
        assert_eq!(chunks.len(), 5);
        let total: u32 = clusters.iter().map(|c| c.size).sum();
        assert_eq!(total as usize, chunks.len());
    }

    #[test]
    fn aggregate_entries_picks_majority() {
        let chunks = vec![
            ChunkCluster {
                chunk_id: "c1".into(),
                source_uri: uri("a"),
                cluster_id: 0,
                score: 0.9,
            },
            ChunkCluster {
                chunk_id: "c2".into(),
                source_uri: uri("a"),
                cluster_id: 0,
                score: 0.8,
            },
            ChunkCluster {
                chunk_id: "c3".into(),
                source_uri: uri("a"),
                cluster_id: 1,
                score: 0.7,
            },
            ChunkCluster {
                chunk_id: "c4".into(),
                source_uri: uri("b"),
                cluster_id: 1,
                score: 0.6,
            },
        ];
        let entries = aggregate_entries(&chunks);
        assert_eq!(entries.len(), 2);
        let a = entries.iter().find(|e| e.entry == "a").unwrap();
        assert_eq!(a.cluster_id, 0);
        assert!((a.score - 2.0 / 3.0).abs() < 1e-5);
        let b = entries.iter().find(|e| e.entry == "b").unwrap();
        assert_eq!(b.cluster_id, 1);
        assert_eq!(b.score, 1.0);
    }
}
