//! Update mode: add, replace, or delete entries in an existing ZIP archive
//! without re-reading / re-compressing / re-encrypting the kept entries.
//!
//! Two paths:
//!
//! - **Append mode** (near-instant, the "truly no regeneration" path).
//!   The archive is updated in place: truncate at the old central-directory
//!   offset, append new LFH+body records, write a fresh CDR covering old
//!   entries (at their original offsets) plus the new ones. An on-disk
//!   **undo file** (`<archive>.tzip-undo`) holds the old CDR tail bytes so
//!   a crash mid-write is recoverable on the next launch. Kicks in when
//!   the update is pure-add: no `--delete`, no name collision with an
//!   existing entry, not `--atomic`, not `--sort`.
//!
//! - **Rebuild mode** (correct in all cases). Write a fresh archive to
//!   `<archive>.tzip-tmp-<pid>`, byte-copy the kept entries' LFH + body
//!   (no decrypt, no decompress), encode new entries through the normal
//!   parallel pipeline, `sync_all`, atomic-rename over the original.
//!
//! Both paths preserve WinZIP AES-256 envelopes on kept entries by copying
//! the raw body bytes.

use anyhow::{anyhow, bail, Context, Result};
use crossbeam_channel::bounded;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::thread;

use crate::method::Method;
use crate::options::Options;
use crate::compress::{self, Scratch};
use crate::pipeline::{self, LocalFsSource, RawItem, Source};
use crate::platform;
use crate::progress::Progress;
use crate::walker::{self, WalkOpts, WorkItem};
use crate::zipreader::{Archive, ReadEntry};

/// Read the parent archive's v2 manifest generation. Returns 0
/// when the archive carries no v2 manifest (either predates #188
/// or was built without any indices). Shared with
/// `src/update/s3.rs` + `src/update/http.rs` (#201). #199.
pub(crate) fn parent_generation(arch: &mut Archive) -> u64 {
    let Some(idx) = arch.lookup_entry_idx(
        crate::manifest::MANIFEST_V2_ENTRY_NAME,
    ) else {
        return 0;
    };
    let mut buf: Vec<u8> = Vec::new();
    // Password passthrough: the manifest sentinel inherits the
    // archive's AE-2 envelope on encrypted archives.
    let pw: Option<String> = None;
    if arch.stream_entry_to(idx, pw.as_deref(), &mut buf).is_err() {
        return 0;
    }
    crate::manifest::Manifest::decode_v2(&buf)
        .map(|m| m.generation())
        .unwrap_or(0)
}

/// After `tzip u` has emitted all sentinels, write a fresh pair of
/// `.tzip/manifest.v1` + `.tzip/manifest.v2.json` sentinels at
/// `generation` so readers see the bumped counter and the updated
/// segment table. Mirrors the pipeline.rs create-path logic. Shared
/// with `src/update/s3.rs` + `src/update/http.rs` (#201). #199.
pub(crate) fn emit_update_manifests<W: Write + Seek>(
    zw: &mut ZipWriter<W>,
    opts: &Options,
    generation: u64,
) -> Result<()> {
    let records = crate::manifest::harvest_segment_records(
        &zw.entry_locations(),
        generation,
    );
    if records.is_empty() {
        // No sentinels in the rebuilt archive — no manifest.
        return Ok(());
    }
    // Tally counts per sidecar kind, then plant them into the
    // builder in one shot so the v1 manifest's capability line is
    // accurate regardless of segment-record order.
    use crate::manifest::SegmentKind;
    let mut names_n = 0u32;
    let mut terms_n = 0u32;
    let mut columnar_n = 0u32;
    let mut pdf_pages_n = 0u32;
    let mut facet_counts: std::collections::BTreeMap<String, u32> = Default::default();
    let mut chunks_jsonl = false;
    let mut vectors_parquet = false;
    let mut graphrag_artifacts: std::collections::BTreeSet<String> = Default::default();
    for rec in &records {
        match &rec.kind {
            SegmentKind::Names => names_n += 1,
            SegmentKind::Terms => terms_n += 1,
            SegmentKind::Columnar => columnar_n += 1,
            SegmentKind::PdfPages => pdf_pages_n += 1,
            SegmentKind::Facet { field } => {
                *facet_counts.entry(field.clone()).or_insert(0) += 1;
            }
            SegmentKind::Manifest => {}
            // #188: RAG sidecars.
            SegmentKind::ChunksV1Jsonl => chunks_jsonl = true,
            SegmentKind::VectorsV1Parquet => vectors_parquet = true,
            SegmentKind::GraphRag { artifact } => {
                graphrag_artifacts.insert(artifact.clone());
            }
        }
    }
    let mut b = crate::manifest::Manifest::builder().with_generation(generation);
    if names_n > 0 {
        b = b.with_names_segments(names_n);
    }
    if terms_n > 0 {
        b = b.with_terms_segments(terms_n);
    }
    if columnar_n > 0 {
        b = b.with_columnar_segments(columnar_n);
    }
    if pdf_pages_n > 0 {
        b = b.with_pdf_pages_segments(pdf_pages_n);
    }
    for (field, n) in facet_counts {
        b = b.with_facet(field, n);
    }
    if chunks_jsonl {
        b = b.with_chunks_jsonl(true);
    }
    if vectors_parquet {
        b = b.with_vectors_parquet(true);
    }
    for artifact in graphrag_artifacts {
        b = b.with_graphrag_artifact(artifact);
    }
    for rec in records {
        b = b.record_segment(rec);
    }
    let manifest = b.build();
    crate::sentinel::emit(
        zw,
        opts,
        crate::manifest::MANIFEST_ENTRY_NAME,
        manifest.encode(),
    )?;
    if manifest.has_segments() {
        let v2 = manifest.encode_v2()?;
        crate::sentinel::emit(
            zw,
            opts,
            crate::manifest::MANIFEST_V2_ENTRY_NAME,
            v2,
        )?;
    }
    Ok(())
}
use crate::zipwriter::{EncodedEntry, ZipWriter};

/// Undo file magic. Lets us recognise an on-disk undo file as ours and
/// refuse to act on anything else.
const UNDO_MAGIC: &[u8; 8] = b"TZIPUNDO";
const UNDO_VERSION: u32 = 1;

/// Scan `existing` (CDR entries of the archive BEFORE this append)
/// and determine which `.segN` number to use for the fresh segment
/// of each index kind. Returns:
/// - `name_seg` — next segment number for `.tzip/names.v1.segN`
/// - `term_seg` — next segment number for `.tzip/terms.v1.segN`
/// - `facet_segs` — next segment number per `--facet` leaf name
pub(crate) fn next_segment_numbers(
    existing: &[ReadEntry],
    facet_specs: &[String],
) -> (u32, u32, Vec<u32>, u32, u32) {
    let mut name_max: u32 = 0;
    let mut term_max: u32 = 0;
    let mut columnar_max: u32 = 0;
    let mut pdf_pages_max: u32 = 0;
    let mut facet_max: std::collections::HashMap<String, u32> =
        std::collections::HashMap::new();
    let columnar_seg_prefix = format!("{}.seg", crate::columnar::INDEX_ENTRY_NAME);
    let pdf_pages_base = ".tzip/pdf-pages.v1";
    let pdf_pages_seg_prefix = format!("{}.seg", pdf_pages_base);
    for e in existing {
        let n = &e.name;
        if n == crate::nameidx::INDEX_ENTRY_NAME {
            // Unsegmented sentinel — already counted at seg 0.
        } else if let Some(rest) = n.strip_prefix(".tzip/names.v1.seg") {
            if let Ok(k) = rest.parse::<u32>() {
                name_max = name_max.max(k);
            }
        } else if n == crate::termidx::INDEX_ENTRY_NAME {
            // Unsegmented sentinel — already counted at seg 0.
        } else if let Some(rest) = n.strip_prefix(".tzip/terms.v1.seg") {
            if let Ok(k) = rest.parse::<u32>() {
                term_max = term_max.max(k);
            }
        } else if n == crate::columnar::INDEX_ENTRY_NAME {
            // Unsegmented sentinel — already counted at seg 0.
        } else if let Some(rest) = n.strip_prefix(&columnar_seg_prefix) {
            if let Ok(k) = rest.parse::<u32>() {
                columnar_max = columnar_max.max(k);
            }
        } else if n == pdf_pages_base {
            // Unsegmented sentinel — already counted at seg 0.
        } else if let Some(rest) = n.strip_prefix(&pdf_pages_seg_prefix) {
            if let Ok(k) = rest.parse::<u32>() {
                pdf_pages_max = pdf_pages_max.max(k);
            }
        } else if let Some(rest) = n.strip_prefix(".tzip/facets.v1/") {
            let (leaf, seg) = match rest.rsplit_once(".seg") {
                Some((leaf, num)) => match num.parse::<u32>() {
                    Ok(k) => (leaf.to_string(), k),
                    Err(_) => (rest.to_string(), 0),
                },
                None => (rest.to_string(), 0),
            };
            let entry = facet_max.entry(leaf).or_insert(0);
            *entry = (*entry).max(seg);
        }
    }
    // Next segment = max + 1, always ≥ 1 so we never collide with
    // the Phase-1/2/3 unsuffixed base entries.
    let name_seg = name_max + 1;
    let term_seg = term_max + 1;
    let columnar_seg = columnar_max + 1;
    let pdf_pages_seg = pdf_pages_max + 1;
    let facet_segs: Vec<u32> = facet_specs
        .iter()
        .map(|spec| {
            let short = crate::facets::FieldPath::parse(spec)
                .map(|p| p.short_name().to_string())
                .unwrap_or_else(|_| String::new());
            facet_max.get(&short).copied().unwrap_or(0) + 1
        })
        .collect();
    (name_seg, term_seg, facet_segs, columnar_seg, pdf_pages_seg)
}

