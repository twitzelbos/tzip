# HTTP suffix-range: `tzip ls` of a 2 TB archive in one request

A data scientist occasionally interrogates datasets hosted behind
CloudFront + S3 by colleagues, with no AWS credentials of her own:

- Archives in the 100 GB – 2 TB range, served over plain HTTPS
- Her common commands are body-free: `tzip ls`, `tzip find`, `tzip
  diff`, `tzip hash` (with `--write-sha256` baked in)
- CloudFront bills per request as well as per GB — and the reader
  used to need several small HEAD / Range opens to find the ZIP
  CDR trailer

Before the suffix-range probe (#206, commit 9b88c94), opening a
remote archive could take **4–6 small HTTP requests**: one HEAD for
size, one Range GET for the end-of-central-directory signature
hunt, one for the ZIP64 locator, one for the CDR itself, sometimes
another for the trailer. For archives whose CDR fits in the last
64 KiB that's wasteful.

## Without suffix-range probing

Traffic for a single `tzip ls https://host/path/dataset.zip`:

| Request | Range | Reason |
|---|---|---|
| HEAD | — | Learn total size |
| GET | bytes=-1024 | EOCD signature hunt |
| GET | bytes=-65536 | ZIP64 locator + CDR tail |
| GET | bytes=\<cdr-start\>-\<cdr-end\> | Full CDR fetch |

At CloudFront `HTTPS requests from North America: $0.0120 per 10,000`,
each such op is ~$0.000005. Trivial per command — **not** trivial when
an interactive CI job fires 2,000 `tzip find` calls across a
fleet of archives during a nightly audit.

## With suffix-range probing

HttpSource now issues a **single suffix Range GET** (`Range:
bytes=-65536`) as its opening probe. If the CDR fits in the
returned 64 KiB, the reader proceeds without further opens:

| Request | Range | Reason |
|---|---|---|
| GET | bytes=-65536 | Suffix probe; supplies size (via Content-Range) + EOCD + ZIP64 locator + CDR tail in one response |

Larger archives whose CDR exceeds 64 KiB still need a follow-up for
the full CDR, but the four-round-trip pattern collapses to one in
the common case.

### Numbers

Same 2,000-call nightly audit:

| Reader | Requests per `tzip ls` | Requests per audit | CloudFront cost |
|---|---|---|---|
| Pre-#206 | ~4 | 8,000 | $0.0096 |
| Suffix-range probe | 1 (CDR ≤ 64 KiB) / 2 (larger CDR) | 2,000 – 4,000 | $0.0024 – $0.0048 |

Request count: **2×–4× reduction** on cold opens. Per-query
latency: one fewer round-trip (~30–120 ms depending on
origin-to-edge-to-client distance).

Scale out to the real case — a research lab with ~1,000 archive
URLs probed by every CI job across 40 devs — and the aggregate
request count drops from the "worth noticing on the CloudFront
graph" range to the "noise" range.

### When the probe falls back

The probe is defensive: if the origin doesn't honour `Range:
bytes=-N` (some CDNs, some webservers behind buggy proxies), it
falls back to the pre-#206 HEAD + explicit-range sequence. No
behavioural regression.

```sh
# Verbose mode surfaces which path was taken
tzip -v ls https://host/path/dataset.zip 2>&1 | head -5
# tzip: HttpSource: suffix-range probe succeeded (65536 bytes, archive size 198734221)
# ...
```

## When this matters most

- **Cold opens** (no warm reader cache) — the common case for
  one-shot CLI invocations across many archives.
- **Tiny archives** served over HTTPS where the per-request cost
  dominates the per-byte cost.
- **CDN-fronted** archives where request-count pricing is non-trivial.

For a warm reader doing many ops against one archive, the opening
savings are a rounding error — the body / CDR fetch dominates.

## Features at work

- `src/sources/http.rs` — suffix-range probe + fallback (#206,
  commit 9b88c94)
- Response-size derivation from `Content-Range: bytes X-Y/Z` — no
  extra HEAD when the probe succeeds
- Transparent to every caller: `tzip ls / find / diff / hash /
  grep / cat / x / jq` all benefit without a flag

## Caveats

- 64 KiB is a heuristic. Archives with CDRs larger than that still
  need a second request. The common case (ZIPs under ~10k entries)
  fits.
- The probe only helps `http(s)://` sources. `s3://` uses SigV4
  Range GETs directly and already issues a minimal sequence.
- Origin servers that don't support suffix Range (rare on modern
  CDNs) fall back to the pre-probe behaviour with one extra round
  trip, not a failure.

## Related

- [S3 huge archive, single entry out](s3-huge-archive-single-entry.md) — related request-cost analysis on the S3 side
- [tzipd fleet serving](tzipd-fleet-serving.md) — the serving-side counterpart
- Issue #206, commit 9b88c94
