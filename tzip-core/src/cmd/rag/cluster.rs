//! `tzip cluster` — unsupervised k-means clustering over an archive's
//! vectors sidecar, with optional LLM auto-labeling of each cluster.
//!
//! Issue #294.

#![cfg(feature = "rag")]

use anyhow::{bail, Context, Result};
use clap::{Args, ValueEnum};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use tzip_rag::{
    cluster::{aggregate_entries, kmeans, Cluster},
    store::{
        write_cluster_chunks_parquet, write_cluster_clusters_parquet,
        write_cluster_entries_parquet, ClusterParquetMeta,
    },
    Chunk, VectorIndex,
};

use crate::embed_cmd::VECTORS_SIDECAR_NAME;

pub const CLUSTER_CHUNKS_SIDECAR_NAME: &str = ".tzip/cluster.v1.chunks.parquet";
pub const CLUSTER_ENTRIES_SIDECAR_NAME: &str = ".tzip/cluster.v1.entries.parquet";
pub const CLUSTER_CLUSTERS_SIDECAR_NAME: &str = ".tzip/cluster.v1.clusters.parquet";

/// Entry name of the chunks JSONL inside the archive — used by the
/// LLM labeler to look up each cluster's exemplar text.
const CHUNKS_JSONL_SIDECAR_NAME: &str = ".tzip/chunks.v1.jsonl";

#[derive(Args, Debug)]
pub struct ClusterArgs {
    pub archive: String,

    /// Number of clusters.
    #[arg(long)]
    pub k: usize,

    #[arg(long, default_value_t = 100)]
    pub max_iters: usize,

    /// K-means++ seed. Deterministic given the seed.
    #[arg(long, default_value_t = 0)]
    pub seed: u64,

    /// Auto-label each cluster via an LLM call. `none` (default)
    /// leaves `title` + `summary` null in the clusters sidecar.
    #[arg(long = "label-via", value_enum, default_value = "none")]
    pub label_via: LabelViaArg,

    /// How many exemplar chunks (closest to each centroid) to ship
    /// to the LLM per cluster.
    #[arg(long, default_value_t = 5)]
    pub llm_top_n_per_cluster: usize,

    /// LLM base URL (OpenAI-compatible). Must end in `/v1`.
    #[arg(long = "llm-url")]
    pub llm_url: Option<String>,

    /// LLM model identifier (e.g. `gpt-4o-mini`).
    #[arg(long = "llm-model")]
    pub llm_model: Option<String>,

    /// Env var holding the bearer token.
    #[arg(long = "llm-api-key-env")]
    pub llm_api_key_env: Option<String>,

    /// LLM request timeout (seconds).
    #[arg(long = "llm-timeout-secs", default_value_t = 60)]
    pub llm_timeout_secs: u64,

    #[arg(long)]
    pub with_manifest: bool,

    #[arg(short = 'o', long = "output-dir")]
    pub output_dir: Option<PathBuf>,

    #[arg(long)]
    pub identity: Vec<PathBuf>,

    /// Skip signature verification. Only use on trusted inputs. #302.
    #[arg(long = "no-verify")]
    pub no_verify: bool,

    /// Verifying ML-DSA-65 public key. Repeatable. When supplied,
    /// `.tzip/sig.v1` must carry a signature matching at least one
    /// of these fingerprints. #302.
    #[arg(long = "signer")]
    pub signers: Vec<PathBuf>,

