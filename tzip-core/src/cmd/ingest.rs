//! `tzip ingest ARCHIVE PATHS...` — one-command convenience wrapper
//! around `tzip create` / `tzip u` with sensible defaults for a
//! PDF-heavy corpus (#184).
//!
//! Composes everything already shipped:
//!
//! - `--pdf-metadata` + `--write-columnar --columnar-schema <builtin>`
//!   (when `pdf-metadata` is built in) → PDF `/Info` fields land in
//!   a Parquet sidecar that `tzip query` can SELECT over.
//! - `--pdf-recompress` (when `pdf-preflate` is built in AND the
//!   user didn't pass `--no-pdf-recompress`) → PDFs stored via the
//!   tzip-native 65533 method; byte-identical on extract, smaller
//!   on-disk.
//! - Append mode when the archive already exists; create mode
//!   otherwise. Idempotent re-runs are the whole point: before
//!   invoking the underlying pipeline we walk the sources, hash
//!   each file, and compare against the existing archive's
//!   `sha256_digest` index. When every source matches an existing
//!   entry by name AND content, we short-circuit — no rewrite,
//!   no dropped sidecars. This is what makes `tzip ingest` safe
//!   to schedule nightly.

use anyhow::{anyhow, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;

use crate::cli::IngestArgs;

/// Internal options struct — lives in `cmd/ingest.rs` so `cli.rs`
/// stays under its deslop line cap.
#[derive(Clone, Debug)]
pub struct IngestOptions {
    pub archive: PathBuf,
    pub paths: Vec<PathBuf>,
    pub method: crate::method::Method,
    pub level: u32,
    pub no_pdf_recompress: bool,
    pub no_pdf_fulltext: bool,
    pub dedup: bool,
    pub quiet: bool,
    pub verbose: bool,
    pub recipients: Vec<PathBuf>,
}

impl IngestArgs {
    pub fn into_options(self) -> Result<IngestOptions> {
        Ok(IngestOptions {
            archive: self.archive,
            paths: self.paths,
            method: self.method,
            level: self.level,
            no_pdf_recompress: self.no_pdf_recompress,
            no_pdf_fulltext: self.no_pdf_fulltext,
            dedup: self.dedup,
            quiet: self.quiet,
            verbose: self.verbose,
            recipients: self.recipient,
        })
    }
}

/// Hand-authored schema identical to `schemas/pdf-paper.json`.
/// Embedded so `tzip ingest` works without an on-disk schema file —
/// users who want a tighter / custom schema can still use
/// `tzip create --write-columnar --columnar-schema ...` directly.
const PDF_PAPER_SCHEMA_JSON: &str = r#"{
  "fields": [
    { "name": "title",         "type": "string",  "path": ".title" },
    { "name": "author",        "type": "string",  "path": ".author" },
    { "name": "subject",       "type": "string",  "path": ".subject" },
    { "name": "keywords",      "type": "string",  "path": ".keywords" },
    { "name": "creator",       "type": "string",  "path": ".creator" },
    { "name": "producer",      "type": "string",  "path": ".producer" },
    { "name": "creation_date", "type": "string",  "path": ".creation_date" },
    { "name": "mod_date",      "type": "string",  "path": ".mod_date" },
    { "name": "page_count",    "type": "int64",   "path": ".page_count" },
    { "name": "pdf_version",   "type": "string",  "path": ".pdf_version" }
  ]
}
"#;

