use anyhow::{bail, Context, Result};
use clap::parser::ValueSource;
use clap::{ArgMatches, Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

pub use crate::method::Method;
pub use crate::options::{resolve_password, Options, UserSetFlags};

// Subcommand Args defined alongside their command modules per #234, to keep cli.rs under deslop-please's `long-file` cap.
pub use crate::keygen::{KeygenArgs, KeyringArgs};
pub use crate::sign::{SignArgs, SignOptions};
#[cfg(feature = "rag")]
pub use crate::{chunk_cmd::{ChunkArgs, ChunkFormatArg}, embed_cmd::{EmbedArgs, EmbedderKindArg}, resolve_cmd::ResolveArgs};
#[cfg(feature = "rag")]
pub use crate::graphrag_cmd::{GraphragArgs, GraphragCmd, GraphragIngestArgs};
#[cfg(feature = "rag")]
pub use crate::ask_cmd::{AskArgs, AskModeArg, OutputFormatArg};

impl UserSetFlags {
    /// Call with the matches of the `create` or `u` subcommand.
    pub fn from_matches(m: &ArgMatches) -> Self {
        let known = |name: &str| m.try_contains_id(name).unwrap_or(false);
        let is_cli =
            |name: &str| known(name) && m.value_source(name) == Some(ValueSource::CommandLine);
        Self {
            keep_cache: is_cli("keep_cache"),
            read_jobs: is_cli("read_jobs"),
            dispatch_io: is_cli("dispatch_io"),
            raw_block: is_cli("raw_block"),
            io_uring: is_cli("io_uring"),
        }
    }
}

// ── Top-level CLI ──────────────────────────────────────────────────────────

#[derive(Parser, Debug)]
#[command(
    name = "tzip",
    version,
    about = "Parallel ZIP packer with hardware AES-256, external-drive-friendly I/O, and a cloud-ready reader stack."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Create a new archive from input paths.
    #[command(alias = "a")]
    Create(CreateArgs),

    /// Modify an existing ZIP: add / replace / `--delete`. Local +
    /// `s3://` (S3 uses CompleteMPU + If-Match, no local staging).
    U(UpdateArgs),

    /// List entries in an archive.
    #[command(alias = "l")]
    Ls(LsArgs),

    /// Stream a single entry's decrypted + decompressed bytes to stdout.
    Cat(CatArgs),

    /// Extract one or more entries (or the whole archive).
    #[command(alias = "extract")]
    X(ExtractArgs),

    /// Regex grep across archives. Local / `http(s)://` / `s3://` + bucket
    /// globs. With `--index-terms`, hits equal unindexed scan (#185).
    #[command(alias = "g")]
    Grep(GrepArgs),

    /// Mount as read-only (or `--write`) FS. Linux FUSE3 + macOS FSKit 15.4+.
    Mount(MountArgs),

    /// Serve one local archive over HTTP read-only (Range). No auth.
    Serve(ServeArgs),

    /// List entries by CDR-side filters (glob/size/mtime). Body-free.
    #[command(alias = "f")]
    Find(FindArgs),

    /// Last N entries by CDR order or mtime. Body-free; shard fan-out.
    Tail(TailArgs),

    /// Benchmark tzip vs system `7z` / `zip` / `unzip` on a reproducible corpus.
    Bench(BenchArgs),

    /// Body-free CDR comparison. Local / http(s):// / s3://. Exit
    /// 0 identical, 1 differ, 2 error.
    #[command(alias = "d")]
    Diff(DiffArgs),

    /// Hash entries. `--algo crc32` is CDR-only; md5/sha256 stream bodies.
    #[command(alias = "h")]
    Hash(HashArgs),

    /// Count-by-value over a facet index (`tzip create --facet ...`).
    /// Body-free; `--fields` lists available facets.
    #[command(alias = "agg")]
    Aggregate(AggregateArgs),

    /// SQL over the columnar sidecar via system `duckdb` (needed on PATH).
    Query(QueryArgs),

    /// Stream JSON entries through a jq filter. Default include glob:
    /// `*.json` + `*.jsonl`. Shard fan-out supported.
    Jq(JqArgs),

    /// Check an archive's v2 manifest against the real CDR state.
    /// Non-zero exit on any disagreement. See #188.
    Verify(VerifyArgs),

    /// Walk PATHS, extract PDF metadata into a columnar sidecar,
    /// store the entries (append-mode when archive exists). #184.
    Ingest(IngestArgs),

    /// Search the per-page PDF full-text index (`.tzip/pdf-pages.v1`)
    /// for a term, printing `file.pdf page N` for each hit. #182.
    PdfSearch(PdfSearchArgs),

    /// Run the long-lived tzipd daemon: a persistent `tzip serve`
    /// managed via a JSON config file + PID file. Minimum viable
    /// phase 1 of #190.
    Daemon(DaemonArgs),

    /// Generate a PQ keypair (`--pq-hybrid` recipient or `--sign
    /// ml-dsa` signing). Writes pub + 0600 priv files. #234.
    Keygen(KeygenArgs),

    /// Sign an archive with ML-DSA-65; emits `.tzip/sig.v1`.
    /// Repeatable `--identity` makes multi-signer archives. #234.
    Sign(SignArgs),

    /// #242: hybrid recipient public keys in the system keyring (macOS Keychain / Linux Secret Service / Windows Cred. Mgr.); backs writable PQC mount recipient resolution.
    Keyring(KeyringArgs),

    /// RAG — chunk JSONL (#256), resolve (#256), embed (#258), graphrag ingest (#262), ask (inc. 4).
    #[cfg(feature = "rag")] Chunk(ChunkArgs),
    #[cfg(feature = "rag")] Resolve(ResolveArgs),
    #[cfg(feature = "rag")] Embed(EmbedArgs),
    #[cfg(feature = "rag")] Graphrag(GraphragArgs),
    /// Hybrid retrieval over the archive's RAG sidecars (vectors +
    /// graphrag); returns ranked results with tzip:// citations.
    #[cfg(feature = "rag")] Ask(AskArgs),
}

// ── Create ─────────────────────────────────────────────────────────────────

#[derive(Args, Debug)]
pub struct CreateArgs {
    /// Output archive path (.zip, or .7z for solid LZMA2).
    pub archive: PathBuf,

    /// Input files / dirs. With `--apfs-device` these are absolute
    /// in-volume paths; omit to archive the whole volume.
    #[arg(required = false)]
    pub paths: Vec<PathBuf>,

    #[arg(short = 'm', long, value_enum, default_value_t = Method::Deflate)]
    pub method: Method,

    /// deflate 0-12 (libdeflater), bzip2 1-9, lzma/xz 0-9, zstd 1-22.
    #[arg(short = 'x', long, default_value_t = 6)]
    pub level: u32,

    #[arg(long)]
    pub solid: bool,

    #[arg(long)]
    pub tui: bool,

    #[arg(short = 'j', long)]
    pub jobs: Option<usize>,

    #[arg(long, default_value = "2")]
    pub read_jobs: String,

    #[arg(long)]
    pub walk_jobs: Option<usize>,

    #[arg(long)]
    pub classic_walk: bool,

    #[arg(long)]
    pub dispatch_io: bool,

    #[arg(long)]
    pub usb_info: bool,

