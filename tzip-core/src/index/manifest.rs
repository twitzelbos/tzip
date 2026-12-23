//! `.tzip/manifest.v1` — single authoritative record of which index
//! components this archive carries.
//!
//! Before this module, each of `tzip grep` / `tzip aggregate` /
//! `tzip query` / `tzip jq` discovered its sidecar by walking the CDR
//! looking for a name prefix (`.tzip/names.v1`, `.tzip/terms.v1*`,
//! `.tzip/facets.v1/<f>[.segN]`, `.tzip/columnar.v1.parquet[.segN]`).
//! That worked, but the knowledge of "what sentinels exist and in
//! what versions" lived nowhere canonical — four callers, four
//! discovery routines. A future index addition had to touch every one.
//!
//! The manifest flips that: `tzip create` writes a single
//! `.tzip/manifest.v1` listing everything that's present, readers
//! consult it (via `Archive::manifest()`) for a one-shot answer, and
//! CDR-walk discovery stays as the fallback when the manifest is
//! absent or stale.
//!
//! ## Wire format
//!
//! Hand-rolled key/value text — no new crate dep, trivially hand-
//! inspectable with `tzip cat archive.zip .tzip/manifest.v1`. Each
//! line is `key = value`; `#` prefixes a comment; blank lines are
//! ignored. Keys with dotted paths represent nested state (e.g.
//! `facets.status_code = 3` means the `status_code` facet has 3
//! segments).
//!
//! ```text
//! # tzip index manifest
//! schema = 1
//! names = 1
//! terms = 2
//! columnar = 1
//! facets.status_code = 3
//! facets.user = 1
//! ```
//!
//! ## Backward-compatibility model
//!
//! - Older tzip binaries ignore the manifest sentinel because it's
//!   just another `.tzip/*` entry (which readers already skip from
//!   user-facing output).
//! - Newer readers that find no manifest fall back to the CDR-walk
//!   discovery path — no regression.
//! - Newer readers that find a manifest trust it as a fast
//!   capability check (`has_terms()`, etc.) but **do NOT** use it to
//!   short-circuit the actual segment-loading code paths yet: the
//!   segment-loader still reads from the CDR entries directly. That
//!   way, a stale manifest (e.g. one left over from a previous
//!   `tzip u` that didn't rewrite it — PR-for-later) can't cause a
//!   reader to miss an index component.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// v1 sentinel entry name. Stable across versions.
pub const MANIFEST_ENTRY_NAME: &str = ".tzip/manifest.v1";

/// v2 sentinel entry name. JSON-encoded, carries the per-segment
/// records v1's counts-only schema can't express. Writers emit
/// both v1 and v2 so older readers still parse the capability
/// bits; newer readers consulting v2 get offset / length /
/// cdr-index / generation for every sentinel.
pub const MANIFEST_V2_ENTRY_NAME: &str = ".tzip/manifest.v2.json";

/// Schema version this writer emits (v1 wire format). Readers that
/// see a higher schema should still parse the keys they recognise
/// and fall back on anything they don't.
pub const SCHEMA_VERSION: u32 = 1;

/// Schema version for the v2 JSON sentinel.
pub const SCHEMA_V2_VERSION: u32 = 2;

/// Kind of a tzip-owned sidecar, keyed so a reader can dispatch
/// without re-parsing the entry name. Keep variants string-identical
/// to the existing sidecar-name prefixes so manifest consumers can
/// also match by (kind, extracted leaf).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SegmentKind {
    /// `.tzip/names.v1[.segN]`.
    Names,
    /// `.tzip/terms.v1[.segN]`.
    Terms,
    /// `.tzip/columnar.v1.parquet[.segN]`.
    Columnar,
    /// `.tzip/pdf-pages.v1[.segN]` (#182 phase 2).
    PdfPages,
    /// `.tzip/facets.v1/<leaf>[.segN]`.
    Facet { field: String },
    /// The manifest sentinel(s) themselves. Recorded so a reader
    /// can walk the manifest to find the manifest (sic), and so
    /// `tzip verify` can distinguish "the manifest is in its own
    /// claim table" from "the manifest claims a segment that
    /// isn't in the CDR."
    Manifest,
    /// `.tzip/chunks.v1.jsonl` — the tzip-RAG chunk sidecar (#188).
    ChunksV1Jsonl,
    /// `.tzip/vectors.v1.parquet` — the tzip-RAG embeddings
    /// sidecar (#188).
    VectorsV1Parquet,
    /// `.tzip/graphrag/<artifact>.v1.parquet` — one of the GraphRAG
    /// output tables (documents, text_units, entities, relationships,
    /// communities, community_reports). #188.
    #[serde(rename = "graphrag")]
    GraphRag { artifact: String },
}

/// Shape the verify path builds from the archive's actual CDR to
/// hand to `Manifest::verify_against`. Carries exactly the
/// bytes-level fields the manifest claims so `verify_against` can
/// do its comparison without knowing anything about the archive's
/// reader abstraction.
pub struct ManifestActualSegment {
    pub name: String,
    pub cdr_index: u32,
    pub lfh_offset: u64,
    pub comp_size: u64,
    pub uncomp_size: u64,
    /// #197: lowercase hex SHA-256 of the segment body as it lives
    /// on disk right now. `None` when the verify pass is running
    /// with `--fast` (hash check skipped). `verify_against` compares
    /// `Some` values against the manifest claim and reports
    /// `HashMismatch` on disagreement; `None` skips the hash check
    /// for this segment.
    pub body_sha256: Option<String>,
}

/// One disagreement between the manifest and the archive, returned
/// by `Manifest::verify_against`. The verify subcommand turns these
/// into human-readable lines and an exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestFinding {
    Missing {
        name: String,
    },
    Extra {
        name: String,
    },
    Moved {
        name: String,
        claimed_cdr_index: u32,
        actual_cdr_index: u32,
        claimed_lfh_offset: u64,
        actual_lfh_offset: u64,
        claimed_comp_size: u64,
        actual_comp_size: u64,
        claimed_uncomp_size: u64,
        actual_uncomp_size: u64,
    },
    /// #197: segment body on disk doesn't hash to the manifest's
    /// claim — catches in-place tampering that didn't move offsets.
    HashMismatch {
        name: String,
        claimed: String,
        actual: String,
    },
    /// #198: segment is structurally fine but doesn't cover the
    /// current archive. `effective` is the computed state (`Stale`
    /// or `Partial`); `reason` is a human-readable phrase a reader
    /// can log verbatim. Informational — does not fail verify.
    Stale {
        name: String,
        effective: Validity,
        reason: String,
    },
}

