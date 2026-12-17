# Native HTTP/2 conformance matrix for the 27 skipped HTTP/1.1 wire cases at `3e29cc7`

This bundle maps every one of the **27 stock HTTP/1.1 wire cases** skipped by
[`docs/evidence/h2-conformance/`](../h2-conformance/README.md) to either a
**direct native HTTP/2 equivalent** or an explicit **Not Applicable (HTTP/1.1
wire only)** classification with separately counted native HTTP/2 application
invariant checks.

All tests run against unmodified pinned `ssync-server` source
(`3e29cc7a9108e350cc5dbaf12f37f6a8b5474d6d`, zero changes to `crates/`) using
standard Node.js `node:http2` client APIs over disposable IPv4 loopback
(`127.0.0.1:0`) — no raw malformed-frame injection, no offensive probing, and
no production traffic.

## Exact assertion counts (non-equivalent cases not counted as passes)

| Mode | Topology | Stock skipped mapped | Direct H2 equivalent (`[stock-equiv]`) | Explicitly N/A (`[h1-wire-only]`) | Separate native H2 invariants (`[mapped-h2]`) | Session errors / GOAWAYs | Exit |
|---|---|---:|---:|---:|---:|---:|---:|
| `h2c` ([`h2c.txt`](h2c.txt)) | `node:http2` -> `ssync-server` (cleartext HTTP/2 prior knowledge, no TLS/ALPN) | **27** | **21 pass / 0 fail** | **6 N/A** (not counted as passes) | **10 pass / 0 fail** | 0 / 0 | 0 |
| `tls-h2` ([`tls_h2.txt`](tls_h2.txt), [`protocols.txt`](protocols.txt)) | `node:http2` (TLS 1.3 ALPN `h2`, fixture CA + IP SAN verified) -> `proxy.mjs` (`allowHTTP1: false`) -> `ssync-server` (`h2c`) | **27** | **21 pass / 0 fail** | **6 N/A** (not counted as passes) | **10 pass / 0 fail** | 0 / 0 | 0 |

Combined with the prior [`h2-conformance`](../h2-conformance/README.md) run
(218 passed, 0 failed, 27 skipped out of 245 stock assertion names):
- **239 / 245** stock assertion names are directly exercised and passing over
  HTTP/2 (218 in `h2-conformance` + 21 direct native H2 equivalents here).
- **6 / 245** stock assertion names (`Transfer-Encoding: chunked` / `gzip`) are
  **N/A on HTTP/2 wire** per RFC 9113 §8.2.2 and are **never** counted as stock
  passes. Their underlying application invariants (streamed DATA without
  `content-length`, pre-body `411`, and client-API refusal of
  `transfer-encoding`) are verified by the **10** separately counted
  `[mapped-h2]` assertions above.

## Complete 27-case mapping matrix

### A. Direct native HTTP/2 equivalents (21 of 27 skipped stock cases)

