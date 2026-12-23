//! `tzip ask` — hybrid retrieval over a tzip archive's RAG sidecars.
//!
//! (Named `ask` to avoid colliding with the pre-existing `tzip ask`
//! inverted-index subcommand. Semantically: embed the query, score
//! candidate chunks, optionally expand through the knowledge graph.)
//!
//! Reads `.tzip/vectors.v1.parquet` (and, when present,
//! `.tzip/graphrag/*.v1.parquet`), embeds the query under the same
//! embedder the vectors sidecar was built with, scores by cosine
//! similarity, optionally expands via the graph, and prints ranked
//! results with full `tzip://` citations.
//!
//! Signature verification mirrors `tzip resolve`: `.tzip/sig.v1` is
//! checked by default; pass `--no-verify` to skip, or `--signer` to
//! demand an ML-DSA-65 signature match.
//!
//! Embedder selection must agree with the sidecar. `tzip ask` reads
//! `tzip.model` from the vectors parquet's file metadata and refuses to
//! proceed when the caller-specified embedder yields a different model
//! identifier — mismatched embedders silently return garbage.

#![cfg(feature = "rag")]

use anyhow::{bail, Context, Result};
use clap::Args;
use std::collections::HashMap;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;

use tzip_rag::{
    format_jsonl, format_text, graphrag::GRAPHRAG_ARTIFACT_NAMES, rank, ApiEmbedder, Embedder,
    GraphIndex, MockEmbedder, RankConfig, RetrievalMode, TextFormatOpts, VectorIndex,
};

use crate::embed_cmd::{EmbedderKindArg, VECTORS_SIDECAR_NAME};
use crate::reader;

/// `tzip ask ARCHIVE "query text" [--mode hybrid] [--top-k 10] …`
#[derive(Args, Debug)]
pub struct AskArgs {
    /// Archive to query. Local path, `http(s)://…`, or `s3://bucket/key`.
    pub archive: String,

    /// Query text. Used both as the embedding input and as the fuzzy
    /// title match against graph entities.
    pub query: String,

    /// Retrieval mode. `hybrid` (default) unions vector + graph hits
    /// and boosts those surfaced by both paths. `vector` is ANN only;
    /// `graph` is entity-driven only (no vector scoring).
    #[arg(long, value_enum, default_value = "hybrid")]
    pub mode: AskModeArg,

    /// Maximum results to return.
    #[arg(long = "top-k", default_value_t = 10)]
    pub top_k: usize,

    /// Cosine similarity floor. Hits below this are dropped from the
    /// vector side. Range: [-1.0, 1.0].
    #[arg(long = "min-score", default_value_t = 0.0)]
    pub min_score: f32,

    /// Score added to a vector hit whose chunk also appears in the
    /// graph ego-net. Also the baseline score for pure-graph hits.
    #[arg(long = "graph-boost", default_value_t = 0.3)]
    pub graph_boost: f32,

    /// BFS depth for graph ego-net expansion around matched entities.
    #[arg(long = "ego-depth", default_value_t = 1)]
    pub ego_depth: u32,

    /// Output format.
    #[arg(long, value_enum, default_value = "text")]
    pub format: OutputFormatArg,

    /// Suppress ANSI color in text output. Automatic when output is
    /// redirected (not a TTY) — this flag only matters when forcing
    /// off for a TTY.
    #[arg(long = "no-color")]
    pub no_color: bool,

    /// Suppress graph context (entities, community summaries) in text
    /// output. Vector hits still render normally.
    #[arg(long = "no-graph-context")]
    pub no_graph_context: bool,

    // ── Embedder: must match the vectors sidecar's `tzip.model` ────────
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

    /// Skip the sidecar-model-vs-embedder sanity check. ONLY use when
    /// you know the two are compatible but have different model strings
    /// (e.g. you re-exported the same OpenAI model under a new alias).
    #[arg(long = "skip-embedder-check")]
    pub skip_embedder_check: bool,

