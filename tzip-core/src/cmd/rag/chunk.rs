//! `tzip chunk` — walk an archive's entries, chunk each by its
//! best-fit strategy (text / PDF / code), emit JSONL whose lines are
//! ingestion-ready for any vector or graph store.
//!
//! Lives behind the `rag` feature. Delegates all chunking + URI
//! construction to `tzip_rag`; this module owns archive iteration,
//! JSONL serialisation, and (with `--with-manifest`) retro-injection
//! of the sidecar into the archive via `update::run_update`.
//!
//! JSONL contract (per `docs/design/tzip-rag-foundation.md` §4):
//!   * Line 1 is a single run-header JSON object, carrying the
//!     archive SHA + flags + a produced_at timestamp. The timestamp
//!     lives here and ONLY here so the chunk lines stay deterministic
//!     across runs with identical inputs.
//!   * Subsequent lines are `tzip_rag::Chunk` serialisations, sorted
//!     deterministically (entries lexically; chunks within an entry
//!     in byte order emitted by the chunker).

#![cfg(feature = "rag")]

use anyhow::{bail, Context, Result};
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use tzip_rag::{
    chunk_entry, finalize_chunks, pick_format, ArchiveRef, Chunk, ChunkConfig, ChunkFormat,
    ChunkInput,
};

use crate::reader;
use crate::walker;

/// The sidecar entry name used by `--with-manifest`.
pub const CHUNKS_SIDECAR_NAME: &str = ".tzip/chunks.v1.jsonl";

#[derive(Args, Debug)]
pub struct ChunkArgs {
    /// Archive to walk. Local path, `http(s)://…`, or `s3://bucket/key`.
    pub archive: String,

    /// JSONL output path. Default: stdout. Ignored when `--with-manifest`
    /// is set (the sidecar lands inside the archive).
    #[arg(short = 'o', long = "output")]
    pub output: Option<PathBuf>,

    /// Chunking strategy. `auto` picks by entry extension.
    #[arg(long, value_enum, default_value = "auto")]
    pub format: ChunkFormatArg,

    /// Target chunk size, in characters.
    #[arg(long, default_value_t = 512)]
    pub chunk_size: usize,

    /// Overlap between adjacent chunks within one entry, in characters.
    #[arg(long, default_value_t = 64)]
    pub chunk_overlap: usize,

    /// Include-glob. Repeatable. Default: include every entry (except
    /// anything under `.tzip/`, which is always skipped).
    #[arg(long = "include")]
    pub include: Vec<String>,

    /// Exclude-glob. Repeatable.
    #[arg(long = "exclude")]
    pub exclude: Vec<String>,

    /// For PDFs, emit one chunk per page (overrides `--chunk-size` for
    /// PDFs). Requires the `pdf-metadata` feature to actually extract
    /// per-page text; otherwise PDFs fall through to text chunking.
    #[arg(long)]
    pub pdf_pages: bool,

    /// Write the JSONL as `.tzip/chunks.v1.jsonl` INSIDE the archive
    /// via `tzip u` instead of to stdout / `--output`. The archive SHA
    /// used in URIs is the PRE-injection SHA; the sidecar's run
    /// header carries `source_archive_sha256` so the resolver can
    /// still match when reading from the post-injection archive.
    #[arg(long)]
    pub with_manifest: bool,

    /// PQC identity for encrypted archives. Repeatable. Required when
    /// the archive uses method 65532 (PQC-wrapped AES-GCM).
    #[arg(long)]
    pub identity: Vec<PathBuf>,

    /// Skip signature verification. Only use on trusted inputs. Same
    /// semantics as `tzip resolve --no-verify`. #302.
    #[arg(long = "no-verify")]
    pub no_verify: bool,

    /// Verifying ML-DSA-65 public key. Repeatable. When supplied,
    /// `.tzip/sig.v1` must carry a signature matching at least one
    /// of these fingerprints. #302.
    #[arg(long = "signer")]
    pub signers: Vec<PathBuf>,

    /// Quiet: suppress stderr progress / summary line.
    #[arg(short = 'q', long)]
    pub quiet: bool,

