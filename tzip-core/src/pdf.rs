//! #181 — reversible PDF-stream recompression.
//!
//! PDF stores many of its internal objects as DEFLATE-filtered
//! streams. preflate-rs can split a DEFLATE stream into
//! `(plaintext, corrections)` where the corrections blob is small
//! enough to stash alongside a recompressed-with-zstd plaintext.
//! On read we feed `(plaintext, corrections)` back through preflate
//! and get the ORIGINAL DEFLATE bytes byte-for-byte, so the PDF
//! that lands on disk after extraction is bit-identical to the one
//! that went in.
//!
//! This module is the thin preflate wrapper + byte-roundtrip
//! contract that the next phase's ZIP encoder / decoder will hook
//! into. Enabled only with `--features pdf-preflate` because
//! preflate-rs transitively pulls in the LGPL `cabac` crate, which
//! would otherwise taint the default BSD-3 build.
//!
//! ## Roadmap
//!
//! - **This PR**: `preflate_decompose` + `preflate_reconstruct` +
//!   byte-roundtrip unit tests. No ZIP integration yet.
//! - **Follow-up**: PDF-stream finder (walk objects, detect
//!   `/Filter /FlateDecode`, extract stream bodies).
//! - **Follow-up**: ZIP encoder path that rewrites a .pdf entry's
//!   body with recompressed streams + a tzip-native extra field
//!   carrying the per-stream corrections.
//! - **Follow-up**: ZIP decoder path that reverses the operation.
//! - **Follow-up**: integration test over a real PDF corpus,
//!   SHA-256 equality assertion per extracted file.

#![cfg(feature = "pdf-preflate")]

use anyhow::{Context, Result};

/// Decompose a DEFLATE stream into `(plaintext, corrections)`.
///
/// - `plaintext`: the uncompressed body of the stream. Smaller
///   than `compressed` when the stream was well-compressed (the
///   point) but bigger when the compressor chose poorly. Caller
///   recompresses with a stronger algorithm (zstd/lzma) before
///   storing.
/// - `corrections`: preflate's diff blob that captures the
///   DEFLATE parameters the stream used (block layout, Huffman
///   table choices, backreference distances). Needed to
///   byte-reconstruct the original on read.
///
/// Typical corrections size on a well-formed PDF stream is a
/// few hundred bytes to a few KB — easily small enough to stash
/// in a per-entry sidecar.
pub fn preflate_decompose(compressed: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let (chunk, plain) = preflate_rs::preflate_whole_deflate_stream(
        compressed,
        &preflate_rs::PreflateConfig::default(),
    )
    .map_err(|e| anyhow::anyhow!("preflate_whole_deflate_stream failed: {:?}", e))
    .context("decompose DEFLATE stream via preflate")?;
    Ok((plain.text().to_vec(), chunk.corrections))
}

/// Reconstruct the ORIGINAL DEFLATE stream from
/// `(plaintext, corrections)`. Byte-identical to the input of
/// `preflate_decompose` — any mismatch is a bug.
pub fn preflate_reconstruct(plaintext: &[u8], corrections: &[u8]) -> Result<Vec<u8>> {
    preflate_rs::recreate_whole_deflate_stream(plaintext, corrections)
        .map_err(|e| anyhow::anyhow!("recreate_whole_deflate_stream failed: {:?}", e))
        .context("reconstruct DEFLATE stream via preflate")
}

/// Byte range of a FlateDecode-filtered stream body inside a PDF.
/// `offset` points to the first byte of the stream data (the byte
/// AFTER the `stream\n` or `stream\r\n` keyword). `len` is the body
/// length in bytes; the `endstream` keyword sits at
/// `offset + len + <trailing whitespace>`.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct DeflateStream {
    pub offset: usize,
    pub len: usize,
}