| # | Stock HTTP/1.1 assertion name | Native HTTP/2 protocol / application invariant tested | `h2c` result | `tls-h2` result |
|---:|---|---|---|---|
| 1 | `vault.no_content_length_or_te.411` | `PUT /v1/vault` (`if-none-match: *`, no `content-length`, `END_STREAM` on HEADERS) -> `411 length_required`, valid JSON envelope, vault unchanged | PASS (`411`) | PASS (`411`) |
| 2 | `blob.no_content_length_or_te.411` | `PUT /v1/blobs/{id}` (no `content-length`, `END_STREAM` on HEADERS) -> `411 length_required`, blob absent | PASS (`411`) | PASS (`411`) |
| 3 | `missing.no_content_length_or_te.411` | `POST /v1/blobs/missing` (`content-type: application/json`, no `content-length`, `END_STREAM` on HEADERS) -> `411 length_required` | PASS (`411`) | PASS (`411`) |
| 4 | `log.no_content_length_or_te.411` | `POST /v1/log` (`x-ssync-record-id`, no `content-length`, `END_STREAM` on HEADERS) -> `411 length_required`, log head unchanged | PASS (`411`) | PASS (`411`) |
| 5 | `vault.content_coding.rejected_before_body` | `PUT /v1/vault` (`if-none-match: *`, `content-encoding: gzip`, `content-length: 1`, `endStream: false`, **no DATA written**) -> `400 bad_request` arrives before body | PASS (`400 pre-body`) | PASS (`400 pre-body`) |
| 6 | `blob.head.no_body` | `HEAD /v1/blobs/{id}` (193 B blob) -> `200`, `content-length: 193`, `etag`, `accept-ranges: bytes`, `data_chunks=0`, `END_STREAM` on response HEADERS, no trailers | PASS (`200`, `data_chunks=0`, `end_stream_on_headers=true`) | PASS (`200`, `data_chunks=0`, `end_stream_on_headers=true`) |
| 7 | `blob.head.error_no_body` | `HEAD /v1/blobs/{absent}` -> `404`, `data_chunks=0`, `END_STREAM` on response HEADERS, no trailers | PASS (`404`, `data_chunks=0`, `end_stream_on_headers=true`) | PASS (`404`, `data_chunks=0`, `end_stream_on_headers=true`) |
| 8 | `blob.missing.over_one_mib.413_before_body` | `POST /v1/blobs/missing` (`content-length: 1048577`, `endStream: false`, **no DATA written**) -> `413 too_large` arrives before body | PASS (`413 pre-body`) | PASS (`413 pre-body`) |
| 9 | `transport.large_body_early_401` | `PUT /v1/vault` (invalid bearer, `content-length: 1048576`) eagerly streaming DATA -> client receives complete `401 unauthorized` JSON envelope; session stays healthy | PASS (`401`, `written=1048576`) | PASS (`401`, `written=458752`) |
| 10 | `transport.large_body_early_404` | `PUT /v1/absent` (valid bearer, `content-length: 1048576`) eagerly streaming DATA -> client receives complete `404 not_found` JSON envelope; session stays healthy | PASS (`404`, `written=1048576`) | PASS (`404`, `written=131072`) |
| 11 | `transport.large_body_early_412` | `PUT /v1/vault` (valid bearer, `if-none-match: *` on initialized vault, `content-length: 1048576`) eagerly streaming DATA -> complete `412 precondition_failed`; vault bytes unchanged | PASS (`412`, `written=1048576`, `vault=unchanged`) | PASS (`412`, `written=327680`, `vault=unchanged`) |
| 12 | `blob.partial_upload.send_prefix` | `PUT /v1/blobs/{id}` declaring `content-length: 8192`, writing 4096 B prefix (which itself hashes to `{id}`) with stream held open; not acknowledged mid-body | PASS (`4096/8192`) | PASS (`4096/8192`) |
| 13 | `blob.in_progress.invisible_to_get` | Concurrent `GET /v1/blobs/{id}` on same H2 session while partial upload is open -> `404 not_found` | PASS (`404`) | PASS (`404`) |
| 14 | `blob.in_progress.invisible_to_head` | Concurrent `HEAD /v1/blobs/{id}` on same H2 session while partial upload is open -> `404`, `data_chunks=0` | PASS (`404`, `data_chunks=0`) | PASS (`404`, `data_chunks=0`) |
| 15 | `blob.in_progress.reported_missing` | Concurrent `POST /v1/blobs/missing` `[id]` on same H2 session while partial upload is open -> `200 {"missing":[id]}` | PASS (`missing=[id]`) | PASS (`missing=[id]`) |
| 16 | `blob.truncated_upload.not_acknowledged` | Abort open partial upload via `RST_STREAM(CANCEL)` (code 8) -> never acknowledged with 2xx (`status=none`) | PASS (`rst=CANCEL(8)`) | PASS (`rst=CANCEL(8)`) |
| 17 | `blob.truncated.invisible_to_get` | `GET /v1/blobs/{id}` after truncation -> `404 not_found` | PASS (`404`) | PASS (`404`) |
| 18 | `blob.truncated.invisible_to_head` | `HEAD /v1/blobs/{id}` after truncation -> `404`, `data_chunks=0` | PASS (`404`, `data_chunks=0`) | PASS (`404`, `data_chunks=0`) |
| 19 | `blob.truncated.reported_missing` | `POST /v1/blobs/missing` `[id]` after truncation -> `200 {"missing":[id]}` | PASS (`missing=[id]`) | PASS (`missing=[id]`) |
| 20 | `blob.truncated_upload.full_retry_new_201` | Full retry `PUT /v1/blobs/{id}` (`content-length: 4096`) -> `201 Created` (`content-length: 0`, empty body); `GET` returns exact 4096 B | PASS (`retry=201`, `get=exact`) | PASS (`retry=201`, `get=exact`) |
| 21 | `log.wait.wakes_on_append_with_new_seq` | Multiplexed on one H2 session: `GET /v1/log/wait?after=0&timeout_s=15` observed pending via `stats.waiting_polls`, then `POST /v1/log` (`201 seq=1`) wakes wait stream promptly (`<=5 s`) with `200 seq=1` | PASS (`elapsed_ms=5`) | PASS (`elapsed_ms=5`) |

