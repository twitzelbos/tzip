//! Source code chunking.
//!
//! Default path: character-based (same mechanics as text, same bytes
//! / line ranges). The `--code-semantic` CLI flag + `code-semantic`
//! cargo feature will route to a tree-sitter backend in a later
//! increment; today that path is `todo!()` so builds don't silently
//! enable it and ship bad chunks.

use super::text::chunk_text;
use super::RawChunk;

pub fn chunk_character(text: &str, size: usize, overlap: usize) -> Vec<RawChunk> {
    chunk_text(text, size, overlap, 0)
}

#[cfg(feature = "code-semantic")]
pub fn chunk_semantic(_text: &str, _lang: &str) -> Vec<RawChunk> {
    todo!("tree-sitter code-semantic chunking lands in a later increment")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn character_path_delegates_to_text() {
        let out = chunk_character("fn main() {}\nfn other() {}\n", 100, 0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].line, Some((1, 2)));
    }
}
