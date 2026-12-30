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
///
/// ### `allow_truncated`
///
/// RFC-1951 says a DEFLATE stream ends with an end-of-block symbol
/// (literal code 256) and the final block carries `BFINAL = 1`. Some
/// PDF producers write the plaintext, stop flushing bits once they've
/// emitted enough compressed bytes to encode it, and rely on the
/// container `/Length` to terminate the stream — there's no EOB
/// symbol. Preflate's strict decoder correctly refuses these streams.
///
/// Set `allow_truncated = true` to tolerate that specific spec
/// violation: the parser rolls back to the last complete token
/// boundary, records the leftover trailing bits, and
/// `preflate_reconstruct` reproduces the original tail byte-for-byte.
/// Default is `false`.
///
/// Known-affected producers: Fonet (XSL-FO formatter), Ghostscript
/// ≤ 9.06, ESP Ghostscript 815.x, PDFlib PLOP 2.x, Antenna House ≤ 7,
/// and various .NET-era PDF toolkits. In practice this helps PDFs
/// where *every* FlateDecode stream has the bug — if even one stream
/// per PDF is clean, strict mode preflates it and the fallback cost
/// for the bad streams is a small per-stream overhead that dedup
/// usually wins back anyway.
pub fn preflate_decompose(
    compressed: &[u8],
    allow_truncated: bool,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let cfg = preflate_rs::PreflateConfig {
        allow_truncated_stream: allow_truncated,
        ..preflate_rs::PreflateConfig::default()
    };
    let (chunk, plain) = preflate_rs::preflate_whole_deflate_stream(compressed, &cfg)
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
/// v3 appends the original 4-byte Adler-32 after the corrections blob on
/// every preflated stream. Producers in the wild (Fonet, parts of the
/// Ghostscript family) write bogus Adler-32s that recomputing from the
/// plaintext would overwrite, breaking byte-identical roundtrip.
const BLOB_VERSION: u16 = 3;

const STREAM_TAG_PREFLATED: u8 = 0;
const STREAM_TAG_VERBATIM: u8 = 1;

/// One stream's encoding plan during `encode_preflated_pdf`.
enum StreamPlan {
    /// Successfully preflated. `plaintext` sits in `splice_out_pdf`;
    /// `zlib_header` and `corrections` are needed on decode to
    /// reconstruct the original zlib-wrapped body.
    Preflated {
        zlib_header: [u8; 2],
        plaintext: Vec<u8>,
        corrections: Vec<u8>,
        /// Original Adler-32 bytes from the stream's zlib trailer,
        /// big-endian as they appeared on disk. Preserved verbatim so a
        /// buggy producer's wrong Adler-32 (observed in Fonet PDFs)
        /// still round-trips byte-identical.
        original_adler: [u8; 4],
    },
    /// Fallback: the original body sits in `splice_out_pdf` untouched.
    /// Decode is a no-op (bytes are already correct at `splice_offset`).
    Verbatim,
}

/// Encode a PDF into the tzip-native preflate blob (zstd-wrapped).
/// `Ok(None)` when the PDF carries no FlateDecode streams, or when
/// every stream fell back to verbatim (no preflate payoff to pay for
/// the per-stream metadata).
///
/// ## Blob format v2 (fixes #290)
///
/// v1 handed the full FlateDecode body straight to preflate-rs, which
/// expects raw DEFLATE (RFC 1951). PDF `/Filter /FlateDecode` is
/// **zlib** (RFC 1950): a 2-byte CMF/FLG header + raw DEFLATE +
/// 4-byte Adler-32 trailer. v1 silently fell back to `store` on every
/// real-world PDF; v2 strips + re-wraps per stream and allows a
/// per-stream fallback so one hostile stream doesn't kill the PDF.
///
/// ```text
/// Magic:        4 bytes  "TPDF"
/// Version:      u16 LE   (2)
/// N streams:    u32 LE
/// For each stream:
///   tag:              u8   — 0 = preflated, 1 = verbatim
///   splice_offset:    u64 LE — offset in splice_out_pdf
///   inner_len:        u32 LE — bytes at splice_offset
///                              (plaintext len for preflated;
///                               compressed len for verbatim)
///   if tag == 0 (preflated):
///     zlib_header:    2 bytes (CMF, FLG from the original stream)
///     corr_len:       u32 LE
///     corrections:    corr_len bytes
///   // verbatim streams need no extra fields
/// Trailer:
///   splice_out_pdf — input PDF with preflated stream bodies replaced
///                    by their plaintext and verbatim stream bodies
///                    left exactly as they were.
/// ```
///
/// The whole blob is zstd-compressed; the splice-out PDF is highly
/// compressible because plaintext streams are text and un-DEFLATEd
/// binary, and verbatim streams were already compressed so zstd just
/// passes them through.
///
/// Set `TZIP_PDF_LOG=1` for per-stream decode/verbatim decisions on
/// stderr — useful when debugging a PDF that falls through to `store`.
///
/// `allow_truncated`: see [`preflate_decompose`]. Pass `false` (default)
/// for strict RFC-1951 decoding with per-stream verbatim fallback; pass
/// `true` only for PDF corpora dominated by producers that omit the
/// end-of-block symbol on the final block (notably Fonet-produced PDFs).
pub fn encode_preflated_pdf(pdf: &[u8], allow_truncated: bool) -> Result<Option<Vec<u8>>> {
    let log = std::env::var_os("TZIP_PDF_LOG").is_some();
    let streams = find_deflate_streams(pdf);
    if log {
        eprintln!(
            "TZIP_PDF_LOG: pdf {} bytes, find_deflate_streams found {} candidates",
            pdf.len(),
            streams.len()
        );
    }
    if streams.is_empty() {
        return Ok(None);
    }

    let mut plans: Vec<StreamPlan> = Vec::with_capacity(streams.len());
    let mut n_preflated = 0usize;
    let mut n_verbatim = 0usize;
    for (i, s) in streams.iter().enumerate() {
        let full = &pdf[s.offset..s.offset + s.len];
        // PDF FlateDecode = zlib (RFC 1950). Need ≥6 bytes (2 header
        // + ≥0 DEFLATE + 4 Adler-32) and a valid CMF/FLG header to
        // even try preflate.
        if full.len() < 6 || !is_valid_zlib_header(full) {
            if log {
                eprintln!(
                    "TZIP_PDF_LOG:   stream #{i} off={} len={} → verbatim (not a valid zlib stream)",
                    s.offset, s.len
                );
            }
            plans.push(StreamPlan::Verbatim);
            n_verbatim += 1;
            continue;
        }
        let zlib_header = [full[0], full[1]];
        let raw_deflate = &full[2..full.len() - 4];
        let original_adler = [
            full[full.len() - 4],
            full[full.len() - 3],
            full[full.len() - 2],
            full[full.len() - 1],
        ];
        match preflate_decompose(raw_deflate, allow_truncated) {
            Ok((plaintext, corrections)) => {
                if log {
                    eprintln!(
                        "TZIP_PDF_LOG:   stream #{i} off={} len={} → plaintext {} B, corrections {} B",
                        s.offset, s.len, plaintext.len(), corrections.len()
                    );
                }
                plans.push(StreamPlan::Preflated {
                    zlib_header,
                    plaintext,
                    corrections,
                    original_adler,
                });
                n_preflated += 1;
            }
            Err(e) => {
                if log {
                    eprintln!(
                        "TZIP_PDF_LOG:   stream #{i} off={} len={} → verbatim (preflate_decompose: {:#})",
                        s.offset,
                        s.len,
                        e,
                    );
                }
                plans.push(StreamPlan::Verbatim);
                n_verbatim += 1;
            }
        }
    }
    if log {
        eprintln!(
            "TZIP_PDF_LOG: summary: {}/{} preflated, {} verbatim fallback",
            n_preflated, streams.len(), n_verbatim
        );
    }
    // No preflated streams → nothing to save. Metadata overhead +
    // zstd of already-compressed bodies would be worse than `store`.
    if n_preflated == 0 {
        return Ok(None);
    }

    // Build splice_out_pdf: original with plaintexts spliced in for
    // preflated streams, verbatim bodies left as-is for the rest.
    let replacements: Vec<Vec<u8>> = streams
        .iter()
        .zip(plans.iter())
        .map(|(s, plan)| match plan {
            StreamPlan::Preflated { plaintext, .. } => plaintext.clone(),
            StreamPlan::Verbatim => pdf[s.offset..s.offset + s.len].to_vec(),
        })
        .collect();
    let splice_out = splice_streams(pdf, &streams, &replacements)?;

    // Compute each stream's offset in splice_out (accounting for
    // length changes from preflated plaintexts).
    let mut cursor_shift: i64 = 0;
    let splice_offsets: Vec<u64> = streams
        .iter()
        .zip(replacements.iter())
        .map(|(s, r)| {
            let out_off = (s.offset as i64 + cursor_shift) as u64;
            cursor_shift += r.len() as i64 - s.len as i64;
            out_off
        })
        .collect();

    // Serialize the blob.
    let mut blob: Vec<u8> = Vec::new();
    blob.extend_from_slice(BLOB_MAGIC);
    blob.extend_from_slice(&BLOB_VERSION.to_le_bytes());
    blob.extend_from_slice(&(streams.len() as u32).to_le_bytes());
    for (i, plan) in plans.iter().enumerate() {
        let inner_len = replacements[i].len() as u32;
        match plan {
            StreamPlan::Preflated {
                zlib_header,
                corrections,
                original_adler,
                ..
            } => {
                blob.push(STREAM_TAG_PREFLATED);
                blob.extend_from_slice(&splice_offsets[i].to_le_bytes());
                blob.extend_from_slice(&inner_len.to_le_bytes());
                blob.extend_from_slice(zlib_header);
                blob.extend_from_slice(&(corrections.len() as u32).to_le_bytes());
                blob.extend_from_slice(corrections);
                blob.extend_from_slice(original_adler);
            }
            StreamPlan::Verbatim => {
                blob.push(STREAM_TAG_VERBATIM);
                blob.extend_from_slice(&splice_offsets[i].to_le_bytes());
                blob.extend_from_slice(&inner_len.to_le_bytes());
            }
        }
    }
    blob.extend_from_slice(&splice_out);

    let compressed = zstd::stream::encode_all(&blob[..], PREFLATE_BLOB_ZSTD_LEVEL)
        .context("zstd-compress preflated PDF blob")?;
    Ok(Some(compressed))
}

/// One stream's parsed record during `decode_preflated_pdf`.
enum StreamRecord {
    Preflated {
        splice_offset: u64,
        inner_len: u32,
        zlib_header: [u8; 2],
        corrections: Vec<u8>,
        original_adler: [u8; 4],
    },
    Verbatim {
        splice_offset: u64,
        inner_len: u32,
    },
}

/// Reverse `encode_preflated_pdf`. Returns the ORIGINAL PDF bytes —
/// byte-identical, or it's a bug. Any blob parse failure is a hard
/// error (readers that can't decode a tzip-native method payload
/// shouldn't silently paper over the issue).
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
        "preflated-PDF blob: unsupported version {version} (want {BLOB_VERSION})"
    );
    cursor += 2;
    let n_streams = u32::from_le_bytes([
        blob[cursor], blob[cursor + 1], blob[cursor + 2], blob[cursor + 3],
    ]) as usize;
    cursor += 4;

    let mut records: Vec<StreamRecord> = Vec::with_capacity(n_streams);
    for i in 0..n_streams {
        anyhow::ensure!(
            cursor + 13 <= blob.len(),
            "preflated-PDF blob: truncated header for stream {i}"
        );
        let tag = blob[cursor];
        cursor += 1;
        let splice_offset = u64::from_le_bytes([
            blob[cursor], blob[cursor + 1], blob[cursor + 2], blob[cursor + 3],
            blob[cursor + 4], blob[cursor + 5], blob[cursor + 6], blob[cursor + 7],
        ]);
        cursor += 8;
        let inner_len = u32::from_le_bytes([
            blob[cursor], blob[cursor + 1], blob[cursor + 2], blob[cursor + 3],
        ]);
        cursor += 4;
        match tag {
            STREAM_TAG_PREFLATED => {
                anyhow::ensure!(
                    cursor + 6 <= blob.len(),
                    "preflated-PDF blob: truncated preflated-stream fields for stream {i}"
                );
                let zlib_header = [blob[cursor], blob[cursor + 1]];
                cursor += 2;
                let corr_len = u32::from_le_bytes([
                    blob[cursor], blob[cursor + 1], blob[cursor + 2], blob[cursor + 3],
                ]) as usize;
                cursor += 4;
                anyhow::ensure!(
                    cursor + corr_len + 4 <= blob.len(),
                    "preflated-PDF blob: truncated corrections for stream {i}"
                );
                let corrections = blob[cursor..cursor + corr_len].to_vec();
                cursor += corr_len;
                let original_adler = [
                    blob[cursor],
                    blob[cursor + 1],
                    blob[cursor + 2],
                    blob[cursor + 3],
                ];
                cursor += 4;
                records.push(StreamRecord::Preflated {
                    splice_offset,
                    inner_len,
                    zlib_header,
                    corrections,
                    original_adler,
                });
            }
            STREAM_TAG_VERBATIM => {
                records.push(StreamRecord::Verbatim { splice_offset, inner_len });
            }
            other => anyhow::bail!(
                "preflated-PDF blob: unknown stream tag {other} for stream {i}"
            ),
        }
    }

    let splice_out = &blob[cursor..];

    // For verbatim streams the body in splice_out already equals the
    // original; the replacement is identical and `splice_streams` is
    // a no-op at that range. For preflated streams we reconstruct
    // raw DEFLATE, prepend the stored zlib header, and append the
    // stored original Adler-32 bytes — recomputing from the plaintext
    // would overwrite a (wrong but original) Adler-32 that some
    // producers like Fonet emit, breaking the byte-identical contract.
    let mut reconstructed: Vec<Vec<u8>> = Vec::with_capacity(records.len());
    let mut splice_ranges: Vec<DeflateStream> = Vec::with_capacity(records.len());
    for rec in &records {
        let (splice_offset, inner_len) = match rec {
            StreamRecord::Preflated { splice_offset, inner_len, .. }
            | StreamRecord::Verbatim { splice_offset, inner_len } => (*splice_offset, *inner_len),
        };
        let start = splice_offset as usize;
        let end = start + inner_len as usize;
        anyhow::ensure!(
            end <= splice_out.len(),
            "preflated-PDF blob: stream body past splice_out end"
        );
        match rec {
            StreamRecord::Preflated {
                zlib_header,
                corrections,
                original_adler,
                ..
            } => {
                let plaintext = &splice_out[start..end];
                let raw_deflate = preflate_reconstruct(plaintext, corrections)?;
                let mut full = Vec::with_capacity(2 + raw_deflate.len() + 4);
                full.extend_from_slice(zlib_header);
                full.extend_from_slice(&raw_deflate);
                full.extend_from_slice(original_adler);
                reconstructed.push(full);
            }
            StreamRecord::Verbatim { .. } => {
                reconstructed.push(splice_out[start..end].to_vec());
            }
        }
        splice_ranges.push(DeflateStream { offset: start, len: inner_len as usize });
    }

    splice_streams(splice_out, &splice_ranges, &reconstructed)
}