    #[cfg(any(
        all(feature = "raw-apfs", target_os = "macos"),
        target_os = "linux"
    ))]
    #[arg(
        long,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true",
        default_value_t = false,
    )]
    pub raw_block: bool,

    #[cfg(all(feature = "raw-apfs", any(target_os = "macos", target_os = "linux")))]
    #[arg(long, value_name = "DEVICE")]
    pub apfs_device: Option<PathBuf>,

    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    #[arg(long)]
    pub io_uring: bool,

    #[arg(long)]
    pub basename_only: bool,

    #[arg(long)]
    pub warn_contention: bool,

    #[arg(short = 'p', long)]
    pub password: Option<String>,

    #[arg(long, conflicts_with = "password")]
    pub password_file: Option<PathBuf>,

    #[arg(long)]
    pub sort: bool,

    #[arg(long)]
    pub exclude: Vec<String>,

    #[arg(short = 'q', long)]
    pub quiet: bool,

    #[arg(short = 'v', long)]
    pub verbose: bool,

    #[arg(long)]
    pub keep_cache: bool,

    #[arg(long)]
    pub streaming: bool,

    /// Stash MD5 in a tzip-native extra field so `tzip hash --algo
    /// md5` skips the body-decode. Fused with the CRC pass.
    #[arg(long)]
    pub write_md5: bool,

    /// Same as `--write-md5` but SHA-256. Can combine with `--write-md5`.
    #[arg(long)]
    pub write_sha256: bool,

    /// MPH over entry names as `.tzip/names.v1`. O(1) name lookup;
    /// ~3 bits/entry. Other tools ignore the sentinel.
    #[arg(long)]
    pub index_names: bool,

    /// Hashed inverted term index over entries matching this glob
    /// (repeatable). Stored as `.tzip/terms.v1`; `tzip grep` consults
    /// it to narrow the scan. Queries without literal tokens fall
    /// back to full scan.
    #[arg(long, value_name = "GLOB")]
    pub index_terms: Vec<String>,

    /// Facet index (`.tzip/facets.v1/<leaf>`) over JSON entries
    /// matching `--index-terms`. jq-style dot-path (e.g.
    /// `.status`). `tzip aggregate --by <leaf>` reads it back;
    /// missing / non-scalar values fall into `__missing__`.
    #[arg(long, value_name = "PATH")]
    pub facet: Vec<String>,

    /// Build `.tzip/columnar.v1.parquet` from `--index-terms`-matching
    /// JSON. Schema auto-inferred unless `--columnar-schema` is passed.
    #[arg(long)]
    pub write_columnar: bool,

    /// Explicit columnar schema; omit to auto-infer from 128 samples.
    #[arg(long, value_name = "SCHEMA.json", requires = "write_columnar")]
    pub columnar_schema: Option<PathBuf>,

    /// Exit non-zero on any JSON parse error in columnar indexing. #194.
    #[arg(long, requires = "write_columnar")]
    pub strict_columnar: bool,

    /// PDF preflate recompression. Needs `--features pdf-preflate`. #181.
    #[arg(long)]
    pub pdf_recompress: bool,
    /// PDF metadata extraction. Needs `--features pdf-metadata`. #182.
    #[arg(long)]
    pub pdf_metadata: bool,
    /// Content-addressed storage: dedup same-SHA256 bodies. #183.
    #[arg(long)]
    pub content_addressed: bool,
    /// Per-page PDF full-text index (`.tzip/pdf-pages.v1`). #182.
    #[arg(long)]
    pub pdf_fulltext: bool,
    /// Encrypt each entry (incl. `.tzip/*` sentinels) under one or
    /// more hybrid PQC recipient public keys (PEM from `tzip keygen
    /// --pq`). Repeatable; mutually exclusive with `--password` /
    /// `--password-file`. See the PQC recipient-encryption scenario
    /// in `docs/scenarios/`.
    #[arg(long = "recipient", value_name = "PK.pem",
          conflicts_with_all = ["password", "password_file"])]
    pub recipient: Vec<PathBuf>,
}

// ── Update ─────────────────────────────────────────────────────────────────

#[derive(Args, Debug)]
pub struct UpdateArgs {
    /// Target archive. Must exist (if missing, falls back to create).
    pub archive: PathBuf,

    /// Files or directories to add or replace in the archive.
    #[arg(required = false)]
    pub paths: Vec<PathBuf>,

    #[arg(short = 'm', long, value_enum, default_value_t = Method::Deflate)]
    pub method: Method,

    #[arg(short = 'x', long, default_value_t = 6)]
    pub level: u32,

    #[arg(short = 'j', long)]
    pub jobs: Option<usize>,

    #[arg(long, default_value = "2")]
    pub read_jobs: String,

    #[arg(long)]
    pub walk_jobs: Option<usize>,

    /// Delete entries matching this glob (repeatable). Local + `s3://`;
    /// s3 rewrites CDR + composes via UploadPartCopy.
    #[arg(long)]
    pub delete: Vec<String>,

    /// Resume an interrupted `s3://` MPU by its UploadId. Inputs
    /// MUST match the original run byte-for-byte (same ETag, same
    /// new entries, same flags). v1: append-only.
    #[arg(long, value_name = "UPLOAD_ID")]
    pub resume_upload_id: Option<String>,

    /// Spot-check every resumed part by regenerating its bytes
    /// locally and comparing MD5 against what `ListParts` returned.
    /// Fails loudly on drifted inputs so a resume can't write a
    /// corrupt composed object. Requires `--resume-upload-id`.
    #[arg(long, requires = "resume_upload_id")]
    pub verify_resume: bool,

    /// Force rebuild-to-temp + atomic rename (default: in-place append when safe).
    #[arg(long)]
    pub atomic: bool,

    #[arg(long)]
    pub basename_only: bool,

    #[arg(short = 'p', long)]
    pub password: Option<String>,

    #[arg(long, conflicts_with = "password")]
    pub password_file: Option<PathBuf>,

    #[arg(long)]
    pub sort: bool,

    #[arg(long)]
    pub exclude: Vec<String>,

    #[arg(short = 'q', long)]
    pub quiet: bool,

    #[arg(short = 'v', long)]
    pub verbose: bool,

    #[arg(long)]
    pub keep_cache: bool,

    #[arg(long)]
    pub tui: bool,

    /// Compute + stash plaintext MD5 for every added or replaced entry
    /// in a tzip-native extra field. If the archive already carries MD5
    /// hashes on its existing entries, this is auto-enabled regardless
    /// so added/replaced entries match the archive's existing format.
    #[arg(long)]
    pub write_md5: bool,

    /// Same as `--write-md5` for SHA-256. Auto-enabled if the archive
    /// already carries SHA-256 hashes on existing entries.
    #[arg(long)]
    pub write_sha256: bool,

    /// Append a new MPH-over-names segment covering the newly added
    /// entries. Readers walk every `.tzip/names.v1.segN` in order
    /// and fall back to linear scan — behaviour-compatible with
    /// non-segmented archives.
    #[arg(long)]
    pub index_names: bool,

    /// Append a term-index segment for new entries matching `glob`.
    /// `tzip grep` unions posting lists across segments.
    #[arg(long, value_name = "GLOB")]
    pub index_terms: Vec<String>,

    /// Append a facet segment on jq-path. Summed at `tzip aggregate`.
    #[arg(long, value_name = "PATH")]
    pub facet: Vec<String>,

    /// Append a columnar segment. Schema auto-loaded from the base
    /// sidecar unless `--columnar-schema` is passed.
    #[arg(long)]
    pub write_columnar: bool,

    /// Schema override for `--write-columnar`; omit to load from base.
    #[arg(long, value_name = "SCHEMA.json", requires = "write_columnar")]
    pub columnar_schema: Option<PathBuf>,

    /// Exit non-zero on any JSON parse error in columnar indexing. See #194.
    #[arg(long, requires = "write_columnar")]
    pub strict_columnar: bool,

    /// PDF preflate recompression. See #181.
    #[arg(long)]
    pub pdf_recompress: bool,
    /// PDF metadata extraction. See #182.
    #[arg(long)]
    pub pdf_metadata: bool,
    /// Content-addressed storage: dedup same-SHA256 bodies across
    /// the final (kept + new) entry set. #183. See also
    /// `tzip create --content-addressed`.
    #[arg(long)]
    pub content_addressed: bool,
    /// Per-page PDF full-text index for newly-added entries;
    /// emits `.tzip/pdf-pages.v1.segN`. See `tzip create
    /// --pdf-fulltext` (#182).
    #[arg(long)]
    pub pdf_fulltext: bool,
    /// Hybrid PQC recipient public key(s). Mutually exclusive with
    /// `--password`. See `tzip create --recipient`.
    #[arg(long = "recipient", value_name = "PK.pem",
          conflicts_with_all = ["password", "password_file"])]
    pub recipient: Vec<PathBuf>,

    /// Convert a PQC-encrypted archive from legacy v1 wrap format to
    /// current v2 (adds per-recipient fingerprints for per-entry
    /// preservation on writable mounts). Requires --identity and at
    /// least one --recipient. Drops any existing archive signature
    /// and .tzip/* sidecars. See #252.
    #[arg(long, conflicts_with_all = [
        "delete", "atomic", "sort", "index_names", "index_terms",
        "facet", "write_columnar", "pdf_recompress", "pdf_metadata",
        "content_addressed", "pdf_fulltext",
    ])]
    pub rewrap: bool,
    /// Hybrid PQC identity private key(s) for `--rewrap`. Required
    /// when --rewrap is set; ignored otherwise.
    #[arg(long = "identity", value_name = "SK.pem", requires = "rewrap")]
    pub identity: Vec<PathBuf>,
}

// ── Reader (ls / cat / x) ──────────────────────────────────────────────────

#[derive(Args, Debug)]
pub struct LsArgs {
    /// Archive to list. Accepts a local file path, an `http(s)://` URL, or
    /// an `s3://bucket/key` URL (requires AWS credentials in the usual env
    /// vars or `~/.aws/credentials`).
    pub archive: String,

    /// Password for AES-encrypted archives. Not needed for `ls` output
    /// itself; accepted for parity with `cat` / `x`.
    #[arg(short = 'p', long)]
    pub password: Option<String>,

    #[arg(long, conflicts_with = "password")]
    pub password_file: Option<PathBuf>,

    /// Phase-6 index cache dir. CDR cached keyed on (url, ETag) so
    /// repeat `tzip ls` on huge remotes drops to a local read.
    #[arg(long, value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,

    #[arg(long, value_name = "MB", default_value_t = 256u64)]
    pub cache_size_mb: u64,

