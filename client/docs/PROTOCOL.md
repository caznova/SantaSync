# sSync wire protocol, version 1

This document is the only contract between `sSync-server` and `sSync-client`. The same file is committed in both
repositories and must stay byte-identical. The words MUST, SHOULD and MAY are used as in RFC 2119.

## 1. Model

- One server instance serves exactly one vault.
- The server stores three kinds of opaque data: **blobs** (encrypted chunks and thumbnails), one **vault header**
  (wrapped keys and parameters), and the **log** (an append-only sequence of encrypted index records).
- The server never holds a key, never decrypts and never interprets a payload. It only hashes bytes it receives.
- Version 1 has **no delete operation of any kind**. Nothing a client can send removes or overwrites stored data.
- A write is acknowledged (2xx) only after it is durable on disk.

## 2. Transport

- HTTP/1.1, base path `/v1`. Plain HTTP is intended for use inside a private network (Tailscale); TLS is
  provided by a reverse proxy when needed.
- Every endpoint except `GET /v1/health` requires `Authorization: Bearer <token>`. A token is an opaque string of
  at least 32 characters from `[A-Za-z0-9_-]`. The server compares tokens in constant time. Missing or wrong
  token: `401 unauthorized`.
- A server may issue named bearer credentials with an explicit role: `ro` (read only) or `rw` (read and write).
  A read-only credential that calls a write endpoint is `403 forbidden`, decided before any body is read or the
  target is examined. When an operator revokes a credential (a server-side reload), new requests are denied
  immediately and a request that is still running can be ended with `401 unauthorized`; the client then
  re-authenticates.
- Request and response bodies are `application/octet-stream` unless stated as JSON (`application/json`, UTF-8).
- A request body is sent as it is, with `Content-Length`. An upload with neither `Content-Length` nor
  `Transfer-Encoding`, and a request with `Transfer-Encoding: chunked`, is `411 length_required`. Any other
  transfer coding is `411 length_required` or the bare `400` described in section 3. A request that carries a
  `Content-Encoding` other than `identity` is `400 bad_request`. Nothing is stored in any of these cases.
- The server closes a connection on which it has waited 30 seconds for a request. A client does not send a
  request on a connection that has been idle for more than 15 seconds; it opens a new one. Idle time is
  wall time, including time the device spent asleep. The age is checked when the first byte of a request is written, not only when a
  connection is taken for reuse; a connection that became too old in between is closed and a new one opened
  before any request byte is sent.
  A client puts a connection back for reuse only when no byte after the end of the reply is waiting
  anywhere on it: in the socket and in every buffer of the TLS or other layers above it. Otherwise it
  closes it.
- Clients MAY send `X-SSync-Device: <1..64 chars of [A-Za-z0-9_.-]>`; the server stores it with log records for
  diagnostics only.

### Phase 3 transport (additive)

A server with `h2` enabled serves HTTP/1.1 and HTTP/2 on the same listener using
`hyper_util::server::conn::auto::Builder`: `h2` negotiated by TLS ALPN (at the TLS endpoint, which may be a
reverse proxy), and cleartext `h2c` by prior knowledge on private Tailscale/LAN only. HTTP/1.1 remains supported;
HTTP/1.1 Upgrade to `h2c` is not required. Client and server sockets enable `TCP_NODELAY`; HTTP/1.1 read/write
buffers are 256 KiB to 1 MiB. HTTP/2 receive flow-control windows are 4 MiB per stream and 16 MiB per connection.

Authentication, `ro`/`rw` authorization, length and encoding restrictions, and slowloris deadlines and limits
(including §3 mutation-body timeouts) apply under either transport. HTTP/2 DATA framing does not replace the
required `Content-Length`; the body MUST match that length and end cleanly. No chunked upload or non-identity
`Content-Encoding` is allowed. HTTP/2 protocol/framing errors use HTTP/2 stream or connection error handling
when an HTTP error response cannot be sent.

The 30-second server and 15-second client wall-clock connection idle limits still apply; on HTTP/2 a
connection with active streams is not idle, and idle age is checked before sending a new request. For
HTTP/1.1, including HTTPS, reuse still requires zero unread bytes after the complete response across the
socket and all TLS/other buffers. For HTTP/2, each reply must end cleanly at its stream's expected
message-body boundary with no extra DATA or trailers: for a bodyless `HEAD` response (where `Content-Length`
advertises the representation length rather than transferred payload, see §§3, 5, 11) and for any response
defined to have no body, the stream MUST carry zero body bytes; for all other responses, the received DATA
bytes MUST equal the declared `Content-Length` and end with `END_STREAM` and no trailers. Valid HTTP/2
connection-control frames or frames for another stream are not trailing response bytes; unconsumed or
unvalidated bytes are never treated as a valid reply or safe reuse.

## 3. Errors

Every non-2xx response has a JSON body, with one exception: on an HTTP/1.1 connection, a request that is not
valid HTTP/1.1, or whose framing the server does not support, may be answered `400` with no body, after which
the server closes the connection. (On an HTTP/2 connection, valid HTTP/2 requests are never rejected for not
being HTTP/1.1; HTTP/2 protocol or framing errors use HTTP/2 stream or connection error handling per §2.)

```json
{ "error": { "code": "hash_mismatch", "message": "human readable text" } }
```

| HTTP | code | meaning |
|---|---|---|
| 400 | `bad_request` | malformed id, header, query or JSON |
| 401 | `unauthorized` | missing or wrong token |
| 404 | `not_found` | blob, vault header or route does not exist |
| 409 | `record_id_conflict` | same record id was already stored with different bytes |
| 409 | `head_mismatch` | `X-SSync-Expect-Head` did not match; body also has `"head": <u64>` at top level |
| 411 | `length_required` | upload without `Content-Length` |
| 412 | `precondition_failed` | vault header `If-Match` / `If-None-Match` failed |
| 413 | `too_large` | body exceeds the limit for this endpoint |
| 416 | `range_not_satisfiable` | invalid `Range` |
| 422 | `hash_mismatch` | blob body does not hash to the id in the URL |
| 429 | `rate_limited` | request budget exhausted; carries `Retry-After`, and the server closes the connection once its denial budget is also exhausted |
| 429 | `upload_busy` | too many concurrent uploads for this credential or the server; carries `Retry-After: 1` |
| 408 | `request_timeout` | a mutation body was not fully received within the window; the server closes the connection |
| 500 | `internal` | server fault; the write was not acknowledged |
| 507 | `insufficient_storage` | disk full or vault quota (§14) exceeded; the write was not acknowledged |

The `429` and `408` denials exist only while the operator has enabled limits, but a client must handle them at
any time. They are always decided before anything is stored.

Rules for every endpoint:

- A body whose length is outside the range the endpoint allows is `413 too_large`. This includes an empty body
  where at least one byte is required. More than 10,000 ids in `blobs/missing` is also `413 too_large`.
- A query parameter above its stated maximum, or `limit=0`, is `400 bad_request`. The server never clamps silently.
- A query parameter the server does not know is ignored, so that later additions do not break older servers.
  (The `/v2/gc` routes of §10 and the `/v2/managed` routes of §11 are excepted: they have no query parameters
  and reject any.)