/// Serialize each index-segment builder in `seg` and write it into
/// `zw` as a Store entry under the segment-numbered name. Posting
/// IDs in the name-index payload are absolute CDR positions
/// (`base_idx + k` for the `k`-th name in `seg.names`), so lookups
/// against the finished archive resolve to the right entry
/// regardless of how many segments precede this one.
#[allow(clippy::too_many_arguments)] // Each segment-counter is a distinct CDR-position input; bundling into a struct would just rename the fields.
pub(crate) fn write_index_segment_entries<W: Write + Seek>(
    zw: &mut ZipWriter<W>,
    seg: &mut IndexSegment,
    opts: &Options,
    name_seg_n: u32,
    term_seg_n: u32,
    facet_seg_ns: &[u32],
    columnar_seg_n: u32,
    pdf_pages_seg_n: u32,
) -> Result<()> {
    // `seg.names` currently has the K payload-entry names (new
    // files). They occupy CDR positions `[base_idx, base_idx+K)`.
    // Sentinel entries emitted below (facet / term / columnar /
    // names themselves) also take CDR positions; we track those via
    // the running `zw.entry_count()` so their posting IDs are
    // correct too when `--index-names` is on.
    let mut named: Vec<(String, u32)> = Vec::with_capacity(seg.names.len() + 1);
    for (i, name) in seg.names.iter().enumerate() {
        named.push((name.clone(), seg.base_idx + i as u32));
    }

    // Facets go first — their payload bytes don't depend on names
    // so their CDR position comes right after the payload entries.
    for (fb, seg_n) in seg.facet_builders.drain(..).zip(facet_seg_ns.iter().copied()) {
        let field = fb.field_name().to_string();
        let payload = fb.finish()?;
        if payload.is_empty() {
            continue;
        }
        let name = format!(
            "{}.seg{}",
            crate::facets::entry_name_for(&field),
            seg_n
        );
        let pos = zw.entry_count() as u32;
        crate::sentinel::emit(zw, opts, &name, payload)?;
        if opts.index_names {
            named.push((name, pos));
        }
    }
    // Phase 5b columnar Parquet segment.
    if let Some(cb) = seg.columnar_builder.take() {
        if cb.row_count() > 0 {
            // #194: capture parse-error count before finish() consumes
            // the builder, same as the create path.
            let parse_errors = cb.parse_errors();
            let payload = cb.finish()?;
            if !payload.is_empty() {
                let name = format!(
                    "{}.seg{}",
                    crate::columnar::INDEX_ENTRY_NAME,
                    columnar_seg_n
                );
                let pos = zw.entry_count() as u32;
                crate::sentinel::emit(zw, opts, &name, payload)?;
                if opts.index_names {
                    named.push((name, pos));
                }
            }
            if parse_errors > 0 {
                if opts.strict_columnar {
                    anyhow::bail!(
                        "tzip u: --strict-columnar and {} JSON parse error(s) \
                         during columnar segment build; see #194",
                        parse_errors
                    );
                }
                if !opts.quiet {
                    eprintln!(
                        "tzip u: {} JSON parse error(s) during columnar \
                         segment build; those entries contributed null \
                         rows. Pass --strict-columnar to fail on these.",
                        parse_errors,
                    );
                }
            }
        }
    }
    if let Some(tb) = seg.term_builder.take() {
        let payload = tb.finish()?;
        if !payload.is_empty() {
            let name = format!("{}.seg{}", crate::termidx::INDEX_ENTRY_NAME, term_seg_n);
            let pos = zw.entry_count() as u32;
            crate::sentinel::emit(zw, opts, &name, payload)?;
            if opts.index_names {
                named.push((name, pos));
            }
        }
    }
    // #182 phase 2 follow-up: emit `.tzip/pdf-pages.v1.segN` when
    // the segment collected any per-page postings on new entries.
    #[cfg(feature = "pdf-metadata")]
    if let Some(pb) = seg.pdf_pages_builder.take() {
        if !pb.is_empty() {
            let payload = pb.finish()?;
            if !payload.is_empty() {
                let name = format!(
                    "{}.seg{}",
                    crate::pdf_pages::INDEX_ENTRY_NAME,
                    pdf_pages_seg_n,
                );
                let pos = zw.entry_count() as u32;
                crate::sentinel::emit(zw, opts, &name, payload)?;
                if opts.index_names {
                    named.push((name, pos));
                }
            }
        }
    }
    #[cfg(not(feature = "pdf-metadata"))]
    let _ = pdf_pages_seg_n;
    if opts.index_names && !named.is_empty() {
        let pairs: Vec<(&str, u32)> =
            named.iter().map(|(n, p)| (n.as_str(), *p)).collect();
        let payload = crate::nameidx::build_with_positions(&pairs)?;
        let name = format!("{}.seg{}", crate::nameidx::INDEX_ENTRY_NAME, name_seg_n);
        crate::sentinel::emit(zw, opts, &name, payload)?;
    }
    Ok(())
}

/// Resolve Phase-5b's columnar schema: explicit `--write-columnar
/// SCHEMA.json` file, bare `--write-columnar` with auto-load from
/// the archive's existing base sidecar, or `None` when the flag
/// was absent. Separate function so `run_update_append` reads
/// linearly.
pub(crate) fn resolve_columnar_schema_for_update(
    opts: &Options,
    arch: &mut Archive,
) -> Result<Option<crate::columnar::ColumnarSchema>> {
    let Some(path) = &opts.write_columnar else {
        return Ok(None);
    };
    // Explicit file path: parse it. User override of any stashed
    // schema in the base sidecar — tzip intentionally lets the user
    // reshape the columns between archive generations this way.
    if !path.as_os_str().is_empty() {
        let bytes = std::fs::read(path)
            .with_context(|| format!("read columnar schema {}", path.display()))?;
        return Ok(Some(crate::columnar::ColumnarSchema::parse(&bytes)?));
    }
    // Bare `--write-columnar`: load the schema out of the base
    // sidecar's Parquet metadata.
    let bodies = arch.columnar_segment_bodies();
    let base = bodies.into_iter().next().ok_or_else(|| {
        anyhow::anyhow!(
            "`--write-columnar` without a schema path requires an existing \
             `{}` sidecar to auto-load the schema from; archive has none. \
             Pass `--write-columnar schema.json` or run `tzip create \
             --write-columnar` once first.",
            crate::columnar::INDEX_ENTRY_NAME,
        )
    })?;
    Ok(Some(crate::columnar::ColumnarSchema::from_parquet_bytes(&base)?))
}

/// Per-invocation index-building state for `tzip u` indexing flags.
/// Passed through `encode_items_into_writer`; the caller decides
/// which segment number the resulting payloads land as.
pub(crate) struct IndexSegment {
    /// First absolute CDR position this segment covers — the writer
    /// position just before the encoder pass starts emitting new
    /// entries. Posting IDs in the finished segment are offsets
    /// from this base.
    base_idx: u32,
    /// Running count of entries added via this segment pass.
    local_count: u32,
    /// Entry names collected as they land, in CDR order. Fed into a
    /// `NameIndex` if `--index-names` was set.
    names: Vec<String>,
    /// Term builder (empty / unused when `--index-terms` wasn't set).
    term_builder: Option<crate::termidx::TermIndexBuilder>,
    /// One builder per `--facet` path.
    facet_builders: Vec<crate::facets::FacetBuilder>,
    /// Pre-compiled `--index-terms` globs, matched per-entry to
    /// decide whether to tokenize.
    index_terms_globs: Arc<Vec<String>>,
    /// Phase-5b columnar builder. `Some` when the archive has a
    /// columnar sidecar (loaded via `ColumnarSchema::from_parquet_bytes`)
    /// or when the user passes `--write-columnar schema.json`
    /// explicitly; `None` otherwise.
    columnar_builder: Option<crate::columnar::ColumnarBuilder>,
    /// #182 phase 2 follow-up: per-page PDF index builder. `Some`
    /// when `--pdf-fulltext` is on AND the `pdf-metadata` feature
    /// is built. Workers emit per-page token sets via
    /// `EncodedEntry.pdf_pages`; this loop drains them here with
    /// the final CDR index so new postings point at the right
    /// positions.
    #[cfg(feature = "pdf-metadata")]
    pdf_pages_builder: Option<crate::pdf_pages::PdfPageIndexBuilder>,
}

