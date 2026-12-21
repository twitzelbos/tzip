//! Hybrid retrieval over a tzip archive's RAG sidecars.
//!
//! Three retrieval modes, all read-only (never mutates the archive):
//!
//! * `Vector` — pure ANN over `.tzip/vectors.v1.parquet`. Brute-force
//!   cosine scan in memory; corpora under ~1M chunks fit comfortably.
//!   See [`vectors`].
//! * `Graph` — fuzzy entity match against `.tzip/graphrag/*.parquet`
//!   with depth-1 ego-net expansion and community-report excerpts.
//!   See [`graph`].
//! * `Hybrid` (default) — vector candidates seed a graph expansion;
//!   results are unioned, deduped by chunk_id, boosted for graph hits.
//!   Composed via [`ranker`].
//!
//! Output formatting (`jsonl` or `text`) lives in [`output`]. The CLI
//! shim in `tzip-core/src/cmd/rag/query.rs` wires the three together
//! with the query embedder plus signature verification.
//!
//! # Determinism
//!
//! Same archive + same args → byte-identical output. Vectors are read
//! in on-disk row order; ties in cosine score break lexically by
//! chunk_id. No wall-clock timestamps leak into results.

pub mod graph;
pub mod output;
pub mod ranker;
pub mod vectors;

pub use graph::{GraphIndex, GraphLoadError};
pub use output::{format_jsonl, format_text, TextFormatOpts};
pub use ranker::{rank, GraphContext, QueryResult, RankConfig, RetrievalMode};
pub use vectors::{VectorHit, VectorIndex, VectorsLoadError};
