use anyhow::{bail, Context, Result};
use clap::parser::ValueSource;
use clap::{ArgMatches, Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

pub use crate::method::Method;
pub use crate::options::{Options, UserSetFlags};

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

    /// Modify an existing ZIP: add / replace entries, delete entries via `--delete`.
    /// Works against local archives and `s3://bucket/key.zip` targets; `s3://`
    /// updates are atomic (CompleteMultipartUpload with `If-Match`) and avoid
    /// staging the whole object locally.
    U(UpdateArgs),

    /// List entries in an archive.
    #[command(alias = "l")]
    Ls(LsArgs),

    /// Stream a single entry's decrypted + decompressed bytes to stdout.
    Cat(CatArgs),

    /// Extract one or more entries (or the whole archive).
    #[command(alias = "extract")]
    X(ExtractArgs),

    /// Search for a regex pattern across many archives in parallel.
    /// Works against local paths, http(s):// URLs, or s3://bucket/key
    /// URLs. S3 bucket-globbing (`s3://bucket/prefix/*.zip`) is
    /// expanded via ListObjectsV2. See `tzip grep --help` for all
    /// fan-out, filter, and checkpoint flags.
    #[command(alias = "g")]
    Grep(GrepArgs),

    /// Mount an archive as a read-only (or `--write`) filesystem.
    /// Linux FUSE3 and macOS FSKit (15.4+) share the same CLI
    /// surface and semantics — same flags, same cache, same
    /// commit-on-unmount journal when `--write` is passed.
    Mount(MountArgs),

    /// Serve one local archive over HTTP, read-only, with Range
    /// support. The archive's raw bytes live at `/<name>.zip` (what
    /// tzip's own `http://` reader consumes: `tzip ls/cat/x/mount`
    /// work against it unchanged); single decompressed entries at
    /// `/<name>.zip/<entry>`. No auth: put Tailscale / Caddy / nginx
    /// in front for that.
    Serve(ServeArgs),

    /// List entries across one or more archives matching CDR-side
    /// filters (name glob, size, mtime). Body-free — never fetches
    /// entry contents, so it's essentially free on remote archives.
    /// Same `-P` fan-out + S3 bucket globbing as `tzip grep`.
    #[command(alias = "f")]
    Find(FindArgs),

    /// Last N entries of one or more archives, by either the order
    /// they were added (CDR position proxy) or their mtime. Body-
    /// free, same shard fan-out as `find`.
    Tail(TailArgs),

    /// Benchmark tzip against system `7z` / `zip` / `unzip` on a
    /// reproducible corpus. Measures create speed, extract speed, list
    /// speed, output size, and compression ratio. External tools are
    /// detected on PATH and skipped when missing.
    Bench(BenchArgs),

    /// Body-free CDR comparison of two archives. Reports entries
    /// added in b, removed from a, and changed (same name, different
    /// crc32 or size). Works on local paths, http(s):// URLs, and
    /// s3://bucket/key URLs. Exit status: 0 = identical, 1 = differ,
    /// 2 = error.
    #[command(alias = "d")]
    Diff(DiffArgs),

    /// Hash entries in an archive. `--algo crc32` reads the CRC
    /// straight out of the central directory — zero body I/O, free
    /// for HTTP/S3. `--algo md5` or `--algo sha256` streams each
    /// entry's body through a hasher (decompression + decrypt done
    /// in parallel workers, same model as `tzip x`).
    #[command(alias = "h")]
    Hash(HashArgs),

    /// Aggregate over a per-field facet index built by
    /// `tzip create --facet '.field'`. Emits a sorted count-by-value
    /// table in milliseconds, no body decode — the archive is the
    /// database. `tzip aggregate --fields archive.zip` lists the
    /// available facets.
    #[command(alias = "agg")]
    Aggregate(AggregateArgs),

    /// Run a SQL query against an archive's columnar sidecar built
    /// by `tzip create --write-columnar schema.json`. Dispatches to
    /// the system `duckdb` CLI with the Parquet entry registered as
    /// a view named `tzip`. Handles everything Elastic's aggregation
    /// DSL does (grouping, histograms via date_trunc, percentiles,
    /// joins) and more. Requires `duckdb` on PATH (brew/apt install).
    Query(QueryArgs),

    /// Stream JSON entries through a jq filter. For every entry in
    /// every passed archive matching `--include` (default `*.json`
    /// + `*.jsonl`), decompresses the body, parses it as JSON,
    /// applies the filter, and emits each output value on its own
    /// line. Same `-r/--raw-output` semantic as real jq. Supports
    /// shard fan-out (local paths, http(s)://, s3://bucket/*.zip).
    Jq(JqArgs),
}

