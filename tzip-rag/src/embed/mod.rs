//! Embedding backends — `Embedder` trait + concrete implementations.
//!
//! Three backends land this increment:
//!
//! * [`mock::MockEmbedder`] — BLAKE3-seeded deterministic f32 vectors.
//!   No network, no model, no dependency on anything heavy. Every
//!   integration test rides on this; developers can also use it as a
//!   placeholder in offline environments.
//! * [`api::ApiEmbedder`] — OpenAI-compatible HTTP `/embeddings`
//!   endpoint. Works against OpenAI, Together, Ollama, LM Studio,
//!   vLLM, anything speaking the shape. Blocking (`ureq`), rustls.
//! * `local::LocalEmbedder` — candle + BGE-small-en-v1.5. Feature-gated
//!   behind `local-embed` because candle + weights are heavy. Lands
//!   in a later slice of this increment if budget allows; otherwise
//!   a follow-up PR.
//!
//! All three MUST produce 384-dim vectors so later increments can
//! treat the dimension as fixed. If a backend gains a different native
//! dim we'll grow a projection layer; for increment 2 this is a
//! contract, not a design choice.
//!
//! Chunks are embedded in order; the returned [`Embedding`] carries
//! the `tzip://` URI of its source chunk so vector-store rows are
//! self-citing without a separate join.

pub mod mock;
pub mod api;
#[cfg(feature = "local-embed")]
pub mod local;

pub use mock::MockEmbedder;
pub use api::ApiEmbedder;
#[cfg(feature = "local-embed")]
pub use local::LocalEmbedder;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::uri::TzipUri;

/// Every embedder in increment 2 produces 384-dim f32 vectors. The
/// number matches BGE-small-en-v1.5's native dim so the eventual
/// `local-embed` backend doesn't need a projection head.
pub const EMBEDDING_DIM: usize = 384;

/// One embedded chunk — vector plus provenance.
///
/// The `chunk_id` field is the SHA-256 of the source chunk's text (the
/// same `id` that `tzip chunk` emits in its JSONL). `source` is the
/// `tzip://` URI that resolves back to the exact bytes. Together they
/// let a downstream vector store be queried without any join.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Embedding {
    /// SHA-256 of chunk text, hex-encoded. Matches `Chunk::id`.
    pub chunk_id: String,
    /// Citation URI — resolves back to the exact chunk bytes.
    pub source: TzipUri,
    /// 384-dim f32 vector. Length-checked by every embedder.
    pub vector: Vec<f32>,
    /// Which backend produced this. Lets the sidecar describe its
    /// origin without a side channel.
    pub model: String,
}

/// Result type shared across backends.
pub type EmbedResult<T> = Result<T, EmbedError>;

/// Embedding-backend failure modes. Backends own their own transport
/// errors (HTTP, filesystem, …); this enum lifts them into a shape
/// the CLI can print uniformly.
#[derive(Debug, Error)]
pub enum EmbedError {
    /// The backend returned a vector of the wrong length. Bug in the
    /// backend (or a user pointed the API embedder at the wrong model).
    #[error("embedder returned vector of length {got}, expected {EMBEDDING_DIM}")]
    WrongDim { got: usize },

    /// Transport failure (HTTP non-2xx, connection refused, timeout).
    #[error("embedder transport: {0}")]
    Transport(String),

    /// Backend produced the wrong number of vectors for the batch.
    #[error("embedder returned {got} vectors for batch of {expected}")]
    BatchMismatch { got: usize, expected: usize },

    /// Config error — bad endpoint URL, missing API key, unsupported
    /// model name. Caught at construction when possible.
    #[error("embedder config: {0}")]
    Config(String),
}

/// One embedding backend. Blocking (ureq is blocking; mock is pure CPU;
/// local candle inference runs on a worker thread).
///
/// Batching is up to the backend — the trait takes a slice because
/// API backends win from sending many texts per request, while the
/// mock treats every call as `.iter().map(embed_one)`.
pub trait Embedder: Send + Sync {
    /// Human-readable model identifier (e.g. `"mock-blake3-384"` or
    /// `"openai/text-embedding-3-small"`). Stored on every `Embedding`.
    fn model(&self) -> &str;

    /// Embed one batch of chunk texts. Returned vector has the same
    /// length and order as the input slice.
    fn embed_batch(&self, texts: &[&str]) -> EmbedResult<Vec<Vec<f32>>>;

    /// Convenience single-call wrapper.
    fn embed_one(&self, text: &str) -> EmbedResult<Vec<f32>> {
        let mut batch = self.embed_batch(&[text])?;
        Ok(batch.remove(0))
    }
}