pub fn run(args: IngestArgs) -> Result<()> {
    let opts = args.into_options()?;

    // Feature-detect at build time; operators get the best story
    // their build supports.
    let have_pdf_metadata = cfg!(feature = "pdf-metadata");
    let have_pdf_preflate = cfg!(feature = "pdf-preflate");

    // Pre-count PDF files so the summary isn't misleading. The
    // same walker that `tzip create` uses will walk again inside
    // pipeline::run; this pass is a count + nothing else.
    let (n_pdfs, n_other) = count_pdfs_and_other(&opts.paths)?;
    if !opts.quiet {
        eprintln!(
            "tzip ingest: {} PDF(s) + {} other file(s) under {:?}",
            n_pdfs, n_other, opts.paths
        );
        let mode = if opts.archive.exists() { "append" } else { "create" };
        eprintln!(
            "tzip ingest: {} mode; pdf-metadata={}; pdf-recompress={}",
            mode,
            yn(have_pdf_metadata),
            yn(have_pdf_preflate && !opts.no_pdf_recompress),
        );
    }

    // Idempotence: classify each source file against the existing
    // archive's SHA-256 index. If every source already matches by
    // name+hash, we exit without touching the archive. If only some
    // match, we still run the pipeline (it rewrites everything today;
    // partial skip is a follow-up) but report honest counts.
    let stats = if opts.archive.exists() {
        classify_against_archive(&opts.archive, &opts.paths)?
    } else {
        IngestStats::create_mode(n_pdfs + n_other)
    };

    if stats.can_check && stats.imported_or_changed == 0 && stats.failed == 0 {
        if !opts.quiet {
            eprintln!(
                "tzip ingest: idempotent no-op — {} entries already match (unchanged={})",
                stats.unchanged, stats.unchanged,
            );
        }
        return Ok(());
    }

    // Stage the embedded schema to a temp file so the existing
    // `--columnar-schema PATH` plumbing picks it up unchanged.
    // Only needed when pdf-metadata is on; otherwise the columnar
    // sidecar is skipped.
    let schema_tempfile = if have_pdf_metadata && n_pdfs > 0 {
        let f = tempfile::NamedTempFile::new()
            .context("allocate temp file for ingest schema")?;
        std::fs::write(f.path(), PDF_PAPER_SCHEMA_JSON)
            .context("write ingest schema to temp file")?;
        Some(f)
    } else {
        None
    };

    // Build a `pipeline::Options` for create OR an update `Options`
    // for append. Both land in the same `crate::options::Options`
    // struct — the only difference is `update = true` on append.
    let start = std::time::Instant::now();
    let orig_size = if opts.archive.exists() {
        std::fs::metadata(&opts.archive).ok().map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };

    let mut popts = build_ingest_options(
        &opts,
        schema_tempfile.as_ref().map(|t| t.path().to_path_buf()),
        have_pdf_metadata,
        have_pdf_preflate,
    );
    if opts.archive.exists() {
        popts.update = true;
        crate::update::run_update(popts)?;
    } else {
        crate::pipeline::run(popts)?;
    }

    let elapsed = start.elapsed();
    let final_size = std::fs::metadata(&opts.archive)
        .map(|m| m.len())
        .unwrap_or(0);
    if !opts.quiet {
        if stats.can_check {
            eprintln!(
                "tzip ingest: imported={} unchanged={} failed={}",
                stats.imported_or_changed, stats.unchanged, stats.failed,
            );
        }
        eprintln!(
            "tzip ingest: done in {:.1}s — {} → {} ({})",
            elapsed.as_secs_f64(),
            fmt_bytes(orig_size),
            fmt_bytes(final_size),
            if orig_size > 0 {
                format!(
                    "{:+.1}%",
                    (final_size as f64 - orig_size as f64) * 100.0 / orig_size as f64
                )
            } else {
                "fresh archive".to_string()
            },
        );
    }
    Ok(())
}

fn build_ingest_options(
    opts: &IngestOptions,
    schema_path: Option<PathBuf>,
    have_pdf_metadata: bool,
    have_pdf_preflate: bool,
) -> crate::options::Options {
    use crate::options::{Options, UserSetFlags};
    let cpu_jobs = num_cpus::get_physical().max(1);
    Options {
        archive: opts.archive.clone(),
        paths: opts.paths.clone(),
        method: opts.method,
        level: opts.level,
        cpu_jobs,
        read_jobs: 2,
        walk_jobs: cpu_jobs.clamp(1, 4),
        password: None,
        sort: false,
        exclude: vec![],
        quiet: opts.quiet,
        verbose: opts.verbose,
        keep_cache: false,
        streaming: false,
        solid: false,
        tui: false,
        classic_walk: false,
        dispatch_io: false,
        usb_info: false,
        warn_contention: false,
        #[cfg(any(
            all(feature = "raw-apfs", target_os = "macos"),
            target_os = "linux"
        ))]
        raw_block: false,
        #[cfg(all(feature = "raw-apfs", any(target_os = "macos", target_os = "linux")))]
        apfs_device: None,
        #[cfg(all(feature = "io-uring", target_os = "linux"))]
        io_uring: false,
        basename_only: false,
        user_flags: UserSetFlags::default(),
        update: false,
        delete: vec![],
        resume_upload_id: None,
        verify_resume: false,
        atomic: false,
        write_md5: false,
        // Always on: idempotence on re-run depends on the archive
        // carrying a SHA-256 per entry so classify_against_archive
        // can decide whether to skip a source file.
        write_sha256: true,
        index_names: false,
        // PDFs don't tokenize to useful term lists; leave terms
        // index off. Users who want term index on JSON entries in
        // the same corpus can opt in via `tzip create` directly.
        index_terms: vec![],
        facet: vec![],
        write_columnar: if have_pdf_metadata {
            schema_path
        } else {
            None
        },
        strict_columnar: false,
        pdf_recompress: have_pdf_preflate && !opts.no_pdf_recompress,
        // `tzip ingest` is for general-purpose PDF corpora. Leave the
        // RFC-1951-violating producer opt-in off; operators who know
        // they have a Fonet-dominated corpus should reach for
        // `tzip create --pdf-recompress --pdf-allow-truncated` directly.
        pdf_allow_truncated: false,
        pdf_metadata: have_pdf_metadata,
        content_addressed: opts.dedup,
        dedup_dry_run: false,
        // `tzip ingest` is the "do the right thing for a PDF corpus"
        // front-end, so full-text indexing is on by default when the
        // feature is built. Users who don't want it can drop to
        // `tzip create` directly.
        pdf_fulltext: have_pdf_metadata && !opts.no_pdf_fulltext,
        recipients: opts.recipients.clone(),
        pqc_recipient_overrides: std::collections::HashMap::new(),
        rewrap: false, pqc_rewrap_identities: Vec::new(),
    }
}

