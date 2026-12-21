//! Rank + dedup vector hits with optional graph expansion.
//!
//! Three retrieval modes:
//!
//! * `Vector` — brute-force cosine scan only; returns top-k by score.
//! * `Graph` — entity substring match seeds a BFS ego-net; every text
//!   unit backing those entities becomes a hit, scored uniformly at
//!   `graph_boost` (the graph has no intrinsic relevance score).
//! * `Hybrid` — union of (a) vector hits and (b) graph-expanded URIs.
//!   A vector hit whose URI is also surfaced by the graph gets its
//!   score incremented by `graph_boost` and its provenance flipped
//!   to `Hybrid`. Graph-only URIs enter at `graph_boost`.
//!
//! All results are sorted by score descending with a lexical chunk_id
//! tie-break (falling back to `source` when chunk_id is empty) so that
//! identical corpora produce byte-identical output across runs.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::query::graph::GraphIndex;
use crate::query::vectors::VectorIndex;

/// Which retrieval modes the CLI exposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RetrievalMode {
    Vector,
    Graph,
    Hybrid,
}

/// How a result relates to the query. `Vector` = ANN hit; `Graph` =
/// matched via entity/graph expansion; `Hybrid` = both paths found it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HitProvenance {
    Vector,
    Graph,
    Hybrid,
}

/// Knobs for the ranker.
#[derive(Debug, Clone)]
pub struct RankConfig {
    pub mode: RetrievalMode,
    pub top_k: usize,
    pub min_score: f32,
    /// Score added to vector hits whose chunk also appears in the
    /// graph ego-net. Also the baseline score for pure graph hits.
    pub graph_boost: f32,
    /// Depth for ego-net expansion. 1 = direct neighbors only.
    pub ego_depth: u32,
}

impl Default for RankConfig {
    fn default() -> Self {
        Self {
            mode: RetrievalMode::Hybrid,
            top_k: 10,
            min_score: 0.0,
            graph_boost: 0.3,
            ego_depth: 1,
        }
    }
}

/// Short graph-side context attached to a hit when the ranker expanded
/// through the knowledge graph.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GraphContext {
    /// Entity titles backing this hit (deduped, sorted).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entities: Vec<String>,
    /// Community report titles / summaries touching those entities.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub community_reports: Vec<CommunityReportRef>,
}

/// Terse pointer to a community report in the sidecar.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommunityReportRef {
    pub id: String,
    pub title: String,
    pub summary: String,
}

/// One ranked hit returned by the ranker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryResult {
    pub chunk_id: String,
    pub source: String,
    pub score: f32,
    pub provenance: HitProvenance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph_context: Option<GraphContext>,
}

/// Rank hits for a query. `query_vector` must be L2-normalized and sized
/// to `EMBEDDING_DIM`. `query_text` drives the graph side's substring
/// title match; pass the raw user query. `graph` is optional — when
/// absent (no graphrag sidecar in the archive), modes that need the
/// graph silently fall back to vector-only behavior.
pub fn rank(
    config: &RankConfig,
    vectors: &VectorIndex,
    graph: Option<&GraphIndex>,
    query_text: &str,
    query_vector: &[f32],
) -> Vec<QueryResult> {
    // ── Step 1: vector hits ─────────────────────────────────────────
    //
    // Pull more than top_k when we'll be blending with graph hits so
    // that boosted mid-rank vector hits can still bubble into the top-k.
    let vector_pool = match config.mode {
        RetrievalMode::Graph => 0,
        RetrievalMode::Vector => config.top_k,
        RetrievalMode::Hybrid => config.top_k.saturating_mul(4).max(config.top_k),
    };
    let vector_hits = if vector_pool == 0 {
        Vec::new()
    } else {
        vectors.scan_cosine(query_vector, vector_pool, config.min_score)
    };

    // ── Step 2: graph expansion ────────────────────────────────────
    let graph_ctx = match (config.mode, graph) {
        (RetrievalMode::Vector, _) | (_, None) => GraphExpansion::default(),
        (RetrievalMode::Graph | RetrievalMode::Hybrid, Some(g)) => {
            GraphExpansion::compute(g, query_text, config.ego_depth)
        }
    };

    // ── Step 3: vector-side hits (with boost where the graph agrees) ─
    let mut results: Vec<QueryResult> = Vec::new();
    let mut seen_uris: HashSet<String> = HashSet::new();

    for hit in &vector_hits {
        let row = vectors.row(hit.row);
        let in_graph = graph_ctx.contains_uri(&row.source_uri);
        let (score, provenance) = match (config.mode, in_graph) {
            (RetrievalMode::Hybrid, true) => (hit.score + config.graph_boost, HitProvenance::Hybrid),
            _ => (hit.score, HitProvenance::Vector),
        };
        let gctx = if in_graph {
            Some(graph_ctx.context_for_uri(&row.source_uri, graph))
        } else {
            None
        };
        results.push(QueryResult {
            chunk_id: row.chunk_id.clone(),
            source: row.source_uri.clone(),
            score,
            provenance,
            graph_context: gctx,
        });
        seen_uris.insert(row.source_uri.clone());
    }

    // ── Step 4: pure-graph hits (URIs not matched by any vector hit) ─
    if matches!(config.mode, RetrievalMode::Graph | RetrievalMode::Hybrid) {
        let row_by_uri = vectors.row_by_source_uri();
        for uri in graph_ctx.pure_graph_uris(&seen_uris) {
            let chunk_id = row_by_uri
                .get(uri.as_str())
                .map(|&i| vectors.row(i).chunk_id.clone())
                .unwrap_or_default();
            results.push(QueryResult {
                chunk_id,
                source: uri.clone(),
                score: config.graph_boost,
                provenance: HitProvenance::Graph,
                graph_context: Some(graph_ctx.context_for_uri(uri, graph)),
            });
        }
    }

    // ── Step 5: sort + truncate ─────────────────────────────────────
    results.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.chunk_id.cmp(&b.chunk_id))
            .then_with(|| a.source.cmp(&b.source))
    });
    results.truncate(config.top_k);
    results
}

