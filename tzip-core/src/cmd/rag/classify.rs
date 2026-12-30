//! `tzip classify` — zero-shot theme classification over an archive's
//! existing vectors sidecar.
//!
//! Behind the `rag` feature (same gate as `tzip embed`). Reads
//! `.tzip/vectors.v1.parquet` from the archive, embeds each label's
//! description with the same backend, cosine-ranks each chunk against
//! the labels, and writes two sidecars:
//!
//!   `.tzip/classify.v1.chunks.parquet`
//!   `.tzip/classify.v1.entries.parquet`
//!
//! Issue #294.

#![cfg(feature = "rag")]

use anyhow::{bail, Context, Result};
use clap::Args;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::path::{Path, PathBuf};

use tzip_rag::{
    classify::{Classifier, Labels},
    store::{
        write_classify_chunks_parquet, write_classify_entries_parquet, ClassifyParquetMeta,
    },
    ApiEmbedder, Embedder, MockEmbedder, VectorIndex,
};

use crate::embed_cmd::{EmbedderKindArg, VECTORS_SIDECAR_NAME};

/// Entry names inside the archive.
pub const CLASSIFY_CHUNKS_SIDECAR_NAME: &str = ".tzip/classify.v1.chunks.parquet";
pub const CLASSIFY_ENTRIES_SIDECAR_NAME: &str = ".tzip/classify.v1.entries.parquet";

#[derive(Args, Debug)]
pub struct ClassifyArgs {
    /// Archive to classify. Local path, `http(s)://…`, or `s3://bucket/key`.
    pub archive: String,

    /// YAML file with the label taxonomy. See `docs/scenarios/rag-classify-cluster.md`.
    #[arg(long = "labels")]
    pub labels_path: PathBuf,

    /// Max labels kept per chunk/entry after cosine ranking.
    #[arg(long, default_value_t = 3)]
    pub top_k: usize,

    /// Drop label assignments whose cosine score is below this
    /// threshold. Set to a negative number to keep every label
    /// (pass as `--min-score=-1.0`).
    #[arg(long, default_value_t = 0.3, allow_hyphen_values = true)]
    pub min_score: f32,

    /// Inject the two sidecars back into the archive via `tzip u`.
    /// Mutually exclusive with `-o`.
    #[arg(long)]
    pub with_manifest: bool,

    /// External output directory. Two files land under it:
    /// `classify.v1.chunks.parquet` + `classify.v1.entries.parquet`.
    /// Mutually exclusive with `--with-manifest`.
    #[arg(short = 'o', long = "output-dir")]
    pub output_dir: Option<PathBuf>,

    /// Embedder backend for label descriptions. Must match the backend
    /// used to build the archive's existing vectors sidecar — a
    /// mismatch produces meaningless cosine scores and is rejected.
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

    /// Skip the sidecar-model-vs-label-embedder sanity check.
    /// ONLY use when you know the embeddings are compatible (e.g.
    /// renamed embedder, drop-in replacement).
    #[arg(long)]
    pub skip_embedder_check: bool,