/// #198: coverage state of a per-segment index at manifest-emit
/// time. The stored value reflects what the writer knew; readers
/// should additionally consult `Manifest::compute_effective_validity`
/// to catch segments that became stale AFTER emit (the append-mode
/// case where the parent manifest isn't re-written).
///
/// - `Fresh`: segment covers every indexable entry present at emit
///   time. The default; most records in a freshly-created archive.
/// - `Stale { reason }`: structurally valid but known not to cover
///   the current archive state (e.g., writer-side bulk mutation
///   left the segment behind).
/// - `Partial`: segment covers some but not all entries in a range
///   the writer wanted to index. Rarely emitted today; reserved
///   for future indexing modes that stop early on error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Validity {
    #[default]
    Fresh,
    Stale {
        reason: String,
    },
    Partial {
        covered_entries: u32,
        missing_entries: u32,
    },
}

impl Validity {
    pub fn is_fresh(&self) -> bool {
        matches!(self, Validity::Fresh)
    }
}

/// Per-segment record carried in the v2 manifest. One entry per
/// `.tzip/*` sentinel in the archive. Captures enough metadata that
/// a reader can (a) do a single Range-GET for this segment's body
/// without first fetching the CDR, (b) detect when a segment claim
/// contradicts the archive, (c) distinguish fresh vs stale segments
/// via the `generation` counter and the `validity` flag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentRecord {
    /// Full entry name as it appears in the CDR, e.g.
    /// `.tzip/terms.v1.seg3`.
    pub name: String,
    #[serde(flatten)]
    pub kind: SegmentKind,
    /// 0-based position in the CDR when the segment was written.
    pub cdr_index: u32,
    /// Byte offset of the LFH inside the archive. A reader can
    /// `Range: bytes=lfh_offset-(lfh_offset+comp_size+LFH_MAX)`
    /// to fetch the segment body without touching the CDR.
    pub lfh_offset: u64,
    /// Compressed (on-wire) body size.
    pub comp_size: u64,
    /// Uncompressed body size.
    pub uncomp_size: u64,
    /// Monotonic archive generation when this segment was emitted.
    /// 0 on `tzip create`; `tzip u` reads the parent manifest,
    /// adds 1, writes the new segments at the bumped generation.
    pub generation: u64,
    /// #197: SHA-256 of the segment's PLAINTEXT body (not the
    /// AES envelope), lowercase hex. `tzip verify` streams the
    /// body on disk, re-hashes, and reports `HashMismatch` if
    /// it differs — catches in-place tampering that didn't move
    /// offsets. Omitted on archives built before #197 (serialized
    /// as the empty string; the hash check is skipped for those).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body_sha256: String,
    /// #198: writer-stamped validity flag. `Fresh` at `tzip create`
    /// and at any full-rebuild `tzip u`. Append-mode `tzip u`
    /// doesn't re-emit the manifest, so parent segments keep their
    /// stamped value — readers should combine this with
    /// `Manifest::compute_effective_validity` to catch runtime
    /// staleness. Omitted (defaulted to `Fresh`) in archives built
    /// before #198.
    #[serde(default, skip_serializing_if = "Validity::is_fresh")]
    pub validity: Validity,
}

/// Private struct fields keep deslop-please's `field-leak` lint
/// happy — only this module can set them. Writers build the
/// manifest through `builder()` and readers consult the capability
/// predicates below.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub(crate) schema: u32,
    /// Number of `.tzip/names.v1[.segN]` sentinels present.
    /// `0` → no name index.
    pub(crate) names_segments: u32,
    /// Number of `.tzip/terms.v1[.segN]` sentinels present.
    pub(crate) terms_segments: u32,
    /// Number of `.tzip/columnar.v1.parquet[.segN]` sentinels present.
    pub(crate) columnar_segments: u32,
    /// Number of `.tzip/pdf-pages.v1[.segN]` sentinels present.
    /// `0` → no per-page PDF index. (#182 phase 2)
    pub(crate) pdf_pages_segments: u32,
    /// Per-facet-field segment counts, keyed by the facet's leaf
    /// name (the part after `.tzip/facets.v1/`). BTreeMap for a
    /// stable serialisation order — determinism makes
    /// byte-identical builds possible when the rest of the
    /// archive is deterministic too.
    pub(crate) facets: BTreeMap<String, u32>,
    /// v2: per-segment records. Empty when the manifest came from
    /// a v1-only archive (then the counts above are the only
    /// available signal).
    pub(crate) segments: Vec<SegmentRecord>,
    /// Monotonic archive generation — bumped by each `tzip u`
    /// commit. `0` on a freshly `tzip create`-d archive.
    pub(crate) generation: u64,
    /// #188: `1` when `.tzip/chunks.v1.jsonl` is present, else `0`.
    /// Represented as a u32 for consistency with the other
    /// capability counters even though RAG chunk sidecars are not
    /// currently segmented.
    pub(crate) chunks_jsonl_present: u32,
    /// #188: `1` when `.tzip/vectors.v1.parquet` is present, else `0`.
    pub(crate) vectors_parquet_present: u32,
    /// #188: Per-artifact graphrag sidecar presence, keyed by the
    /// artifact leaf name (`documents`, `entities`, …). Each value
    /// is `1` — graphrag sidecars are singleton per artifact, but
    /// a BTreeMap mirrors the facets shape and keeps v1 encoding
    /// deterministic.
    pub(crate) graphrag: BTreeMap<String, u32>,
}

/// Fluent builder. Used by `tzip create` to assemble a manifest
/// as sentinels are emitted; the final `.build()` returns the
/// immutable `Manifest` that gets encoded into
/// `.tzip/manifest.v1`.
pub struct ManifestBuilder {
    inner: Manifest,
}