    #[arg(short = 'q', long)]
    pub quiet: bool,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum LabelViaArg {
    /// Don't label clusters — `title` + `summary` left null.
    None,
    /// POST exemplar chunks to an OpenAI-compatible chat endpoint
    /// and parse title + summary from the response.
    Llm,
}

pub fn run(args: ClusterArgs) -> Result<()> {
    if args.with_manifest && args.output_dir.is_some() {
        bail!("tzip cluster: --with-manifest and --output-dir are mutually exclusive");
    }
    if args.k == 0 {
        bail!("tzip cluster: --k must be >= 1");
    }

    // Verify archive signature before reading sidecars. #302.
    if !args.no_verify {
        crate::resolve_cmd::verify_signature_public(&args.archive, &args.signers)
            .with_context(|| {
                format!(
                    "verify signature on {} (pass --no-verify to skip)",
                    args.archive
                )
            })?;
    }

    // 1. Load vectors sidecar.
    let (vectors_bytes, chunks_jsonl) = load_sidecars(&args.archive, &args.identity)?;
    let index = VectorIndex::load_bytes(vectors_bytes)
        .context("tzip cluster: parse vectors sidecar as parquet")?;
    if index.is_empty() {
        if !args.quiet {
            eprintln!("tzip cluster: vectors sidecar empty — nothing to do");
        }
        return Ok(());
    }

    // 2. K-means.
    let (chunk_clusters, mut clusters) =
        kmeans(&index, args.k, args.max_iters, args.seed).with_context(|| {
            format!("tzip cluster: k-means (k={}, n={})", args.k, index.len())
        })?;
    let entry_clusters = aggregate_entries(&chunk_clusters);
    if !args.quiet {
        eprintln!(
            "tzip cluster: {} chunks → {} clusters → {} entries",
            chunk_clusters.len(),
            clusters.len(),
            entry_clusters.len(),
        );
    }

    // 3. Optional LLM auto-labeling.
    if matches!(args.label_via, LabelViaArg::Llm) {
        let Some(jsonl) = chunks_jsonl else {
            bail!(
                "tzip cluster --label-via llm requires {CHUNKS_JSONL_SIDECAR_NAME} \
                 in the archive. Run `tzip chunk --with-manifest` first."
            );
        };
        let text_by_id = load_chunk_texts(&jsonl)?;
        auto_label_clusters(&args, &mut clusters, &chunk_clusters, &text_by_id)?;
    }

    // 4. Write sidecars.
    let meta = ClusterParquetMeta {
        archive_sha256: index.archive_sha256.clone().unwrap_or_default(),
        produced_at: chrono::Utc::now().to_rfc3339(),
        model: index.model.clone(),
        cluster_algo: "kmeans".to_string(),
        k: args.k as u32,
    };

    if args.with_manifest {
        inject_sidecars(&args.archive, &chunk_clusters, &entry_clusters, &clusters, &meta, args.quiet)?;
    } else {
        let out_dir = args.output_dir.unwrap_or_else(|| {
            Path::new(&args.archive)
                .parent()
                .unwrap_or(Path::new("."))
                .to_path_buf()
        });
        std::fs::create_dir_all(&out_dir)
            .with_context(|| format!("create output dir {}", out_dir.display()))?;
        let chunks_path = out_dir.join("cluster.v1.chunks.parquet");
        let entries_path = out_dir.join("cluster.v1.entries.parquet");
        let clusters_path = out_dir.join("cluster.v1.clusters.parquet");
        write_cluster_chunks_parquet(
            File::create(&chunks_path)?,
            &chunk_clusters,
            &meta,
        )?;
        write_cluster_entries_parquet(
            File::create(&entries_path)?,
            &entry_clusters,
            &meta,
        )?;
        write_cluster_clusters_parquet(
            File::create(&clusters_path)?,
            &clusters,
            &meta,
        )?;
        if !args.quiet {
            eprintln!(
                "tzip cluster: wrote {} + {} + {}",
                chunks_path.display(),
                entries_path.display(),
                clusters_path.display()
            );
        }
    }

    Ok(())
}

/// Returns (vectors_bytes, optional chunks_jsonl_bytes). The
/// chunks sidecar is only pulled when needed for `--label-via llm`;
/// we fetch both in one archive walk for simplicity.
fn load_sidecars(
    archive: &str,
    identity: &[PathBuf],
) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
    let opened = crate::reader::open_archive(archive)
        .with_context(|| format!("tzip cluster: open {archive}"))?;
    let mut arch = opened.into_archive();
    let identities: Vec<crate::pqc::HybridIdentity> = identity
        .iter()
        .map(|p| crate::pqc::read_hybrid_priv_file(p))
        .collect::<Result<_>>()
        .context("tzip cluster: load --identity key(s)")?;
    let identities_opt: Option<&[crate::pqc::HybridIdentity]> =
        if identities.is_empty() { None } else { Some(&identities) };

    let vectors_idx = arch
        .iter_entries()
        .position(|e| e.name == VECTORS_SIDECAR_NAME)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "tzip cluster: {VECTORS_SIDECAR_NAME} missing from {archive}; \
                 run `tzip embed --with-manifest {archive}` first"
            )
        })?;
    let mut vectors = Vec::new();
    arch.stream_entry_to_with_identities(vectors_idx, None, identities_opt, &mut vectors)
        .context("tzip cluster: decompress vectors sidecar")?;

    let chunks_jsonl_idx = arch
        .iter_entries()
        .position(|e| e.name == CHUNKS_JSONL_SIDECAR_NAME);
    let chunks_jsonl = if let Some(idx) = chunks_jsonl_idx {
        let mut body = Vec::new();
        arch.stream_entry_to_with_identities(idx, None, identities_opt, &mut body)
            .context("tzip cluster: decompress chunks sidecar")?;
        Some(body)
    } else {
        None
    };

    Ok((vectors, chunks_jsonl))
}