### B. Not Applicable on HTTP/2 wire (6 of 27 skipped stock cases)

HTTP/2 has no transfer-coding layer. Per **RFC 9113 §8.2.2** (*Connection-Specific
Header Fields*), any HTTP/2 message carrying `transfer-encoding` is malformed,
and standard HTTP/2 client APIs (`node:http2`) refuse to emit it locally
(`ERR_HTTP2_INVALID_CONNECTION_HEADERS`) without transmitting frames. Injecting
raw malformed HPACK/HEADERS frames is outside standard client API functional
conformance. Therefore these 6 HTTP/1.1 wire cases are **not applicable** and
are **not counted as stock passes**:

| # | Stock HTTP/1.1 assertion name | Classification | Why N/A on HTTP/2 wire | Separately counted native H2 invariant(s) (`[mapped-h2]`) |
|---:|---|---|---|---|
| 22 | `blob.other_transfer_coding.411_or_bare_400_and_close` | **N/A (H1 wire only)** | RFC 9113 §8.2.2 forbids `transfer-encoding: gzip` | `h2.client.forbids_transfer_encoding_gzip` + `h2.blob.streamed_data_no_content_length.411` |
| 23 | `blob.put.chunked_without_content_length.411_length_required` | **N/A (H1 wire only)** | RFC 9113 §8.2.2 forbids `transfer-encoding: chunked` | `h2.client.forbids_transfer_encoding_chunked` + `h2.blob.streamed_data_no_content_length.411` |
| 24 | `blob.missing.chunked_without_length.411` | **N/A (H1 wire only)** | RFC 9113 §8.2.2 forbids `transfer-encoding: chunked` | `h2.missing.streamed_data_no_content_length.411` |
| 25 | `vault.transfer_coding.rejected_before_body` | **N/A (H1 wire only)** | RFC 9113 §8.2.2 forbids `transfer-encoding: chunked` | `h2.vault.no_content_length_open_stream.rejected_before_body` (`411` before any DATA) |
| 26 | `vault.chunked.411_length_required` | **N/A (H1 wire only)** | RFC 9113 §8.2.2 forbids `transfer-encoding: chunked` | `h2.vault.streamed_data_no_content_length.411` |
| 27 | `log.chunked.411_length_required` | **N/A (H1 wire only)** | RFC 9113 §8.2.2 forbids `transfer-encoding: chunked` | `h2.log.streamed_data_no_content_length.411` |

### C. Separately counted native HTTP/2 invariants (`[mapped-h2]`, 10 pass / 0 fail in both modes)