    /// Incremental mode: read the archive's existing `.tzip/chunks.v1.jsonl`
    /// (if any), compare by chunk id, emit a delta header reporting
    /// (added, removed, unchanged) counts to the output. The sidecar
    /// itself always contains the full current chunk set — removed
    /// chunks are naturally absent. Downstream `tzip embed --incremental`
    /// and `tzip graphrag ingest --incremental` read the delta header
    /// to decide what to reuse vs re-encode.
    #[arg(long)]
    pub incremental: bool,

    /// Under `--incremental`, override the chunking-params hash guard
    /// and re-chunk anyway. Normally `--incremental` refuses to merge
    /// against a prior sidecar that was built with different chunk-
    /// size / overlap / format — because then every chunk looks
    /// "added" and downstream embedders silently re-embed the whole
    /// corpus. If you really intend to re-chunk with new params,
    /// pass `--force` to acknowledge it. #303.
    #[arg(long)]
    pub force: bool,
}

/// clap mirror of `tzip_rag::ChunkFormat` — same shape, lives here so
/// `clap::ValueEnum` doesn't force `clap` into tzip-rag's deps.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ChunkFormatArg {
    Text,
    Pdf,
    Code,
    Auto,
}

impl From<ChunkFormatArg> for ChunkFormat {
    fn from(v: ChunkFormatArg) -> Self {
        match v {
            ChunkFormatArg::Text => ChunkFormat::Text,
            ChunkFormatArg::Pdf => ChunkFormat::Pdf,
            ChunkFormatArg::Code => ChunkFormat::Code,
            ChunkFormatArg::Auto => ChunkFormat::Auto,
        }
    }
}

/// Run header — first JSONL line. Carries the one non-deterministic
/// bit (the timestamp) out of the per-chunk records.
#[derive(Debug, Serialize, Deserialize)]
pub struct RunHeader {
    pub schema: &'static str,
    pub version: &'static str,
    pub produced_at: String,
    pub archive_ref: String,
    pub source_archive_sha256: Option<String>,
    pub args: serde_json::Value,
    pub tzip_version: &'static str,
    /// Stable hash over the chunking parameters that influence
    /// chunk-boundary placement (and therefore chunk ids). `tzip
    /// chunk --incremental` refuses to merge against a prior sidecar
    /// with a different hash — otherwise every chunk looks "added"
    /// and we silently re-embed the corpus. #303.
    pub chunking_params_hash: String,
    /// Set only when `--incremental` ran. Counts of chunks added /
    /// removed / unchanged relative to the prior sidecar. Downstream
    /// subcommands with `--incremental` read this to avoid repeating
    /// the diff. Absent on full (non-incremental) runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incremental_delta: Option<IncrementalDeltaHeader>,
}

/// Compute a stable hash over everything that affects chunk-boundary
/// placement. Serialized as a canonical JSON object so the hash is
/// reproducible across runs and across tzip versions that read the
/// same inputs. #303.
///
/// Inputs deliberately NOT in the hash:
/// - `include` / `exclude` globs (they filter which entries we touch
///   but don't change how a given entry is chunked)
/// - `with_manifest` / `output` (storage destination, not content)
/// - `incremental` (the mode flag itself)
/// - `tzip_version` (patch upgrades that leave chunker behavior
///   identical shouldn't force a re-chunk)
pub fn compute_chunking_params_hash(args: &ChunkArgs) -> String {
    let format_name = match args.format {
        ChunkFormatArg::Text => "text",
        ChunkFormatArg::Pdf => "pdf",
        ChunkFormatArg::Code => "code",
        ChunkFormatArg::Auto => "auto",
    };
    let canonical = serde_json::json!({
        "chunk_size": args.chunk_size,
        "chunk_overlap": args.chunk_overlap,
        "format": format_name,
        "pdf_pages": args.pdf_pages,
        // Bump whenever `tzip_rag::chunk::text::chunk_text`'s
        // algorithm changes in a way that produces different chunks
        // for the same (text, size, overlap). Old sidecars detect
        // the mismatch via chunking_params_hash and re-chunk.
        "algorithm": "recursive-v1",
    });
    let mut h = Sha256::new();
    h.update(canonical.to_string().as_bytes());
    hex::encode(h.finalize())
}

