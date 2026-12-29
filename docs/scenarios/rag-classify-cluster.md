# Thematic classification + clustering over tzip archives

**Audience.** You have a tzip archive — a corpus of PDFs, notes, or
code — already embedded with `tzip embed`, and you want to answer
either:

* *"Which of these known themes does each paper cover?"* — use
  **`tzip classify`** with a user-supplied label taxonomy.
* *"What themes exist in this corpus at all?"* — use
  **`tzip cluster`** to k-means on the vectors, with optional LLM
  auto-titling of each cluster.

Both ship behind the default `rag` feature; no extra build flags.
They read the archive's `.tzip/vectors.v1.parquet` (produced by
`tzip embed`) and write their own sidecars under `.tzip/`. #294.

## Prerequisites

- An archive that's already been embedded:

  ```
  tzip create corpus.zip ./papers -m store -q
  tzip chunk corpus.zip --with-manifest -q
  tzip embed corpus.zip --with-manifest -q      # or --embedder api
  ```

- For `--label-via llm` only: an OpenAI-compatible endpoint.

## `tzip classify` — zero-shot labeling against a taxonomy

### Define your taxonomy

```yaml
# themes.yml
labels:
  - name: reinforcement-learning
    description: policy gradient, Q-learning, reward shaping, RLHF, actor-critic
  - name: diffusion-models
    description: score matching, DDPM, denoising, flow matching, consistency models
  - name: protein-structure
    description: alphafold, folding, binding sites, structural biology
  - name: compilers
    description: codegen, SSA, register allocation, LLVM, MLIR, loop nests
```

The `description` field is what gets embedded. Treat it like a
definition: one or two sentences that the cosine ranker can match
chunks against. Short labels get sparse matches; too-long ones dilute.

### Run it

```
tzip classify corpus.zip --labels themes.yml \
    --top-k 3 --min-score 0.3 \
    --with-manifest -q
```

Sidecars produced inside the archive:

```
.tzip/classify.v1.chunks.parquet    chunk_id, source_uri, labels[], scores[], model
.tzip/classify.v1.entries.parquet   entry, labels[], scores[], dominant_label, model
```

### Inspecting the output

```
tzip cat corpus.zip .tzip/classify.v1.entries.parquet > entries.parquet
duckdb -c "select entry, dominant_label from read_parquet('entries.parquet')"
```

`entries.v1.parquet` aggregates by averaging per-label cosine scores
across each entry's chunks. The `dominant_label` column is the single
best match per entry — convenient for `WHERE dominant_label = 'x'`
filters.

### How it works

