//! `tzip pdf-search TERM archive.zip` — look a single lowercase ASCII
//! term up in the archive's `.tzip/pdf-pages.v1[.segN]` sidecar(s) and
//! print `file.pdf page N` for every (entry, page) hit, one per line.
//!
//! Feature-gated with `pdf-metadata` so the parser code only ships
//! on builds that can also produce the sidecar.

#![cfg(feature = "pdf-metadata")]

use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::io::Write;

use crate::cli::PdfSearchArgs;
use crate::pdf_pages::{PagePosting, PdfPageIndex};
use crate::reader::open_archive;

pub fn run(args: PdfSearchArgs) -> Result<()> {
    let spec = args.archive.to_string_lossy().to_string();
    let mut driver = open_archive(&spec)
        .with_context(|| format!("open archive {}", spec))?;

    // Tokenize the query through the same filter the builder used so
    // "Alpha!" and "alpha" resolve to the same canonical lookup key.
    let mut query_set: std::collections::HashSet<Vec<u8>> =
        std::collections::HashSet::new();
    crate::termidx::tokenize(args.term.as_bytes(), &mut query_set);
    if query_set.len() != 1 {
        bail!(
            "tzip pdf-search: the TERM must tokenize to exactly one \
             word (min 3 chars, ascii-alnum only); got {} tokens from {:?}",
            query_set.len(),
            args.term,
        );
    }
    let term = query_set.into_iter().next().unwrap();

    let bodies = driver.pdf_pages_segment_bodies();
    if bodies.is_empty() {
        if !args.quiet {
            eprintln!(
                "tzip pdf-search: archive has no `.tzip/pdf-pages.v1` \
                 sidecar; build with `tzip create --pdf-fulltext` or \
                 `tzip ingest`"
            );
        }
        return Ok(());
    }

    // Collect postings from every segment. (entry_idx, page) is
    // naturally unique so BTreeSet dedupes + sorts in one step.
    let mut hits: BTreeSet<PagePosting> = BTreeSet::new();
    for body in bodies {
        let idx = PdfPageIndex::parse(&body)
            .context("parse pdf-pages sidecar")?;
        if let Some(posts) = idx.postings(&term) {
            hits.extend(posts.iter().copied());
        }
    }

    if hits.is_empty() {
        return Ok(());
    }

    // Map CDR indices → entry names once (avoid N² scan). ReadEntry
    // is indexed the same order the CDR landed on disk, so entry 42
    // of the archive is the same CDR-entry 42 the builder recorded.
    let entry_names: Vec<&str> = driver
        .iter_entries()
        .map(|re| re.name.as_str())
        .collect();

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for p in hits {
        let name = entry_names
            .get(p.entry_idx as usize)
            .copied()
            .unwrap_or("<?>");
        writeln!(out, "{}\tpage {}", name, p.page)?;
    }
    Ok(())
}