/// Compact delta summary for the run header. Full `removed` id list
/// lets `embed --incremental` drop stale rows without re-diffing.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct IncrementalDeltaHeader {
    pub added: usize,
    pub removed: usize,
    pub unchanged: usize,
    /// Ids that were present in the prior sidecar but not in this run.
    pub removed_ids: Vec<String>,
}

pub fn run(args: ChunkArgs) -> Result<()> {
    if args.chunk_size == 0 {
        bail!("tzip chunk: --chunk-size must be > 0");
    }
    if args.chunk_overlap >= args.chunk_size {
        bail!("tzip chunk: --chunk-overlap ({}) must be < --chunk-size ({})",
              args.chunk_overlap, args.chunk_size);
    }
    if args.with_manifest && args.output.is_some() {
        bail!("tzip chunk: --with-manifest and --output are mutually exclusive");
    }

    // Identity + authenticity check before we read anything. Over a
    // long-horizon ingest loop, a tampered archive silently flowing
    // through `tzip chunk` would poison every downstream sidecar.
    // Mirror `tzip resolve` / `tzip ask` semantics. #302.
    if !args.no_verify {
        crate::resolve_cmd::verify_signature_public(&args.archive, &args.signers)
            .with_context(|| {
                format!(
                    "verify signature on {} (pass --no-verify to skip)",
                    args.archive
                )
            })?;
    }

    // Identify the archive. For local files we compute the SHA once
    // up front (used in `ca:` form URIs). For remote archives we
    // fall back to the `url:` form, since computing a remote SHA
    // means streaming the whole object and that's a surprise cost.
    let (archive_ref, source_sha) = resolve_archive_ref(&args.archive)?;

    // Open the archive. Local paths flow through the reader's scheme
    // dispatcher; remote URLs land on the HTTP/S3 reader side.
    let opened = reader::open_archive(&args.archive)
        .with_context(|| format!("open archive {}", args.archive))?;
    let mut arch = opened.into_archive();

    // Load PQC identities once if supplied.
    let identities: Vec<crate::pqc::HybridIdentity> = args
        .identity
        .iter()
        .map(|p| crate::pqc::read_hybrid_priv_file(p))
        .collect::<Result<_>>()
        .context("load --identity key(s) for tzip chunk")?;
    let identities_opt: Option<&[crate::pqc::HybridIdentity]> =
        if identities.is_empty() { None } else { Some(&identities) };

    // Deterministic order: entries lexically sorted by name.
    let mut names: Vec<(usize, String)> = arch
        .iter_entries()
        .enumerate()
        .map(|(i, re)| (i, re.name.clone()))
        .collect();
    names.sort_by(|a, b| a.1.cmp(&b.1));

    let cfg = ChunkConfig {
        format: args.format.into(),
        chunk_size: args.chunk_size,
        chunk_overlap: args.chunk_overlap,
        pdf_pages: args.pdf_pages,
        #[cfg(feature = "rag-code-semantic")]
        code_semantic: false,
    };

    let mut all_chunks: Vec<Chunk> = Vec::new();
    let mut skipped_pdfs: Vec<String> = Vec::new();
    for (idx, name) in &names {
        // Always skip existing tzip sentinels — chunking the chunks
        // sidecar on re-run would compound on itself.
        if name.starts_with(".tzip/") {
            continue;
        }
        if !args.include.is_empty() && !walker::is_excluded(name, &args.include) {
            continue;
        }
        if !args.exclude.is_empty() && walker::is_excluded(name, &args.exclude) {
            continue;
        }
        let bytes = decompress_entry(&mut arch, *idx, identities_opt)?;
        let format = pick_format(name, cfg.format);
        let raws = match format {
            ChunkFormat::Pdf => {
                let r = chunk_pdf_entry(&bytes, &cfg)?;
                if r.is_empty() {
                    // PDF text extraction produced nothing (image-only
                    // scan, encrypted content stream, or lopdf decode
                    // failure). Skip rather than silently fall through
                    // to chunking the raw PDF container bytes — those
                    // only pollute downstream embeddings. #296.
                    skipped_pdfs.push(name.clone());
                    if !args.quiet {
                        eprintln!("tzip chunk: no extractable text in {name} — skipped");
                    }
                }
                r
            }
            _ => {
                // Text + code both operate on UTF-8 bytes. Lossily
                // decode so arbitrary byte sequences don't crash the
                // chunker; tzip-rag's chunkers are UTF-8-safe.
                let text = String::from_utf8_lossy(&bytes).into_owned();
                chunk_entry(ChunkInput::Text(&text), format, &cfg)
            }
        };
        let chunks = finalize_chunks(&archive_ref, name, format, raws);
        all_chunks.extend(chunks);
    }

    let params_hash = compute_chunking_params_hash(&args);

    // Incremental diff against the prior sidecar, if any.
    let incremental_delta = if args.incremental {
        // Read + validate prior sidecar. Compare chunking-params hash
        // first — if the operator changed chunk-size / overlap /
        // format, every chunk id rotates and the delta is misleading
        // (looks like "corpus completely replaced"). Bail unless
        // `--force` acknowledges the re-chunk. #303.
        let (prev_params_hash, prev) =
            read_existing_chunks_sidecar_with_params(&mut arch, identities_opt)
                .context("tzip chunk --incremental: read prior .tzip/chunks.v1.jsonl")?;
        if let Some(prev_hash) = prev_params_hash.as_deref() {
            if prev_hash != params_hash && !args.force {
                bail!(
                    "tzip chunk --incremental: prior sidecar's chunking_params_hash \
                     ({prev_hash}) differs from current params ({params_hash}). \
                     Every chunk id would rotate and downstream embedders would \
                     silently re-embed the whole corpus. Run a full re-chunk \
                     (drop --incremental) or pass --force to acknowledge."
                );
            }
        }
        let delta = tzip_rag::diff(&prev, &all_chunks);
        let (added, removed, unchanged) = delta.counts();
        if !args.quiet {
            eprintln!(
                "tzip chunk --incremental: added={} removed={} unchanged={}",
                added, removed, unchanged
            );
        }
        Some(IncrementalDeltaHeader {
            added,
            removed,
            unchanged,
            removed_ids: delta.removed,
        })
    } else {
        None
    };

    // Build the run header.
    let header = RunHeader {
        schema: "tzip-chunks",
        version: "v1",
        produced_at: chrono::Utc::now().to_rfc3339(),
        archive_ref: match &archive_ref {
            ArchiveRef::Ca { sha256_hex } => format!("ca:{sha256_hex}"),
            ArchiveRef::Path { path } => format!("path:{path}"),
            ArchiveRef::Url { url } => format!("url:{url}"),
        },
        source_archive_sha256: source_sha.clone(),
        args: json!({
            "format": args.format,
            "chunk_size": args.chunk_size,
            "chunk_overlap": args.chunk_overlap,
            "include": args.include,
            "exclude": args.exclude,
            "pdf_pages": args.pdf_pages,
            "with_manifest": args.with_manifest,
            "incremental": args.incremental,
        }),
        tzip_version: env!("CARGO_PKG_VERSION"),
        chunking_params_hash: params_hash,
        incremental_delta,
    };

    if args.with_manifest {
        inject_sidecar_into_archive(&args.archive, &header, &all_chunks, args.quiet)?;
    } else {
        emit_jsonl(&args.output, &header, &all_chunks)?;
    }

    if !args.quiet {
        let skipped_note = if skipped_pdfs.is_empty() {
            String::new()
        } else {
            format!(" (skipped {} PDFs with no extractable text)", skipped_pdfs.len())
        };
        eprintln!(
            "tzip chunk: {} chunks across {} entries{}{}",
            all_chunks.len(),
            names.len(),
            if args.with_manifest { " (injected as .tzip/chunks.v1.jsonl)" } else { "" },
            skipped_note,
        );
    }
    Ok(())
}