- A response to `HEAD` has no body, so its errors carry the status code only.
- Where this document gives a success reply no body, the server sends `Content-Length: 0`, and a client
  treats a body there as a protocol error, never as success: something between the two has changed the
  reply, and the upload may not have been stored.
- A client that sent a request and got no usable reply does not know whether the server acted. It never
  reports such a call as refused. For the vault header it reads the header back and compares the bytes.
  Usable means: a success reply as this document describes it (where it has no body, `Content-Length: 0`
  exactly; a reply without a length or with a transfer coding is not one), or an error reply with a valid
  envelope and one of the codes that say nothing was stored (`400`, `401`, `404`, `409`, `411`, `412`,
  `413`, `422`, `429`, `408`), or the bare `400` of section 3 on a connection the server then closes. A `5xx`, a `400`
  without a body on a connection that stays open, a reply that is not valid UTF-8 JSON from its first
  byte to its last where JSON is expected, and an `ETag` on a `PUT` reply that does not match the bytes
  sent are all not usable. This holds for every `PUT` reply, an error reply included. Replies never carry a
  content coding: a reply with a `Content-Encoding` other than `identity` is not usable, whatever its body
  decodes to. Replies never carry trailer fields either: a reply that announces them (`Trailer`) or carries
  them, and a reply with a transfer coding other than `chunked`, is not usable, whatever it holds. The coding
  that is judged is the one the body was read with: the client reads each reply's header once and both reads
  and classifies the reply from that one view. A `chunked` reply is complete only with its last chunk and
  the empty line that ends it with no trailer field; a close before that, or any trailer field, makes it not
  usable, an error reply included. Where JSON is expected, the reply has exactly one `Content-Type` field
  with exactly one value, `application/json` (parameters allowed); several fields, a list of values, or
  another type make it not usable. A `404`
  for a route the server does not serve (a wrong path prefix) is an error reply like any other `404`: it says
  nothing was stored. A client may treat a JSON reply longer than 1,048,576 bytes as not usable. A client waits a
  bounded time (at most a few seconds) after the bare `400` for the server to close the connection; when it
  does not see the close in that time, the reply is not usable. Bytes that arrive after a complete reply are
  not part of it, and the client does not use that connection again.
- A method that an existing path does not support is `404 not_found`.

## 4. Health and stats

`GET /v1/health` (no auth) → `200 {"status":"ok","protocol":1}`

`GET /v1/stats` → `200`

```json
{ "protocol": 1, "server_version": "0.1.0", "vault_initialized": true,
  "blob_count": 0, "blob_bytes": 0, "log_head": 0, "log_bytes": 0,
  "waiting_polls": 0 }
```

### Opt-in operations snapshot (`--ops-stats`)

When the operator starts the server with `--ops-stats`, the authenticated `GET /v1/stats` response keeps every
field above with the same meaning and adds exactly one top-level `ops` object, and `GET /v1/health` adds a
static `"live": true`. Both opt-in responses carry `Cache-Control: no-store`; without the flag the bodies are
exactly as above. The same status and authentication rules apply: a read-only credential reads the extended
stats like any other GET.

`ops` is a best-effort live snapshot, not a transaction across indexes; its counters are process-local and
reset on restart.

| field | meaning |
|---|---|
| `schema` | `1` |
| `active_uploads` | uploads currently in flight |
| `upload_limit` | concurrent uploads allowed per credential; `null` when limits are off |
| `rate_rejections_total` | requests refused by the request budget since process start |
| `upload_rejections_total` | uploads refused by the concurrency cap since process start |
| `audit_dropped_total` | audit events dropped while the sink could not keep up (always 0 when audit is off) |
| `disk_state` | `disabled`, `unknown`, `ok` or `low` |
| `disk_available_bytes` | cached sample of process-available bytes; `null` when disabled or unknown |
| `disk_warning_bytes` | configured threshold in bytes; `0` disables sampling |
| `disk_sample_age_s` | whole seconds since the cached sample; `null` when there is none |
| `scrub_enabled` | static capability flag; `false` until a later release adds the local control plane |

A low disk state, limit pressure, audit loss or a scrub finding never changes a health or stats status code:
health asserts HTTP service liveness only.

### Phase 3 capability discovery

On the Phase 3 v1 service, both `GET /v1/health` and `GET /v1/stats` add `"protocol_revision": 3` and a
`"capabilities"` array of strings. `"protocol": 1` remains unchanged. The array lists the enabled features
from `["gc", "checkpoint", "batch_blobs", "fetch_batch", "h2", "packfile", "blob_16m_framed", "replication", "quota", "devices", "multivault"]` (no duplicates;
order is not significant). An absent array or absent capability means the corresponding feature is not
advertised; clients ignore unrecognized entries. `gc` and `checkpoint` advertise feature availability, not
permission; §10 discovery and authorization remain authoritative. The managed-only health reply retains its
byte-exact §11 contract.

These two fields are independent of `--ops-stats`: in revision 3 the base replies include them even without
that flag. The flag still adds the same `ops` object to stats and `"live": true` to health, with the same
schema, meanings, and `Cache-Control: no-store` behavior. It does not change capability negotiation.

## 5. Blobs

A blob id is the **BLAKE3-256 hash of the exact blob bytes**, written as 64 lowercase hex characters. Any other
form of id is `400 bad_request`. A blob is 1 to 16,777,216 bytes (16 MiB). Blobs are immutable.

Phase 3: when the server advertises `blob_16m_framed`, `max_blob_bytes` for §5 is **16,781,312 bytes**
(16 MiB + 4 KiB). Otherwise `max_blob_bytes` is the legacy **16,777,216 bytes**. This limit is on the stored
blob, not the plaintext or the surrounding batch frame. The additional headroom lets 8 MiB and 16 MiB
plaintext chunks fit with their AEAD tag and format header. It does not change the limits in §§10–11.

### `PUT /v1/blobs/{id}`

- `Content-Length` is required (`411`), and must be within the size limit (`413`).
- The server hashes the body while receiving it. Hash differs from `{id}`: `422 hash_mismatch`, nothing is stored.
- `201 Created` when the blob was newly stored, `200 OK` when it already existed. Both are success and the
  request is idempotent. Concurrent uploads of the same id are safe. The reply has no body.
- A blob is never visible to `GET`/`HEAD`/`missing` before it is complete and durable.

### `GET /v1/blobs/{id}` and `HEAD /v1/blobs/{id}`

- `200` with the full body, `Content-Length`, `ETag: "<id>"`, `Accept-Ranges: bytes`.
- A single range `Range: bytes=a-b`, `bytes=a-` or `bytes=-n` returns `206` with `Content-Range`. Multiple ranges
  are not supported and return the full body with `200`. An unsatisfiable range is `416`.
- Unknown id: `404 not_found`.

### `POST /v1/blobs/missing`

Request JSON `{"ids": ["<id>", ...]}` with at most 10,000 ids and a body of at most 1,048,576 bytes; a longer body
is `413 too_large`, decided from `Content-Length` before the body is read. Response `200 {"missing": ["<id>", ...]}`: the
subset of the requested ids that the server does not have, in request order. Used to resume interrupted uploads.
An id that appears more than once in the request is answered the same way at every place (blobs are never
removed, and a blob stored during the request may make it present at most from some point on, never absent
again): a client treats a reply in which a repeated id is present at one place and missing at a later one as
unusable.

