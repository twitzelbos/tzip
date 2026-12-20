//! PDF chunking.
//!
//! Operates on an already-extracted vector of per-page text strings —
//! the caller (tzip-core's `chunk` subcommand) owns the PDF parsing
//! so tzip-rag doesn't drag in lopdf. When tzip-core is built without
//! the `pdf-metadata` feature, the PDF path shells back to treating
//! the entry bytes as text (character-chunking fallback).
//!
//! Two modes:
//!
//! * **`pdf_pages = true`**: one chunk per page. Byte range reflects
//!   the offset of the page's extracted text within the per-entry
//!   concatenation (see `pages_to_concat_with_offsets`).
//! * **`pdf_pages = false`**: character-chunk the concatenated per-
//!   page text with the standard text config. Each chunk's `page` is
//!   its first-page citation hint (where it starts); `bytes=` remains
//!   authoritative.

use super::text::chunk_text;
use super::RawChunk;

/// Build the per-entry concatenation of page texts (separated by
/// single `\n` between pages) and the inclusive byte range of each
/// page within it. Deterministic by construction.
pub fn pages_to_concat_with_offsets(pages: &[String]) -> (String, Vec<(u64, u64)>) {
    let mut out = String::new();
    let mut ranges = Vec::with_capacity(pages.len());
    for (i, p) in pages.iter().enumerate() {
        let start = out.len() as u64;
        out.push_str(p);
        let end = out.len().saturating_sub(1) as u64;
        ranges.push((start, end));
        if i + 1 != pages.len() {
            out.push('\n');
        }
    }
    (out, ranges)
}

/// One chunk per page.
pub fn chunk_per_page(pages: &[String]) -> Vec<RawChunk> {
    let (_concat, ranges) = pages_to_concat_with_offsets(pages);
    pages
        .iter()
        .zip(ranges.iter())
        .enumerate()
        .filter_map(|(i, (text, (start, end)))| {
            if text.is_empty() {
                None
            } else {
                Some(RawChunk {
                    text: text.clone(),
                    bytes: Some((*start, *end)),
                    page: Some((i + 1) as u32),
                    line: None,
                })
            }
        })
        .collect()
}

/// Character-chunk the concatenation. Page citation hint = the page
/// whose byte range contains each chunk's first byte.
pub fn chunk_concat(pages: &[String], size: usize, overlap: usize) -> Vec<RawChunk> {
    let (concat, ranges) = pages_to_concat_with_offsets(pages);
    let mut out = chunk_text(&concat, size, overlap, 0);
    for c in out.iter_mut() {
        if let Some((start, _)) = c.bytes {
            // Find the page whose range contains `start`.
            for (page_ix, (ps, pe)) in ranges.iter().enumerate() {
                if start >= *ps && start <= *pe {
                    c.page = Some((page_ix + 1) as u32);
                    break;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_offsets_consistent() {
        let pages = vec!["abc".to_string(), "defg".to_string(), "h".to_string()];
        let (concat, ranges) = pages_to_concat_with_offsets(&pages);
        assert_eq!(concat, "abc\ndefg\nh");
        assert_eq!(ranges[0], (0, 2));
        assert_eq!(ranges[1], (4, 7));
        assert_eq!(ranges[2], (9, 9));
    }

    #[test]
    fn per_page_mode_skips_empty_pages() {
        let pages = vec!["first".to_string(), "".to_string(), "third".to_string()];
        let chunks = chunk_per_page(&pages);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].page, Some(1));
        assert_eq!(chunks[1].page, Some(3));
    }

    #[test]
    fn concat_mode_tags_first_page() {
        let pages = vec!["x".repeat(20), "y".repeat(20), "z".repeat(20)];
        let chunks = chunk_concat(&pages, 10, 0);
        assert!(!chunks.is_empty());
        // First chunk is on page 1.
        assert_eq!(chunks[0].page, Some(1));
        // Last chunk is on page 3.
        assert_eq!(chunks.last().unwrap().page, Some(3));
    }

    #[test]
    fn determinism() {
        let pages = vec!["abc".to_string(), "defg".to_string()];
        let a = chunk_per_page(&pages);
        let b = chunk_per_page(&pages);
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(b.iter()) {
            assert_eq!(x.text, y.text);
            assert_eq!(x.bytes, y.bytes);
            assert_eq!(x.page, y.page);
        }
    }
}