/// Emit JSONL to `output` (or stdout on `None`). Header first,
/// chunks follow in the order supplied.
fn emit_jsonl(output: &Option<PathBuf>, header: &RunHeader, chunks: &[Chunk]) -> Result<()> {
    let mut w: Box<dyn Write> = match output {
        Some(p) => Box::new(BufWriter::new(
            File::create(p).with_context(|| format!("create --output {}", p.display()))?,
        )),
        None => Box::new(BufWriter::new(io::stdout())),
    };
    serde_json::to_writer(&mut w, header)?;
    writeln!(w)?;
    for c in chunks {
        serde_json::to_writer(&mut w, c)?;
        writeln!(w)?;
    }
    w.flush()?;
    Ok(())
}

/// Stage the JSONL as `.tzip/chunks.v1.jsonl` and invoke
/// `update_remote_sidecar::inject_sidecar_via_update` so it lands as
/// a real entry in the archive. Dispatches across local / `s3://` /
/// `http(s)://` by URL scheme — #265 broadened this past the
/// local-only increment-1 path.
fn inject_sidecar_into_archive(
    archive: &str,
    header: &RunHeader,
    chunks: &[Chunk],
    quiet: bool,
) -> Result<()> {
    let stage = tempfile::tempdir().context("stage --with-manifest sidecar")?;
    let sidecar_dir = stage.path().join(".tzip");
    fs::create_dir_all(&sidecar_dir)?;
    let sidecar_path = sidecar_dir.join("chunks.v1.jsonl");
    {
        let mut w = BufWriter::new(File::create(&sidecar_path)?);
        serde_json::to_writer(&mut w, header)?;
        writeln!(w)?;
        for c in chunks {
            serde_json::to_writer(&mut w, c)?;
            writeln!(w)?;
        }
        w.flush()?;
    }
    crate::update_remote_sidecar::inject_sidecar_via_update(
        archive,
        stage.path(),
        &[CHUNKS_SIDECAR_NAME],
        quiet,
    )
    .with_context(|| format!("inject {CHUNKS_SIDECAR_NAME} into {archive}"))?;
    Ok(())
}

