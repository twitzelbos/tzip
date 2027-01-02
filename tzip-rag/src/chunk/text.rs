//! Recursive character text splitter.
//!
//! Operates on UTF-8 text. Each chunk carries its byte range in the
//! decompressed entry bytes AND its 1-indexed line range (both
//! inclusive). The byte range is authoritative; the line range is a
//! citation convenience.
//!
//! Algorithm — the LangChain `RecursiveCharacterTextSplitter` pattern:
//! try structural separators from coarse to fine (paragraph →
//! line → sentence → clause → word → char) and greedily merge
//! adjacent pieces into chunks of ~`size` chars. The result is that
//! chunk boundaries sit at natural structural breaks whenever the
//! text permits. Only when a single sentence (or word) is bigger
//! than `size` do we fall through to a hard character cut — and
//! that cut lands on a char boundary, never mid-UTF-8-sequence.
//!
//! Prior implementation (pre-2027-01) counted characters and split
//! at arbitrary offsets, slicing through words and sentences. The
//! params hash in `tzip-core/src/cmd/rag/chunk.rs::compute_chunking_params_hash`
//! carries an algorithm tag ("recursive-v1") so upgrading this file
//! invalidates old sidecars on the next `tzip chunk --incremental`.
//!
//! Deterministic: same bytes + same config → byte-identical chunks.
//! Chunks respect char boundaries (we never split a multi-byte UTF-8
//! sequence); overlap counts in CHARS, not bytes.

use super::RawChunk;

/// Separator hierarchy, coarsest first. The empty string is the
/// "no separator found" sentinel that triggers the char-level
/// fallback.
const SEPARATORS: &[&str] = &[
    "\n\n",  // paragraph
    "\n",    // line
    ". ",    // sentence
    "? ",
    "! ",
    "; ",    // clause
    ", ",
    " ",     // word
];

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
    char_offsets.push(text.len());
    let n_chars = char_offsets.len() - 1;

    if n_chars <= size {
        return vec![make_chunk(text, 0, n_chars, &char_offsets, start_byte)];
    }

    // `ranges` is in CHAR indices. Convert to byte ranges at the end.
    let ranges = recursive_split(text, &char_offsets, 0, n_chars, size, overlap, 0);

    ranges
        .into_iter()
        .map(|(cs, ce)| make_chunk(text, cs, ce, &char_offsets, start_byte))
        .collect()
}

/// Recursively split a char-range `[start, end)` into chunks of
/// ~`size` chars, respecting the separator hierarchy starting at
/// `sep_idx`. Returns char-range pairs `(start, end)` — non-
/// overlapping at this level; overlap is applied by `merge_pieces`.
fn recursive_split(
    text: &str,
    char_offsets: &[usize],
    start: usize,
    end: usize,
    size: usize,
    overlap: usize,
    sep_idx: usize,
) -> Vec<(usize, usize)> {
    if end - start <= size {
        return vec![(start, end)];
    }

    // Find the first separator (>= sep_idx) that actually occurs in
    // [start, end). If none match, fall through to char-level.
    for (i, sep) in SEPARATORS.iter().enumerate().skip(sep_idx) {
        let pieces = split_keep_separator(text, char_offsets, start, end, sep);
        if pieces.len() > 1 {
            return merge_pieces(text, char_offsets, pieces, size, overlap, i + 1);
        }
    }

    // Separator-less span bigger than `size` — hard char split with
    // overlap. This is the only code path that can land inside a
    // word, and only when the "word" is longer than `size` chars.
    char_split(start, end, size, overlap)
}

/// Split `text[start..end]` at every occurrence of `sep`, keeping
/// the separator attached to the piece that precedes it. Returns
/// char-ranges `(cs, ce)` in char indices.
fn split_keep_separator(
    text: &str,
    char_offsets: &[usize],
    start: usize,
    end: usize,
    sep: &str,
) -> Vec<(usize, usize)> {
    let byte_start = char_offsets[start];
    let byte_end = char_offsets[end];
    let haystack = &text[byte_start..byte_end];
    let sep_len_chars = sep.chars().count();

    let mut out = Vec::new();
    let mut piece_byte_start = byte_start;
    let mut cursor = byte_start;

    while cursor < byte_end {
        let local_cursor = cursor - byte_start;
        let Some(rel) = haystack[local_cursor..].find(sep) else {
            break;
        };
        let sep_byte_start = cursor + rel;
        let sep_byte_end = sep_byte_start + sep.len();

        // Convert byte offsets back to char indices. `char_offsets`
        // is sorted, so binary search.
        let piece_char_start = byte_to_char(char_offsets, piece_byte_start);
        let sep_end_char = byte_to_char(char_offsets, sep_byte_end);
        out.push((piece_char_start, sep_end_char));

        piece_byte_start = sep_byte_end;
        cursor = sep_byte_end;
        // Avoid an unused-warning on sep_len_chars in release.
        let _ = sep_len_chars;
    }

    // Trailing piece (anything after the last separator).
    if piece_byte_start < byte_end {
        let piece_char_start = byte_to_char(char_offsets, piece_byte_start);
        out.push((piece_char_start, end));
    }

    out
}

fn byte_to_char(char_offsets: &[usize], byte: usize) -> usize {
    match char_offsets.binary_search(&byte) {
        Ok(i) => i,
        Err(i) => i,
    }
}