impl ManifestBuilder {
    pub fn with_names_segments(mut self, n: u32) -> Self {
        self.inner.names_segments = n;
        self
    }
    pub fn with_terms_segments(mut self, n: u32) -> Self {
        self.inner.terms_segments = n;
        self
    }
    pub fn with_columnar_segments(mut self, n: u32) -> Self {
        self.inner.columnar_segments = n;
        self
    }
    pub fn with_pdf_pages_segments(mut self, n: u32) -> Self {
        self.inner.pdf_pages_segments = n;
        self
    }
    pub fn with_facet(mut self, field: impl Into<String>, segments: u32) -> Self {
        self.inner.facets.insert(field.into(), segments);
        self
    }
    /// #188: register the `.tzip/chunks.v1.jsonl` sidecar's presence.
    pub fn with_chunks_jsonl(mut self, present: bool) -> Self {
        self.inner.chunks_jsonl_present = if present { 1 } else { 0 };
        self
    }
    /// #188: register the `.tzip/vectors.v1.parquet` sidecar's presence.
    pub fn with_vectors_parquet(mut self, present: bool) -> Self {
        self.inner.vectors_parquet_present = if present { 1 } else { 0 };
        self
    }
    /// #188: register one GraphRAG artifact's sidecar presence.
    /// Callers invoke this once per artifact name (`documents`,
    /// `entities`, …).
    pub fn with_graphrag_artifact(mut self, artifact: impl Into<String>) -> Self {
        self.inner.graphrag.insert(artifact.into(), 1);
        self
    }
    /// Append a per-segment record (v2). Writers call this once per
    /// sentinel emission. The counts-based `with_*_segments` helpers
    /// stay for v1 writers; new emit sites should prefer this.
    pub fn record_segment(mut self, rec: SegmentRecord) -> Self {
        self.inner.segments.push(rec);
        self
    }
    /// Set the archive generation counter (v2). Default 0.
    pub fn with_generation(mut self, g: u64) -> Self {
        self.inner.generation = g;
        self
    }
    pub fn build(self) -> Manifest {
        self.inner
    }
}

impl Manifest {
    pub fn new() -> Self {
        Self {
            schema: SCHEMA_VERSION,
            ..Self::default()
        }
    }

    /// Start building a manifest. See `ManifestBuilder`.
    pub fn builder() -> ManifestBuilder {
        ManifestBuilder { inner: Manifest::new() }
    }

    pub fn schema(&self) -> u32 {
        self.schema
    }

    pub fn has_names(&self) -> bool {
        self.names_segments > 0
    }

    pub fn has_terms(&self) -> bool {
        self.terms_segments > 0
    }

    pub fn has_columnar(&self) -> bool {
        self.columnar_segments > 0
    }

    /// Returns `true` iff the manifest records at least one
    /// index or sidecar component.
    pub fn is_empty(&self) -> bool {
        self.names_segments == 0
            && self.terms_segments == 0
            && self.columnar_segments == 0
            && self.pdf_pages_segments == 0
            && self.facets.is_empty()
            && self.chunks_jsonl_present == 0
            && self.vectors_parquet_present == 0
            && self.graphrag.is_empty()
    }

    pub fn has_pdf_pages(&self) -> bool {
        self.pdf_pages_segments > 0
    }

    pub fn facet_fields(&self) -> impl Iterator<Item = &str> {
        self.facets.keys().map(|s| s.as_str())
    }

    /// #188: archive carries a `.tzip/chunks.v1.jsonl` sidecar.
    pub fn has_chunks_jsonl(&self) -> bool {
        self.chunks_jsonl_present > 0
    }

    /// #188: archive carries a `.tzip/vectors.v1.parquet` sidecar.
    pub fn has_vectors_parquet(&self) -> bool {
        self.vectors_parquet_present > 0
    }

    /// #188: archive carries any `.tzip/graphrag/*.v1.parquet` sidecars.
    pub fn has_graphrag(&self) -> bool {
        !self.graphrag.is_empty()
    }

    /// #188: iterate the artifact names of the graphrag sidecars
    /// present in this archive, in deterministic (alphabetic) order.
    pub fn graphrag_artifacts(&self) -> impl Iterator<Item = &str> {
        self.graphrag.keys().map(|s| s.as_str())
    }

    /// Does the manifest carry any v2 per-segment records?
    pub fn has_segments(&self) -> bool {
        !self.segments.is_empty()
    }

    /// Monotonic archive generation.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Cross-check this manifest against the archive's actual CDR
    /// entries, producing one `ManifestFinding` per disagreement.
    /// Zero findings = manifest and CDR agree on every segment.
    ///
    /// `actuals` is the shape the verify command assembles from the
    /// archive: `(name, cdr_index, lfh_offset, comp_size, uncomp_size)`
    /// for every `.tzip/*` sentinel in the archive, EXCLUDING the
    /// manifest sentinels themselves (which are deliberately absent
    /// from the v2 segments list).
    pub fn verify_against(
        &self,
        actuals: &[ManifestActualSegment],
    ) -> Vec<ManifestFinding> {
        let mut out = Vec::new();

        // Index actuals by name once so the lookup loops are linear.
        let actual_by_name: std::collections::BTreeMap<&str, &ManifestActualSegment> =
            actuals.iter().map(|a| (a.name.as_str(), a)).collect();

        // Index claimed segments too, skipping the self-referential
        // `Manifest` entries.
        let claimed: std::collections::BTreeMap<&str, &SegmentRecord> = self
            .segments
            .iter()
            .filter(|s| !matches!(s.kind, SegmentKind::Manifest))
            .map(|s| (s.name.as_str(), s))
            .collect();

        for name in claimed.keys() {
            if !actual_by_name.contains_key(name) {
                out.push(ManifestFinding::Missing { name: (*name).to_string() });
            }
        }
        for name in actual_by_name.keys() {
            if !claimed.contains_key(name) {
                out.push(ManifestFinding::Extra { name: (*name).to_string() });
            }
        }
        for name in claimed.keys().filter(|n| actual_by_name.contains_key(*n)) {
            let c = claimed[name];
            let a = actual_by_name[name];
            if c.cdr_index != a.cdr_index
                || c.lfh_offset != a.lfh_offset
                || c.comp_size != a.comp_size
                || c.uncomp_size != a.uncomp_size
            {
                out.push(ManifestFinding::Moved {
                    name: (*name).to_string(),
                    claimed_cdr_index: c.cdr_index,
                    actual_cdr_index: a.cdr_index,
                    claimed_lfh_offset: c.lfh_offset,
                    actual_lfh_offset: a.lfh_offset,
                    claimed_comp_size: c.comp_size,
                    actual_comp_size: a.comp_size,
                    claimed_uncomp_size: c.uncomp_size,
                    actual_uncomp_size: a.uncomp_size,
                });
            }
            // #197: hash check. Skipped when the manifest didn't
            // record a hash (pre-#197 archive) or when the caller
            // passed `--fast` (ManifestActualSegment.body_sha256
            // = None).
            if let (false, Some(actual_hash)) =
                (c.body_sha256.is_empty(), a.body_sha256.as_ref())
            {
                if *actual_hash != c.body_sha256 {
                    out.push(ManifestFinding::HashMismatch {
                        name: (*name).to_string(),
                        claimed: c.body_sha256.clone(),
                        actual: actual_hash.clone(),
                    });
                }
            }
        }
        out
    }

