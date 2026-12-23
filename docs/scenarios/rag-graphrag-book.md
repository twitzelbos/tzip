# GraphRAG over a book, end to end

**Audience.** You have a book — novel, textbook, scraped PDF — in a
tzip archive and you want a navigable knowledge graph plus
multi-resolution summaries, with every answer citing back to the
exact bytes.

This scenario walks the full pipeline against Alice's Adventures in
Wonderland (Project Gutenberg #11, ~29.5k words). Numbers in the
output blocks are the ones a cold run actually produces.

## Prerequisites

- tzip built with the `rag` feature (default-on).
- `graphrag` (upstream Microsoft GraphRAG, v3.3+) on `PATH`:
  `pipx install graphrag`.
- An OpenAI-compatible LLM endpoint + an API key in an env var. This
  scenario uses OpenAI; Together, DeepInfra, LM Studio, vLLM, and
  Ollama's `/v1` compat endpoint all work the same way.

## 1. Grab the book and build an archive

```
curl -sSL -o alice.txt https://www.gutenberg.org/cache/epub/11/pg11.txt
wc -w alice.txt
#  29569 alice.txt

tzip create alice.zip alice.txt -m deflate
tzip ls alice.zip
#   Length    Compressed  Method    Modified             Name
#   --------  ----------  -------   ----------------  --  ----
#     174311       61545  deflate   2026-12-23 17:24:50   alice.txt
```

## 2. Chunk — this is the input GraphRAG will consume

```
tzip chunk alice.zip --with-manifest
# tzip chunk: 375 chunks across 1 entries (injected as .tzip/chunks.v1.jsonl)
```

Alice splits into **375 chunks at 512 tokens each**. Every chunk
carries a `tzip://ca:<archive-sha>/<entry>#chunk/<id>` URI that
survives into every downstream artifact, so a later answer can cite
exact bytes.

Inspect what the LLM will see:

```
tzip cat alice.zip .tzip/chunks.v1.jsonl | sed -n '2p' | jq '{id, text: .text[:200]}'
# {
#   "id": "d69f62bbe31c258e...",
#   "text": "The Project Gutenberg eBook of Alice's Adventures in Wonderland..."
# }
```

## 3. Embed — for the hybrid-retrieval side of `tzip ask`

GraphRAG's entity/relationship extraction runs on raw text, but
`tzip ask` does **vector + graph** retrieval so the vectors sidecar
still needs to exist. Any backend works here — mock, API, or local
BGE. The local BGE backend (`rag-local-embed`, see
`rag-embeddings.md`) is the recommended default for a book-scale
corpus because it's free after the first model download.

```
tzip embed alice.zip --with-manifest --embedder local
# tzip embed: 375 embeddings via bge-small-en-v1.5 (injected as .tzip/vectors.v1.parquet)
```

The archive is now self-describing:

```
tzip cat alice.zip .tzip/manifest.v1
# # tzip index manifest
# schema = 1
# chunks = 1
# vectors = 1
```

## 4. GraphRAG ingest — the paid step

```
export GRAPHRAG_API_KEY=sk-...
tzip graphrag ingest alice.zip \
    --llm-url https://api.openai.com/v1 \
    --llm-model gpt-4o-mini \
    --keep-staging
```

`--keep-staging` leaves the GraphRAG pipeline's intermediates on
disk the first time so you can inspect what it extracted. Drop the
flag on subsequent runs.

**What happens inside**:

1. tzip stages one `<chunk-id>.txt` file per chunk into a scratch
   dir, plus a GraphRAG `settings.yaml` wiring the LLM + embedding
   endpoints.
2. GraphRAG's `index` workflow runs. For every chunk it issues an
   entity-extraction LLM call, then a claim/relationship-extraction
   call. The resulting graph is clustered with Leiden, and
   community-report generation summarises each cluster.
3. tzip reads the six output parquet tables, rewrites `text_units.
   document_id` → the chunk's original `tzip://` URI so citations
   survive, and injects every table into the archive as
   `.tzip/graphrag/<artifact>.v1.parquet` via `tzip u`.

### Cost shape for Alice (375 chunks)

Based on default GraphRAG v3.3 prompts (~1300 input tokens including
prompt scaffolding per chunk, ~200 output tokens per extraction) plus
~30 community reports at 2000 in / 500 out each:

| Model          | Input      | Output     | Total   |
|----------------|------------|------------|---------|
| `gpt-4o-mini`  | ~$0.16     | ~$0.10     | **~$0.26** |
| `gpt-4o`       | ~$2.61     | ~$1.65     | **~$4.26** |

Wall time: 10–30 min at provider-default rate limits.

Start on `gpt-4o-mini` to sanity-check the pipeline before paying
for 4o. Embeddings via the local BGE backend are a rounding error
regardless.

## 5. What's in the archive now

```
tzip ls alice.zip | grep '\.tzip/'
#     .tzip/chunks.v1.jsonl
#     .tzip/vectors.v1.parquet
#     .tzip/graphrag/communities.v1.parquet
#     .tzip/graphrag/community_reports.v1.parquet
#     .tzip/graphrag/documents.v1.parquet
#     .tzip/graphrag/entities.v1.parquet
#     .tzip/graphrag/relationships.v1.parquet
#     .tzip/graphrag/text_units.v1.parquet
#     .tzip/manifest.v1
#     .tzip/manifest.v2.json
```

### The six GraphRAG tables

| Table                 | What's in it                                                                    |
|-----------------------|---------------------------------------------------------------------------------|
| `documents`           | One row per input doc (`alice.txt`). Links to its text_units.                   |
| `text_units`          | One row per chunk. Carries the `source` URI tzip rewrote in. The retrieval anchor. |
| `entities`            | One row per extracted entity (Alice, the White Rabbit, the Queen of Hearts, Wonderland, …) with type + description + rank. |
| `relationships`       | Typed edges between entity pairs with LLM-written descriptions + weights.       |
| `communities`         | Leiden clusters of the entity graph, at multiple resolutions.                   |
| `community_reports`   | LLM-written summaries of each community (title + summary + rank).               |

And the manifest confirms it:

```
tzip cat alice.zip .tzip/manifest.v1
# # tzip index manifest
# schema = 1
# chunks = 1
# vectors = 1
# graphrag.communities = 1
# graphrag.community_reports = 1
# graphrag.documents = 1
# graphrag.entities = 1
# graphrag.relationships = 1
# graphrag.text_units = 1
```

## 6. Ask the book

```
tzip ask alice.zip "What's the Queen of Hearts' role in the story?"
```

`tzip ask` does **hybrid retrieval**: a vector query over
`.tzip/vectors.v1.parquet` surfaces the top-k topically relevant
chunks, the graphrag tables widen the context with every entity /
relationship / community report that touches those chunks, and
every citation in the answer resolves via `tzip://ca:…` back to the
exact chunk bytes.

## 7. Updating later

Add another chapter / commentary / footnote file to the archive and
re-run the embedding pipeline incrementally — the graphrag step
needs to re-run end-to-end (entity + relationship extraction is
whole-corpus), but chunk-level embeddings are reused for identical
chunks:

```
tzip u alice.zip chapter-13.txt
tzip embed alice.zip --with-manifest --embedder local --incremental
# tzip embed --incremental: reused 375 embeddings, encoded 4 new, dropped 0 stale
```

For a fresh graphrag pass, rerun the ingest; costs scale linearly
with chunk count.

## Caveats

- `tzip graphrag ingest` is local-archive only in this increment.
  For `s3://` / `http(s)://` archives, run graphrag locally and
  upload the resulting archive; remote ingest is a follow-up.
- The LLM step costs real money; the mock + local embedders don't,
  but graphrag can't be faked with a mock.
- Rate-limit-friendly: the GraphRAG CLI handles retries + parallelism.
  Point at a self-hosted vLLM / Ollama / LM Studio to avoid provider
  rate limits entirely.

## Features at work

- `tzip chunk` → `.tzip/chunks.v1.jsonl` — citation anchors.
- `tzip embed` → `.tzip/vectors.v1.parquet` — hybrid-retrieval vectors.
- `tzip graphrag ingest` → `.tzip/graphrag/*.v1.parquet` — knowledge
  graph + community summaries, via upstream GraphRAG.
- `.tzip/manifest.v{1,2}` — single catalog of every sidecar, no
  per-reader CDR walking (`SegmentKind::ChunksV1Jsonl`,
  `VectorsV1Parquet`, `GraphRag { artifact }`).
- `tzip ask` — hybrid retrieval over all three, every answer citing
  `tzip://ca:…` URIs.

## Follow-ups

- `tzip ingest` orchestrator (#184): wrap `create → chunk → embed →
  graphrag` into one command so an operator doesn't have to script
  the four steps.
- Remote graphrag ingest (#254-adjacent): run the paid pass locally
  but PUT the resulting sidecars into an `s3://` or `http(s)://`
  archive.
