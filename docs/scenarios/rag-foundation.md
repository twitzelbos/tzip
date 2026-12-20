# RAG foundation: chunk a corpus, resolve citations

This scenario walks through the shipped pieces of **increment 1** of the
[tzip-rag foundation design](../design/tzip-rag-foundation.md): the
`tzip://` URI scheme, the `tzip chunk` subcommand that emits one JSONL
line per retrievable chunk, and the `tzip resolve` subcommand that turns
a citation URI back into the exact bytes it names.

The point is **data-provenance for retrieval**. Every vector you embed,
every graph node you build, and every LLM citation in a downstream
answer should be a pointer to **exact, byte-addressable, signed source**
— not a copy, not a summary, not "something in the vector DB."

## The layered picture

```
                    ┌──────────────────────────┐
     LLM answer ──▶ │ tzip://ca:<sha>#entry=…  │ ─── tzip resolve ──▶ bytes
                    │                 &bytes=… │
                    └──────────────────────────┘
                                 ▲
                                 │ chunk.source field
                                 │
┌─────────────────┐   tzip chunk  ┌────────────────────────┐
│ archive.zip     │ ────────────▶ │ .tzip/chunks.v1.jsonl  │ ──▶ vector DB /
│ (signed, PQC    │               │   {id, source, text,   │     graph store
│  or plain)      │               │    bytes, line, meta}  │     (increments 2–3)
└─────────────────┘               └────────────────────────┘
```

What's new in increment 1: everything inside the diagram's boxes. The
vector-DB / graph-store arrow is increment 2+ (`tzip embed`, `tzip
graphrag ingest`); this scenario stops at the sidecar JSONL and the
resolver.

## One-command chunking

Build a tiny corpus and chunk it to stdout:

```bash
mkdir corpus && cd corpus
echo "Post-quantum cryptography is the design of public-key crypto that
resists attack by quantum computers. ML-KEM (FIPS 203) is the KEM
standardized by NIST; ML-DSA (FIPS 204) is the signature counterpart." \
  > pqc-primer.txt

tzip create corpus.zip pqc-primer.txt
tzip chunk corpus.zip --chunk-size 160 --chunk-overlap 16
```

The output is deterministic JSONL: line 1 is a run header (the only
place `produced_at` lives, so re-runs produce byte-identical chunk
records on unchanged archives); each subsequent line is one chunk:

```json
{
  "id":     "4ba9c37a…",
  "source": "tzip://ca:7f9d6c7b…#entry=pqc-primer.txt&bytes=0-159&line=1-2",
  "entry":  "pqc-primer.txt",
  "bytes":  [0, 159],
  "line":   [1, 2],
  "text":   "Post-quantum cryptography is …",
  "meta":   { "format": "text", "token_estimate": 40 }
}
```

The `source` URI is what lands in your vector-DB row or graph-node
attribute; downstream, that's the only thing you need to cite back to
source.

## Keep the chunks in the archive

For reproducibility it's often nicer to **bake the sidecar into the
archive itself** than to pipe the JSONL off to a sibling file:

```bash
tzip chunk corpus.zip --with-manifest   # writes .tzip/chunks.v1.jsonl
tzip ls corpus.zip | grep chunks        # .tzip/chunks.v1.jsonl   0  Deflate
tzip cat corpus.zip .tzip/chunks.v1.jsonl | head -2
```

This uses the same `update::run_update` path `tzip u` uses, so the
sidecar is atomic and plays nicely with `tzip verify` / `tzip sign`.

## Resolve a citation back to bytes

Given one of the URIs the chunker emitted, `tzip resolve` returns
exactly the bytes it names:

```bash
URI='tzip://ca:7f9d6c7b…#entry=pqc-primer.txt&bytes=0-80'
tzip resolve "$URI" --archive corpus.zip
# → Post-quantum cryptography is the design of public-key crypto that
#   resists atta
```

Three integrity checks fire by default (all off under `--no-verify`):

1. **Archive SHA match** — if the URI is `ca:<sha>` and the resolver is
   pointed at a local file, that file's SHA-256 must match. Protects
   against a renamed / substituted archive at the path you supplied.
2. **Signature-sentinel integrity** — if `.tzip/sig.v1` is present, its
   recorded `root_hash` must still match the CDR. This catches
   post-signing tampering regardless of who signed.
3. **`--signer <pub.pem>` match** — when you pass known verifying keys,
   at least one `.tzip/sig.v1` signature must verify under one of them.
   Same semantics as `tzip verify --signer`.

End-to-end with a signed archive:

```bash
tzip keygen --sign ml-dsa signer.pub.pem signer.priv.pem
tzip sign corpus.zip --identity signer.priv.pem
tzip chunk corpus.zip --with-manifest
tzip resolve "$URI" --archive corpus.zip --signer signer.pub.pem
# → <bytes>, exit 0
```

If somebody re-writes the archive after signing, the `--signer` check
fails loudly — the citation no longer resolves.

## What's next

- **Increment 2** — `tzip embed --store lancedb` reads the chunks JSONL
  and populates a vector sidecar; retrieval returns rows where `source`
  is the tzip URI.
- **Increment 3** — `tzip graphrag ingest` builds a GraphRAG-style
  knowledge graph with URIs on node/edge attributes.
- **Increment 4** — `tzip query "…"` does hybrid vector + graph
  retrieval and returns URIs; `tzip resolve` already handles the final
  fetch.

Those live downstream of this foundation and are tracked in the
[design doc](../design/tzip-rag-foundation.md).

## Reference

- [Design: tzip-rag foundation](../design/tzip-rag-foundation.md) — full
  URI grammar, provenance guarantees, open questions.
- Integration tests: `tzip-core/tests/cmd/rag/{chunk,resolve}.rs` cover
  the roundtrip (chunk → URI → resolve → same bytes) as the acceptance
  criterion for the foundation.
