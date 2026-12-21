//! ZIP wire-format constants shared by the reader and writer.
//!
//! Lives in its own module so `zipreader` and `zipwriter` can each
//! depend on constants without depending on each other — that
//! satisfies deslop-please's `module-cycle` lint and, more
//! importantly, lets a reader change (parse a new extra field) ship
//! without rebuilding the writer, and vice-versa. The constants
//! themselves are specified by PKWARE APPNOTE §4 (signatures + AES
//! extra from §4.3, tzip-native hash extra from `docs/wire-format`).

/// Central Directory File Header signature (`PK\x01\x02`).
pub const SIG_CDR: u32 = 0x0201_4b50;
/// Local File Header signature (`PK\x03\x04`).
pub const SIG_LFH: u32 = 0x0403_4b50;
/// End of Central Directory Record signature (`PK\x05\x06`).
pub const SIG_EOCD: u32 = 0x0605_4b50;
/// ZIP64 End of Central Directory Record (`PK\x06\x06`).
pub const SIG_EOCD64: u32 = 0x0606_4b50;
/// ZIP64 EOCD Locator (`PK\x06\x07`).
pub const SIG_EOCD64_LOC: u32 = 0x0706_4b50;

/// Storage method 99 — WinZIP AES-wrapped. See AE-2 spec §4.7.
pub const METHOD_AES: u16 = 99;
/// Extra-field header ID for the WinZIP AES extra (per AE-2 §4.7).
pub const AES_EXTRA_ID: u16 = 0x9901;

/// tzip-native extra field carrying a plaintext digest. Layout:
/// `[algo: u8] [digest: N bytes]`, where algo=1=MD5 (16 bytes) /
/// algo=2=SHA-256 (32 bytes). The 4-byte id+size prefix is standard
/// APPNOTE extra framing. Picked outside the well-known ID range
/// (APPNOTE §4.6) so other tools ignore it cleanly.
pub const TZIP_HASH_EXTRA_ID: u16 = 0x7A68;
pub const TZIP_HASH_ALGO_MD5: u8 = 1;
pub const TZIP_HASH_ALGO_SHA256: u8 = 2;

/// Storage method 65533 — tzip-native "pdf-preflated" payload
/// (#181). Entry body is a zstd-compressed tzip-native blob
/// carrying the splice-out PDF + per-stream preflate corrections;
/// extraction reverses the pipeline to recover the ORIGINAL PDF
/// byte-for-byte. Other ZIP tools see an unsupported method and
/// bail cleanly rather than silently extracting corrupt bytes.
/// 65533 picked because APPNOTE §4.4.5 reserves 0-14 and 93-99 for
/// standard methods; the high end past 100 is "reserved" in
/// spec, de-facto free for implementations; 65533/65534 sit in the
/// range most readers already map to "unknown method, refuse".
pub const METHOD_TZIP_PDF_PREFLATE: u16 = 65533;

/// Storage method 65532 — tzip-native "pqc-wrapped" payload (#234).
/// Entry body layout: `AES-256-GCM(compressed_body) || 16B GCM tag`.
/// The key wrapping (per-recipient X25519 ephemeral || ML-KEM
/// ciphertext || GCM-wrapped CEK) lives in the
/// [`TZIP_PQ_WRAP_EXTRA_ID`] extra field. Entries are
/// compress-then-encrypt — the `inner_method` field inside the
/// wrap extra records which compressor was used so the reader can
/// pick the right decompressor after GCM-decryption. CRC-32 in the
/// LFH is zero (plaintext CRC lives inside the wrap extra for
/// integrity), mirroring AE-2's convention. Other ZIP tools see an
/// unknown method 65532 and refuse — prevents silent extraction of
/// ciphertext.
pub const METHOD_TZIP_PQC_AES_GCM: u16 = 65532;

/// tzip-native per-entry recipient-wrap extra field (#234).
/// Picked outside the APPNOTE well-known ID range (next slot after
/// [`TZIP_HASH_EXTRA_ID`] = 0x7A68).
///
/// Layout (little-endian):
/// ```text
/// [ u8  version = 1 ]
/// [ u16 inner_method ]       # method whose compressed output was encrypted
/// [ u32 plaintext_crc32 ]    # LFH crc32 is zero; real crc lives here
/// [ u64 plaintext_size ]     # uncompressed body length
/// [ u8  n_recipients ]
/// foreach recipient (n times):
///     [ 32B  x25519_ephemeral_pub ]
///     [ 1088B kyber_ciphertext ]
///     [ 12B  gcm_nonce ]
///     [ 48B  wrapped_cek_with_tag ]   # 32B CEK + 16B tag
/// [ 12B body_gcm_nonce ]     # nonce for the entry-body GCM
/// ```
///
/// Total overhead: `16 + 1180 * n + 12` bytes = `~1.2 KB` for one
/// recipient, `~3.6 KB` for three. The per-recipient slot is fixed-
/// width (`RECIPIENT_WRAP_LEN` in `crate::pqc::kem`) so a reader can
/// index into recipient `k` directly without scanning.
pub const TZIP_PQ_WRAP_EXTRA_ID: u16 = 0x7A69;

