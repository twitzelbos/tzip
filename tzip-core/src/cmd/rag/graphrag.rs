//! `tzip graphrag` — bolt-on wrapper around Microsoft's open-source
//! Python GraphRAG CLI (`pip install graphrag`). Produces knowledge
//! graph sidecars inside a tzip archive, each row carrying a `source`
//! tzip:// URI that cites back to the original source chunks.
//!
//! We do NOT port GraphRAG to Rust — the wall-clock cost is LLM API
//! round-trips (entity / relationship / community extraction), and the
//! Python glue is thin. We shell out to the upstream `graphrag`
//! binary, stage inputs from the archive's `.tzip/chunks.v1.jsonl`
//! sidecar, drive a run with a tailored settings.yaml, re-pack the
//! output parquets as `.tzip/graphrag/*.v1.parquet` sidecars with
//! provenance URIs on `text_units`.
//!
//! ## Scope today
//!
//! One subsubcommand: `tzip graphrag ingest ARCHIVE --llm-url …
//! --llm-model …`. Query is a later increment.
//!
//! The upstream `graphrag` CLI is NOT a build/runtime dependency of
//! this crate — operators install it themselves (`pip install
//! graphrag`). We invoke it as a subprocess; if it's missing from
//! PATH `tzip graphrag ingest` bails with a clear error.

#![cfg(feature = "rag")]

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use std::path::PathBuf;

/// `tzip graphrag …` top-level — currently one subcommand.
#[derive(Args, Debug)]
pub struct GraphragArgs {
    #[command(subcommand)]
    pub cmd: GraphragCmd,
}

#[derive(Subcommand, Debug)]
pub enum GraphragCmd {
    /// Build knowledge-graph sidecars from the archive's chunks.v1.jsonl
    /// manifest. Requires an OpenAI-compatible LLM endpoint.
    Ingest(GraphragIngestArgs),
}

/// `tzip graphrag ingest ARCHIVE --llm-url … --llm-model …`
#[derive(Args, Debug)]
pub struct GraphragIngestArgs {
    /// Archive to augment. Local path only in this increment — remote
    /// (s3://, http(s)://) sidecar injection is tracked as a follow-up.
    pub archive: String,

    /// OpenAI-compatible completion endpoint base URL. Example for
    /// vanilla OpenAI: `https://api.openai.com/v1`. The upstream
    /// GraphRAG client appends `/chat/completions` et al. itself.
    #[arg(long = "llm-url")]
    pub llm_url: String,

    /// Completion model identifier. Required — no default; costs vary
    /// wildly between models and we won't guess.
    #[arg(long = "llm-model")]
    pub llm_model: String,

    /// Env var holding the API key. Defaults to `GRAPHRAG_API_KEY` to
    /// match upstream; override with e.g. `--llm-api-key-env
    /// OPENAI_API_KEY` for a custom deployment.
    #[arg(long = "llm-api-key-env", default_value = "GRAPHRAG_API_KEY")]
    pub llm_api_key_env: String,

    /// Embedding endpoint base URL. Defaults to `--llm-url` (most
    /// OpenAI-compatible providers expose both on the same base).
    #[arg(long = "embed-url")]
    pub embed_url: Option<String>,

    /// Embedding model identifier. Defaults to
    /// `text-embedding-3-small` (standard OpenAI-compatible default).
    /// Only used by upstream GraphRAG's own vector-store workflow —
    /// not our `.tzip/vectors.v1.parquet` sidecar.
    #[arg(long = "embed-model", default_value = "text-embedding-3-small")]
    pub embed_model: String,

    /// Path to the upstream `graphrag` binary. Defaults to looking it
    /// up on PATH. Override for pinned installs, pyenv-managed
    /// environments, or test stubs.
    #[arg(long = "graphrag-bin", default_value = "graphrag")]
    pub graphrag_bin: String,

    /// Staging directory for the GraphRAG pipeline. Defaults to a
    /// fresh tempdir deleted on success. Provide one to keep the
    /// pipeline's intermediates around — essential when debugging a
    /// failed run.
    #[arg(long = "staging-dir")]
    pub staging_dir: Option<PathBuf>,

