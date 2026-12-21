//! Incremental re-indexing primitives — chunk-set diffs.
//!
//! Increment 5 of the RAG roadmap. The diff primitive here is the
//! shared core used by `tzip chunk --incremental`, `tzip embed
//! --incremental`, and `tzip graphrag ingest --incremental`.
//!
//! Diff basis: the chunk `id` (hex SHA-256 of chunk text — see
//! [`Chunk::compute_id`](crate::chunk::Chunk::compute_id)). A chunk
//! whose text is byte-identical across runs gets the same id and is
//! considered unchanged — no re-embedding, no re-graphrag extraction.
//!
//! The sidecars from earlier increments (`.tzip/chunks.v1.jsonl`,
//! `.tzip/vectors.v1.parquet`, `.tzip/graphrag/*.parquet`) remain the
//! authoritative state. `--incremental` reads them to compute the
//! delta; no new state formats are introduced.

use std::collections::HashSet;

use crate::chunk::Chunk;

/// A chunk id — hex SHA-256 string, same shape [`Chunk::id`] carries.
pub type ChunkId = String;

/// Three-way split of a current chunk set against a previous one.
///
/// `added` carries full [`Chunk`]s because downstream (embed / graphrag)
/// needs the text to re-encode. `removed` and `unchanged` carry only
/// ids because the previous sidecars already hold the payload data.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChunkDelta {
    pub added: Vec<Chunk>,
    pub removed: Vec<ChunkId>,
    pub unchanged: Vec<ChunkId>,
}

impl ChunkDelta {
    /// Count triple suitable for a stderr diagnostic line.
    pub fn counts(&self) -> (usize, usize, usize) {
        (self.added.len(), self.removed.len(), self.unchanged.len())
    }

    /// True when no work is needed: no additions, no removals.
    pub fn is_noop(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }
}

/// Diff a current chunk set against a previous one by chunk id.
///
/// Deterministic: ordering independent, output ordering preserves
/// `curr`'s order for `added` and `unchanged` (so downstream sidecars
/// stay in a stable shape) and sorts `removed` for a stable
/// diagnostic.
pub fn diff(prev: &[Chunk], curr: &[Chunk]) -> ChunkDelta {
    let prev_ids: HashSet<&str> = prev.iter().map(|c| c.id.as_str()).collect();
    let curr_ids: HashSet<&str> = curr.iter().map(|c| c.id.as_str()).collect();

    let mut added = Vec::new();
    let mut unchanged = Vec::new();
    for c in curr {
        if prev_ids.contains(c.id.as_str()) {
            unchanged.push(c.id.clone());
        } else {
            added.push(c.clone());
        }
    }

    let mut removed: Vec<ChunkId> = prev
        .iter()
        .filter(|c| !curr_ids.contains(c.id.as_str()))
        .map(|c| c.id.clone())
        .collect();
    removed.sort();

    ChunkDelta { added, removed, unchanged }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::{ChunkMeta, Chunk};

    fn mk(id: &str, text: &str) -> Chunk {
        Chunk {
            id: id.to_string(),
            source: format!("tzip://ca:0000#entry=e&chunk={}", id),
            entry: "e".into(),
            page: None,
            bytes: None,
            line: None,
            text: text.into(),
            meta: ChunkMeta { format: "text".into(), token_estimate: 1 },
        }
    }

    #[test]
    fn noop_identical_sets() {
        let a = vec![mk("1", "a"), mk("2", "b")];
        let b = a.clone();
        let d = diff(&a, &b);
        assert_eq!(d.counts(), (0, 0, 2));
        assert!(d.is_noop());
    }

    #[test]
    fn all_added_from_empty() {
        let prev: Vec<Chunk> = vec![];
        let curr = vec![mk("1", "a"), mk("2", "b")];
        let d = diff(&prev, &curr);
        assert_eq!(d.counts(), (2, 0, 0));
        assert_eq!(d.added.iter().map(|c| &c.id).collect::<Vec<_>>(), vec!["1", "2"]);
    }

    #[test]
    fn all_removed_to_empty() {
        let prev = vec![mk("1", "a"), mk("2", "b")];
        let curr: Vec<Chunk> = vec![];
        let d = diff(&prev, &curr);
        assert_eq!(d.counts(), (0, 2, 0));
        assert_eq!(d.removed, vec!["1".to_string(), "2".to_string()]);
    }

    #[test]
    fn mixed_add_remove_unchanged() {
        let prev = vec![mk("1", "a"), mk("2", "b"), mk("3", "c")];
        let curr = vec![mk("2", "b"), mk("3", "c"), mk("4", "d")];
        let d = diff(&prev, &curr);
        assert_eq!(d.counts(), (1, 1, 2));
        assert_eq!(d.added[0].id, "4");
        assert_eq!(d.removed, vec!["1".to_string()]);
        assert_eq!(d.unchanged, vec!["2".to_string(), "3".to_string()]);
    }

    #[test]
    fn ordering_independence() {
        let prev = vec![mk("1", "a"), mk("2", "b")];
        let curr_order_a = vec![mk("2", "b"), mk("3", "c")];
        let curr_order_b = vec![mk("3", "c"), mk("2", "b")];
        let d_a = diff(&prev, &curr_order_a);
        let d_b = diff(&prev, &curr_order_b);
        // Same add/remove sets regardless of curr ordering.
        assert_eq!(d_a.removed, d_b.removed);
        assert_eq!(d_a.added.iter().map(|c| &c.id).collect::<HashSet<_>>(),
                   d_b.added.iter().map(|c| &c.id).collect::<HashSet<_>>());
    }
}