// ── Create ─────────────────────────────────────────────────────────────────

#[derive(Args, Debug)]
pub struct CreateArgs {
    /// Output archive path (.zip, or .7z for solid LZMA2).
    pub archive: PathBuf,

    /// One or more input files or directories. With `--apfs-device`, these
    /// are interpreted as absolute in-volume paths; omit them to archive
    /// the whole volume.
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

    /// Compute and stash MD5 of every entry's plaintext in a tzip-native
    /// extra field, so later `tzip hash --algo md5` reads can skip the
    /// body-decode round-trip. Hashing fuses with the CRC pass so the
    /// extra cost is roughly a single memcpy over each uncompressed
    /// body. Other tools ignore the field per APPNOTE.
    #[arg(long)]
    pub write_md5: bool,

    /// Same as `--write-md5` but for SHA-256. Can be combined with
    /// `--write-md5`; both digests land in the same entry.
    #[arg(long)]
    pub write_sha256: bool,

    /// Write a minimal-perfect-hash index over entry names as a
    /// `.tzip/names.v1` entry at the end of the archive. Lets
    /// `tzip cat NAME` / `tzip x NAME` / entry-lookup paths run in
    /// O(1) time regardless of archive size. ~3 bits per entry,
    /// built in milliseconds per million names. Other tools see it
    /// as a normal (small) ZIP entry and ignore it.
    #[arg(long)]
    pub index_names: bool,

    /// Build a hashed inverted term index over text entries whose
    /// name matches this glob (repeatable). Stored as `.tzip/terms.v1`
    /// inside the archive. Later `tzip grep LITERAL archive.zip`
    /// consults the index to find the set of entries that could
    /// contain each literal token, then runs its regex scan only
    /// against those — sub-second grep across archives where the
    /// term is rare. Regex queries that don't contain any literal
    /// tokens fall back to full linear scan.
    #[arg(long, value_name = "GLOB")]
    pub index_terms: Vec<String>,

    /// Build a per-field facet index over JSON entries whose name
    /// matches `--index-terms` (repeatable). Spec is a jq-style
    /// dot-path, e.g. `.status_code` or `.event.kind`. Stored as
    /// `.tzip/facets.v1/<leaf>` inside the archive. Later
    /// `tzip aggregate --by <leaf> --count archive.zip` returns a
    /// sorted count-by-value table in milliseconds, with no body
    /// decode. String / number / bool values are counted as-is;
    /// missing or non-scalar fields fall into a `__missing__`
    /// bucket so totals always equal entry counts.
    #[arg(long, value_name = "PATH")]
    pub facet: Vec<String>,

    /// Build a Parquet columnar sidecar over JSON entries whose name
    /// matches `--index-terms`. Stored as `.tzip/columnar.v1.parquet`
    /// inside the archive. Enables deep SQL aggregations via
    /// `tzip query --sql "..." archive.zip`, which dispatches to the
    /// system `duckdb` CLI.
    ///
    /// Without `--columnar-schema`, tzip auto-infers the schema from
    /// the first 128 JSON entries matching `--index-terms` (Phase
    /// 5c). To hand-author the schema, see `src/index/columnar.rs`
    /// for the format and pass `--columnar-schema SCHEMA.json`.
    #[arg(long)]
    pub write_columnar: bool,

    /// Optional explicit columnar schema for `--write-columnar`.
    /// When omitted, the schema is auto-inferred from the first
    /// 128 JSON entries matching `--index-terms`. Only meaningful
    /// with `--write-columnar`.
    #[arg(long, value_name = "SCHEMA.json", requires = "write_columnar")]
    pub columnar_schema: Option<PathBuf>,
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