    /// Keep the staging directory on success. Implies that
    /// `--staging-dir` was effectively chosen (we don't delete).
    #[arg(long = "keep-staging")]
    pub keep_staging: bool,

    /// Write the sidecars into the archive via `tzip u` update. On by
    /// default; pass `--no-with-manifest` to emit sidecars into the
    /// staging dir only (useful for inspection without touching the
    /// archive).
    #[arg(
        long = "with-manifest",
        default_value_t = true,
        action = clap::ArgAction::Set
    )]
    pub with_manifest: bool,

    /// PQC identity file(s) for encrypted archives. Mirrors the shape
    /// used by `tzip chunk --identity` and `tzip embed --identity`.
    #[arg(long)]
    pub identity: Vec<PathBuf>,

    /// Quiet: suppress our own progress stderr. GraphRAG's own
    /// stderr still streams through (it's the operator's only
    /// visibility into a long-running LLM pipeline).
    #[arg(short = 'q', long)]
    pub quiet: bool,

    /// Skip the LLM-driven ingest when the archive's current chunks
    /// set exactly matches the chunks that fed the prior
    /// `tzip graphrag ingest` run (determined via
    /// `.tzip/graphrag/documents.v1.parquet`). On any chunk-set
    /// delta, bail with a clear message — merging into existing
    /// entities/relationships/communities requires a schema-aware
    /// merge the current increment doesn't yet implement. When no
    /// prior sidecar exists, falls through to a full ingest with a
    /// `no prior sidecar` note.
    #[arg(long)]
    pub incremental: bool,
}

/// Entry point — dispatches on the subsubcommand.
pub fn run(args: GraphragArgs) -> Result<()> {
    match args.cmd {
        GraphragCmd::Ingest(a) => run_ingest(a),
    }
}

