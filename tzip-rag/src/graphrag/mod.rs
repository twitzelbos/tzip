//! Bolt-on glue around Microsoft's Python `graphrag` CLI.
//!
//! This module stays in tzip-rag (rather than tzip-core's cmd shim)
//! because the three phases — stage inputs, run subprocess, rewrite
//! outputs — are pure algorithms over files and strings that benefit
//! from being unit-testable without touching tzip-core's archive
//! machinery. The CLI in `tzip-core/src/cmd/rag/graphrag.rs` is a
//! thin shim that drives this module.
//!
//! Three concerns, three submodules:
//!
//! * [`stage`] — write per-chunk `.txt` files + a settings.yaml
//!   tailored for upstream GraphRAG v3.3.x; invoke `graphrag init`
//!   under the hood for the prompt templates (`prompts/*.txt`).
//! * [`run`] — subprocess invocation of `graphrag index`, with
//!   line-oriented stderr streaming and clean exit-status propagation.
//! * [`rewrite`] — read the six emitted parquet files, add a
//!   `source` tzip:// URI column to `text_units`, pass the rest
//!   through, hand back bytes ready for sidecar injection.
//!
//! # Upstream version targeted
//!
//! Developed and tested against **graphrag 3.3.0** (PyPI). Config
//! shape and output layout are stable across the 3.x series:
//! `completion_models:` / `embedding_models:` dicts keyed by model
//! ID, `output_storage.base_dir: "output/"`, one `<name>.parquet`
//! file per final table.

pub mod stage;
pub mod run;
pub mod rewrite;

pub use stage::{stage, StageConfig};
pub use run::{resolve_graphrag_bin, run_index};
pub use rewrite::{
    load_chunks_manifest, read_chunk_ids_from_documents_bytes, rewrite_artifacts, ChunkRef,
    ChunksHeader, RewrittenArtifact,
};

/// Fixed order of final tables we pick up out of `<staging>/output/`.
/// Matches upstream GraphRAG v3.3's standard workflow outputs.
/// `covariates` is intentionally omitted — it's only emitted when
/// `extract_claims.enabled: true`, which costs an extra LLM pass and
/// isn't the default.
pub const GRAPHRAG_ARTIFACT_NAMES: &[&str] = &[
    "documents",
    "text_units",
    "entities",
    "relationships",
    "communities",
    "community_reports",
];