/// Build the `ArchiveRef` + (optional) pre-SHA for a given archive
/// spec. Local paths get a computed SHA-256; remote URLs stay in
/// `url:` form so we don't have to stream a possibly-huge object just
/// to label URIs.
fn resolve_archive_ref(spec: &str) -> Result<(ArchiveRef, Option<String>)> {
    if spec.starts_with("s3://") || spec.starts_with("http://") || spec.starts_with("https://") {
        return Ok((ArchiveRef::Url { url: spec.to_string() }, None));
    }
    // Local path.
    let path = Path::new(spec);
    let sha_hex = sha256_of_file(path)
        .with_context(|| format!("compute SHA-256 of local archive {}", path.display()))?;
    Ok((
        ArchiveRef::Ca { sha256_hex: sha_hex.clone() },
        Some(sha_hex),
    ))
}

fn sha256_of_file(path: &Path) -> Result<String> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

/// Decompress one entry fully into memory. Fine for the chunker's
/// expected input size (text + PDF entries typically ≤10 MB); larger
/// corpora should chunk at ingest time rather than retro-fit.
fn decompress_entry(
    arch: &mut crate::zipreader::Archive,
    idx: usize,
    identities: Option<&[crate::pqc::HybridIdentity]>,
) -> Result<Vec<u8>> {
    let mut buf: Vec<u8> = Vec::new();
    arch.stream_entry_to_with_identities(idx, None, identities, &mut buf)
        .with_context(|| format!("decompress entry {idx}"))?;
    Ok(buf)
}

