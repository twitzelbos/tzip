# LanceDB mirror alongside the parquet sidecar (RAG increment 2 opt-in)

**Audience.** You already have `tzip embed` producing the canonical
`.tzip/vectors.v1.parquet` sidecar and want faster approximate-nearest-
neighbor queries at retrieval time without rebuilding your index
layer. This scenario walks through the opt-in LanceDB mirror
(`--features rag-lancedb` + `--store lancedb`) that ships in #259.

The parquet sidecar remains the source of truth for provenance — the
LanceDB directory is a query-time read optimization, not a
replacement.

## Prerequisites

- tzip built with both `rag` and `rag-lancedb`:

  ```
  cargo install --features rag,rag-lancedb tzip
  ```

  The `rag-lancedb` flag pulls in Lance + LanceDB + Tokio +
  DataFusion. Expect ~40 extra transitive crates and a longer first
  build; subsequent incremental builds are ordinary.

- An archive to embed (see `rag-embeddings.md` for building one from
  scratch). This walk-through reuses `corpus.zip` from that scenario.

## Produce the mirror

```
tzip embed corpus.zip \
    -o corpus.vectors.parquet \
    --store lancedb
```

`--store lancedb` instructs `tzip embed` to write the canonical
parquet exactly as it always has AND to additionally materialize the
same rows into a Lance dataset.

Afterwards you'll see:

```
corpus.zip
corpus.vectors.parquet      # canonical sidecar, as always
corpus.lance/               # LanceDB database directory
└── vectors.lance/          # single table named "vectors"
    ├── _versions/
    ├── _transactions/
    └── data/
```

The directory name is derived as `<archive-stem>.lance/` — `corpus`
here. Remote archives (`s3://…`, `http(s)://…`) land the mirror in the
current working directory using the URL's trailing path segment.

## What the two stores share

The Lance table carries the same four columns as the parquet sidecar,
in the same order:

| column       | type                             |
|--------------|----------------------------------|
| `chunk_id`   | Utf8 (SHA-256 hex of chunk text) |
| `source_uri` | Utf8 (`tzip://…`)                |
| `vector`     | FixedSizeList<Float32, 384>      |
| `model`      | Utf8                             |

The `tzip.schema`, `tzip.version`, `tzip.archive_sha256`,
`tzip.embedding_dim`, `tzip.produced_at`, and `tzip.model` keys land
on the Arrow Schema's metadata map — the Lance manifest records them,
so a Lance reader sees the same provenance keys a parquet reader
would.

Queries against either store return the same `tzip://` citation URI
that `tzip resolve` already understands.

## Query the mirror

LanceDB speaks SQL via DataFusion and vector-nearest via its own API.
A tiny Python session (any `lancedb` ≥ 0.42 client works — the format
is forward-compat):

```python
import lancedb
db = lancedb.connect("corpus.lance")
tbl = db.open_table("vectors")

# ANN over the embedding column (replace with a real query vector).
hits = (
    tbl.search([0.0] * 384)
       .limit(5)
       .select(["chunk_id", "source_uri"])
       .to_list()
)
for h in hits:
    print(h["source_uri"], h["_distance"])
```

Pair the returned `source_uri` with `tzip resolve` to recover exact
bytes — the mirror doesn't change the citation story at all.

## Repeat runs

Rerunning `tzip embed … --store lancedb` on the same archive overwrites
the `vectors` table (`CreateTableMode::Overwrite`). Stale rows do not
accumulate, and the manifest version resets. The parquet sidecar is
rewritten in place as usual.

Combined with `--incremental`, repeat invocations with the same model
reuse unchanged embeddings from the prior parquet, encode only new
chunks, and mirror the full post-merge set into LanceDB.

## Caveats

- LanceDB targets a local directory. For remote archives the
  canonical parquet still lives in `-o PATH` or inside the archive
  via `--with-manifest`; the LanceDB mirror lands locally in CWD and
  must be uploaded or opened separately if you want it on S3/GCS.
- The `vectors` table name is fixed; downstream readers should hard-
  code it (exported as `tzip_rag::LANCEDB_TABLE_NAME`).
- `--with-manifest` and `--store lancedb` compose: the parquet goes
  inside the archive, the Lance dir still lands on disk next to it.
- LanceDB + Lance pin arrow 59 while the parquet writer pins arrow 60.
  Both coexist in the dependency tree; the lancedb writer uses
  `lancedb::arrow::*` re-exports to stay type-compatible. This is
  invisible to users but worth knowing if you grep arrow versions.

## Features at work

- `tzip-rag::store::write_vectors_lancedb` (feature `lancedb`) —
  Arrow `RecordBatch` → `lancedb::connect(path).create_table("vectors",
  batch).mode(Overwrite).execute()` driven from a one-shot
  current-thread Tokio runtime.
- `tzip-core::embed_cmd::write_lancedb_mirror` (feature
  `rag-lancedb`) — derives the `<stem>.lance/` path, threads
  embeddings + provenance meta into the writer, prints the path on
  success (unless `--quiet`).
- Links: issue #259, design doc at
  `docs/design/tzip-rag-foundation.md`, companion scenario at
  `docs/scenarios/rag-embeddings.md` for the parquet-only path.
