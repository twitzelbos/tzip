# RAG incremental re-indexing: re-chunk, re-embed, re-ingest only what changed

This scenario covers **increment 5** of the tzip-RAG roadmap — the
`--incremental` flag on `tzip chunk`, `tzip embed`, and `tzip graphrag
ingest`. The pitch is simple: if the archive's chunk set hasn't drifted
since the last run, the pipeline should cost ~0 wall-clock and ~0
dollars; if a handful of chunks changed, the pipeline should touch
only those.

The whole system hangs off one invariant: a chunk's `id` is the
SHA-256 of its text (§4 of the [foundation design](../design/tzip-rag-foundation.md)).
Identical text → identical id → "unchanged" is a cheap membership
check, not a re-embedding call.

## When to reach for it

- **CI runs over an archive that didn't change** — the common case.
  `--incremental` on all three commands returns in seconds with zero
  LLM credit burn.
- **A nightly chunk → embed → graphrag pipeline where most of the
  corpus is stable** — e.g. adding today's PDFs to a 50k-document
  archive. Full re-ingest is tens of dollars of embedding calls plus
  a multi-hour GraphRAG pass; `--incremental` touches only the new
  documents on the chunk + embed side and no-ops the GraphRAG pass
  until enough drift accumulates to warrant a rebuild.
- **Re-running `tzip embed` after changing nothing to verify the
  sidecar is intact** — the incremental path confirms "N reused, 0
  encoded, 0 dropped" and is a safe operation that only ever reads
  the archive and rewrites the same bytes.

Reach for a full re-run (without `--incremental`) when:
- You switch embedding models (incremental bails on model-id
  mismatch — rebuild to avoid mixing cosine-incomparable rows).
- You want to rebuild the GraphRAG community structure after enough
  corpus drift that the cached entities/relationships graph no
  longer reflects the content.

## Baseline: full pipeline first

Incremental always compares against an existing sidecar, so you
need a baseline run before any `--incremental` invocation has
anything to diff against.

```bash
mkdir corpus && cd corpus
echo "Post-quantum cryptography…" > pqc.txt
echo "LanceDB is a vector database…" > lancedb.txt

tzip create corpus.zip pqc.txt lancedb.txt
tzip chunk    corpus.zip --with-manifest -q
tzip embed    corpus.zip --with-manifest -q
tzip graphrag ingest corpus.zip \
  --llm-url https://api.openai.com/v1 \
  --llm-model gpt-4o-mini \
  --quiet
```

The archive now carries `.tzip/chunks.v1.jsonl`,
`.tzip/vectors.v1.parquet`, and the six
`.tzip/graphrag/<name>.v1.parquet` sidecars.

## `tzip chunk --incremental`: the delta header

Re-run chunking against the unchanged archive with `--incremental`:

```bash
tzip chunk corpus.zip --with-manifest --incremental
# → stderr: tzip chunk --incremental: added=0 removed=0 unchanged=4
```

The sidecar header now carries an `incremental_delta` block:

```json
{
  "schema": "tzip-chunks",
  "version": "v1",
  "produced_at": "2026-12-20T…Z",
  "incremental_delta": {
    "added": 0,
    "removed": 0,
    "unchanged": 4,
    "removed_ids": []
  },
  …
}
```

Add a new entry and re-chunk; the delta reports it:

```bash
echo "GraphRAG indexes entities…" > graphrag.txt
tzip u corpus.zip graphrag.txt -q
tzip chunk corpus.zip --with-manifest --incremental
# → stderr: tzip chunk --incremental: added=1 removed=0 unchanged=4
```

The `removed_ids` array in the header lists the chunk SHAs that
disappeared since the prior run — useful for downstream consumers
cleaning up external references.

## `tzip embed --incremental`: reuse unchanged vectors

With the updated chunks sidecar in place, `tzip embed --incremental`
reads the existing `.tzip/vectors.v1.parquet`, carries vectors
forward for chunks whose id is still present, and encodes **only
the new chunks**:

