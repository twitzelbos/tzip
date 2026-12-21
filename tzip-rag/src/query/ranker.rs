//! Rank + dedup vector hits with optional graph expansion.
//!
//! Filled in by slice 2 of increment 4. Slice 1 lands only the type
//! shells so the query module compiles.

use serde::{Deserialize, Serialize};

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
    /// graph ego-net. Only applied in `Hybrid` mode.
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

/// Rank API — filled in by slice 2. Placeholder here for the module
/// shell.
pub fn rank(_config: &RankConfig) -> Vec<QueryResult> {
    Vec::new()
}