/// Greedily pack pieces into chunks of ≤ `size` chars. When a single
/// piece exceeds `size`, recurse on it with finer separators.
/// Applies `overlap` by prepending the last `overlap` chars of the
/// previous emitted chunk to the next.
fn merge_pieces(
    text: &str,
    char_offsets: &[usize],
    pieces: Vec<(usize, usize)>,
    size: usize,
    overlap: usize,
    next_sep_idx: usize,
) -> Vec<(usize, usize)> {
    let mut chunks: Vec<(usize, usize)> = Vec::new();
    // Accumulator: None until the first piece joins.
    let mut cur: Option<(usize, usize)> = None;

    let flush = |chunks: &mut Vec<(usize, usize)>, cur: Option<(usize, usize)>| {
        if let Some(r) = cur {
            chunks.push(r);
        }
    };

    for (ps, pe) in pieces {
        let piece_len = pe - ps;

        // A single piece that already exceeds size — flush current,
        // recurse on the piece with finer separators, then continue.
        if piece_len > size {
            flush(&mut chunks, cur.take());
            let sub = recursive_split(text, char_offsets, ps, pe, size, overlap, next_sep_idx);
            chunks.extend(sub);
            continue;
        }

        match cur {
            None => {
                cur = Some((ps, pe));
            }
            Some((cs, ce)) => {
                let would_be = pe - cs;
                if would_be <= size {
                    cur = Some((cs, pe));
                } else {
                    flush(&mut chunks, Some((cs, ce)));
                    // Start next chunk with overlap from the previous
                    // chunk's tail. Overlap range is [ce - overlap, ce)
                    // in char space, clamped to not go below cs.
                    let overlap_start = ce.saturating_sub(overlap).max(cs);
                    cur = Some((overlap_start, pe));
                }
            }
        }
    }
    flush(&mut chunks, cur);
    chunks
}

/// Hard char split of `[start, end)` into size-`size` chunks with
/// `overlap` chars of rewind. Reached only when no separator in the
/// hierarchy appears in the span (a run of `size`+ chars without
/// whitespace — URLs, base64 blobs, minified JSON).
fn char_split(start: usize, end: usize, size: usize, overlap: usize) -> Vec<(usize, usize)> {
    let step = size - overlap;
    let mut out = Vec::new();
    let mut cs = start;
    loop {
        let ce = (cs + size).min(end);
        out.push((cs, ce));
        if ce == end {
            break;
        }
        cs += step;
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
        bytes: Some((start_byte + byte_start as u64, start_byte + byte_end.saturating_sub(1) as u64)),
        page: None,
        line: Some(line_range),
    }
}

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
    fn prefers_sentence_boundaries_over_word_boundaries() {
        // Three sentences; chunk size just under "all three together".
        // Recursive splitter should keep sentences intact rather than
        // cutting at a char offset inside one.
        let text = "First sentence here. Second sentence follows. Third is last.";
        let out = chunk_text(text, 35, 5, 0);
        for c in &out {
            // Each chunk should end at a period or be the last chunk.
            let t = c.text.trim_end();
            let is_last = c.bytes.map(|(_, e)| e as usize + 1 == text.len()).unwrap_or(false);
            assert!(
                t.ends_with('.') || is_last,
                "chunk cut mid-sentence: {:?}", c.text
            );
        }
    }

    #[test]
    fn never_splits_mid_word_when_whitespace_available() {
        // Long text with lots of whitespace; char_size set small
        // enough to force multiple chunks, but never so small that
        // a single word exceeds it.
        let text = "The quick brown fox jumps over the lazy dog. \
                    Sphinx of black quartz judge my vow. \
                    Pack my box with five dozen liquor jugs.";
        let out = chunk_text(text, 40, 5, 0);
        for c in &out {
            // No chunk should end with a partial word — last char is
            // whitespace, punctuation, or the very last char of the
            // source text.
            let last = c.text.chars().last().unwrap();
            let is_last = c.bytes.map(|(_, e)| e as usize + 1 == text.len()).unwrap_or(false);
            assert!(
                last.is_whitespace() || last.is_ascii_punctuation() || is_last,
                "chunk ends mid-word: {:?}", c.text
            );
        }
    }

    #[test]
    fn falls_back_to_char_split_on_single_long_run() {
        // A single "word" with no whitespace, bigger than size. The
        // splitter must still produce chunks of ~size (char fallback).
        let text = "a".repeat(250);
        let out = chunk_text(&text, 100, 0, 0);
        assert!(out.len() >= 3);
        for c in &out {
            assert!(c.text.len() <= 100);
        }
    }

    #[test]
    fn utf8_safe_never_panics() {
        // Kanji + sentence punctuation. Each kanji is 3 bytes.
        let text = "日本語のテスト。これは例文です。さらに続きます。";
        let out = chunk_text(text, 8, 2, 0);
        for c in &out {
            // If we'd sliced mid-byte, the earlier slice operations
            // would have panicked. Here we assert every chunk is
            // valid UTF-8 by round-tripping char counts.
            let n = c.text.chars().count();
            assert!(n > 0 && n <= 8 + 2, "unexpected char count: {}", n);
        }
    }

    #[test]
    fn paragraph_break_is_preferred_over_line_break() {
        // Two paragraphs with internal line breaks. At size that
        // fits exactly one paragraph, the splitter should break on
        // the blank line, not inside a paragraph.
        let text = "para one line a\npara one line b\n\npara two line a\npara two line b";
        let out = chunk_text(text, 40, 5, 0);
        // First chunk should end at the paragraph break.
        assert!(out[0].text.contains("para one"));
        assert!(!out[0].text.contains("para two"));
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
        let text = "the quick brown fox jumps over the lazy dog. ".repeat(20);
        let a = chunk_text(&text, 80, 10, 0);
        let b = chunk_text(&text, 80, 10, 0);
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(b.iter()) {
            assert_eq!(x.text, y.text);
            assert_eq!(x.bytes, y.bytes);
            assert_eq!(x.line, y.line);
        }
    }

    #[test]
    fn overlap_clamped_below_size() {
        let out = chunk_text("abcdefghij", 5, 999, 0);
        assert!(out.len() <= 10);
    }
}