impl IndexSegment {
    pub(crate) fn new(
        opts: &Options,
        base_idx: u32,
        columnar_schema: Option<crate::columnar::ColumnarSchema>,
    ) -> Result<Self> {
        Ok(Self {
            base_idx,
            local_count: 0,
            names: Vec::new(),
            term_builder: if opts.index_terms.is_empty() {
                None
            } else {
                Some(crate::termidx::TermIndexBuilder::new())
            },
            facet_builders: opts
                .facet
                .iter()
                .map(|s| crate::facets::FacetBuilder::new(s))
                .collect::<Result<_>>()?,
            index_terms_globs: Arc::new(opts.index_terms.clone()),
            columnar_builder: columnar_schema.map(crate::columnar::ColumnarBuilder::new),
            #[cfg(feature = "pdf-metadata")]
            pdf_pages_builder: if opts.pdf_fulltext {
                Some(crate::pdf_pages::PdfPageIndexBuilder::new())
            } else {
                None
            },
        })
    }

    fn want_facet(&self) -> bool {
        !self.facet_builders.is_empty() || self.columnar_builder.is_some()
    }
}

pub fn run_update(mut opts: Options) -> Result<()> {
    // Recover from a prior interrupted append-mode update, if any.
    attempt_recover_undo(&opts.archive)?;

    // Try to open the archive rw so the append-mode branch (below)
    // can reuse the handle. Multi-disk and read-only inputs fall back
    // to `Archive::open` + rebuild mode — `rw_handle` goes `None` on
    // either and we force `can_append = false` to match.
    let (mut arch, rw_handle): (Archive, Option<std::fs::File>) =
        match Archive::open_rw(&opts.archive) {
            Ok((a, f)) => (a, Some(f)),
            Err(_) => {
                let a = Archive::open(&opts.archive).with_context(|| {
                    format!("open archive {} for update", opts.archive.display())
                })?;
                (a, None)
            }
        };

    // Walk new input paths (batch; we need the full list for collision
    // detection and sort-mode ordering).
    let mut new_items: Vec<WorkItem> = if opts.paths.is_empty() {
        Vec::new()
    } else {
        walker::walk(WalkOpts {
            roots: &opts.paths,
            exclude: &opts.exclude,
            sort: false,
            walk_threads: opts.walk_jobs.max(1),
            basename_only: opts.basename_only,
        })?
    };

    // Compute delete + replace sets. `delete_matches` only owns the
    // names that actually matched a `--delete` glob — a small subset
    // on realistic workloads, not the whole archive. `new_names` is
    // sized to new_items. `old_names` was previously a full-archive
    // String-clone just to compute `has_replace`; now it's a
    // borrowed `HashSet<&str>` scoped to this one check and dropped
    // before we take `&mut arch` later.
    let delete_matches: HashSet<String> = arch
        .iter_entries()
        .filter(|e| walker::is_excluded(&e.name, &opts.delete))
        .map(|e| e.name.clone())
        .collect();
    let new_names: HashSet<String> = new_items
        .iter()
        .map(|it| it.name_in_archive.clone())
        .collect();
    // Compute both `has_replace` and the replace count the mode-log
    // uses later, while we have the `HashSet<&str>` snapshot built.
    // Scope the borrow so it's dropped before any `&mut arch` work.
    let (has_replace, n_rep) = {
        let old_names: HashSet<&str> =
            arch.iter_entries().map(|e| e.name.as_str()).collect();
        let n_rep = new_names
            .iter()
            .filter(|n| old_names.contains(n.as_str()))
            .count();
        (n_rep > 0, n_rep)
    };

    // Auto-detect existing hashes on kept entries. If the archive
    // already stores plaintext MD5s or SHA-256s on its existing
    // entries, any entry we *add or replace* must get the same digest
    // computed, otherwise the archive ends up with inconsistent
    // coverage (some entries hashed, some not — `tzip hash` would
    // fall back to body-decode for the unhashed subset on an
    // otherwise fast-path archive).
    //
    // Only check entries that are actually being kept (not deleted or
    // replaced) — a replaced entry's old digest doesn't tell us the
    // user intends to keep writing that algo.
    let existing_md5 = arch
        .iter_entries()
        .any(|e| e.md5_digest.is_some()
            && !delete_matches.contains(e.name.as_str())
            && !new_names.contains(e.name.as_str()));
    let existing_sha256 = arch
        .iter_entries()
        .any(|e| e.sha256_digest.is_some()
            && !delete_matches.contains(e.name.as_str())
            && !new_names.contains(e.name.as_str()));
    if existing_md5 {
        opts.write_md5 = true;
    }
    if existing_sha256 {
        opts.write_sha256 = true;
    }
    // #183: content-addressed dedup needs the plaintext SHA-256 on
    // every new entry so the main thread can detect duplicates. Force
    // write_sha256 on; aligns with pipeline.rs's create-time logic.
    if opts.content_addressed {
        opts.write_sha256 = true;
    }

    // Deduplicate within new_items (first wins) to match create-mode behaviour.
    {
        let mut seen: HashSet<String> = HashSet::new();
        new_items.retain(|it| seen.insert(it.name_in_archive.clone()));
    }

    if new_items.is_empty() && delete_matches.is_empty() && !opts.content_addressed {
        if !opts.quiet {
            eprintln!("tzip: nothing to do (no new files, nothing matched --delete)");
        }
        return Ok(());
    }

    // #283: `tzip u --content-addressed` with no new entries is a
    // "rebuild-with-dedup" pass over the existing archive — collapse
    // same-SHA256 bodies, write a fresh CDR. Append mode byte-copies
    // the kept prefix and never revisits dedup for existing entries,
    // so it can't satisfy the dedup contract on an archive with no
    // new input. Force rebuild in that case.
    let content_addressed_rebuild =
        opts.content_addressed && new_items.is_empty() && opts.delete.is_empty();
    let can_append = !opts.atomic
        && opts.delete.is_empty()
        && !has_replace
        && !opts.sort
        && rw_handle.is_some()
        && !content_addressed_rebuild;

    // Kept-entry count for the log line. Computed analytically
    // instead of by iterating + skipping, so the append branch
    // never pays the N × 30-byte LFH probe loop just to print a
    // number (issue #94 — reported against a 48 K-entry ZIP64
    // on a sparse-local copy where every probe was an SSH
    // round-trip and a remote backend would be the same shape).
    //
    // An entry is "kept" iff it's NOT in delete_matches AND NOT
    // a replace target (same name as an incoming new_item).
    // Delete and replace don't overlap in practice, but if they
    // did we'd want to count that entry once; the union handles
    // both.
    let n_del = delete_matches.len();
    let n_removed: usize = {
        let mut union: HashSet<&str> = HashSet::with_capacity(n_del + n_rep);
        for n in &delete_matches {
            union.insert(n.as_str());
        }
        for it in &new_items {
            if arch
                .iter_entries()
                .any(|e| e.name == it.name_in_archive)
            {
                union.insert(it.name_in_archive.as_str());
            }
        }
        union.len()
    };
    let kept_count = arch.len().saturating_sub(n_removed);

    if !opts.quiet {
        let mode = if can_append { "append" } else { "rebuild" };
        let n_add = new_items.len();
        eprintln!(
            "tzip: update mode = {} (add {}, replace {}, delete {}, keep {})",
            mode,
            n_add.saturating_sub(n_rep),
            n_rep,
            n_del,
            kept_count,
        );
    }

    if can_append {
        // Append path never looks at kept entries' LFH — it
        // byte-copies the carried bytes in bulk via a writer
        // positioned at cd_offset. Skip the LFH probe loop
        // entirely.
        //
        // #201: append mode leaves the parent's v2 manifest in
        // place, so `tzip verify` will see the segment table as
        // stale until the user runs `tzip u --atomic` (or any
        // rebuild-triggering flag). Warn once so operators know.
        if !opts.quiet
            && arch
                .lookup_entry_idx(crate::manifest::MANIFEST_V2_ENTRY_NAME)
                .is_some()
        {
            eprintln!(
                "tzip u: append mode does not refresh the v2 manifest; \
                 `tzip verify` will show it as stale until the next \
                 rebuild (`tzip u --atomic` or `--sort`)."
            );
        }
        run_update_append(&opts, arch, new_items, rw_handle.unwrap())
    } else {
        // Rebuild path DOES need lfh_total_size per kept entry
        // (so `carry_entry_to` knows how many bytes to copy
        // from LFH+body). Probe here, not earlier.
        let mut kept: Vec<ReadEntry> = Vec::with_capacity(kept_count);
        for idx in 0..arch.len() {
            let name = arch.entry(idx).name.clone();
            if delete_matches.contains(name.as_str())
                || new_names.contains(name.as_str())
            {
                continue;
            }
            arch.lfh_total_size_of(idx)
                .with_context(|| format!("probe LFH for carried entry {}", name))?;
            kept.push(arch.entry(idx).clone());
        }
        if opts.dedup_dry_run && opts.content_addressed {
            return local_dedup_dry_run_report(&opts, &mut arch, &kept);
        }
        run_update_rebuild(&opts, arch, kept, new_items)
    }
}

