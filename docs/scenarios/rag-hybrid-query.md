# RAG — hybrid query over tzip archives (`tzip query`)

Query a tzip archive that carries both a vectors sidecar (increment 2)
and GraphRAG sidecars (increment 3); get ranked candidates with full
`tzip://` citations in one subcommand. Shipped in increment 4 of the
RAG roadmap.

`tzip query` returns RANKED CANDIDATES, not LLM-synthesised answers —
`tzip ask` is reserved for a future synthesise-with-LLM subcommand.
The pre-existing `tzip query` subcommand (SQL over the columnar
sidecar via DuckDB) was renamed `tzip sql` to free this verb for
retrieval.

## When to reach for this vs plain vector search

- **Just vectors (`--mode vector`)**: the archive has
  `.tzip/vectors.v1.parquet` only. `tzip query` scans cosine similarity
  in memory and returns top-k. Right when you have a corpus under ~1M
  chunks and your questions are local ("which chunks look like this
  query?").
- **Graph-boosted (`--mode hybrid`, default)**: the archive also carries
  GraphRAG sidecars. `tzip query` scores vectors, then boosts any hit
  whose chunk is also surfaced by the knowledge graph's ego-net around
  entities named in the query. Right for queries with proper nouns or
  multi-hop phrasing ("what did Alice write about memory safety?").
- **Graph only (`--mode graph`)**: no cosine scoring — return every
  chunk the knowledge graph's entity match + ego-net turns up. Right
  for exploration ("show me everything in the Alice ego-net"), not
  for tight relevance ranking.

## Prerequisites

The archive must carry at least `.tzip/vectors.v1.parquet` (from
`tzip embed --with-manifest`). GraphRAG sidecars are optional — absence
silently degrades hybrid to vector-only.

```sh
# Minimum: a signed, vector-indexed archive.
tzip create papers.zip papers/
tzip chunk papers.zip --with-manifest --quiet
tzip embed papers.zip --with-manifest --quiet

# Optional: add the knowledge graph (expensive — see rag-graphrag-ingest.md).
tzip graphrag ingest papers.zip \
  --llm-url https://api.openai.com/v1 \
  --llm-model gpt-4o-mini

# Optional: sign the archive so queries can verify integrity.
tzip sign papers.zip --identity my-ml-dsa.priv
```

## End-to-end: ask the archive

```sh
# Default: hybrid mode, top-10, text output with ANSI colors in a TTY.
tzip query papers.zip "what did Alice say about memory safety"
```

Output:

```
#1  [hybrid]  score=0.843
    tzip://ca:a7f3…c012#entry=papers/alice-2024.pdf&page=4&bytes=1024-2047
    chunk: a7f3…c012
    entities: Alice, Rust
    community reports:
      [r3] Rust safety discussion — Summary of Alice and peers on memory …

#2  [vector]  score=0.712
    tzip://ca:a7f3…c012#entry=papers/bob-reply.md&bytes=0-512
    chunk: b12e…9a1f

…
```

JSONL output (every result on its own line, machine-readable):

```sh
tzip query papers.zip "…" --format jsonl > hits.jsonl
jq -r '.source' hits.jsonl | head
```

Pipe to `tzip resolve` to pull the exact bytes a hit cites:

```sh
tzip query papers.zip "memory safety" --format jsonl --top-k 1 \
  | jq -r '.source' \
  | xargs -I{} tzip resolve "{}" --archive papers.zip
```

## Common knobs

- `--mode vector|graph|hybrid` — pick a retrieval strategy.
- `--top-k N` — results to return (default 10).
- `--min-score F` — cosine similarity floor on the vector side
  (default 0.0). Use `--min-score=-1` to disable; note the `=` form so
  clap doesn't parse the negative as a flag.
- `--graph-boost F` — score added to vector hits that also appear in
  the graph ego-net. Also the baseline score for pure-graph hits
  (default 0.3). Tune up if you want graph context to dominate.
- `--ego-depth N` — BFS depth for graph expansion (default 1 = only
  direct neighbors of the entities named in the query).
- `--format text|jsonl` — human (default) or machine-readable output.
- `--no-color` — strip ANSI escapes from text output (auto when stdout
  is piped).
- `--no-graph-context` — suppress entity/community lines in text
  output. The underlying ranker still runs; this only affects display.

## Embedder matching

`tzip query` reads `tzip.model` from the vectors sidecar's parquet file
metadata and refuses to run when the embedder it was asked to use
produces a different model string. Mismatched embedders silently
return garbage — there's no way to detect it from the vectors alone,
so refusal is the only safe default.

If you built the sidecar with `tzip embed --embedder mock`, query with
`--embedder mock` (the default). If you used the OpenAI-compatible API
backend, pass `--embedder api --api-url … --api-model <same-model-as-at-embed-time>`.
Pass `--skip-embedder-check` only when you know the two are compatible
but have different model strings (e.g. you re-exported the same OpenAI
model under a new alias).

## Signature verification

`tzip query` verifies `.tzip/sig.v1` before touching sidecar bytes, using
the same contract as `tzip resolve`:

- Sentinel missing: tolerated (nothing to verify) unless you passed
  `--signer`, in which case `tzip query` bails because the demand can't
  be met.
- Sentinel present: Merkle root MUST match the computed CDR root.
- `--signer PATH`: at least one `.tzip/sig.v1` signature MUST verify
  against one of the supplied ML-DSA-65 verifying keys.

Pass `--no-verify` to skip. Only use on trusted inputs.

## Determinism

Same archive + same arguments → byte-identical output across runs.
Vectors are read in on-disk row order; cosine-score ties break
lexically by chunk_id (then by source URI when chunk_id is empty for
pure-graph hits). No wall-clock timestamps leak into results.

This matters for diff-based CI: a change to the vectors sidecar
changes query output, but swapping laptops or reordering cores does
not.

## Scaling notes

The vector slab lives entirely in RAM: N chunks × 384 f32 × 4 bytes
= 1.5 KiB/chunk. 500k chunks ≈ 750 MiB — fits on laptops; 2M chunks
≈ 3 GiB — fits on a workstation. Above that, pull in
`--features rag-lancedb` (reserved, not yet wired) for an external
ANN store.

Graph expansion is BFS over an adjacency list with lexical-sort on
visited sets for determinism; depth-1 ego-nets are O(|seeds| ×
avg-degree). Depth 2 is usually fine; depth 3+ can balloon rapidly
depending on your graph's connectivity — benchmark first.

## Example: open-source release notes

A maintainer with a signed `releases.zip` containing a decade of
release notes and ADRs, embedded and graphrag-ingested:

```sh
# Who proposed the RwLock scrutinee rule and when?
tzip query releases.zip "RwLock scrutinee deadlock" --top-k 3

# Follow the citation to the exact paragraph:
tzip query releases.zip "RwLock scrutinee deadlock" \
  --format jsonl --top-k 1 \
  | jq -r '.source' \
  | xargs -I{} tzip resolve "{}" --archive releases.zip --signer my-key.pub
```

The result is auditable end-to-end: `tzip query` verified the Merkle
root before reading any sidecar, picked the top hit by vector +
graph score, and `tzip resolve` re-verified the signature and
pulled the exact byte range the citation points at.
