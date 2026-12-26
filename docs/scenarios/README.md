# tzip scenarios

Concrete user stories where tzip changes the cost / latency math vs the "just
put the files on the filesystem / S3" default. Each is grounded in features
that already exist in tzip — the commands at the bottom of each story work
today — and in published cloud pricing / disk-level numbers.

- [S3: 500,000 training images — ZIP vs loose objects](s3-training-dataset.md)
- [NAS: 2 million small files on an inode-starved share](nas-small-files.md)
- [Logs: grep across a year of daily archives without rehydrating](log-archive-grep.md)
- [CI/CD: build-artifact distribution for 50 engineers](ci-artifact-distribution.md)
- [Cold storage: Glacier Deep Archive economics for small-file corpora](glacier-deep-archive.md)
- [S3: pulling one 1 KB entry out of a 100 GB archive](s3-huge-archive-single-entry.md) (transfer-cost analysis)
- [The archive IS the database: six Elastic-replacement scenarios](elastic-replacement.md) (Phases 1–7 + 5b)
- [Writable mounts: editing an archive over a long session](writable-mount-crash-safe.md) (Phase-3 crash safety)
- [Resuming an interrupted `tzip u s3://` over a flaky network](s3-resume-flaky-upload.md) (`--resume-upload-id` + `--verify-resume`)
- [Editing an S3-hosted archive like a local filesystem](s3-writable-mount.md) (`tzip mount s3:// --write`)
- [Tailscale cookbook: `tzip serve` behind `tailscale serve` / `drive` / `funnel`](tailscale.md) — reference cookbook
- [Field researcher syncing a 50 GB archive between laptop and lab](tailscale-field-lab-sync.md) (Pattern 1 RW)
- [Sharing an S3 dataset with analysts who shouldn't see AWS keys](tailscale-s3-analyst-reshare.md) (Pattern 2)
- [OSS maintainer distributing release artifacts at zero egress cost](tailscale-funnel-oss-release.md) (Pattern 3)
- [Two orgs collaborating on a shared archive for a day](tailscale-tailcat-adhoc.md) (Pattern 4, tailcat)
- [Archiving Claude Code session logs before pruning](claude-sessions-archival.md) — scripts + systemd/launchd units
- [PDF corpus: 50,000 research papers in one command](pdf-corpus-ingest.md) — `tzip ingest` (#184) + metadata + full-text + preflate + dedup
- [PDF grep across a decade of filings](pdf-grep-page-pruning.md) — per-page `.tzip/pdf-pages.v1` prunes bodies (#182)
- [PDF preflate recompression](pdf-preflate-recompress.md) — reserved method 65533 shrinks already-FlateDecode-ed PDFs (#181)
- [Content-addressed dedup for daily snapshots](content-addressed-dedup.md) — `--content-addressed` across kept + new (#183)
- [tzipd: `tzip serve` as a managed daemon](tzipd-fleet-serving.md) — config file + PID file + `GET /healthz` (#190)
- [HTTP suffix-range probe for tiny reads](http-suffix-range-tiny-reads.md) — one GET collapses the cold-open sequence (#206)
- [Post-quantum release signing](pqc-release-signing.md) — ML-DSA-65 multi-signer `.tzip/sig.v1` sentinel (#234, #235)
- [RAG foundation: chunk a corpus, resolve citations](rag-foundation.md) — `tzip chunk` + `tzip resolve` + `tzip://` URI (#256, increment 1)
- [RAG embeddings: parquet vector sidecar with provenance](rag-embeddings.md) — `tzip embed` (mock / OpenAI-compatible), `.tzip/vectors.v1.parquet` sidecar (increment 2)
- [RAG LanceDB mirror alongside the parquet sidecar](rag-lancedb-mirror.md) — opt-in `--features rag-lancedb` + `--store lancedb` writes `<archive>.lance/` for faster ANN queries (#259)
- [RAG GraphRAG ingest: knowledge-graph sidecars with tzip:// provenance](rag-graphrag-ingest.md) — `tzip graphrag ingest` bolt-on over Microsoft's Python GraphRAG (increment 3)
- [RAG GraphRAG over a book, end to end](rag-graphrag-book.md) — walk the full pipeline against Alice in Wonderland: 375 chunks, concrete LLM cost (~$0.26 on gpt-4o-mini), the six output tables, and `tzip ask` on top
- [RAG hybrid query: `tzip ask` over vectors + graphrag sidecars](rag-hybrid-query.md) — brute-force cosine, entity ego-net expansion, union-dedup + graph_boost; `.tzip/sig.v1` verified before reading sidecar bytes (increment 4)
- [RAG incremental re-indexing: re-chunk, re-embed, re-ingest only what changed](rag-incremental-reindex.md) — `--incremental` on chunk/embed/graphrag; idempotent CI re-runs cost zero LLM credits (increment 5)
- [RAG classify + cluster: themes & topics over the vectors sidecar](rag-classify-cluster.md) — `tzip classify` (zero-shot against a YAML taxonomy) + `tzip cluster` (k-means, optional LLM auto-titles) (#294)
- [Post-quantum recipient encryption](pqc-recipient-encryption.md) — hybrid-KEM wrap + writable mount with per-entry preservation + system keyring (#238, #242, #240, #243)

Each story covers:
- What the pain looks like without tzip (specific syscalls / API calls /
  dollar amounts).
- The tzip feature(s) that remove it.
- Order-of-magnitude savings backed by real numbers or published pricing.
- The exact `tzip` command lines that implement the solution.

Not a sales pitch; the numbers are specific so you can sanity-check against
your own workload.