### `POST /v1/blobs/batch` (capability `batch_blobs`)

- Requires `Content-Type: application/vnd.ssync.blob-batch` and `Content-Length` (`411 length_required`
  if absent). The request body is at most **64 MiB**, including frame headers, and contains at most
  **1,024 frames**. Above either limit is `413 too_large`. An empty body or zero frames is `400 bad_request`,
  an explicit exception to §3's general empty-body rule.
- Frames are back-to-back, without padding: `[id: 32 bytes][len: u32_be][ciphertext: len bytes]`. The id is
  raw BLAKE3-256, not hex. `1 <= len <= max_blob_bytes` (16,781,312 with `blob_16m_framed`).
- The server streams the request and verifies every frame's length and BLAKE3-256 hash against its id before
  publishing **any** blob. A malformed frame (including an out-of-range length, partial frame or trailing
  bytes not forming a frame) is `400 bad_request`; a hash mismatch is `422 hash_mismatch`. In either case
  zero blobs from the batch are published. The entire batch can be retried safely.
- Duplicate ids, including repeats within a request, are idempotent. The server verifies existing blobs
  before counting them as `existing`; only the first occurrence of a newly durably stored id counts as
  `created`. Each input frame thus counts once in the response. No existing blob is overwritten.
- Group commit uses one `sync_dir` per touched loose-blob shard and, if packing is enabled and the batch
  has new micro-blobs (stored length `< 64 KiB`), one grouped append and `fdatasync` into the active packfile.
  No blob is visible to any read endpoint until complete and durable, and success waits for all writes to be
  durable. Atomic rejection is a validation guarantee, not a promise of rollback on I/O failure or a lost
  reply; retrying by content id reconciles already durable writes.
- Response `200`, `Content-Type: application/json`: `{"created": <u32>, "existing": <u32>, "bytes_stored": <u64>}`.
  `bytes_stored` sums the ciphertext lengths of newly stored blobs, excluding framing and existing blobs.
- This is a write endpoint: `ro` is `403 forbidden` before reading the body. The per-token rate limit and
  upload-concurrency guard apply (`429 rate_limited` / `429 upload_busy`); disk-low and disk-full refusals
  are `507 insufficient_storage`. Batch uploads participate in the existing audit logging policy.

### `POST /v1/blobs/fetch-batch` (capability `fetch_batch`)