    /// Count of non-manifest segments claimed by this manifest.
    /// Used by `tzip verify`'s "N segments accounted for" summary.
    pub fn non_manifest_segment_count(&self) -> usize {
        self.segments
            .iter()
            .filter(|s| !matches!(s.kind, SegmentKind::Manifest))
            .count()
    }

    /// #198: compute effective runtime validity for every non-
    /// manifest segment, combining the stored `validity` flag with
    /// what the current CDR reveals.
    ///
    /// Promotion rules (stored → effective):
    /// - `Fresh` + no user entries past the segment's cdr_index →
    ///   stays `Fresh`.
    /// - `Fresh` + user entries past the segment's cdr_index →
    ///   promoted to `Stale { reason: "N newer entries not indexed" }`.
    ///   This is the append-mode case where the parent manifest
    ///   wasn't re-written.
    /// - `Stale` / `Partial` → passed through as-is.
    ///
    /// `user_entry_cdr_indices` is every CDR position of a non-
    /// sentinel entry (user payload) in the live archive. Readers
    /// get it by walking `arch.iter_entries()` and filtering out
    /// `.tzip/*` names.
    pub fn compute_effective_validity(
        &self,
        user_entry_cdr_indices: &[u32],
    ) -> Vec<(String, Validity)> {
        let max_user: Option<u32> = user_entry_cdr_indices.iter().copied().max();
        let mut out = Vec::new();
        for s in &self.segments {
            if matches!(s.kind, SegmentKind::Manifest) {
                continue;
            }
            // The sentinel sits at `s.cdr_index`. Entries at CDR
            // positions AFTER `s.cdr_index` landed later — on a
            // fresh archive, those are other sentinels (names,
            // manifest). On an archive that had `tzip u` run in
            // append mode, those are the newly-added user entries,
            // and the segment is stale for them.
            let later_user_entries: u32 = user_entry_cdr_indices
                .iter()
                .filter(|&&idx| idx > s.cdr_index)
                .count() as u32;
            let effective = match &s.validity {
                Validity::Fresh if later_user_entries > 0 => Validity::Stale {
                    reason: format!(
                        "{} user entries past CDR position {} not indexed \
                         (append-mode update without manifest refresh)",
                        later_user_entries, s.cdr_index,
                    ),
                },
                other => other.clone(),
            };
            let _ = max_user; // retained in signature for future ratio-based Partial detection
            out.push((s.name.clone(), effective));
        }
        out
    }
}

/// Walk a slice of `EntryLocation` (one per entry recorded on a
/// `ZipWriter`) and produce one `SegmentRecord` per tzip-owned
/// sentinel, stamped with `generation`. Non-sentinel entries (user
/// data, manifest sentinels themselves) are skipped.
///
/// Shared between `src/pipeline.rs` (create path, generation=0)
/// and `src/update/local.rs` (append + rebuild paths, generation =
/// parent+1). Lives in the manifest module so a future index type
/// can grow the sentinel classifier here without hunting across
/// call sites.
pub fn harvest_segment_records(
    locations: &[crate::zipwriter::EntryLocation],
    generation: u64,
) -> Vec<SegmentRecord> {
    let mut out = Vec::new();
    for loc in locations {
        let Some(kind) = Manifest::classify_sentinel_name(&loc.name) else {
            continue;
        };
        if matches!(kind, SegmentKind::Manifest) {
            continue;
        }
        let body_sha256 = loc
            .body_sha256
            .map(|b| hex_encode(&b))
            .unwrap_or_default();
        out.push(SegmentRecord {
            name: loc.name.clone(),
            kind,
            cdr_index: loc.cdr_index,
            lfh_offset: loc.lfh_offset,
            comp_size: loc.comp_size,
            uncomp_size: loc.uncomp_size,
            generation,
            body_sha256,
            // #198: writer-side harvest is always fresh — the record
            // reflects the just-written state. Append-mode promotes
            // parent manifest records to stale via a separate code
            // path (none today; see `Manifest::compute_effective_validity`
            // for the reader-side fallback).
            validity: Validity::Fresh,
        });
    }
    out
}

/// Lowercase-hex encoder for `[u8; 32]`. Lives next to the
/// manifest since that's where SegmentRecord.body_sha256 is
/// rendered.
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

impl Manifest {
    /// Classify a sentinel entry name into a `SegmentKind`. Returns
    /// `None` for anything that isn't a tzip-owned sidecar. Shared
    /// by the create pipeline and the update path so both agree on
    /// how a name maps to a kind.
    pub fn classify_sentinel_name(name: &str) -> Option<SegmentKind> {
        // Strip a trailing `.segN` so the classifier only has to
        // reason about the base name.
        let base = match name.rsplit_once(".seg") {
            Some((pre, n)) if n.chars().all(|c| c.is_ascii_digit()) => pre,
            _ => name,
        };
        if base == MANIFEST_ENTRY_NAME || base == MANIFEST_V2_ENTRY_NAME {
            return Some(SegmentKind::Manifest);
        }
        if base == crate::nameidx::INDEX_ENTRY_NAME {
            return Some(SegmentKind::Names);
        }
        if base == crate::termidx::INDEX_ENTRY_NAME {
            return Some(SegmentKind::Terms);
        }
        if base == crate::columnar::INDEX_ENTRY_NAME {
            return Some(SegmentKind::Columnar);
        }
        #[cfg(feature = "pdf-metadata")]
        if base == crate::pdf_pages::INDEX_ENTRY_NAME {
            return Some(SegmentKind::PdfPages);
        }
        // Even without `pdf-metadata` built, a reader may encounter
        // an archive produced with the feature; classify by literal
        // so manifest verification works everywhere.
        #[cfg(not(feature = "pdf-metadata"))]
        if base == ".tzip/pdf-pages.v1" {
            return Some(SegmentKind::PdfPages);
        }
        // `.tzip/facets.v1/<field>` — split the facet field name out
        // and carry it in the SegmentKind.
        let facet_prefix = ".tzip/facets.v1/";
        if let Some(field) = base.strip_prefix(facet_prefix) {
            if !field.is_empty() {
                return Some(SegmentKind::Facet { field: field.to_string() });
            }
        }
        // #188: tzip-RAG sidecars. Names are literal — RAG sidecars
        // are singletons today, no `.segN` suffix handling needed on
        // top of the generic strip above.
        if base == ".tzip/chunks.v1.jsonl" {
            return Some(SegmentKind::ChunksV1Jsonl);
        }
        if base == ".tzip/vectors.v1.parquet" {
            return Some(SegmentKind::VectorsV1Parquet);
        }
        // `.tzip/graphrag/<artifact>.v1.parquet` — carry the
        // artifact leaf name (`documents`, `entities`, …) so the
        // manifest can record each table individually.
        let graphrag_prefix = ".tzip/graphrag/";
        let graphrag_suffix = ".v1.parquet";
        if let Some(rest) = base.strip_prefix(graphrag_prefix) {
            if let Some(artifact) = rest.strip_suffix(graphrag_suffix) {
                if !artifact.is_empty() && !artifact.contains('/') {
                    return Some(SegmentKind::GraphRag {
                        artifact: artifact.to_string(),
                    });
                }
            }
        }
        None
    }