For each label description, embed it with the same backend that built
the vectors sidecar (checked against the sidecar's `tzip.model` key).
For each chunk, dot-product the chunk's vector against every label's
vector (both L2-normalized, so cosine = dot product). Keep the top-k
labels per chunk with score ≥ `--min-score`.

No LLM call at inference time. On 1k chunks × 20 labels the whole
thing runs in seconds.

## `tzip cluster` — unsupervised discovery

### Run it

```
tzip cluster corpus.zip --k 10 --seed 42 \
    --with-manifest -q
```

Produces three sidecars:

```
.tzip/cluster.v1.chunks.parquet     chunk_id, source_uri, cluster_id, score
.tzip/cluster.v1.entries.parquet    entry, cluster_id, score
.tzip/cluster.v1.clusters.parquet   cluster_id, size, centroid, title, summary
```

- `score` on a chunk row = cosine similarity to its cluster's
  centroid (how well it fits).
- `score` on an entry row = fraction of the entry's chunks in the
  winning cluster (how uniformly themed the entry is).
- `centroid` is a FixedSizeList<Float32, 384> for re-ranking or
  nearest-cluster queries without a model call.

### Deterministic runs

K-means++ initialization + Lloyd iteration, both seeded by
`--seed`. Rerunning with the same seed on the same vectors sidecar
produces bit-identical output. Change `--seed` to explore different
clusterings.

### Add LLM auto-titles

Without auto-labeling, clusters are numeric — useful for filtering
but not readable. Enable `--label-via llm` to ship each cluster's
top-N chunks to an OpenAI-compatible endpoint and get back a
`title` + `summary`:

```
tzip cluster corpus.zip --k 10 --seed 42 \
    --label-via llm \
    --llm-url https://api.openai.com/v1 \
    --llm-model gpt-4o-mini \
    --llm-api-key-env OPENAI_API_KEY \
    --llm-top-n-per-cluster 5 \
    --with-manifest -q
```

Requires the archive to already have `.tzip/chunks.v1.jsonl` from
`tzip chunk --with-manifest` (that's where the exemplar texts come
from).

## PDFs: text extraction is mandatory

`tzip chunk` on PDFs needs to see the actual readable text of each
page, not the raw container bytes. Since v0.2.x (#296) the `rag`
feature auto-pulls `pdf-metadata`, which backs the chunker with a
lopdf-based per-page text extractor. If the extractor can't recover
any text from a PDF (image-only scans, encrypted content streams,
or malformed CIDs), `tzip chunk` skips that entry with a stderr
warning like:

```
tzip chunk: no extractable text in scans/figure-plate.pdf — skipped
tzip chunk: 7428 chunks across 312 entries (skipped 4 PDFs with no extractable text)
```

### Before/after evidence

A 30-PDF scientific-papers sample clustered at k=10 shows the gap
starkly. Pre-fix (chunking raw container bytes because `pdf-metadata`
was off): one cluster at 5 510 chunks (75% of the corpus) and every
paper dominated by it at 48–93%. Top chunks read as
`0000154035 00000 n …` or `/Rect[.. 232.5 .. ]/Subtype/Link`.

Post-fix (extracting text first): 10 well-balanced clusters each with
a coherent theme — IRB ethics, aging biomarkers, NMR phase cycling,
RF electronics, superconducting magnets, MR imaging techniques,
relaxation physics, radiomics, MR safety. Per-cluster top chunks are
readable prose from the papers.

The classifier + clusterer code paths are identical in both runs.
The quality gap was entirely upstream, in what `tzip chunk` was
feeding them.

### Builds you need

- Default `cargo build --release` ships with `rag` → gets PDF text
  extraction automatically.
- Custom builds using `--no-default-features` need to opt into
  `pdf-metadata` explicitly if the corpus has PDFs.

Cost reality: one LLM call per cluster, each with ~5 short-text
exemplars. 10 clusters × ~500 tokens each on gpt-4o-mini ≈ **$0.01**.

### Inspecting

```
tzip cat corpus.zip .tzip/cluster.v1.clusters.parquet > clusters.parquet
duckdb -c "select cluster_id, size, title, summary
           from read_parquet('clusters.parquet') order by size desc"
```

## Composition with `tzip ask` / `tzip resolve`

Both sidecars carry `source_uri` / `entry` columns that join back to
`.tzip/chunks.v1.jsonl` and to any `tzip://` citation. So you can
filter retrievals by theme or cluster entirely in DuckDB:

```sql
-- Only chunks tagged with the 'diffusion-models' label.
select c.chunk_id, c.source_uri
from read_parquet('.tzip/classify.v1.chunks.parquet') c
where array_contains(c.labels, 'diffusion-models');
```

A dedicated `tzip ask --filter-label` flag is a planned follow-up
(not in this PR).

## Caveats

- Both commands require an existing `.tzip/vectors.v1.parquet`; run
  `tzip embed --with-manifest` first.
- Label-embedder-vs-sidecar-model is enforced by default
  (`--skip-embedder-check` to override) — mismatched embedders
  produce meaningless cosine scores.
- K-means on cosine with a seeded init is deterministic but not
  guaranteed to find the "best" clustering. For tricky corpora, try
  multiple seeds and compare per-cluster sizes; aim for roughly
  balanced cluster sizes.
- Entry-level aggregation assumes chunks carry a `#entry=…` fragment
  in their `tzip://` URI (every `tzip chunk`-produced URI does).
- The LLM labeler asks for strict JSON (`{"title", "summary"}`) via
  `response_format: {type: "json_object"}` — works with OpenAI,
  Anthropic (via their OpenAI-compatible shim), together.ai, and
  most self-hosted llama.cpp OpenAI endpoints. If your model returns
  unparseable content, the cluster's title stays null and the run
  continues (per-cluster failures don't abort).

## Features at work

- `tzip-rag::classify::Classifier` — cosine ranker + per-entry
  aggregator.
- `tzip-rag::cluster::kmeans` — deterministic k-means++ + Lloyd,
  with empty-cluster re-seeding from the worst-fit point.
- `tzip-rag::store::{classify, cluster}` — parquet writers for the
  five sidecars with file-level `tzip.*` metadata.
- `tzip-core::llm_labeler::LlmLabeler` — ureq+rustls POST to
  `/chat/completions` with JSON-object response format.
- Links: issue #294, scenarios
  [rag-foundation.md](rag-foundation.md),
  [rag-embeddings.md](rag-embeddings.md).