/// Walk a PDF and return the byte range of every FlateDecode
/// stream body.
///
/// Strategy: scan forward for the `stream` keyword. For each hit,
/// look BACKWARDS for the opening `<<` of the containing dict and
/// check whether it carries `/Filter /FlateDecode`. If so, find the
/// matching `endstream` and record the body range in between.
///
/// Known limits (phase 2a MVP):
///
/// - **Chained filters** (`/Filter [/FlateDecode /ASCIIHexDecode]`)
///   are skipped — we only recompress streams whose sole filter is
///   FlateDecode. Chained cases would need a FilterPipeline walker.
/// - **Encrypted PDFs**: stream bodies are encrypted, not raw
///   DEFLATE. Any preflate attempt would fail; we conservatively
///   skip streams in a PDF containing `/Encrypt` at the trailer.
/// - **Length from an indirect reference**: we don't resolve
///   `/Length X Y R`. Instead we delimit by scanning forward for
///   `endstream`, which handles both direct and indirect `/Length`
///   at the cost of a theoretical false positive if the DEFLATE
///   body happens to contain the exact 10-byte sequence
///   `\nendstream`. On random DEFLATE output that's ~2^-80; we
///   accept it for phase 2a. A production parser would prefer
///   indirect-reference resolution.
pub fn find_deflate_streams(pdf: &[u8]) -> Vec<DeflateStream> {
    // Conservative: refuse encrypted PDFs outright. Encrypted
    // stream bodies aren't raw DEFLATE; preflate would fail or —
    // worse — silently succeed and corrupt on roundtrip.
    if contains_outside_streams(pdf, b"/Encrypt") {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(stream_rel) = find_subslice(&pdf[cursor..], b"stream") {
        let stream_kw_at = cursor + stream_rel;
        // The keyword must be preceded by whitespace or '>>' (end
        // of dict). Otherwise this is a false match in another
        // token (e.g., the word `endstream` itself).
        if !is_stream_keyword_boundary(pdf, stream_kw_at) {
            cursor = stream_kw_at + 1;
            continue;
        }
        // Body starts right after the stream keyword's trailing
        // newline. PDF 7.3.8.1 allows `\n`, `\r\n`, but NOT `\r`
        // alone, as the terminator.
        let after_kw = stream_kw_at + b"stream".len();
        let body_start = match pdf.get(after_kw..after_kw + 2) {
            Some(b"\r\n") => after_kw + 2,
            Some(b) if b.first() == Some(&b'\n') => after_kw + 1,
            _ => {
                cursor = stream_kw_at + 1;
                continue;
            }
        };

        // Find the matching endstream. Scan for `endstream` with a
        // leading whitespace boundary.
        let end_kw = match find_endstream(&pdf[body_start..]) {
            Some(rel) => body_start + rel,
            None => break, // malformed PDF, don't scan past this point
        };

        // Walk back from `endstream` past PDF's allowed trailing
        // whitespace (`\n`, `\r`, `\r\n`).
        let body_end = trim_trailing_eol(pdf, body_start, end_kw);
        let len = body_end - body_start;

        // Look backwards from the stream keyword for the opening
        // `<<` that heads this stream's dict. The dict ends with
        // `>>` which sits just before `stream`. If we can't find it
        // we skip this stream.
        if let Some(dict) = enclosing_dict(pdf, stream_kw_at) {
            if dict_is_lone_flate_decode(dict) {
                out.push(DeflateStream {
                    offset: body_start,
                    len,
                });
            }
        }
        cursor = end_kw + b"endstream".len();
    }
    out
}

/// Zstd compression level used for the tzip-native preflated-PDF
/// blob. Level 10 picks a thoughtful middle: better ratio than
/// default (3) on text-heavy PDF plaintext bodies, well under
/// level-22's cost. Encoders can override at the Options level if
/// the project grows a knob.
const PREFLATE_BLOB_ZSTD_LEVEL: i32 = 10;

const BLOB_MAGIC: &[u8; 4] = b"TPDF";
const BLOB_VERSION: u16 = 1;

/// Encode a PDF into the tzip-native preflate blob (zstd-wrapped).
/// `Ok(None)` when the PDF carries no FlateDecode streams the
/// encoder can handle — caller should fall back to regular
/// compression.
///
/// The on-disk format (pre-zstd):
///
/// ```text
/// Magic:       4 bytes  "TPDF"
/// Version:     2 bytes  u16 LE (currently 1)
/// N streams:   4 bytes  u32 LE
/// For each stream:
///   splice_offset:  8 bytes u64 LE — offset in splice_out_pdf
///   plaintext_len:  4 bytes u32 LE — bytes starting at splice_offset
///   corr_len:       4 bytes u32 LE
///   corrections:    corr_len bytes
/// Trailer:
///   splice_out_pdf — the input PDF with each FlateDecode stream body
///                    replaced by its preflate plaintext (variable len).
/// ```
///
/// The result is zstd-compressed before being stored in the entry
/// body because the splice-out PDF is HIGHLY compressible (it's
/// text + plaintext DEFLATE inflations).
pub fn encode_preflated_pdf(pdf: &[u8]) -> Result<Option<Vec<u8>>> {
    let streams = find_deflate_streams(pdf);
    if streams.is_empty() {
        return Ok(None);
    }

    // Decompose every stream. If any fails, bail out whole (the
    // caller falls back to a regular store/deflate entry).
    let mut plaintexts: Vec<Vec<u8>> = Vec::with_capacity(streams.len());
    let mut corrections: Vec<Vec<u8>> = Vec::with_capacity(streams.len());
    for s in &streams {
        let body = &pdf[s.offset..s.offset + s.len];
        match preflate_decompose(body) {
            Ok((p, c)) => {
                plaintexts.push(p);
                corrections.push(c);
            }
            // preflate couldn't model this stream (unusual
            // compressor settings, truncated, …). Fall back.
            Err(_) => return Ok(None),
        }
    }

    // Splice in the plaintexts.
    let splice_out = splice_streams(pdf, &streams, &plaintexts)?;

    // Compute each stream's offset in the splice_out PDF.
    let mut cursor_shift: i64 = 0;
    let splice_offsets: Vec<u64> = streams
        .iter()
        .zip(plaintexts.iter())
        .map(|(s, p)| {
            let out_off = (s.offset as i64 + cursor_shift) as u64;
            cursor_shift += p.len() as i64 - s.len as i64;
            out_off
        })
        .collect();

    // Build the pre-zstd blob.
    let mut blob: Vec<u8> = Vec::new();
    blob.extend_from_slice(BLOB_MAGIC);
    blob.extend_from_slice(&BLOB_VERSION.to_le_bytes());
    blob.extend_from_slice(&(streams.len() as u32).to_le_bytes());
    for (i, _s) in streams.iter().enumerate() {
        blob.extend_from_slice(&splice_offsets[i].to_le_bytes());
        blob.extend_from_slice(&(plaintexts[i].len() as u32).to_le_bytes());
        blob.extend_from_slice(&(corrections[i].len() as u32).to_le_bytes());
        blob.extend_from_slice(&corrections[i]);
    }
    blob.extend_from_slice(&splice_out);

    // Compress with zstd.
    let compressed = zstd::stream::encode_all(&blob[..], PREFLATE_BLOB_ZSTD_LEVEL)
        .context("zstd-compress preflated PDF blob")?;
    Ok(Some(compressed))
}

/// Reverse `encode_preflated_pdf`. Returns the ORIGINAL PDF bytes
/// — byte-identical, or it's a bug. Any blob parse failure is a
/// hard error (readers that can't decode a tzip-native method
/// payload shouldn't silently paper over the issue).
pub fn decode_preflated_pdf(zstd_blob: &[u8]) -> Result<Vec<u8>> {
    let blob = zstd::stream::decode_all(zstd_blob)
        .context("zstd-decompress preflated PDF blob")?;
    let mut cursor = 0usize;
    anyhow::ensure!(
        blob.len() >= 10 && &blob[..4] == BLOB_MAGIC,
        "preflated-PDF blob: bad magic (want TPDF)"
    );
    cursor += 4;
    let version = u16::from_le_bytes([blob[cursor], blob[cursor + 1]]);
    anyhow::ensure!(
        version == BLOB_VERSION,
        "preflated-PDF blob: unsupported version {version}"
    );
    cursor += 2;
    let n_streams = u32::from_le_bytes([
        blob[cursor],
        blob[cursor + 1],
        blob[cursor + 2],
        blob[cursor + 3],
    ]) as usize;
    cursor += 4;

    let mut streams: Vec<(u64, u32, u32, Vec<u8>)> = Vec::with_capacity(n_streams);
    for i in 0..n_streams {
        anyhow::ensure!(
            cursor + 16 <= blob.len(),
            "preflated-PDF blob: truncated header for stream {i}"
        );
        let splice_off = u64::from_le_bytes([
            blob[cursor], blob[cursor + 1], blob[cursor + 2], blob[cursor + 3],
            blob[cursor + 4], blob[cursor + 5], blob[cursor + 6], blob[cursor + 7],
        ]);
        cursor += 8;
        let plaintext_len = u32::from_le_bytes([
            blob[cursor], blob[cursor + 1], blob[cursor + 2], blob[cursor + 3],
        ]);
        cursor += 4;
        let corr_len = u32::from_le_bytes([
            blob[cursor], blob[cursor + 1], blob[cursor + 2], blob[cursor + 3],
        ]);
        cursor += 4;
        anyhow::ensure!(
            cursor + corr_len as usize <= blob.len(),
            "preflated-PDF blob: truncated corrections for stream {i}"
        );
        let corrections = blob[cursor..cursor + corr_len as usize].to_vec();
        cursor += corr_len as usize;
        streams.push((splice_off, plaintext_len, corr_len, corrections));
    }

    let splice_out = &blob[cursor..];

    // Reconstruct each DEFLATE stream from its preflate plaintext
    // + corrections, then splice back into the splice_out PDF (at
    // the splice_out offsets). Because splice_streams takes the
    // ranges inside the splice_out, we hand it offsets rooted in
    // splice_out — not the original PDF.
    let mut reconstructed: Vec<Vec<u8>> = Vec::with_capacity(streams.len());
    let mut splice_ranges: Vec<DeflateStream> = Vec::with_capacity(streams.len());
    for (splice_off, plain_len, _corr_len, corr) in &streams {
        let start = *splice_off as usize;
        let end = start + *plain_len as usize;
        anyhow::ensure!(
            end <= splice_out.len(),
            "preflated-PDF blob: stream plaintext past splice_out end"
        );
        let plaintext = &splice_out[start..end];
        let deflate = preflate_reconstruct(plaintext, corr)?;
        reconstructed.push(deflate);
        splice_ranges.push(DeflateStream {
            offset: start,
            len: *plain_len as usize,
        });
    }

    splice_streams(splice_out, &splice_ranges, &reconstructed)
}

/// Replace each `(src[streams[i].offset..][..streams[i].len])` with
/// `replacements[i]`. Returns the resulting byte vec. Replacement
/// lengths can differ from source lengths.
///
/// Used both ways in the preflate pipeline:
///
/// - **encode**: `replacements` = preflate plaintexts, so the
///   returned vec is smaller and more compressible than the
///   original PDF.
/// - **decode**: `replacements` = preflate-reconstructed DEFLATE
///   streams, byte-identical to the originals — so the vec this
///   returns IS byte-identical to the original PDF.
pub fn splice_streams(
    src: &[u8],
    streams: &[DeflateStream],
    replacements: &[Vec<u8>],
) -> Result<Vec<u8>> {
    anyhow::ensure!(
        streams.len() == replacements.len(),
        "splice_streams: streams len {} != replacements len {}",
        streams.len(),
        replacements.len(),
    );
    // Verify that streams are sorted by offset and non-overlapping;
    // our splicer below walks them in order.
    for i in 1..streams.len() {
        anyhow::ensure!(
            streams[i].offset >= streams[i - 1].offset + streams[i - 1].len,
            "splice_streams: streams must be sorted and non-overlapping; \
             [{}].offset={} but [{}].end={}",
            i,
            streams[i].offset,
            i - 1,
            streams[i - 1].offset + streams[i - 1].len,
        );
    }
    let mut out: Vec<u8> = Vec::with_capacity(src.len());
    let mut cursor = 0usize;
    for (s, r) in streams.iter().zip(replacements.iter()) {
        anyhow::ensure!(
            s.offset + s.len <= src.len(),
            "splice_streams: stream offset={} len={} runs past src.len()={}",
            s.offset,
            s.len,
            src.len(),
        );
        out.extend_from_slice(&src[cursor..s.offset]);
        out.extend_from_slice(r);
        cursor = s.offset + s.len;
    }
    out.extend_from_slice(&src[cursor..]);
    Ok(out)
}

// ── helpers ────────────────────────────────────────────────────────────────

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// True if `pos` is at the start of a PDF `stream` keyword — i.e.,
/// preceded by whitespace or `>>`. Guards against the suffix of
/// `endstream` being mistaken for `stream`.
fn is_stream_keyword_boundary(pdf: &[u8], pos: usize) -> bool {
    if pos < 2 {
        return true; // start of file, trust it
    }
    // Reject `endstream` tails — `pos-1..pos` would be `ds` in
    // that case.
    if &pdf[pos.saturating_sub(3)..pos] == b"end" {
        return false;
    }
    let prev = pdf[pos - 1];
    matches!(prev, b' ' | b'\n' | b'\r' | b'\t' | b'>')
}

fn find_endstream(hay: &[u8]) -> Option<usize> {
    let needle = b"endstream";
    let mut i = 0;
    while let Some(rel) = find_subslice(&hay[i..], needle) {
        let at = i + rel;
        // Must be preceded by whitespace (phase 2a: accept the
        // first candidate). For raw DEFLATE this heuristic is
        // reliable enough; see module-level note on collision
        // probability.
        if at == 0 || matches!(hay[at - 1], b' ' | b'\n' | b'\r' | b'\t') {
            return Some(at);
        }
        i = at + 1;
    }
    None
}

/// Walk backwards from `end_kw` past up to one EOL marker
/// (`\r\n`, `\n`, or `\r`) to get the exclusive body end.
fn trim_trailing_eol(pdf: &[u8], body_start: usize, end_kw: usize) -> usize {
    if end_kw <= body_start {
        return body_start;
    }
    let mut e = end_kw;
    if e > body_start && pdf[e - 1] == b'\n' {
        e -= 1;
        if e > body_start && pdf[e - 1] == b'\r' {
            e -= 1;
        }
    } else if e > body_start && pdf[e - 1] == b'\r' {
        e -= 1;
    }
    e
}

/// Return the bytes of the enclosing `<< ... >>` dict just before
/// `stream_kw_at`. Walks backwards for `>>`, then matches the
/// nearest `<<` with simple nesting support.
fn enclosing_dict(pdf: &[u8], stream_kw_at: usize) -> Option<&[u8]> {
    // Walk backwards for `>>`.
    let before = &pdf[..stream_kw_at];
    let close = rfind_subslice(before, b">>")?;
    // Match the opening `<<` with depth tracking.
    let search = &before[..close];
    let mut depth = 1isize;
    let mut i = search.len();
    while i >= 2 {
        if &search[i - 2..i] == b">>" {
            depth += 1;
            i -= 2;
        } else if &search[i - 2..i] == b"<<" {
            depth -= 1;
            if depth == 0 {
                return Some(&pdf[i..close + 2]);
            }
            i -= 2;
        } else {
            i -= 1;
        }
    }
    None
}

fn rfind_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    (0..=hay.len() - needle.len())
        .rev()
        .find(|&i| &hay[i..i + needle.len()] == needle)
}