    /// Phase-6b RAM-tier cap. `0` disables the in-process LRU
    /// (disk-only). Omitted → 64 MB default.
    #[arg(long, value_name = "MB")]
    pub cache_ram_mb: Option<u64>,

    #[arg(short = 'q', long)]
    pub quiet: bool,

    #[arg(short = 'v', long)]
    pub verbose: bool,
}

#[derive(Args, Debug)]
pub struct CatArgs {
    /// Archive. Accepts a local file path, an `http(s)://` URL, or an
    /// `s3://bucket/key` URL.
    pub archive: String,
    /// Archive-internal name of the entry to stream.
    pub name: String,

    #[arg(short = 'p', long)]
    pub password: Option<String>,

    #[arg(long, conflicts_with = "password")]
    pub password_file: Option<PathBuf>,

    /// Phase-6 index cache directory. Caches the central
    /// directory keyed on `(url, ETag)` so repeat `tzip cat`
    /// on a huge remote archive skips the ~70 B × entries
    /// CDR refetch. Local archives ignore this.
    #[arg(long, value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,

    #[arg(long, value_name = "MB", default_value_t = 256u64)]
    pub cache_size_mb: u64,

    /// Phase-6b RAM-tier cap. `0` disables the in-process LRU
    /// (disk-only). Omitted → 64 MB default.
    #[arg(long, value_name = "MB")]
    pub cache_ram_mb: Option<u64>,

    #[arg(short = 'q', long)]
    pub quiet: bool,

    #[arg(short = 'v', long)]
    pub verbose: bool,

    /// Hybrid PQC identity key(s) for decrypting PQC-wrapped entries
    /// (one per `tzip keygen --pq` secret-key file). Repeatable; each
    /// is tried against every recipient slot until one decapsulates.
    #[arg(long = "identity", value_name = "SK.pem")]
    pub identity: Vec<PathBuf>,
}

#[derive(Args, Debug)]
pub struct ServeArgs {
    /// Local archive to serve.
    pub archive: PathBuf,

    /// Address to listen on. Port `0` picks a free port; the chosen
    /// URL is printed to stderr at startup.
    #[arg(long, value_name = "ADDR", default_value = "127.0.0.1:0")]
    pub listen: String,

    /// Password for decrypting AES / ZipCrypto entries served at
    /// `/<name>.zip/<entry>`. The raw archive is served as-is
    /// (still encrypted) regardless.
    #[arg(short = 'p', long)]
    pub password: Option<String>,

    #[arg(long, conflicts_with = "password")]
    pub password_file: Option<PathBuf>,

    /// Worker threads (concurrent requests).
    #[arg(short = 'j', long, default_value_t = 8)]
    pub threads: usize,

    /// Don't print the startup URL.
    #[arg(short = 'q', long)]
    pub quiet: bool,

    /// Log every request to stderr.
    #[arg(short = 'v', long)]
    pub verbose: bool,

    /// Wire protocol(s) (REQUIRED, repeatable). Each gates its own
    /// verbs: `tzip-v1`, `s3-subset`, `tzip-mpu-v1`, `webdav-v1`.
    /// Stackable. See README `## Serving an archive over HTTP`.
    #[arg(long, value_name = "NAME")]
    pub serve_protocol: Vec<String>,

    /// Force every `--serve-protocol` RO (reject writes). No-op for
    /// RO-only protocols like `tzip-v1`.
    #[arg(long)]
    pub read_only: bool,
}

impl ServeArgs {
    pub fn into_options(self) -> Result<crate::serve::ServeOptions> {
        let password = resolve_password(self.password.as_deref(), self.password_file.as_deref())?;
        let serve_protocols: Result<Vec<_>> = self
            .serve_protocol
            .iter()
            .map(|n| crate::serve::ServeProtocol::parse(n))
            .collect();
        Ok(crate::serve::ServeOptions {
            archive: self.archive,
            listen: self.listen,
            password,
            threads: self.threads,
            quiet: self.quiet,
            verbose: self.verbose,
            serve_protocols: serve_protocols?,
            read_only: self.read_only,
        })
    }
}

#[derive(Args, Debug)]
pub struct FindArgs {
    /// One or more archives. Local paths, `http(s)://` URLs, or
    /// `s3://bucket/key.zip` URLs. S3 URLs may contain `*` / `?`
    /// wildcards in the key portion (expanded via ListObjectsV2).
    #[arg(required = true)]
    pub archives: Vec<String>,

    #[arg(short = 'P', long, default_value_t = 32)]
    pub parallel: usize,

    /// Only list entries matching this glob (repeatable).
    #[arg(long)]
    pub include: Vec<String>,

    /// Skip entries matching this glob (repeatable).
    #[arg(long)]
    pub exclude: Vec<String>,

    #[arg(long)]
    pub min_size: Option<u64>,
    #[arg(long)]
    pub max_size: Option<u64>,

    #[arg(long, value_name = "YYYY-MM-DD")]
    pub since: Option<String>,
    #[arg(long, value_name = "YYYY-MM-DD")]
    pub until: Option<String>,

    /// Emit one entry name per line, no other fields.
    #[arg(long)]
    pub names_only: bool,

    /// Emit entries as JSON lines instead of the default tabular format.
    #[arg(long, conflicts_with = "names_only")]
    pub json: bool,

    /// Report dup clusters: entries that share an LFH offset (#183
    /// content-addressed dedup groups them). Overrides per-entry
    /// emission; include/exclude/size filters still apply first.
    #[arg(long, conflicts_with = "names_only")]
    pub duplicates: bool,

    #[arg(short = 'q', long)]
    pub quiet: bool,
    #[arg(short = 'v', long)]
    pub verbose: bool,
}

#[derive(Args, Debug)]
pub struct TailArgs {
    /// Archives (local / `http(s)://` / `s3://bucket/key.zip`).
    /// S3 globs expand via ListObjectsV2; shards merge to one top-N.
    #[arg(required = true)]
    pub archives: Vec<String>,

    /// Number of entries to return.
    #[arg(short = 'n', long, default_value_t = 10)]
    pub n: usize,

    /// `-n` ordering key: `added` = CDR position (archive-write
    /// order), `mtime` = DOS mtime stored on each entry.
    #[arg(long, value_enum, default_value_t = TailByArg::Added)]
    pub by: TailByArg,

    /// Emit entries as JSON lines instead of the default tabular
    /// format.
    #[arg(long)]
    pub json: bool,

    #[arg(short = 'q', long)]
    pub quiet: bool,
    #[arg(short = 'v', long)]
    pub verbose: bool,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum TailByArg {
    /// CDR position (approximates "most recently added" for
    /// append-only archives).
    Added,
    /// DOS mtime stored on each entry (the source file's mtime
    /// at archive time).
    Mtime,
}

/// Sort key for `tzip tail`. Lives here next to its clap
/// counterpart to avoid a `cli` ↔ `tail` module cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailBy {
    /// CDR position within the archive. For append-only
    /// archives this approximates "most recently added."
    /// Rebuilds reset this ordering — see `docs/TIMESTAMPS.md`.
    Added,
    /// DOS mtime stored on the entry — the *source file's*
    /// modification time at the moment the archive was written.
    Mtime,
}

#[derive(Args, Debug)]
pub struct DiffArgs {
    /// Baseline archive. Local path, `http(s)://` URL, or
    /// `s3://bucket/key.zip` URL.
    pub a: String,
    /// Comparison archive. Same source types as `a`.
    pub b: String,

    /// Only consider entries matching this glob (repeatable).
    #[arg(long)]
    pub include: Vec<String>,
    /// Skip entries matching this glob (repeatable).
    #[arg(long)]
    pub exclude: Vec<String>,

    /// Emit one `status entry` per line, nothing else.
    #[arg(long)]
    pub names_only: bool,
    /// Emit entries as JSON lines instead of the default tabular format.
    #[arg(long, conflicts_with = "names_only")]
    pub json: bool,
    /// Also report entries whose only difference is mtime (quiet by
    /// default — mtime drift is noisy on repackaged archives).
    #[arg(long)]
    pub mtime: bool,

    #[arg(short = 'q', long)]
    pub quiet: bool,
    #[arg(short = 'v', long)]
    pub verbose: bool,
}

#[derive(Args, Debug)]
pub struct BenchArgs {
    /// Input corpus dir. Omit → synthetic tempdir corpus (mix of
    /// text + binary; ~50 MB, or ~5 MB with `--quick`).
    #[arg(long, value_name = "DIR")]
    pub corpus: Option<PathBuf>,

    /// Iterations per benchmark. Median is reported alongside min/max.
    #[arg(short = 'n', long, default_value_t = 3)]
    pub iterations: usize,

    /// Shorter corpus + 1 iteration — suitable for a CI-time sanity
    /// check. Implies `-n 1`.
    #[arg(long)]
    pub quick: bool,

    /// Emit results as JSON lines instead of a human-readable table.
    #[arg(long)]
    pub json: bool,

