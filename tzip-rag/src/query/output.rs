//! JSONL + text output formatters for query results.
//!
//! Two formats, both deterministic (sort-stable input from the ranker
//! means no hidden ordering here):
//!
//! * `format_jsonl` — one `QueryResult` per line, serde-serialized. The
//!   machine-readable default for pipelines and tests.
//! * `format_text` — human-readable, optional ANSI color, optional
//!   inline chunk text, optional graph context.
//!
//! ANSI color codes are emitted inline (no `colored` crate dep). When
//! `TextFormatOpts::color` is `false` (e.g. piping to a file), the
//! same text is produced with no escape codes at all.

use crate::query::ranker::{HitProvenance, QueryResult};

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

/// Serialize results as newline-delimited JSON. One object per line,
/// terminated by `\n`. Empty input → empty string.
pub fn format_jsonl(results: &[QueryResult]) -> String {
    let mut out = String::new();
    for r in results {
        // `QueryResult` is serde(Serialize); serialization is
        // infallible for these types.
        let line = serde_json::to_string(r).expect("QueryResult always serializes");
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// Render results as a human-readable report.
///
/// Layout (per hit):
///
/// ```text
/// #1  [hybrid]  score=0.843
///     tzip://ca:deadbeef#entry=notes.md&chunk=3
///     chunk: 7f3a…b12c
///     entities: Alice, Bob
///     community reports:
///       [r1] Social gathering — A quick note on Alice and Bob.
/// ```
///
/// With `color=false` every ANSI escape is dropped so the output is
/// pipe-safe.
pub fn format_text(results: &[QueryResult], opts: &TextFormatOpts) -> String {
    let mut out = String::new();
    if results.is_empty() {
        out.push_str(&dim("(no results)\n", opts.color));
        return out;
    }
    for (i, r) in results.iter().enumerate() {
        out.push_str(&bold(&format!("#{}", i + 1), opts.color));
        out.push_str("  ");
        out.push_str(&provenance_tag(r.provenance, opts.color));
        out.push_str("  ");
        out.push_str(&dim("score=", opts.color));
        out.push_str(&format!("{:.3}\n", r.score));

        out.push_str("    ");
        out.push_str(&cyan(&r.source, opts.color));
        out.push('\n');

        if !r.chunk_id.is_empty() {
            out.push_str("    ");
            out.push_str(&dim("chunk: ", opts.color));
            out.push_str(&short_sha(&r.chunk_id));
            out.push('\n');
        }

        if opts.include_graph {
            if let Some(ctx) = &r.graph_context {
                if !ctx.entities.is_empty() {
                    out.push_str("    ");
                    out.push_str(&dim("entities: ", opts.color));
                    out.push_str(&ctx.entities.join(", "));
                    out.push('\n');
                }
                if !ctx.community_reports.is_empty() {
                    out.push_str("    ");
                    out.push_str(&dim("community reports:\n", opts.color));
                    for rep in &ctx.community_reports {
                        out.push_str("      [");
                        out.push_str(&rep.id);
                        out.push_str("] ");
                        out.push_str(&bold(&rep.title, opts.color));
                        if !rep.summary.is_empty() {
                            out.push_str(" — ");
                            out.push_str(&rep.summary);
                        }
                        out.push('\n');
                    }
                }
            }
        }
        out.push('\n');
    }
    out
}

fn provenance_tag(p: HitProvenance, color: bool) -> String {
    let (label, code) = match p {
        HitProvenance::Vector => ("[vector]", "34"), // blue
        HitProvenance::Graph => ("[graph]", "33"),   // yellow
        HitProvenance::Hybrid => ("[hybrid]", "32"), // green
    };
    if color {
        format!("\x1b[{code}m{label}\x1b[0m")
    } else {
        label.to_string()
    }
}

fn bold(s: &str, color: bool) -> String {
    if color {
        format!("\x1b[1m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}

fn dim(s: &str, color: bool) -> String {
    if color {
        format!("\x1b[2m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}

fn cyan(s: &str, color: bool) -> String {
    if color {
        format!("\x1b[36m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}

/// Collapse a SHA-256 hex to `abcd…1234` for terminal display. Full
/// chunk_id is still in the JSONL output; this only cosmetically
/// shortens the human-readable view.
fn short_sha(s: &str) -> String {
    if s.len() <= 12 {
        s.to_string()
    } else {
        format!("{}…{}", &s[..4], &s[s.len() - 4..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::ranker::{CommunityReportRef, GraphContext};

    fn mk_hit(chunk: &str, src: &str, score: f32, prov: HitProvenance) -> QueryResult {
        QueryResult {
            chunk_id: chunk.to_string(),
            source: src.to_string(),
            score,
            provenance: prov,
            graph_context: None,
        }
    }

    #[test]
    fn jsonl_round_trips_through_serde() {
        let results = vec![
            mk_hit("aaa", "tzip://ca:x#entry=a", 0.9, HitProvenance::Vector),
            mk_hit("bbb", "tzip://ca:x#entry=b", 0.5, HitProvenance::Graph),
        ];
        let s = format_jsonl(&results);
        let lines: Vec<&str> = s.trim_end().split('\n').collect();
        assert_eq!(lines.len(), 2);
        for line in lines {
            let parsed: QueryResult = serde_json::from_str(line).unwrap();
            assert!(parsed.chunk_id == "aaa" || parsed.chunk_id == "bbb");
        }
    }

    #[test]
    fn jsonl_empty_is_empty() {
        assert_eq!(format_jsonl(&[]), "");
    }

    #[test]
    fn jsonl_omits_graph_context_when_absent() {
        let s = format_jsonl(&[mk_hit("x", "s", 1.0, HitProvenance::Vector)]);
        assert!(!s.contains("graph_context"), "serialized: {s}");
    }

    #[test]
    fn text_no_color_has_no_escapes() {
        let hit = mk_hit(
            "7f3a1b2c0000000000000000000000000000000000000000000000000000b12c",
            "tzip://ca:deadbeef#entry=notes.md",
            0.842,
            HitProvenance::Hybrid,
        );
        let opts = TextFormatOpts { color: false, include_text: false, include_graph: true };
        let out = format_text(&[hit], &opts);
        assert!(!out.contains('\x1b'), "had ANSI escape: {out:?}");
        assert!(out.contains("[hybrid]"));
        assert!(out.contains("score=0.842"));
        assert!(out.contains("tzip://ca:deadbeef#entry=notes.md"));
        assert!(out.contains("chunk: 7f3a…b12c"));
    }

    #[test]
    fn text_color_adds_escapes() {
        let hit = mk_hit("x", "tzip://ca:x#entry=y", 1.0, HitProvenance::Vector);
        let opts = TextFormatOpts { color: true, include_text: false, include_graph: true };
        let out = format_text(&[hit], &opts);
        assert!(out.contains('\x1b'));
    }

    #[test]
    fn text_renders_graph_context() {
        let hit = QueryResult {
            chunk_id: "aaa".to_string(),
            source: "tzip://ca:x#entry=y".to_string(),
            score: 0.5,
            provenance: HitProvenance::Hybrid,
            graph_context: Some(GraphContext {
                entities: vec!["Alice".into(), "Bob".into()],
                community_reports: vec![CommunityReportRef {
                    id: "r1".into(),
                    title: "Social gathering".into(),
                    summary: "Quick note.".into(),
                }],
            }),
        };
        let opts = TextFormatOpts { color: false, include_text: false, include_graph: true };
        let out = format_text(&[hit], &opts);
        assert!(out.contains("entities: Alice, Bob"));
        assert!(out.contains("[r1] Social gathering — Quick note."));
    }

    #[test]
    fn text_suppresses_graph_when_disabled() {
        let hit = QueryResult {
            chunk_id: "aaa".to_string(),
            source: "s".to_string(),
            score: 1.0,
            provenance: HitProvenance::Hybrid,
            graph_context: Some(GraphContext {
                entities: vec!["Alice".into()],
                community_reports: vec![],
            }),
        };
        let opts = TextFormatOpts { color: false, include_text: false, include_graph: false };
        let out = format_text(&[hit], &opts);
        assert!(!out.contains("entities:"));
    }

    #[test]
    fn text_empty_input_renders_placeholder() {
        let opts = TextFormatOpts { color: false, ..Default::default() };
        let out = format_text(&[], &opts);
        assert!(out.contains("(no results)"));
    }
}