    /// Encode as the v2 JSON wire form (`.tzip/manifest.v2.json`).
    /// Returned bytes are suitable for a sentinel entry body;
    /// readers use `decode_v2`.
    pub fn encode_v2(&self) -> Result<Vec<u8>> {
        #[derive(Serialize)]
        struct V2<'a> {
            schema: u32,
            generation: u64,
            segments: &'a [SegmentRecord],
        }
        let v2 = V2 {
            schema: SCHEMA_V2_VERSION,
            generation: self.generation,
            segments: &self.segments,
        };
        serde_json::to_vec_pretty(&v2).context("encode v2 manifest JSON")
    }

    /// Parse the v2 JSON wire form. The returned `Manifest` carries
    /// the per-segment records and generation; counts are derived
    /// from the segments by walking `kind`, so `has_names()` etc.
    /// remain usable.
    pub fn decode_v2(bytes: &[u8]) -> Result<Self> {
        #[derive(Deserialize)]
        struct V2 {
            schema: u32,
            #[serde(default)]
            generation: u64,
            #[serde(default)]
            segments: Vec<SegmentRecord>,
        }
        let v2: V2 = serde_json::from_slice(bytes).context("decode v2 manifest JSON")?;
        if v2.schema < SCHEMA_V2_VERSION {
            bail!(
                "v2 manifest declares schema {} < {}",
                v2.schema, SCHEMA_V2_VERSION
            );
        }
        let mut m = Manifest::new();
        m.generation = v2.generation;
        // Derive capability counts from segment kinds so the v1
        // predicates keep working against v2-only archives.
        for s in &v2.segments {
            match &s.kind {
                SegmentKind::Names => m.names_segments += 1,
                SegmentKind::Terms => m.terms_segments += 1,
                SegmentKind::Columnar => m.columnar_segments += 1,
                SegmentKind::PdfPages => m.pdf_pages_segments += 1,
                SegmentKind::Facet { field } => {
                    *m.facets.entry(field.clone()).or_insert(0) += 1;
                }
                SegmentKind::Manifest => {} // not counted
                // #188: RAG sidecars. Singletons today, so clamp
                // the presence counter at 1 even if (future) a
                // segmented chunks/vectors layout emits more than
                // one record; `has_chunks_jsonl` / `has_vectors_parquet`
                // stay a correct capability check either way.
                SegmentKind::ChunksV1Jsonl => {
                    m.chunks_jsonl_present = 1;
                }
                SegmentKind::VectorsV1Parquet => {
                    m.vectors_parquet_present = 1;
                }
                SegmentKind::GraphRag { artifact } => {
                    m.graphrag.insert(artifact.clone(), 1);
                }
            }
        }
        m.segments = v2.segments;
        Ok(m)
    }

    /// Serialise to the canonical text form. Deterministic given
    /// the same fields (BTreeMap for facets, fixed line order).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = String::new();
        out.push_str("# tzip index manifest\n");
        out.push_str(&format!("schema = {}\n", self.schema));
        if self.names_segments > 0 {
            out.push_str(&format!("names = {}\n", self.names_segments));
        }
        if self.terms_segments > 0 {
            out.push_str(&format!("terms = {}\n", self.terms_segments));
        }
        if self.columnar_segments > 0 {
            out.push_str(&format!("columnar = {}\n", self.columnar_segments));
        }
        if self.pdf_pages_segments > 0 {
            out.push_str(&format!("pdf_pages = {}\n", self.pdf_pages_segments));
        }
        for (field, n) in &self.facets {
            // Field names come straight from the user's
            // `--facet '.path.leaf'` so they may contain dots.
            // Reject anything that'd break the key = value shape
            // instead of writing a parse-ambiguous manifest.
            if field.contains('=') || field.contains('\n') || field.contains('\r') {
                continue;
            }
            out.push_str(&format!("facets.{} = {}\n", field, n));
        }
        // #188: RAG sidecars. New keys — older readers skip them
        // (see the forward-compat branch in `decode`).
        if self.chunks_jsonl_present > 0 {
            out.push_str(&format!("chunks = {}\n", self.chunks_jsonl_present));
        }
        if self.vectors_parquet_present > 0 {
            out.push_str(&format!("vectors = {}\n", self.vectors_parquet_present));
        }
        for (artifact, n) in &self.graphrag {
            // Artifact names come from the `GRAPHRAG_ARTIFACT_NAMES`
            // whitelist — plain lowercase ASCII — but defensively
            // reject anything that'd break the key = value shape.
            if artifact.contains('=') || artifact.contains('\n') || artifact.contains('\r') {
                continue;
            }
            out.push_str(&format!("graphrag.{} = {}\n", artifact, n));
        }
        out.into_bytes()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let text = std::str::from_utf8(bytes)
            .context("manifest is not valid UTF-8")?;
        let mut m = Manifest::new();
        for (ln, raw_line) in text.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (k, v) = line
                .split_once('=')
                .ok_or_else(|| anyhow!("manifest line {} missing '=': {:?}", ln + 1, raw_line))?;
            let key = k.trim();
            let val = v.trim();
            match key {
                "schema" => {
                    m.schema = val.parse::<u32>()
                        .with_context(|| format!("schema not u32 on line {}", ln + 1))?;
                }
                "names" => m.names_segments = parse_u32(val, ln)?,
                "terms" => m.terms_segments = parse_u32(val, ln)?,
                "columnar" => m.columnar_segments = parse_u32(val, ln)?,
                "pdf_pages" => m.pdf_pages_segments = parse_u32(val, ln)?,
                // #188: RAG sidecars.
                "chunks" => m.chunks_jsonl_present = parse_u32(val, ln)?,
                "vectors" => m.vectors_parquet_present = parse_u32(val, ln)?,
                other if other.starts_with("facets.") => {
                    let field = &other["facets.".len()..];
                    if field.is_empty() {
                        bail!("manifest line {}: empty facet field name", ln + 1);
                    }
                    m.facets.insert(field.to_string(), parse_u32(val, ln)?);
                }
                other if other.starts_with("graphrag.") => {
                    let artifact = &other["graphrag.".len()..];
                    if artifact.is_empty() {
                        bail!("manifest line {}: empty graphrag artifact name", ln + 1);
                    }
                    m.graphrag.insert(artifact.to_string(), parse_u32(val, ln)?);
                }
                _ => {
                    // Unknown key: forward-compat — a newer writer
                    // may have added a key this reader doesn't
                    // understand. Skip rather than fail.
                    continue;
                }
            }
        }
        Ok(m)
    }
}