/// Internal: cached graph-side computation shared across all hits.
#[derive(Default)]
struct GraphExpansion {
    /// Source URIs surfaced by the entity → text_unit → URI join.
    uris: HashSet<String>,
    /// All entity IDs in the ego-net (seeds + neighbors).
    entity_ids: Vec<String>,
    /// URI → entity IDs that back that URI (lexical-sorted, deduped).
    uri_to_entities: HashMap<String, Vec<String>>,
}

impl GraphExpansion {
    /// Membership check for a single URI (vector hit → graph-boost).
    fn contains_uri(&self, uri: &str) -> bool {
        self.uris.contains(uri)
    }

    /// URIs the graph surfaced that AREN'T in `exclude`. Lexical sort
    /// for determinism. Keeps the ranker from touching the field
    /// directly; the iteration + sort live next to the data.
    fn pure_graph_uris<'a>(
        &'a self,
        exclude: &HashSet<String>,
    ) -> Vec<&'a String> {
        let mut v: Vec<&String> = self
            .uris
            .iter()
            .filter(|u| !exclude.contains(*u))
            .collect();
        v.sort();
        v
    }

    fn compute(g: &GraphIndex, query_text: &str, depth: u32) -> Self {
        let seeds = g.entities_matching(query_text);
        let ego = g.ego_net(&seeds, depth);
        let uris: HashSet<String> = g.chunks_for_entities(&ego).into_iter().collect();

        let mut uri_to_entities: HashMap<String, Vec<String>> = HashMap::new();
        for eid in &ego {
            for tu in g.text_units_for_entity(eid) {
                if let Some(uri) = g.uri_for_text_unit(tu) {
                    uri_to_entities
                        .entry(uri.to_string())
                        .or_default()
                        .push(eid.clone());
                }
            }
        }
        for v in uri_to_entities.values_mut() {
            v.sort();
            v.dedup();
        }

        Self {
            uris,
            entity_ids: ego,
            uri_to_entities,
        }
    }

    /// Build the per-hit `GraphContext` for a given source URI: pull
    /// the entity *titles* (not IDs) that back it + any community
    /// reports touching those entities.
    fn context_for_uri(&self, uri: &str, graph: Option<&GraphIndex>) -> GraphContext {
        let Some(g) = graph else {
            return GraphContext::default();
        };
        let ent_ids = self
            .uri_to_entities
            .get(uri)
            .cloned()
            .unwrap_or_default();
        let mut titles: Vec<String> = ent_ids
            .iter()
            .filter_map(|id| g.entity_title(id).map(|t| t.to_string()))
            .collect();
        titles.sort();
        titles.dedup();

        let reports: Vec<CommunityReportRef> = g
            .reports_for_entities(&ent_ids)
            .into_iter()
            .map(|r| CommunityReportRef {
                id: r.id,
                title: r.title,
                summary: r.summary,
            })
            .collect();

        let _ = &self.entity_ids;
        GraphContext {
            entities: titles,
            community_reports: reports,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embed::{Embedder, Embedding, MockEmbedder};
    use crate::query::graph::{CommunityReport, EntityNode};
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

    fn mk_index(embs: &[Embedding]) -> VectorIndex {
        let meta = VectorsParquetMeta {
            archive_sha256: "deadbeef".into(),
            produced_at: "2026-12-20T00:00:00Z".into(),
            model: MockEmbedder::MODEL_NAME.to_string(),
        };
        let mut buf = Vec::new();
        write_vectors_parquet(&mut buf, embs, &meta).unwrap();
        VectorIndex::load_bytes(buf).unwrap()
    }

    /// Build a small graph index programmatically. Each embedding's URI
    /// is the source string the graph side uses for its join.
    fn mk_graph_for(entities: &[(&str, &str, &[&str])], uris: &[(&str, &str)]) -> GraphIndex {
        let mut g = GraphIndex::default();
        // uris: (text_unit_id, uri)
        for (tu, uri) in uris {
            g.text_unit_to_chunk
                .insert(tu.to_string(), uri.to_string());
            g.text_unit_to_source
                .insert(tu.to_string(), uri.to_string());
        }
        // entities: (id, title, text_unit_ids)
        for (id, title, tus) in entities {
            let tus_vec: Vec<String> = tus.iter().map(|s| s.to_string()).collect();
            g.entities.insert(
                id.to_string(),
                EntityNode {
                    id: id.to_string(),
                    title: title.to_string(),
                    description: None,
                    text_unit_ids: tus_vec.clone(),
                },
            );
            g.title_index
                .entry(title.to_lowercase())
                .or_default()
                .push(id.to_string());
            g.entity_text_units.insert(id.to_string(), tus_vec);
        }
        g
    }

    #[test]
    fn vector_mode_returns_vector_hits_only() {
        let embs = vec![
            mk_embedding("aaa", "alpha"),
            mk_embedding("bbb", "beta"),
        ];
        let vi = mk_index(&embs);
        let gi = mk_graph_for(&[("e1", "alpha", &["tu1"])], &[("tu1", &embs[0].source.to_string())]);
        let e = MockEmbedder::new();
        let q = e.embed_one("alpha").unwrap();
        let cfg = RankConfig {
            mode: RetrievalMode::Vector,
            ..Default::default()
        };
        let results = rank(&cfg, &vi, Some(&gi), "alpha", &q);
        assert_eq!(results.len(), 2);
        for r in &results {
            assert_eq!(r.provenance, HitProvenance::Vector);
            assert!(r.graph_context.is_none());
        }
    }

    #[test]
    fn hybrid_mode_boosts_graph_matching_hits() {
        // alpha self-matches (score ~1.0), beta is a mid-score hit.
        // Graph has an entity "Something" backed by tu→beta's URI.
        // Query "something" surfaces beta via the graph → score boost
        // should push beta ahead of other non-graph vector hits at
        // equal score.
        let embs = vec![
            mk_embedding("aaa", "alpha"),
            mk_embedding("bbb", "beta"),
            mk_embedding("ccc", "gamma"),
        ];
        let vi = mk_index(&embs);
        let gi = mk_graph_for(
            &[("e1", "something", &["tu1"])],
            &[("tu1", &embs[1].source.to_string())],
        );
        let e = MockEmbedder::new();
        // Query embedding doesn't match any text closely; vector scores
        // will be low/orthogonal — the boost is what sorts beta to top.
        let q = e.embed_one("something").unwrap();
        let cfg = RankConfig {
            mode: RetrievalMode::Hybrid,
            top_k: 3,
            min_score: -1.0,
            graph_boost: 10.0, // outsized to make the test unambiguous
            ego_depth: 1,
        };
        let results = rank(&cfg, &vi, Some(&gi), "something", &q);
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].chunk_id, "bbb");
        assert_eq!(results[0].provenance, HitProvenance::Hybrid);
        let gctx = results[0].graph_context.as_ref().unwrap();
        assert_eq!(gctx.entities, vec!["something".to_string()]);
    }

    #[test]
    fn graph_mode_returns_only_graph_hits() {
        let embs = vec![
            mk_embedding("aaa", "alpha"),
            mk_embedding("bbb", "beta"),
        ];
        let vi = mk_index(&embs);
        let gi = mk_graph_for(
            &[("e1", "something", &["tu1"])],
            &[("tu1", &embs[1].source.to_string())],
        );
        let e = MockEmbedder::new();
        let q = e.embed_one("alpha").unwrap();
        let cfg = RankConfig {
            mode: RetrievalMode::Graph,
            ..Default::default()
        };
        let results = rank(&cfg, &vi, Some(&gi), "something", &q);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].provenance, HitProvenance::Graph);
        assert_eq!(results[0].chunk_id, "bbb");
        assert!((results[0].score - cfg.graph_boost).abs() < 1e-6);
    }

    #[test]
    fn hybrid_dedups_by_uri() {
        // The graph-matching URI is also the top vector hit → one
        // merged entry with Hybrid provenance, not two rows.
        let embs = vec![mk_embedding("aaa", "alpha"), mk_embedding("bbb", "beta")];
        let vi = mk_index(&embs);
        let gi = mk_graph_for(
            &[("e1", "alpha", &["tu1"])],
            &[("tu1", &embs[0].source.to_string())],
        );
        let e = MockEmbedder::new();
        let q = e.embed_one("alpha").unwrap();
        let cfg = RankConfig {
            mode: RetrievalMode::Hybrid,
            top_k: 10,
            min_score: -1.0,
            ..Default::default()
        };
        let results = rank(&cfg, &vi, Some(&gi), "alpha", &q);
        let aaa_count = results.iter().filter(|r| r.chunk_id == "aaa").count();
        assert_eq!(aaa_count, 1, "aaa should appear exactly once");
        let aaa = results.iter().find(|r| r.chunk_id == "aaa").unwrap();
        assert_eq!(aaa.provenance, HitProvenance::Hybrid);
    }

    #[test]
    fn rank_is_deterministic_with_tied_scores() {
        // No graph; all vector scores identical (same text → same vec).
        let embs = vec![
            mk_embedding("zzz", "same"),
            mk_embedding("aaa", "same"),
            mk_embedding("mmm", "same"),
        ];
        let vi = mk_index(&embs);
        let e = MockEmbedder::new();
        let q = e.embed_one("same").unwrap();
        let cfg = RankConfig {
            mode: RetrievalMode::Vector,
            top_k: 3,
            min_score: -1.0,
            ..Default::default()
        };
        let r1 = rank(&cfg, &vi, None, "same", &q);
        let r2 = rank(&cfg, &vi, None, "same", &q);
        assert_eq!(r1.len(), 3);
        let ids: Vec<&str> = r1.iter().map(|r| r.chunk_id.as_str()).collect();
        assert_eq!(ids, vec!["aaa", "mmm", "zzz"]);
        // Two runs → byte-identical chunk_id ordering.
        assert_eq!(
            ids,
            r2.iter().map(|r| r.chunk_id.as_str()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn hybrid_falls_back_to_vector_without_graph() {
        let embs = vec![mk_embedding("aaa", "alpha")];
        let vi = mk_index(&embs);
        let e = MockEmbedder::new();
        let q = e.embed_one("alpha").unwrap();
        let cfg = RankConfig {
            mode: RetrievalMode::Hybrid,
            ..Default::default()
        };
        let results = rank(&cfg, &vi, None, "alpha", &q);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].provenance, HitProvenance::Vector);
    }

    #[test]
    fn reports_flow_into_graph_context() {
        // Entity + community report should surface in graph_context.
        let embs = vec![mk_embedding("bbb", "beta")];
        let vi = mk_index(&embs);
        let mut gi = mk_graph_for(
            &[("e1", "something", &["tu1"])],
            &[("tu1", &embs[0].source.to_string())],
        );
        gi.reports.insert(
            "r1".into(),
            CommunityReport {
                id: "r1".into(),
                title: "T".into(),
                summary: "S".into(),
                entities: vec!["e1".into()],
            },
        );
        gi.reports_by_entity
            .insert("e1".into(), vec!["r1".into()]);
        let e = MockEmbedder::new();
        let q = e.embed_one("something").unwrap();
        let cfg = RankConfig {
            mode: RetrievalMode::Hybrid,
            top_k: 1,
            min_score: -1.0,
            ..Default::default()
        };
        let results = rank(&cfg, &vi, Some(&gi), "something", &q);
        let gctx = results[0].graph_context.as_ref().unwrap();
        assert_eq!(gctx.community_reports.len(), 1);
        assert_eq!(gctx.community_reports[0].id, "r1");
    }
}