    /// Restrict to a comma-separated subset: `create`, `extract`, `list`.
    #[arg(long, value_delimiter = ',')]
    pub only: Vec<String>,

    /// Compare tzip's methods (store / deflate / zstd) against
    /// each other; external-tool rows suppressed.
    #[arg(long, value_delimiter = ',')]
    pub methods: Vec<String>,

    #[arg(short = 'q', long)]
    pub quiet: bool,

    #[arg(short = 'v', long)]
    pub verbose: bool,
}

#[derive(Args, Debug)]
pub struct GrepArgs {
    /// Regex pattern. Syntax is the `regex` crate's — same engine
    /// ripgrep uses. For advanced features (PCRE2, context lines,
    /// colored output), pipe through `--exec rg` instead.
    pub pattern: String,

    /// One or more archives (local / `http(s)://` / `s3://bucket/key.zip`).
    /// S3 keys may contain `*` / `?` globs (ListObjectsV2-expanded).
    #[arg(required = true)]
    pub archives: Vec<String>,

    /// Concurrent archives in flight.
    #[arg(short = 'P', long, default_value_t = 32)]
    pub parallel: usize,

    /// Concurrent entries scanned within one archive.
    #[arg(long, default_value_t = 8)]
    pub inner_jobs: usize,

    /// Cap on the shared HTTP(S) / S3 connection pool. Default =
    /// parallel × inner_jobs, capped at 256.
    #[arg(long)]
    pub connections: Option<usize>,

    /// Only scan entries matching this glob (repeatable). Applied at
    /// the CDR so skipped entries never trigger a body fetch.
    #[arg(long)]
    pub include: Vec<String>,

    /// Skip entries matching this glob (repeatable). Also applied at
    /// the CDR.
    #[arg(long)]
    pub exclude: Vec<String>,

    /// Skip entries smaller than this (bytes).
    #[arg(long)]
    pub min_size: Option<u64>,

    /// Skip entries larger than this (bytes).
    #[arg(long)]
    pub max_size: Option<u64>,

    /// Skip entries modified before this ISO date (YYYY-MM-DD).
    #[arg(long, value_name = "YYYY-MM-DD")]
    pub since: Option<String>,

    /// Skip entries modified after this ISO date (YYYY-MM-DD).
    #[arg(long, value_name = "YYYY-MM-DD")]
    pub until: Option<String>,

    /// Case-insensitive match.
    #[arg(short = 'i', long)]
    pub ignore_case: bool,

    /// Only emit `archive:entry` for entries with any match.
    #[arg(long)]
    pub files_only: bool,

    /// Emit matches as JSON lines instead of grep-style output.
    #[arg(long)]
    pub json: bool,

    /// Instead of matching in-process, write each candidate entry to
    /// a tempfile and run CMD with `{}` replaced by the path.
    /// Example: `--exec 'rg -C 3 --json {}'`.
    #[arg(long, value_name = "CMD")]
    pub exec: Option<String>,

    /// Append per-entry completion records to this JSONL file.
    #[arg(long, value_name = "FILE")]
    pub checkpoint: Option<PathBuf>,

    /// Resume a previous run: skip (archive, entry) pairs already in
    /// the checkpoint. Refuses to resume if the invocation's
    /// pattern or archive set differs from the checkpoint's header.
    #[arg(long, requires = "checkpoint")]
    pub resume: bool,

    /// Password for AES-encrypted entries.
    #[arg(short = 'p', long)]
    pub password: Option<String>,

    #[arg(long, conflicts_with = "password")]
    pub password_file: Option<PathBuf>,

    /// Phase-6 index cache dir; mirrors `tzip query`'s flag. Repeat
    /// grep on the same remote archive skips the term-index fetch.
    #[arg(long, value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,

    #[arg(long, value_name = "MB", default_value_t = 256u64)]
    pub cache_size_mb: u64,

    /// Phase-6b RAM-tier cap. `0` disables the in-process LRU
    /// (disk-only). Omitted → 64 MB default.
    #[arg(long, value_name = "MB")]
    pub cache_ram_mb: Option<u64>,

    /// Exit non-zero if any entry was skipped (per-entry error,
    /// bad body, retry exhaustion, 412 snapshot change, …). Default
    /// is tolerant: skips are logged to stderr and the run exits 0.
    #[arg(long)]
    pub strict: bool,

    /// Hybrid PQC identity key(s). Same semantics as `tzip cat`. #234.
    #[arg(long = "identity", value_name = "SK.pem")]
    pub identity: Vec<PathBuf>,

    #[arg(short = 'q', long)]
    pub quiet: bool,

    #[arg(short = 'v', long)]
    pub verbose: bool,
}

#[derive(Args, Debug)]
pub struct MountArgs {
    /// Archive (local path, `http(s)://`, or `s3://bucket/key`).
    /// Not required for `--install` / `--uninstall` / `--replay-journal`.
    #[arg(required_unless_present_any = ["install", "uninstall", "replay_journal"])]
    pub archive: Option<String>,
    /// Mount point (existing + empty + writable; FUSE requirements).
    /// Not required for `--install`/`--uninstall`/`--replay-journal`.
    #[arg(required_unless_present_any = ["install", "uninstall", "replay_journal"])]
    pub mountpoint: Option<PathBuf>,

    /// Memory budget for the per-entry decompressed-body LRU cache (MiB).
    #[arg(long, default_value_t = 256)]
    pub cache_mb: usize,

    /// Allow other users to read the mount. Adds `allow_other` to the
    /// FUSE options (Linux) / mount option (macOS FSKit); on Linux
    /// requires `user_allow_other` in /etc/fuse.conf.
    #[arg(long)]
    pub allow_other: bool,

    /// Read-write mount (Linux FUSE3 only, local archives only).
    /// Edits are journaled and committed on unmount via `tzip u`.
    #[arg(long)]
    pub write: bool,

    /// Disable the on-disk write-journal `--write` enables. No
    /// `--replay-journal` recovery if the mount dies before unmount.
    #[arg(long, requires = "write")]
    pub no_journal: bool,

    /// Seconds between periodic checkpoints (auto-commit + journal
    /// rotation). 0 = unmount-only commit (Phase-2). Capped to ≥6s.
    /// Only meaningful with `--write`.
    #[arg(long, default_value_t = 300, value_name = "SECONDS")]
    pub checkpoint_every: u64,

    /// Disk-backed read cache budget (MiB) for `--write` + journal
    /// sessions. 0 = RAM-only. `--no-journal` disables regardless.
    #[arg(long, default_value_t = 1024, value_name = "MIB")]
    pub read_cache_mb: u64,

    /// macOS + `--features fskit` only: register the tzip FSKit system
    /// extension. One-time per install; user has to approve in System
    /// Settings. No-op on Linux.
    #[arg(long, conflicts_with = "uninstall")]
    pub install: bool,

    /// macOS + `--features fskit` only: deregister the tzip FSKit
    /// system extension. No-op on Linux.
    #[arg(long)]
    pub uninstall: bool,

    /// Replay an interrupted writable-mount journal (#128 Phase 2):
    /// re-apply mutations, commit via `tzip u --atomic`, drop session dir.
    #[arg(long, value_name = "SESSION_DIR", conflicts_with_all = ["install", "uninstall", "write"])]
    pub replay_journal: Option<PathBuf>,

    #[arg(short = 'p', long)]
    pub password: Option<String>,

    #[arg(long, conflicts_with = "password")]
    pub password_file: Option<PathBuf>,

    /// Hybrid PQC identity key(s). Same semantics as `tzip cat`. #234.
    #[arg(long = "identity", value_name = "SK.pem")]
    pub identity: Vec<PathBuf>,

    /// Hybrid PQC recipient public key(s) for commit re-wrap on
    /// `--write --identity`. Required for that combination (#238)
    /// — on commit the mount re-emits every touched entry wrapped
    /// for exactly this recipient set. Note: this REPLACES the
    /// original wrap set for any dirty entry; unmodified entries
    /// pass through verbatim with their original wrap intact.
    #[arg(long = "recipient", value_name = "PUB.pem")]
    pub recipient: Vec<PathBuf>,

    /// #242: on a writable PQC mount, fall back to the mount-level
    /// `--recipient` set for any entry whose original wrap carried
    /// a recipient fingerprint that couldn't be resolved via
    /// `--recipient` files or the system keyring. Without this
    /// flag the mount refuses to open when any fingerprint is
    /// unresolved (the safe default — prevents silent narrowing
    /// of per-entry access control). Opt in only when you've
    /// deliberately chosen to re-wrap touched entries for a
    /// narrower recipient set than the originals.
    #[arg(long = "allow-recipient-narrowing")]
    pub allow_recipient_narrowing: bool,

    #[arg(short = 'q', long)]
    pub quiet: bool,

    #[arg(short = 'v', long)]
    pub verbose: bool,
}

