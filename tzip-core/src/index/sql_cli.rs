//! `tzip sql` CLI surface — SQL-over-DuckDB over the columnar sidecar.
//!
//! Renamed from `tzip query` to free that name for the RAG hybrid
//! retrieval subcommand (`tzip-core/src/cmd/rag/query.rs`). The
//! runtime still lives at `crate::query` (= `src/index/query.rs`);
//! only the CLI-visible verb and argv struct names changed.
//!
//! Extracted from `cli.rs` per the pattern established for
//! `KeygenArgs/SignArgs` (#235) and `MountArgs` (#251): keep the
//! subcommand enum variant in `cli.rs`, but let each subcommand's
//! Args struct live next to its runtime.

use anyhow::Result;
use clap::Args;
use std::path::PathBuf;

#[derive(Args, Debug)]
pub struct SqlArgs {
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
    #[arg(long, value_enum, default_value_t = SqlFormatArg::Box)]
    pub format: SqlFormatArg,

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
pub enum SqlFormatArg {
    Box,
    Json,
    Csv,
}

impl SqlArgs {
    pub fn into_options(self) -> Result<crate::query::QueryOpts> {
        let format = match self.format {
            SqlFormatArg::Box => crate::query::QueryFormat::Box,
            SqlFormatArg::Json => crate::query::QueryFormat::Json,
            SqlFormatArg::Csv => crate::query::QueryFormat::Csv,
        };
        Ok(crate::query::QueryOpts {
            archives: self.archives,
            sql: self.sql,
            format,
            password: self.password,
            cache: crate::indexcache::cache_spec_from_flags_with_ram(
                self.cache_dir,
                self.cache_size_mb,
                self.cache_ram_mb,
            ),
        })
    }
}