fn run_ingest(args: GraphragIngestArgs) -> Result<()> {
    // Early input validation — fail fast before any staging work.
    if args.archive.starts_with("s3://")
        || args.archive.starts_with("http://")
        || args.archive.starts_with("https://")
    {
        bail!(
            "tzip graphrag ingest: remote archives ({}) are not supported in increment 3; \
             download the archive first, then re-upload after ingest. Tracked as a follow-up \
             to #257/#258.",
            args.archive
        );
    }
    if args.llm_model.trim().is_empty() {
        bail!("tzip graphrag ingest: --llm-model must be a non-empty model identifier");
    }
    if args.llm_url.trim().is_empty() {
        bail!("tzip graphrag ingest: --llm-url must be a non-empty URL");
    }

    // Prove the graphrag binary resolves BEFORE building the staging
    // dir — if it's missing the operator needs a `pip install graphrag`,
    // not a polished error after we've materialised 1k chunks on disk.
    tzip_rag::graphrag::resolve_graphrag_bin(&args.graphrag_bin).with_context(|| {
        format!(
            "tzip graphrag ingest: locating --graphrag-bin {}",
            args.graphrag_bin
        )
    })?;

    // Load the chunks sidecar. If missing, tell the operator exactly
    // how to make it.
    let chunks_path = extract_chunks_sidecar_to_tmp(&args.archive, &args.identity)?;
    let (header, chunks) = tzip_rag::graphrag::load_chunks_manifest(&chunks_path)
        .with_context(|| format!("tzip graphrag ingest: read chunks sidecar at {}", chunks_path.display()))?;

    if chunks.is_empty() {
        bail!(
            "tzip graphrag ingest: .tzip/chunks.v1.jsonl in {} has 0 chunks — nothing to ingest",
            args.archive
        );
    }

    if !args.quiet {
        eprintln!(
            "tzip graphrag: {} chunks staged from {}",
            chunks.len(),
            args.archive
        );
    }

    if args.incremental {
        match read_prior_graphrag_chunk_ids(&args.archive, &args.identity)? {
            None => {
                if !args.quiet {
                    eprintln!(
                        "tzip graphrag --incremental: no prior graphrag sidecar in {}; \
                         running full ingest",
                        args.archive
                    );
                }
                // fall through to the full-ingest path below
            }
            Some(prior_ids) => {
                let current_ids: std::collections::HashSet<String> =
                    chunks.iter().map(|c| c.chunk_id.clone()).collect();
                let added = current_ids.difference(&prior_ids).count();
                let removed = prior_ids.difference(&current_ids).count();
                if added == 0 && removed == 0 {
                    if !args.quiet {
                        eprintln!(
                            "tzip graphrag --incremental: no chunk-set changes \
                             ({} chunks match prior run); skipping LLM calls",
                            current_ids.len()
                        );
                    }
                    return Ok(());
                }
                bail!(
                    "tzip graphrag --incremental: chunk-set drift detected \
                     (added={added}, removed={removed}). Merging into existing \
                     entities/relationships/communities requires a schema-aware \
                     merge that is not yet implemented. Re-run without \
                     --incremental to rebuild the graphrag sidecars from scratch."
                );
            }
        }
    }

    // Stage the pipeline: write per-chunk .txt inputs + settings.yaml
    // + prompts (via upstream `graphrag init`). The staging dir either
    // comes from the operator (persistent) or a fresh tempdir
    // (cleaned on success unless --keep-staging).
    let staging_root = materialise_staging_dir(&args)?;
    let staging_path = staging_root.path().to_path_buf();

    let config = tzip_rag::graphrag::StageConfig {
        llm_url: args.llm_url.clone(),
        llm_model: args.llm_model.clone(),
        llm_api_key_env: args.llm_api_key_env.clone(),
        embed_url: args.embed_url.clone().unwrap_or_else(|| args.llm_url.clone()),
        embed_model: args.embed_model.clone(),
    };
    tzip_rag::graphrag::stage(&staging_path, &chunks, &config)
        .context("tzip graphrag ingest: stage pipeline inputs")?;

    // Run the pipeline. Streams stderr live with a `tzip graphrag:`
    // line prefix so operators know which output is ours.
    tzip_rag::graphrag::run_index(&staging_path, &args.graphrag_bin, &args.llm_api_key_env)
        .context("tzip graphrag ingest: graphrag index invocation")?;

    // Collect + rewrite artifacts, then inject.
    let artifacts_dir = staging_path.join("output");
    let rewritten = tzip_rag::graphrag::rewrite_artifacts(
        &artifacts_dir,
        &chunks,
        header.archive_ref.as_deref(),
    )
    .context("tzip graphrag ingest: rewrite artifacts with tzip:// URIs")?;

    if args.with_manifest {
        inject_graphrag_sidecars(&args.archive, &rewritten, args.quiet)?;
    } else if !args.quiet {
        eprintln!(
            "tzip graphrag: {} sidecars written to {} (not injected — pass --with-manifest)",
            rewritten.len(),
            artifacts_dir.display()
        );
    }

    if !args.quiet {
        eprintln!(
            "tzip graphrag: ingest complete ({} sidecars{})",
            rewritten.len(),
            if args.with_manifest {
                " injected into archive"
            } else {
                ""
            }
        );
    }

    // On success, drop the tempdir (Rc keeps it around). With
    // --keep-staging we have an owned PathBuf and never delete.
    staging_root.persist_if_kept();

    Ok(())
}

// ── Chunks sidecar extraction ──────────────────────────────────────────────