    /// PQC decryption identity file(s) for encrypted archives.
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

#[derive(Debug, Clone, Deserialize, Serialize)]
struct LabelsFile {
    labels: Vec<LabelFile>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct LabelFile {
    name: String,
    description: String,
}

pub fn run(args: ClassifyArgs) -> Result<()> {
    if args.with_manifest && args.output_dir.is_some() {
        bail!("tzip classify: --with-manifest and --output-dir are mutually exclusive");
    }
    if args.top_k == 0 {
        bail!("tzip classify: --top-k must be >= 1");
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

    // 1. Parse the labels file.
    let labels = load_labels(&args.labels_path)
        .with_context(|| format!("tzip classify: load labels from {}", args.labels_path.display()))?;
    if !args.quiet {
        eprintln!("tzip classify: {} labels loaded", labels.labels.len());
    }

    // 2. Pull the vectors sidecar out of the archive.
    let (archive_sha, vector_bytes) = read_vectors_sidecar(&args.archive, &args.identity)?;
    let index = VectorIndex::load_bytes(vector_bytes)
        .context("tzip classify: parse vectors sidecar as parquet")?;
    if index.is_empty() {
        if !args.quiet {
            eprintln!("tzip classify: vectors sidecar is empty — nothing to do");
        }
        return Ok(());
    }

    // 3. Build the label embedder. Enforce model match with the
    // vectors sidecar unless --skip-embedder-check is passed.
    let embedder = build_embedder(&args)?;
    if !args.skip_embedder_check && embedder.model() != index.model {
        bail!(
            "tzip classify: vectors sidecar built with model '{}' but label \
             embedder is '{}'. Use --skip-embedder-check to force, or rebuild \
             the vectors sidecar.",
            index.model,
            embedder.model()
        );
    }

    let classifier = Classifier::new(&labels, embedder.as_ref())
        .context("tzip classify: embed label descriptions")?;

    // 4. Rank chunks + aggregate entries.
    let chunks = classifier.classify_chunks(&index, args.top_k, args.min_score);
    let entries = classifier.aggregate_entries(&chunks, args.top_k, args.min_score);
    if !args.quiet {
        eprintln!(
            "tzip classify: {} chunks → {} entries",
            chunks.len(),
            entries.len()
        );
    }

    // 5. Write sidecars.
    let meta = ClassifyParquetMeta {
        archive_sha256: archive_sha.unwrap_or_default(),
        produced_at: chrono::Utc::now().to_rfc3339(),
        model: classifier.model.clone(),
    };

    if args.with_manifest {
        inject_sidecars_into_archive(&args.archive, &chunks, &entries, &meta, args.quiet)?;
    } else {
        let out_dir = args.output_dir.unwrap_or_else(|| {
            Path::new(&args.archive)
                .parent()
                .unwrap_or(Path::new("."))
                .to_path_buf()
        });
        std::fs::create_dir_all(&out_dir).with_context(|| {
            format!("tzip classify: create output dir {}", out_dir.display())
        })?;
        let chunks_path = out_dir.join("classify.v1.chunks.parquet");
        let entries_path = out_dir.join("classify.v1.entries.parquet");
        write_classify_chunks_parquet(
            File::create(&chunks_path)
                .with_context(|| format!("tzip classify: create {}", chunks_path.display()))?,
            &chunks,
            &meta,
        )?;
        write_classify_entries_parquet(
            File::create(&entries_path)
                .with_context(|| format!("tzip classify: create {}", entries_path.display()))?,
            &entries,
            &meta,
        )?;
        if !args.quiet {
            eprintln!(
                "tzip classify: wrote {} + {}",
                chunks_path.display(),
                entries_path.display()
            );
        }
    }

    Ok(())
}

fn load_labels(path: &Path) -> Result<Labels> {
    let yaml = std::fs::read_to_string(path)
        .with_context(|| format!("read labels file {}", path.display()))?;
    let parsed: LabelsFile = serde_yml::from_str(&yaml)
        .with_context(|| format!("parse YAML labels file {}", path.display()))?;
    Ok(Labels {
        labels: parsed
            .labels
            .into_iter()
            .map(|l| tzip_rag::classify::Label {
                name: l.name,
                description: l.description,
            })
            .collect(),
    })
}

fn build_embedder(args: &ClassifyArgs) -> Result<Box<dyn Embedder>> {
    match args.embedder {
        EmbedderKindArg::Mock => Ok(Box::new(MockEmbedder::new())),
        EmbedderKindArg::Api => {
            let url = args
                .api_url
                .as_deref()
                .context("tzip classify --embedder api requires --api-url")?;
            let model = args
                .api_model
                .as_deref()
                .context("tzip classify --embedder api requires --api-model")?;
            let bearer = if let Some(env_var) = &args.api_key_env {
                Some(
                    std::env::var(env_var)
                        .with_context(|| format!("read --api-key-env {env_var}"))?,
                )
            } else {
                None
            };
            let emb = ApiEmbedder::new(url, model, bearer)
                .context("tzip classify: build API embedder")?
                .with_timeout(args.api_timeout_secs);
            Ok(Box::new(emb))
        }
        EmbedderKindArg::Local => {
            bail!(
                "tzip classify --embedder local: local backend is not available \
                 for classify yet. Use --embedder api or --embedder mock."
            )
        }
    }
}

fn read_vectors_sidecar(
    archive: &str,
    identity: &[PathBuf],
) -> Result<(Option<String>, Vec<u8>)> {
    let opened = crate::reader::open_archive(archive)
        .with_context(|| format!("tzip classify: open {archive}"))?;
    let mut arch = opened.into_archive();
    let idx = arch
        .iter_entries()
        .position(|e| e.name == VECTORS_SIDECAR_NAME)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "tzip classify: {VECTORS_SIDECAR_NAME} missing from {archive}; \
                 run `tzip embed --with-manifest {archive}` first"
            )
        })?;
    let identities: Vec<crate::pqc::HybridIdentity> = identity
        .iter()
        .map(|p| crate::pqc::read_hybrid_priv_file(p))
        .collect::<Result<_>>()
        .context("tzip classify: load --identity key(s)")?;
    let identities_opt: Option<&[crate::pqc::HybridIdentity]> =
        if identities.is_empty() { None } else { Some(&identities) };
    let mut body = Vec::new();
    arch.stream_entry_to_with_identities(idx, None, identities_opt, &mut body)
        .context("tzip classify: decompress vectors sidecar")?;
    // The archive SHA isn't knowable from here without a separate hash
    // pass; we leave it blank unless downstream code attaches it.
    Ok((None, body))
}

fn inject_sidecars_into_archive(
    archive: &str,
    chunks: &[tzip_rag::classify::ChunkAssignment],
    entries: &[tzip_rag::classify::EntryAssignment],
    meta: &ClassifyParquetMeta,
    quiet: bool,
) -> Result<()> {
    use tempfile::tempdir;
    let staging = tempdir().context("tzip classify: staging tempdir")?;
    let tzip_dir = staging.path().join(".tzip");
    std::fs::create_dir_all(&tzip_dir).context("tzip classify: mkdir .tzip/")?;
    let chunks_path = tzip_dir.join("classify.v1.chunks.parquet");
    let entries_path = tzip_dir.join("classify.v1.entries.parquet");
    write_classify_chunks_parquet(
        File::create(&chunks_path)
            .with_context(|| format!("create {}", chunks_path.display()))?,
        chunks,
        meta,
    )?;
    write_classify_entries_parquet(
        File::create(&entries_path)
            .with_context(|| format!("create {}", entries_path.display()))?,
        entries,
        meta,
    )?;
    crate::update_remote_sidecar::inject_sidecar_via_update(
        archive,
        staging.path(),
        &[CLASSIFY_CHUNKS_SIDECAR_NAME, CLASSIFY_ENTRIES_SIDECAR_NAME],
        quiet,
    )
    .with_context(|| format!("tzip classify: inject classify sidecars into {archive}"))?;
    Ok(())
}