    /// Delete archive entries matching this glob. Repeatable.
    /// Works against local archives and `s3://bucket/key.zip` targets;
    /// an `s3://` delete rewrites the CDR with shifted offsets and
    /// assembles the composed object server-side via UploadPartCopy
    /// over surviving byte ranges.
    #[arg(long)]
    pub delete: Vec<String>,

    /// Resume an interrupted `s3://` multipart upload by its
    /// UploadId (shown in tzip's prior failure message). tzip
    /// queries S3 for the parts already uploaded under that
    /// UploadId and picks up from the next part number. The new
    /// invocation's inputs MUST match the original run byte-for-
    /// byte (same source ETag, same new entries, same
    /// compression flags) — otherwise the composed object would
    /// be corrupt. v1: append-only (not `--delete`, not single-PUT).
    #[arg(long, value_name = "UPLOAD_ID")]
    pub resume_upload_id: Option<String>,

    /// Spot-check every part being resumed by regenerating its
    /// bytes locally and comparing MD5 against the ETag `ListParts`
    /// returned. Any mismatch aborts before `Complete`, so a resume
    /// against drifted inputs (edited new-entry file, different
    /// compression flags) fails loudly instead of writing a corrupt
    /// composed object. Costs one re-hash per resumed tail part;
    /// Phase-A UploadPartCopy parts are already covered by the
    /// source-ETag If-Match guard that runs first. Requires
    /// `--resume-upload-id`.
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

    /// Append a new term-index segment covering newly added entries
    /// whose name matches `glob` (repeatable). `tzip grep` unions
    /// posting lists from every segment before narrowing candidates.
    #[arg(long, value_name = "GLOB")]
    pub index_terms: Vec<String>,

    /// Append a new facet segment accumulating counts on added
    /// entries for jq-style field path. Multiple segments per
    /// field are summed at `tzip aggregate` time.
    #[arg(long, value_name = "PATH")]
    pub facet: Vec<String>,

    /// Append a columnar Parquet segment (Phase 5b). Append-mode
    /// emits `.tzip/columnar.v1.parquet.segN` from the added
    /// entries' JSON bodies; `tzip query` reads base + every
    /// segment via DuckDB's `read_parquet([..])` UNION. Schema is
    /// auto-loaded from the existing base sidecar's Parquet
    /// metadata — `tzip create --write-columnar schema.json` must
    /// have been run at least once. To use a different schema on
    /// the segment, pass `--columnar-schema PATH`.
    #[arg(long)]
    pub write_columnar: bool,

    /// Optional schema override for `--write-columnar` on append.
    /// Only meaningful with `--write-columnar`; if omitted, the
    /// schema is auto-loaded from the base sidecar.
    #[arg(long, value_name = "SCHEMA.json", requires = "write_columnar")]
    pub columnar_schema: Option<PathBuf>,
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

    /// Phase-6 index cache directory. On remote archives
    /// (`http(s)://`, `s3://`) the central directory itself is
    /// cached here keyed on `(url, ETag)` — a 1 M-entry
    /// archive's cold ~70 MB CDR fetch drops to a ~2 KB local
    /// read on repeat `tzip ls`. Local archives ignore this.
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

