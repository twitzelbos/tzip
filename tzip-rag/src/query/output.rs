//! JSONL + text output formatters.
//!
//! Filled in by slice 3 of increment 4. Slice 1 lands only the type
//! shells so the query module compiles.

use crate::query::ranker::QueryResult;

/// Options for the human-readable text formatter.
#[derive(Debug, Clone)]
pub struct TextFormatOpts {
    pub color: bool,
    /// Include the chunk text inline (default: just URI + score).
    pub include_text: bool,
    /// Include graph-context (entities, community summaries).
    pub include_graph: bool,
}

impl Default for TextFormatOpts {
    fn default() -> Self {
        Self {
            color: true,
            include_text: false,
            include_graph: true,
        }
    }
}

/// Filled in by slice 3.
pub fn format_jsonl(_results: &[QueryResult]) -> String {
    String::new()
}

/// Filled in by slice 3.
pub fn format_text(_results: &[QueryResult], _opts: &TextFormatOpts) -> String {
    String::new()
}