/// Read the archive's existing `.tzip/chunks.v1.jsonl` sidecar — the
/// prior state `--incremental` diffs against. Returns the prior
/// sidecar's `chunking_params_hash` (or `None` on a sidecar written
/// before the field existed) alongside the chunks. Absent sidecar
/// returns an empty vec + `None` (first-time incremental run against
/// a fresh archive is a legitimate case, treated as "everything
/// added"). The params-hash enables `--incremental`'s guard against
/// silent re-chunk with changed boundary parameters. #303.
pub(crate) fn read_existing_chunks_sidecar_with_params(
    arch: &mut crate::zipreader::Archive,
    identities: Option<&[crate::pqc::HybridIdentity]>,
) -> Result<(Option<String>, Vec<Chunk>)> {
    let idx = match arch.iter_entries().position(|e| e.name == CHUNKS_SIDECAR_NAME) {
        Some(i) => i,
        None => return Ok((None, Vec::new())),
    };
    let bytes = decompress_entry(arch, idx, identities)?;
    let text = std::str::from_utf8(&bytes)
        .context("prior chunks sidecar is not valid UTF-8")?;
    let mut lines = text.lines();
    // First line is the run header. Validate `schema` + `version`
    // before trusting the rest of the file — a future v2 sidecar read
    // through a v1 incremental merge would silently lose chunks. #301.
    // `RunHeader` uses `&'static str` for schema/version so we can't
    // deserialize borrowed strs from `bytes`; peek as JSON Value.
    let header_line = lines
        .next()
        .ok_or_else(|| anyhow::anyhow!("prior chunks sidecar is empty — no run header"))?;
    let header_val: serde_json::Value = serde_json::from_str(header_line)
        .context("parse prior chunks sidecar run header")?;
    let header_schema = header_val
        .get("schema")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if header_schema != "tzip-chunks" {
        bail!(
            "prior {CHUNKS_SIDECAR_NAME} has schema={:?}, expected \"tzip-chunks\"",
            header_schema
        );
    }
    let header_version = header_val
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if header_version != "v1" {
        bail!(
            "prior {CHUNKS_SIDECAR_NAME} was written with version={:?} but this \
             tzip supports \"v1\" — upgrade tzip to read it",
            header_version
        );
    }
    // `chunking_params_hash` is Some on sidecars written by tzip
    // post-#303, None on older ones (we still trust-but-warn there —
    // only post-#303 sidecars can be guard-checked).
    let prior_params = header_val
        .get("chunking_params_hash")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let mut out = Vec::new();
    for (lineno, line) in lines.enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let c: Chunk = serde_json::from_str(line).with_context(|| {
            format!("parse chunk line {} of prior sidecar", lineno + 2)
        })?;
        out.push(c);
    }
    Ok((prior_params, out))
}

/// PDF chunking path. Uses lopdf (via `pdf_fulltext::extract_pages`,
/// gated on `pdf-metadata` which the `rag` feature now requires) to
/// pull per-page text, then hands the page list to tzip-rag's PDF
/// chunker. Returns an empty Vec when the PDF yields no text — the
/// caller skips the entry with a warning. We deliberately do NOT
/// fall back to chunking the raw PDF container bytes: those are
/// FlateDecode streams, xref tables and font widths which pollute
/// downstream embeddings. See #296 for the before/after cluster
/// quality evidence.
fn chunk_pdf_entry(bytes: &[u8], cfg: &ChunkConfig) -> Result<Vec<tzip_rag::RawChunk>> {
    use tzip_rag::chunk::pdf;
    let mut pairs = crate::pdf_fulltext::extract_pages(bytes).unwrap_or_default();
    pairs.sort_by_key(|(p, _)| *p);
    let max_page = pairs.last().map(|(p, _)| *p).unwrap_or(0);
    let mut pages: Vec<String> = vec![String::new(); max_page as usize];
    for (p, text) in pairs {
        if p > 0 {
            pages[(p as usize) - 1] = text;
        }
    }
    if pages.iter().all(|s| s.is_empty()) {
        return Ok(Vec::new());
    }
    if cfg.pdf_pages {
        Ok(pdf::chunk_per_page(&pages))
    } else {
        Ok(pdf::chunk_concat(&pages, cfg.chunk_size, cfg.chunk_overlap))
    }
}