    /// HTTP wire protocol the server speaks. Repeatable — operators
    /// can stack adapters against the same archive.
    ///
    /// REQUIRED: `tzip serve` refuses to start without at least one
    /// `--serve-protocol`. Each protocol gates BOTH the read and
    /// write verbs it defines.
    ///
    /// Current protocols:
    ///
    ///   * `tzip-v1` — #159 shape: raw archive bytes + the
    ///     `/<archive>/<entry>` decompressed-entry endpoint that
    ///     tzip's own HTTP readers (`ls`, `cat`, `x`, `grep`,
    ///     `mount`) rely on. Read-only.
    ///   * `s3-subset` — S3 REST subset: raw archive object with
    ///     Range reads + `PutObject` / full multipart with
    ///     `If-Match` CAS for atomic replace or large-archive
    ///     edits. No per-entry endpoint.
    ///   * `tzip-mpu-v1` — tzip-native entry verbs:
    ///     `POST /<archive>/_entries/<name>` adds one entry,
    ///     `DELETE /<archive>/_entries/<name>` removes one. Server
    ///     handles the CDR work; clients doing small mount commits
    ///     skip the CDR-parse-and-re-encode work s3-subset forces.
    ///     Supports `If-Match` and `If-None-Match: *` CAS.
    ///     ALSO adds a resumable chunked-upload endpoint under
    ///     `/<archive>/_resumable[/<id>[/complete]]` (POST start,
    ///     PATCH append with `Content-Range`, GET committed-offset,
    ///     DELETE abort, POST /complete with `X-Tzip-Entry-Name`).
    ///     Useful for large entries over flaky networks.
    ///   * `webdav-v1` — WebDAV. `OPTIONS` advertises `DAV: 1`;
    ///     `PROPFIND` returns Multi-Status XML listings (Depth: 0
    ///     and 1); PUT adds/replaces an entry, DELETE removes one,
    ///     MKCOL is accepted as a no-op (ZIP dirs inferred from
    ///     prefixes). GET continues to serve entry bodies, so
    ///     Finder / davfs2 / Cyberduck can mount a tzip archive
    ///     end-to-end. Pair with `--read-only` to disable writes.
    ///
    /// For today's #159 read-only behaviour pass
    /// `--serve-protocol tzip-v1`. To stack them,
    /// `--serve-protocol tzip-v1 --serve-protocol s3-subset`.
    #[arg(long, value_name = "NAME")]
    pub serve_protocol: Vec<String>,

    /// Force every enabled `--serve-protocol` into read-only mode.
    /// Useful when a write-capable protocol is enabled for its
    /// reads but writes should be rejected (staging / demos). A
    /// no-op for RO-only protocols like `tzip-v1`.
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

    #[arg(short = 'q', long)]
    pub quiet: bool,
    #[arg(short = 'v', long)]
    pub verbose: bool,
}

#[derive(Args, Debug)]
pub struct TailArgs {
    /// Archives to tail. Local paths, `http(s)://` URLs, or
    /// `s3://bucket/key.zip` URLs. S3 URLs may contain `*` / `?`
    /// wildcards in the key portion (expanded via ListObjectsV2).
    /// Results across all shards are merged into one global top-N.
    #[arg(required = true)]
    pub archives: Vec<String>,

    /// Number of entries to return.
    #[arg(short = 'n', long, default_value_t = 10)]
    pub n: usize,

    /// Which "last" the `-n N` applies to. `added` uses CDR
    /// position (approximates archive-write order; see
    /// `src/cmd/tail.rs` for the caveat on rebuilt archives);
    /// `mtime` uses the DOS mtime stored on each entry (the
    /// source file's mtime at archive time).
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

/// Sort key for `tzip tail`. Lives here (next to its clap
/// counterpart) rather than in `src/cmd/tail.rs` to avoid a
/// `cli ↔ tail` module cycle — `TailOptions` is defined in
/// `cli`, so if `tail` owned the enum we'd have cycles in
/// both directions.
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
    /// Directory to use as the input corpus. If omitted, a
    /// deterministic synthetic corpus is generated in a tempdir
    /// (mix of text + random binary, ~50 MB default or ~5 MB with
    /// `--quick`).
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

    /// Compare tzip's internal compression methods against each
    /// other on the given corpus instead of against external tools.
    /// Repeatable / comma-separated. Known values: `store`,
    /// `deflate`, `zstd`. Example:
    ///
    ///   tzip bench --corpus ./pdfs --methods store,deflate,zstd
    ///
    /// Reports size, create wall-clock, and extract wall-clock per
    /// method. External-tool rows (zip / 7z / unzip) are suppressed
    /// in this mode — the comparison is strictly tzip vs tzip.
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

    /// One or more archives. Local paths, `http(s)://` URLs, or
    /// `s3://bucket/key.zip` URLs. S3 URLs may contain `*` / `?`
    /// wildcards in the key portion (expanded via ListObjectsV2).
    /// Local file globs are handled by your shell.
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

    /// Phase-6 index cache directory; mirrors `tzip query`'s flag.
    /// Remote archives populate + consult this cache for
    /// `.tzip/terms.v1` posting lists. Repeated greps across the
    /// same remote archive skip the term-index Range GET.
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

