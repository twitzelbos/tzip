//! Local BGE-small-en-v1.5 embedder backed by candle + hf-hub.
//!
//! Zero network at inference time. First call downloads the tokenizer,
//! model config, and safetensors weights into a user cache dir
//! (`$XDG_CACHE_HOME/tzip/models/`, or `$HOME/.cache/tzip/models/`,
//! overridable via `$TZIP_CACHE_DIR`). Every subsequent instantiation
//! loads from disk — no HTTP, no HF token.
//!
//! Output: 384-dim f32 vectors, L2-normalized, matching
//! [`EMBEDDING_DIM`] and the Embedder-trait contract every other
//! backend in this module obeys.
//!
//! Pooling: CLS-token pooling + L2 normalization. BGE's authors
//! document this as the recommended pooling for retrieval use; it's
//! also what the public HF `BAAI/bge-small-en-v1.5` model card shows.
//!
//! Lives behind the `local-embed` feature in this crate (and
//! `rag-local-embed` in tzip-core) because candle + tokenizers pull in
//! a sizeable transitive-dep tree (~30 crates).

#![cfg(feature = "local-embed")]

use anyhow::{Context, Result};
use candle_core::{Device, IndexOp, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::bert::{BertModel, Config, DTYPE};
use hf_hub::api::sync::ApiBuilder;
use std::path::{Path, PathBuf};
use tokenizers::{PaddingParams, PaddingStrategy, Tokenizer, TruncationParams};

use super::{EmbedError, EmbedResult, Embedder, EMBEDDING_DIM};

/// HF repo slug for the backing model. Pinned to v1.5 — the earlier
/// v1.0 release has a known cosine-calibration bug.
pub const BGE_SMALL_EN_V15_REPO: &str = "BAAI/bge-small-en-v1.5";

/// Human-readable model name stored on every produced `Embedding`.
/// Matches the public HF card's short identifier so operators can
/// cross-reference without knowing the full repo slug.
pub const BGE_SMALL_EN_V15_MODEL_NAME: &str = "bge-small-en-v1.5";

/// Upper bound on tokens per text. BGE-small-en-v1.5's positional
/// embedding table is sized for 512; longer inputs would panic at
/// forward time, so the tokenizer truncates here.
pub const DEFAULT_MAX_SEQ_LEN: usize = 512;

/// BGE-small-en-v1.5 embedder. Holds the model + tokenizer in memory
/// after construction; `embed_batch` is pure CPU inference (no I/O).
pub struct LocalEmbedder {
    model: BertModel,
    tokenizer: Tokenizer,
    device: Device,
    model_name: String,
}

impl LocalEmbedder {
    /// Load BGE-small-en-v1.5. On the first call for a given cache
    /// dir, this downloads the tokenizer, config, and safetensors
    /// weights (~130 MB) over HTTPS. Subsequent calls read from disk.
    pub fn bge_small_en_v15() -> Result<Self> {
        let cache_dir = default_cache_dir()?;
        Self::load(BGE_SMALL_EN_V15_REPO, BGE_SMALL_EN_V15_MODEL_NAME, &cache_dir)
            .with_context(|| {
                format!(
                    "LocalEmbedder: load {BGE_SMALL_EN_V15_REPO} \
                     (cache: {})",
                    cache_dir.display()
                )
            })
    }

    /// Load any BGE-style BERT model from a specific HF repo into a
    /// specific cache dir. Exposed for tests; `bge_small_en_v15` is
    /// the production entrypoint.
    pub fn load(repo_id: &str, model_name: &str, cache_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(cache_dir).with_context(|| {
            format!("LocalEmbedder: mkdir cache dir {}", cache_dir.display())
        })?;

        let api = ApiBuilder::new()
            .with_cache_dir(cache_dir.to_path_buf())
            .with_progress(false)
            .build()
            .context("LocalEmbedder: hf-hub ApiBuilder::build")?;
        let repo = api.model(repo_id.to_string());

        let config_path = repo
            .get("config.json")
            .with_context(|| format!("LocalEmbedder: fetch config.json for {repo_id}"))?;
        let tokenizer_path = repo
            .get("tokenizer.json")
            .with_context(|| format!("LocalEmbedder: fetch tokenizer.json for {repo_id}"))?;
        let weights_path = repo
            .get("model.safetensors")
            .with_context(|| format!("LocalEmbedder: fetch model.safetensors for {repo_id}"))?;

        let config: Config = {
            let bytes = std::fs::read(&config_path).with_context(|| {
                format!("LocalEmbedder: read {}", config_path.display())
            })?;
            serde_json::from_slice(&bytes).with_context(|| {
                format!("LocalEmbedder: parse {}", config_path.display())
            })?
        };

        let mut tokenizer = Tokenizer::from_file(&tokenizer_path)
            .map_err(|e| anyhow::anyhow!("LocalEmbedder: tokenizer load: {e}"))?;

        // Pad every batch to its longest member — BERT needs uniform
        // sequence length across the batch tensor; truncate at the
        // model's positional-embedding limit so an over-long input
        // can't crash forward().
        let padding = PaddingParams {
            strategy: PaddingStrategy::BatchLongest,
            ..PaddingParams::default()
        };
        tokenizer.with_padding(Some(padding));
        tokenizer
            .with_truncation(Some(TruncationParams {
                max_length: DEFAULT_MAX_SEQ_LEN,
                ..TruncationParams::default()
            }))
            .map_err(|e| anyhow::anyhow!("LocalEmbedder: truncation config: {e}"))?;

        // CPU-only for v1: no CUDA/Metal gating in this slice. If we
        // ever care about GPU acceleration it goes behind a secondary
        // feature flag so the default local-embed stays easy to build.
        let device = Device::Cpu;
        let vb = unsafe {
            VarBuilder::from_mmaped_safetensors(&[&weights_path], DTYPE, &device)
                .context("LocalEmbedder: mmap safetensors")?
        };
        let model = BertModel::load(vb, &config).context("LocalEmbedder: BertModel::load")?;

        Ok(Self {
            model,
            tokenizer,
            device,
            model_name: model_name.to_string(),
        })
    }

    fn encode_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        let owned: Vec<String> = texts.iter().map(|s| (*s).to_string()).collect();
        let encodings = self
            .tokenizer
            .encode_batch(owned, true)
            .map_err(|e| anyhow::anyhow!("LocalEmbedder: tokenize batch: {e}"))?;

        let n = encodings.len();
        let seq_len = encodings
            .iter()
            .map(|e| e.get_ids().len())
            .max()
            .unwrap_or(1);

        let mut ids_vec: Vec<u32> = Vec::with_capacity(n * seq_len);
        let mut mask_vec: Vec<u32> = Vec::with_capacity(n * seq_len);
        let mut type_vec: Vec<u32> = Vec::with_capacity(n * seq_len);
        for e in &encodings {
            ids_vec.extend_from_slice(e.get_ids());
            mask_vec.extend_from_slice(e.get_attention_mask());
            type_vec.extend_from_slice(e.get_type_ids());
        }

        let input_ids = Tensor::from_vec(ids_vec, (n, seq_len), &self.device)
            .context("LocalEmbedder: build input_ids tensor")?;
        let attention_mask = Tensor::from_vec(mask_vec, (n, seq_len), &self.device)
            .context("LocalEmbedder: build attention_mask tensor")?;
        let token_type_ids = Tensor::from_vec(type_vec, (n, seq_len), &self.device)
            .context("LocalEmbedder: build token_type_ids tensor")?;

        let hidden = self
            .model
            .forward(&input_ids, &token_type_ids, Some(&attention_mask))
            .context("LocalEmbedder: BertModel::forward")?;

        // CLS pooling: slice the first token on the sequence axis.
        // Result shape: [batch, hidden_dim].
        let cls = hidden
            .i((.., 0))
            .context("LocalEmbedder: CLS slice (.., 0)")?;

        // L2 normalize each row to unit length. BGE's cosine-distance
        // retrieval contract assumes unit vectors; keeping normalize
        // here (vs pushing it onto the query side) means every store
        // that reads this backend's output can compare rows with a
        // bare dot product.
        let norm = cls
            .sqr()
            .context("LocalEmbedder: square cls")?
            .sum_keepdim(1)
            .context("LocalEmbedder: sum_keepdim")?
            .sqrt()
            .context("LocalEmbedder: sqrt norm")?;
        let normed = cls
            .broadcast_div(&norm)
            .context("LocalEmbedder: broadcast_div")?;
        let out: Vec<Vec<f32>> = normed
            .to_vec2::<f32>()
            .context("LocalEmbedder: to_vec2")?;
        Ok(out)
    }
}

