//! Chunking strategies — text, PDF, code. Stub — populated in slice 3.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChunkFormat {
    Text,
    Pdf,
    Code,
    Auto,
}

#[derive(Debug, Clone)]
pub struct ChunkConfig {
    pub format: ChunkFormat,
    pub chunk_size: usize,
    pub chunk_overlap: usize,
    pub pdf_pages: bool,
}

impl Default for ChunkConfig {
    fn default() -> Self {
        Self {
            format: ChunkFormat::Auto,
            chunk_size: 512,
            chunk_overlap: 64,
            pdf_pages: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkMeta {
    pub format: String,
    pub token_estimate: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Chunk {
    pub id: String,
    pub source: String,
    pub entry: String,
    pub page: Option<u32>,
    pub bytes: Option<[u64; 2]>,
    pub line: Option<[u32; 2]>,
    pub text: String,
    pub meta: ChunkMeta,
}