    #[arg(short = 'q', long)]
    pub quiet: bool,

    #[arg(short = 'v', long)]
    pub verbose: bool,
}

#[derive(Args, Debug)]
pub struct MountArgs {
    /// Archive. Accepts a local path, `http(s)://` URL, or
    /// `s3://bucket/key` URL. Not required for `--install`,
    /// `--uninstall`, or `--replay-journal` (which reads the
    /// archive path from the journal header).
    #[arg(required_unless_present_any = ["install", "uninstall", "replay_journal"])]
    pub archive: Option<String>,
    /// Mount point (must exist, be empty, and be writable to the
    /// current user — standard FUSE requirements). Not required for
    /// `--install`, `--uninstall`, or `--replay-journal`.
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

    /// Open the mount read-write. Edits (create, write, unlink, mkdir,
    /// rmdir, truncate) are journaled in memory and committed to the
    /// archive atomically on unmount via `tzip u`. Linux FUSE3 only in
    /// this release — a crash before unmount loses the pending
    /// changes but never corrupts the archive. Local archives only;
    /// HTTP/S3 mounts stay read-only.
    #[arg(long)]
    pub write: bool,

    /// Disable the on-disk write-journal that `--write` enables by
    /// default. The journal lets `tzip mount --replay-journal` recover
    /// pending edits if the mount process dies before unmount; `--no-
    /// journal` turns that off at the cost of losing recoverability.
    /// Only meaningful with `--write`.
    #[arg(long, requires = "write")]
    pub no_journal: bool,

    /// Seconds between periodic checkpoints — automatic `commit()`s
    /// that flush pending edits to the archive and rotate the
    /// write-journal. A crash between checkpoints replays at most
    /// this much work instead of everything since mount. `0` disables
    /// periodic checkpointing (unmount-only commit, the Phase-2
    /// behaviour). Only meaningful with `--write`; capped to at least
    /// 10 seconds to avoid thrashing.
    #[arg(long, default_value_t = 300, value_name = "SECONDS")]
    pub checkpoint_every: u64,

    /// Size budget (MiB) for the disk-backed read cache. When
    /// writable mounts attach a journal, a second cache tier under
    /// the session dir keeps decompressed entry bodies around so
    /// large archives don't thrash the RAM LRU. `0` disables
    /// (RAM-only reads). Only meaningful with `--write` + a journal;
    /// `--no-journal` skips the disk cache regardless.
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

    /// Replay a previously-interrupted writable-mount session from
    /// its on-disk journal (issue #128 Phase 2). Doesn't mount —
    /// re-applies the recorded mutations against a fresh `VirtualFs`
    /// over the archive and commits via `tzip u --atomic`. The
    /// archive path is read from the journal header; override with
    /// `--archive` on the positional slot if you've moved the file.
    /// On successful commit, the session dir is deleted.
    #[arg(long, value_name = "SESSION_DIR", conflicts_with_all = ["install", "uninstall", "write"])]
    pub replay_journal: Option<PathBuf>,

    #[arg(short = 'p', long)]
    pub password: Option<String>,

    #[arg(long, conflicts_with = "password")]
    pub password_file: Option<PathBuf>,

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

    /// Phase-6 index cache directory. Caches the central
    /// directory keyed on `(url, ETag)`. Repeat `tzip x` of a
    /// few entries from a huge remote archive drop the ~70 B
    /// × entries CDR refetch to a local read. Local archives
    /// ignore this.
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
        let cpu_jobs = self
            .jobs
            .unwrap_or_else(|| num_cpus::get_physical().max(1));

        let read_jobs = parse_read_jobs(&self.read_jobs, cpu_jobs)?;
        let walk_jobs = self.walk_jobs.unwrap_or_else(|| cpu_jobs.min(4).max(1));

