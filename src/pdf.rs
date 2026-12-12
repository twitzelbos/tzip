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
}