/// #283 follow-up: plan the content-addressed rebuild (count
/// would-be collapsed bodies) and print the summary without
/// touching the archive file. Parallels the s3 path's
/// `--dedup-dry-run` behaviour.
fn local_dedup_dry_run_report(
    opts: &Options,
    arch: &mut Archive,
    kept: &[ReadEntry],
) -> Result<()> {
    use sha2::{Digest as _, Sha256};
    use std::collections::HashMap;

    struct Sha256Sink(Sha256);
    impl std::io::Write for Sha256Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.update(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let pw = opts.password.as_deref();
    let mut seen: HashMap<([u8; 32], u16, bool), ()> = HashMap::new();
    let mut unique_count: u64 = 0;
    let mut dup_count: u64 = 0;
    let mut dup_bytes: u64 = 0;

    for (idx, re) in kept.iter().enumerate() {
        // Skip manifest sentinels — their bodies regenerate on
        // any real rebuild and don't count as dedupable payload.
        if re.name == crate::manifest::MANIFEST_ENTRY_NAME
            || re.name == crate::manifest::MANIFEST_V2_ENTRY_NAME
        {
            continue;
        }
        // Use stored digest when available; otherwise stream-hash
        // just like the real rebuild would.
        let digest = if let Some(d) = re.sha256_digest {
            d
        } else if re.encrypted && pw.is_none() {
            // Can't hash; treat as unique.
            unique_count += 1;
            continue;
        } else {
            let mut sink = Sha256Sink(Sha256::new());
            arch.stream_entry_to(idx, pw, &mut sink)
                .with_context(|| format!("dry-run hash entry {:?}", re.name))?;
            let h = sink.0.finalize();
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&h);
            arr
        };
        let key = (digest, re.method_on_wire, re.encrypted);
        if seen.insert(key, ()).is_none() {
            unique_count += 1;
        } else {
            dup_count += 1;
            dup_bytes += re.comp_size;
        }
    }

    if !opts.quiet {
        eprintln!(
            "tzip: local dedup --dedup-dry-run — would keep {} unique bodies, \
             would collapse {} duplicates ({} bytes). \
             Archive {} left unchanged.",
            unique_count,
            dup_count,
            dup_bytes,
            opts.archive.display(),
        );
    }
    Ok(())
}

// ── Append mode ─────────────────────────────────────────────────────────────

fn run_update_append(
    opts: &Options,
    mut arch: Archive,
    new_items: Vec<WorkItem>,
    mut file: std::fs::File,
) -> Result<()> {
    let undo_path = undo_path_for(&opts.archive);

    // 1. Write the undo file (exclusive-create so a concurrent `-u` run fails
    //    cleanly here instead of corrupting state).
    let orig_file_size = arch.file_size();
    let cd_offset = arch.cd_offset();
    let tail = arch.tail_bytes().context("snapshot archive tail for undo")?;
    // Phase 5b: resolve the columnar schema before dropping the
    // archive handle. `--write-columnar` (bare) needs to read the
    // existing base sidecar's Parquet metadata, which goes through
    // `arch`. Drop happens next so the writer can reopen the fd
    // for appending.
    let columnar_schema = resolve_columnar_schema_for_update(opts, &mut arch)?;
    drop(arch);
    write_undo_file(&undo_path, orig_file_size, cd_offset, &tail)
        .with_context(|| format!("write undo file {}", undo_path.display()))?;

    // 2. Truncate the archive at cd_offset on the rw fd we were handed
    //    (same open as the one Archive parsed from, dup'd at open time).
    file.set_len(cd_offset)
        .context("truncate archive at cd_offset")?;
    file.seek(SeekFrom::Start(cd_offset))
        .context("seek to cd_offset")?;

    // Everything from here on runs after the archive has been
    // truncated past its original CDR. ANY error must restore
    // from the undo file we just wrote — not just a failure
    // inside `encode_items_into_writer`. Issue #80 surfaced
    // this: `reparse_entries_from_tail` on a ZIP64 archive used
    // to bail here and the archive was left truncated with no
    // recovery triggered.
    //
    // Wrap the critical section in a closure so there's exactly
    // one error path, and call `restore_from_undo` on every
    // failure. On success we fall through to the undo-removal
    // step below.
    let progress = Arc::new(Progress::new(
        new_items.iter().map(|i| i.size).sum(),
        new_items.len() as u64,
        opts.quiet || opts.tui,
    ));
    let result = (|| -> Result<()> {
        // 3. BufWriter + ZipWriter positioned at cd_offset. Rebuild the
        //    central directory from the entries we parsed. fstatfs on
        //    the rw fd we already hold — no second path walk.
        #[cfg(unix)]
        let out_info = {
            use std::os::unix::io::AsRawFd;
            platform::fs_info_fd(file.as_raw_fd()).ok()
        };
        #[cfg(not(unix))]
        let out_info = platform::fs_info(
            opts.archive
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(std::path::Path::new(".")),
        )
        .ok();
        let cap = pipeline::writer_capacity_for(out_info.as_ref());
        let writer = BufWriter::with_capacity(cap, file);
        let mut zw = ZipWriter::new_at(writer, cd_offset);

        // Re-open a read-only handle solely to parse the old CDR we
        // snapshotted. We already have the parsed entries in `tail`;
        // parse them back out so the writer's central directory lists
        // them with their *original* lfh_offsets (unchanged on disk).
        let existing = reparse_entries_from_tail(&tail, cd_offset)?;
        for re in &existing {
            zw.record_existing(re, re.lfh_offset);
        }

        // #183: APPEND-mode dedup. The key includes
        // method_on_wire + encrypted so a new entry only shares an
        // LFH with an existing entry when their wire bytes
        // compare equal (same compression method, same encryption
        // envelope). Seed the map from existing entries whose
        // TZIP_HASH extra carries a SHA-256; new entries then dedup
        // against both the existing set and each other.
        let mut seen: std::collections::HashMap<
            ([u8; 32], u16, bool),
            (u64, u64),
        > = std::collections::HashMap::new();
        let mut dedup_savings_bytes: u64 = 0;
        if opts.content_addressed {
            for re in &existing {
                if let Some(hash) = re.sha256_digest {
                    let key = (hash, re.method_on_wire, re.encrypted);
                    seen.entry(key).or_insert((re.lfh_offset, re.comp_size));
                }
            }
        }

        // 4. Run the reader/CPU pool on the new items; writes land at
        //    the end of the appended region. Also construct a Phase-4
        //    index segment so new entries' names / terms / facets flow
        //    into fresh `.segN` sentinels at the base of CDR position
        //    = existing count (which records_existing has already placed).
        let base_idx = existing.len() as u32;
        let want_any_segment = opts.index_names
            || !opts.index_terms.is_empty()
            || !opts.facet.is_empty()
            || columnar_schema.is_some()
            || opts.pdf_fulltext;
        let mut seg = if want_any_segment {
            Some(IndexSegment::new(opts, base_idx, columnar_schema)?)
        } else {
            None
        };
        let dedup_arg = if opts.content_addressed {
            Some((&mut seen, &mut dedup_savings_bytes))
        } else {
            None
        };
        encode_items_into_writer(
            opts,
            new_items,
            &mut zw,
            &progress,
            seg.as_mut(),
            dedup_arg,
        )?;
        if opts.content_addressed && dedup_savings_bytes > 0 && !opts.quiet {
            eprintln!(
                "tzip u: content-addressed dedup saved {} bytes in append mode",
                dedup_savings_bytes,
            );
        }

        // 4b. Emit Phase-4 index segments for the newly added entries.
        //     Segment number = (max existing segment of this kind) + 1;
        //     1 if no existing segment, so segments never collide with
        //     the Phase-1/2/3 unsuffixed base entries.
        if let Some(mut s) = seg.take() {
            let (name_seg_n, term_seg_n, facet_seg_ns, columnar_seg_n, pdf_pages_seg_n) =
                next_segment_numbers(&existing, &opts.facet);
            write_index_segment_entries(
                &mut zw,
                &mut s,
                opts,
                name_seg_n,
                term_seg_n,
                &facet_seg_ns,
                columnar_seg_n,
                pdf_pages_seg_n,
            )?;
        }

        // #199: append mode intentionally does NOT re-emit the
        // v2 manifest. Doing so would require dropping the parent
        // archive's `.tzip/manifest.v*` entries from the carry set
        // (otherwise duplicates in the CDR), but any existing
        // `.tzip/names.v1` MPH on the archive baked positions for
        // those names at CREATE time — dropping them shifts other
        // entries down by two in the new CDR and the stale MPH
        // returns wrong positions. The clean fix lives in rebuild
        // mode, which already strips every `.tzip/*` sentinel.
        // Users who want a fresh manifest run `tzip u --atomic`.
        // See the regression documented in #201.

        // 5. Finish + fsync. Order matters — we must know the archive
        //    is durable on disk *before* the caller removes the undo
        //    file.
        let mut inner = zw.finish()?;
        inner.flush()?;
        inner.get_mut().sync_all().context("sync_all on archive")?;
        drop(inner);
        Ok(())
    })();

    if let Err(e) = result {
        // Try to restore via undo. If restore fails, leave the undo
        // file in place so the next `tzip u` can retry.
        let _ = restore_from_undo(&opts.archive, &undo_path);
        return Err(e.context("append-mode update failed (archive restored from undo)"));
    }

    std::fs::remove_file(&undo_path).with_context(|| {
        format!(
            "remove undo file {} after successful update",
            undo_path.display()
        )
    })?;
    progress.finish("done");
    Ok(())
}