- This is a read endpoint for either role. The request is `application/json`, strictly
  `{"ids": ["<64-hex>", ...]}` with lowercase blob ids, no unknown or repeated fields, at most **256 ids**,
  and a maximum JSON body of **64 KiB**. Above either limit is `413 too_large`; malformed JSON, shape or hex
  is `400 bad_request`. An empty (zero-byte) body with `Content-Length: 0` is `400 bad_request` (an explicit
  exception to §3's general empty-body rule), distinct from the valid `{"ids":[]}` request, which returns
  `200` with zero frames (`X-SSync-Batch-Returned: 0`). The request uses `Content-Length` as in §2.
- Response `200`, `Content-Type: application/vnd.ssync.blob-batch`, with `Content-Length` and
  `X-SSync-Batch-Returned: <n>` giving the number of frames, including missing entries. Frames are emitted
  in exact request prefix order, one per id occurrence; an empty list returns zero frames.
- Each frame is `[status: u8][id: 32 bytes][len: u32_be][ciphertext: len bytes]`, with raw id bytes.
  Status `0` means ok (`1 <= len <= max_blob_bytes`); status `1` means not found (`len = 0`, no payload).
- The total body, including all frame headers, is capped at **32 MiB**. A nonempty request always gets its
  first frame on success: even a maximum-size blob plus its header fits. The server stops before the first
  frame that would exceed the cap and sends `X-SSync-Batch-Truncated: true` if and only if it stopped for
  that reason. The client fetches the remaining suffix starting at request index `n`.
- Clients MUST verify BLAKE3-256 of every status `0` payload against its id before use and reject malformed
  frames or a reply that does not match the indicated prefix of the request.

## 6. Vault header

A single opaque value of 1 to 1,048,576 bytes. Its ETag is the BLAKE3-256 hex of its bytes, quoted.

- `GET /v1/vault` → `200` with the bytes and `ETag`, or `404 not_found` when no vault has been created.
- `PUT /v1/vault` MUST carry exactly one of:
  - `If-None-Match: *` creates the header. `201`. If one already exists: `412 precondition_failed`.
  - `If-Match: "<etag>"` replaces the header. `200`. If the current ETag differs: `412 precondition_failed`.
  - Neither header: `400 bad_request`.
- A successful `PUT` reply has no body.
- The server keeps every previous header version on disk. Replacing never destroys the old bytes.

## 7. Log

An append-only list of opaque records. Each record has a server-assigned sequence number `seq`. Sequence numbers
start at 1 and increase by exactly 1 with no gaps and no reuse. The **head** is the highest assigned `seq` (0 for
an empty log). A record is 1 to 8,388,608 bytes (8 MiB).

### `POST /v1/log`

- Required header `X-SSync-Record-Id`: 32 lowercase hex characters (a 128-bit value chosen at random by the client).
- If no record with this id exists, the server assigns `seq = head + 1`, stores it durably and returns
  `201 {"seq": <u64>}`.
- If a record with this id exists and its bytes are identical, the server returns `200 {"seq": <original seq>}`
  and stores nothing. This makes retries safe.
- If a record with this id exists and its bytes differ: `409 record_id_conflict`.
- Optional header `X-SSync-Expect-Head: <u64>`: the append happens only if the current head equals this value,
  otherwise `409 head_mismatch` with the current head. The idempotent-retry rule above is checked first.
- While no vault header exists (§6), an otherwise valid append is `404 not_found` and nothing is stored. A log
  therefore never exists without a header.
- Appends are linearizable: once a `POST` returned `seq = n`, every later read sees records `1..=n`.

### `GET /v1/log?after=<u64>&limit=<n>&max_bytes=<n>`

Returns records with `seq > after` in ascending order, with no gaps.

- `after` defaults to 0. `limit` defaults to 256 (maximum 4096). `max_bytes` defaults to 33,554,432 (maximum
  268,435,456) and bounds the sum of payload lengths; the first record is always returned even if larger.
- Response `200`, `Content-Type: application/vnd.ssync.log-frames`, header `X-SSync-Head-Seq: <u64>`.
- The body is zero or more frames, back to back, with no padding:

| field | size | encoding |
|---|---|---|
| `seq` | 8 bytes | unsigned, big-endian |
| `len` | 4 bytes | unsigned, big-endian; payload length |
| `record_id` | 16 bytes | the bytes of `X-SSync-Record-Id` |
| `payload` | `len` bytes | the record exactly as posted |

- An empty body means there is nothing after `after`. A client that received frames up to `seq = k` and
  `k < X-SSync-Head-Seq` asks again with `after = k`.

### `GET /v1/log/head`

`200 {"seq": <u64>}`.

### `GET /v1/log/wait?after=<u64>&timeout_s=<n>`

Long poll. Returns `200 {"seq": <head>}` as soon as `head > after`, or when `timeout_s` elapses (default 30,
maximum 60), whichever comes first. `after` is required. The client compares the returned `seq` with `after` to learn which happened.

## 8. Versioning

- `protocol` in `/v1/health` is `1` for this document. Incompatible changes get a new base path (`/v2`).
- Additive changes (new endpoints, new optional headers, new JSON fields) keep protocol 1. Clients MUST ignore
  unknown JSON fields and unknown response headers, however many there are as long as the whole header
  block fits the size limit the client applies to it. A field that this document defines for one reply only
  (`head` in the `409 head_mismatch` envelope) is an unknown field in every other reply: its name, its value
  and how often it appears never change how the client reads that reply.

## 9. What the server can observe

The number and sizes of blobs, the size and timing of log records, the device label, and when each request
happened. The server cannot read names, folder structure, file contents, or file-to-blob mappings from
ciphertext. It does see which ids are submitted together. Under Phase 3 batching (`FORMAT.md` §1), clients
MUST NOT place multiple chunks of one large file in `blobs/batch` or `blobs/fetch-batch` and SHOULD shuffle
micro-blobs from distinct files. For `blobs/missing` resume checks, multi-file resumes shuffle ids across
files; a single-file resume of more than 64 chunks MAY use `missing` (exposing a grouping equivalent to
timing correlation of one stream), while a single-file resume of 64 or fewer chunks uses individual `HEAD`
or `PUT`. Opt-in same-file delta overwrite leaves unchanged blob ids referenced across versions of that file,
enabling correlation; clients can disable it for full re-keying. There is no cross-file deduplication.

## 10. Opt-in storage extensions: checkpoint and GC plans

These endpoints exist only when the operator turns them on at startup: `--enable-checkpoint` (with
`--checkpoint-publishers-file`) and `--enable-gc` (with `--gc-operators-file`). They are off by default, and a
server asked for `--enable-gc-sweep` or `--managed-store` on a version 1 directory refuses to start: a v1 store
is permanently excluded from sweep, and a managed store is a separate new-from-empty format, never a flag on
this server. No endpoint in this section ever removes or overwrites stored v1 data; the GC plan surface of this
release is plan-only, and its sweep transition is always refused below.

Unless stated otherwise, every rule of sections 2, 3 and 8 applies. Two deliberate exceptions for these
endpoints only: their request bodies and query strings are parsed **strictly** — an unknown JSON field, an
unknown query parameter or a repeated one is `400 bad_request`, and a client MUST NOT send either — and the
general v1 rule that unknown query parameters are ignored (§3) does not apply here. Both copies of this
document freeze the same grammar; adding a field or parameter is a new protocol version of this section.

Discovery is `GET /v1/storage/features`. Unauthenticated: `401`. When both extensions are off: `404`. With the
checkpoint enabled every authenticated caller gets
`{"checkpoint": 1, "max_checkpoint_bytes": 16777216}`. The `"gc": "plan"` key is added only for a caller whose
bearer is in the GC operator file; a named `ro` or `rw` role never grants an operator or publisher role.

### Checkpoint publication (`GET`/`PUT /v1/checkpoint`)

- Disabled: `404` for every method and credential, decided before any role or publisher decision.
- `GET` returns the current checkpoint: `200`, `Content-Type: application/octet-stream`, and exactly this
  tuple of headers: `ETag: "<etag64>"`, `X-SSync-Checkpoint-Seq: <u64>`, `X-SSync-Vault-Etag: "<vault-etag64>"`,
  `X-SSync-Prefix: <hex64>`. Before the first checkpoint: `404`. A lease retired by a reload is `401`. The body
  is opaque ciphertext; the client MUST hash it and reject a reply whose hash is not the ETag.
- `PUT` publishes a new checkpoint slot. Authorization is by the publisher file: any other credential sees
  `404`, except a named read-only credential, which is `403` before the publisher decision (§2). The request
  MUST carry `Content-Type: application/octet-stream` (else `400`), a `Content-Length` of 1 to 16,777,216 bytes
  (`411` without it, `413` outside the range), and exactly this header set:
  - `X-SSync-Checkpoint-Seq`: the log head the catalog state was taken at; a decimal `>= 1` and `<=` the current
    head (`400` otherwise).
  - `X-SSync-Vault-Etag`: the quoted 64-hex ETag of the current vault header; a mismatch is `412`.
  - `X-SSync-Prefix`: 64 lowercase hex; it must equal the prefix chain the server recomputes over log frames
    `1..=seq` from the committed log; a mismatch is `412`.
  - Exactly one precondition: `If-None-Match: *` to create (`201`) or `If-Match: "<etag64>"` to replace
    (`200`). Both at once, neither, or any other form is `400`. A replace whose `seq` is lower than the current
    slot's is `412`; a replace against a moved slot is `412`.
  - A repeated request header is `400`. A declared `Content-Length` that does not match the received body is
    `400`; nothing is stored.
- A success reply has an empty body and the quoted `ETag` of the stored slot. Publication is ordered with log
  appends: a store that moved between the caller's checks and the commit answers `412`, never a silent rebase.
  A `PUT` whose staging would leave the vault's scratch below the same hard free-space floor that fences log
  appends is refused with `507 insufficient_storage` before any body byte is read; nothing is stored and the
  current slot is unchanged.

### GC plans (plan-only; `/v2/gc/plans`)

Every route requires the bearer to be in the GC operator file: unauthenticated is `401`, a named read-only
credential on a write route is `403`, any other non-operator is `404`, and a disabled GC is `404` before all of
them. Plan ids are 32 lowercase hex characters; anything else is the unknown-plan envelope. Control bodies are
`application/json` and at most 4096 bytes (`413` above); the JSON object grammar is exactly the fields named
below, with `400` for unknown fields, wrong types or missing fields.

- `POST /v2/gc/plans` — body exactly `{"request_id": <32 lower hex>, "head": <u64>, "vault_etag": <64 lower
  hex>, "coverage": "current-only" | "history-and-reservations"}`. `head` and `vault_etag` must match the
  committed conditions read under the publication lock: a moved head is `409 head_mismatch` with the current
  `"head"`, a moved header is `412`, a store that moved between the read and the decision is `409 stale`. A
  plan whose `request_id` was used with the same body replays `200` with the same plan; the same id with a
  different body is `409 request_conflict`. While a plan is open or sealed-unexpired, another create is
  `409 busy`. The created reply is `201 {"plan": <hex32>, "state": "collecting", "epoch": <u64>,
  "expires_at": <u64>}`.
- `PUT /v2/gc/plans/{plan}/marks/{page}` — `Content-Type: application/octet-stream`; `page` is an unsigned
  decimal starting at 0 (`400` otherwise). The body is 1 to 131072 bytes and a multiple of 32 (everything else
  is `413`); it is the concatenation of 32-byte blob ids, strictly increasing within the page and across
  pages. Pages are immutable: the identical retry answers `200`, any other bytes for a recorded page, or a gap,
  is `409 page_conflict`; marks after the seal are `409`. Success replies (`201` new page, `200` retry) have an
  empty body. A declared length that does not match the received body is `413`; nothing is recorded.
- `POST /v2/gc/plans/{plan}/seal` — body exactly `{"pages": <u64>, "ids": <u64>, "digest": <64 lower hex>}`,
  where `digest` is BLAKE3 over the recorded mark-page bytes in page order and `pages`/`ids` must equal the
  recorded totals: a mismatch is `409 incomplete`; a second, different declaration on a sealed plan is
  `409 seal_conflict`; the exact retry replays `200` with the identical representation and `ETag`. The seal
  builds the manifest against a canonical, strictly validated inventory snapshot; an unsafe or incomplete
  inventory is `500 inventory_unsafe` and a moved store during the scan is `409 stale`. The status reply is
  `200 {"plan", "state": "ready", "head", "epoch", "marked_ids", "candidate_ids", "candidate_bytes",
  "sweepable": false, "reason": "legacy_v1", "not_before", "expires_at", "manifest_digest"}` with the quoted
  `ETag` of this representation. `sweepable` is always `false` and the reason `"legacy_v1"` on a v1 store.
- `GET /v2/gc/plans/{plan}` — `200` with the same status object and `ETag`; `404 unknown_plan` when absent.
- `GET /v2/gc/plans/{plan}/candidates?after=<hex64>&limit=<n>` — the strict query grammar allows only `after`
  (64 lowercase hex) and `limit` (1 to 4096, default 256), each at most once; anything else is `400`. The
  reply is `200 {"items": [{"id": <hex64>, "bytes": <u64>}...], "next": null | "<hex64>"}`: one page of the
  durable manifest in ascending id order, `after` excluded. Candidates are inventory blobs the marks did not
  retain; they are a report, never a deletion list, and no client or operator action on this release removes
  them.
- `POST /v2/gc/plans/{plan}/sweep` — carries a quoted `If-Match` (`400` without or unquoted) and the body
  `{"manifest_digest": <64 lower hex>, "request_id": <32 lower hex>}`. On this release every sweep is refused
  with `409 sweep_disabled` before any other check; a committed sweep on a managed store (§11) replays its
  receipt on the identical retry, and a different `request_id` against a committed receipt is
  `409 sweep_conflict` there.

Plans expire by their advertised `expires_at` (`409 expired` afterwards) and are never restored from disk: a
restart invalidates every plan and prunes its sidecars, which live outside the blob namespace. Client-visible
typed error envelopes on these routes use exactly these codes: `unknown_plan` (404), `busy`, `request_conflict`,
`page_conflict`, `incomplete`, `seal_conflict`, `expired`, `stale`, `sweep_disabled`, `grace_pending`,
`unsafe_coverage`, `head_mismatch` (409, with the top-level `"head"` field), `precondition_failed` (412),
`insufficient_storage` (507), `inventory_unsafe` and `internal` (500). HEAD answers every GET route of this
section with the same status and headers and no body.

## 11. Managed sync vault: reservations, explicit abort, managed append/read, retained read, paginated replay, registered roots and sealed sweep (`/v2/managed`, opt-in managed store)

These endpoints exist only on a server started with `--enable-managed` whose data directory is a
managed-format store (created from a previously absent path by `ssync-server init-managed`). A server asked
for `--enable-gc-sweep` or `--managed-store` still refuses to start (§10), and a server serving a version 1
vault never answers these routes (they are the `404` of any unknown route). The managed server mounts no v1
route except `GET /v1/health` (§4, byte-exact): `/v1/stats`, blobs, the vault header, the log, the checkpoint
and the GC plans do not exist on it, and nothing in this section ever reads, writes, converts or removes a
version 1 directory. A managed store is a sync vault of its own: a producer reserves and stages immutable
content, then *appends* application frames to a durable, append-only history log whose entries are the
vault's permanent history roots; both the staged-working area and the committed history live in the same
vault. Retained content is permanent: no request of this section removes or replaces a retained entry; the
only bytes any request ever removes are the staging blocks of reservations the producer itself explicitly
aborted, after a durable 14-day grace, through the sealed sweep at the end of this section.

Unless stated otherwise, every rule of sections 2, 3 and 8 applies, including bearer authentication with the
shared denial budget. Every write route requires a credential that may write: a named read-only credential is
`403 forbidden`, decided before any body is read. Reads are open to every valid credential. Like §10, these
endpoints parse strictly: request bodies are exactly the JSON objects named below (`400` for an unknown
field, a wrong type or a missing field), `Content-Type` is required where stated, a repeated request header
is `400`, and there are no query parameters: any query string is `400 bad_request`. Control bodies are at
most 4,096 bytes (`413` above). `DELETE /v2/managed/pins/{label}` carries no body.

### 11.1 Reservations and the explicit producer abort

A reservation stages one immutable value: the client reserves a slot for `length` bytes that hash to
`target`, stages exactly those bytes, and either admits them into the permanently retained namespace or
aborts the work explicitly. A reservation id is 64 lowercase hex characters and is derived by the server
(the client never chooses one); sweep manifest ids are also server-derived. Sweep, append and restore
request ids are caller-chosen idempotence keys. Every reservation carries a checked `generation` that starts at 1 and
increases by exactly 1 with every accepted change: the client sends the generation it last saw on every
mutation, and a moved reservation is `409 generation_stale` — the client re-reads the reservation and
retries with the current generation. States are `reserved` → `staged` → `admitted` (terminal), and
`released` (terminal): `released` is entered only by the producer's own explicit `abort` below; an
unresolved reservation is never released by the server, no matter how old it is or how far its lease and
grace have elapsed. Each reservation also has a lease term and a grace term; the lease renews on `renew`
only, the deadlines run on the server's monotonic clock and a restart grants a fresh lease to every open
reservation. The wall-clock age of a reservation survives restarts; the abort grace of §11.4 reads only
the durable abort wall clock, never a lease.

- `GET /v2/managed/reservations/{id}` — `200` with the summary object, `404 unknown_reservation` when there
  is none. A malformed path id is `400 bad_request`. `HEAD` answers with the same status and no body. The
  summary object is exactly:

```json
{ "id": "<64 hex>", "seq": 1, "target": "<64 hex>", "length": 9, "generation": 1,
  "state": "reserved" | "staged" | "admitted" | "released",
  "lease": { "state": "active" | "grace", "remaining_s": 3599 } | { "state": "abandoned" },
  "lease_term_s": 3600, "grace_term_s": 1209600 }
```

- `POST /v2/managed/reservations` — body exactly `{"target": <64 lower hex>, "length": <u64>}`, with
  `length` in 1 to 16,777,216 (`413` outside). The reply is `201` with the summary object at generation 1.
  The same content id with the same length while a live or admitted reservation holds it replays `200` with
  that reservation's current summary — this is the lost-reply retry, like an existing blob (`201`/`200` in
  §5). Otherwise, a content id held with a different length, or present in the retained namespace, is
  `409 target_taken`. A full bounded ledger is `507 insufficient_storage`. A released reservation frees its
  content id: a fresh reservation of the same content gets a fresh identity and sequence and starts again
  at generation 1; nothing of the aborted attempt is reused.
