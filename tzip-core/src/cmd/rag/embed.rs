//! `tzip embed` — produce embeddings for an archive's chunks and
//! write them to the canonical `.tzip/vectors.v1.parquet` sidecar
//! (or an external `-o PATH`).
//!
//! Lives behind the `rag` feature. Reuses `tzip chunk`'s archive
//! iteration + chunker machinery via a shared internal path; the
//! per-chunk cost is one hash + one embedder call, so the long pole
//! is almost always the embedder (API latency; local inference).
//!
//! Two modes of chunk sourcing:
//!   * Inline (default): walk the archive, chunk every entry, embed.
//!     Same flags as `tzip chunk` for include/exclude/format/size.
//!   * `--chunks PATH`: read an existing JSONL (previously produced
//!     by `tzip chunk`), embed every chunk. Skips re-walking the
//!     archive; useful when chunking is stable but you want to
//!     re-embed with a different backend.
//!
//! Two embedder backends in this slice:
//!   * `--embedder mock` (default): BLAKE3-seeded deterministic
//!     vectors. Zero cost, zero network. Every integration test.
//!   * `--embedder api`: OpenAI-compatible POST to --api-url with
//!     --api-model, optionally --api-key-env for bearer.
//!
//! Local (candle) embedder is deferred to a later slice behind the
//! `rag-local-embed` feature flag.

#![cfg(feature = "rag")]

use anyhow::{bail, Context, Result};
use clap::Args;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;

use tzip_rag::{
    write_vectors_parquet, ApiEmbedder, Chunk, Embedder, Embedding, MockEmbedder, TzipUri,
    VectorIndex, VectorsParquetMeta,
};

use crate::chunk_cmd::{ChunkArgs, ChunkFormatArg};

/// The sidecar entry name used by `--with-manifest`.
pub const VECTORS_SIDECAR_NAME: &str = ".tzip/vectors.v1.parquet";

#[derive(Args, Debug)]
pub struct EmbedArgs {
    /// Archive to embed. Local path, `http(s)://…`, or `s3://bucket/key`.
    pub archive: String,

    /// Parquet output path. Mutually exclusive with `--with-manifest`.
    /// If neither is set, defaults to `<archive-basename>.vectors.parquet`
    /// next to the archive — never stdout (parquet is binary).
    #[arg(short = 'o', long = "output")]
    pub output: Option<PathBuf>,

    /// Write the parquet inside the archive as `.tzip/vectors.v1.parquet`
    /// via `tzip u`. Mutually exclusive with `--output`.
    #[arg(long)]
    pub with_manifest: bool,

    /// Read chunks from this JSONL path (produced by `tzip chunk`)
    /// instead of chunking inline. The JSONL's archive_ref must
    /// match this invocation's archive.
    #[arg(long = "chunks")]
    pub chunks_jsonl: Option<PathBuf>,

    // ── Inline chunking knobs (ignored when --chunks is set) ────────────
    #[arg(long, value_enum, default_value = "auto")]
    pub format: ChunkFormatArg,

    #[arg(long, default_value_t = 512)]
    pub chunk_size: usize,

    #[arg(long, default_value_t = 64)]
    pub chunk_overlap: usize,

    #[arg(long = "include")]
    pub include: Vec<String>,

    #[arg(long = "exclude")]
    pub exclude: Vec<String>,

    #[arg(long)]
    pub pdf_pages: bool,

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

    // ── Embedder selection ──────────────────────────────────────────────
    /// Embedding backend.
    #[arg(long, value_enum, default_value = "mock")]
    pub embedder: EmbedderKindArg,

    /// `--embedder api`: endpoint URL (e.g. `https://api.openai.com/v1/embeddings`).
    #[arg(long = "api-url")]
    pub api_url: Option<String>,

    /// `--embedder api`: model identifier (e.g. `text-embedding-3-small`).
    #[arg(long = "api-model")]
    pub api_model: Option<String>,