// ── Rebuild mode ───────────────────────────────────────────────────────────

/// `.tzip/*` sidecars that reference their rows by content (chunk id,
/// entity name, BLAKE3 hash) rather than by CDR offset. These stay valid
/// after a rebuild shifts entry offsets, so `run_update_rebuild` carries
/// them through instead of dropping them alongside term/facet/columnar
/// indices.
fn is_rebuild_safe_rag_sidecar(name: &str) -> bool {
    matches!(name, ".tzip/chunks.v1.jsonl" | ".tzip/vectors.v1.parquet")
        || name.starts_with(".tzip/graphrag/")
}

fn run_update_rebuild(
    opts: &Options,
    mut arch: Archive,
    mut kept: Vec<ReadEntry>,
    new_items: Vec<WorkItem>,
) -> Result<()> {
    // #199: snapshot the parent's manifest generation. The old
    // manifest entry itself is dropped below along with every other
    // `.tzip/*` sentinel; we need the number BEFORE that happens
    // so the fresh manifest we emit after the rebuild lands at
    // parent_gen + 1.
    let parent_gen = parent_generation(&mut arch);
    // ChatGPT review #6: stale `.tzip/*` sentinels carried from the
    // source archive reference entries by their CDR index. After a
    // rebuild (replace / delete / --atomic / --sort) the final CDR
    // layout differs, so those indices point at the wrong rows —
    // false positives, false negatives, and `nameidx::lookup`
    // returning offsets inside unrelated entries. Strip them.
    //
    // We re-emit `.tzip/names.v1` from the final (kept + new) name
    // set since that is cheap (just filenames). For term / facet /
    // columnar indices the only correct source is re-tokenising the
    // kept entries' plaintext bodies, which costs full decompression
    // (and decrypt, for AES archives) — bigger than a bug fix should
    // reach. Users who need those indices after a rebuild should
    // re-run `tzip create ... --index-terms ... --facet ...` or
    // append-only updates (which keep segmented indices coherent).
    let mut dropped_stale_names = false;
    let mut dropped_stale_other = false;
    kept.retain(|e| {
        if !e.name.starts_with(".tzip/") {
            return true;
        }
        if is_rebuild_safe_rag_sidecar(&e.name) {
            return true;
        }
        if e.name == crate::nameidx::INDEX_ENTRY_NAME
            || e.name.starts_with(".tzip/names.v1.seg")
        {
            dropped_stale_names = true;
        } else {
            dropped_stale_other = true;
        }
        false
    });
    let want_regen_names = dropped_stale_names || opts.index_names;
    if dropped_stale_other && !opts.quiet {
        eprintln!(
            "tzip: rebuild dropped stale .tzip/* indices (term / facet / columnar). \
             Re-run `tzip create --index-terms / --facet / --write-columnar` to \
             regenerate them."
        );
    }

    // #283: content-addressed rebuild needs a plaintext SHA-256 per
    // kept entry so `write_entry_maybe_dedup_keyed` can collapse
    // duplicates. Archives built without `--write-sha256` carry no
    // digest in the CDR; compute them here by streaming each missing
    // entry's body through a hasher before the rebuild loop starts.
    //
    // AES-encrypted entries whose password isn't attached can't be
    // hashed (the plaintext body isn't reachable); leave their
    // digest at None and the rebuild loop treats them as non-dedup
    // candidates, matching the existing semantics.
    if opts.content_addressed {
        use sha2::{Digest as _, Sha256};
        struct Sha256Sink(Sha256);
        impl std::io::Write for Sha256Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.update(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let name_to_idx: HashMap<String, usize> = arch
            .iter_entries()
            .enumerate()
            .map(|(i, e)| (e.name.clone(), i))
            .collect();
        let pw_ref = opts.password.as_deref();
        let total_missing = kept
            .iter()
            .filter(|e| e.sha256_digest.is_none() && !(e.encrypted && pw_ref.is_none()))
            .count();
        if total_missing > 0 && !opts.quiet {
            eprintln!(
                "tzip u --content-addressed: hashing {} kept entries \
                 (no --write-sha256 digest in CDR) …",
                total_missing,
            );
        }
        let mut hashed = 0usize;
        for re in kept.iter_mut() {
            if re.sha256_digest.is_some() {
                continue;
            }
            if re.encrypted && pw_ref.is_none() {
                // AE-2 entry without password — plaintext unreachable.
                // Leave digest None; dedup loop skips it.
                continue;
            }
            let idx = *name_to_idx.get(&re.name).ok_or_else(|| {
                anyhow!(
                    "content-addressed hash pass: kept entry {:?} not in archive index",
                    re.name,
                )
            })?;
            let mut sink = Sha256Sink(Sha256::new());
            arch.stream_entry_to(idx, pw_ref, &mut sink)
                .with_context(|| {
                    format!(
                        "content-addressed hash pass: stream-hash entry {:?}",
                        re.name,
                    )
                })?;
            let digest = sink.0.finalize();
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&digest);
            re.sha256_digest = Some(arr);
            hashed += 1;
            if !opts.quiet && hashed.is_multiple_of(500) {
                eprintln!("  hashed {}/{}", hashed, total_missing);
            }
        }
    }
    let pid = std::process::id();
    let tmp_name = format!(
        "{}.tzip-tmp-{}",
        opts.archive
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("archive.zip"),
        pid,
    );
    let tmp_path: PathBuf = opts
        .archive
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join(&tmp_name))
        .unwrap_or_else(|| PathBuf::from(&tmp_name));

    let result = (|| -> Result<()> {
        let file = File::create(&tmp_path)
            .with_context(|| format!("create temp archive {}", tmp_path.display()))?;
        // fstatfs on the fd we just opened — skips the path walk a
        // path-based fs_info(parent) would do.
        #[cfg(unix)]
        let out_info = {
            use std::os::unix::io::AsRawFd;
            platform::fs_info_fd(file.as_raw_fd()).ok()
        };
        #[cfg(not(unix))]
        let out_info = platform::fs_info(
            opts.archive
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(std::path::Path::new(".")),
        )
        .ok();
        // Rough upper bound: carried bytes + 1.05× new bytes. Used only as
        // a preallocation hint; ftruncate on finish trims unused tail.
        let kept_bytes: u64 = kept.iter().map(|e| e.comp_size).sum();
        let new_bytes: u64 = new_items.iter().map(|i| i.size).sum();
        let prealloc = kept_bytes + (new_bytes as f64 * 1.05) as u64 + 64 * 1024;
        let _ = platform::preallocate(&file, prealloc);

        let cap = pipeline::writer_capacity_for(out_info.as_ref());
        let writer = BufWriter::with_capacity(cap, file);
        let mut zw = ZipWriter::new_at(writer, 0);

        let progress = Arc::new(Progress::new(
            kept_bytes + new_bytes,
            kept.len() as u64 + new_items.len() as u64,
            opts.quiet || opts.tui,
        ));

        if opts.sort {
            // Build a sorted merged list, pre-encode all new items in
            // parallel into a HashMap, then walk the sorted list and
            // dispatch each slot to either byte-copy or pre-encoded write.
            let mut mixed: Vec<Mixed> = kept
                .into_iter()
                .map(Mixed::Kept)
                .chain(new_items.into_iter().map(Mixed::New))
                .collect();
            mixed.sort_by(|a, b| a.name().cmp(b.name()));

            let new_positions: Vec<(usize, WorkItem)> = mixed
                .iter()
                .enumerate()
                .filter_map(|(i, m)| match m {
                    Mixed::New(w) => Some((i, w.clone())),
                    _ => None,
                })
                .collect();
            let mut encoded = encode_items_to_map(opts, new_positions, &progress)?;

            // #183: ONE dedup map keyed on
            // `(hash, method_on_wire, encrypted)` so kept entries
            // and new entries can share LFH offsets when their
            // stored bodies are byte-identical. Matching on the
            // full triple keeps extraction correct across any mix
            // of methods.
            let mut seen: std::collections::HashMap<
                ([u8; 32], u16, bool),
                (u64, u64),
            > = std::collections::HashMap::new();
            let mut dedup_savings_bytes: u64 = 0;
            for (i, m) in mixed.iter().enumerate() {
                match m {
                    Mixed::Kept(re) => {
                        let mut re = re.clone();
                        let name = re.name.clone();
                        populate_lfh_size(&mut arch, &mut re, name)?;
                        let comp_size = re.comp_size;
                        let display_name = re.name.clone();
                        // #183: if dedup is on AND this kept entry
                        // shares (hash, method, encrypted) with one
                        // we've already placed, skip the byte copy
                        // and point this CDR record at the shared
                        // offset. Matching on the full tuple keeps
                        // the extracted bytes correct — two entries
                        // with the same plaintext SHA-256 but
                        // different compression would NOT share.
                        let mut deduped = false;
                        if opts.content_addressed {
                            if let Some(hash) = re.sha256_digest {
                                let key = (hash, re.method_on_wire, re.encrypted);
                                if let Some(&(prior_lfh, prior_comp)) =
                                    seen.get(&key)
                                {
                                    zw.record_existing(&re, prior_lfh);
                                    dedup_savings_bytes = dedup_savings_bytes
                                        .saturating_add(prior_comp);
                                    deduped = true;
                                }
                            }
                        }
                        if !deduped {
                            arch.carry_entry_to(&re, &mut zw)?;
                            if opts.content_addressed {
                                if let (Some(hash), Some(loc)) =
                                    (re.sha256_digest, zw.last_entry_location())
                                {
                                    let key =
                                        (hash, re.method_on_wire, re.encrypted);
                                    seen.entry(key)
                                        .or_insert((loc.lfh_offset, loc.comp_size));
                                }
                            }
                        }
                        progress.inc(comp_size);
                        progress.set_msg(format!("carried {}", display_name));
                    }
                    Mixed::New(_) => {
                        let e = encoded
                            .remove(&i)
                            .ok_or_else(|| anyhow!("missing encoded entry at index {}", i))?;
                        let plain = e.uncompressed_size;
                        let msg = format!("added {}", e.name);
                        if opts.content_addressed {
                            crate::pipeline::write_entry_maybe_dedup_keyed(
                                &mut zw,
                                e,
                                true,
                                &mut seen,
                                &mut dedup_savings_bytes,
                            )?;
                        } else {
                            zw.write_entry(e)?;
                        }
                        progress.inc(plain);
                        progress.set_msg(msg);
                    }
                }
            }
            if opts.content_addressed && dedup_savings_bytes > 0 && !opts.quiet {
                eprintln!(
                    "tzip u: content-addressed dedup saved {} bytes (sorted rebuild)",
                    dedup_savings_bytes,
                );
            }
        } else {
            // Phase 1: byte-copy kept entries in original CDR order,
            // collapsing kept-kept duplicates when
            // (hash, method, encrypted) all match.
            let mut seen: std::collections::HashMap<
                ([u8; 32], u16, bool),
                (u64, u64),
            > = std::collections::HashMap::new();
            let mut dedup_savings_bytes: u64 = 0;
            for re in &kept {
                let mut re = re.clone();
                let name = re.name.clone();
                populate_lfh_size(&mut arch, &mut re, name)?;
                let comp_size = re.comp_size;
                let display_name = re.name.clone();
                let mut deduped = false;
                if opts.content_addressed {
                    if let Some(hash) = re.sha256_digest {
                        let key = (hash, re.method_on_wire, re.encrypted);
                        if let Some(&(prior_lfh, prior_comp)) = seen.get(&key) {
                            zw.record_existing(&re, prior_lfh);
                            dedup_savings_bytes =
                                dedup_savings_bytes.saturating_add(prior_comp);
                            deduped = true;
                        }
                    }
                }
                if !deduped {
                    arch.carry_entry_to(&re, &mut zw)?;
                    if opts.content_addressed {
                        if let (Some(hash), Some(loc)) =
                            (re.sha256_digest, zw.last_entry_location())
                        {
                            let key = (hash, re.method_on_wire, re.encrypted);
                            seen.entry(key)
                                .or_insert((loc.lfh_offset, loc.comp_size));
                        }
                    }
                }
                progress.inc(comp_size);
                progress.set_msg(format!("carried {}", display_name));
            }
            // Phase 2: parallel encode of new items; the shared
            // `seen` map lets new entries dedup against kept
            // bodies when their (hash, method, encrypted) tuple
            // matches (same compression + crypto envelope).
            let dedup_arg = if opts.content_addressed {
                Some((&mut seen, &mut dedup_savings_bytes))
            } else {
                None
            };
            encode_items_into_writer(opts, new_items, &mut zw, &progress, None, dedup_arg)?;
            if opts.content_addressed && dedup_savings_bytes > 0 && !opts.quiet {
                eprintln!(
                    "tzip u: content-addressed dedup saved {} bytes (rebuild)",
                    dedup_savings_bytes,
                );
            }
        }

        // ChatGPT review #6: if the source had `.tzip/names.v1`
        // (or the user explicitly asked for it this run), emit a
        // fresh one covering the final kept + new name set. Term /
        // facet / columnar indices were dropped earlier — they
        // need re-tokenisation of plaintext bodies to rebuild
        // correctly, which costs full decompression of kept
        // entries; left for a dedicated `tzip reindex` pass.
        if want_regen_names {
            let names = zw.entry_names();
            if !names.is_empty() {
                let payload = crate::nameidx::build(
                    &names.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
                )?;
                crate::sentinel::emit(
                    &mut zw,
                    opts,
                    crate::nameidx::INDEX_ENTRY_NAME,
                    payload,
                )?;
            }
        }

        // #199: emit fresh v1 + v2 manifest sentinels at
        // parent_gen + 1. Must be last so every other sentinel is
        // already recorded on `zw` when `harvest_segment_records`
        // walks the entry list.
        emit_update_manifests(&mut zw, opts, parent_gen + 1)?;

        let mut inner = zw.finish()?;
        inner.flush()?;
        inner.get_mut().sync_all().context("sync_all on temp archive")?;
        // Trim preallocated tail to the actual archive size.
        let actual_len = inner.get_mut().stream_position().unwrap_or(0);
        if actual_len > 0 {
            let _ = inner.get_mut().set_len(actual_len);
        }
        drop(inner);
        progress.finish("done");
        Ok(())
    })();

    match result {
        Ok(()) => std::fs::rename(&tmp_path, &opts.archive).with_context(|| {
            format!(
                "atomic rename {} -> {}",
                tmp_path.display(),
                opts.archive.display()
            )
        }),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}