- `PUT /v2/managed/reservations/{id}/stage` — `Content-Type: application/octet-stream`, `Content-Length`
  of 1 to 16,777,216 (`411` without it, `413` outside), and required header `X-SSync-Generation: <u64>`
  (`400` otherwise). The server accepts the body only when its exact length and BLAKE3 content id match the
  reservation: otherwise `409 length_mismatch` or `422 hash_mismatch`, nothing is stored and the reservation
  stays `reserved`. Success is `201` with the summary object (`staged`, generation + 1); the bytes are
  fsynced and read back under the private staging name before the reply. A replayed stage whose bytes hash
  to the reservation's content id answers `200` with the durable summary and stores nothing again. Staging
  is private: nothing is visible in the retained namespace before admit or append.
- `POST /v2/managed/reservations/{id}/renew` — body exactly `{"generation": <u64>}`. `200` with the summary
  object at generation + 1 and a fresh lease. A moved reservation is `409 generation_stale`; a terminal one
  (`admitted`, `released`) is `409 wrong_state`.
- `POST /v2/managed/reservations/{id}/admit` — body exactly `{"generation": <u64>}`. The staged bytes are
  verified again at admission time and published into the retained namespace with no-replace semantics; a
  retained name that does not verify to this content id is `409 retained_conflict` and is never overwritten.
  First admission: `201` with the admission object `{"id", "target", "length", "generation"}` (generation
  = post-admission). Once admitted, the outcome is a durable fact: a replay — including one with any
  generation — answers `200` with the identical object and changes nothing. A `2xx` is sent only after the
  publication and the record commit are durable; a crash in any window is resumed by replaying the same
  request. A reservation that is `reserved` or `released` is `409 wrong_state`.