/// True iff the dict declares `/Filter /FlateDecode` AND no other
/// filter is chained. Catches both `/Filter /FlateDecode` and the
/// explicit single-element array `/Filter [/FlateDecode]`.
fn dict_is_lone_flate_decode(dict: &[u8]) -> bool {
    let filter = match find_subslice(dict, b"/Filter") {
        Some(p) => &dict[p + b"/Filter".len()..],
        None => return false,
    };
    // Skip whitespace / newlines after /Filter.
    let filter = trim_leading_ws(filter);
    // Chained filter case: `[ /FlateDecode /SomeOther ]` — refuse.
    // Single-element array `[/FlateDecode]` is acceptable.
    if filter.first() == Some(&b'[') {
        // Walk to `]` and inspect.
        let close = match find_subslice(filter, b"]") {
            Some(p) => p,
            None => return false,
        };
        let inner = trim_leading_ws(&filter[1..close]);
        // Must be exactly `/FlateDecode` with only trailing
        // whitespace before `]`. Any other filter following is a
        // chained-filter case we skip.
        if !inner.starts_with(b"/FlateDecode") {
            return false;
        }
        let after = &inner[b"/FlateDecode".len()..];
        return after.iter().all(|b| matches!(b, b' ' | b'\n' | b'\r' | b'\t'));
    }
    // Bare: `/FlateDecode`.
    filter.starts_with(b"/FlateDecode")
        && !filter.starts_with(b"/FlateDecodeParms")
}