enum Mixed {
    Kept(ReadEntry),
    New(WorkItem),
}

impl Mixed {
    fn name(&self) -> &str {
        match self {
            Mixed::Kept(re) => &re.name,
            Mixed::New(w) => &w.name_in_archive,
        }
    }
}

fn populate_lfh_size(arch: &mut Archive, re: &mut ReadEntry, want_name: String) -> Result<()> {
    if re.lfh_total_size != 0 {
        return Ok(());
    }
    // Find the entry index by name (O(1) via MPH when the archive
    // carries one, otherwise the same linear scan as before).
    let idx = arch
        .lookup_entry_idx(&want_name)
        .ok_or_else(|| anyhow!("internal: entry {} vanished from archive", want_name))?;
    re.lfh_total_size = arch.lfh_total_size_of(idx)?;
    Ok(())
}

// ── Encoder helpers ────────────────────────────────────────────────────────

// Dedup tuple carries the (map, &mut savings_counter) pair that's
// inlined at the single call site; a named alias would obscure it.
#[allow(clippy::type_complexity)]
pub(crate) fn encode_items_into_writer<W: Write + Seek>(
    opts: &Options,
    items: Vec<WorkItem>,
    zw: &mut ZipWriter<W>,
    progress: &Arc<Progress>,
    index_seg: Option<&mut IndexSegment>,
    // #183: when `Some`, each new entry is routed through
    // `write_entry_maybe_dedup_keyed` using this map; the caller
    // pre-seeds it with carried-entry
    // `(hash, method, encrypted)` tuples for cross-cohort dedup
    // and reads `dedup_savings` out after the call returns. Keying
    // on the triple keeps the extraction bytes correct — two entries
    // can share an LFH offset only when their compression + crypto
    // envelopes produce byte-identical stored bodies.
    dedup: Option<(
        &mut std::collections::HashMap<([u8; 32], u16, bool), (u64, u64)>,
        &mut u64,
    )>,
) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let total_bytes: u64 = items.iter().map(|i| i.size).sum();
    let total_files = items.len() as u64;

    let read_bound = (opts.read_jobs * 2).max(2);
    let cpu_bound = (opts.cpu_jobs * 2).max(2);
    let (raw_tx, raw_rx) = bounded::<RawItem>(read_bound);
    let (enc_tx, enc_rx) = bounded::<EncodedEntry>(cpu_bound);
    let (feed_tx, feed_rx) = bounded::<(u64, WorkItem)>(read_bound);

    let index_counter = Arc::new(AtomicU64::new(0));
    // #242 per-entry recipient override: apply the opts map to each
    // item at feed time. Mount commit sets the map; everyone else
    // passes an empty one so the override stays None (the global
    // `opts.recipients` then wins as before).
    let per_entry_recipients = opts.pqc_recipient_overrides.clone();
    let feeder = {
        let feed_tx = feed_tx.clone();
        let index_counter = Arc::clone(&index_counter);
        thread::spawn(move || -> Result<()> {
            for mut it in items {
                if let Some(ov) = per_entry_recipients.get(&it.name_in_archive) {
                    it.pqc_recipient_override = Some(Arc::clone(ov));
                }
                let idx = index_counter.fetch_add(1, AtomicOrdering::Relaxed);
                if feed_tx.send((idx, it)).is_err() {
                    break;
                }
            }
            Ok(())
        })
    };
    drop(feed_tx);

    let source: Arc<dyn Source> = Arc::new(LocalFsSource { keep_cache: opts.keep_cache });
    let mut reader_handles = Vec::new();
    for _ in 0..opts.read_jobs {
        let feed_rx = feed_rx.clone();
        let raw_tx = raw_tx.clone();
        let source = Arc::clone(&source);
        reader_handles.push(thread::spawn(move || -> Result<()> {
            while let Ok((index, item)) = feed_rx.recv() {
                let bytes = source.read(&item)?;
                if raw_tx
                    .send(RawItem { index, item, bytes })
                    .is_err()
                {
                    break;
                }
            }
            Ok(())
        }));
    }
    drop(feed_rx);
    drop(raw_tx);

    let method = opts.method;
    let pdf_recompress = opts.pdf_recompress;
    let pdf_allow_truncated = opts.pdf_allow_truncated;
    let pdf_metadata = opts.pdf_metadata;
    let pdf_fulltext = opts.pdf_fulltext;
    let level = opts.level;
    let password = opts.password.clone();
    let recipients: Option<Arc<Vec<crate::pqc::HybridRecipientPublicKey>>> =
        if opts.recipients.is_empty() {
            None
        } else {
            let keys: Result<Vec<_>> = opts
                .recipients
                .iter()
                .map(|p| crate::pqc::read_hybrid_pub_file(p))
                .collect();
            Some(Arc::new(keys?))
        };
    let want_md5 = opts.write_md5;
    let want_sha256 = opts.write_sha256;
    // Workers inspect this to decide whether to tokenize (for the
    // term segment) and whether to ship plaintext (for facet
    // builders). Both default off when the caller didn't supply an
    // `IndexSegment`.
    let index_globs_for_workers: Arc<Vec<String>> = match &index_seg {
        Some(seg) => Arc::clone(&seg.index_terms_globs),
        None => Arc::new(Vec::new()),
    };
    let want_facet_for_workers = index_seg
        .as_ref()
        .map(|s| s.want_facet())
        .unwrap_or(false);
    let single_file_parallel = matches!(method, Method::Deflate)
        && total_files == 1
        && total_bytes >= compress::PARALLEL_DEFLATE_THRESHOLD;

    let mut cpu_handles = Vec::new();
    for _ in 0..opts.cpu_jobs {
        let raw_rx = raw_rx.clone();
        let enc_tx = enc_tx.clone();
        let password = password.clone();
        let recipients = recipients.clone();
        let index_globs = Arc::clone(&index_globs_for_workers);
        cpu_handles.push(thread::spawn(move || -> Result<()> {
            let mut scratch = Scratch::new();
            while let Ok(raw) = raw_rx.recv() {
                let index_terms_match = !index_globs.is_empty()
                    && index_globs
                        .iter()
                        .any(|g| walker::is_excluded(&raw.item.name_in_archive, std::slice::from_ref(g)));
                let want_facet_body = want_facet_for_workers && index_terms_match;
                let entry = pipeline::encode_item(
                    raw,
                    method,
                    level,
                    password.as_deref(),
                    recipients.as_deref().map(|v| v.as_slice()),
                    &mut scratch,
                    single_file_parallel,
                    want_md5,
                    want_sha256,
                    index_terms_match,
                    want_facet_body,
                    pdf_recompress,
                    pdf_allow_truncated,
                    pdf_metadata,
                    pdf_fulltext,
                )?;
                if enc_tx.send(entry).is_err() {
                    break;
                }
            }
            Ok(())
        }));
    }
    drop(raw_rx);
    drop(enc_tx);

    let mut wrote = 0u64;
    // Reborrow so the closure doesn't move `index_seg`.
    let mut seg = index_seg;
    let content_addressed = opts.content_addressed;
    let mut dedup = dedup;
    while let Ok(mut entry) = enc_rx.recv() {
        wrote += 1;
        let plain = entry.uncompressed_size;
        let msg = format!("{}/{} — {}", wrote, total_files, entry.name);
        if opts.verbose {
            eprintln!("added {}", entry.name);
        }
        // Drain index-segment payloads BEFORE `write_entry` consumes
        // `entry`. Posting IDs are absolute CDR positions
        // (`base_idx + local_count`).
        if let Some(s) = seg.as_deref_mut() {
            let abs_pos = s.base_idx + s.local_count;
            s.names.push(entry.name.clone());
            if let (Some(tokens), Some(tb)) = (entry.index_terms.take(), s.term_builder.as_mut()) {
                tb.add_prepared(abs_pos, tokens);
            }
            if let Some(body) = entry.facet_body.take() {
                for fb in &mut s.facet_builders {
                    fb.add_body(&body);
                }
                if let Some(cb) = s.columnar_builder.as_mut() {
                    cb.add_body(&body)?;
                }
            }
            #[cfg(feature = "pdf-metadata")]
            if let (Some(pages), Some(pb)) =
                (entry.pdf_pages.take(), s.pdf_pages_builder.as_mut())
            {
                for (page, tokens) in pages {
                    let set: std::collections::HashSet<Vec<u8>> =
                        tokens.into_iter().collect();
                    pb.add_prepared(abs_pos, page, set);
                }
            }
            s.local_count += 1;
        }
        if let Some((seen, savings)) = dedup.as_mut() {
            crate::pipeline::write_entry_maybe_dedup_keyed(
                zw,
                entry,
                content_addressed,
                seen,
                savings,
            )?;
        } else {
            zw.write_entry(entry)?;
        }
        progress.inc(plain);
        progress.set_msg(msg);
    }

    feeder
        .join()
        .map_err(|_| anyhow!("feeder thread panicked"))??;
    for h in reader_handles {
        h.join().ok().transpose()?;
    }
    for h in cpu_handles {
        h.join().ok().transpose()?;
    }
    Ok(())
}