- `POST /v2/managed/reservations/{id}/abort` — body exactly `{"generation": <u64>}`. The producer's
  explicit abandonment of staged work; the only path to `released`. `200` with the summary object
  (`released`, generation + 1, a durable abort wall clock recorded). The staged bytes are kept in place
  under their staging name: the abort frees the content id, not the storage — the staged block is removed
  later, and only by the sealed sweep of §11.4, after the durable abort grace. The checks run in this
  order:
  1. A `released` reservation answers `200` with its recorded summary at any generation and changes
     nothing: a lost abort reply replays safely.
  2. An `admitted` reservation is `409 wrong_state` at any generation: admitted content is permanent and
     cannot be aborted.
  3. An open reservation (`reserved`, `staged`) whose generation is not the one in the body is
     `409 generation_stale` and nothing changes; step 4 does not run for it.
  4. A `staged` reservation at the current generation whose content is already published in the retained
     namespace is not releasable. That is the state an interrupted `admit` or append (§11.2) leaves:
     the retained entry exists, the reservation record still says `staged`. The server finishes that
     admission instead of releasing: the retained entry must be a regular file that verifies to the
     reservation's length and content id; a staging name that is the same file is removed, an absent
     one is accepted; the record then becomes `admitted` at generation + 1, durably, and the answer is
     `409 wrong_state`. Nothing is released, no abort wall clock is recorded and the content id stays
     taken: the same target and length replays the admitted summary with `200`, while a different length
     is `409 target_taken`. A retained entry that is not a regular
     file or does not verify, a retained directory or shard name that is not a directory, or a staging
     name that is a different file than the retained entry is `409 retained_conflict`: nothing is removed
     or overwritten and the reservation stays `staged` at its generation. A storage error in this step
     is a `5xx`, nothing is released, and the abort may be repeated.
  5. Every other open reservation is released as described above.

  The `wrong_state` envelope does not carry the reservation's state. A client that receives it for an
  abort re-reads the reservation: `admitted` means the content is permanently retained, a repeated abort
  answers `409 wrong_state` again, and `admit` at any generation answers `200` with the admission object
  (if step 4 completed admission, its `generation` is the generation that abort carried, + 1).

  For an interrupted append with no committed entry, an explicit abort that releases the reservation
  or completes step 4 abandons the pending append on that reservation. In step 4 the content is retained,
  but no frame is committed; a retry of the uncommitted append against that reservation now gets
  `409 wrong_state`. A stale abort does not do this. If the append already committed, abort cannot
  undo it and an identical append still replays its entry (§11.2). To recover a lost append reply,
  look up the request id or retry the identical append; do not send abort as a recovery step.

### 11.2 The managed append log (history roots)

The vault log is the append-only history of committed appends: one checked entry file per committed append,
numbered from 1 with no gaps, never rewritten and never truncated (the log is bounded at 65,536 entries;
reaching the cap fails new appends closed with `507 log_full` and preserves every existing entry). One
append binds four durable facts into one entry: the producer's request id, the reservation it converts, the
admitted content id and the exact application frame (1 to 1,048,576 bytes). The entry is the single commit
point: a committed append makes the content a permanent history root — retained, readable and replayable
forever — and the reservation `admitted`. The frame content is application data: the server stores and
serves it byte-exactly and never interprets it.

- `POST /v2/managed/log` — required headers `X-SSync-Request: <64 lower hex>` (the producer's idempotence
  key), `X-SSync-Reservation: <64 lower hex>` and `X-SSync-Generation: <u64>` (`400` otherwise),
  `Content-Type: application/octet-stream`, `Content-Length` of 1 to 1,048,576 (`411` without a length,
  `413` outside the bound); the body is the exact frame. First execution: `201` with
  `{"created": true, "entry": <entry object>, "admission": <admission object>}`; the entry object is
  `{"seq", "request", "reservation", "target", "length", "generation", "frame_len", "unix_micros"}`
  (64-hex ids, `seq` the committed entry number) and the admission object is §11.1's admission at
  generation + 1. A `2xx` is sent only after the retained publication and the committed entry are durable.
  The identical replay — same request id, same reservation, byte-identical frame, any generation,
  including after a restart — answers `200` with `{"created": false, ...}` carrying the identical entry
  object and appends nothing. The same request id with different bytes or a different reservation is
  `409 request_conflict` and appends nothing. A reservation that is not `staged` is `409 wrong_state`; a
  moved reservation is `409 generation_stale`; an unknown reservation id is `404 unknown_reservation`. A
  committed request id is never freed or reused: it answers its recorded outcome for the life of the store.
- `GET /v2/managed/log/head` — `200` with `{"head": <u64>}`, the highest committed entry number (0 for an
  empty log).
- `GET /v2/managed/log/entries/{seq}` — `seq` is 1 to 20 ASCII digits (`404 unknown_entry` for anything
  else, for `0`, and for a number above the head: the caller is asking about an entry that cannot exist).
  `200` with the entry header as response metadata — `X-SSync-Seq`, `X-SSync-Request`,
  `X-SSync-Reservation`, `X-SSync-Target`, `X-SSync-Length`, `X-SSync-Generation`, `X-SSync-Frame-Len`,
  `X-SSync-Unix-Micros` — and the exact frame bytes as the octet-stream body. The entry file is re-verified
  (trailing BLAKE3 digest over every preceding byte, frame included) before anything is served; damaged
  history is a `500`, never a wrong byte.
- `GET /v2/managed/log/requests/{request}` — the reconciliation read for a lost append reply: `200` with
  the entry object recorded for that request id, `404 unknown_request` when no committed append carries it
  (a malformed id is the same envelope). A miss means there is no recorded append for that id. The
  identical request can execute as a first append if the reservation is still `staged` at the supplied
  generation; an intervening release or admission, including §11.1 step 4, can make it ineligible.