fn trim_leading_ws(s: &[u8]) -> &[u8] {
    let mut i = 0;
    while i < s.len() && matches!(s[i], b' ' | b'\n' | b'\r' | b'\t') {
        i += 1;
    }
    &s[i..]
}

/// True if the needle appears outside any `stream ... endstream`
/// body. Used for the `/Encrypt`-in-trailer check so an occurrence
/// of `/Encrypt` in a compressed stream body doesn't trigger a
/// false positive.
fn contains_outside_streams(pdf: &[u8], needle: &[u8]) -> bool {
    let mut cursor = 0;
    while let Some(start_rel) = find_subslice(&pdf[cursor..], b"stream\n") {
        let start = cursor + start_rel;
        // Check `pdf[cursor..start]` (dict space) for the needle.
        if find_subslice(&pdf[cursor..start], needle).is_some() {
            return true;
        }
        // Skip past endstream.
        let after = start + b"stream\n".len();
        match find_subslice(&pdf[after..], b"endstream") {
            Some(e) => cursor = after + e + b"endstream".len(),
            None => return false,
        }
    }
    find_subslice(&pdf[cursor..], needle).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::DeflateEncoder, Compression};
    use std::io::Write;

    fn make_deflate(body: &[u8], level: Compression) -> Vec<u8> {
        let mut enc = DeflateEncoder::new(Vec::new(), level);
        enc.write_all(body).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn roundtrip_small_text() {
        // A tiny deterministic payload — the kind of object a PDF
        // stream carries (/Length Nxxx /Filter /FlateDecode).
        let payload = b"Hello preflate! \
                        This is the kind of small object stream \
                        you find inside a PDF's /Contents or /Metadata."
            .repeat(10);
        let compressed = make_deflate(&payload, Compression::default());
        let (plain, corrections) = preflate_decompose(&compressed).unwrap();
        assert_eq!(plain, payload, "plaintext must equal the original body");
        assert!(
            !corrections.is_empty(),
            "corrections blob should carry DEFLATE-parameter diff"
        );
        let roundtrip = preflate_reconstruct(&plain, &corrections).unwrap();
        assert_eq!(
            roundtrip, compressed,
            "reconstruction must be byte-identical to the original DEFLATE stream",
        );
    }

    #[test]
    fn roundtrip_binary_payload() {
        // A ~64 KiB deterministic byte pattern — exercises longer
        // Huffman tables than the text case. Still synthetic but
        // covers a wider DEFLATE parameter surface.
        let payload: Vec<u8> = (0..65_536).map(|i| ((i * 31) % 256) as u8).collect();
        let compressed = make_deflate(&payload, Compression::best());
        let (plain, corrections) = preflate_decompose(&compressed).unwrap();
        assert_eq!(plain, payload);
        let roundtrip = preflate_reconstruct(&plain, &corrections).unwrap();
        assert_eq!(
            roundtrip, compressed,
            "reconstruction must be byte-identical across every DEFLATE \
             compression level we might find in the wild",
        );
    }

    #[test]
    fn roundtrip_across_compression_levels() {
        // Every DEFLATE compression level produces a different
        // bit stream; preflate must recover the original across
        // the full level range (`fast`, `default`, `best`).
        let payload: Vec<u8> = (0..4096).map(|i| ((i * 13 + 7) % 251) as u8).collect();
        for level in [Compression::fast(), Compression::default(), Compression::best()] {
            let compressed = make_deflate(&payload, level);
            let (plain, corrections) = preflate_decompose(&compressed).unwrap();
            assert_eq!(plain, payload);
            let roundtrip = preflate_reconstruct(&plain, &corrections).unwrap();
            assert_eq!(
                roundtrip, compressed,
                "level {:?} roundtrip bytes differ",
                level,
            );
        }
    }

    /// Store-level corrections sanity: well-compressed payloads
    /// should produce a corrections blob much smaller than the
    /// original compressed size. This is the gauntlet on whether
    /// `plain + corrections` compressed with a stronger algorithm
    /// can beat the original DEFLATE. If corrections blew up to
    /// near-original size, the whole preflate story is moot.
    #[test]
    fn corrections_blob_stays_small_relative_to_input() {
        let payload = b"the quick brown fox jumps over the lazy dog ".repeat(2000);
        let compressed = make_deflate(&payload, Compression::default());
        let (_plain, corrections) = preflate_decompose(&compressed).unwrap();
        assert!(
            corrections.len() < compressed.len() / 4,
            "corrections blob {} bytes >= 25% of compressed input {} — \
             preflate payoff would be marginal",
            corrections.len(),
            compressed.len(),
        );
    }

    // ── PDF stream finder (#209 phase 2a) ────────────────────────────────

    /// Build a minimal valid-ish PDF around one deflate-filtered
    /// stream object. Enough shape to exercise the finder without
    /// pulling in a real PDF generator.
    fn tiny_pdf_with_one_stream(body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        out.extend_from_slice(b"1 0 obj\n");
        out.extend_from_slice(
            format!(
                "<< /Length {} /Filter /FlateDecode >>\n",
                body.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(b"stream\n");
        let body_offset = out.len();
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendstream\n");
        out.extend_from_slice(b"endobj\n");
        out.extend_from_slice(b"%%EOF\n");
        // Return the PDF + implicitly the body offset via test
        // assertion.
        assert_eq!(&out[body_offset..body_offset + body.len()], body);
        out
    }

    #[test]
    fn find_streams_detects_one_flate_stream() {
        let body: Vec<u8> = (0..300).map(|i| ((i * 7) % 256) as u8).collect();
        let pdf = tiny_pdf_with_one_stream(&body);
        let streams = find_deflate_streams(&pdf);
        assert_eq!(streams.len(), 1, "expected exactly one FlateDecode stream");
        let s = streams[0];
        assert_eq!(s.len, body.len());
        assert_eq!(&pdf[s.offset..s.offset + s.len], &body[..]);
    }

    #[test]
    fn find_streams_rejects_non_flate_filter() {
        let body = b"RGB8 color data";
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n1 0 obj\n");
        pdf.extend_from_slice(
            format!(
                "<< /Length {} /Filter /ASCII85Decode >>\n",
                body.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(b"stream\n");
        pdf.extend_from_slice(body);
        pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
        assert!(find_deflate_streams(&pdf).is_empty());
    }

    #[test]
    fn find_streams_skips_chained_filter_arrays() {
        let body = b"compressed+hexed";
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n1 0 obj\n");
        pdf.extend_from_slice(
            format!(
                "<< /Length {} /Filter [/FlateDecode /ASCIIHexDecode] >>\n",
                body.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(b"stream\n");
        pdf.extend_from_slice(body);
        pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
        assert!(
            find_deflate_streams(&pdf).is_empty(),
            "chained-filter streams must be skipped — preflate only \
             handles the raw-DEFLATE case",
        );
    }

    #[test]
    fn find_streams_accepts_single_element_filter_array() {
        let body = b"same as bare";
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n1 0 obj\n");
        pdf.extend_from_slice(
            format!(
                "<< /Length {} /Filter [/FlateDecode] >>\n",
                body.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(b"stream\n");
        pdf.extend_from_slice(body);
        pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
        assert_eq!(
            find_deflate_streams(&pdf).len(),
            1,
            "single-element `[/FlateDecode]` must be treated the same as bare",
        );
    }

    #[test]
    fn find_streams_skips_encrypted_pdfs() {
        let body = b"irrelevant; the PDF is encrypted";
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n1 0 obj\n");
        pdf.extend_from_slice(
            format!(
                "<< /Length {} /Filter /FlateDecode >>\n",
                body.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(b"stream\n");
        pdf.extend_from_slice(body);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        // Trailer declares /Encrypt — we must refuse.
        pdf.extend_from_slice(b"trailer\n<< /Encrypt 5 0 R >>\n%%EOF\n");
        assert!(
            find_deflate_streams(&pdf).is_empty(),
            "encrypted PDFs must be refused — bodies are ciphertext, not DEFLATE"
        );
    }

    #[test]
    fn find_streams_detects_multiple_in_order() {
        let a = vec![0xaau8; 100];
        let b = vec![0xbbu8; 200];
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        for (i, body) in [a.as_slice(), b.as_slice()].iter().enumerate() {
            pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            pdf.extend_from_slice(
                format!(
                    "<< /Length {} /Filter /FlateDecode >>\n",
                    body.len()
                )
                .as_bytes(),
            );
            pdf.extend_from_slice(b"stream\n");
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendstream\nendobj\n");
        }
        pdf.extend_from_slice(b"%%EOF\n");
        let streams = find_deflate_streams(&pdf);
        assert_eq!(streams.len(), 2);
        assert_eq!(&pdf[streams[0].offset..][..a.len()], &a[..]);
        assert_eq!(&pdf[streams[1].offset..][..b.len()], &b[..]);
    }

    // ── splice_streams round-trip ────────────────────────────────────────

    #[test]
    fn splice_streams_identity_on_empty_replacements_list() {
        let src = b"hello world".to_vec();
        let out = splice_streams(&src, &[], &[]).unwrap();
        assert_eq!(out, src);
    }

    #[test]
    fn splice_streams_substitutes_one_body() {
        let src = b"AAAAXXXXBBBB".to_vec();
        let streams = vec![DeflateStream { offset: 4, len: 4 }];
        let out = splice_streams(&src, &streams, &[b"YY".to_vec()]).unwrap();
        assert_eq!(out, b"AAAAYYBBBB");
    }

    #[test]
    fn splice_streams_substitutes_multiple_in_order() {
        let src = b"[1_______2___3]".to_vec();
        let streams = vec![
            DeflateStream { offset: 2, len: 7 },
            DeflateStream { offset: 10, len: 3 },
        ];
        let out =
            splice_streams(&src, &streams, &[b"a".to_vec(), b"bb".to_vec()]).unwrap();
        assert_eq!(out, b"[1a2bb3]");
    }

    #[test]
    fn splice_streams_rejects_overlapping_ranges() {
        let src = b"ABCDEFGH".to_vec();
        let streams = vec![
            DeflateStream { offset: 1, len: 3 }, // covers B..D
            DeflateStream { offset: 3, len: 2 }, // covers D..E (overlap)
        ];
        let err = splice_streams(&src, &streams, &[b"".to_vec(), b"".to_vec()])
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("sorted and non-overlapping"), "{msg}");
    }

    // ── encode_preflated_pdf / decode_preflated_pdf round-trip (phase 2b) ─

    fn make_pdf_with_streams(bodies: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        for (i, body) in bodies.iter().enumerate() {
            out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend_from_slice(
                format!(
                    "<< /Length {} /Filter /FlateDecode >>\n",
                    body.len()
                )
                .as_bytes(),
            );
            out.extend_from_slice(b"stream\n");
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendstream\nendobj\n");
        }
        out.extend_from_slice(b"%%EOF\n");
        out
    }

    fn deflate(body: &[u8], level: flate2::Compression) -> Vec<u8> {
        use std::io::Write;
        let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), level);
        enc.write_all(body).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn encode_decode_single_stream_roundtrip() {
        let payload: Vec<u8> =
            b"PDF-ish text content: lots of words that deflate compresses nicely. "
                .repeat(50);
        let stream = deflate(&payload, flate2::Compression::default());
        let pdf = make_pdf_with_streams(&[&stream]);

        let encoded = encode_preflated_pdf(&pdf).unwrap().expect("some blob");
        let decoded = decode_preflated_pdf(&encoded).unwrap();
        assert_eq!(decoded, pdf, "byte-identical PDF must roundtrip");
    }

    #[test]
    fn encode_decode_multiple_streams_roundtrip() {
        let a = deflate(&b"first stream body ".repeat(80), flate2::Compression::best());
        let b = deflate(&b"second stream, different Huffman table ".repeat(60), flate2::Compression::fast());
        let c = deflate(&b"third stream".repeat(5), flate2::Compression::default());
        let pdf = make_pdf_with_streams(&[&a, &b, &c]);

        let encoded = encode_preflated_pdf(&pdf).unwrap().expect("some blob");
        let decoded = decode_preflated_pdf(&encoded).unwrap();
        assert_eq!(decoded, pdf, "multi-stream PDF must roundtrip byte-identical");
    }

    #[test]
    fn encode_returns_none_when_no_streams() {
        // A PDF with no FlateDecode streams (ASCII-only text).
        let pdf = b"%PDF-1.4\n1 0 obj\n<< /Length 4 >>\nstream\nhoho\nendstream\nendobj\n%%EOF\n";
        assert!(encode_preflated_pdf(pdf).unwrap().is_none());
    }

    #[test]
    fn encode_is_smaller_than_raw_for_text_heavy_pdf() {
        // A deflate-compressed body containing text that compresses
        // well under zstd. The preflate pipeline should beat the
        // original deflate size — that's the whole point.
        let payload: Vec<u8> =
            b"the quick brown fox jumps over the lazy dog ".repeat(2000);
        let stream = deflate(&payload, flate2::Compression::default());
        let pdf = make_pdf_with_streams(&[&stream]);
        let encoded = encode_preflated_pdf(&pdf).unwrap().unwrap();
        assert!(
            encoded.len() < pdf.len(),
            "preflate-recompressed blob {} bytes >= raw PDF {} — the payoff \
             hypothesis fails on this text-heavy input",
            encoded.len(),
            pdf.len(),
        );
    }

    /// End-to-end preflate round-trip through the PDF splicer:
    /// find a stream, decompose it, splice the plaintext in, then
    /// splice the preflate-reconstruction back and verify every
    /// byte of the original PDF.
    #[test]
    fn find_decompose_reconstruct_splice_roundtrip() {
        use flate2::{write::DeflateEncoder, Compression};
        use std::io::Write;

        let payload: Vec<u8> =
            b"PDF content stream: 100 100 m 200 200 l S ".repeat(50);
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&payload).unwrap();
        let compressed = enc.finish().unwrap();

        let pdf = tiny_pdf_with_one_stream(&compressed);
        let streams = find_deflate_streams(&pdf);
        assert_eq!(streams.len(), 1);

        // Decompose.
        let (plain, corrections) =
            preflate_decompose(&pdf[streams[0].offset..][..streams[0].len])
                .unwrap();
        assert_eq!(plain, payload);

        // Splice-out the plaintext for a compact intermediate
        // representation (we wouldn't do this on disk — real
        // encoder recompresses with zstd here — but it exercises
        // the splicer).
        let intermediate =
            splice_streams(&pdf, &streams, std::slice::from_ref(&plain)).unwrap();
        assert_eq!(
            intermediate.len(),
            pdf.len() - streams[0].len + plain.len()
        );

        // Reconstruct.
        let roundtrip_deflate =
            preflate_reconstruct(&plain, &corrections).unwrap();
        assert_eq!(roundtrip_deflate, compressed);

        // Splice-in the reconstructed stream using the ORIGINAL
        // stream range in the intermediate — not quite (the
        // intermediate has different offsets). For the real
        // decoder, we'd re-locate streams. Here we just verify
        // that splicing the reconstructed stream into the ORIGINAL
        // PDF gives back the original PDF.
        let back = splice_streams(&pdf, &streams, &[roundtrip_deflate]).unwrap();
        assert_eq!(back, pdf, "full roundtrip must be byte-identical");
    }
}