/// Encode items in parallel, but return a `HashMap<position, EncodedEntry>`
/// keyed by the caller-supplied slot index instead of writing anywhere.
/// Used by rebuild + --sort mode where kept + new must interleave in a
/// deterministic order.
fn encode_items_to_map(
    opts: &Options,
    positioned_items: Vec<(usize, WorkItem)>,
    progress: &Arc<Progress>,
) -> Result<HashMap<usize, EncodedEntry>> {
    let mut map: HashMap<usize, EncodedEntry> = HashMap::new();
    if positioned_items.is_empty() {
        return Ok(map);
    }

    let positions: HashMap<u64, usize> = positioned_items
        .iter()
        .enumerate()
        .map(|(i, (pos, _))| (i as u64, *pos))
        .collect();
    let items: Vec<WorkItem> = positioned_items.into_iter().map(|(_, w)| w).collect();
    let total_files = items.len() as u64;
    let total_bytes: u64 = items.iter().map(|i| i.size).sum();

    let read_bound = (opts.read_jobs * 2).max(2);
    let cpu_bound = (opts.cpu_jobs * 2).max(2);
    let (raw_tx, raw_rx) = bounded::<RawItem>(read_bound);
    let (enc_tx, enc_rx) = bounded::<EncodedEntry>(cpu_bound);
    let (feed_tx, feed_rx) = bounded::<(u64, WorkItem)>(read_bound);

    let feeder = {
        let feed_tx = feed_tx.clone();
        thread::spawn(move || -> Result<()> {
            for (i, it) in items.into_iter().enumerate() {
                if feed_tx.send((i as u64, it)).is_err() {
                    break;
                }
            }
            Ok(())
        })
    };
    drop(feed_tx);

    let source: Arc<dyn Source> = Arc::new(LocalFsSource { keep_cache: opts.keep_cache });
    let mut reader_handles = Vec::new();
    for _ in 0..opts.read_jobs {
        let feed_rx = feed_rx.clone();
        let raw_tx = raw_tx.clone();
        let source = Arc::clone(&source);
        reader_handles.push(thread::spawn(move || -> Result<()> {
            while let Ok((index, item)) = feed_rx.recv() {
                let bytes = source.read(&item)?;
                if raw_tx
                    .send(RawItem { index, item, bytes })
                    .is_err()
                {
                    break;
                }
            }
            Ok(())
        }));
    }
    drop(feed_rx);
    drop(raw_tx);

    let method = opts.method;
    let pdf_recompress = opts.pdf_recompress;
    let pdf_allow_truncated = opts.pdf_allow_truncated;
    let pdf_metadata = opts.pdf_metadata;
    let pdf_fulltext = opts.pdf_fulltext;
    let level = opts.level;
    let password = opts.password.clone();
    let recipients: Option<Arc<Vec<crate::pqc::HybridRecipientPublicKey>>> =
        if opts.recipients.is_empty() {
            None
        } else {
            let keys: Result<Vec<_>> = opts
                .recipients
                .iter()
                .map(|p| crate::pqc::read_hybrid_pub_file(p))
                .collect();
            Some(Arc::new(keys?))
        };
    let want_md5 = opts.write_md5;
    let want_sha256 = opts.write_sha256;
    let single_file_parallel = matches!(method, Method::Deflate)
        && total_files == 1
        && total_bytes >= compress::PARALLEL_DEFLATE_THRESHOLD;

    let mut cpu_handles = Vec::new();
    for _ in 0..opts.cpu_jobs {
        let raw_rx = raw_rx.clone();
        let enc_tx = enc_tx.clone();
        let password = password.clone();
        let recipients = recipients.clone();
        cpu_handles.push(thread::spawn(move || -> Result<()> {
            let mut scratch = Scratch::new();
            while let Ok(raw) = raw_rx.recv() {
                let entry = pipeline::encode_item(
                    raw,
                    method,
                    level,
                    password.as_deref(),
                    recipients.as_deref().map(|v| v.as_slice()),
                    &mut scratch,
                    single_file_parallel,
                    want_md5,
                    want_sha256,
                    false, // update mode doesn't index terms (see Phase 4)
                    false, // facets likewise deferred to Phase 4
                    pdf_recompress,
                    pdf_allow_truncated,
                    pdf_metadata,
                    pdf_fulltext,
                )?;
                if enc_tx.send(entry).is_err() {
                    break;
                }
            }
            Ok(())
        }));
    }
    drop(raw_rx);
    drop(enc_tx);

    while let Ok(entry) = enc_rx.recv() {
        let pos = positions
            .get(&entry.index)
            .copied()
            .ok_or_else(|| anyhow!("unknown entry index {} from encoder", entry.index))?;
        // Progress is advanced later at the writer stage so sorted output
        // and progress counters stay in sync.
        let _ = progress;
        map.insert(pos, entry);
    }

    feeder
        .join()
        .map_err(|_| anyhow!("feeder thread panicked"))??;
    for h in reader_handles {
        h.join().ok().transpose()?;
    }
    for h in cpu_handles {
        h.join().ok().transpose()?;
    }
    Ok(map)
}