impl Embedder for LocalEmbedder {
    fn model(&self) -> &str {
        &self.model_name
    }

    fn embed_batch(&self, texts: &[&str]) -> EmbedResult<Vec<Vec<f32>>> {
        let vecs = self
            .encode_batch(texts)
            .map_err(|e| EmbedError::Transport(format!("{e:#}")))?;
        if vecs.len() != texts.len() {
            return Err(EmbedError::BatchMismatch {
                got: vecs.len(),
                expected: texts.len(),
            });
        }
        for v in &vecs {
            if v.len() != EMBEDDING_DIM {
                return Err(EmbedError::WrongDim { got: v.len() });
            }
        }
        Ok(vecs)
    }
}

/// Resolve the user's tzip model cache dir, honouring
/// `$TZIP_CACHE_DIR` first, then `$XDG_CACHE_HOME/tzip/models`, then
/// `$HOME/.cache/tzip/models`. Matches the project's existing
/// env-var-first pattern (see `cmd/daemon.rs`).
pub fn default_cache_dir() -> Result<PathBuf> {
    if let Ok(explicit) = std::env::var("TZIP_CACHE_DIR") {
        return Ok(PathBuf::from(explicit).join("models"));
    }
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        return Ok(PathBuf::from(xdg).join("tzip").join("models"));
    }
    let home = std::env::var("HOME")
        .context("LocalEmbedder: $HOME is not set; set $TZIP_CACHE_DIR to override")?;
    Ok(PathBuf::from(home)
        .join(".cache")
        .join("tzip")
        .join("models"))
}