        let solid = self.solid
            || self
                .archive
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.eq_ignore_ascii_case("7z"))
                .unwrap_or(false);

        let password = resolve_password(self.password.as_deref(), self.password_file.as_deref())?;

        // Only mutated inside the `--apfs-device` cfg block below.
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
            bail!(
                "need at least one input path \
                 (or use --apfs-device to archive a whole APFS volume)"
            );
        }

        Ok(Options {
            archive: self.archive,
            paths,
            method: self.method,
            level: self.level,
            cpu_jobs,
            read_jobs,
            walk_jobs,
            password,
            sort: self.sort,
            exclude: self.exclude,
            quiet: self.quiet,
            verbose: self.verbose,
            keep_cache: self.keep_cache,
            streaming: self.streaming,
            solid,
            tui: self.tui,
            classic_walk: self.classic_walk,
            dispatch_io: self.dispatch_io,
            usb_info: self.usb_info,
            warn_contention: self.warn_contention,
            #[cfg(any(
                all(feature = "raw-apfs", target_os = "macos"),
                target_os = "linux"
            ))]
            raw_block: self.raw_block,
            #[cfg(all(feature = "raw-apfs", any(target_os = "macos", target_os = "linux")))]
            apfs_device: self.apfs_device,
            #[cfg(all(feature = "io-uring", target_os = "linux"))]
            io_uring: self.io_uring,
            basename_only: self.basename_only,
            user_flags,
            update: false,
            delete: Vec::new(),
            resume_upload_id: None,
            verify_resume: false,
            atomic: false,
            write_md5: self.write_md5,
            write_sha256: self.write_sha256,
            index_names: self.index_names,
            index_terms: self.index_terms,
            facet: self.facet,
            // Phase 5c: same mapping as UpdateArgs.
            //   `--write-columnar` alone              → Some(empty PathBuf) = auto-infer.
            //   `--write-columnar --columnar-schema P` → Some(P)            = explicit file.
            //   flag absent                           → None                 = no columnar.
            // The empty-PathBuf sentinel is recognised by
            // `pipeline::run` / `infer_columnar_schema`.
            write_columnar: if self.write_columnar {
                Some(self.columnar_schema.unwrap_or_default())
            } else {
                None
            },
        })
    }
}

impl UpdateArgs {
    pub fn into_options(self, user_flags: UserSetFlags) -> Result<Options> {
        let cpu_jobs = self
            .jobs
            .unwrap_or_else(|| num_cpus::get_physical().max(1));
        let read_jobs = parse_read_jobs(&self.read_jobs, cpu_jobs)?;
        let walk_jobs = self.walk_jobs.unwrap_or_else(|| cpu_jobs.min(4).max(1));

        let solid = self
            .archive
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.eq_ignore_ascii_case("7z"))
            .unwrap_or(false);
        if solid {
            bail!(".7z archives do not support `u` — rebuild the .7z from source");
        }

        let password = resolve_password(self.password.as_deref(), self.password_file.as_deref())?;

        if self.paths.is_empty() && self.delete.is_empty() {
            bail!("`tzip u` needs at least one input path or --delete GLOB");
        }

        Ok(Options {
            archive: self.archive,
            paths: self.paths,
            method: self.method,
            level: self.level,
            cpu_jobs,
            read_jobs,
            walk_jobs,
            password,
            sort: self.sort,
            exclude: self.exclude,
            quiet: self.quiet,
            verbose: self.verbose,
            keep_cache: self.keep_cache,
            streaming: false,
            solid: false,
            tui: self.tui,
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
            basename_only: self.basename_only,
            user_flags,
            update: true,
            delete: self.delete,
            resume_upload_id: self.resume_upload_id,
            verify_resume: self.verify_resume,
            atomic: self.atomic,
            // Explicit `--write-md5` / `--write-sha256` on `tzip u`.
            // `run_update` may additionally set these to `true` after
            // peeking the archive, if the existing entries already
            // carry digests — so added/replaced entries match the
            // archive's existing format.
            write_md5: self.write_md5,
            write_sha256: self.write_sha256,
            // `tzip u`'s indexing flags land as a new `.segN` for
            // each requested index kind (Phase 4). Append-mode
            // specifically only rewrites the index segment covering
            // the added entries; existing segments stay untouched.
            // Rebuild mode treats these like a fresh create (full
            // index over the merged entry set).
            index_names: self.index_names,
            index_terms: self.index_terms,
            facet: self.facet,
            // Phase 5b: append-mode emits a Parquet segment.
            //   `--write-columnar` alone  → Some(empty PathBuf) =
            //     auto-load schema from the existing base sidecar.
            //   `--write-columnar --columnar-schema PATH` →
            //     Some(PATH) = override with this schema.
            //   flag absent → None = don't emit a columnar segment.
            // The empty-PathBuf sentinel is recognised by
            // `resolve_columnar_schema_for_update`.
            write_columnar: if self.write_columnar {
                Some(self.columnar_schema.unwrap_or_default())
            } else {
                None
            },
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
        })
    }
}