// ── Undo file ──────────────────────────────────────────────────────────────

fn undo_path_for(archive: &Path) -> PathBuf {
    let mut s = archive.as_os_str().to_os_string();
    s.push(".tzip-undo");
    PathBuf::from(s)
}

fn write_undo_file(
    path: &Path,
    orig_file_size: u64,
    cd_offset: u64,
    tail: &[u8],
) -> Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| {
            format!(
                "create undo file {} (another tzip -u may be running, or a \
                 prior run was interrupted — remove it manually if you're sure)",
                path.display()
            )
        })?;
    f.write_all(UNDO_MAGIC)?;
    f.write_all(&UNDO_VERSION.to_le_bytes())?;
    f.write_all(&orig_file_size.to_le_bytes())?;
    f.write_all(&cd_offset.to_le_bytes())?;
    f.write_all(tail)?;
    f.sync_all()?;
    Ok(())
}

struct UndoHeader {
    orig_file_size: u64,
    cd_offset: u64,
    tail_offset: u64,
}

fn read_undo_header(path: &Path) -> Result<UndoHeader> {
    let mut f = File::open(path).with_context(|| format!("open undo {}", path.display()))?;
    let mut magic = [0u8; 8];
    f.read_exact(&mut magic).context("read undo magic")?;
    if &magic != UNDO_MAGIC {
        bail!("{} is not a tzip undo file", path.display());
    }
    let mut v = [0u8; 4];
    f.read_exact(&mut v)?;
    let version = u32::from_le_bytes(v);
    if version != UNDO_VERSION {
        bail!(
            "undo file {} has version {} (expected {})",
            path.display(),
            version,
            UNDO_VERSION
        );
    }
    let mut o = [0u8; 8];
    f.read_exact(&mut o)?;
    let orig_file_size = u64::from_le_bytes(o);
    f.read_exact(&mut o)?;
    let cd_offset = u64::from_le_bytes(o);
    let tail_offset = f.stream_position()?;
    Ok(UndoHeader { orig_file_size, cd_offset, tail_offset })
}

pub fn attempt_recover_undo(archive: &Path) -> Result<()> {
    let undo = undo_path_for(archive);
    if !undo.exists() {
        return Ok(());
    }
    let hdr = read_undo_header(&undo)
        .with_context(|| format!("parse undo {}", undo.display()))?;
    let current_size = match std::fs::metadata(archive) {
        Ok(m) => m.len(),
        Err(_) => 0,
    };
    if current_size == hdr.orig_file_size {
        // No in-flight crash — the archive is intact and matches what the
        // undo file would restore it to. Stale undo, silently drop.
        std::fs::remove_file(&undo)
            .with_context(|| format!("remove stale undo {}", undo.display()))?;
        return Ok(());
    }
    // Crash recovery: restore the tail. Hand the header down so we
    // don't open+reparse the undo file a second time.
    restore_from_undo_with_hdr(archive, &undo, &hdr)?;
    eprintln!(
        "tzip: recovered {} from interrupted update (undo size = {} bytes)",
        archive.display(),
        hdr.orig_file_size
    );
    Ok(())
}

/// Legacy entry: used by the in-process error recovery path in
/// `run_update_append`, which doesn't have an `UndoHeader` in scope.
/// Reads the header, then delegates.
fn restore_from_undo(archive: &Path, undo: &Path) -> Result<()> {
    let hdr = read_undo_header(undo)?;
    restore_from_undo_with_hdr(archive, undo, &hdr)
}

fn restore_from_undo_with_hdr(archive: &Path, undo: &Path, hdr: &UndoHeader) -> Result<()> {
    let mut undo_file = File::open(undo)?;
    undo_file
        .seek(SeekFrom::Start(hdr.tail_offset))
        .context("seek to undo tail")?;
    let mut tail = Vec::new();
    undo_file.read_to_end(&mut tail).context("read undo tail")?;

    let mut archive_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(archive)
        .with_context(|| format!("reopen {} for restore", archive.display()))?;
    archive_file
        .set_len(hdr.cd_offset)
        .context("truncate archive to cd_offset")?;
    archive_file
        .seek(SeekFrom::Start(hdr.cd_offset))
        .context("seek for tail restore")?;
    archive_file
        .write_all(&tail)
        .context("write tail back")?;
    archive_file.sync_all().context("sync after restore")?;
    drop(archive_file);
    std::fs::remove_file(undo)
        .with_context(|| format!("remove undo {} after restore", undo.display()))?;
    Ok(())
}

/// Parse the central-directory bytes we snapshotted for the undo file,
/// so we can reconstruct the existing-entries list without reopening
/// the archive. Shares the CDR parser with `zipreader`, directly from
/// the in-memory tail — no scratch file, no fsync, no second open.
fn reparse_entries_from_tail(tail: &[u8], cd_offset: u64) -> Result<Vec<ReadEntry>> {
    crate::zipreader::parse_entries_from_tail(tail, cd_offset)
}