#[derive(Args, Debug)]
pub struct ExtractArgs {
    /// Archive. Accepts a local file path, an `http(s)://` URL, or an
    /// `s3://bucket/key` URL.
    pub archive: String,
    /// Specific entries to extract. Empty = extract the whole archive.
    #[arg(required = false)]
    pub names: Vec<String>,

    /// Extraction destination directory. Default: current directory.
    #[arg(long, value_name = "DIR")]
    pub to: Option<PathBuf>,

    /// Concurrent entries in flight. Each worker holds its own backing
    /// source (its own HTTP/S3 connection or its own local fd) so Range
    /// GETs and decompression overlap.
    #[arg(short = 'P', long, default_value_t = 8)]
    pub parallel: usize,

    /// Cap on the shared HTTP(S) / S3 connection pool. Default = `parallel`.
    /// Local-path archives ignore this.
    #[arg(long)]
    pub connections: Option<usize>,

    #[arg(short = 'p', long)]
    pub password: Option<String>,

    #[arg(long, conflicts_with = "password")]
    pub password_file: Option<PathBuf>,

    /// Phase-6 index cache dir. Caches CDR keyed on (url, ETag) so
    /// repeat `tzip x` drops the per-entry CDR refetch. Local
    /// archives ignore this.
    #[arg(long, value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,

    #[arg(long, value_name = "MB", default_value_t = 256u64)]
    pub cache_size_mb: u64,

    /// Phase-6b RAM-tier cap. `0` disables the in-process LRU
    /// (disk-only). Omitted → 64 MB default.
    #[arg(long, value_name = "MB")]
    pub cache_ram_mb: Option<u64>,

    /// Hybrid PQC identity key(s). Same semantics as `tzip cat`. #234.
    #[arg(long = "identity", value_name = "SK.pem")]
    pub identity: Vec<PathBuf>,

    #[arg(short = 'q', long)]
    pub quiet: bool,

    #[arg(short = 'v', long)]
    pub verbose: bool,
}

// `Options` + `UserSetFlags` now live in `crate::options`. Re-exported
// at the top of this file for the public API.

pub use crate::reader::{ReaderOp, ReaderOptions};

#[derive(Clone, Debug)]
pub struct GrepOptions {
    pub pattern: String,
    pub archives: Vec<String>,
    pub parallel: usize,
    pub inner_jobs: usize,
    pub connections: Option<usize>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    /// DOS-converted (date, time) values parsed from `--since` / `--until`.
    /// Unix timestamps (seconds) are the user-facing semantic; we store
    /// them for the per-entry mtime filter.
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub ignore_case: bool,
    pub files_only: bool,
    pub json: bool,
    pub exec: Option<String>,
    pub checkpoint: Option<PathBuf>,
    pub resume: bool,
    pub password: Option<String>,
    pub cache: Option<crate::indexcache::IndexCacheSpec>,
    /// `--strict` → exit non-zero if any per-entry skip occurred.
    /// Default is tolerant (log + exit 0, matching PR #93's
    /// continue-on-per-entry-error behaviour).
    pub strict: bool,
    pub quiet: bool,
    pub verbose: bool,
    /// Hybrid PQC identity key files. Same semantics as
    /// `ReaderOptions.identities` — tried in order against every
    /// recipient slot on each encrypted entry. #234.
    pub identities: Vec<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct FindOptions {
    pub archives: Vec<String>,
    pub parallel: usize,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub names_only: bool,
    pub json: bool,
    pub duplicates: bool,
    pub quiet: bool,
    pub verbose: bool,
}

#[derive(Clone, Debug)]
pub struct TailOptions {
    pub archives: Vec<String>,
    pub n: usize,
    pub by: TailBy,
    pub json: bool,
    pub quiet: bool,
    pub verbose: bool,
}

#[derive(Clone, Debug)]
pub struct DiffOptions {
    pub a: String,
    pub b: String,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub names_only: bool,
    pub json: bool,
    pub mtime: bool,
    pub quiet: bool,
    pub verbose: bool,
}

#[derive(Clone, Debug)]
pub struct BenchOptions {
    pub corpus: Option<PathBuf>,
    pub iterations: usize,
    pub quick: bool,
    pub json: bool,
    pub only: Vec<String>,
    /// Compression methods to compare tzip against itself. When
    /// non-empty, external-tool rows are suppressed and tzip
    /// runs once per method in this list.
    pub methods: Vec<String>,
    pub quiet: bool,
    pub verbose: bool,
}

// `ReaderOp` + `ReaderOptions` moved into `reader.rs`; re-exported
// above so argv-side types stay reachable via `cli::`.

// ── CreateArgs / UpdateArgs → Options ─────────────────────────────────────

impl CreateArgs {
    pub fn into_options(self, user_flags: UserSetFlags) -> Result<Options> {
        let cpu_jobs = self.jobs.unwrap_or_else(|| num_cpus::get_physical().max(1));
        let read_jobs = parse_read_jobs(&self.read_jobs, cpu_jobs)?;
        let walk_jobs = self.walk_jobs.unwrap_or_else(|| cpu_jobs.min(4).max(1));
        let solid = self.solid
            || self.archive.extension().and_then(|e| e.to_str())
                .map(|s| s.eq_ignore_ascii_case("7z")).unwrap_or(false);
        let password = resolve_password(self.password.as_deref(), self.password_file.as_deref())?;
        #[cfg_attr(
            not(all(feature = "raw-apfs", any(target_os = "macos", target_os = "linux"))),
            allow(unused_mut)
        )]
        let mut paths = self.paths;
        #[cfg(all(feature = "raw-apfs", any(target_os = "macos", target_os = "linux")))]
        {
            if self.apfs_device.is_some() && paths.is_empty() {
                paths.push(PathBuf::from("/"));
            }
        }
        if paths.is_empty() {
            bail!("need at least one input path (or use --apfs-device to archive a whole APFS volume)");
        }
        Ok(Options {
            archive: self.archive, paths, method: self.method, level: self.level,
            cpu_jobs, read_jobs, walk_jobs, password,
            sort: self.sort, exclude: self.exclude, quiet: self.quiet, verbose: self.verbose,
            keep_cache: self.keep_cache, streaming: self.streaming, solid, tui: self.tui,
            classic_walk: self.classic_walk, dispatch_io: self.dispatch_io,
            usb_info: self.usb_info, warn_contention: self.warn_contention,
            #[cfg(any(all(feature = "raw-apfs", target_os = "macos"), target_os = "linux"))]
            raw_block: self.raw_block,
            #[cfg(all(feature = "raw-apfs", any(target_os = "macos", target_os = "linux")))]
            apfs_device: self.apfs_device,
            #[cfg(all(feature = "io-uring", target_os = "linux"))]
            io_uring: self.io_uring,
            basename_only: self.basename_only, user_flags,
            update: false, delete: Vec::new(),
            resume_upload_id: None, verify_resume: false, atomic: false,
            write_md5: self.write_md5, write_sha256: self.write_sha256,
            index_names: self.index_names, index_terms: self.index_terms, facet: self.facet,
            write_columnar: if self.write_columnar { Some(self.columnar_schema.unwrap_or_default()) } else { None },
            strict_columnar: self.strict_columnar, pdf_recompress: self.pdf_recompress,
            pdf_metadata: self.pdf_metadata, content_addressed: self.content_addressed,
            pdf_fulltext: self.pdf_fulltext, recipients: self.recipient,
            pqc_recipient_overrides: std::collections::HashMap::new(),
            rewrap: false, pqc_rewrap_identities: Vec::new(),
        })
    }
}

