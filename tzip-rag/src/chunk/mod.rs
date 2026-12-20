//! Chunking strategies — text, PDF, code.
//!
//! Each strategy turns one archive entry (bytes + optional metadata)
//! into a stream of [`Chunk`]s. Caller (`tzip-core`'s `chunk` subcmd)
//! glues these to archive iteration + JSONL emission.
//!
//! All chunkers are DETERMINISTIC: given identical input and identical
//! config, they emit byte-identical `Chunk` sequences. Increment 5
//! (incremental re-indexing) relies on this to diff by chunk `id`.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::uri::{ArchiveRef, TzipUri};

pub mod text;
pub mod pdf;
pub mod code;
pub mod dispatch;

pub use dispatch::{chunk_entry, pick_format, ChunkInput};

/// Which chunker a given entry goes through. `Auto` resolves at
/// dispatch time based on entry extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChunkFormat {
    Text,
    Pdf,
    Code,
    Auto,
}

impl ChunkFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            ChunkFormat::Text => "text",
            ChunkFormat::Pdf => "pdf",
            ChunkFormat::Code => "code",
            ChunkFormat::Auto => "auto",
        }
    }
}

/// Knobs that apply across chunkers. Not every chunker honors every
/// knob (PDF-per-page ignores `chunk_size`); documented per module.
#[derive(Debug, Clone)]
pub struct ChunkConfig {
    pub format: ChunkFormat,
    /// Target chunk size in chars. Chunkers may land on nearby line
    /// breaks for readability.
    pub chunk_size: usize,
    /// Overlap in chars between adjacent chunks within one entry.
    pub chunk_overlap: usize,
    /// When true AND format is PDF, emit one chunk per page regardless
    /// of `chunk_size`.
    pub pdf_pages: bool,
    /// When true AND `code-semantic` feature is on, use tree-sitter
    /// for code entries. Off by default; feature-gated; unimplemented
    /// in increment 1.
    #[cfg(feature = "code-semantic")]
    pub code_semantic: bool,
}

impl Default for ChunkConfig {
    fn default() -> Self {
        Self {
            format: ChunkFormat::Auto,
            chunk_size: 512,
            chunk_overlap: 64,
            pdf_pages: false,
            #[cfg(feature = "code-semantic")]
            code_semantic: false,
        }
    }
}

/// Per-chunk sidecar metadata (JSONL `meta` block).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChunkMeta {
    /// Which strategy produced this chunk: "text" | "pdf" | "code".
    pub format: String,
    /// Rough token count. Defaults to a char/4 heuristic; the
    /// `tiktoken` feature can replace it with a real tokenizer.
    pub token_estimate: usize,
}

/// One chunk ready for JSONL emission.
///
/// `id` is the hex SHA-256 of the chunk text — stable across runs,
/// stable across incremental re-indexes, the primary key an external
/// vector/graph store should use.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Chunk {
    pub id: String,
    pub source: String,
    pub entry: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<[u64; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<[u32; 2]>,
    pub text: String,
    pub meta: ChunkMeta,
}

impl Chunk {
    /// Compute the chunk id: hex SHA-256 of the text bytes.
    pub fn compute_id(text: &str) -> String {
        let mut h = Sha256::new();
        h.update(text.as_bytes());
        hex::encode(h.finalize())
    }
}

/// Raw chunk emitted by a strategy before URI + id are attached.
#[derive(Debug, Clone)]
pub struct RawChunk {
    pub text: String,
    pub bytes: Option<(u64, u64)>,
    pub page: Option<u32>,
    pub line: Option<(u32, u32)>,
}

/// Wrap a stream of [`RawChunk`]s with URIs anchored at `archive` + `entry`.
/// Attaches `id` (text SHA-256), `source` (tzip URI), `meta.format`,
/// `meta.token_estimate` (char/4).
pub fn finalize_chunks(
    archive: &ArchiveRef,
    entry: &str,
    format: ChunkFormat,
    raws: impl IntoIterator<Item = RawChunk>,
) -> Vec<Chunk> {
    let fmt = format.as_str().to_string();
    raws.into_iter()
        .map(|r| {
            let id = Chunk::compute_id(&r.text);
            let mut uri = TzipUri::new(archive.clone(), entry);
            if let Some((s, e)) = r.bytes {
                uri = uri.with_bytes(s, e);
            }
            if let Some(p) = r.page {
                uri = uri.with_page(p);
            }
            if let Some((s, e)) = r.line {
                uri = uri.with_line(s, e);
            }
            let token_estimate = (r.text.len() / 4).max(1);
            Chunk {
                id,
                source: uri.to_string(),
                entry: entry.to_string(),
                page: r.page,
                bytes: r.bytes.map(|(s, e)| [s, e]),
                line: r.line.map(|(s, e)| [s, e]),
                text: r.text,
                meta: ChunkMeta {
                    format: fmt.clone(),
                    token_estimate,
                },
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "3a7f1c9d2e4b5a6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c";

    #[test]
    fn finalize_attaches_uri_and_id() {
        let archive = ArchiveRef::Ca { sha256_hex: SHA.to_string() };
        let raws = vec![RawChunk {
            text: "hello".to_string(),
            bytes: Some((0, 4)),
            page: None,
            line: None,
        }];
        let chunks = finalize_chunks(&archive, "a.txt", ChunkFormat::Text, raws);
        assert_eq!(chunks.len(), 1);
        let c = &chunks[0];
        assert_eq!(c.text, "hello");
        assert_eq!(c.entry, "a.txt");
        assert_eq!(c.bytes, Some([0, 4]));
        assert_eq!(c.meta.format, "text");
        // Id is SHA-256 of "hello" — well-known.
        assert_eq!(
            c.id,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert!(c.source.starts_with(&format!("tzip://ca:{SHA}#entry=a.txt")));
    }

    #[test]
    fn id_is_stable() {
        let a = Chunk::compute_id("the quick brown fox");
        let b = Chunk::compute_id("the quick brown fox");
        assert_eq!(a, b);
        let c = Chunk::compute_id("the quick brown fox!");
        assert_ne!(a, c);
    }
}