fn count_pdfs_and_other(paths: &[PathBuf]) -> Result<(usize, usize)> {
    let mut n_pdfs = 0;
    let mut n_other = 0;
    for root in paths {
        let meta = std::fs::metadata(root)
            .with_context(|| format!("stat {}", root.display()))?;
        if meta.is_file() {
            if is_pdf(root) { n_pdfs += 1; } else { n_other += 1; }
            continue;
        }
        if !meta.is_dir() {
            continue;
        }
        walk_dir_count(root, &mut n_pdfs, &mut n_other)?;
    }
    Ok((n_pdfs, n_other))
}

fn walk_dir_count(root: &std::path::Path, n_pdfs: &mut usize, n_other: &mut usize) -> Result<()> {
    for entry in std::fs::read_dir(root)
        .with_context(|| format!("read_dir {}", root.display()))?
    {
        let entry = entry.with_context(|| format!("iter {}", root.display()))?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            walk_dir_count(&path, n_pdfs, n_other)?;
        } else if ft.is_file() {
            if is_pdf(&path) { *n_pdfs += 1; } else { *n_other += 1; }
        }
    }
    Ok(())
}

fn is_pdf(p: &std::path::Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.eq_ignore_ascii_case("pdf"))
        .unwrap_or(false)
}

fn yn(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn fmt_bytes(n: u64) -> String {
    const K: u64 = 1024;
    const M: u64 = 1024 * 1024;
    const G: u64 = 1024 * 1024 * 1024;
    if n >= G {
        format!("{:.2} GiB", n as f64 / G as f64)
    } else if n >= M {
        format!("{:.1} MiB", n as f64 / M as f64)
    } else if n >= K {
        format!("{:.1} KiB", n as f64 / K as f64)
    } else {
        format!("{} B", n)
    }
}

/// Lightweight sanity: silence `unused_mut` + `unused_variables`
/// warnings if an upstream refactor removes a field.
#[allow(dead_code)]
fn _unused() -> Result<()> {
    Err(anyhow!("marker"))
}

/// Per-run classification of source files against the existing
/// archive. `can_check` is false when idempotence can't be judged
/// (archive missing a SHA-256 index, for example); callers treat
/// that as "fall through to the pipeline, don't report counts."
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct IngestStats {
    pub unchanged: usize,
    pub imported_or_changed: usize,
    pub failed: usize,
    pub can_check: bool,
}

impl IngestStats {
    fn create_mode(n: usize) -> Self {
        Self {
            unchanged: 0,
            imported_or_changed: n,
            failed: 0,
            // Nothing to compare against on first run; the final
            // summary skips the breakdown line.
            can_check: false,
        }
    }
}

/// Walk `paths` the same way the pipeline will, hash each file, and
/// cross-reference against the SHA-256 index in `archive`. Returns
/// counts of unchanged / imported-or-changed / failed. Walks and
/// hashes are serial — `tzip ingest` runs are typically small enough
/// (nightly scraper output, not whole-disk ingests) that a parallel
/// pre-hash isn't worth the complexity.
fn classify_against_archive(
    archive: &std::path::Path,
    paths: &[PathBuf],
) -> Result<IngestStats> {
    use crate::walker::{walk, WalkOpts};
    use crate::zipreader::Archive;

    let arch = Archive::open(archive)
        .with_context(|| format!("open {} for idempotence check", archive.display()))?;

    // Build name → sha256 map. Entries without a digest (archive
    // built before #184's write_sha256-always rule) are absent;
    // any source file whose name would collide with one of those
    // counts as "changed" because we can't prove otherwise.
    let mut existing: HashMap<String, [u8; 32]> = HashMap::new();
    for e in arch.iter_entries() {
        if let Some(d) = e.sha256_digest {
            existing.insert(e.name.clone(), d);
        }
    }

    // If the archive carries no SHA-256 index at all, we can't
    // make a decision — fall through to the pipeline.
    if existing.is_empty() {
        return Ok(IngestStats::default());
    }

    let items = walk(WalkOpts {
        roots: paths,
        exclude: &[],
        sort: false,
        walk_threads: 1,
        basename_only: false,
    })
    .context("walk sources for idempotence check")?;

    let mut stats = IngestStats {
        can_check: true,
        ..IngestStats::default()
    };
    for item in items {
        match hash_file(&item.path) {
            Ok(h) => {
                if existing.get(&item.name_in_archive) == Some(&h) {
                    stats.unchanged += 1;
                } else {
                    stats.imported_or_changed += 1;
                }
            }
            Err(_) => {
                stats.failed += 1;
            }
        }
    }
    Ok(stats)
}

fn hash_file(path: &std::path::Path) -> Result<[u8; 32]> {
    let mut f = std::fs::File::open(path)
        .with_context(|| format!("open {} for hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut f, &mut buf)
            .with_context(|| format!("read {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}