1. `h2.client.forbids_transfer_encoding_gzip`: standard `node:http2` throws `ERR_HTTP2_INVALID_CONNECTION_HEADERS`.
2. `h2.client.forbids_transfer_encoding_chunked`: standard `node:http2` throws `ERR_HTTP2_INVALID_CONNECTION_HEADERS`.
3. `h2.vault.no_content_length_open_stream.rejected_before_body`: `PUT /v1/vault` (`if-none-match: *`, no `content-length`, `endStream: false`, no DATA) -> `411 length_required` arrives before body.
4. `h2.vault.streamed_data_no_content_length.411`: `PUT /v1/vault` streaming DATA without `content-length` -> `411 length_required`.
5. `h2.blob.streamed_data_no_content_length.411`: `PUT /v1/blobs/{id}` streaming DATA without `content-length` -> `411 length_required`.
6. `h2.missing.streamed_data_no_content_length.411`: `POST /v1/blobs/missing` streaming JSON DATA without `content-length` -> `411 length_required`.
7. `h2.log.streamed_data_no_content_length.411`: `POST /v1/log` streaming DATA without `content-length` -> `411 length_required`.
8. `h2.framing.rejected_writes_leave_storage_unchanged`: after all framing rejections, `GET /v1/vault` is `404`, rejected blob is `404`, and `stats` (`blob_count`, `blob_bytes`, `log_head`, `log_bytes`, `vault_initialized`) are unchanged.
9. `h2.blob.truncated_short_end_stream.not_acknowledged`: `PUT /v1/blobs/{id}` declaring `content-length: 8192` and sending `END_STREAM` after 4096 B (prefix hashing to `{id}`) -> reset with `PROTOCOL_ERROR` (code 1, RFC 9113 §8.1.1), never acknowledged (`status=none`), `GET` returns `404`.
10. `h2.session.reusable_after_all_cases`: after all 4xx rejections, early replies, `RST_STREAM(CANCEL)`, and `PROTOCOL_ERROR(1)`, the single multiplexed HTTP/2 session remains open (`goaways=0`, `session_errors=0`) and serves `GET /v1/health` `200 ok`.

## Protocol & proxy reconciliation (`tls-h2`)

[`protocols.txt`](protocols.txt) records:
- Downstream: `HTTP/2 TLSv1.3 ALPN=h2` (ephemeral P-256 cert with `IP:127.0.0.1` SAN, `authorized=true`, `allowHTTP1: false`).
- Upstream: `HTTP/2 cleartext prior knowledge (h2c), no TLS/ALPN`.
- Stream totals: `downstream_streams=40 == upstream_streams=40` (`GET:14 + PUT:14 + POST:8 + HEAD:4 = 40`), `upstream_responses=38`, `upstream_resets=2` (the two intentionally truncated uploads: streams 37 and 55, `responded=false`), `session_errors=0`, `proxy exit=0`.

## Reproduce

From the worktree root (with cached locked Cargo dependencies, Node, and OpenSSL):

```bash
python3 docs/evidence/h2-matrix/run.py target/h2-matrix-rerun
```

The runner archives exact `3e29cc7a9108e350cc5dbaf12f37f6a8b5474d6d`, builds
unmodified `ssync-server`, binds ephemeral `127.0.0.1:0` sockets only, uses a
short private `/tmp` directory (`umask 077`) with a disposable bearer token
passed via file (never argv or logs) and a one-day loopback cert, and stops
only its own child PIDs. [`versions.txt`](versions.txt) pins platform,
toolchain, binary, and script SHA-256s. No keys, certificates, tokens, or
vault data are retained.

**Scope boundary**: this is a bounded loopback functional conformance suite
using standard client APIs. It does not test raw malformed HTTP/2 frames,
production reverse proxies, `429 -> GOAWAY` proxy behavior, LAN pressure,
client interop, power loss, or deployment readiness. See
[`SERVER_QUALIFICATION_3E29CC7.md`](../SERVER_QUALIFICATION_3E29CC7.md).