impl UpdateArgs {
    pub fn into_options(self, user_flags: UserSetFlags) -> Result<Options> {
        let cpu_jobs = self.jobs.unwrap_or_else(|| num_cpus::get_physical().max(1));
        let read_jobs = parse_read_jobs(&self.read_jobs, cpu_jobs)?;
        let walk_jobs = self.walk_jobs.unwrap_or_else(|| cpu_jobs.min(4).max(1));
        let solid = self.archive.extension().and_then(|e| e.to_str())
            .map(|s| s.eq_ignore_ascii_case("7z")).unwrap_or(false);
        if solid {
            bail!(".7z archives do not support `u` — rebuild the .7z from source");
        }
        let password = resolve_password(self.password.as_deref(), self.password_file.as_deref())?;
        // #252: --rewrap is body-preserving v1→v2 PQC migration; clap
        // already rejects --delete / --atomic / --sort / etc., so we
        // just confirm identity + recipient + no positional paths.
        if self.rewrap {
            if self.identity.is_empty() {
                bail!("`tzip u --rewrap` requires at least one --identity SK.pem");
            }
            if self.recipient.is_empty() {
                bail!("`tzip u --rewrap` requires at least one --recipient PK.pem");
            }
            if !self.paths.is_empty() {
                bail!("`tzip u --rewrap` does not accept positional paths");
            }
        } else if self.paths.is_empty() && self.delete.is_empty() {
            bail!("`tzip u` needs at least one input path or --delete GLOB");
        }
        Ok(Options {
            archive: self.archive, paths: self.paths, method: self.method, level: self.level,
            cpu_jobs, read_jobs, walk_jobs, password,
            sort: self.sort, exclude: self.exclude, quiet: self.quiet, verbose: self.verbose,
            keep_cache: self.keep_cache, streaming: false, solid: false, tui: self.tui,
            classic_walk: false, dispatch_io: false, usb_info: false, warn_contention: false,
            #[cfg(any(all(feature = "raw-apfs", target_os = "macos"), target_os = "linux"))]
            raw_block: false,
            #[cfg(all(feature = "raw-apfs", any(target_os = "macos", target_os = "linux")))]
            apfs_device: None,
            #[cfg(all(feature = "io-uring", target_os = "linux"))]
            io_uring: false,
            basename_only: self.basename_only, user_flags,
            update: true, delete: self.delete,
            resume_upload_id: self.resume_upload_id, verify_resume: self.verify_resume,
            atomic: self.atomic,
            write_md5: self.write_md5, write_sha256: self.write_sha256,
            index_names: self.index_names, index_terms: self.index_terms, facet: self.facet,
            write_columnar: if self.write_columnar { Some(self.columnar_schema.unwrap_or_default()) } else { None },
            strict_columnar: self.strict_columnar, pdf_recompress: self.pdf_recompress,
            pdf_metadata: self.pdf_metadata, content_addressed: self.content_addressed,
            pdf_fulltext: self.pdf_fulltext, recipients: self.recipient,
            pqc_recipient_overrides: std::collections::HashMap::new(),
            rewrap: self.rewrap, pqc_rewrap_identities: self.identity,
        })
    }
}

// ── Reader args → ReaderOptions ───────────────────────────────────────────

impl LsArgs {
    pub fn into_options(self) -> Result<ReaderOptions> {
        let password = resolve_password(self.password.as_deref(), self.password_file.as_deref())?;
        Ok(ReaderOptions {
            archive: self.archive,
            password,
            quiet: self.quiet,
            verbose: self.verbose,
            op: ReaderOp::Ls,
            cache: cache_spec_from_flags_with_ram(
                self.cache_dir,
                self.cache_size_mb,
                self.cache_ram_mb,
            ),
            identities: Vec::new(),
        })
    }
}

impl CatArgs {
    pub fn into_options(self) -> Result<ReaderOptions> {
        let password = resolve_password(self.password.as_deref(), self.password_file.as_deref())?;
        Ok(ReaderOptions {
            archive: self.archive,
            password,
            quiet: self.quiet,
            verbose: self.verbose,
            op: ReaderOp::Cat { name: self.name },
            cache: cache_spec_from_flags_with_ram(
                self.cache_dir,
                self.cache_size_mb,
                self.cache_ram_mb,
            ),
            identities: self.identity,
        })
    }
}

impl DiffArgs {
    pub fn into_options(self) -> Result<DiffOptions> {
        Ok(DiffOptions {
            a: self.a,
            b: self.b,
            include: self.include,
            exclude: self.exclude,
            names_only: self.names_only,
            json: self.json,
            mtime: self.mtime,
            quiet: self.quiet,
            verbose: self.verbose,
        })
    }
}

impl BenchArgs {
    pub fn into_options(self) -> Result<BenchOptions> {
        let iterations = if self.quick { 1 } else { self.iterations.max(1) };
        // Normalise method names: lowercase + strip whitespace.
        // Accept the obvious synonyms clap wouldn't otherwise let through.
        let methods: Vec<String> = self
            .methods
            .into_iter()
            .map(|m| m.trim().to_ascii_lowercase())
            .filter(|m| !m.is_empty())
            .collect();
        for m in &methods {
            if !matches!(m.as_str(), "store" | "deflate" | "zstd") {
                anyhow::bail!(
                    "unknown --methods value {:?}; known: store, deflate, zstd",
                    m
                );
            }
        }
        Ok(BenchOptions {
            corpus: self.corpus,
            iterations,
            quick: self.quick,
            json: self.json,
            only: self.only,
            methods,
            quiet: self.quiet,
            verbose: self.verbose,
        })
    }
}

impl TailArgs {
    pub fn into_options(self) -> Result<TailOptions> {
        if self.n == 0 {
            anyhow::bail!("--n must be ≥ 1");
        }
        Ok(TailOptions {
            archives: self.archives,
            n: self.n,
            by: match self.by {
                TailByArg::Added => TailBy::Added,
                TailByArg::Mtime => TailBy::Mtime,
            },
            json: self.json,
            quiet: self.quiet,
            verbose: self.verbose,
        })
    }
}

impl FindArgs {
    pub fn into_options(self) -> Result<FindOptions> {
        let since = parse_iso_date(self.since.as_deref(), "--since")?;
        let until = parse_iso_date(self.until.as_deref(), "--until")?;
        Ok(FindOptions {
            archives: self.archives,
            parallel: self.parallel.max(1),
            include: self.include,
            exclude: self.exclude,
            min_size: self.min_size,
            max_size: self.max_size,
            since,
            until,
            names_only: self.names_only,
            json: self.json,
            duplicates: self.duplicates,
            quiet: self.quiet,
            verbose: self.verbose,
        })
    }
}

impl GrepArgs {
    pub fn into_options(self) -> Result<GrepOptions> {
        let password = resolve_password(self.password.as_deref(), self.password_file.as_deref())?;
        let since = parse_iso_date(self.since.as_deref(), "--since")?;
        let until = parse_iso_date(self.until.as_deref(), "--until")?;
        Ok(GrepOptions {
            pattern: self.pattern,
            archives: self.archives,
            parallel: self.parallel.max(1),
            inner_jobs: self.inner_jobs.max(1),
            connections: self.connections,
            include: self.include,
            exclude: self.exclude,
            min_size: self.min_size,
            max_size: self.max_size,
            since,
            until,
            ignore_case: self.ignore_case,
            files_only: self.files_only,
            json: self.json,
            exec: self.exec,
            checkpoint: self.checkpoint,
            resume: self.resume,
            password,
            cache: cache_spec_from_flags_with_ram(
                self.cache_dir,
                self.cache_size_mb,
                self.cache_ram_mb,
            ),
            strict: self.strict,
            quiet: self.quiet,
            verbose: self.verbose,
            identities: self.identity,
        })
    }
}

/// Parse `YYYY-MM-DD` to a Unix timestamp at UTC midnight.
fn parse_iso_date(raw: Option<&str>, flag: &str) -> Result<Option<i64>> {
    let Some(s) = raw else { return Ok(None) };
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 3 {
        bail!("{} expects YYYY-MM-DD, got {:?}", flag, s);
    }
    let y: i64 = parts[0].parse().with_context(|| format!("{}: bad year", flag))?;
    let m: u32 = parts[1].parse().with_context(|| format!("{}: bad month", flag))?;
    let d: u32 = parts[2].parse().with_context(|| format!("{}: bad day", flag))?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || y < 1970 {
        bail!("{}: out-of-range date {:?}", flag, s);
    }
    Ok(Some(civil_to_unix(y, m, d)))
}

use crate::dos_time::civil_to_unix;

impl MountArgs {
    pub fn into_action(self) -> Result<crate::mount::MountAction> {
        #[cfg(all(target_os = "macos", feature = "fskit"))]
        {
            if self.install {
                return Ok(crate::mount::MountAction::Install);
            }
            if self.uninstall {
                return Ok(crate::mount::MountAction::Uninstall);
            }
        }
        #[cfg(not(all(target_os = "macos", feature = "fskit")))]
        {
            if self.install || self.uninstall {
                bail!(
                    "--install / --uninstall are macOS-only and require the \
                     `fskit` cargo feature (build with `cargo build --features fskit`)"
                );
            }
        }
        let password = resolve_password(self.password.as_deref(), self.password_file.as_deref())?;

        // --replay-journal short-circuits the mount path — we're
        // just driving a replay, not mounting.
        if let Some(session_dir) = self.replay_journal {
            let archive_override = self.archive.map(PathBuf::from);
            return Ok(crate::mount::MountAction::Replay(
                crate::mount::ReplayOptions {
                    session_dir,
                    archive_override,
                    password,
                    cache_mb: self.cache_mb,
                    quiet: self.quiet,
                    verbose: self.verbose,
                },
            ));
        }

        let archive_spec = self
            .archive
            .ok_or_else(|| anyhow::anyhow!("archive is required"))?;
        let mountpoint = self
            .mountpoint
            .ok_or_else(|| anyhow::anyhow!("mountpoint is required"))?;
        Ok(crate::mount::MountAction::Mount(crate::mount::MountOptions {
            archive_spec,
            mountpoint,
            cache_mb: self.cache_mb,
            allow_other: self.allow_other,
            write: self.write,
            no_journal: self.no_journal,
            checkpoint_every_secs: self.checkpoint_every,
            read_cache_mb: self.read_cache_mb,
            password,
            quiet: self.quiet,
            verbose: self.verbose,
            identities: self.identity,
            recipients: self.recipient,
            allow_recipient_narrowing: self.allow_recipient_narrowing,
        }))
    }
}

