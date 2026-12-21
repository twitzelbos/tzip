# Design: tzip-rag foundation — URI scheme + `tzip chunk`

> **Status (2026-12-20):** Increments 1, 2, 3, and 4 **shipped**.
>
> - Increment 1: workspace split (`tzip-core` + `tzip-rag`) + `tzip chunk` +
>   `tzip resolve` subcommands. See
>   [docs/scenarios/rag-foundation.md](../scenarios/rag-foundation.md).
> - Increment 2: `tzip embed` with mock + OpenAI-compatible API backends,
>   canonical `.tzip/vectors.v1.parquet` sidecar with per-row `tzip://`
>   citations, `--with-manifest` to inject the sidecar into the archive.
>   Opt-in sub-features `rag-local-embed` (candle + BGE-small-en-v1.5) and
>   `rag-lancedb` (external ANN store) carved out in Cargo.toml for later
>   slices. See [docs/scenarios/rag-embeddings.md](../scenarios/rag-embeddings.md).
> - Increment 3: `tzip graphrag ingest` — Python-bolt-on over Microsoft's
>   open-source GraphRAG (v3.3.x). Stages the archive's chunks sidecar,
>   drives `graphrag index` as a subprocess with live stderr, rewrites
>   `text_units` to carry a `source` tzip:// column, injects six parquets
>   at `.tzip/graphrag/{documents,text_units,entities,relationships,
>   communities,community_reports}.v1.parquet`. Upstream `graphrag` CLI
>   is NOT a build dep (operator-installed `pip install graphrag`). See
>   [docs/scenarios/rag-graphrag-ingest.md](../scenarios/rag-graphrag-ingest.md).
> - Increment 4: `tzip ask` — hybrid retrieval over the sidecars from
>   increments 2 and 3. Three modes (`vector`, `graph`, `hybrid`), brute-
>   force cosine over the in-memory vector slab, substring entity match
>   with BFS ego-net graph expansion, union-dedup + graph_boost, jsonl
>   and ANSI text output. Signature verification mirrors `tzip resolve`.
>   Named `ask` (not `query`) because `tzip query` is already the
>   inverted-index subcommand. See
>   [docs/scenarios/rag-hybrid-query.md](../scenarios/rag-hybrid-query.md).
>
> Open questions in §8 remain tracked as follow-ups; the shipped behaviour
> matches the decisions recorded in §3 and §4.

## Goal

Make a tzip archive the authoritative, content-addressed backing store for
RAG and knowledge-graph pipelines, such that every retrieved chunk — vector
hit, GraphRAG entity, LLM citation — resolves back to **exact bytes in a
specific, verifiable archive**.

This document specifies **increment 1** of a 5-increment ladder:

| # | Increment | Depends on |
|---|---|---|
| **1** | **Foundation: `tzip://` URI + `tzip chunk` JSONL** | — (this doc) |
| 2 | Vector sidecar: `tzip embed` (mock / OpenAI API) | #1 |
| 3 | Graph sidecar: `tzip graphrag ingest` (bolt-on Python) | #1 |
| **4** | **Hybrid query: `tzip ask "…"` + `tzip resolve URI`** | #1, #2, #3 |
| 5 | Incremental re-index via per-chunk SHA diff | #1 |

Increments 2–5 are **out of scope here** — this doc specifies only the
shared foundation they all consume.

## 1. Problem framing