```bash
tzip embed corpus.zip --with-manifest --incremental
# → stderr: tzip embed --incremental: reused 4 embeddings, encoded 1 new, dropped 0 stale
```

The model-identifier check runs **before** any network call: if the
sidecar was produced with `model=text-embedding-3-small` and your
current invocation uses `model=text-embedding-3-large`, the command
bails:

```
tzip embed --incremental: existing sidecar was built with model
'text-embedding-3-small' but current embedder is
'text-embedding-3-large'. Re-run without --incremental to rebuild.
```

This is a hard failure, not a warning, because the two embedding
spaces aren't cosine-comparable — mixing rows would silently break
every downstream similarity query.

## `tzip graphrag ingest --incremental`: the noop fast-path

The most expensive step of the pipeline is GraphRAG — every ingest
is dozens or hundreds of LLM calls for entity extraction,
relationship extraction, and community report generation.
Incremental GraphRAG focuses on the case that actually matters for
operators: **re-running the pipeline against an unchanged corpus
must cost nothing.**

The implementation reads the prior run's
`.tzip/graphrag/documents.v1.parquet`, extracts the chunk ids from
its `title` column, and compares them to the current chunk set from
`.tzip/chunks.v1.jsonl`. If the sets are byte-identical:

```bash
tzip graphrag ingest corpus.zip \
  --llm-url https://api.openai.com/v1 \
  --llm-model gpt-4o-mini \
  --incremental
# → stderr: tzip graphrag --incremental: no chunk-set changes
#           (5 chunks match prior run); skipping LLM calls
# exit code: 0
```

No LLM calls. No staging. No subprocess launch. Just a parquet read
and a set comparison.

If the chunk set has drifted at all (adds **or** removes),
incremental bails with a clear message:

```
tzip graphrag --incremental: chunk-set drift detected
(added=1, removed=0). Merging into existing entities/relationships/
communities requires a schema-aware merge that is not yet
implemented. Re-run without --incremental to rebuild the graphrag
sidecars from scratch.
```

The decision to bail rather than attempt a partial merge is
deliberate: entity/relationship dedup semantics and community
rebuild wiring warrant their own increment. Shipping the noop
fast-path now already captures the primary operator win — idempotent
re-runs are free.

## What this means for a CI pipeline

A typical nightly CI job over a stable archive now looks like:

```bash
# Nightly job — runs every 24h regardless of corpus drift.
tzip chunk    corpus.zip --with-manifest --incremental -q
tzip embed    corpus.zip --with-manifest --incremental -q
tzip graphrag ingest corpus.zip --incremental \
  --llm-url … --llm-model … -q
```

On a day with no corpus changes: the chunk pass writes a new
sidecar header but byte-identical chunks, the embed pass reports
"reused N, encoded 0, dropped 0" and rewrites the same parquet, and
the graphrag pass short-circuits before invoking the LLM. Total LLM
spend: **$0**. Total wall-clock: seconds.

On a day with 10 new documents added: the chunk pass reports the
delta, the embed pass encodes just those new chunks, and the
graphrag pass bails with a drift message — the operator decides
whether the accumulated drift warrants a full rebuild (nightly cron
can pass `--incremental` always; a weekly job runs without the flag).

## Caveats

- Chunker configuration must be identical across runs. Changing
  `--chunk-size` or `--chunk-overlap` between runs produces
  different chunk ids for the same text, which incremental reports
  as 100% churn (everything added, everything removed). This is
  intentional — it's not safe to carry forward embeddings whose
  text boundaries changed.
- The `tzip u`-based sidecar injection used by `--with-manifest`
  currently has a sync side-effect that drops other `.tzip/`
  sidecars during each injection. The integration tests work
  around this by re-injecting cached sidecars through plain
  `tzip u`; a future increment will teach the injection layer to
  preserve the full `.tzip/` subtree so chunk/embed/graphrag can be
  composed freely.