/// Pulls `.tzip/chunks.v1.jsonl` out of the archive into a tempfile.
/// Separate function so the rest of `run_ingest` can stay backend-
/// agnostic — all the archive-read / PQC-decrypt machinery lives in
/// `tzip-core` where it already has the pdf / crypto features wired.
fn extract_chunks_sidecar_to_tmp(
    archive: &str,
    identity: &[PathBuf],
) -> Result<PathBuf> {
    use crate::reader;

    let opened = reader::open_archive(archive)
        .with_context(|| format!("tzip graphrag ingest: open archive {archive}"))?;
    let mut arch = opened.into_archive();

    let identities: Vec<crate::pqc::HybridIdentity> = identity
        .iter()
        .map(|p| crate::pqc::read_hybrid_priv_file(p))
        .collect::<Result<_>>()
        .context("tzip graphrag ingest: load --identity key(s)")?;

    let sidecar = ".tzip/chunks.v1.jsonl";
    let entry_ids: Vec<usize> = arch
        .iter_entries()
        .enumerate()
        .filter(|(_, e)| e.name == sidecar)
        .map(|(i, _)| i)
        .collect();

    if entry_ids.is_empty() {
        bail!(
            "tzip graphrag ingest: {archive} has no `{sidecar}` — \
             run `tzip chunk --with-manifest {archive}` first"
        );
    }

    let tmp = tempfile::Builder::new()
        .prefix("tzip-graphrag-chunks-")
        .suffix(".jsonl")
        .tempfile()
        .context("tzip graphrag ingest: create tempfile for chunks sidecar")?;

    // Take the last one — mirrors how `tzip cat` resolves name
    // collisions (later entries shadow earlier ones).
    let entry_idx = *entry_ids.last().unwrap();
    let identities_opt: Option<&[crate::pqc::HybridIdentity]> = if identities.is_empty() {
        None
    } else {
        Some(&identities)
    };
    let mut bytes: Vec<u8> = Vec::new();
    arch.stream_entry_to_with_identities(entry_idx, None, identities_opt, &mut bytes)
        .context("tzip graphrag ingest: decompress chunks sidecar")?;

    std::fs::write(tmp.path(), &bytes)
        .context("tzip graphrag ingest: write chunks sidecar tempfile")?;

    tmp.into_temp_path().keep().context("tzip graphrag ingest: persist chunks tempfile")
}

// ── Staging dir lifecycle ──────────────────────────────────────────────────

/// Thin wrapper over either a `tempfile::TempDir` (auto-cleaned) or a
/// persistent `PathBuf` the operator supplied. Exists because the
/// `tempfile` crate's `TempDir` is move-only but we need to borrow
/// the path across many calls. The `persist_if_kept` method keeps the
/// dir on disk when `--keep-staging` is set.
struct StagingRoot {
    kind: StagingKind,
}

enum StagingKind {
    Owned(PathBuf),
    Temp(tempfile::TempDir),
}

impl StagingRoot {
    fn path(&self) -> &std::path::Path {
        match &self.kind {
            StagingKind::Owned(p) => p.as_path(),
            StagingKind::Temp(t) => t.path(),
        }
    }

    fn persist_if_kept(self) {
        if let StagingKind::Temp(t) = self.kind {
            // Dropping `t` deletes the dir. Nothing to do when caller
            // didn't ask to keep it.
            drop(t);
        }
    }
}

