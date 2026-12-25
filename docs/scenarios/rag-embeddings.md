# Embeddings on tzip archives (RAG increment 2)

**Audience.** You have a tzip archive — papers, notes, code, PDFs — and
you want vectors for retrieval, keeping the provenance link back to
exact bytes intact.

Increment 1 (#257) shipped the chunking foundation (`tzip chunk` + the
`tzip://` URI). This scenario walks through increment 2: producing
embeddings and writing them to a parquet sidecar that carries the
citation URI on every row.

## Prerequisites

- tzip built with the `rag` feature (on by default).
- An archive to embed. Anything works — this walk-through uses a tiny
  mix of text and PDF.

## Build a sample archive

```
mkdir -p corpus
cat > corpus/notes.md <<'EOF'
# Project notes
Retrieval-augmented generation groups documents by embedding similarity.
tzip keeps the source bytes addressable from every retrieved chunk.
EOF
printf 'placeholder text for embedding tests\n' > corpus/sample.txt

tzip create corpus.zip ./corpus -m deflate -q
```

## Embed with the mock backend

The mock embedder is BLAKE3-seeded — deterministic, no network, no
model weights. Every CI run uses it; so does every offline dev loop.

```
tzip embed corpus.zip -o vectors.parquet
```

Output: a parquet file with one row per chunk, columns `chunk_id`,
`source_uri`, `vector` (384-dim f32), `model`. File-level metadata
carries `tzip.schema` / `tzip.version` / `tzip.archive_sha256` /
`tzip.produced_at` / `tzip.model` / `tzip.embedding_dim`.

Inspect the row count:

```
python3 -c "import pyarrow.parquet as p; t=p.read_table('vectors.parquet'); print(f'{t.num_rows} rows, dim={len(t.column(\"vector\")[0])}')"
```

## Embed with an OpenAI-compatible API

Works against OpenAI, Together, DeepInfra, LM Studio, vLLM, Ollama's
`/v1/embeddings` compat endpoint — anything speaking the OpenAI shape.

```
export OPENAI_API_KEY=sk-...
tzip embed corpus.zip \
    -o vectors.parquet \
    --embedder api \
    --api-url https://api.openai.com/v1/embeddings \
    --api-model text-embedding-3-small \
    --api-key-env OPENAI_API_KEY \
    --batch-size 32
```

Never put the key directly on argv — pass the **env var name**, not
the value. tzip reads the variable itself.

## Embed with the local BGE backend (candle)

Zero external dependencies after the first run: candle BERT inference
against BAAI's BGE-small-en-v1.5 model weights. 384-dim L2-normalised
output matches the API-backend contract, so vectors from the two
backends are drop-in interchangeable for cosine retrieval.

Build with the `rag-local-embed` feature:

```
cargo install --features rag,rag-local-embed tzip
```

First invocation downloads the tokenizer, config, and model weights
(~130 MB) from huggingface.co into a user cache dir. Subsequent
invocations run entirely offline.

```
tzip embed corpus.zip \
    -o vectors.parquet \
    --embedder local \
    --batch-size 32
```

Cache dir precedence (first match wins):

1. `$TZIP_CACHE_DIR/models/` — explicit override.
2. `$XDG_CACHE_HOME/tzip/models/` — XDG users.
3. `$HOME/.cache/tzip/models/` — default on Unix.

Air-gapped install: pre-seed the cache dir on a networked machine
(`tzip embed tiny.zip --embedder local -o /tmp/_warmup.parquet`), then
copy `$HOME/.cache/tzip/models/` to the target host. No HTTP at
inference time.

## Store the sidecar inside the archive

`--with-manifest` injects the parquet as `.tzip/vectors.v1.parquet`
via `tzip u` so the archive is self-contained:

```
tzip embed corpus.zip --with-manifest
tzip cat corpus.zip .tzip/vectors.v1.parquet > extracted.parquet
file extracted.parquet          # → Apache Parquet
```

Everything downstream can now be bootstrapped from the single archive:
re-chunking, re-embedding, graph building, query-time retrieval.
Increment 4 (hybrid query) consumes this sidecar directly.

## Re-embed without re-chunking

If chunking is expensive (PDFs with full-text extraction) but you want
to swap embedders, run the two steps separately:

```
tzip chunk  corpus.zip -o chunks.jsonl
tzip embed  corpus.zip --chunks chunks.jsonl -o vectors.parquet
```

The chunk JSONL carries each chunk's `source` URI, so the resulting
parquet rows cite back to exactly the same bytes a second embed pass
or a later graph build would.

## Determinism

Same archive + same embedder + same chunker settings → byte-identical
parquet row data across runs. The one non-deterministic field — the
`produced_at` timestamp — lives in file-level metadata, not per-row,
so content hashing of the vector rows is stable.

This matters for increment 5 (incremental re-indexing): a later
`tzip embed` run can diff per-chunk by `chunk_id` and only re-embed
what changed.

## Caveats

- `--with-manifest` is local-archive only in this increment. For
  `http(s)://` or `s3://` archives, write the parquet with `-o PATH`
  and upload it as a separate object.
- The mock embedder is a BLAKE3-seeded LCG, not a real model — great
  for determinism and offline tests, meaningless for actual semantic
  retrieval.
- Local inference via candle lands with the `rag-local-embed`
  feature (see "Embed with the local BGE backend" above). Build size
  grows ~30 crates; keep the flag off if you only need mock + API.
- LanceDB mirror (`rag-lancedb` feature, #259) is opt-in: build with
  `--features rag,rag-lancedb` and pass `--store lancedb` to
  additionally mirror the embeddings into an `<archive-stem>.lance/`
  directory next to the archive. The canonical
  `.tzip/vectors.v1.parquet` ships regardless and remains the source
  of truth; LanceDB is a query-time ANN convenience. Rerunning
  overwrites the table instead of stacking stale rows. See
  [rag-lancedb-mirror.md](rag-lancedb-mirror.md) for a dedicated
  walk-through.

## Features at work

- `tzip-rag::embed::MockEmbedder` — BLAKE3 → LCG → L2-normalised f32
  vectors.
- `tzip-rag::embed::ApiEmbedder` — ureq + rustls, OpenAI-shape POST.
- `tzip-rag::embed::LocalEmbedder` (feature `local-embed`) — candle
  BERT + hf-hub cache + tokenizers; CLS pooling + L2 normalise.
- `tzip-rag::store::write_vectors_parquet` — arrow FixedSizeList
  column + SNAPPY compression + file-level key_value_metadata.
- `tzip-rag::store::write_vectors_lancedb` (feature `lancedb`) —
  same columns + schema metadata written as a Lance dataset via
  `lancedb::connect(path).create_table("vectors", batch).mode(Overwrite)`.
- `tzip-core::embed_cmd` — the CLI shim over the three embedders and
  the parquet writer. Reuses `tzip chunk`'s inline chunker machinery.
- Links: design doc at `docs/design/tzip-rag-foundation.md`, scenario
  for increment 1 at `docs/scenarios/rag-foundation.md`, PRs #256 (design)
  and #257 (increment 1).