impl ExtractArgs {
    pub fn into_options(self) -> Result<ReaderOptions> {
        let password = resolve_password(self.password.as_deref(), self.password_file.as_deref())?;
        let to = self.to.unwrap_or_else(|| PathBuf::from("."));
        let parallel = self.parallel.max(1);
        Ok(ReaderOptions {
            archive: self.archive,
            password,
            quiet: self.quiet,
            verbose: self.verbose,
            op: ReaderOp::Extract {
                to,
                names: self.names,
                parallel,
                connections: self.connections,
            },
            cache: cache_spec_from_flags_with_ram(
                self.cache_dir,
                self.cache_size_mb,
                self.cache_ram_mb,
            ),
            identities: self.identity,
        })
    }
}

// ── helpers ───────────────────────────────────────────────────────────────

pub(crate) fn parse_read_jobs(raw: &str, cpu_jobs: usize) -> Result<usize> {
    if raw.eq_ignore_ascii_case("auto") {
        return Ok(cpu_jobs.min(8).max(1));
    }
    let n: usize = raw
        .parse()
        .with_context(|| format!("invalid --read-jobs {:?}", raw))?;
    if n == 0 {
        bail!("--read-jobs must be at least 1");
    }
    Ok(n)
}

// ── Hash ──────────────────────────────────────────────────────────────────

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum HashAlgo {
    /// CRC-32 read from the central directory. Zero body I/O; free
    /// for HTTP / S3. Weak as a cryptographic hash (32 bits) but
    /// exact for change detection.
    Crc32,
    /// MD5 of the uncompressed body. Streams every entry through
    /// a decompressor + hasher in parallel workers. 128 bits.
    Md5,
    /// SHA-256 of the uncompressed body. Same streaming model as
    /// `md5`. 256 bits — the right default for anything security-
    /// adjacent.
    Sha256,
}

impl HashAlgo {
    pub fn needs_body(self) -> bool {
        !matches!(self, HashAlgo::Crc32)
    }
    pub fn label(self) -> &'static str {
        match self {
            HashAlgo::Crc32 => "crc32",
            HashAlgo::Md5 => "md5",
            HashAlgo::Sha256 => "sha256",
        }
    }
}

#[derive(Args, Debug)]
pub struct HashArgs {
    /// Archive. Local path, `http(s)://` URL, or `s3://bucket/key.zip` URL.
    pub archive: String,

    /// Specific entry names to hash. Empty = all entries that pass
    /// `--include` / `--exclude`.
    #[arg(required = false)]
    pub names: Vec<String>,

    /// Hash algorithm.
    #[arg(long, value_enum, default_value_t = HashAlgo::Sha256)]
    pub algo: HashAlgo,

    /// Only hash entries matching this glob (repeatable).
    #[arg(long)]
    pub include: Vec<String>,

    /// Skip entries matching this glob (repeatable).
    #[arg(long)]
    pub exclude: Vec<String>,

    /// Parallel decompress-hash workers (ignored by `--algo crc32`,
    /// which never touches entry bodies).
    #[arg(short = 'P', long, default_value_t = 8)]
    pub parallel: usize,

    /// Password for AES / ZipCrypto entries. `-` reads from a prompt.
    #[arg(short = 'p', long)]
    pub password: Option<String>,
    #[arg(long)]
    pub password_file: Option<PathBuf>,

    /// Emit as JSON lines (`{"name": "...", "algo": "sha256", "hash": "..."}`)
    /// instead of the default `<hex> <name>` tabular output.
    #[arg(long)]
    pub json: bool,

    #[arg(short = 'q', long)]
    pub quiet: bool,
    #[arg(short = 'v', long)]
    pub verbose: bool,
    /// Fail (exit non-zero) when any entry is skipped (AES-encrypted
    /// without a password, read error, etc.). Default: skip + warn
    /// summary on stderr. #186.
    #[arg(long)]
    pub strict: bool,
}

// ── Aggregate ─────────────────────────────────────────────────────────────

#[derive(Args, Debug)]
pub struct AggregateArgs {
    /// Archives (local / `http(s)://` / `s3://`); S3 bucket-globs
    /// expand via `ListObjectsV2`. Counts sum across shards.
    #[arg(required = true, value_name = "ARCHIVE")]
    pub archives: Vec<String>,

    /// Facet field leaf (`--facet '.event.kind'` → `--by kind`).
    /// Required unless `--fields` is set.
    #[arg(long, value_name = "FIELD")]
    pub by: Option<String>,

    /// List the facet fields available in this archive, one per
    /// line, and exit. Mutually exclusive with `--by`.
    #[arg(long, conflicts_with = "by")]
    pub fields: bool,

    /// Limit output to the top N values by count. 0 = all.
    #[arg(long, default_value_t = 0usize)]
    pub top: usize,

    /// Emit as JSON (one object per line: `{"value": ..., "count": N}`)
    /// instead of the default tabular layout.
    #[arg(long)]
    pub json: bool,

    /// Phase-6 index cache directory; mirrors `tzip query`'s flag.
    /// Remote archives populate + consult this cache for repeat
    /// `aggregate` calls. Local archives ignore it.
    #[arg(long, value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,

    #[arg(long, value_name = "MB", default_value_t = 256u64)]
    pub cache_size_mb: u64,

    /// Phase-6b RAM-tier cap. `0` disables the in-process LRU
    /// (disk-only). Omitted → 64 MB default.
    #[arg(long, value_name = "MB")]
    pub cache_ram_mb: Option<u64>,

    /// Password for AES-encrypted archives. Needed to decrypt
    /// `.tzip/facets.v1/*` sentinels (PR #69 fix #2). Not needed
    /// on plain archives.
    #[arg(short = 'p', long)]
    pub password: Option<String>,

    #[arg(long, conflicts_with = "password")]
    pub password_file: Option<PathBuf>,

    /// Exit non-zero on any shard skip. See #186.
    #[arg(long)]
    pub strict: bool,

    #[arg(short = 'q', long)]
    pub quiet: bool,
    #[arg(short = 'v', long)]
    pub verbose: bool,
}

#[derive(Clone, Debug)]
pub struct AggregateOptions {
    pub archives: Vec<String>,
    pub by: Option<String>,
    pub fields: bool,
    pub top: usize,
    pub json: bool,
    pub cache: Option<crate::indexcache::IndexCacheSpec>,
    pub password: Option<String>,
    pub strict: bool,
    pub quiet: bool,
    pub verbose: bool,
}

impl AggregateArgs {
    pub fn into_options(self) -> Result<AggregateOptions> {
        if self.by.is_none() && !self.fields {
            bail!("tzip aggregate: pass --by FIELD or --fields");
        }
        let password =
            resolve_password(self.password.as_deref(), self.password_file.as_deref())?;
        Ok(AggregateOptions {
            archives: self.archives,
            by: self.by,
            fields: self.fields,
            top: self.top,
            json: self.json,
            cache: cache_spec_from_flags_with_ram(
                self.cache_dir,
                self.cache_size_mb,
                self.cache_ram_mb,
            ),
            password,
            strict: self.strict,
            quiet: self.quiet,
            verbose: self.verbose,
        })
    }
}

// ── Query (SQL via DuckDB) ─────────────────────────────────────────────────

#[derive(Args, Debug)]
pub struct QueryArgs {
    /// Archives to query. Local, `http(s)://`, `s3://bucket/key.zip`
    /// (shard globs expand via ListObjectsV2). Shards UNION'd under
    /// the DuckDB `tzip` view for one SELECT across every shard.
    #[arg(required = true, value_name = "ARCHIVE")]
    pub archives: Vec<String>,

    /// SQL to run. The columnar sidecar is registered as a view
    /// named `tzip`, so `SELECT status, COUNT(*) FROM tzip GROUP BY
    /// status` is the most common shape. Multiple statements are
    /// allowed; terminate each with `;`.
    #[arg(short = 's', long = "sql", value_name = "SQL")]
    pub sql: String,

    /// Output format. `box` (default): DuckDB's box-drawing tabular
    /// output. `json`: one JSON record per row. `csv`: CSV with a
    /// header row.
    #[arg(long, value_enum, default_value_t = QueryFormatArg::Box)]
    pub format: QueryFormatArg,

    /// Password for AES-encrypted archives. The sidecar itself is a
    /// Store entry and typically not encrypted, but the archive's
    /// EOCD / CDR parse paths still need it on AES-sealed archives.
    #[arg(short = 'p', long)]
    pub password: Option<String>,

    /// Client-side on-disk LRU cache for sidecar reads. Empty value
    /// = platform-standard cache dir; omit the flag to skip caching.
    #[arg(long, value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,

