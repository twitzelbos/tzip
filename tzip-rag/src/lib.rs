//! tzip-RAG foundation — URI scheme + chunking + provenance.
//!
//! Increment 1 of the RAG roadmap described in
//! `docs/design/tzip-rag-foundation.md`. The crate ships:
//!
//! * [`TzipUri`] — the stable `tzip://<archive-ref>#entry=…&…` citation URI
//!   that every chunk, embedding, and graph edge in later increments
//!   points at.
//! * [chunking strategies](chunk) for text, PDF pages, and (character
//!   based, with a feature-gated tree-sitter hook) source code.
//!
//! The crate is library-only; the CLI surface (`tzip chunk`,
//! `tzip resolve`) lives in `tzip-core` behind its `rag` feature so
//! users get a single `tzip` binary.
//!
//! `tzip-core` depends on `tzip-rag` (behind its `rag` feature), not
//! the reverse: tzip-rag ships pure algorithms (URI parsing, chunking
//! over bytes/strings); the CLI shims in tzip-core marry those with
//! the archive-open / PQC-verify infrastructure that already lives
//! there. This keeps tzip-rag a thin library a third party could pull
//! on its own.

pub mod uri;
pub mod chunk;
pub mod embed;
pub mod schema_version;
pub mod store;
pub mod graphrag;
pub mod query;
pub mod incremental;
pub mod classify;
pub mod cluster;

pub use uri::{ArchiveRef, TzipUri, UriError};
pub use incremental::{diff, ChunkDelta, ChunkId};
pub use chunk::{
    chunk_entry, finalize_chunks, pick_format, Chunk, ChunkConfig, ChunkFormat, ChunkInput,
    ChunkMeta, RawChunk,
};
pub use embed::{ApiEmbedder, Embedder, Embedding, MockEmbedder, EMBEDDING_DIM};
#[cfg(feature = "local-embed")]
pub use embed::LocalEmbedder;
pub use store::{write_vectors_parquet, ParquetWriteError, VectorsParquetMeta};
#[cfg(feature = "lancedb")]
pub use store::{write_vectors_lancedb, LancedbWriteError, LANCEDB_TABLE_NAME};
pub use query::{
    format_jsonl, format_text, rank, GraphContext, GraphIndex, GraphLoadError, QueryResult,
    RankConfig, RetrievalMode, TextFormatOpts, VectorIndex, VectorsLoadError,
};