- `GET /v2/managed/log/page/{after}` — the paginated replay read. `after` is 0 to 20 ASCII digits
  (`400 bad_request` for anything else; `0` replays from the first committed entry). `200` with
  `{"head": <u64>, "entries": [<entry object>]}`: the committed entries with `seq > after` in ascending
  order, each entry object carrying its exact frame bytes hex-encoded under `"frame"`, never more than
  128 entries and never more than 1,048,576 frame bytes in one page (the first available entry is always
  included, so replay always progresses). An empty `"entries"` array means the caller is caught up to
  `head` — a cursor at or past the head is not an error. Only committed history is replayable: staged,
  aborted and reclaimed work never appears in any page. Every frame is read from disk and re-verified
  (trailing BLAKE3 digest) before anything is served; damaged history is a `500`, never a wrong byte.

Crash windows are the caller-visible contract: before the entry commit the append resumes by replaying the
identical request (the admission part is resumable exactly like `admit`); after it, reopening the store
derives the recorded admitted outcome onto the reservation record from the committed entry before the
server answers anything, so a `GET` of the reservation never disagrees with the log. An entry whose file is
torn, altered, foreign or gapped fails the start closed: the managed server refuses to serve until the
history is intact.

### 11.3 Registered roots: pins and restores

Two durable registries exist so that a future reclamation planner can honor declared dependencies. Both
are managed-only by construction, bounded (4,096 pin roots, 1,024 restore roots — `507 pin_full` /
`507 restore_full` above), restart-surviving, and pure declarations: they never remove anything, and
removing a root never implies that anything may be removed. A root may name only content that is present
in the retained namespace: `404 unknown_object` otherwise — a pin or a restore names existing history,
never a promise. The server cannot certify ciphertext semantics, so protection is exact: a pin names the
exact content id the client needs, nothing is inferred.

- `PUT /v2/managed/pins/{label}` — body exactly `{"target": <64 lower hex>}`. A label is 1 to 64 ASCII
  characters, starting alphanumeric, from `[0-9A-Za-z._:-]` (no slash, no leading dot; a label that
  violates the grammar is `400`, and a multi-segment path is simply a different, nonexistent route).
  `201` with the pin object `{"label", "target", "unix_micros"}`; an exact replay answers `200` with the
  identical object. The label pinned to a different target is `409 pin_conflict` — a change of intent is
  an explicit delete plus a fresh set.
- `GET /v2/managed/pins/{label}` — `200` with the pin object, `404 unknown_pin` when there is none.
- `GET /v2/managed/pins` — `200` with `{"pins": [<pin object>...]}` in ascending label order.
- `DELETE /v2/managed/pins/{label}` — `200` with `{"deleted": <label>}`; only the declaration is removed.
  `404 unknown_pin` when there is none.
- `POST /v2/managed/restores` — body exactly `{"request_id": <64 lower hex>, "targets": [<64 lower
  hex>...]}` with 1 to 48 targets (`400` for an empty or duplicated set, `413` above 48). The set is
  stored in canonical ascending id order. `201` with the restore object
  `{"request", "state": "registered", "targets", "unix_micros", "completed_unix_micros": 0}`; an exact
  replay (any input order) answers `200` with the identical object, and the same request id with a
  different set is `409 request_conflict`. An interrupted or in-progress restore is therefore registered
  durably under the producer's idempotence key instead of re-declared.
- `GET /v2/managed/restores/{request}` — `200` with the restore object, `404 unknown_restore` when there
  is none (a malformed id is the same envelope).
- `POST /v2/managed/restores/{request}/complete` — body exactly `{}`. Marks the restore completed:
  `200` with the restore object (`state: "completed"`, a durable completion wall clock). Idempotent: the
  replay answers the identical object. `404 unknown_restore` when there is none. An unfinished restore
  stays `registered` and preserves its declaration; nothing expires it.

### 11.4 The sealed sweep (explicitly-abandoned staging only)

The sealed sweep physically reclaims the staging blocks of reservations the producer explicitly aborted.
Eligibility is always the server's decision, never the caller's: a reservation is eligible only when it is
`released` with a recorded abort wall clock at least 14 days in the past (the abort grace; durable wall
clock, survives restarts, no lease can re-arm it) and its content id has no retained entry (that is a
resumable admission or permanent history, not garbage). An unresolved reservation is never eligible, no
matter how old it is or how far its lease and grace have elapsed; a released reservation younger than the
grace is never eligible. Manifest and receipt entry `length` is the reservation's declared length, not
measured staging allocation: a never-staged reservation can contribute its declared length while using no
staging blocks. Clients must describe totals as declared bytes, not physical bytes reclaimed. Broader
sweep releases require a closed producer roster and reservation-to-producer binding, a separate sweep
operator role, declared references for reused chunks and thumbnails, and a post-seal grace window; this
staging-only release does not provide those guarantees. The reclaim is an explicit two-step protocol,
exactly once per request:

- `POST /v2/managed/sweeps` — body exactly `{}`. `200` with the manifest object: `{"manifest": <64 hex>,
  "sealed_at": <u64>, "entries": [{"id": <64 hex>, "generation": <u64>, "state": "released", "length":
  <u64>}]}` in strictly ascending id order, every entry frozen at its checked generation. Re-sealing the
  same eligible set answers the same manifest (`200`); while a sealed, unreclaimed, unexpired manifest of
  a different set exists, sealing is `409 sweep_conflict`. A client that only wants to look simply seals
  and reads the entries: sealing writes nothing outside `sweeps/` and reclaims nothing.
- `POST /v2/managed/sweeps/{manifest}/reclaim` — body exactly `{"request_id": <64 lower hex>}`, the
  caller's idempotence key. Before anything changes, every binding is re-validated. First execution:
  `201` with the receipt object `{"manifest": <64 hex>, "request": <64 hex>, "reclaimed_at": <u64>,
  "entries": [{"id": <64 hex>, "target": <64 hex>, "length": <u64>, "generation": <u64>}]}` in manifest
  order; each entry's `generation` is its sealed generation: a released record is terminal, no transition
  runs at reclaim time, and the receipt is the durable proof that the sealed staging blocks are gone. The
  identical retry — including after a restart — answers `200` with the byte-identical receipt; a different
  `request_id` against a committed receipt is `409 sweep_conflict`. A malformed manifest path id, or one
  nothing is sealed under, is `404 unknown_sweep`. Typed refusals that change nothing: `409 grace_pending`
  when a sealed reservation's abort is younger than the 14-day grace (expected only for a manifest that
  names such a record — the manifest stays sealed and valid: retry once the durable grace elapses),
  `409 sweep_drift` when a bound reservation is missing, no longer released, or at a different generation
  than at the seal (external damage; the manifest was retired unexecuted — seal a fresh one),
  `409 sweep_expired` when the seal passed its 28-day lifetime (retired; seal a fresh one), and `507
  sweep_full` when too many sealed manifests are retained. Only the sealed reservations' staging blocks
  (`<id>.stage` and `<id>.partial`) are unlinked; staging names the sweep does not recognize, the retained
  namespace and every registry are never touched.

### 11.5 Reading retained content

The retained namespace is readable by content id. The read serves only committed bytes: an entry becomes
addressable when admission (`admit` or `append`) publishes it under `retained/`, and the staging area —
`staging/`, including every reserved, staged, aborted or already-reclaimed block — is never reachable by
any route of this protocol. Before anything is served the entry is read without following symlinks,
bounded and re-verified in full on every read: exactly 1 to 16,777,216 bytes whose BLAKE3 digest equals
the content id; anything else is damage, fails the read closed with a `500`, and can never serve a wrong
byte.