    // ── Signature / integrity ────────────────────────────────────────
    #[arg(long = "no-verify")]
    pub no_verify: bool,

    #[arg(long = "signer")]
    pub signers: Vec<PathBuf>,

    /// Quiet: suppress stderr summary line.
    #[arg(short = 'q', long)]
    pub quiet: bool,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
#[clap(rename_all = "lowercase")]
pub enum AskModeArg {
    Vector,
    Graph,
    Hybrid,
}

impl From<AskModeArg> for RetrievalMode {
    fn from(v: AskModeArg) -> Self {
        match v {
            AskModeArg::Vector => RetrievalMode::Vector,
            AskModeArg::Graph => RetrievalMode::Graph,
            AskModeArg::Hybrid => RetrievalMode::Hybrid,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
#[clap(rename_all = "lowercase")]
pub enum OutputFormatArg {
    Text,
    Jsonl,
}

pub fn run(args: AskArgs) -> Result<()> {
    if args.top_k == 0 {
        bail!("tzip ask: --top-k must be > 0");
    }

    // Reuse `tzip resolve`'s signature-verify path. We don't re-verify
    // the sidecars individually — if `.tzip/sig.v1` validates, every
    // entry (sidecars included) is covered by the same Merkle root.
    if !args.no_verify {
        crate::resolve_cmd::verify_signature_public(&args.archive, &args.signers)
            .with_context(|| {
                format!(
                    "verify signature on {} (pass --no-verify to skip)",
                    args.archive
                )
            })?;
    }

    // Load sidecars from the archive.
    let (vectors_bytes, graph_bytes_map) = load_sidecars(&args.archive)?;

    let vectors = VectorIndex::load_bytes(vectors_bytes)
        .context("tzip ask: load .tzip/vectors.v1.parquet")?;

    if vectors.is_empty() {
        if !args.quiet {
            eprintln!("tzip ask: vectors sidecar is empty — no chunks indexed");
        }
        return Ok(());
    }

    // Build embedder; cross-check its model against the sidecar's.
    let embedder = build_embedder(&args)?;
    if !args.skip_embedder_check && embedder.model() != vectors.model {
        bail!(
            "tzip ask: embedder model `{}` != vectors sidecar model `{}`. \
             Use --embedder/--api-model to match, or --skip-embedder-check to force.",
            embedder.model(),
            vectors.model
        );
    }

    // Load graph index if any graphrag sidecars present.
    let graph = if graph_bytes_map.is_empty() {
        None
    } else {
        Some(
            GraphIndex::load_bytes_map(&graph_bytes_map)
                .context("tzip ask: load .tzip/graphrag/*.v1.parquet")?,
        )
    };

    // Embed the query text.
    let query_vector = embedder
        .embed_one(&args.query)
        .context("tzip ask: embed the query text")?;

    let config = RankConfig {
        mode: args.mode.into(),
        top_k: args.top_k,
        min_score: args.min_score,
        graph_boost: args.graph_boost,
        ego_depth: args.ego_depth,
    };

    let results = rank(&config, &vectors, graph.as_ref(), &args.query, &query_vector);

    let out = io::stdout();
    let mut w = BufWriter::new(out.lock());
    match args.format {
        OutputFormatArg::Jsonl => {
            w.write_all(format_jsonl(&results).as_bytes())?;
        }
        OutputFormatArg::Text => {
            // TTY check: auto-disable color when piped, unless the user
            // forced it with... (we don't expose --color; --no-color is
            // the only explicit flag). Simple rule: color iff interactive
            // stdout AND --no-color NOT set.
            let use_color = !args.no_color && std::io::IsTerminal::is_terminal(&std::io::stdout());
            let opts = TextFormatOpts {
                color: use_color,
                include_text: false,
                include_graph: !args.no_graph_context,
            };
            w.write_all(format_text(&results, &opts).as_bytes())?;
        }
    }
    w.flush()?;

    if !args.quiet {
        eprintln!(
            "tzip ask: {} result(s) via {} ({} mode, k={}, min_score={})",
            results.len(),
            embedder.model(),
            match args.mode {
                AskModeArg::Vector => "vector",
                AskModeArg::Graph => "graph",
                AskModeArg::Hybrid => "hybrid",
            },
            args.top_k,
            args.min_score,
        );
    }
    Ok(())
}

fn build_embedder(args: &AskArgs) -> Result<Box<dyn Embedder>> {
    match args.embedder {
        EmbedderKindArg::Mock => Ok(Box::new(MockEmbedder::new())),
        EmbedderKindArg::Api => {
            let url = args
                .api_url
                .as_deref()
                .context("tzip ask --embedder api requires --api-url")?;
            let model = args
                .api_model
                .as_deref()
                .context("tzip ask --embedder api requires --api-model")?;
            let bearer = if let Some(env_var) = &args.api_key_env {
                Some(std::env::var(env_var).with_context(|| {
                    format!("tzip ask: read --api-key-env {env_var}")
                })?)
            } else {
                None
            };
            let emb = ApiEmbedder::new(url, model, bearer)
                .context("tzip ask: build API embedder")?
                .with_timeout(args.api_timeout_secs);
            Ok(Box::new(emb))
        }
        EmbedderKindArg::Local => build_local_embedder_for_ask(),
    }
}

#[cfg(feature = "rag-local-embed")]
fn build_local_embedder_for_ask() -> Result<Box<dyn Embedder>> {
    let emb = tzip_rag::LocalEmbedder::bge_small_en_v15()
        .context("tzip ask --embedder local: load BGE-small-en-v1.5")?;
    Ok(Box::new(emb))
}

#[cfg(not(feature = "rag-local-embed"))]
fn build_local_embedder_for_ask() -> Result<Box<dyn Embedder>> {
    anyhow::bail!(
        "tzip ask --embedder local: build was compiled without \
         `--features rag-local-embed`. Rebuild with \
         `cargo install --features rag,rag-local-embed tzip` to enable \
         the local candle BGE-small-en-v1.5 backend. #260."
    );
}

/// Pull sidecar bytes from the archive: vectors (required) + graphrag
/// tables (any subset — all optional, degrades to vector-only mode).
#[allow(clippy::type_complexity)] // (vector blob, name→table-bytes) read once at the sole call site.
fn load_sidecars(archive: &str) -> Result<(Vec<u8>, HashMap<String, Vec<u8>>)> {
    let opened = reader::open_archive(archive)
        .with_context(|| format!("tzip ask: open archive {archive}"))?;
    let mut arch = opened.into_archive();

    // vectors.v1.parquet is required.
    let vectors_idx = arch.lookup_entry_idx(VECTORS_SIDECAR_NAME).ok_or_else(|| {
        anyhow::anyhow!(
            "tzip ask: {VECTORS_SIDECAR_NAME} missing from {archive}; \
             run `tzip embed --with-manifest {archive}` first"
        )
    })?;
    let mut vectors_bytes = Vec::new();
    arch.stream_entry_to(vectors_idx, None, &mut vectors_bytes)
        .with_context(|| format!("tzip ask: read {VECTORS_SIDECAR_NAME}"))?;

    // graphrag tables: all optional. We look for each
    // `.tzip/graphrag/<name>.v1.parquet` and gather bytes if present.
    let mut graph_map: HashMap<String, Vec<u8>> = HashMap::new();
    for name in GRAPHRAG_ARTIFACT_NAMES {
        let entry_name = format!(".tzip/graphrag/{name}.v1.parquet");
        if let Some(idx) = arch.lookup_entry_idx(&entry_name) {
            let mut body = Vec::new();
            arch.stream_entry_to(idx, None, &mut body)
                .with_context(|| format!("tzip ask: read {entry_name}"))?;
            graph_map.insert((*name).to_string(), body);
        }
    }

    Ok((vectors_bytes, graph_map))
}