    /// Cap on the on-disk cache size in megabytes. Oldest entries
    /// are evicted first when the budget is exceeded. Default 256 MB.
    #[arg(long, value_name = "MB", default_value_t = 256u64)]
    pub cache_size_mb: u64,

    /// Phase-6b RAM-tier cap. `0` disables the in-process LRU
    /// (disk-only). Omitted → 64 MB default.
    #[arg(long, value_name = "MB")]
    pub cache_ram_mb: Option<u64>,

    #[arg(short = 'q', long)]
    pub quiet: bool,
    #[arg(short = 'v', long)]
    pub verbose: bool,
}

#[derive(Copy, Clone, Debug, clap::ValueEnum)]
pub enum QueryFormatArg {
    Box,
    Json,
    Csv,
}

impl QueryArgs {
    pub fn into_options(self) -> Result<crate::query::QueryOpts> {
        let format = match self.format {
            QueryFormatArg::Box => crate::query::QueryFormat::Box,
            QueryFormatArg::Json => crate::query::QueryFormat::Json,
            QueryFormatArg::Csv => crate::query::QueryFormat::Csv,
        };
        Ok(crate::query::QueryOpts {
            archives: self.archives,
            sql: self.sql,
            format,
            password: self.password,
            cache: cache_spec_from_flags_with_ram(
                self.cache_dir,
                self.cache_size_mb,
                self.cache_ram_mb,
            ),
        })
    }
}

// ── Jq (streamed JSON filter) ──────────────────────────────────────────────

#[derive(Args, Debug)]
pub struct JqArgs {
    /// Filter source, same syntax as `jq`'s. Compiled once;
    /// executed per JSON entry.
    pub filter: String,

    /// Archives to stream through the filter (shard fan-out):
    /// local paths, `http(s)://` URLs, `s3://bucket/key.zip`
    /// URLs, or `s3://bucket/prefix/*.zip` globs (expanded via
    /// ListObjectsV2).
    #[arg(required = true, value_name = "ARCHIVE")]
    pub archives: Vec<String>,

    /// Entry-name glob(s) to apply the filter to (repeatable).
    /// Default: `*.json` + `*.jsonl`.
    #[arg(long, value_name = "GLOB")]
    pub include: Vec<String>,

    /// Raw output: strings print without their JSON quotes. Same
    /// semantic as `jq -r`.
    #[arg(short = 'r', long)]
    pub raw_output: bool,

    /// Prefix every output line with `<archive>:<entry>\t` so
    /// cross-shard streams stay traceable to their source.
    #[arg(long)]
    pub entry_prefix: bool,

    /// Password for AES-encrypted entries.
    #[arg(short = 'p', long)]
    pub password: Option<String>,

    /// Concurrent entries decoded + filtered within one archive.
    /// Each worker opens its own backing source so remote Range
    /// GETs overlap and local body-decode uses N cores. Mirrors
    /// `tzip grep`'s flag.
    #[arg(long, default_value_t = 8)]
    pub inner_jobs: usize,

    /// Keep index entries in the client-side on-disk LRU cache
    /// under this directory. Same semantic as `tzip query`.
    #[arg(long, value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,

    #[arg(long, value_name = "MB", default_value_t = 256u64)]
    pub cache_size_mb: u64,

    /// Phase-6b RAM-tier cap. `0` disables the in-process LRU
    /// (disk-only). Omitted → 64 MB default.
    #[arg(long, value_name = "MB")]
    pub cache_ram_mb: Option<u64>,

    /// Exit non-zero if any entry was skipped (JSON parse error,
    /// body decode error, filter error, …). Default is tolerant:
    /// per-entry failures are logged with `-v` and the run exits 0.
    #[arg(long)]
    pub strict: bool,

    #[arg(short = 'q', long)]
    pub quiet: bool,
    #[arg(short = 'v', long)]
    pub verbose: bool,
}

impl JqArgs {
    pub fn into_options(self) -> Result<crate::jq::JqOpts> {
        Ok(crate::jq::JqOpts {
            archives: self.archives,
            filter: self.filter,
            include: self.include,
            raw_output: self.raw_output,
            entry_prefix: self.entry_prefix,
            password: self.password,
            inner_jobs: self.inner_jobs,
            cache: cache_spec_from_flags_with_ram(
                self.cache_dir,
                self.cache_size_mb,
                self.cache_ram_mb,
            ),
            strict: self.strict,
            quiet: self.quiet,
            verbose: self.verbose,
        })
    }
}

/// `--cache-dir` + `--cache-size-mb` → IndexCacheSpec with explicit
/// RAM-tier budget. `ram_mb = Some(0)` disables RAM; `None` = 64 MB.
pub(crate) fn cache_spec_from_flags_with_ram(
    dir: Option<PathBuf>,
    size_mb: u64,
    ram_mb: Option<u64>,
) -> Option<crate::indexcache::IndexCacheSpec> {
    let dir = match dir {
        None => return None,
        Some(p) if p.as_os_str().is_empty() => {
            match crate::indexcache::IndexCache::default_dir() {
                Some(d) => d,
                None => return None,
            }
        }
        Some(p) => p,
    };
    let ram_max_bytes = match ram_mb {
        Some(0) => None,
        Some(mb) => Some(mb.saturating_mul(1024 * 1024)),
        None => Some(crate::indexcache::DEFAULT_RAM_MAX_BYTES),
    };
    Some(crate::indexcache::IndexCacheSpec {
        dir,
        max_bytes: size_mb.saturating_mul(1024 * 1024),
        ram_max_bytes,
    })
}

// ── Verify (#188 manifest-v2 check) ───────────────────────────────────────

#[derive(Args, Debug)]
pub struct VerifyArgs {
    pub archive: PathBuf,
    #[arg(short = 'p', long)]
    pub password: Option<String>,
    #[arg(long, conflicts_with = "password")]
    pub password_file: Option<PathBuf>,
    /// Skip the per-segment SHA-256 hash pass. Default: hash every
    /// claimed segment body and compare to the manifest. `--fast`
    /// keeps the cheap offset / size / CDR-index checks but no
    /// tamper detection. See #197.
    #[arg(long)]
    pub fast: bool,
    /// #234: verify an ML-DSA-65 signature against this public-key
    /// file. Repeatable; passes when `.tzip/sig.v1` carries any
    /// signature matching any supplied verifier. Independent of the
    /// v2 manifest check — both must pass for exit 0.
    #[arg(long, value_name = "PATH")]
    pub signer: Vec<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct VerifyOptions {
    pub archive: PathBuf,
    pub password: Option<String>,
    pub fast: bool,
    pub signers: Vec<PathBuf>,
}

impl VerifyArgs {
    pub fn into_options(self) -> Result<VerifyOptions> {
        Ok(VerifyOptions {
            archive: self.archive,
            password: resolve_password(
                self.password.as_deref(),
                self.password_file.as_deref(),
            )?,
            fast: self.fast,
            signers: self.signer,
        })
    }
}

// ── Ingest (#184) ─────────────────────────────────────────────────────────

#[derive(Args, Debug)]
pub struct IngestArgs {
    pub archive: PathBuf,
    #[arg(required = true)]
    pub paths: Vec<PathBuf>,
    #[arg(short = 'm', long, value_enum, default_value_t = Method::Deflate)]
    pub method: Method,
    #[arg(short = 'x', long, default_value_t = 6)]
    pub level: u32,
    /// Opt out of PDF preflate even when the feature is built in.
    #[arg(long)]
    pub no_pdf_recompress: bool,
    /// Opt out of per-page PDF full-text index (default on when
    /// `pdf-metadata` is built).
    #[arg(long)]
    pub no_pdf_fulltext: bool,
    /// Content-addressed dedup; skip duplicate bodies (#183).
    #[arg(long)]
    pub dedup: bool,
    #[arg(short = 'q', long)]
    pub quiet: bool,
    #[arg(short = 'v', long)]
    pub verbose: bool,
    /// Hybrid PQC recipient public key(s). See `tzip create --recipient`.
    #[arg(long = "recipient", value_name = "PK.pem")]
    pub recipient: Vec<PathBuf>,
}

#[derive(Args, Debug)]
pub struct PdfSearchArgs {
    pub term: String,
    pub archive: PathBuf,
    #[arg(short = 'q', long)]
    pub quiet: bool,
}

#[derive(Args, Debug)]
pub struct DaemonArgs {
    /// JSON config path. Defaults to `~/.config/tzipd/config.json`.
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// PID file path. Removed on clean exit.
    #[arg(long, value_name = "PATH")]
    pub pid_file: Option<PathBuf>,
    #[arg(short = 'q', long)]
    pub quiet: bool,
    #[arg(short = 'v', long)]
    pub verbose: bool,
}

// `KeygenArgs` / `SignAlgo` → `cmd/pqc/keygen.rs`; `SignArgs` / `SignOptions` → `cmd/pqc/sign.rs`. Re-exported at the top.