fn load_chunk_texts(jsonl: &[u8]) -> Result<HashMap<String, String>> {
    let cursor = std::io::Cursor::new(jsonl);
    let reader = BufReader::new(cursor);
    let mut lines = reader.lines();
    // Skip header line.
    let _ = lines.next();
    let mut out = HashMap::new();
    for line in lines {
        let line = line.context("tzip cluster: read chunks sidecar line")?;
        if line.trim().is_empty() {
            continue;
        }
        let c: Chunk = serde_json::from_str(&line)
            .context("tzip cluster: parse chunks sidecar line as Chunk")?;
        out.insert(c.id, c.text);
    }
    Ok(out)
}

fn auto_label_clusters(
    args: &ClusterArgs,
    clusters: &mut [Cluster],
    chunk_clusters: &[tzip_rag::cluster::ChunkCluster],
    text_by_id: &HashMap<String, String>,
) -> Result<()> {
    use crate::llm_labeler::LlmLabeler;

    let url = args
        .llm_url
        .as_deref()
        .context("tzip cluster --label-via llm requires --llm-url")?;
    let model = args
        .llm_model
        .as_deref()
        .context("tzip cluster --label-via llm requires --llm-model")?;
    let bearer = if let Some(env_var) = &args.llm_api_key_env {
        Some(
            std::env::var(env_var)
                .with_context(|| format!("read --llm-api-key-env {env_var}"))?,
        )
    } else {
        None
    };
    let labeler = LlmLabeler::new(url, model, bearer, args.llm_timeout_secs);

    // Rank chunks per cluster by score desc; take top-N; look up text.
    let mut by_cluster: HashMap<u32, Vec<&tzip_rag::cluster::ChunkCluster>> = HashMap::new();
    for cc in chunk_clusters {
        by_cluster.entry(cc.cluster_id).or_default().push(cc);
    }

    for cluster in clusters.iter_mut() {
        let Some(members) = by_cluster.get_mut(&cluster.cluster_id) else {
            continue;
        };
        members.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        let exemplars: Vec<&str> = members
            .iter()
            .take(args.llm_top_n_per_cluster)
            .filter_map(|m| text_by_id.get(&m.chunk_id).map(|s| s.as_str()))
            .collect();
        if exemplars.is_empty() {
            continue;
        }
        if !args.quiet {
            eprintln!(
                "tzip cluster: labeling cluster {} ({} exemplars)",
                cluster.cluster_id,
                exemplars.len()
            );
        }
        match labeler.label(&exemplars) {
            Ok((title, summary)) => {
                cluster.title = Some(title);
                cluster.summary = Some(summary);
            }
            Err(e) => {
                eprintln!(
                    "tzip cluster: labeling cluster {} failed: {e}; leaving title/summary null",
                    cluster.cluster_id
                );
            }
        }
    }
    Ok(())
}

fn inject_sidecars(
    archive: &str,
    chunks: &[tzip_rag::cluster::ChunkCluster],
    entries: &[tzip_rag::cluster::EntryCluster],
    clusters: &[Cluster],
    meta: &ClusterParquetMeta,
    quiet: bool,
) -> Result<()> {
    use tempfile::tempdir;
    let staging = tempdir().context("tzip cluster: staging tempdir")?;
    let tzip_dir = staging.path().join(".tzip");
    std::fs::create_dir_all(&tzip_dir)?;
    write_cluster_chunks_parquet(
        File::create(tzip_dir.join("cluster.v1.chunks.parquet"))?,
        chunks,
        meta,
    )?;
    write_cluster_entries_parquet(
        File::create(tzip_dir.join("cluster.v1.entries.parquet"))?,
        entries,
        meta,
    )?;
    write_cluster_clusters_parquet(
        File::create(tzip_dir.join("cluster.v1.clusters.parquet"))?,
        clusters,
        meta,
    )?;
    crate::update_remote_sidecar::inject_sidecar_via_update(
        archive,
        staging.path(),
        &[
            CLUSTER_CHUNKS_SIDECAR_NAME,
            CLUSTER_ENTRIES_SIDECAR_NAME,
            CLUSTER_CLUSTERS_SIDECAR_NAME,
        ],
        quiet,
    )
    .with_context(|| format!("tzip cluster: inject cluster sidecars into {archive}"))?;
    Ok(())
}