/// Parsed central-directory entry — the shape both the reader
/// (`Archive`) and the writer (`ZipWriter::carry_existing_entry`,
/// `ZipWriter::record_existing`) agree on. Lives here, not in
/// `zipreader`, so `zipwriter` can consume it without pulling
/// `zipreader` back as a dependency (that was the original
/// `zipreader ↔ zipwriter` module cycle).
#[derive(Clone, Debug)]
pub struct ReadEntry {
    pub name: String,
    pub name_bytes: Vec<u8>,
    pub method_on_wire: u16,
    /// Inner compression method when `encrypted` (from the AES extra).
    /// Equal to `method_on_wire` otherwise.
    pub inner_method: u16,
    pub gp_flags: u16,
    /// "Version made by" — low byte is the ZIP version, high byte is the
    /// originating host OS. Needed so `external_attr` can be interpreted:
    /// `host_os == 3` (Unix) ⇒ high 16 bits of external_attr are Unix mode.
    pub made_by: u16,
    pub version_needed: u16,
    pub crc32: u32,
    pub comp_size: u64,
    pub uncomp_size: u64,
    pub lfh_offset: u64,
    pub mtime: (u16, u16),
    pub encrypted: bool,
    /// External file attributes. On Unix-origin archives
    /// (`host_os(made_by) == 3`), the high 16 bits are the Unix mode
    /// (including type bits + rwx). On DOS-origin archives the low 8
    /// bits carry DOS file attributes. See `unix_mode()`.
    pub external_attr: u32,
    /// Per-entry comment (raw bytes, decoded from CP437 via
    /// `decode_name` semantics — same encoding path as the entry
    /// name).
    pub comment: String,
    /// Raw comment bytes, preserved for round-trip into a rewritten CDR.
    pub comment_bytes: Vec<u8>,
    /// On a single-disk archive this is 0. On a multi-disk archive
    /// this is the disk index the LFH + body live on; `lfh_offset`
    /// is patched by `Archive::open` to be absolute in the
    /// concatenated address space, so downstream readers don't need
    /// to re-apply this.
    pub disk_number_start: u16,
    /// `30 + name_len + extra_len` for this entry's LFH. Zero until
    /// the first call to `Archive::lfh_total_size_of`, which reads
    /// the LFH header bytes to learn `extra_len` (not derivable
    /// from the CDR).
    pub lfh_total_size: u32,
    /// Plaintext MD5 digest lifted from the tzip-native extra field
    /// (id = `TZIP_HASH_EXTRA_ID`, algo = 1). `None` when the
    /// archive wasn't created with `--write-md5`.
    pub md5_digest: Option<[u8; 16]>,
    /// Same for SHA-256 (algo = 2).
    pub sha256_digest: Option<[u8; 32]>,
    /// Post-quantum recipient-wrap extra field body (#234). `Some`
    /// when the entry carries a `TZIP_PQ_WRAP_EXTRA_ID` extra, raw
    /// bytes exactly as stored. The reader needs these to unwrap the
    /// per-entry CEK; the writer carries them through on rebuild /
    /// carry-existing so a resigned archive keeps its encryption.
    pub pq_wrap: Option<Vec<u8>>,
}

impl ReadEntry {
    /// Returns the Unix mode bits encoded in `external_attr` when
    /// the archive was produced on a Unix host
    /// (`version_made_by` byte 1 == 3). None for DOS-origin,
    /// Windows-origin, Mac-origin archives etc.
    pub fn unix_mode(&self) -> Option<u32> {
        let host_os = (self.made_by >> 8) & 0xff;
        if host_os == 3 {
            Some(self.external_attr >> 16)
        } else {
            None
        }
    }

    /// #242: extract the PQC recipient fingerprints from this entry's
    /// wrap extra (if any). Returns:
    ///   * `None` — no wrap extra (non-PQC entry).
    ///   * `Some(empty)` — v1 wrap extra (pre-#242; fingerprints
    ///     aren't stored in that format).
    ///   * `Some(fps)` — v2 wrap, one fingerprint per recipient slot.
    ///
    /// Errors propagate for malformed wrap blobs — callers who want
    /// to treat those as "no fingerprints" can match `.ok().flatten()`.
    pub fn pqc_recipient_fingerprints(&self) -> Option<anyhow::Result<Vec<[u8; 16]>>> {
        self.pq_wrap
            .as_ref()
            .map(|w| crate::pqc::parse_wrap_fingerprints(w))
    }
}
