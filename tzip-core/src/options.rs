//! Shared `Options` struct used by the create (`pipeline::run`) and
//! update (`update::run_update`) backends, plus `UserSetFlags`.
//!
//! Its own module below `cli` so that compress / decompress /
//! pipeline / update / sevenz don't have to depend on `cli` just to
//! see the Options shape. Previously these all imported from `cli`,
//! which made `cli` a hub that every encoder came back to —
//! feeding the `module-cycle` lint. Now the data lives here; `cli`
//! `pub use`s it so the public API stays the same.

use anyhow::{bail, Context, Result};
use std::path::PathBuf;

use crate::method::Method;

/// Resolve a `-p` / `--password-file` pair into a single `Option<String>`.
///
/// Lives here (not in `cli.rs`) so command modules that carry their
/// own `--password` flag — `src/cmd/sign.rs` is the first; more will
/// follow — can call it without creating a cli ↔ cmd cycle
/// (deslop-please's `module-cycle` lint catches that at CI time).
pub fn resolve_password(
    password: Option<&str>,
    password_file: Option<&std::path::Path>,
) -> Result<Option<String>> {
    if let Some(pf) = password_file {
        let text = std::fs::read_to_string(pf)
            .with_context(|| format!("read password file {}", pf.display()))?;
        let first = text.lines().next().unwrap_or("").to_string();
        if first.is_empty() {
            bail!("password file is empty");
        }
        return Ok(Some(first));
    }
    match password {
        None => Ok(None),
        Some("-") => {
            let pw = rpassword::prompt_password("Password: ").context("read password")?;
            if pw.is_empty() {
                bail!("empty password");
            }
            Ok(Some(pw))
        }
        Some(s) => Ok(Some(s.to_string())),
    }
}

/// Tracks which auto-tunable flags came from the command line (vs took the
/// default). Auto-tune only overrides fields marked `false` here.
#[derive(Clone, Copy, Debug, Default)]
pub struct UserSetFlags {
    pub keep_cache: bool,
    pub read_jobs: bool,
    pub dispatch_io: bool,
    pub raw_block: bool,
    #[allow(dead_code)]
    pub io_uring: bool,
}

