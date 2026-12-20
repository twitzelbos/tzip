# RAG — GraphRAG ingest over tzip archives

Produce Microsoft-style **knowledge-graph sidecars** (entities,
relationships, communities, community reports) from a tzip archive's
source chunks, each row citing back to exact bytes via a `tzip://`
URI. Shipped in increment 3 of the RAG roadmap.

This is a **bolt-on** — we don't port GraphRAG to Rust. The wall-clock
cost of the pipeline is LLM API round-trips (entity extraction →
relationship extraction → community summarisation), not Python glue,
so a Rust port wouldn't move the needle. Instead `tzip graphrag ingest`
shells out to the upstream `graphrag` CLI, stages its inputs from our
chunks sidecar, drives a run with a tailored `settings.yaml`, rewrites
the output parquets to carry `tzip://` URIs, and injects them as
sidecars in the archive.

## When to reach for this vs plain `tzip embed`

Pure vector RAG (increment 2) answers *"which chunks are near my
query?"* well. It struggles with:

- **Global queries**: *"What are the main themes across the corpus?"*
  Vector search only surfaces chunks near your query embedding.
- **Multi-hop reasoning**: *"Which papers cite someone who co-authored
  with X on topic Y?"* Graph traversal is cheap; per-hop vector search
  is lossy.

GraphRAG's entity+relationship+community rollups give you both. The
cost: **10–100× the indexing bill** because every chunk makes multiple
LLM calls. Start with a small corpus; measure before scaling.

## Prerequisites

Install upstream GraphRAG in your Python environment:

```sh
pip install 'graphrag==3.3.*'   # Python 3.11–3.13
graphrag --help                  # sanity check it's on PATH
```

GraphRAG is in **maintenance mode** as of 2026-12. It still ships bug
fixes and dependency updates, but no new features. The config shape is
stable across the 3.x series — `tzip graphrag` targets v3.3.x and is
expected to work with any 3.x release. If you pin a specific minor,
note it next to your archive's provenance notes.

Your LLM endpoint:

```sh
export GRAPHRAG_API_KEY=sk-…
```

Any OpenAI-compatible endpoint works (vanilla OpenAI, Azure OpenAI,
together.ai, groq, local llama.cpp with the OpenAI shim, …).

## End-to-end: a ~kilochunk corpus

Assuming you've got a corpus directory `./papers/`:

```sh
# 1. Pack the corpus.
tzip create papers.zip ./papers -m store -q

# 2. Produce the chunks sidecar inside the archive. Required — graphrag
#    ingest reads .tzip/chunks.v1.jsonl, not raw entries.
tzip chunk papers.zip --with-manifest --chunk-size 512 --chunk-overlap 64 -q

# 3. Optional: also embed with your own vector store (increment 2).
#    graphrag ingest does NOT use these — it's independent provenance.
tzip embed papers.zip --embedder api \
    --api-url https://api.openai.com/v1/embeddings \
    --api-model text-embedding-3-small \
    --api-key-env OPENAI_API_KEY \
    --with-manifest -q

# 4. Build the knowledge graph. This is the expensive step — a
#    few-hundred-chunk corpus with gpt-4o-mini typically costs
#    $0.50-$5 and takes 5-20 minutes depending on concurrency.
tzip graphrag ingest papers.zip \
    --llm-url https://api.openai.com/v1 \
    --llm-model gpt-4o-mini \
    --llm-api-key-env GRAPHRAG_API_KEY
```

The ingest prints progress from upstream `graphrag` live (prefixed
`tzip graphrag:` so you can distinguish our output from its). On
success six sidecars land inside `papers.zip`:

```
.tzip/graphrag/documents.v1.parquet
.tzip/graphrag/text_units.v1.parquet          ← carries `source` tzip:// URIs
.tzip/graphrag/entities.v1.parquet
.tzip/graphrag/relationships.v1.parquet
.tzip/graphrag/communities.v1.parquet
.tzip/graphrag/community_reports.v1.parquet
```

## Inspecting the output