fn parse_u32(val: &str, ln: usize) -> Result<u32> {
    val.parse::<u32>()
        .with_context(|| format!("expected u32 on manifest line {}: {:?}", ln + 1, val))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_round_trip() {
        let m = Manifest::builder()
            .with_names_segments(2)
            .with_terms_segments(1)
            .with_columnar_segments(3)
            .with_facet("status_code", 4)
            .with_facet("user", 1)
            .build();

        let bytes = m.encode();
        let back = Manifest::decode(&bytes).expect("decode");
        assert_eq!(m, back);
    }

    /// #188: RAG sidecars (chunks + vectors + graphrag) survive v1
    /// encode/decode round-trip alongside the existing index kinds.
    #[test]
    fn encode_decode_round_trip_rag_sidecars() {
        let m = Manifest::builder()
            .with_names_segments(1)
            .with_chunks_jsonl(true)
            .with_vectors_parquet(true)
            .with_graphrag_artifact("entities")
            .with_graphrag_artifact("relationships")
            .build();

        let bytes = m.encode();
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(text.contains("chunks = 1"));
        assert!(text.contains("vectors = 1"));
        assert!(text.contains("graphrag.entities = 1"));
        assert!(text.contains("graphrag.relationships = 1"));

        let back = Manifest::decode(&bytes).expect("decode");
        assert_eq!(m, back);
        assert!(back.has_chunks_jsonl());
        assert!(back.has_vectors_parquet());
        assert!(back.has_graphrag());
        let artifacts: Vec<&str> = back.graphrag_artifacts().collect();
        assert_eq!(artifacts, vec!["entities", "relationships"]);
    }

    /// #188: `classify_sentinel_name` recognises every RAG sidecar
    /// layout so `harvest_segment_records` can catalogue them without
    /// per-site discovery code.
    #[test]
    fn classify_rag_sidecar_names() {
        assert_eq!(
            Manifest::classify_sentinel_name(".tzip/chunks.v1.jsonl"),
            Some(SegmentKind::ChunksV1Jsonl)
        );
        assert_eq!(
            Manifest::classify_sentinel_name(".tzip/vectors.v1.parquet"),
            Some(SegmentKind::VectorsV1Parquet)
        );
        assert_eq!(
            Manifest::classify_sentinel_name(".tzip/graphrag/entities.v1.parquet"),
            Some(SegmentKind::GraphRag {
                artifact: "entities".into(),
            })
        );
        assert_eq!(
            Manifest::classify_sentinel_name(".tzip/graphrag/community_reports.v1.parquet"),
            Some(SegmentKind::GraphRag {
                artifact: "community_reports".into(),
            })
        );
        // Nested paths under graphrag/ are not catalogued — no known
        // upstream layout emits them, and the manifest should refuse
        // to invent an artifact name for a path it doesn't recognise.
        assert_eq!(
            Manifest::classify_sentinel_name(".tzip/graphrag/subdir/x.v1.parquet"),
            None
        );
        // Non-tzip entries never classify.
        assert_eq!(Manifest::classify_sentinel_name("foo.txt"), None);
        assert_eq!(Manifest::classify_sentinel_name(".tzip/other.v1"), None);
    }

    /// #188: v2 JSON round-trip carries the RAG SegmentKinds and the
    /// derived capability counters agree with the per-segment list.
    #[test]
    fn v2_round_trip_rag_kinds() {
        let m = Manifest::builder()
            .with_generation(5)
            .record_segment(SegmentRecord {
                name: ".tzip/chunks.v1.jsonl".into(),
                kind: SegmentKind::ChunksV1Jsonl,
                cdr_index: 10,
                lfh_offset: 100,
                comp_size: 50,
                uncomp_size: 100,
                generation: 5,
                body_sha256: String::new(),
                validity: Validity::Fresh,
            })
            .record_segment(SegmentRecord {
                name: ".tzip/vectors.v1.parquet".into(),
                kind: SegmentKind::VectorsV1Parquet,
                cdr_index: 11,
                lfh_offset: 200,
                comp_size: 1000,
                uncomp_size: 1500,
                generation: 5,
                body_sha256: String::new(),
                validity: Validity::Fresh,
            })
            .record_segment(SegmentRecord {
                name: ".tzip/graphrag/entities.v1.parquet".into(),
                kind: SegmentKind::GraphRag {
                    artifact: "entities".into(),
                },
                cdr_index: 12,
                lfh_offset: 1300,
                comp_size: 400,
                uncomp_size: 500,
                generation: 5,
                body_sha256: String::new(),
                validity: Validity::Fresh,
            })
            .build();

        let bytes = m.encode_v2().expect("encode v2");
        let back = Manifest::decode_v2(&bytes).expect("decode v2");

        assert_eq!(back.generation(), 5);
        assert!(back.has_chunks_jsonl());
        assert!(back.has_vectors_parquet());
        assert!(back.has_graphrag());
        let artifacts: Vec<&str> = back.graphrag_artifacts().collect();
        assert_eq!(artifacts, vec!["entities"]);
        assert_eq!(back.segments.len(), 3);
    }

    /// #188: `is_empty` returns false for a manifest that carries
    /// ONLY RAG sidecars (no traditional index kinds).
    #[test]
    fn is_empty_false_with_only_rag_sidecars() {
        let m = Manifest::builder().with_chunks_jsonl(true).build();
        assert!(!m.is_empty());
        let m = Manifest::builder().with_vectors_parquet(true).build();
        assert!(!m.is_empty());
        let m = Manifest::builder()
            .with_graphrag_artifact("documents")
            .build();
        assert!(!m.is_empty());
    }

    #[test]
    fn decode_ignores_unknown_keys_and_comments() {
        let input = b"\
# a comment
schema = 1
names = 0
future_field = whatever
terms = 2
# trailing comment
";
        let m = Manifest::decode(input).unwrap();
        assert_eq!(m.schema(), 1);
        assert!(!m.has_names());
        assert!(m.has_terms());
    }

    #[test]
    fn decode_rejects_garbage() {
        let input = b"schema = not-a-number\n";
        assert!(Manifest::decode(input).is_err());
    }

    #[test]
    fn encode_skips_zero_counts() {
        let m = Manifest::new();
        let s = String::from_utf8(m.encode()).unwrap();
        // Only header + schema line, nothing else.
        assert!(s.contains("schema = 1"));
        assert!(!s.contains("names ="));
        assert!(!s.contains("terms ="));
        assert!(!s.contains("facets."));
    }

    #[test]
    fn capability_methods() {
        let m = Manifest::new();
        assert!(!m.has_names());
        assert!(!m.has_terms());
        assert!(!m.has_columnar());
        assert!(m.is_empty());
        assert!(m.facet_fields().next().is_none());

        let m2 = Manifest::builder()
            .with_names_segments(1)
            .with_terms_segments(2)
            .with_columnar_segments(3)
            .with_facet("x", 1)
            .build();
        assert!(m2.has_names());
        assert!(m2.has_terms());
        assert!(m2.has_columnar());
        assert!(!m2.is_empty());
        assert_eq!(m2.facet_fields().collect::<Vec<_>>(), vec!["x"]);
    }

    // ── #188 v2 manifest ─────────────────────────────────────────────────

    fn sample_segments() -> Vec<SegmentRecord> {
        vec![
            SegmentRecord {
                name: ".tzip/terms.v1".into(),
                kind: SegmentKind::Terms,
                cdr_index: 10,
                lfh_offset: 5000,
                comp_size: 1024,
                uncomp_size: 2048,
                generation: 3,
                body_sha256: "a".repeat(64),
                validity: Validity::Fresh,
            },
            SegmentRecord {
                name: ".tzip/facets.v1/status_code".into(),
                kind: SegmentKind::Facet { field: "status_code".into() },
                cdr_index: 11,
                lfh_offset: 6200,
                comp_size: 300,
                uncomp_size: 300,
                generation: 3,
                body_sha256: "b".repeat(64),
                validity: Validity::Fresh,
            },
            SegmentRecord {
                name: ".tzip/names.v1".into(),
                kind: SegmentKind::Names,
                cdr_index: 12,
                lfh_offset: 6600,
                comp_size: 400,
                uncomp_size: 400,
                generation: 3,
                body_sha256: String::new(), // pre-#197 empty case
                validity: Validity::Fresh,
            },
        ]
    }

    #[test]
    fn v2_encode_decode_round_trip() {
        let mut m = Manifest::new();
        m.generation = 3;
        m.segments = sample_segments();

        let bytes = m.encode_v2().unwrap();
        let back = Manifest::decode_v2(&bytes).unwrap();

        assert_eq!(back.generation(), 3);
        assert_eq!(back.segments.as_slice(), sample_segments().as_slice());
    }

    #[test]
    fn v2_decode_derives_capability_counts_from_segment_kinds() {
        let mut m = Manifest::new();
        m.segments = sample_segments();
        let bytes = m.encode_v2().unwrap();
        let back = Manifest::decode_v2(&bytes).unwrap();

        assert!(back.has_names());
        assert!(back.has_terms());
        assert!(!back.has_columnar()); // no columnar segment in the sample
        assert_eq!(back.facet_fields().collect::<Vec<_>>(), vec!["status_code"]);
    }

    #[test]
    fn v2_decode_rejects_old_schema_version() {
        let bad = br#"{"schema": 1, "generation": 0, "segments": []}"#;
        assert!(Manifest::decode_v2(bad).is_err());
    }

    #[test]
    fn v2_decode_rejects_malformed_json() {
        let bad = b"not even json";
        assert!(Manifest::decode_v2(bad).is_err());
    }

    #[test]
    fn v2_encode_produces_stable_shape() {
        let mut m = Manifest::new();
        m.generation = 7;
        m.segments = vec![sample_segments()[0].clone()];
        let s = String::from_utf8(m.encode_v2().unwrap()).unwrap();
        // Discriminator is flattened into the segment object; the
        // outer field is `kind`.
        assert!(s.contains("\"schema\": 2"), "schema not v2: {s}");
        assert!(s.contains("\"generation\": 7"));
        assert!(s.contains("\"kind\": \"terms\""),
            "terms discriminator missing: {s}");
    }

    #[test]
    fn v2_facet_record_round_trips_field_name() {
        let mut m = Manifest::new();
        m.segments = vec![SegmentRecord {
            name: ".tzip/facets.v1/user".into(),
            kind: SegmentKind::Facet { field: "user".into() },
            cdr_index: 0,
            lfh_offset: 1,
            comp_size: 2,
            uncomp_size: 3,
            generation: 0,
            body_sha256: String::new(),
            validity: Validity::Fresh,
        }];
        let bytes = m.encode_v2().unwrap();
        let back = Manifest::decode_v2(&bytes).unwrap();
        match &back.segments[0].kind {
            SegmentKind::Facet { field } => assert_eq!(field, "user"),
            other => panic!("unexpected kind: {other:?}"),
        }
    }

    #[test]
    fn hex_encode_lowercase_32_bytes() {
        let bytes: [u8; 32] = [
            0xde, 0xad, 0xbe, 0xef, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11,
            12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 0xff,
        ];
        let s = hex_encode(&bytes);
        assert_eq!(s.len(), 64);
        assert_eq!(&s[..8], "deadbeef");
        assert_eq!(&s[62..], "ff");
        assert!(s.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    /// `#[serde(skip_serializing_if)]` keeps the JSON tidy on
    /// pre-#197 archives — empty hashes don't get a noisy field.
    #[test]
    fn v2_omits_empty_body_sha256_from_wire() {
        let mut m = Manifest::new();
        m.segments = vec![SegmentRecord {
            name: ".tzip/names.v1".into(),
            kind: SegmentKind::Names,
            cdr_index: 0,
            lfh_offset: 1,
            comp_size: 2,
            uncomp_size: 3,
            generation: 0,
            body_sha256: String::new(),
            validity: Validity::Fresh,
        }];
        let s = String::from_utf8(m.encode_v2().unwrap()).unwrap();
        assert!(!s.contains("body_sha256"),
            "empty hash should be omitted from wire: {s}");
    }

    /// Hash check surfaces a `HashMismatch` finding when the actual
    /// body hash disagrees with the manifest's claim.
    #[test]
    fn verify_against_reports_hash_mismatch() {
        let mut m = Manifest::new();
        m.segments = vec![SegmentRecord {
            name: ".tzip/terms.v1".into(),
            kind: SegmentKind::Terms,
            cdr_index: 0,
            lfh_offset: 100,
            comp_size: 50,
            uncomp_size: 50,
            generation: 0,
            body_sha256: "a".repeat(64),
                validity: Validity::Fresh,
        }];
        let actuals = vec![ManifestActualSegment {
            name: ".tzip/terms.v1".into(),
            cdr_index: 0,
            lfh_offset: 100,
            comp_size: 50,
            uncomp_size: 50,
            body_sha256: Some("b".repeat(64)),
        }];
        let findings = m.verify_against(&actuals);
        assert_eq!(findings.len(), 1);
        match &findings[0] {
            ManifestFinding::HashMismatch { name, claimed, actual } => {
                assert_eq!(name, ".tzip/terms.v1");
                assert_eq!(claimed, &"a".repeat(64));
                assert_eq!(actual, &"b".repeat(64));
            }
            other => panic!("expected HashMismatch, got {other:?}"),
        }
    }

    /// `--fast` mode plants `body_sha256 = None` so the hash check
    /// is skipped per-segment. Offset / size / cdr_index checks
    /// still run.
    #[test]
    fn verify_against_skips_hash_check_when_actual_is_none() {
        let mut m = Manifest::new();
        m.segments = vec![SegmentRecord {
            name: ".tzip/terms.v1".into(),
            kind: SegmentKind::Terms,
            cdr_index: 0,
            lfh_offset: 100,
            comp_size: 50,
            uncomp_size: 50,
            generation: 0,
            body_sha256: "a".repeat(64),
                validity: Validity::Fresh,
        }];
        let actuals = vec![ManifestActualSegment {
            name: ".tzip/terms.v1".into(),
            cdr_index: 0,
            lfh_offset: 100,
            comp_size: 50,
            uncomp_size: 50,
            body_sha256: None,
        }];
        let findings = m.verify_against(&actuals);
        assert!(findings.is_empty(),
            "--fast should skip hash check, got findings: {findings:?}");
    }

    // ── #198 validity flag ─────────────────────────────────────────────

    #[test]
    fn validity_default_is_fresh_and_omitted_from_wire() {
        let mut m = Manifest::new();
        m.segments = vec![SegmentRecord {
            name: ".tzip/names.v1".into(),
            kind: SegmentKind::Names,
            cdr_index: 0,
            lfh_offset: 0,
            comp_size: 10,
            uncomp_size: 10,
            generation: 0,
            body_sha256: String::new(),
            validity: Validity::Fresh,
        }];
        let s = String::from_utf8(m.encode_v2().unwrap()).unwrap();
        assert!(!s.contains("\"validity\""),
            "Fresh default should not land on wire: {s}");
    }

    #[test]
    fn validity_stale_round_trips_through_v2() {
        let mut m = Manifest::new();
        m.segments = vec![SegmentRecord {
            name: ".tzip/terms.v1".into(),
            kind: SegmentKind::Terms,
            cdr_index: 5,
            lfh_offset: 0,
            comp_size: 10,
            uncomp_size: 10,
            generation: 0,
            body_sha256: String::new(),
            validity: Validity::Stale { reason: "bulk re-index".into() },
        }];
        let bytes = m.encode_v2().unwrap();
        let round = Manifest::decode_v2(&bytes).unwrap();
        assert_eq!(round.segments[0].validity,
            Validity::Stale { reason: "bulk re-index".into() });
    }

    #[test]
    fn compute_effective_validity_flags_append_mode_staleness() {
        // Segment at cdr_index=10 with stored Fresh; archive still
        // has users at CDR positions 20 + 21 → segment is stale
        // for those entries.
        let mut m = Manifest::new();
        m.segments = vec![SegmentRecord {
            name: ".tzip/terms.v1".into(),
            kind: SegmentKind::Terms,
            cdr_index: 10,
            lfh_offset: 0,
            comp_size: 10,
            uncomp_size: 10,
            generation: 1,
            body_sha256: String::new(),
            validity: Validity::Fresh,
        }];
        let users = vec![0, 5, 10, 20, 21];
        let effective = m.compute_effective_validity(&users);
        assert_eq!(effective.len(), 1);
        assert_eq!(effective[0].0, ".tzip/terms.v1");
        match &effective[0].1 {
            Validity::Stale { reason } => {
                assert!(reason.contains("2 user entries"),
                    "reason should name the count; got {reason}");
            }
            other => panic!("expected Stale, got {other:?}"),
        }
    }

    #[test]
    fn compute_effective_validity_leaves_fresh_when_no_later_entries() {
        let mut m = Manifest::new();
        m.segments = vec![SegmentRecord {
            name: ".tzip/terms.v1".into(),
            kind: SegmentKind::Terms,
            cdr_index: 100,
            lfh_offset: 0,
            comp_size: 10,
            uncomp_size: 10,
            generation: 0,
            body_sha256: String::new(),
            validity: Validity::Fresh,
        }];
        let users = vec![0, 50, 99]; // all before the segment
        let effective = m.compute_effective_validity(&users);
        assert_eq!(effective.len(), 1);
        assert_eq!(effective[0].1, Validity::Fresh);
    }
}