tzip already has the primitives a RAG/knowledge-graph pipeline needs:
content-addressed bodies (per-entry SHA-256 extras from PR #183), per-page
PDF addressing (`.tzip/pdf-pages.v1` from PR #182), columnar sidecars
(`.tzip/columnar.v1.parquet`), tamper-evident signing (PQC via #236),
and append-mode updates with atomic commit. What's missing is a
canonical way to **name a sub-entry location** (a PDF page, a byte range
in a text file) so vectors and graph nodes can cite it, and a **chunker**
that emits those names alongside the text ready for ingestion.

A separate crate rather than growing tzip's core: the RAG layer will
drag in LLM clients, LanceDB, igraph bindings, probably `tiktoken-rs`
and tree-sitter — none of which belong in a general-purpose archiver.
Keeping the split means `tzip` stays small enough for `brew install`
users who just want parallel ZIP, while `tzip-rag` can carry a fatter
dependency set and iterate on its own cadence. The dependency arrow
goes one way: `tzip-rag` → `tzip`, never the reverse.

## 2. Crate layout

Current state: `Cargo.toml` is a single-crate package, not a workspace.
Adding `tzip-rag/` requires promoting the repo root to a Cargo workspace
and moving `tzip` to `tzip-core/` (or keeping it at the root as the
default member — Cargo supports both). Minimum restructure:

```
tzip/                       # workspace root (new [workspace] block)
├── Cargo.toml              # [workspace] members = ["tzip-core", "tzip-rag"]
├── tzip-core/              # existing crate, renamed from root
│   ├── Cargo.toml
│   └── src/
└── tzip-rag/               # new crate
    ├── Cargo.toml
    └── src/
```

Dependency shape:

```toml
# tzip-rag/Cargo.toml
[dependencies]
tzip-core = { path = "../tzip-core" }
serde     = { version = "1", features = ["derive"] }
serde_json = "1"
anyhow    = "1"
clap      = { version = "4", features = ["derive"] }
sha2      = "0.10"
# feature-gated:
tiktoken-rs = { version = "0.5", optional = true }
tree-sitter = { version = "0.22", optional = true }
```

No dependency the other way. `tzip-core` never knows `tzip-rag` exists.

The `tzip` CLI binary that today lives at the single-crate root either
(a) moves into `tzip-core` and re-exports `tzip-rag` subcommands behind
a `rag` feature, or (b) grows a thin `tzip-cli` wrapper crate that
glues both. **Recommend (a)** for now — one binary, `rag` feature off
by default, users who want RAG build with `--features rag`.

## 3. The `tzip://` URI scheme

A URI names a location inside a tzip archive at **sub-entry precision**
so citations, vectors, and graph nodes can point at it.

### Grammar

```
tzip://<archive-ref>#<fragment-params>

archive-ref    := <sha256-hex>              // content-addressed form (64 hex chars)
               | ca:<sha256-hex>            // explicit content-addressed
               | path:<url-encoded-path>    // local-path form; resolves to SHA at open
               | url:<url-encoded-url>      // s3:// or https:// at open

fragment-params := <param>(&<param>)*
param          := entry=<url-encoded-entry-name>   // required
               | page=<N>                           // 1-indexed for PDFs
               | bytes=<start>-<end>                // inclusive range in plaintext
               | line=<start>-<end>                 // 1-indexed, for text/code
               | chunk=<N>                          // synthetic chunk index
```

`entry=` is required. All other fragment params are optional; omit them
to cite the whole entry.

### Examples

```
tzip://3a7f4bb28c9bf21e4a0d9cfe715b28e4b2a6c0dd9cf4f8c2e3a1b8d7e4f5a6b7#entry=docs/paper.pdf&page=3&bytes=1024-2048
tzip://path:./corpus.zip#entry=src/lib.rs&chunk=7
tzip://url:s3://bucket/archive.zip#entry=notes.md&line=42-58
tzip://ca:3a7f...8c9b#entry=raw/log-2026-12.jsonl.gz
```

### Design calls (open — reviewers push here)

- **`bytes=` refers to DECOMPRESSED body bytes**, not raw stored bytes.
  Decompressed is what citations should mean ("bytes 1024–2048 of the
  PDF content"); raw-stored offsets are a storage-layer concern that
  shifts if the archive gets re-packed with a different compressor.
- **If both `page=` and `bytes=` are present**, `bytes=` is authoritative,
  `page=` is a human-readable hint. Resolvers return the byte range;
  renderers can prefer `page=` when showing a page number to the user.
- **`line=` as an alternative to `bytes=`** for text and code, 1-indexed,
  inclusive. Mutually exclusive with `bytes=` — if both present, prefer
  `bytes=` and ignore `line=`.
- **No chunk-text SHA in the URI**. The archive SHA already commits to
  the bytes; a moved-chunk citation should fail loudly (the resolver
  returns bytes that don't match the chunk's `id` SHA) rather than
  silently resolve to the wrong content.

### Resolution semantics

- `<sha256-hex>` / `ca:` form is the **canonical** form for persisted
  citations. Any resolver must verify the opened archive hashes to the
  stated SHA before returning bytes; mismatch is an error.
- `path:` and `url:` forms are **transient** — fine for pipeline
  intermediate artifacts, but a chunker emitting a sidecar should
  rewrite them to `ca:` form at commit time (compute the SHA, substitute).
- Resolution of `ca:` without a path hint requires a lookup table
  (keyring of known archives, or a CAS directory). The URI alone is
  self-describing but not self-locating — that's by design, so citations
  survive relocation.

## 4. `tzip chunk` subcommand

Produce ingestion-ready JSONL from an archive's contents.

### CLI surface

```
tzip chunk ARCHIVE [options]

Options:
  -o, --output <PATH>          Output JSONL file (default: stdout)
  --format text|pdf|code|auto  Chunking strategy per entry (default: auto, picks by extension)
  --chunk-size <N>             Target chunk size, chars by default (default: 2048 ≈ 512 tokens)
  --chunk-overlap <N>          Overlap between adjacent chunks (default: 256 chars)
  --include <GLOB>             Only chunk entries matching glob (repeatable)
  --exclude <GLOB>             Skip entries matching glob (repeatable)
  --pdf-pages                  Emit one chunk per PDF page (overrides --chunk-size for PDFs)
  --with-manifest              Write JSONL as `.tzip/chunks.v1.jsonl` INSIDE the archive
                               (appends via `tzip u`)
  --identity <PATH>            Private key for PQC-encrypted archives (required if encrypted)
  --archive-ref ca|path        Form used in emitted `source` URIs (default: ca)
```

### JSONL schema (one line per chunk)

```json
{
  "id": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
  "source": "tzip://3a7f...8c9b#entry=docs/paper.pdf&page=3&bytes=1024-2048",
  "entry": "docs/paper.pdf",
  "page": 3,
  "bytes": [1024, 2048],
  "line": null,
  "text": "The chunk content as a UTF-8 string.",
  "meta": {
    "format": "pdf",
    "token_estimate": 487,
    "produced_at": "2026-12-20T15:42:00Z",
    "chunker_version": "1",
    "tzip_version": "0.2.0"
  }
}
```

Field notes:
- `id` is `sha256_hex(text)`. Stable across runs; the key for dedup +
  incremental re-indexing (increment 5).
- `source` is a `ca:`-form URI by default; `--archive-ref path` emits
  `path:` form for throwaway pipelines.
- `page`, `bytes`, `line` are mirrored into first-class fields in
  addition to the URI, so consumers that don't want to parse the URI
  fragment can skip it.

### Design calls (open — reviewers push here)

- **Tokenizer**: ship a char/4 heuristic for `token_estimate` in v1.
  A `tokenizer` cargo feature pulls in `tiktoken-rs` for an accurate
  count. Keeping the hard-dep off by default avoids forcing OpenAI's
  tokenizer on every tzip-rag user.
- **Code chunking**: v1 does character-based. A `--code-semantic` flag
  feature-gates tree-sitter for AST-boundary-aware splits. Mentioning
  this now so the CLI surface is forward-compatible.
- **Sidecar location**: `.tzip/chunks.v1.jsonl` lives INSIDE the archive,
  same convention as other sidecars (`.tzip/pdf-pages.v1`,
  `.tzip/manifest.v2.json`). `--with-manifest` appends it via `tzip u`.
  The chunk sidecar never affects chunk `id` — the hash is of chunk text
  only, so appending the sidecar doesn't invalidate prior citations.
- **Determinism invariant**: `tzip chunk ARCHIVE <flags>` must produce
  **byte-identical JSONL output** given the same archive bytes + flags
  + tzip version. This is load-bearing for increment 5 (incremental
  re-indexing diffs by `id`). `produced_at` breaks determinism; move
  it to a separate run-metadata object (not per line), or omit it when
  `--deterministic` is set (default on when `--with-manifest`).

## 5. Provenance guarantees

**What "exact bytes" means at resolution time:**

- **Unencrypted archive**: `bytes=a-b` of the decompressed entry body.
  The archive SHA commits to the compressed bytes, which commit to the
  decompressed bytes via the standard DEFLATE / Store round-trip.
- **PQC-encrypted archive** (method 65532, per PR #237): resolution
  requires `--identity`; `bytes=a-b` refers to the plaintext after
  AES-GCM decrypt. The archive SHA commits to the ciphertext; the
  identity key commits to the plaintext via KEM-sealed CEK. End-to-end
  the citation is still byte-exact, but the resolver needs two inputs
  (archive + identity).
- **Signed archive** (ML-DSA, per PR #236): `tzip verify` checks the
  `.tzip/sig.v1` sentinel against the CDR. A resolver that hits a
  signed archive SHOULD verify the signature before returning bytes;
  fail loudly on mismatch. Citation integrity bootstraps from
  signature verification.

**Re-pack semantics**: if an archive gets re-packed (even losslessly —
same entries, same content, different compressor), its SHA changes.
Existing `ca:`-form URIs no longer resolve against the new archive.
**This is correct**. A stale citation failing loudly beats a stale
citation silently resolving to the wrong bytes (e.g., if the entry
was renamed or reordered). Users who re-pack intentionally should
plan to re-emit chunk JSONL and update downstream indices — that's
what increment 5 is for.

**Entry renames / deletes between archive versions** are a cross-version
concern deliberately not addressed here. A future `tzip migrate URI
--from ARCHIVE_A --to ARCHIVE_B` could rewrite citations by matching
entry names + body SHAs, but that's out of scope for the foundation.

## 6. Integration with later increments

**Increment 2 (LanceDB vector sidecar)**: the JSONL emitted by
`tzip chunk` is the exact ingestion format. A LanceDB row carries
`source` (URI string column), `id` (chunk SHA), `entry`, `page`,
`bytes_start`, `bytes_end`, `text`, plus the embedding vector added
by `tzip embed`. Queries return matching rows; the `source` URI is
the stable citation.

**Increment 3 (GraphRAG bolt-on)**: `tzip graphrag ingest` unpacks,
runs the upstream Python tool against the chunk JSONL, re-packs the
produced parquet artifacts as `.tzip/graphrag/entities.parquet`,
`.tzip/graphrag/relationships.parquet`, `.tzip/graphrag/communities.parquet`.
GraphRAG's `text_unit_ids` column carries our chunk `id`s unchanged,
so every entity + relationship cites back to the source URI via a
chunk-table join.

**Increment 4 (hybrid query)**: `tzip query "…"` combines LanceDB
k-NN candidates with GraphRAG community/ego expansion, returns a
result list where each item carries one or more `tzip://` URIs.
A `tzip resolve URI` helper opens the referenced archive, verifies
its SHA against the URI's `ca:` form, and returns the decoded bytes
(decrypting + verifying signature as needed). The helper's resolver
is a public API so downstream consumers (notebooks, apps) can
dereference citations directly.

**Increment 5 (incremental re-index)**: on re-chunk, diff the new
JSONL against the prior sidecar by `id` — chunks whose hash
collides with a prior `id` are unchanged and need no re-embedding /
re-extraction. The determinism invariant from §4 is what makes this
work: identical text → identical `id` → the diff is tight. For a
corpus where 5% of PDFs changed, re-embedding / re-extracting
touches ~5% of chunks, not 100%.

**Shipped in increment 5**:
- `tzip chunk --incremental` writes an `incremental_delta` block on
  the sidecar header: `{added, removed, unchanged, removed_ids}`.
  The chunk-set diff primitive lives in `tzip-rag::incremental::diff`
  and is keyed on the SHA-256 chunk id defined in §4.
- `tzip embed --incremental` reads the archive's existing
  `.tzip/vectors.v1.parquet`, carries forward embeddings for chunks
  whose id is still present, encodes only new chunks, drops stale
  rows. Bails if the current embedder's `model()` identifier doesn't
  match the sidecar's `tzip.model` KV metadata — switching models
  invalidates cosine-comparison semantics across rows and must
  rebuild.
- `tzip graphrag ingest --incremental` ships the **noop fast-path**:
  it reads the prior `.tzip/graphrag/documents.v1.parquet`'s
  `title` column (= chunk ids) and, when the current chunk set is
  byte-identical to the prior, skips the LLM invocation entirely.
  Any chunk-set drift (adds or removes) bails with a clear message
  directing the operator to re-run without `--incremental`. A
  schema-aware merge of entities/relationships/communities on
  partial drift is a tracked follow-up; the noop path is the primary
  operator win, making idempotent CI re-runs cost zero LLM credits.
- Follow-up: the current `tzip u`-based sidecar injection used by
  `--with-manifest` on chunk, embed, and graphrag has a sync
  side-effect that drops other `.tzip/` sidecars during each
  injection. The RAG test suite works around this by re-injecting
  cached sidecars through plain `tzip u`; a future increment should
  teach the injection layer to preserve the full `.tzip/` subtree.

## 7. What's NOT in scope for this doc

- Specific vector DB choice beyond "LanceDB is the increment-2 default";
  the increment-2 design doc will adjudicate alternatives (Qdrant,
  pgvector, custom HNSW on parquet).
- Embedding model choice. Local (candle, mistral.rs) vs hosted (OpenAI,
  Voyage, Cohere) is deferred to increment 2.
- Query-side semantics (how to rank, how to blend vector + graph scores,
  how to format citations for LLM consumption). Deferred to increment 4.
- Any LLM dependency in the `tzip chunk` path itself — chunking is pure
  text/bytes manipulation, no model required. This is intentional: the
  foundation stays cheap and LLM-free so users can bring their own
  pipeline.

## 8. Open questions summary

Reviewers should push on any of these before increment-1 implementation
starts:

- **URI: `bytes=`** refers to decompressed plaintext (recommended); does
  anyone need compressed-byte addressing for a different use case?
- **URI: `page=` + `bytes=`** → `bytes=` wins (recommended); alternative
  is to make them mutually exclusive.
- **URI: `line=`** for text/code (recommended); any objection to
  adding a fourth location param?
- **URI: no chunk-text SHA embedded** (recommended); alternative is
  `chunkhash=…` for self-validating citations.
- **URI: `path:` / `url:` as transient-only, rewritten to `ca:` at commit
  time** (recommended); alternative is to keep them first-class forever.
- **Crate layout: workspace with `tzip-core` + `tzip-rag`** (recommended);
  alternative is a sibling repo, or keep everything in-tree behind a
  `rag` feature flag.
- **CLI: single `tzip` binary with `--features rag`** (recommended);
  alternative is a separate `tzip-rag` binary.
- **Tokenizer: char/4 heuristic default, `tiktoken-rs` feature-gated**
  (recommended); alternative is model-specific tokenizer as default
  (which one?).
- **Code: character chunking default, `--code-semantic` feature-gated
  tree-sitter** (recommended); alternative is tree-sitter as default
  (heavier default install).
- **Sidecar: `.tzip/chunks.v1.jsonl` inside the archive** (recommended);
  alternative is an external `.jsonl` file next to the archive.
- **Determinism: enforced** (`produced_at` moved out of per-line) —
  non-negotiable for increment 5, flagging the UX cost in case a run
  timestamp in the JSONL is load-bearing for someone.
- **Resolver: verify signature before returning bytes from a signed
  archive** (recommended); alternative is "verify only on explicit
  `--verify`", which risks silently-stale citations.