```sh
# List the knowledge-graph sidecars.
tzip ls papers.zip | grep '.tzip/graphrag/'

# Pull out the community_reports for ad-hoc analysis.
tzip cat papers.zip .tzip/graphrag/community_reports.v1.parquet \
    > community_reports.parquet
duckdb -c "select title, summary from read_parquet('community_reports.parquet') limit 5"

# The `text_units` sidecar carries a `source` column with tzip:// URIs
# pointing back at the originating chunk. Join it against `entities`
# via `text_unit_ids` to answer "where in my corpus was this entity
# mentioned?" with byte-level provenance.
tzip cat papers.zip .tzip/graphrag/text_units.v1.parquet > text_units.parquet
duckdb -c "select id, source from read_parquet('text_units.parquet') limit 3"
```

To resolve a URI back to its source bytes:

```sh
tzip resolve 'tzip://<archive-sha256>#entry=papers/survey.pdf&page=7&bytes=1024-2048'
```

See [rag-foundation.md](rag-foundation.md) for URI scheme details.

## Debugging a failed run

Pass `--keep-staging` to retain the intermediate directory on success.
Without it, `tzip graphrag ingest` cleans up its tempdir so a failed
run is the only time you see its guts. On failure the wrapper prints
the subprocess exit code and the last 50 lines of upstream's stderr,
and tells you to re-run with `--keep-staging` to inspect:

```sh
tzip graphrag ingest papers.zip … --keep-staging --staging-dir /tmp/grag
# After a failure, poke around /tmp/grag:
ls /tmp/grag/output/   # which tables did upstream write?
cat /tmp/grag/logs/*   # upstream's own run reports
```

## Determinism

**GraphRAG is non-deterministic.** LLM extractions are stochastic, so
two runs on the same chunks produce different entity/relationship
sets. The sidecar bytes will differ run-to-run.

This does **not** break the forthcoming incremental re-indexing
(increment 5). Incremental skips chunks whose SHA hasn't changed —
unchanged chunks are never re-processed, so the only non-determinism
users see is in freshly-added chunks' extraction output.

## Cost warning

A back-of-envelope reference point:

| Corpus     | Chunks | Model        | Cost     | Wall-clock |
|------------|--------|--------------|----------|------------|
| 10 papers  | ~200   | gpt-4o-mini  | ~$0.50   | ~5 min     |
| 100 papers | ~2000  | gpt-4o-mini  | ~$5      | ~15 min    |
| 1k papers  | ~20k   | gpt-4o-mini  | ~$50     | ~2 hours   |

Numbers are illustrative — depends heavily on chunk size, extraction
gleanings, community max-size, and your provider's price sheet. Start
small, read upstream's [cost guidance], and don't run a graphrag ingest
over an unfamiliar corpus with gpt-4 class models on first pass.

[cost guidance]: https://microsoft.github.io/graphrag/

## What's next

Increment 4 (hybrid query) is the payoff: `tzip query "..."` combines
`.tzip/vectors.v1.parquet` (vector candidates) + `.tzip/graphrag/*.parquet`
(graph expansion) to produce answers that cite exact bytes via
`tzip://` URIs.

## Features at work

- `src/cmd/rag/graphrag.rs` — CLI subcommand, chunks-sidecar extraction,
  `--with-manifest` sidecar injection
- `src/graphrag/stage.rs` (in `tzip-rag`) — per-chunk `.txt` writer,
  tailored `settings.yaml` for upstream v3.3.x shape
- `src/graphrag/run.rs` — subprocess invocation with line-oriented
  stderr streaming (`tzip graphrag:` prefix), API-key env propagation
  (no keys on disk), 50-line stderr tail on non-zero exit
- `src/graphrag/rewrite.rs` — reads the six output parquets, joins
  `text_units → documents → chunks` by title to add a `source` URI
  column, passes the other five through untouched
- [PR #262](https://github.com/twitzelbos/tzip/pull/262) — this
  increment

## Caveats

- **Upstream `graphrag` is operator-installed, not bundled.** `pip
  install graphrag` yourself; `tzip graphrag ingest` bails on PATH
  miss with that hint.
- **Determinism:** see §Determinism above. Not a bug.
- **S3/HTTPS archives** currently rejected on the CLI side (same shape
  as `tzip chunk --with-manifest`) — tracked as a follow-up to #257/258/262.
- **Upstream API key defaults to `GRAPHRAG_API_KEY`**, not
  `OPENAI_API_KEY`. Override with `--llm-api-key-env OPENAI_API_KEY`
  if you don't want to alias.