/// Validate a zlib header per RFC 1950:
/// - low nibble of CMF is 8 (DEFLATE)
/// - CINFO (high nibble of CMF) ≤ 7 (window ≤ 32 KiB)
/// - (CMF*256 + FLG) is a multiple of 31
/// - FDICT (bit 5 of FLG) is 0 — PDF spec §7.4.4 forbids a preset dict
fn is_valid_zlib_header(data: &[u8]) -> bool {
    if data.len() < 2 {
        return false;
    }
    let cmf = data[0];
    let flg = data[1];
    if cmf & 0x0f != 8 {
        return false;
    }
    if cmf >> 4 > 7 {
        return false;
    }
    if flg & 0x20 != 0 {
        return false;
    }
    (((cmf as u32) << 8) | flg as u32) % 31 == 0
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
        let (plain, corrections) = preflate_decompose(&compressed, false).unwrap();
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
        let (plain, corrections) = preflate_decompose(&compressed, false).unwrap();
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
            let (plain, corrections) = preflate_decompose(&compressed, false).unwrap();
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
        let (_plain, corrections) = preflate_decompose(&compressed, false).unwrap();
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

    /// Build a PDF-spec-conformant FlateDecode body: zlib (RFC 1950).
    /// Pre-fix tests used `DeflateEncoder` (raw DEFLATE) and matched
    /// the broken v1 encoder, which is why #290 (silent fallback on
    /// every real PDF) didn't surface in CI. Use this helper for any
    /// test that goes through `encode_preflated_pdf`.
    fn zlib(body: &[u8], level: flate2::Compression) -> Vec<u8> {
        use std::io::Write;
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), level);
        enc.write_all(body).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn encode_decode_single_stream_roundtrip() {
        let payload: Vec<u8> =
            b"PDF-ish text content: lots of words that deflate compresses nicely. "
                .repeat(50);
        let stream = zlib(&payload, flate2::Compression::default());
        let pdf = make_pdf_with_streams(&[&stream]);

        let encoded = encode_preflated_pdf(&pdf, false).unwrap().expect("some blob");
        let decoded = decode_preflated_pdf(&encoded).unwrap();
        assert_eq!(decoded, pdf, "byte-identical PDF must roundtrip");
    }

    #[test]
    fn encode_decode_multiple_streams_roundtrip() {
        let a = zlib(&b"first stream body ".repeat(80), flate2::Compression::best());
        let b = zlib(&b"second stream, different Huffman table ".repeat(60), flate2::Compression::fast());
        let c = zlib(&b"third stream".repeat(5), flate2::Compression::default());
        let pdf = make_pdf_with_streams(&[&a, &b, &c]);

        let encoded = encode_preflated_pdf(&pdf, false).unwrap().expect("some blob");
        let decoded = decode_preflated_pdf(&encoded).unwrap();
        assert_eq!(decoded, pdf, "multi-stream PDF must roundtrip byte-identical");
    }

    /// #290: a PDF with a mix of preflate-friendly and preflate-hostile
    /// streams must still recompress the friendly ones. v1's per-PDF
    /// all-or-nothing policy failed the whole PDF on one bad stream.
    #[test]
    fn encode_decode_verbatim_fallback_preserves_good_streams() {
        let good = zlib(&b"well-formed FlateDecode body ".repeat(80), flate2::Compression::default());
        // A body that *looks* like a FlateDecode stream (valid zlib
        // header) but has corrupt DEFLATE payload — simulates the
        // real-world streams preflate-rs refuses to model.
        let mut hostile = good.clone();
        let mid = 4 + hostile.len() / 2;
        for b in hostile.iter_mut().take(mid).skip(4) { *b ^= 0x5a; }
        let pdf = make_pdf_with_streams(&[&good, &hostile]);
        let encoded = encode_preflated_pdf(&pdf, false).unwrap().expect("blob — one good stream pays off");
        let decoded = decode_preflated_pdf(&encoded).unwrap();
        assert_eq!(
            decoded, pdf,
            "roundtrip must be byte-identical even with mixed preflate / verbatim streams",
        );
    }

    /// Invalid zlib header → verbatim fallback → entire PDF falls
    /// back to `store` (no preflated streams, no payoff).
    #[test]
    fn encode_returns_none_when_every_stream_has_bad_zlib_header() {
        // Bodies that don't start with a valid zlib CMF/FLG header.
        let garbage = b"\x00\x00this is not a zlib stream at all".to_vec();
        let pdf = make_pdf_with_streams(&[&garbage]);
        assert!(
            encode_preflated_pdf(&pdf, false).unwrap().is_none(),
            "no preflated streams → Ok(None) so caller falls back to store/deflate",
        );
    }

    #[test]
    fn encode_returns_none_when_no_streams() {
        // A PDF with no FlateDecode streams (ASCII-only text).
        let pdf = b"%PDF-1.4\n1 0 obj\n<< /Length 4 >>\nstream\nhoho\nendstream\nendobj\n%%EOF\n";
        assert!(encode_preflated_pdf(pdf, false).unwrap().is_none());
    }

    #[test]
    fn encode_is_smaller_than_raw_for_text_heavy_pdf() {
        // A deflate-compressed body containing text that compresses
        // well under zstd. The preflate pipeline should beat the
        // original deflate size — that's the whole point.
        let payload: Vec<u8> =
            b"the quick brown fox jumps over the lazy dog ".repeat(2000);
        let stream = zlib(&payload, flate2::Compression::default());
        let pdf = make_pdf_with_streams(&[&stream]);
        let encoded = encode_preflated_pdf(&pdf, false).unwrap().unwrap();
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
            preflate_decompose(&pdf[streams[0].offset..][..streams[0].len], false)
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
