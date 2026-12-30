//! tzip binary entry point. All real logic lives in `tzip::*` (see
//! `src/lib.rs`); this file only does argv parsing + dispatch so the
//! same library can be reused by the `libtzip.dylib` cdylib target
//! that the macOS FSKit extension links against.

use anyhow::Result;
use clap::{CommandFactory, FromArgMatches};

use tzip::{aggregate, bench, cli, daemon, diff, find, grep, hash, ingest, jq, keygen, mount, pipeline, query, reader, serve, sign, tail, update, update_http, update_rewrap, update_s3, verify};
#[cfg(feature = "pdf-metadata")]
use tzip::pdf_search;

fn main() -> Result<()> {
    // Restore Unix's default SIGPIPE behaviour: when stdout
    // closes mid-stream (e.g. `tzip ls … | head -5`), be
    // killed quietly by SIGPIPE rather than let the Rust
    // runtime's default SIG_IGN turn the write into an
    // `ErrorKind::BrokenPipe` that bubbles up as
    // `Error: Broken pipe (os error 32)` on stderr + exit 1.
    // The shell convention is "silent clean exit"; every well-
    // behaved CLI (grep, ls, cat) honours it. Must run before
    // any stdout write.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    // Parse via ArgMatches so UserSetFlags::from_matches can distinguish
    // CLI-supplied flags from clap defaults — needed by the auto-tune step.
    let matches = cli::Cli::command().get_matches();
    let cli = cli::Cli::from_arg_matches(&matches)?;
    match cli.command {
        cli::Cmd::Create(args) => {
            let uf = subcommand_user_flags(&matches, "create");
            pipeline::run(args.into_options(uf)?)
        }
        cli::Cmd::U(args) => {
            let uf = subcommand_user_flags(&matches, "u");
            let opts = args.into_options(uf)?;
            // `tzip u` on a non-existent archive falls through to
            // create (matches `7z u`); the modify path is only
            // reached when the file already exists. Dispatching
            // at argv-parse time keeps `pipeline` from depending
            // on `update`, breaking a long-standing module cycle.
            //
            // `--rewrap` (#252) is a body-preserving v1→v2 PQC
            // migration. Runs before the other update branches so it
            // claims every PQC-wrapped archive before the normal
            // update pipeline touches it. `NothingToRewrap` surfaces
            // as exit code 2 (not an error — no v1 wraps to migrate).
            //
            // `s3://` archives route to `update_s3::run_update_s3`
            // (issue #68) — append via S3 multipart upload with
            // server-side part copy. The live object never enters
            // a half-written state: `CompleteMultipartUpload` is
            // the atomic swap, `If-Match` provides the CAS.
            if opts.rewrap {
                match update_rewrap::run_update_rewrap(opts) {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        if e.downcast_ref::<update_rewrap::NothingToRewrap>().is_some() {
                            eprintln!("{}", e);
                            std::process::exit(update_rewrap::REWRAP_NO_V1_EXIT);
                        }
                        Err(e)
                    }
                }
            } else if update_s3::is_s3_archive(&opts.archive) {
                update_s3::run_update_s3(opts)
            } else if update_http::is_http_archive(&opts.archive) {
                update_http::run_update_http_serve(opts)
            } else if opts.archive.exists() {
                update::run_update(opts)
            } else {
                pipeline::run(opts)
            }
        }
        cli::Cmd::Ls(args) => reader::run_ls(args.into_options()?),
        cli::Cmd::Cat(args) => reader::run_cat(args.into_options()?),
        cli::Cmd::X(args) => reader::run_extract(args.into_options()?),
        cli::Cmd::Grep(args) => grep::run(args.into_options()?),
        cli::Cmd::Mount(args) => mount::dispatch(args.into_action()?),
        cli::Cmd::Serve(args) => serve::run(args.into_options()?),
        cli::Cmd::Find(args) => find::run(args.into_options()?),
        cli::Cmd::Tail(args) => tail::run(args.into_options()?),
        cli::Cmd::Bench(args) => bench::run(args.into_options()?),
        cli::Cmd::Diff(args) => {
            // `tzip diff` carries a shell exit status (0 = identical,
            // 1 = differed) in its Ok value. Short-circuit the normal
            // "exit 0 on Ok" behaviour so pipelines can test it.
            let code = diff::run(args.into_options()?)?;
            std::process::exit(code);
        }
        cli::Cmd::Hash(args) => hash::run(args),
        cli::Cmd::Aggregate(args) => aggregate::run(args.into_options()?),
        cli::Cmd::Query(args) => query::run(args.into_options()?),
        cli::Cmd::Jq(args) => jq::run(args.into_options()?),
        cli::Cmd::Verify(args) => {
            // 0 = OK, 1 = disagreement — surface via exit status
            // so `if tzip verify ...; then ...` scripts work.
            let code = verify::run(args.into_options()?)?;
            std::process::exit(code);
        }
        cli::Cmd::Ingest(args) => ingest::run(args),
        #[cfg(feature = "pdf-metadata")]
        cli::Cmd::PdfSearch(args) => pdf_search::run(args),
        #[cfg(not(feature = "pdf-metadata"))]
        cli::Cmd::PdfSearch(_) => {
            anyhow::bail!(
                "tzip pdf-search requires the `pdf-metadata` feature; \
                 rebuild with `cargo install --features pdf-metadata tzip`"
            )
        }
        cli::Cmd::Daemon(args) => daemon::run(args),
        cli::Cmd::Keygen(args) => keygen::run(args),
        cli::Cmd::Keyring(args) => keygen::run_keyring(args),
        cli::Cmd::Sign(args) => {
            let code = sign::run(args.into_options()?)?;
            std::process::exit(code);
        }
        #[cfg(feature = "rag")]
        cli::Cmd::Chunk(args) => tzip::chunk_cmd::run(args),
        #[cfg(feature = "rag")]
        cli::Cmd::Resolve(args) => tzip::resolve_cmd::run(args),
        #[cfg(feature = "rag")]
        cli::Cmd::Embed(args) => tzip::embed_cmd::run(args),
        #[cfg(feature = "rag")]
        cli::Cmd::Graphrag(args) => tzip::graphrag_cmd::run(args),
        #[cfg(feature = "rag")]
        cli::Cmd::Ask(args) => tzip::ask_cmd::run(args),
        #[cfg(feature = "rag")]
        cli::Cmd::Classify(args) => tzip::classify_cmd::run(args),
        #[cfg(feature = "rag")]
        cli::Cmd::Cluster(args) => tzip::cluster_cmd::run(args),
        #[cfg(feature = "rag")]
        cli::Cmd::RagIngest(args) => tzip::rag_ingest_cmd::run(args),
    }
}

fn subcommand_user_flags(top: &clap::ArgMatches, name: &str) -> cli::UserSetFlags {
    match top.subcommand_matches(name) {
        Some(m) => cli::UserSetFlags::from_matches(m),
        None => cli::UserSetFlags::default(),
    }
}
