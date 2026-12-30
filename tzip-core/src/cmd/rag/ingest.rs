//! `tzip rag-ingest ARCHIVE` — one-shot RAG pipeline orchestrator (#305).
//!
//! Runs chunk → embed → cluster against a signed, hardened sidecar
//! archive (post-#304 schema+version + signature verification).
//! Each stage respects its own `--incremental` semantics, so a
//! re-run on an unchanged archive is a no-op at each layer.
//!
//! Scope today: chunk, embed, cluster. Classify (needs a labels
//! file) and graphrag (needs an LLM endpoint) are follow-ups —
//! both exist as standalone subcommands; users who need them in
//! the pipeline can shell them in after.
//!
//! Signature verification is done ONCE up front. Downstream stages
//! receive `--no-verify` so they don't redundantly re-verify the
//! same archive four times.

#![cfg(feature = "rag")]

use anyhow::{Context, Result};
use clap::Args;
use std::path::PathBuf;

use crate::chunk_cmd::{ChunkArgs, ChunkFormatArg};
use crate::cluster_cmd::{ClusterArgs, LabelViaArg};
use crate::embed_cmd::{EmbedArgs, EmbedderKindArg, StoreKindArg};

/// `tzip rag-ingest ARCHIVE` — run chunk → embed → cluster.
#[derive(Args, Debug)]
pub struct RagIngestArgs {
    /// Archive to ingest. Local path, `http(s)://…`, or `s3://bucket/key`.
    pub archive: String,

    // ── Stage selection ────────────────────────────────────────────
    /// Skip the chunk stage (reuse existing `.tzip/chunks.v1.jsonl`).
    #[arg(long)]
    pub skip_chunk: bool,

    /// Skip the embed stage (reuse existing `.tzip/vectors.v1.parquet`).
    #[arg(long)]
    pub skip_embed: bool,

    /// Skip the cluster stage.
    #[arg(long)]
    pub skip_cluster: bool,

    // ── Chunk knobs ────────────────────────────────────────────────
    /// Chunking strategy. `auto` picks by entry extension.
    #[arg(long, value_enum, default_value = "auto")]
    pub format: ChunkFormatArg,

    #[arg(long, default_value_t = 512)]
    pub chunk_size: usize,

    #[arg(long, default_value_t = 64)]
    pub chunk_overlap: usize,

    /// For PDFs, emit one chunk per page.
    #[arg(long)]
    pub pdf_pages: bool,

    // ── Embed knobs ────────────────────────────────────────────────
    /// Embedding backend. `mock` is deterministic and useful for
    /// smoke tests; `local` uses the bundled BGE-small model (needs
    /// the `rag-local-embed` feature); `api` posts to an
    /// OpenAI-compatible endpoint.
    #[arg(long, value_enum, default_value = "mock")]
    pub embedder: EmbedderKindArg,

    #[arg(long = "api-url")]
    pub api_url: Option<String>,

    #[arg(long = "api-model")]
    pub api_model: Option<String>,

    #[arg(long = "api-key-env")]
    pub api_key_env: Option<String>,

    #[arg(long = "api-timeout-secs", default_value_t = 60)]
    pub api_timeout_secs: u64,

    #[arg(long = "batch-size", default_value_t = 32)]
    pub batch_size: usize,

    // ── Cluster knobs ──────────────────────────────────────────────
    /// Number of clusters.
    #[arg(long, default_value_t = 8)]
    pub k: usize,

    // ── Shared ─────────────────────────────────────────────────────
    #[arg(long)]
    pub identity: Vec<PathBuf>,

    #[arg(long = "no-verify")]
    pub no_verify: bool,

    #[arg(long = "signer")]
    pub signers: Vec<PathBuf>,

    #[arg(short = 'q', long)]
    pub quiet: bool,
}

pub fn run(args: RagIngestArgs) -> Result<()> {
    // Verify once; pass --no-verify to downstream stages so they
    // don't re-walk the archive just to re-check the signature.
    if !args.no_verify {
        crate::resolve_cmd::verify_signature_public(&args.archive, &args.signers)
            .with_context(|| {
                format!(
                    "verify signature on {} (pass --no-verify to skip)",
                    args.archive
                )
            })?;
    }

    let total = std::time::Instant::now();
    let mut stages_run: Vec<(&'static str, f64)> = Vec::new();

    if !args.skip_chunk {
        let t = std::time::Instant::now();
        if !args.quiet {
            eprintln!("tzip rag-ingest: [1/3] chunk");
        }
        crate::chunk_cmd::run(ChunkArgs {
            archive: args.archive.clone(),
            output: None,
            format: args.format,
            chunk_size: args.chunk_size,
            chunk_overlap: args.chunk_overlap,
            include: Vec::new(),
            exclude: Vec::new(),
            pdf_pages: args.pdf_pages,
            with_manifest: true,
            identity: args.identity.clone(),
            no_verify: true,
            signers: Vec::new(),
            quiet: args.quiet,
            incremental: true,
            force: false,
        })
        .context("rag-ingest: chunk stage failed")?;
        stages_run.push(("chunk", t.elapsed().as_secs_f64()));
    }

    if !args.skip_embed {
        let t = std::time::Instant::now();
        if !args.quiet {
            eprintln!("tzip rag-ingest: [2/3] embed");
        }
        crate::embed_cmd::run(EmbedArgs {
            archive: args.archive.clone(),
            output: None,
            with_manifest: true,
            chunks_jsonl: None,
            format: args.format,
            chunk_size: args.chunk_size,
            chunk_overlap: args.chunk_overlap,
            include: Vec::new(),
            exclude: Vec::new(),
            pdf_pages: args.pdf_pages,
            identity: args.identity.clone(),
            no_verify: true,
            signers: Vec::new(),
            embedder: args.embedder,
            api_url: args.api_url.clone(),
            api_model: args.api_model.clone(),
            api_key_env: args.api_key_env.clone(),
            api_timeout_secs: args.api_timeout_secs,
            batch_size: args.batch_size,
            quiet: args.quiet,
            incremental: true,
            store: StoreKindArg::Parquet,
        })
        .context("rag-ingest: embed stage failed")?;
        stages_run.push(("embed", t.elapsed().as_secs_f64()));
    }

    if !args.skip_cluster {
        let t = std::time::Instant::now();
        if !args.quiet {
            eprintln!("tzip rag-ingest: [3/3] cluster");
        }
        crate::cluster_cmd::run(ClusterArgs {
            archive: args.archive.clone(),
            k: args.k,
            max_iters: 100,
            seed: 0,
            label_via: LabelViaArg::None,
            llm_top_n_per_cluster: 5,
            llm_url: None,
            llm_model: None,
            llm_api_key_env: None,
            llm_timeout_secs: 60,
            with_manifest: true,
            output_dir: None,
            identity: args.identity.clone(),
            no_verify: true,
            signers: Vec::new(),
            quiet: args.quiet,
        })
        .context("rag-ingest: cluster stage failed")?;
        stages_run.push(("cluster", t.elapsed().as_secs_f64()));
    }

    if !args.quiet {
        let parts: Vec<String> = stages_run
            .iter()
            .map(|(s, t)| format!("{}={:.1}s", s, t))
            .collect();
        eprintln!(
            "tzip rag-ingest: done in {:.1}s — {}",
            total.elapsed().as_secs_f64(),
            parts.join(" "),
        );
    }
    Ok(())
}
