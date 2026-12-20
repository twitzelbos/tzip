//! Character-based text chunking with configurable size + overlap.
//!
//! Operates on UTF-8 text. Each chunk carries its byte range in the
//! decompressed entry bytes AND its 1-indexed line range (both
//! inclusive). The byte range is authoritative; the line range is a
//! citation convenience.
//!
//! Deterministic: same bytes + same config → byte-identical chunks.
//! Chunks respect char boundaries (we never split a multi-byte UTF-8
//! sequence); overlap counts in CHARS, not bytes, so a run of CJK
//! characters doesn't produce surprise-big chunks.

use super::RawChunk;

/// Split `text` into overlapping chunks of ~`size` chars with
/// `overlap` chars of rewind between adjacent chunks. Panics on
/// `size == 0` (misconfig; rejected at the CLI layer).
///
/// `start_byte` is the byte offset into the entry where `text` begins
/// — pass 0 when `text` is the full entry.
pub fn chunk_text(text: &str, size: usize, overlap: usize, start_byte: u64) -> Vec<RawChunk> {
    assert!(size > 0, "chunk_text: size must be > 0");
    let overlap = overlap.min(size.saturating_sub(1));

    if text.is_empty() {
        return Vec::new();
    }

    // Collect char boundaries (byte offsets into `text`) so we can
    // slice precisely without panicking on multi-byte sequences.
    let mut char_offsets: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    char_offsets.push(text.len()); // sentinel = end of text in bytes
    let n_chars = char_offsets.len() - 1;

    if n_chars <= size {
        // Single chunk covers the whole thing.
        return vec![make_chunk(text, 0, n_chars, &char_offsets, start_byte)];
    }

    let step = size - overlap;
    let mut out = Vec::new();
    let mut char_start = 0usize;
    loop {
        let char_end = (char_start + size).min(n_chars);
        out.push(make_chunk(text, char_start, char_end, &char_offsets, start_byte));
        if char_end == n_chars {
            break;
        }
        char_start += step;
    }
    out
}

fn make_chunk(
    text: &str,
    char_start: usize,
    char_end: usize,
    char_offsets: &[usize],
    start_byte: u64,
) -> RawChunk {
    let byte_start = char_offsets[char_start];
    let byte_end = char_offsets[char_end];
    let slice = &text[byte_start..byte_end];
    let line_range = line_range_of(text, byte_start, byte_end);
    RawChunk {
        text: slice.to_string(),
        // bytes= is inclusive on both ends.
        bytes: Some((start_byte + byte_start as u64, start_byte + byte_end.saturating_sub(1) as u64)),
        page: None,
        line: Some(line_range),
    }
}

/// Compute 1-indexed inclusive line range for a byte slice of `text`.
/// Works in O(N) over `byte_end` — fine for typical entries (≤10 MB
/// text files). If we ever chunk 100 MB logs, swap to a cumulative
/// line-offset vector built once per `chunk_text` call.
fn line_range_of(text: &str, byte_start: usize, byte_end: usize) -> (u32, u32) {
    let mut line = 1u32;
    let mut start_line: Option<u32> = None;
    for (i, b) in text.as_bytes().iter().enumerate() {
        if start_line.is_none() && i >= byte_start {
            start_line = Some(line);
        }
        if i >= byte_end.saturating_sub(1) {
            break;
        }
        if *b == b'\n' {
            line += 1;
        }
    }
    let start = start_line.unwrap_or(line);
    (start, line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_no_chunks() {
        assert!(chunk_text("", 100, 10, 0).is_empty());
    }

    #[test]
    fn short_input_one_chunk() {
        let out = chunk_text("hello", 100, 10, 0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "hello");
        assert_eq!(out[0].bytes, Some((0, 4)));
    }

    #[test]
    fn splits_with_overlap() {
        // 20 chars, size 10, overlap 3 → step 7.
        // Chunks: [0..10], [7..17], [14..20].
        let text: String = (0..20).map(|i| (b'a' + (i as u8 % 26)) as char).collect();
        let out = chunk_text(&text, 10, 3, 0);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].text.len(), 10);
        assert_eq!(out[1].text.len(), 10);
        assert_eq!(out[2].text.len(), 6);
    }

    #[test]
    fn utf8_safe() {
        // Each kanji is 3 bytes in UTF-8; 10 chars = 30 bytes.
        let text = "日本語テストです。これは例文";
        let out = chunk_text(text, 5, 0, 0);
        for c in &out {
            // Must be valid UTF-8 — if we sliced mid-byte we'd have panicked above.
            assert!(c.text.chars().count() <= 5);
        }
    }

    #[test]
    fn line_range_basic() {
        let text = "line1\nline2\nline3\nline4\n";
        let out = chunk_text(text, 100, 0, 0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].line, Some((1, 4)));
    }

    #[test]
    fn start_byte_offsets_bytes() {
        let out = chunk_text("abc", 10, 0, 1000);
        assert_eq!(out[0].bytes, Some((1000, 1002)));
    }

    #[test]
    fn determinism() {
        let text = "the quick brown fox jumps over the lazy dog".repeat(20);
        let a = chunk_text(&text, 50, 10, 0);
        let b = chunk_text(&text, 50, 10, 0);
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(b.iter()) {
            assert_eq!(x.text, y.text);
            assert_eq!(x.bytes, y.bytes);
            assert_eq!(x.line, y.line);
        }
    }

    #[test]
    fn overlap_clamped_below_size() {
        // overlap == size would mean step 0 → infinite loop. Clamp to size-1.
        let out = chunk_text("abcdefghij", 5, 999, 0);
        assert!(out.len() <= 10);
    }
}