// ── helpers ───────────────────────────────────────────────────────────────

fn parse_read_jobs(raw: &str, cpu_jobs: usize) -> Result<usize> {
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

fn resolve_password(password: Option<&str>, password_file: Option<&std::path::Path>) -> Result<Option<String>> {
    if let Some(pf) = password_file {
        let text = std::fs::read_to_string(pf)
            .with_context(|| format!("read password file {}", pf.display()))?;
        let first = text.lines().next().unwrap_or("").to_string();
        if first.is_empty() {
            bail!("password file is empty");
        }
        return Ok(Some(first));
    }
    match password {
        None => Ok(None),
        Some(s) if s == "-" => {
            let pw = rpassword::prompt_password("Password: ").context("read password")?;
            if pw.is_empty() {
                bail!("empty password");
            }
            Ok(Some(pw))
        }
        Some(s) => Ok(Some(s.to_string())),
    }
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
}

// ── Aggregate ─────────────────────────────────────────────────────────────

#[derive(Args, Debug)]
pub struct AggregateArgs {
    /// Archives to aggregate across (Phase 7 shard fan-out). Local
    /// paths, `http(s)://` URLs, and `s3://bucket/key.zip` URLs are
    /// all accepted; `s3://bucket/prefix/*.zip` is expanded via
    /// `ListObjectsV2`. Shell globs for local files are expanded
    /// by your shell before argv. Counts are summed across shards
    /// so `--by status_code shards-*.zip` returns one unified
    /// count-by-value table.
    #[arg(required = true, value_name = "ARCHIVE")]
    pub archives: Vec<String>,

    /// Field (leaf name) to aggregate by. Matches the leaf of the
    /// path used at create time (`--facet '.event.kind'` → use
    /// `--by kind`). Required unless `--fields` is set.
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

    /// Password for AES-encrypted archives. Required to read
    /// the `.tzip/facets.v1/*` sentinels on password-protected
    /// archives — PR #69 fix #2 encrypts those sentinels so
    /// their facet values stay confidential, which means
    /// aggregate needs the password to decrypt them. Not
    /// needed on plain archives.
    #[arg(short = 'p', long)]
    pub password: Option<String>,

    #[arg(long, conflicts_with = "password")]
    pub password_file: Option<PathBuf>,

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
            quiet: self.quiet,
            verbose: self.verbose,
        })
    }
}

// ── Query (SQL via DuckDB) ─────────────────────────────────────────────────

#[derive(Args, Debug)]
pub struct QueryArgs {
    /// Archives to query (Phase 7 shard fan-out). Local paths,
    /// `http(s)://` URLs, and `s3://bucket/key.zip` URLs are all
    /// accepted; `s3://bucket/shards/*.zip` is expanded via
    /// `ListObjectsV2`. Multiple shards are UNION'd via DuckDB's
    /// `read_parquet([...])` under the `tzip` view, so one SELECT
    /// sees every row across every shard.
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

    /// Keep index entries (name/term/facet/columnar sidecars) in a
    /// client-side on-disk LRU cache under this directory. First
    /// query cold-fetches; subsequent queries against the same
    /// remote archive hit the cache. Default: platform-standard
    /// cache dir when `--cache-dir=` is given with an empty value,
    /// or omit the flag entirely to skip caching.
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

/// Resolve `--cache-dir` + `--cache-size-mb` into an
/// `IndexCacheSpec`, with an explicit RAM-tier
/// budget. `ram_mb = Some(0)` disables the RAM tier; `None` uses the
/// Phase-6b default (64 MB). Called by the subcommands that expose
/// `--cache-ram-mb`.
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