    /// `--embedder api`: env var holding the bearer token. Not the token
    /// itself — never put secrets on argv.
    #[arg(long = "api-key-env")]
    pub api_key_env: Option<String>,

    /// `--embedder api`: per-request timeout in seconds.
    #[arg(long = "api-timeout-secs", default_value_t = 60)]
    pub api_timeout_secs: u64,

    /// Batch size (how many chunks per embedder call). Mock ignores
    /// this; API batches up to the service's limit. Default 32 is a
    /// safe upper bound for most hosted services.
    #[arg(long = "batch-size", default_value_t = 32)]
    pub batch_size: usize,

    /// Quiet: suppress stderr progress / summary.
    #[arg(short = 'q', long)]
    pub quiet: bool,

    /// Incremental mode: read the archive's existing
    /// `.tzip/vectors.v1.parquet`, reuse embeddings whose chunk_id is
    /// still in the current chunk set, encode only new chunks, drop
    /// rows for deleted chunks. Fails if the embedder model doesn't
    /// match the existing sidecar's `tzip.model` metadata (rebuild
    /// without `--incremental` to switch models).
    #[arg(long)]
    pub incremental: bool,

    /// Storage backend for the embeddings. `parquet` (default) writes
    /// the canonical `.tzip/vectors.v1.parquet` sidecar. `lancedb`
    /// additionally mirrors the data into `<archive>.lance/` for
    /// faster ANN queries at the cost of a tokio + ~40-crate opt-in
    /// via `--features rag-lancedb`. #259.
    #[arg(long = "store", value_enum, default_value = "parquet")]
    pub store: StoreKindArg,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum StoreKindArg {
    /// The canonical `.tzip/vectors.v1.parquet` sidecar. Always written.
    Parquet,
    /// Additionally mirror into `<archive>.lance/`. Requires
    /// `--features rag-lancedb` at build time. #259.
    Lancedb,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum EmbedderKindArg {
    /// Deterministic BLAKE3-seeded f32 vectors. No network.
    Mock,
    /// OpenAI-compatible HTTP endpoint.
    Api,
    /// Local candle BGE-small-en-v1.5. Requires `--features
    /// rag-local-embed` at build time. First invocation downloads the
    /// ~130 MB model into `$HOME/.cache/tzip/models/`; later
    /// invocations run entirely offline.
    Local,
}

pub fn run(args: EmbedArgs) -> Result<()> {
    if args.with_manifest && args.output.is_some() {
        bail!("tzip embed: --with-manifest and --output are mutually exclusive");
    }
    if args.batch_size == 0 {
        bail!("tzip embed: --batch-size must be > 0");
    }

    // Verify archive signature before reading anything. #302.
    if !args.no_verify {
        crate::resolve_cmd::verify_signature_public(&args.archive, &args.signers)
            .with_context(|| {
                format!(
                    "verify signature on {} (pass --no-verify to skip)",
                    args.archive
                )
            })?;
    }

    // Pick the embedder up front so config errors surface before any
    // chunking work.
    let embedder = build_embedder(&args)?;

    // Load chunks: either inline-chunk the archive, or read JSONL.
    let (archive_sha, chunks) = if let Some(path) = &args.chunks_jsonl {
        load_chunks_jsonl(path)?
    } else {
        inline_chunk(&args)?
    };

    if chunks.is_empty() {
        if !args.quiet {
            eprintln!("tzip embed: no chunks to embed — nothing to do");
        }
        return Ok(());
    }

    // Incremental: carry forward unchanged embeddings; encode only new chunks.
    let embeddings = if args.incremental {
        embed_incremental(&args, embedder.as_ref(), &chunks)?
    } else {
        embed_all(embedder.as_ref(), &chunks, args.batch_size, args.quiet)?
    };

    let meta = VectorsParquetMeta {
        archive_sha256: archive_sha.clone().unwrap_or_default(),
        produced_at: chrono::Utc::now().to_rfc3339(),
        model: embedder.model().to_string(),
    };

    if args.with_manifest {
        inject_sidecar_into_archive(&args.archive, &embeddings, &meta, args.quiet)?;
    } else {
        write_to_file(&args, &embeddings, &meta)?;
    }

    // #259: optional LanceDB mirror alongside the parquet sidecar.
    // Parquet stays the source of truth; LanceDB is a query-time
    // read optimization.
    if matches!(args.store, StoreKindArg::Lancedb) {
        #[cfg(not(feature = "rag-lancedb"))]
        bail!(
            "tzip embed --store lancedb: build was compiled without \
             `--features rag-lancedb`. Rebuild with \
             `cargo install --features rag,rag-lancedb tzip` (or \
             build tzip-core with the matching feature set) to enable \
             the LanceDB mirror."
        );
        #[cfg(feature = "rag-lancedb")]
        write_lancedb_mirror(&args, &embeddings, &meta)?;
    }

    if !args.quiet {
        eprintln!(
            "tzip embed: {} embeddings via {} ({})",
            embeddings.len(),
            embedder.model(),
            if args.with_manifest {
                "injected as .tzip/vectors.v1.parquet"
            } else {
                "external parquet"
            }
        );
    }

    Ok(())
}

fn build_embedder(args: &EmbedArgs) -> Result<Box<dyn Embedder>> {
    match args.embedder {
        EmbedderKindArg::Mock => Ok(Box::new(MockEmbedder::new())),
        EmbedderKindArg::Api => {
            let url = args
                .api_url
                .as_deref()
                .context("tzip embed --embedder api requires --api-url")?;
            let model = args
                .api_model
                .as_deref()
                .context("tzip embed --embedder api requires --api-model")?;
            let bearer = if let Some(env_var) = &args.api_key_env {
                Some(std::env::var(env_var).with_context(|| {
                    format!("tzip embed: read --api-key-env {env_var}")
                })?)
            } else {
                None
            };
            let emb = ApiEmbedder::new(url, model, bearer)
                .context("tzip embed: build API embedder")?
                .with_timeout(args.api_timeout_secs);
            Ok(Box::new(emb))
        }
        EmbedderKindArg::Local => build_local_embedder(),
    }
}

#[cfg(feature = "rag-local-embed")]
fn build_local_embedder() -> Result<Box<dyn Embedder>> {
    let emb = tzip_rag::LocalEmbedder::bge_small_en_v15()
        .context("tzip embed --embedder local: load BGE-small-en-v1.5")?;
    Ok(Box::new(emb))
}

#[cfg(not(feature = "rag-local-embed"))]
fn build_local_embedder() -> Result<Box<dyn Embedder>> {
    bail!(
        "tzip embed --embedder local: build was compiled without \
         `--features rag-local-embed`. Rebuild with \
         `cargo install --features rag,rag-local-embed tzip` to enable \
         the local candle BGE-small-en-v1.5 backend. #260."
    );
}

fn inline_chunk(args: &EmbedArgs) -> Result<(Option<String>, Vec<Chunk>)> {
    // Prefer the archive's existing `.tzip/chunks.v1.jsonl` when
    // present: all downstream sidecars (graphrag text_units,
    // vectors) then reference the SAME `tzip://ca:<hash>` URIs, so
    // hybrid retrieval can join them. Re-chunking inline would snapshot
    // a different archive hash (the one after a prior --with-manifest
    // rebuild), stranding the vector URIs away from the chunks and
    // graphrag URIs. Falls back to inline chunking when no sidecar
    // exists — the operator skipped `tzip chunk` or is embedding a
    // fresh archive.
    if let Some(from_archive) = load_chunks_from_archive(args)? {
        return Ok(from_archive);
    }

    // Build a ChunkArgs that mirrors our settings, then invoke the
    // shared chunker. We ask for stdout output, capture it, re-parse.
    // Simpler than refactoring chunk::run to return the chunks
    // directly; the cost is one round-trip through JSON, which is
    // cheap vs the embedder round-trip.
    //
    // A later refactor could plumb a `pub fn gather_chunks(...)` out
    // of chunk.rs; keeping this contained for slice 4.
    use crate::chunk_cmd as chunk;

    let tmp = tempfile::NamedTempFile::new().context("tzip embed: tempfile")?;
    let tmp_path = tmp.path().to_path_buf();

    let chunk_args = ChunkArgs {
        archive: args.archive.clone(),
        output: Some(tmp_path.clone()),
        format: args.format,
        chunk_size: args.chunk_size,
        chunk_overlap: args.chunk_overlap,
        include: args.include.clone(),
        exclude: args.exclude.clone(),
        pdf_pages: args.pdf_pages,
        with_manifest: false,
        identity: args.identity.clone(),
        // Signature was already verified at tzip embed's top level —
        // the inline-chunk pass re-opens the same archive in-process,
        // so we skip the duplicate verify here. #302.
        no_verify: true,
        signers: Vec::new(),
        quiet: true,
        incremental: false,
        // Inline chunking is non-incremental anyway; `force` is a
        // guard on the --incremental merge path, so it's a no-op here.
        force: false,
    };

    chunk::run(chunk_args).context("tzip embed: inline chunking failed")?;

    // Re-read the JSONL and parse into (archive_sha, Vec<Chunk>).
    let (sha, chunks) = load_chunks_jsonl(&tmp_path)?;

    // Keep temp alive until here.
    drop(tmp);
    // Mirror the exact behaviour expected: if the tempfile was already
    // moved by `chunk::run`, the drop is a no-op. If not, it cleans up.
    let _ = (tmp_path, &sha);

    Ok((sha, chunks))
}

/// Streams `.tzip/chunks.v1.jsonl` out of the archive (local paths
/// only) and parses it. Returns `Ok(None)` when the sidecar is
/// absent or the archive URI is remote — callers fall back to inline
/// chunking in both cases. PQC-encrypted archives are decrypted via
/// the operator's `--identity` key(s).
fn load_chunks_from_archive(args: &EmbedArgs) -> Result<Option<(Option<String>, Vec<Chunk>)>> {
    if args.archive.starts_with("s3://")
        || args.archive.starts_with("http://")
        || args.archive.starts_with("https://")
    {
        return Ok(None);
    }

    let opened = match crate::reader::open_archive(&args.archive) {
        Ok(o) => o,
        Err(_) => return Ok(None),
    };
    let mut arch = opened.into_archive();

    let sidecar = crate::chunk_cmd::CHUNKS_SIDECAR_NAME;
    // Take the last entry with this name — mirrors how `tzip cat`
    // resolves name collisions (later entries shadow earlier ones).
    let entry_ids: Vec<usize> = arch
        .iter_entries()
        .enumerate()
        .filter(|(_, e)| e.name == sidecar)
        .map(|(i, _)| i)
        .collect();
    let entry_idx = match entry_ids.last() {
        Some(&i) => i,
        None => return Ok(None),
    };

    let identities: Vec<crate::pqc::HybridIdentity> = args
        .identity
        .iter()
        .map(|p| crate::pqc::read_hybrid_priv_file(p))
        .collect::<Result<_>>()
        .context("tzip embed: load --identity key(s)")?;
    let identities_opt: Option<&[crate::pqc::HybridIdentity]> = if identities.is_empty() {
        None
    } else {
        Some(&identities)
    };

    let mut bytes: Vec<u8> = Vec::new();
    arch.stream_entry_to_with_identities(entry_idx, None, identities_opt, &mut bytes)
        .context("tzip embed: decompress .tzip/chunks.v1.jsonl")?;

    let tmp = tempfile::NamedTempFile::new().context("tzip embed: tempfile")?;
    std::fs::write(tmp.path(), &bytes)
        .context("tzip embed: write chunks sidecar tempfile")?;
    let out = load_chunks_jsonl(&tmp.path().to_path_buf())?;
    Ok(Some(out))
}

fn load_chunks_jsonl(path: &PathBuf) -> Result<(Option<String>, Vec<Chunk>)> {
    let f = File::open(path)
        .with_context(|| format!("tzip embed: open --chunks {}", path.display()))?;
    let reader = BufReader::new(f);
    let mut lines = reader.lines();

    let header_line: String = lines
        .next()
        .ok_or_else(|| anyhow::anyhow!("tzip embed: --chunks file is empty"))?
        .context("tzip embed: read header line")?;
    // Deserialize the header as an untyped Value — RunHeader carries
    // `&'static str` fields that can't be deserialised from an owned
    // String. We only need `source_archive_sha256` anyway.
    let header: serde_json::Value = serde_json::from_str(&header_line)
        .context("tzip embed: parse run header")?;
    let source_sha = header
        .get("source_archive_sha256")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let mut chunks: Vec<Chunk> = Vec::new();
    for line in lines {
        let line = line.context("tzip embed: read chunk line")?;
        if line.trim().is_empty() {
            continue;
        }
        let c: Chunk = serde_json::from_str(&line).with_context(|| {
            format!("tzip embed: parse chunk line {}", chunks.len() + 2)
        })?;
        chunks.push(c);
    }

    Ok((source_sha, chunks))
}

fn embed_all(
    embedder: &dyn Embedder,
    chunks: &[Chunk],
    batch_size: usize,
    quiet: bool,
) -> Result<Vec<Embedding>> {
    let model = embedder.model().to_string();
    let mut out = Vec::with_capacity(chunks.len());
    let mut done = 0;
    for batch in chunks.chunks(batch_size) {
        let texts: Vec<&str> = batch.iter().map(|c| c.text.as_str()).collect();
        let vectors = embedder
            .embed_batch(&texts)
            .with_context(|| format!("tzip embed: embedder failed on batch starting at {done}"))?;
        if vectors.len() != batch.len() {
            bail!(
                "tzip embed: embedder returned {} vectors for batch of {}",
                vectors.len(),
                batch.len()
            );
        }
        for (c, v) in batch.iter().zip(vectors) {
            // Chunk.source is the serialised URI text; parse back to
            // a TzipUri for the Embedding struct, which carries the
            // typed form so downstream code doesn't have to reparse.
            let source = TzipUri::parse(&c.source)
                .with_context(|| format!("tzip embed: parse chunk source URI '{}'", c.source))?;
            out.push(Embedding {
                chunk_id: c.id.clone(),
                source,
                vector: v,
                model: model.clone(),
            });
        }
        done += batch.len();
        if !quiet {
            eprintln!("tzip embed: {done}/{}", chunks.len());
        }
    }
    Ok(out)
}

/// Incremental embed path. Reads the archive's current
/// `.tzip/vectors.v1.parquet` (empty set if absent), carries vectors
/// whose chunk_id is still in `chunks`, encodes only new chunks,
/// drops stale rows. Preserves chunk order from `chunks`.
fn embed_incremental(
    args: &EmbedArgs,
    embedder: &dyn Embedder,
    chunks: &[Chunk],
) -> Result<Vec<Embedding>> {
    use std::collections::HashMap;

    // Load the prior sidecar from inside the archive. Absent sidecar
    // is legitimate first-time-incremental and means everything is new.
    let prior = read_existing_vectors_sidecar(&args.archive, &args.identity)?;

    // Model-match check: incremental assumes caller intends to continue
    // with the same embedder. Switching models mid-stream would leave
    // a mixed sidecar where cosine comparison across rows is
    // meaningless.
    if let Some(p) = &prior {
        if p.model != embedder.model() {
            bail!(
                "tzip embed --incremental: existing sidecar was built with model '{}' \
                 but current embedder is '{}'. Re-run without --incremental to rebuild.",
                p.model,
                embedder.model()
            );
        }
    }

    // Build a map chunk_id → (source_uri, vector) from the prior sidecar.
    let prior_map: HashMap<String, (String, Vec<f32>)> = match &prior {
        Some(p) => {
            let mut m = HashMap::with_capacity(p.len());
            for i in 0..p.len() {
                let row = p.row(i);
                m.insert(
                    row.chunk_id.clone(),
                    (row.source_uri.clone(), p.vector(i).to_vec()),
                );
            }
            m
        }
        None => HashMap::new(),
    };

    // Split current chunks into (reused, to_encode) preserving order.
    let model = embedder.model().to_string();
    let mut reused: Vec<Embedding> = Vec::new();
    let mut to_encode: Vec<&Chunk> = Vec::new();
    let mut order: Vec<EmbedOrigin> = Vec::with_capacity(chunks.len());
    for c in chunks {
        if let Some((prior_uri, vec)) = prior_map.get(&c.id) {
            // Carry forward. Use the current chunk's source URI so
            // provenance reflects the current archive SHA; the vector
            // is the embedding (doesn't depend on URI).
            let _ = prior_uri;
            let source = TzipUri::parse(&c.source)
                .with_context(|| format!("tzip embed --incremental: parse source URI '{}'", c.source))?;
            reused.push(Embedding {
                chunk_id: c.id.clone(),
                source,
                vector: vec.clone(),
                model: model.clone(),
            });
            order.push(EmbedOrigin::Reused(reused.len() - 1));
        } else {
            to_encode.push(c);
            order.push(EmbedOrigin::New(to_encode.len() - 1));
        }
    }

    let n_reused = reused.len();
    let n_new = to_encode.len();
    let n_dropped = prior_map
        .keys()
        .filter(|k| !chunks.iter().any(|c| &c.id == *k))
        .count();

    // Encode new chunks in the usual batched way.
    let encoded = if to_encode.is_empty() {
        Vec::new()
    } else {
        let encode_input: Vec<Chunk> = to_encode.iter().map(|c| (*c).clone()).collect();
        embed_all(embedder, &encode_input, args.batch_size, args.quiet)?
    };

    // Stitch reused + encoded back into chunk order via the `order` map.
    let mut out: Vec<Embedding> = Vec::with_capacity(chunks.len());
    for o in &order {
        match o {
            EmbedOrigin::Reused(i) => out.push(reused[*i].clone()),
            EmbedOrigin::New(i) => out.push(encoded[*i].clone()),
        }
    }

    if !args.quiet {
        eprintln!(
            "tzip embed --incremental: reused {} embeddings, encoded {} new, dropped {} stale",
            n_reused, n_new, n_dropped
        );
    }

    Ok(out)
}

enum EmbedOrigin {
    Reused(usize),
    New(usize),
}

/// Read the archive's existing `.tzip/vectors.v1.parquet`, if any.
/// Returns `None` when the sidecar is absent (fresh archive).
fn read_existing_vectors_sidecar(
    archive: &str,
    identity: &[PathBuf],
) -> Result<Option<VectorIndex>> {
    let opened = crate::reader::open_archive(archive)
        .with_context(|| format!("tzip embed --incremental: open {archive}"))?;
    let mut arch = opened.into_archive();
    let idx = match arch.iter_entries().position(|e| e.name == VECTORS_SIDECAR_NAME) {
        Some(i) => i,
        None => return Ok(None),
    };
    let identities: Vec<crate::pqc::HybridIdentity> = identity
        .iter()
        .map(|p| crate::pqc::read_hybrid_priv_file(p))
        .collect::<Result<_>>()
        .context("tzip embed --incremental: load --identity key(s)")?;
    let identities_opt: Option<&[crate::pqc::HybridIdentity]> =
        if identities.is_empty() { None } else { Some(&identities) };
    let mut body: Vec<u8> = Vec::new();
    arch.stream_entry_to_with_identities(idx, None, identities_opt, &mut body)
        .context("tzip embed --incremental: decompress prior sidecar")?;
    let index = VectorIndex::load_bytes(body)
        .context("tzip embed --incremental: parse prior sidecar as parquet")?;
    Ok(Some(index))
}

fn write_to_file(
    args: &EmbedArgs,
    embeddings: &[Embedding],
    meta: &VectorsParquetMeta,
) -> Result<()> {
    let out_path = args.output.clone().unwrap_or_else(|| {
        let base = std::path::Path::new(&args.archive);
        base.with_extension("vectors.parquet")
    });
    let f = File::create(&out_path)
        .with_context(|| format!("tzip embed: create {}", out_path.display()))?;
    write_vectors_parquet(f, embeddings, meta)
        .with_context(|| format!("tzip embed: write {}", out_path.display()))?;
    Ok(())
}

/// Write the LanceDB mirror next to the archive (local path) or into
/// the current working directory (remote archive).
///
/// The parquet sidecar is the source of truth; this is an optional
/// query-time index. It lands at `<basename>.lance/`, a Lance database
/// directory containing a single table named
/// `tzip_rag::LANCEDB_TABLE_NAME`. Overwritten on repeat runs.
#[cfg(feature = "rag-lancedb")]
fn write_lancedb_mirror(
    args: &EmbedArgs,
    embeddings: &[Embedding],
    meta: &VectorsParquetMeta,
) -> Result<()> {
    use std::path::Path;

    // Derive the lance dir path:
    //   * local archive → next to the archive file
    //   * remote archive (http(s)://, s3://) → cwd, using the URL's
    //     trailing path segment as the basename
    let lance_dir = {
        let archive = &args.archive;
        let is_remote = archive.starts_with("s3://")
            || archive.starts_with("http://")
            || archive.starts_with("https://");
        if is_remote {
            let basename = archive
                .rsplit('/')
                .find(|s| !s.is_empty())
                .unwrap_or("archive");
            let stem = Path::new(basename)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(basename);
            PathBuf::from(format!("{stem}.lance"))
        } else {
            Path::new(archive).with_extension("lance")
        }
    };

    tzip_rag::write_vectors_lancedb(&lance_dir, embeddings, meta).with_context(|| {
        format!(
            "tzip embed --store lancedb: write LanceDB mirror at {}",
            lance_dir.display()
        )
    })?;

    if !args.quiet {
        eprintln!(
            "tzip embed: LanceDB mirror written to {} (table: {})",
            lance_dir.display(),
            tzip_rag::LANCEDB_TABLE_NAME,
        );
    }
    Ok(())
}

fn inject_sidecar_into_archive(
    archive: &str,
    embeddings: &[Embedding],
    meta: &VectorsParquetMeta,
    quiet: bool,
) -> Result<()> {
    use tempfile::tempdir;

    let staging = tempdir().context("tzip embed: staging tempdir")?;
    let tzip_dir = staging.path().join(".tzip");
    std::fs::create_dir_all(&tzip_dir).context("tzip embed: mkdir .tzip/")?;
    let sidecar = tzip_dir.join("vectors.v1.parquet");
    let f = File::create(&sidecar)
        .with_context(|| format!("tzip embed: create {}", sidecar.display()))?;
    write_vectors_parquet(f, embeddings, meta)
        .context("tzip embed: write parquet to staging")?;

    // Scheme-aware dispatch via the #265 helper. Local paths still
    // flow through `update::run_update` (preserving the #273 whitelist
    // for prior chunks + graphrag sidecars); s3:// routes through
    // `run_update_s3` (MPU + If-Match CAS); http(s):// routes through
    // `run_update_http_serve` (download -> local update -> PUT with
    // If-Match).
    crate::update_remote_sidecar::inject_sidecar_via_update(
        archive,
        staging.path(),
        &[VECTORS_SIDECAR_NAME],
        quiet,
    )
    .with_context(|| format!("tzip embed: inject {VECTORS_SIDECAR_NAME} into {archive}"))?;

    Ok(())
}