/// Shared options for both `create` and `u`. `update`/`delete`/`atomic` are
/// set by `UpdateArgs::into_options`; `CreateArgs::into_options` leaves them
/// at their defaults (update=false, delete empty, atomic=false).
#[derive(Clone)]
pub struct Options {
    pub archive: PathBuf,
    pub paths: Vec<PathBuf>,
    pub method: Method,
    pub level: u32,
    pub cpu_jobs: usize,
    pub read_jobs: usize,
    pub walk_jobs: usize,
    pub password: Option<String>,
    pub sort: bool,
    pub exclude: Vec<String>,
    pub quiet: bool,
    pub verbose: bool,
    pub keep_cache: bool,
    #[allow(dead_code)]
    pub streaming: bool,
    pub solid: bool,
    pub tui: bool,
    pub classic_walk: bool,
    pub dispatch_io: bool,
    pub usb_info: bool,
    pub warn_contention: bool,
    #[cfg(any(
        all(feature = "raw-apfs", target_os = "macos"),
        target_os = "linux"
    ))]
    pub raw_block: bool,
    #[cfg(all(feature = "raw-apfs", any(target_os = "macos", target_os = "linux")))]
    pub apfs_device: Option<PathBuf>,
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    pub io_uring: bool,
    pub basename_only: bool,
    pub user_flags: UserSetFlags,
    pub update: bool,
    pub delete: Vec<String>,
    /// `tzip u --resume-upload-id` — resume an interrupted s3://
    /// append from a specific UploadId. Only honoured in the
    /// s3:// update path; ignored for local archives.
    pub resume_upload_id: Option<String>,
    /// When set alongside `resume_upload_id`, spot-check each
    /// resumed Phase-B tail part by MD5-regenerating it locally
    /// and comparing against the server-reported ETag. Any
    /// mismatch aborts before `Complete`, protecting against a
    /// resume against drifted inputs. See #123.
    pub verify_resume: bool,
    pub atomic: bool,
    /// When set, encode_one computes MD5 of the plaintext alongside
    /// CRC-32 and the writer stashes it in a tzip-native extra field.
    pub write_md5: bool,
    /// Same as `write_md5` for SHA-256.
    pub write_sha256: bool,
    /// When set, pipeline writes a `.tzip/names.v1` entry at the end
    /// of the archive carrying an MPH over all entry names.
    pub index_names: bool,
    /// Globs of entries to tokenize + index with a hashed inverted
    /// term index in `.tzip/terms.v1`. Empty = skip.
    pub index_terms: Vec<String>,
    /// jq-style field paths to accumulate facet counts for. Each
    /// becomes a `.tzip/facets.v1/<leaf>` entry. Only JSON entries
    /// matching `index_terms` glob contribute.
    pub facet: Vec<String>,
    /// Path to a columnar-schema JSON file. When set, the pipeline
    /// extracts the declared fields from every JSON entry matching
    /// `index_terms` and emits a `.tzip/columnar.v1.parquet`
    /// sidecar. `tzip query --sql` queries it via DuckDB.
    pub write_columnar: Option<PathBuf>,
    /// #194: when true, a `tzip create --write-columnar` run with
    /// any JSON parse errors during columnar indexing exits non-
    /// zero. Default (false): the run completes and a one-line
    /// summary is printed to stderr.
    pub strict_columnar: bool,
    /// #181 phase 2b2: when true (requires `--features
    /// pdf-preflate`), `.pdf` entries are reversible-recompressed
    /// via preflate before storage. Stored with the tzip-native
    /// method `METHOD_TZIP_PDF_PREFLATE = 65533`. Default: false.
    /// Non-PDF entries fall through to the regular `-m` method
    /// unchanged.
    pub pdf_recompress: bool,
    /// #181 follow-up: when true, the per-stream preflate decoder
    /// tolerates streams whose final DEFLATE block ends before the
    /// end-of-block symbol / BFINAL=1 are emitted. That's an
    /// RFC-1951 violation but it's what a few PDF producers do in
    /// the wild (notably Fonet, Ghostscript ≤ 9.06, PDFlib PLOP 2.x,
    /// Antenna House ≤ 7); they stop flushing bits once they've
    /// emitted enough bytes to encode the plaintext and let the
    /// PDF container `/Length` terminate the stream.
    ///
    /// Default: **false** (strict RFC-1951 decoding; broken streams
    /// fall back to verbatim). Opt in via `--pdf-allow-truncated`
    /// only when your corpus is dominated by one of those producers
    /// — strict mode already preflates every well-formed stream and
    /// the per-stream fallback for the rest costs little; enabling
    /// truncation adds small metadata overhead on every preflated
    /// stream in exchange for recovering streams that would
    /// otherwise store verbatim.
    pub pdf_allow_truncated: bool,
    /// #182 phase 2: extract metadata (/Info dict, page count,
    /// pdf version) from `.pdf` entries and route the synthesised
    /// JSON through the columnar builder so `tzip query` can
    /// SELECT over the metadata columns. Requires
    /// `--features pdf-metadata` AND `--write-columnar` (with a
    /// schema that matches the PDF-metadata column set, e.g.
    /// `schemas/pdf-paper.json`). Default: false.
    pub pdf_metadata: bool,
    /// #183: content-addressed storage. When two entries share the
    /// same plaintext SHA-256, only the first entry's LFH + body
    /// bytes are written; subsequent entries get CDR records
    /// pointing at the shared LFH offset. Standard ZIP-compatible:
    /// extraction reads the shared body N times (one per entry
    /// name). Default: false; opt-in via `--content-addressed`.
    pub content_addressed: bool,
    /// #283/#287 follow-up: when set together with
    /// `content_addressed` on an update-mode run with no new entries
    /// and no `--delete`, the dedup planner runs through to its
    /// "would collapse N bodies" summary and then exits without
    /// touching the archive. Lets operators inspect savings (or
    /// confirm idempotence on an already-deduped object) before
    /// committing to the rebuild.
    pub dedup_dry_run: bool,
    /// #182 phase 2: per-page full-text indexing for `.pdf` entries.
    /// When on (and the `pdf-metadata` feature is built), the encode
    /// worker extracts page text via lopdf and emits a
    /// `.tzip/pdf-pages.v1` sidecar with `(entry_idx, page)` postings.
    /// `tzip pdf-search` queries it. Default: false; opt-in via
    /// `--pdf-fulltext`. `tzip ingest` enables it by default.
    pub pdf_fulltext: bool,
    /// #234 phase 2: paths to PEM-encoded hybrid recipient public keys
    /// (`tzip keygen` output). When non-empty, each entry (including
    /// sentinels) is compressed, then AES-256-GCM-encrypted under a
    /// fresh per-entry CEK; the CEK is wrapped once per recipient via
    /// the hybrid KEM (`X25519` + `ML-KEM-768` → HKDF → AES-GCM) and
    /// the wraps land in the `TZIP_PQ_WRAP_EXTRA_ID` extra on both
    /// LFH and CDR. Mutually exclusive with `password`; the CLI
    /// enforces that with `conflicts_with_all`.
    pub recipients: Vec<PathBuf>,
    /// #242 per-entry recipient preservation. Keyed by `name_in_archive`;
    /// value is the resolved hybrid recipient public keys for that
    /// entry. Writable PQC mounts populate this at commit from each
    /// dirty entry's original wrap set so edits don't silently narrow
    /// recipient access. Empty for everything but mount commit.
    pub pqc_recipient_overrides: std::collections::HashMap<
        String,
        std::sync::Arc<Vec<crate::pqc::HybridRecipientPublicKey>>,
    >,
    /// #252 `tzip u --rewrap` body-preserving v1→v2 migration mode.
    /// When true, the normal update dispatcher routes to
    /// `update_rewrap::run_update_rewrap`; new paths / --delete are
    /// forbidden, and `pqc_rewrap_identities` + `recipients` MUST be
    /// non-empty.
    pub rewrap: bool,
    /// #252 identity key paths used by `--rewrap` to decapsulate the
    /// original (v1-wrapped) CEK. Distinct from mount `--identity`:
    /// never flows through pipeline/mount paths. Empty unless
    /// `rewrap` is true.
    pub pqc_rewrap_identities: Vec<PathBuf>,
}