fn materialise_staging_dir(args: &GraphragIngestArgs) -> Result<StagingRoot> {
    if let Some(p) = &args.staging_dir {
        std::fs::create_dir_all(p)
            .with_context(|| format!("tzip graphrag ingest: create --staging-dir {}", p.display()))?;
        Ok(StagingRoot {
            kind: StagingKind::Owned(p.clone()),
        })
    } else if args.keep_staging {
        // Operator asked to keep the staging dir but didn't name one —
        // mint a stable path under the system tmpdir (NOT auto-deleted).
        let dir = std::env::temp_dir().join(format!(
            "tzip-graphrag-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("tzip graphrag ingest: create staging dir {}", dir.display()))?;
        if !args.quiet {
            eprintln!("tzip graphrag: --keep-staging; dir at {}", dir.display());
        }
        Ok(StagingRoot {
            kind: StagingKind::Owned(dir),
        })
    } else {
        let t = tempfile::Builder::new()
            .prefix("tzip-graphrag-")
            .tempdir()
            .context("tzip graphrag ingest: create staging tempdir")?;
        Ok(StagingRoot {
            kind: StagingKind::Temp(t),
        })
    }
}

// ── Sidecar injection ──────────────────────────────────────────────────────

/// Writes each rewritten parquet into the archive at
/// `.tzip/graphrag/<name>.v1.parquet`. Mirrors the `tzip chunk
/// --with-manifest` and `tzip embed --with-manifest` staging dance:
/// materialise files under a staging-dir root, then route through
/// `update::run_update` with `with_empty_archive_prefix` so the
/// staging basename doesn't show up in archive entry names.
fn inject_graphrag_sidecars(
    archive: &str,
    rewritten: &[tzip_rag::graphrag::RewrittenArtifact],
    quiet: bool,
) -> Result<()> {
    let archive_path = PathBuf::from(archive);
    let stage = tempfile::tempdir()
        .context("tzip graphrag ingest: stage --with-manifest sidecars")?;
    let graphrag_dir = stage.path().join(".tzip").join("graphrag");
    std::fs::create_dir_all(&graphrag_dir)
        .context("tzip graphrag ingest: create staging .tzip/graphrag dir")?;

    for art in rewritten {
        let dest = graphrag_dir.join(format!("{}.v1.parquet", art.name));
        std::fs::write(&dest, &art.parquet_bytes)
            .with_context(|| format!("tzip graphrag ingest: write staged sidecar {}", dest.display()))?;
    }

    let opts = graphrag_update_options(archive_path, stage.path().to_path_buf(), quiet)?;
    crate::walker::with_empty_archive_prefix(|| crate::update::run_update(opts))
        .context("tzip graphrag ingest: inject sidecars via update")?;

    Ok(())
}

fn graphrag_update_options(
    archive: PathBuf,
    staging: PathBuf,
    quiet: bool,
) -> Result<Options> {
    let cpu_jobs = num_cpus::get_physical().max(1);
    Ok(Options {
        archive,
        paths: vec![staging],
        method: crate::method::Method::Deflate,
        level: 6,
        cpu_jobs,
        read_jobs: 2,
        walk_jobs: cpu_jobs.clamp(1, 4),
        password: None,
        sort: false,
        exclude: vec![],
        quiet,
        verbose: false,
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
        basename_only: true,
        user_flags: crate::options::UserSetFlags::default(),
        update: true,
        delete: vec![],
        resume_upload_id: None,
        verify_resume: false,
        atomic: true,
        write_md5: false,
        write_sha256: false,
        index_names: false,
        index_terms: vec![],
        facet: vec![],
        write_columnar: None,
        strict_columnar: false,
        pdf_recompress: false,
        pdf_metadata: false,
        content_addressed: false,
        pdf_fulltext: false,
        recipients: vec![],
        pqc_recipient_overrides: std::collections::HashMap::new(),
        rewrap: false,
        pqc_rewrap_identities: vec![],
    })
}

use crate::options::Options;

/// Read the chunk_ids column from the archive's prior
/// `.tzip/graphrag/documents.v1.parquet`. Returns `Ok(None)` when no
/// such sidecar exists (first-time incremental run). The documents
/// parquet's `title` column was staged as `<chunk_id>.txt`, which
/// `read_chunk_ids_from_documents_bytes` strips.
fn read_prior_graphrag_chunk_ids(
    archive: &str,
    identity: &[PathBuf],
) -> Result<Option<std::collections::HashSet<String>>> {
    use crate::reader;

    let opened = reader::open_archive(archive)
        .with_context(|| format!("tzip graphrag --incremental: open archive {archive}"))?;
    let mut arch = opened.into_archive();

    let sidecar = ".tzip/graphrag/documents.v1.parquet";
    let idx = match arch.iter_entries().position(|e| e.name == sidecar) {
        Some(i) => i,
        None => return Ok(None),
    };

    let identities: Vec<crate::pqc::HybridIdentity> = identity
        .iter()
        .map(|p| crate::pqc::read_hybrid_priv_file(p))
        .collect::<Result<_>>()
        .context("tzip graphrag --incremental: load --identity key(s)")?;
    let identities_opt: Option<&[crate::pqc::HybridIdentity]> =
        if identities.is_empty() { None } else { Some(&identities) };

    let mut bytes: Vec<u8> = Vec::new();
    arch.stream_entry_to_with_identities(idx, None, identities_opt, &mut bytes)
        .context("tzip graphrag --incremental: decompress prior documents sidecar")?;

    let ids = tzip_rag::graphrag::read_chunk_ids_from_documents_bytes(&bytes)
        .context("tzip graphrag --incremental: parse prior documents parquet")?;
    Ok(Some(ids))
}