- `GET /v2/managed/retained/{target}` — `target` is 64 lowercase hex (`400 bad_request` for anything
  else). `200` with the exact bytes as the `application/octet-stream` body, `Content-Length` of the
  entry and `ETag: "<target>"`. `404 unknown_object` when no entry under this content id exists in the
  retained namespace — including a target that is only reserved, staged, aborted or reclaimed. Reads are
  open to every valid credential, like every read of this section, and there are no query parameters
  (§11 preamble).

Every write of this section is acknowledged only after it is durable (checked record files, log entries,
root files, sealed manifests and receipts are fsynced and atomically renamed into place; a crash leaves
either the previous state or the complete new one). A client that sent a request and got no usable reply
(§3) repeats the same request: reserve replays by content id and length, stage replays by content, admit
replays the recorded outcome, abort replays the recorded summary (or, for a reservation the abort found
already published and completed to `admitted`, the same `409 wrong_state` of §11.1), append replays the
recorded entry by request id, pin and restore register replay their recorded roots, completion replays, and
reclaim replays the receipt. Racing callers never observe a torn state: one mutation wins, the others get a
typed `409` or the idempotent recorded result. The typed error envelopes of this section use exactly these
codes:
`unknown_reservation`, `unknown_sweep`, `unknown_entry`, `unknown_request`, `unknown_object`, `unknown_pin`
and `unknown_restore` (404), `generation_stale`, `wrong_state`, `target_taken`, `length_mismatch`,
`retained_conflict`, `request_conflict`, `pin_conflict`, `sweep_conflict`, `sweep_drift`, `grace_pending`
and `sweep_expired` (409), `hash_mismatch` (422), `sweep_full`, `pin_full`, `restore_full`, `log_full` and
`insufficient_storage` (507), besides the generic codes of §3. Every managed `GET` route also answers
`HEAD` with the same status and no body; a route answers a method it does not serve with `404 not_found`.

## 12. Phase 3 High-Throughput Storage Transparency

Per-shard locking, packing micro-blobs (stored length `< 64 KiB`), packfile GC compaction, and sequential
integrity scrub are internal storage optimizations. They preserve blob ids, exact bytes, ranges, visibility,
retry behavior, and all wire and durability guarantees, including validation before batch publication and
acknowledgment only after durability. Compaction does not grant new deletion rights or change the retention
rules in §§10–11.

## 13. Multi-vault prefix routing (capability `multivault`)

A server MAY serve named vaults next to, or instead of, the root vault. Every `/v1/*` and `/v2/gc/*` route of a
named vault is at `/vaults/{vault_id}/v1/*` and `/vaults/{vault_id}/v2/*`, with the same grammar, status codes
and semantics as at the root. `/v2/managed` is not available under a prefix.

- `vault_id` matches `[a-z0-9][a-z0-9_-]{0,31}` and is not `v1` or `v2`.
- A client treats `https://host/vaults/{vault_id}` as its base URL.
- Each vault has its own data, log, vault header, extensions, limits and devices. Nothing is shared or
  deduplicated between vaults.
- Each vault has its own credential set, unless the operator leaves it on the top-level one. A token that the
  addressed vault does not accept is `401`.
- An unknown vault, like an absent root vault, is `404`. If a root vault exists, its authentication applies
  first.
- When any named vault is configured, every vault advertises `multivault`. There is no vault listing route.

## 14. Per-vault logical quota (capability `quota`)

With a non-zero quota, `GET /v1/stats` adds `quota_bytes` and `used_bytes` (`blob_bytes + log_bytes`); without
one both fields are absent.

- A blob upload (single or batch), log append, vault header write or checkpoint publication that would take
  `used_bytes`, in-flight uploads and the new bytes above `quota_bytes` returns `507 insufficient_storage`.
  Nothing from that request is stored.
- Re-uploading a stored blob, or retrying a stored record id, adds no bytes and succeeds on a full vault.
- Vault header and checkpoint bytes are checked but not counted in `used_bytes`.
- Reads are never refused. A client MUST NOT retry a `507` unchanged until space or quota changes.

## 15. Devices: pairing, registry, last sync and revocation (`/v1/devices*`, capability `devices`)

Off by default; when off these paths are unknown routes. Request bodies are JSON of at most 4096 bytes with
`Content-Length`, parsed strictly. `ro` credentials may list but not pair or revoke (`403`). Labels match
`[A-Za-z0-9._-]{1,64}`.

| route | auth | request | success |
|---|---|---|---|
| `POST /v1/devices/pairings` | `rw` | `{"role"?: "ro"\|"rw", "ttl_seconds"?: u64, "name_hint"?: label}` | `201 {pairing_id, pairing_code, expires_at_ms, role}` |
| `POST /v1/devices/pairings/claim` | none | `{"pairing_code": string, "device_name": label}` | `200 {device_id, device_name, role, token, created_at_ms}` |
| `GET /v1/devices` | any | | `200 {"devices": [...]}` |
| `DELETE /v1/devices/{id}` | `rw` | | `200 {"revoked": true, "device_id": id}` |

- `role` defaults to `rw`; `ttl_seconds` defaults to 300 and is clamped to 60..900.
- A pairing code is single-use, lives only in server memory (a restart voids it) and is returned once, as is the
  device `token`. Both replies carry `Cache-Control: no-store`. An unknown, used or expired code is `401`
  (or `429` once the denial budget is exhausted).
- At most 32 pairings are active (`429 too_many_pairings`), and devices plus active pairings are at most 1024
  (`409 too_many_devices`).
- A device token is an ordinary bearer token for that vault only, with the paired role.
- Each list entry has `device_id`, `name`, `role`, `created_at_ms`, `last_sync_at_ms`, `is_current` and
  `revocable`. Configured credentials appear as `static:<label>` with a null `created_at_ms`.
- `last_sync_at_ms` (null if never) updates on authenticated requests to `/v1/log`, `/v1/log/head`,
  `/v1/log/wait`, `/v1/stats`, `/v1/vault` and `/v1/checkpoint`. Clients MAY send `X-SSync-Device: <label>` on
  them. It is persisted within seconds and on shutdown, and can lag after a crash.
- Revocation takes effect immediately: later requests with that token are `401`. A static entry is `403`, an
  unknown id `404`. Revoking does not rotate vault keys or erase data a device already holds.
- The server additionally observes device names, labels and last-sync times. The registry is not part of
  replication (§16) or S3 backup.

## 16. Pull replication (`/v1/replication/*`, capability `replication`)

Served only for vaults with replication enabled; otherwise both routes return `404` after authentication.
Read-only, open to any valid credential of the vault. A named vault serves them under its prefix (§13).

- `GET /v1/replication/manifest?after=<blob id>&limit=<1..4096>` returns `blobs` (`id`, `size`, ascending),
  `next_after` (null on the last page), `log_head`, `journal_bytes`, `vault_initialized`, `vault_etag` and
  `has_checkpoint`. The journal bound is taken before the blob listing.
- `GET /v1/replication/journal?offset=<u64>&max_bytes=<1..4194304>` returns committed raw journal bytes, with
  the committed length in `x-ssync-journal-len`. An offset past the end returns `416`.

A client makes every blob durable before advancing its journal to a manifest's `journal_bytes`.
