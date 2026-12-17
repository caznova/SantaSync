# sSync server: process contract

`PROTOCOL.md` defines what the server says over HTTP. This file defines how the process is started, configured
and laid out on disk, so the implementation, the conformance suite and the deployment files agree.

## Binary

`ssync-server`, from crate `crates/ssync-server`.

| option | environment | default | meaning |
|---|---|---|---|
| `--data-dir <dir>` | `SSYNC_DATA_DIR` | required | all persistent state; created if missing |
| `--listen <addr:port>` | `SSYNC_LISTEN` | `127.0.0.1:8787` | port `0` picks a free port |
| `--tokens-file <file>` | `SSYNC_TOKENS_FILE` | none | one token per line; blank lines and lines starting with `#` ignored |
| | `SSYNC_TOKENS` | none | comma-separated tokens |
| `--named-tokens-file <file>` | `SSYNC_NAMED_TOKENS_FILE` | none | named credentials with roles; exclusive with the legacy token sources (see Operations) |
| `--enable-limits` | `SSYNC_ENABLE_LIMITS` | off | enforce the request budgets and upload caps of the ops config |
| `--ops-config <file>` | `SSYNC_OPS_CONFIG` | none | ops config file with `[limits]`, `[disk]` and `[scrub]` tables; validated whole-file at startup |
| `--audit-json` | `SSYNC_AUDIT_JSON` | off | emit redacted `ssync.audit.v1` events on stderr |
| `--ops-stats` | `SSYNC_OPS_STATS` | off | extend `GET /v1/stats` and `GET /v1/health` (protocol section 4) |
| `--enable-scrub` | `SSYNC_ENABLE_SCRUB` | off | run the bounded live integrity engine (see Scrub); periodic pacing via the ops config `[scrub]` table |

- An empty `SSYNC_TOKENS` counts as not set.
- Tokens from the file and from `SSYNC_TOKENS` are combined. The server refuses to start (non-zero exit, message
  on stderr) when there is no token, or when any token is shorter than 32 characters or has a character outside
  `[A-Za-z0-9_-]`.
- When ready to accept connections the server prints exactly one line to stdout and flushes it:
  `listening on <ip>:<port>` with the real port. Standard output may be `/dev/null` or any other device
  (launchd gives a job `/dev/null` when its plist names no output path): the server starts. Only a write that
  fails (a closed pipe or socket) is an error.
- Logs go to stderr. Tokens, request bodies and `Authorization` headers are never logged. Every `5xx` reply
  writes one line with the time, method, path and cause, so that a full disk or an I/O fault can be diagnosed.
  A log line that cannot be written (stderr closed, or its disk full) is dropped: it never stops, delays or
  changes a reply, and it never ends the process. Repeats of the same `507` cause are written at most once a minute, as one line with their count, so a phone
  that keeps uploading against a full disk does not fill the disk with log lines.
- `SIGTERM` and `SIGINT` stop accepting new connections, end every waiting long poll at once with the current
  head, let other running requests finish (up to 30 seconds), close `journal`, then exit 0. Nothing is moved or rewritten at shutdown: every acknowledged frame is
  already synced. Work that is
  still queued when the 30 seconds end, and whose client has gone, is dropped without being started.
- A client that stops sending cannot hold anything other clients need. A connection that makes no progress for
  30 seconds while the server waits for request headers or body bytes is closed, and its temporary file is
  removed. No lock, permit or queue slot shared between requests (reply memory included) is held while a
  body is being received; reply memory is taken only once the request is complete. TCP
  keepalive is enabled on accepted connections. A slow upload that keeps making progress is never cut off.
  The headers of a request must be complete within 30 seconds of the moment the server starts waiting for them
  (the accept, or the end of the previous response on the same connection), however slowly they arrive; a
  connection left idle between requests is closed the same way.
- The same holds in the other direction: a connection on which the server has reply bytes to send and can
  write none for 30 seconds is closed. The memory the server holds for replies that are being sent has a fixed
  upper bound that does not grow with the number of connections; a log read that would exceed it waits its
  turn.
- When the server answers before it has read the whole request body (`401`, `404`, `412` and the like), it
  keeps reading and discarding at most 16 MiB of raw request bytes, under the same 30 second inactivity rule,
  so that the client can read the reply instead of a connection reset. This is a bounded connection-teardown
  allowance, not an endpoint size limit: valid requests retain their independently specified body limits, which
  may be slightly larger. Nothing in a discarded body is ever treated as a request.
- The number of connections served at once is limited so that the files the server itself needs can always be
  opened: connections that are idle or stalled never make another client's request fail for lack of file
  descriptors. The limit is derived at startup from the open-file limit of the process. When it is reached,
  new connections wait unaccepted until one closes. Every device that can reach the port is trusted this far
  in version 1: one of them can still delay the others by filling the limit. A connection leaves the limit when
  it closes: after 30 seconds without progress in either direction, or at the end of its long poll (at most 60
  seconds). A device that keeps all its connections busy and moving is not stopped.
- Startup time grows with the number of blobs only by listing directories and reading file sizes: the server does not read, hash or
  `fsync` existing blobs or their directories when it starts.

## Operations

All operations features are individually opt-in and off by default. Legacy mode (a single shared token, no
operations flags) behaves exactly as previous releases, byte for byte.

### Named credentials and reload limitations

`--named-tokens-file` names a file with rows `name role bearer`, where `role` is `ro` or `rw` and `bearer` is a
valid token. The file must be private (permission `0600`, or `0640` in a trusted group); otherwise the server
refuses to start. It is exclusive with `--tokens-file`/`SSYNC_TOKENS`. A missing, unreadable or invalid file is
a startup error; the server never falls back to legacy mode implicitly.

- Read-only (`ro`) credentials may read (GET/HEAD, log pages, stats); write endpoints are `403 forbidden`,
  decided before any body is read or the target is examined.
- `SIGHUP` atomically hot-reloads the registry from the fixed file path. The candidate is validated completely
  off the request path and then swapped in. Retired credentials are rejected for new work and long polls
  wake. This is not an acknowledged drain: checkpoint/GC and response handoff are not fully fenced, and
  SIGHUP provides no status or completion acknowledgement.
- A refused reload (stale revision, conflicting revision, unreadable or invalid candidate) leaves the last
  valid policy live and is idempotent to retry. An equal revision with identical contents is an idempotent
  no-op. On restart the file on disk is authoritative.

### Admission limits

With `--enable-limits`, the server enforces token buckets per credential and one global bucket, plus
concurrent-upload caps per credential and globally. Omitted keys in the ops config `[limits]` table use defaults: `requests_per_second = 20`, `request_burst = 40`,
`global_requests_per_second = 200`, `global_request_burst = 400`, `auth_denials_per_second = 10`,
`auth_denial_burst = 20`, `uploads_per_credential = 2`, `uploads_global = 8`. Rates are 1..=10,000; upload
caps 1..=128; per-credential upload cap must not exceed the global cap. The whole file is validated at
startup (16 KiB bound, unknown keys/sections, duplicates and non-integral values are errors, never partial
loads), even when limits are off.

A denied request is `429 rate_limited` with `Retry-After`; when the denial budget itself is exhausted the
server also closes the connection. An upload above the concurrency cap is `429 upload_busy` with
`Retry-After: 1`; the cap counts an upload from request headers until its storage result, so a stalled body
cannot hold the slot forever (a mutation body not fully received within 120 seconds is `408 request_timeout`
and the connection is closed). These denials are decided before any storage work, say nothing was stored, and
are audited in aggregate.

### Audit stream

With `--audit-json`, the server writes newline-delimited JSON events, each starting `ssync.audit.v1`, to
stderr: one `request_end` per authenticated request with a server-generated request id, route, outcome,
role, non-personal alias (or `legacy`/`anonymous`), status and `elapsed_ms`; write decisions recorded
are not currently recorded separately when they outlive the request; aggregated unauth/overload denials in fixed buckets (flushed at
most once per 60 s per reason); reload outcomes; disk transitions; live-scrub slice summaries (bounded
counts, one per periodic-driver slice) when the scrub driver is enabled; and audit-loss summaries. Each event is
bounded to 1 KiB with UTF-8-safe truncation (events are dropped whole, never split). Enqueue is non-blocking:
a slow sink never delays a commit, a revocation or any reply; the drop count surfaces as
`audit_dropped_total` in the ops stats. Events carry no tokens, bodies, blob ids, paths or free-space figures.

For both v1 and managed routes, a data-carrying success response defers `request_end` until
`TrackedBody` observes `poll_frame` return `None` (`completed`), a frame error (`aborted`), or the
body is dropped before either observation (`aborted`). A successful data frame, including the last
one, does not finish the audit. These are local body-lifecycle observations, not peer-delivery receipts:
`completed` does not prove that the peer received the bytes, and `aborted` does not prove short or
failed delivery. In HTTP/1.1, the transport can finish the declared `Content-Length` and drop the body
without polling the final `None`; a complete client read can therefore coexist with `aborted`.

HEAD replies, success bodies with an exact zero size hint, and non-success responses are audited
immediately with their decision-level outcome, not a delivery outcome. After the handler returns,
5xx maps to `indeterminate`, 401/403/408/429 to `pre_entry_denied`, and other statuses to `completed`;
only non-HEAD 2xx bodies not known to be empty defer that outcome as described above. Authenticated
pre-handler refusals use `pre_entry_denied`; status can be absent if the request exits before a reply
is recorded. Neither an immediate outcome nor an observed body end is a peer acknowledgment.

This clarification does not change the historical **FAIL** recorded by
`9e82163f38f6c4b849e6eb6bc5f92e479ea519bf` in
`docs/evidence/q2-9425cc34-h1-failed-batch-tmxhyr3yj.md` (a separate evidence commit, not part of this
base). All 10 HTTP cases passed, but five expected `completed` audit outcomes were recorded as
`aborted`: four stats replies and one blob GET. These were outcome mismatches, not missing records;
reported audit drop and loss totals were both zero. The retained evidence does not trace individual
body polls, establish an HTTP delivery failure, or assign product fault. It remains a failed batch,
not a conformance pass; no rerun or criterion change is implied by this documentation correction.

### Disk watermark

The `[disk]` table configures one warning threshold: `disk_warning_bytes` of process-available bytes (the
minimum of the journal and blob mounts). When operational telemetry is enabled (audit or `--ops-stats`) the
default is 1 GiB; `0` disables sampling entirely; a nonzero value must exceed the existing 256 MiB hard
floor. Sampling is best-effort (at most one `statvfs` pair per 30 s, one in flight); a sample older than
90 s reports `unknown` with null bytes. State enters `low` at the threshold and clears only at threshold +
128 MiB (hysteresis); between samples the last known state is retained.

Warning samples are **not** admission data: the hard floor, write reservations and `507 insufficient_storage`
handling are unchanged, and a `low` or `unknown` warning never changes a health or stats status code. State
transitions and, while low, at most one reminder per 15 minutes are emitted as typed audit events (or a fixed
diagnostic line on stderr when audit is off), without paths or capacity figures.

### Scrub

With `--enable-scrub`, the server runs a bounded, non-mutating live integrity engine. One session at a time
walks the canonical sharded blob namespace and the committed journal prefix incrementally while serving, in
slices bounded to 256 examined entries, 64 MiB read and 2 seconds, with one worker and at most three pinned
descriptors (journal, current leaf directory, one in-progress object whose hash state survives across
slices). The engine never writes: no repair, no damage latching, no index change, no new file; `complete`
means the walk reached its endpoint, not that the vault is clean.

Every slice works on a pinned namespace: the data root, `blobs/` and the journal are captured by device and
inode with no-follow opens and revalidated before each slice; a swapped root, a replaced journal or a
truncation of the captured prefix stops the session as an error. Leaf directories are streamed through the
pinned descriptor, blob files are opened `O_NOFOLLOW` through it and re-checked after reading, so races with
repair or namespace churn surface as `unstable` counts, never as corruption verdicts. The journal prefix is
verified by a resumable bounded decoder (framing, keyed checksum, journal identity, frame placement,
contiguous record sequences and header ETags); a malformed, foreign or discontinuous frame stops the walk
rather than searching a damaged suffix.

The local control socket accepts `scrub start` (opens a session, returns its random 16-hex handle),
`scrub next {handle}` (performs one bounded slice), `scrub cancel {handle}` and `scrub status`; replies are
sanitized JSON — counts and the handle only, never object ids, names, paths or offsets — and every `scrub`
command answers `{"scrub":"disabled"}` without the flag. A live slice does bounded work inside the control
IO timeout; idle sessions (five minutes without a command or slice) expire and release their descriptors.
When the ops config sets `[scrub] scrub_interval_seconds` (0 or 1..=86400; the default 0 schedules nothing),
a periodic driver performs one slice per interval and emits a sanitized `scrub` audit summary per slice; the
first slice runs only after one full interval and there is no startup scan. Without `--enable-scrub` the
engine is disabled: `scrub_enabled` reports `false`, no slice, no startup scan and no periodic driver ever
run. Findings (`problems`, `unstable`) are operator signals to investigate with the offline tools; the
server takes no action on them.

### Multi-vault readiness design note (not a public multi-tenant service)

This binary serves exactly one vault per process. The following is a readiness design for a future
multi-vault mode — an isolation plan, not a shipped capability and not a public multi-tenant service: no
route, credential field, flag or file layout below exists today, and nothing here changes any behavior of
this release.

1. **Routing and namespace.** Explicit `/v2/vaults/{slug}/...` routes; `/v1/...` stays mapped only to a
   single configured default vault (or is disabled when multi-vault is active). `/v2/gc/...` and
   `/v2/checkpoint` move under `/v2/vaults/{slug}/...` so no cross-vault manifest or checkpoint slot is
   reachable from another vault's route.
2. **Credential and lease isolation.** Named credentials bind an explicit `vault` slug (`*` only for
   designated operator roles); `Identity` and `AuthLease` carry the bound slug and mismatched
   `/v2/vaults/{slug}/...` requests are rejected `403`/`404` before any storage entry is examined.
3. **Storage and lock isolation.** Each vault owns an independent root directory (`LOCK`, SQLite `store.db`,
   journal, `blobs/` shards, `checkpoints/` and `gc/` sidecars) with no shared mutable state and no
   cross-vault hardlinks.
4. **Resource and telemetry isolation.** Per-vault upload/request/disk-watermark budgets and audit `vault`
   tags, bounded by process-wide FD, memory and worker-pool ceilings so one vault cannot starve another. The
   planned mode keeps the same shapes as phase 1: process ceilings (200 requests/s, burst 400, eight
   uploads) with per-vault caps (100 requests/s, burst 200, four uploads) as the defaults; the reservation
   ledger is shared within a capacity domain; stats show the selected vault only (no process-wide counters
   to a vault bearer); audit may use a separate non-personal vault alias visible only to operators; a local
   reload publishes all vaults' grants together; limits are enabled by default in multi-vault mode. Each
   vault owns its scrub session, counters and write admission.
5. **Migration and backup/restore.** Route-pinned client migration and per-vault offline `verify`,
   `compare-copy` and `finish-restore`.

## Data directory

```
<data-dir>/
  journal                log records and vault header versions: one append-only file of checked frames
  blobs/<aa>/<bb>/<id>   one file per blob; <aa>, <bb> are the first two hex byte pairs of the id
  tmp/                   uploads in progress; the server's own leftovers are removed at startup
  LOCK                   held for the life of the process; a second server on the same directory refuses to start
```

- A blob upload is written to `tmp/`, hashed while written, `fsync`ed, renamed into place, and the destination
  directory is `fsync`ed, before the 2xx is sent. The hash that decides is the hash of the bytes in the file
  that gets the blob name, read back after the `fsync`, not only of the bytes received from the socket; when
  they differ (storage changed them) the reply is `500`, no blob name is created and nothing is logged as
  stored. This holds for a new id as for a repair: no `201`/`200` names bytes the server has not read back.
- Every copy the server or a deploy script makes and then relies on (journal evidence and tail copies,
  staged restores, spooled bodies) is read back and compared with the bytes it was made from before anything
  depends on it: a byte count reported by a write is never proof of content.
- A `PUT` of a blob that is already stored returns `200` only after the stored file was read and hashes to its
  id. When it does not (a damaged, truncated or missing file), the server replaces it with the bytes it just
  received and verified, the same way as a new upload, and writes one log line. This repair is the only case in
  which a stored blob is rewritten. While it runs, the blob can be reported absent for a moment.
- When the server finds, while it serves a `HEAD`, a `GET` or `blobs/missing`, that the file of a stored blob
  or the directory it lies in is missing, or that the file does not have the size it recorded, it writes one
  log line, answers a `HEAD` or `GET` `404 not_found`, and treats the blob as absent (`404`, and listed by
  `blobs/missing`) until a `PUT` stores it again. It announces no length the file cannot deliver. A `PUT`
  that finds the stored file does not hash to its id is the same finding, made before the repair is tried,
  so a repair that fails leaves the blob absent, not served. The finding is kept across restarts: a blob found
  bad is not offered again because the server was restarted, only because a `PUT` stored and verified it.
  It is kept in the blob tree itself, not in the database, so a backup or a restore cannot separate it from
  the file: before the answer is sent, the name `<id>` stops pointing at the bad bytes. The server renames
  the file to `<id>.bad` in its directory; when that fails (a directory it may not write, a full disk) it
  cuts the file to zero length instead, which needs no space and no new name; either change is synced. A
  missing file or directory needs no mark. At startup a zero-length file under a blob name counts as absent
  and `<id>.bad` files are skipped; neither is ever served. A `<id>.bad` file is removed once a `PUT` has
  stored and verified the blob, and is the only thing the server ever removes under `blobs/`. When both
  changes fail, the request is answered `500`, the blob stays absent while the server runs, and the server
  tries again on the next request for it; the offline check still reports such a file. Another I/O error while
  looking at a blob (`EIO`, no free descriptor) is a `500` and changes nothing.
- Every file the server creates in `tmp/` has a name starting with `.ssync-`. At startup, once the journal is
  accepted and before it creates any file of its own (probes included), it removes exactly those files, never
  a directory, so a start after a crash never needs a free inode or block that its own leftovers hold. Any other entry in `tmp/` is left untouched and named in one log line. A
  `tmp/` that is the same directory as the data directory or as `blobs/` (compared by device and inode, so that
  a mount mistake is caught) is a startup error.
- `tmp/` and `blobs/` must be on one filesystem that has hard links and atomic rename. The server tests this at
  startup, leaving nothing behind, and refuses to start, naming the reason, when it does not hold (exFAT and
  FAT have no hard links). It also refuses to start when it may not create entries in `blobs/`.
- A temporary file that cannot be removed from `tmp/` is a storage error, reported before any body byte is
  written to it. A request body held in a temporary file is hashed as it is received, and the bytes the
  journal frame is built from are checked against that hash; a body that changed on the temporary storage is
  a `500` (nothing appended, nothing acknowledged), never a checked frame over other bytes.
- A log append and a vault header write are each one frame appended to `journal` and synced (`F_FULLFSYNC`
  on macOS, `fdatasync` elsewhere) before the 2xx is sent. After the sync and before the frame enters the
  in-memory index, wakes a waiting reader or is acknowledged, the server reads the appended range back from
  `journal` and compares it with the frame it encoded, byte for byte (the same read-back rule as every other
  copy the server relies on). On a mismatch the request gets `500`, nothing is acknowledged or indexed, and the
  process enters the journal damage state below; the next start decides by the start rules (the appended
  frame then fails its checksum and is a torn tail, kept in `journal.tail-*`).
- The ETag stored with a vault header version is checked against the bytes whenever the header is served. On a
  mismatch the reply is `500 internal`; damaged wrapped keys are never served as if they were good. The same
  check is made on the current version before an `If-Match` replacement compares ETags: a damaged current
  version is the `500` state, never a match, and nothing is appended.
- **Phase 3 candidate storage extension:** `packs/` is added on v1 startup and receives
  new blobs smaller than 64 KiB. See [PACK_STORAGE.md](PACK_STORAGE.md) for disk format,
  committed authority, mixed loose behavior, non-downgrade/restore procedures and
  explicitly unmet release gates. The loose-path guarantees below are not evidence
  that packed repair, compaction or space-exhaustion qualification has passed.
- `journal`, `blobs/` and `tmp/` are created only in a data directory that is absent or empty. The root
  entry `format` is reserved for the separate managed store format (`ssync-server init-managed` writes a
  single `ssync-managed 1` line into it on a previously absent path; nothing else ever writes it). A
  version 1 start, verify or recover refuses any directory containing that entry instead of reading it:
  a managed directory is never served as a v1 vault, and an interrupted managed init (missing or
  incomplete marker) is likewise never adopted. A directory
  that holds nothing but an empty `LOCK`, an empty `blobs/` and a `tmp/` with only the server's own files
  counts as empty: that is what a first start leaves when it is interrupted. When the first start has finished,
  and before the server is ready, it writes the line `ssync-data 1` into `LOCK` and syncs it; a data directory
  of an earlier build gets the line at its next start. The exclusion `LOCK` gives lasts only while the name `LOCK` in the data
  directory is the file the server holds: the server checks this together with the journal identity (before
  every write reply) and, when the name is missing or another file, treats it as the `500` damage state.
  `ssync-server verify`, `backup.sh` and `restore.sh` take `LOCK` by name; on a data directory that has a
  `journal` but no `LOCK` they refuse by default (a live server may have lost the name) instead of treating
  it as stopped, and say how to go on: the owner, having made sure no server uses the directory, passes
  `--source-stopped` (restore, verify) or creates an empty `LOCK` (start, backup). `restore.sh` never leaves an
  empty `LOCK` on a copy whose journal it has verified: it writes the `ssync-data 1` line into the staged
  copy's `LOCK` (also over an empty or legacy `LOCK` it copied) and syncs it before publishing, so a journal
  lost after the restore is refused as a used vault, never restarted empty. A start in that state
  refuses the same way. A `LOCK` with that line next to a missing `journal`
  is a startup error: the journal of a used vault was lost, and the server does not begin a new log in its
  place. So is a `blobs/` or `tmp/` with no `LOCK` and no `journal`. `blobs/` and `tmp/` are created first, and
  `journal` appears under its name only once its first frame is synced. In any other directory a missing `journal`, one whose first frame is not valid, or a missing
  `blobs/` is a startup error that names it: the server never starts a new, empty log or an empty blob store
  next to existing data. A missing `tmp/` is created again. A log that is not empty while no vault header
  exists is a startup error too.
- The journal. `journal` is the only place the log and the vault header versions are kept. It is written
  only by appending whole frames at its end and is never rewritten, moved or compacted; the server keeps no
  other database, no write-ahead log and no copy of it. The first frame is a journal header with a random
  128-bit journal id and a format version. Every later frame is a log record (seq, record id, payload) or a
  vault header version (version, ETag, payload). Each frame starts with a fixed 4-byte mark and its length,
  and ends with a BLAKE3 hash keyed by the journal id over its offset in the file, its type and its body.
  A frame can therefore be checked on its own, and is valid only in its place in this journal: a frame of
  another journal, or moved to another offset, is not. The search after an invalid byte looks for frames of
  every format a start can read (also the classic format of earlier builds), whatever format the valid part
  before it has: a format-3 prefix never exempts the suffix from the search for a classic frame.
  The search tries exactly the candidates that locate themselves from their own bytes, at every byte offset
  of the tail: (a) a format-3 locator (its covered signature and length give start and checksum position);
  (b) a classic locator whose embedded absolute offset places the frame start (at most 256 checksum
  positions); (c) an envelope at its declared length (one checksum position) at the offset right after the
  last valid frame whatever its mark holds, and at every other offset where the 4-byte mark `SSJ1` is intact.
  It does not try other start/length pairs: a mark-less envelope elsewhere in the tail is not a candidate
  (on encrypted data almost every offset holds a length that fits, so hashing them all is unbounded work), and
  a displaced frame whose mark and locator are both unusable is not looked for. This is the only place where a
  fixed byte limits where a checksum is tried; it never hides a frame at the boundary or a self-locating one. The work is linear in
  the tail plus the bytes hashed for candidates that exist; a tail no longer than one maximum frame of
  ordinary appended data (encrypted payload) is decided within seconds. When candidates (a)-(c) would need
  more hashing than a fixed limit (64 times the tail length) the start refuses as case (3) and says so; no
  limit or exhaustion ever authorizes a cut. Any prefix of a frame this server writes, cut off by a crash or
  a power cut at any byte, is therefore decided as case (2) below and the server starts by itself; the bytes it
  cuts are always kept in `journal.tail-*` first. Tests cover real appends of every size class (one page, 4 KiB
  to 64 KiB, the maximum 8 MiB frame) cut at half and one byte before their end, each decided by `verify`
  in under 10 seconds.
  Sequence numbers and vault versions in the journal increase by exactly one. The server holds in memory what
  it needs to answer requests (the offset of each record, the record ids, the current vault header); memory
  grows with the number of records, not with their size: process memory (RSS right after a start) grows by
  less than 160 bytes per record between 500,000 and 2,000,000 records on macOS and Linux.
- A log read and an idempotent retry use only bytes whose whole frame has been checked again at that moment
  (checksum, journal id, offset, type, seq and record id). A frame that fails is never served and never
  confirms a retry: the request gets `500` with one log line naming `journal` and the offset, and the next
  start judges the file by the start rules. From that moment until the process ends, every request that would
  write to `journal` (log append, vault header write) is answered `500` before any body byte is stored, with
  one log line (at most once a minute) saying that `journal` is damaged and the service must be stopped and
  checked; reads of frames that pass their check go on. The same holds when a vault header version fails its
  check. Nothing but a restart clears this state, and the restart decides by the start rules.
- At start the server reads `journal` from its first byte to its end and checks every frame. What it finds
  decides, and it writes nothing before it has decided:
  (1) every frame valid to the end of the file: the server starts.
  (2) the valid frames are followed by a tail in which no offset starts a frame whose checksum is valid
  under the journal id and offset written in that frame, whatever those are, and in which the bytes right
  after the last valid frame are not a complete frame whose checksum is valid, whatever its guard bytes
  hold (the guard bytes are not part of a record; a complete frame with a valid checksum and damaged guard
  bytes is a valid frame found after an invalid byte, case 3); at that place the length field locates the
  frame and its checksum decides, whatever the mark holds. A boundary is found from the bytes the checksums
  cover, never from the length field alone: a damaged length or mark next to an intact frame and checksum is
  not a torn tail, and a valid frame whose checksum can be found after a damaged byte forbids a cut: no fixed byte (mark, guard) is ever tested in a
  way that keeps a checksum from being tried where a frame can start (what a crash
  or a power cut leaves in the middle of an append, which was therefore never acknowledged): the server
  cuts the file back to the end of the last valid frame, syncs it and starts. The bytes it cuts are first
  copied to `journal.tail-<unix seconds>` in the data directory and synced, so nothing is ever lost by a
  start; the server and the offline check ignore files of that name, and the owner may delete them. A start
  that finds an earlier `journal.tail-*` whose bytes equal the tail it is about to cut, byte for byte, syncs
  it and uses it instead of a new copy, so a start killed between the copy and the cut needs no more room
  the next time; a name alone is never taken as proof. Only the newest earlier copy of that length is
  compared, so the bytes a start reads stay bounded by the size of `journal` plus one tail, however many
  copies earlier crashes left. Unfinished copies are written only in `tmp/` under names starting with
  `.ssync-`, so they fall under the one exception below; nothing else is ever removed by a start or `recover`.
  (3) anything else, that is, any checksum-valid frame found after an invalid byte, also one of another
  journal or one displaced from its offset (damage in the middle, inserted or removed bytes, a gap or a
  repeat in the sequence), a tail longer than one maximum frame, or a first frame that is not a valid journal
  header: the server refuses to start, changes nothing (it creates no `LOCK`, nothing in `tmp/` and no
  evidence file; while it decides it excludes other processes with a lock on the data directory itself),
  and names `journal` and the offset of the first
  invalid byte. Damage to the very last frame alone cannot be told apart from an interrupted append and is
  treated as (2); this is stated here as the one limit of a single-disk server. A start never serves fewer
  records than the journal holds in valid frames before the first invalid byte, and never more.
- The bytes a start reads grow with the size of `journal` (one sequential read, checked at the speed of
  BLAKE3) and do not depend on the history of crashes; besides that, a start only lists directories (blobs,
  and the names earlier crashes left), so that part grows with the number of names, not their contents.
- `ssync-server recover --data-dir <dir>` is the owner's answer to a refusal that names `journal`. It never
  serves: it takes `LOCK`, prints the offset of the first invalid byte, the head and number of vault header
  versions before it, and how many valid frames (with their sequence numbers) follow it and will not be kept;
  copies `journal` to `journal.damaged-<unix seconds>` and syncs it (an earlier `journal.damaged-*` equal to
  `journal` byte for byte is synced and used instead, as for the tail copy); then cuts `journal` back to the end of the
  last valid frame before the first invalid byte, syncs it, prints `recovered log_head=<n>` and exits 0. It
  says in words that records after that point, which may have been acknowledged, are only in the evidence
  copy. `recover` does this for every journal the start refuses with a valid header, also when the start
  refused because its search after the first invalid byte ran past its work limit: the cut is at the first
  invalid byte and the whole file is in the evidence copy, so `recover` does not need that search to finish;
  when it cannot count the valid frames that follow within its own limit it says so ("at least <n>",
  never a number it has not checked). That counting is informational and has one total work limit for the
  whole suffix (not per window), so `recover` on a 2 GiB damaged suffix finishes counting within about a
  minute on the reference machine and prints progress at least every 10 seconds; the cut and the evidence
  copy (which is read back and compared, see above) never depend on it. On a journal the start accepts it changes nothing and says so. When the first frame is not a valid
  journal header it changes nothing and exits non-zero: the owner restores a backup. The server itself has
  no option that starts it on a refused journal. A supervisor that restarts the server (Compose `restart`,
  launchd) starts it on the result the moment `recover` lets go of `LOCK`, so the owner's command is
  `deploy/recover.sh`: it stops the service the way `SSYNC_RUN` says (for launchd it unloads the job itself,
  so the owner never has to), runs `recover`, shows its output, and leaves the service stopped until the owner
  starts it.
- An append that fails after some of its bytes were written (a full disk, an I/O error) is answered with an
  error; before the next write the server cuts the file back to the end of the last complete frame and syncs
  it; until that succeeds every write is answered with an error. A frame is never written after bytes that
  are not a valid frame. Before every append the server checks that the size of `journal` is still the end
  of the last frame it holds, and that the name `journal` in the data directory is still the file it has
  open (same device and inode); a file that became shorter or longer, or was replaced, while the server ran
  is damage (the `500` state above): nothing is written and nothing is acknowledged. The same checks come
  first for every reply to `POST /v1/log`, also a repeat of an id already stored, and for every
  `PUT /v1/vault`: no write request is answered with success without them.
- The server keeps room for itself. A blob upload, a vault header write and a log append are answered
  `507 insufficient_storage`, before any body byte is stored, when the free space an unprivileged process
  can use on the filesystem of `journal` or of `blobs/`, minus the declared lengths of every request
  body being received at that moment, this one included, is below 256 MiB. Reads are not affected: a read,
  also one that carries a body (`POST /v1/blobs/missing`), never needs free space or a free inode; its body
  is bounded and handled in memory. A start
  needs free space only for the copy of a cut tail (at most one frame, 8 MiB and a little) and `recover` only
  for its evidence copy of `journal`; a start on a filesystem with less free space than the floor succeeds and
  serves reads. When a start or `recover` cannot write that copy it changes nothing, says that space is
  missing and names the directory. The one exception is the server's own leftovers in `tmp/` (names starting
  with `.ssync-`): a start whose journal is accepted (case 1 or 2) may remove them before it knows whether the
  copy fits, because they are scratch that holds no record; it creates `LOCK` only after the copy is written
  and synced. Room is never estimated from file sizes or block counts: the copy is written, and only a
  complete synced copy counts.
- A data directory that has been started before (it holds `LOCK`, `journal`, `blobs/` and `tmp/`) and whose
  journal is accepted starts even when the filesystem has no free inode or block for the startup tests of
  `tmp/` and `blobs/` (`ENOSPC`, `EDQUOT`): it serves reads, answers every write `507 insufficient_storage`
  before any body byte is stored, and runs the tests again (at most once a minute, on a write); writes are
  accepted again once they pass. Any other failure of those tests is a startup error as before. The control
  socket shares this filesystem: under the same shortfall (`ENOSPC`, `EDQUOT`) the startup degrades to
  serving without the control surface — no socket file exists, so no process can reach one, and a clean
  restart binds it again; scrub then reports `disabled` and credential reloads wait for that restart. Any
  other control-socket bind failure — above all the failure to establish the owner-only mode of the socket —
  is a fatal startup error and leaves no socket file behind.
- A regular file under `blobs/` whose name starts with a dot (`.DS_Store`, which Finder writes when the
  owner looks into the directory, and the like) is neither a blob nor an error: the server skips it at
  startup and names it in one log line, never serves it and never removes it. The offline check prints it
  as a note and does not count it as a problem. Every other unexpected entry under `blobs/` is a startup
  error whose message gives the full path.
- `deploy/backup.sh` holds `LOCK` for the whole copy and fails without copying anything when a server holds it.
  A lock taken on the host does not exclude a server inside a container whose engine runs in a virtual machine
  (Docker Desktop), nor the reverse; both were measured. One data directory is therefore used one way only,
  and `deploy/.env` says which: `SSYNC_RUN=container` or `SSYNC_RUN=native` (required; the scripts refuse
  without it). For `container` the script takes the lock on the host and from inside a container on the same
  directory and holds both for the whole copy; when the container engine cannot be reached for any reason
  (not installed, not running, another user's socket, permission denied) it fails before it creates
  anything. It never falls back to the host lock alone. For `native` it takes the host lock.
- A backup is written under `<destination>.incomplete` and renamed to its name only after the whole copy
  succeeded, so a failed or killed backup never has the name of a finished one. `deploy/restore-check.sh`
  refuses a directory whose name ends in `.incomplete`. The copy is synced to the destination before the rename, and the
  directory that holds it after the rename. `deploy/restore.sh <backup> <new data dir>` is the only
  supported way to put a backup in place: it refuses a destination that exists and is not empty (a restore
  over a used directory mixes files of two installations) and a source that a running server holds (it takes
  the source's `LOCK` for the whole copy, as `backup.sh` does, and refuses when it cannot; a source whose
  `LOCK` is missing while `journal` exists is refused as possibly live unless the owner passes
  `--source-stopped`), copies, syncs, and
  runs the offline check on the result. Before it names the result usable it checks that the user the service
  runs as can open every file and directory the server writes (it fixes owner and mode on the copy, never on
  the source, or refuses and says which), and that the server's own scratch files in the copy (`tmp/`) can be
  removed by that user: it removes them from the copy before publishing, or refuses and names the path. It
  then runs, as that user and in the staged copy, the same scratch probe a start runs (create, link, rename
  and unlink a file in `tmp/`), also when `tmp/` is empty, and refuses naming the path when it fails:
  mode bits and existence are never taken as proof that the server can use a directory. When `<new data dir>.incomplete` is left by an earlier restore that
  did not finish, it says so in words and names the directory to remove; it never reuses it. `deploy/restore-check.sh` checks a backup where it lies and needs no
  free space that grows with the backup: the offline check writes nothing, so it also runs on a read-only mount.
- `journal` must be a regular file in the data directory itself (not a symbolic link, not a mount point of its
  own); a start and the offline check refuse otherwise and name it.
- `LOCK` excludes only processes under the same kernel. `ssync-server verify` run on the host against the
  directory of a server in a Docker Desktop container is not stopped by it; `deploy/verify.sh` runs the check
  the way `SSYNC_RUN` says, in the lock domain of the server, and is the command the owner uses on a live
  directory. A copy is checked with `deploy/restore-check.sh`.
- The journal header carries a format version. A journal of another version is refused by the server, unchanged,
  and is a problem for the offline check. Nothing has been deployed, so no earlier layout (`meta.sqlite`) is
  read or migrated; a data directory holding `meta.sqlite` is a startup error that says so.
- The directory can be copied while the server is stopped and that copy is a complete backup, whatever state a
  crash left it in: the copy is judged by the same start rules as the original. Nothing outside it is needed.
- The server never deletes a blob, a log record or an old vault header version, and never rewrites one except
  for the blob repair above.

### Checkpoint sidecar (`checkpoints/`)

The opt-in checkpoint cache (§10 of the protocol) lives beside the vault:

```
checkpoints/current        the published slot: a checked tuple+body object, written only by atomic rename
checkpoints/.staging/      private staging of publication attempts; unique names, one file per attempt
checkpoints/damaged-<n>    evidence kept from a slot that failed verification at startup
```

- The directory is created at the first start with the checkpoint enabled; a server without the flag never
  touches the data directory. `checkpoints/` itself must be a real directory (a symbolic link is refused),
  `.staging/` must be a real directory on the same filesystem and mount as `checkpoints/` (so the publish
  rename is atomic), and the server refuses to start naming the reason when that does not hold.
- The sidecar namespace is additionally under an explicit trusted exclusive ownership invariant: every
  directory the checkpoint pipeline mutates by name (`checkpoints/` and `checkpoints/.staging/`) must be
  owned by the server's own effective user and writable by no other principal — no group or other write
  bit. On macOS the mode bits do not carry the whole grant: an explicit ACL entry granting write-class
  rights (`add_file`, `add_subdirectory`, `delete_child`, `delete`, attribute/security/owner writes) to
  any subject other than the trusted owner is refused as well, while read-class grants and `deny`
  entries are accepted like group/other read+execute bits; a volume mounted to ignore ownership is
  refused because on it the mode bits are not enforced at all. On Linux the access ACL is reflected in
  the permission bits, so the bit check covers it; filesystems whose ACL protocol exceeds the POSIX
  mode bits (NFS, SMB, Ceph, AFS, 9P, FUSE) or that ignore permission bits (FAT, exFAT, NTFS) are
  refused. The invariant is checked at startup before anything under the sidecar is created, cleaned or
  written; a pre-existing directory that does not satisfy it refuses startup naming the reason and is
  never chmod'ed or chown'ed to make it pass — the operator restores exclusivity, the server never repairs
  permissions. Directories the server creates itself are owner-only (`0700`) whatever the ambient umask.
  POSIX offers no atomic "operate on this entry only if it is inode X", so within that invariant no
  principal outside the owning user can create or replace a sidecar entry in the interval between a
  validation and the rename or unlink that follows it; every publication and cleanup re-checks the
  invariant on the pinned descriptors and the staged name against the verified inode immediately before
  its syscall, so a change landing anywhere in that final interval refuses as damage and keeps the
  previous slot byte for byte. The invariant's trust boundary is exactly the owning user: it excludes
  every other untrusted principal, not the owner itself or a privileged process.
- A publication attempt streams the received body into one private `.stage-` file in `.staging/` with bounded
  buffers, syncs it, and reads the staged bytes back through that file's own descriptor with a streaming
  digest check before anything is decided; no step materializes the body. Both sidecar directories and the
  staged candidate are pinned by descriptor, so no step of the pipeline re-resolves a path it does not hold:
  the publication turn revalidates the pinned root and staging directories against their startup identity and
  the staged name against the verified descriptor before the rename. A directory or candidate that changed
  identity after open — renamed away, swapped for another real directory or file, or replaced by a symlink —
  refuses as damage before any byte is renamed, the failure removes exactly the verified inode and never a
  swapped-in entry, and the previously published slot is retained byte for byte. Only then does the fenced
  publication turn re-check every CAS condition, rename the staged file to `current` through the pinned
  descriptors, and sync the pinned directory, all in the same ordered turn as the
  log fence. A reader sees the old or the complete new object, never a partially written tuple. A cancelled
  request, a lost race or any failure removes exactly its own staged file; nothing is ever left in
  `.staging/` on a settled state, and a hard kill leaves only owned regular files, which the next start
  removes. Other entries in `.staging/` (directories, symbolic links, foreign names) are never followed or
  removed and are named in one log line.
- Every read of a checkpoint object (serving a `GET`, startup, the offline check, the staging read-back)
  opens the name with no-follow, pins the descriptor, and refuses anything that is not a regular file.
- A `PUT` reserves scratch space under the same declared-space ledger and hard floor as log appends and
  uploads: a body that would leave the vault without free space is `507 insufficient_storage` before any byte
  is staged, and nothing is stored. A `GET` reserves reply memory at the wire maximum before the object is
  read, so the reply budget bounds concurrent materializations globally.
- A slot that fails verification at startup (a flipped byte, a planted symlink or directory under the name
  `current`) is quarantined as evidence under `damaged-<n>` with one log line, and the server serves the
  cache as explicitly absent (`404`) until a publisher re-establishes it with a fresh create. The server
  never serves or follows a damaged slot, and never treats a clean offline check of the vault as proof that
  the cache is present or valid.
- A copy or restore of the data directory may carry the sidecar intact, absent or corrupt: all three start
  and serve. Intact copies serve the identical slot; absent copies answer `404` and accept a fresh create;
  corrupt copies are quarantined as above. `verify` reports a corrupt or non-regular `current` as a problem
  and never changes it.

### Managed store (`--enable-managed`, `init-managed`)

A managed store is a separate format and a separate server surface (protocol §11). The durability contract
of every managed sidecar file is one rule: it is a canonical checked text file — strict field grammar, a
trailing `digest <64 hex>` line whose BLAKE3 value covers every preceding byte — written through an inert
temp name, fsynced, atomically renamed onto its final name and followed by a directory sync, so the rename
is the commit point and a crash leaves either the previous file or the complete new one. Parsers refuse
anything whose canonical re-encode is not byte-identical to what was read, and a start that finds a torn,
altered, foreign or gapped file refuses closed, naming the reason; a malformed id, an unknown entry in a
registry directory, or a gap in the log's numbering is a startup error, never a silent skip. `.tmp.`
orphans of interrupted writes are inert: ignored at open, overwritten at the next attempt, never read.

```
reservations/<id>.rec            the reservation ledger: one checked record per reservation
staging/<id>.stage|.partial      private staging blocks of open reservations
retained/<2 hex>/<62 hex>        the permanently retained namespace (content-addressed, permanent)
log/<20-digit-seq>.entry         the managed append log: one checked entry per committed append
pins/<label>.root                durable pin roots
restores/<request>.restore       durable restore roots
sweeps/<id>.manifest|.receipt    sealed sweep plans and their receipts
```

- The reservation record (`ssync-reservation 2`) is the durable state machine: `reserved` → `staged` →
  `admitted` (terminal), and `released` (terminal) — `released` is entered only by the producer's explicit
  abort, always carrying its abort wall clock (`released_unix_micros`), and an unresolved reservation is
  never released by the server. A released record frees the content id but keeps the staged block in place:
  only the sealed sweep removes those bytes, after the durable 14-day abort grace measured from the record's
  abort wall clock (no lease re-arms it; it survives restarts because it is read from the record).
  Not every abort request releases: both the direct admit and the abort of a `staged` record first look
  for the state an interrupted admission (direct, or the admission step of an append) leaves — the
  content already under `retained/` while the record still says `staged`. The check runs under the
  ledger lock, after the generation fence (a stale generation is refused before it and changes nothing).
  When the retained entry is a regular file of the record's exact length and content id, it is fsynced, its shard and `retained/` are synced, a staging
  name that is the same file (device and inode) is unlinked or an absent one accepted, and `staging/` is
  synced in both cases; only then is the record persisted as `admitted` at generation + 1 with its
  admission wall clock. The admit then answers its admission; the abort answers `409 wrong_state`,
  releases nothing, records no abort wall clock and keeps the content id taken. A retained name that is
  not a regular file or does not verify, a `retained/` or shard name that is not a directory, or a
  staging name that is a different file than the retained entry, is `409 retained_conflict` for both
  calls; any I/O failure of the steps before the record write, a failed `staging/` sync included, fails
  the call. In every such refusal the record stays `staged` at its generation, in memory and on disk. A
  failure of the record write itself also fails the call and leaves the served record `staged`; the
  rename is its commit point, so the file is the previous record or the complete `admitted` one, and
  repeating the call at the same generation, while the server keeps running, writes the `admitted` record
  again. Without a retained entry the abort releases as above and the admit publishes normally. The
  append path does not run this check; it keeps its own resumable admission.
- The vault log entry (`ssync-managed-log 1`) is the single commit point of a managed append: it binds the
  producer's request id, the reservation, the admitted content id and the exact frame bytes (1 MiB cap,
  BLAKE3 digest over the frame included). The sequence is gapless from 1 and never reused; the log is
  bounded at 65,536 entries and reaching the cap fails new appends closed (`507 log_full`) instead of ever
  truncating history. The append runs under the reservation ledger lock in a fixed order (ledger, then log;
  no path takes them in reverse): verify the staged reservation at the caller's generation, admit the bytes
  (resumable verified hard link), commit the entry, then persist the derived admitted record. Before the
  entry commits, the identical append can resume while the reservation is still staged at that generation.
  An intervening explicit abort that durably releases the reservation or completes its admission ends
  resumability. If publication already happened, the abort finishes admission as above, keeping the bytes
  but not committing a history entry. Neither a stale abort nor a lost reply alone ends resumability.
  Abort cannot undo a committed entry, which still replays by request id. After the entry commit, every
  committed entry is scanned before the server serves, and a record whose post-commit update was
  interrupted has its admitted outcome derived durably from the entry (idempotent; any disagreement
  between the entry and the record is corruption and refuses the start). Every entry read re-verifies the
  file, so damaged history is a `500`, never a wrong byte. The log is replayable in bounded pages
  (at most 128 entries and 1 MiB of frame bytes per page, first entry always included) over
  `GET /v2/managed/log/page/{after}`.
- The retained namespace is readable by content id over `GET /v2/managed/retained/{target}`: only an
  entry that admission has published under `retained/` is served, re-verified in full on every read
  (no-follow open, 1–16 MiB length bound, BLAKE3 digest equal to the content id — anything else fails the
  read closed with a `500`), and the staging area is never addressable by any route. `404 unknown_object`
  for a target that is not retained, including staged, aborted or reclaimed content ids.
- Registered roots (`ssync-managed-pin 1`, `ssync-managed-restore 1`) are pure durable declarations that
  name retained content exactly (`404 unknown_object` for a target that is not retained): pin roots by
  client-chosen label, restore roots by the producer's request id with a canonical ascending target set.
  Setting an existing label to a different target, or reusing a request id with a different set, is a
  typed conflict; nothing is changed. Completion of a restore is an explicit, idempotent, durable
  transition; an unfinished restore stays registered forever. The roots authorize nothing by themselves:
  the retained namespace is permanent in this format, and no route removes retained bytes.
- The sealed sweep (`ssync-sweep-manifest 2`, `ssync-sweep-receipt 1`) is the only path that ever removes
  bytes, and it removes exactly the staging blocks (`<id>.stage`, `<id>.partial`) of reservations whose
  records are `released` with an abort wall clock past the 14-day grace and whose content id has no
  retained entry. The seal freezes the eligible set (server-decided, ascending ids, one live unreclaimed
  seal at a time); the reclaim re-validates every binding all-or-nothing before the first unlink, unlinks
  only the named staging blocks, performs no record transitions (a released record is terminal; the
  receipt's generation is the sealed generation), and writes the receipt last — the receipt is the durable
  completion proof that replays byte-identically, and a different request id against a committed receipt
  is refused. A seal naming a record inside the grace refuses `grace_pending` and keeps the seal valid; a
  drifted binding retires the seal unexecuted; a 28-day-old seal expires and is retired.

## Offline check

```
ssync-server verify --data-dir <dir>
```

Reads a data directory that no server is using (it takes `LOCK` and refuses when a server holds it) and changes
nothing in it, so it also runs on a read-only mount. A copy that has a `journal` but no `LOCK` is refused unless
the owner passes `--source-stopped` (see `LOCK` above); with it the copy is checked the same way. It hashes every blob and compares the hash with the file name, checks that every blob size is in
range and that nothing unexpected lies under `blobs/` (a regular file whose name starts with a dot is a note, not a problem), reads `journal` by the start rules, and
checks that the log sequence has no gap and a current vault header exists when the log is not empty. It checks
every stored vault header version against its ETag. A `<id>.bad` file and a zero-length file under a blob
name are each a problem (a blob waiting to be uploaded again); `<id>.bad` is the only name besides blob ids
that is expected under `blobs/`. It rejects
every shape of the directory that the server itself would refuse to start on. A journal the start would refuse
(case 3) is a problem, with the offset of the first invalid byte; a tail the start would cut (case 2) is a note
with its length, not a problem. The check cannot see a journal from which whole frames at the end are missing
with nothing left behind; no check of this directory alone can. It prints
one line per problem and a final line `verified blobs=<n> bytes=<n> log_head=<n> problems=<n>`, and exits 0
only when there is no problem. Its scratch files are never inside the data directory: it refuses to run when
its temporary directory resolves to a place inside it, or when that directory or one of its parents is the
data directory, or a filesystem mounted below the data directory, under another name (the same device and
inode, as with a second bind mount). When its output cannot be written (a closed pipe) it
stops, releases `LOCK` and exits non-zero. `deploy/restore-check.sh` runs it against the restored copy, so a restore check
fails on a damaged or truncated blob.

## Conformance suite

`ssync-conformance`, from crate `crates/ssync-conformance`: a black-box client that needs only a URL and a token.

```
ssync-conformance --url http://127.0.0.1:8787 --token <token> [--fresh]
```

It exercises every rule in `PROTOCOL.md` against a running server, prints one line per check (`PASS` / `FAIL`
with the rule it tests), and exits non-zero if any check failed. `--fresh` asserts the server starts empty and
additionally runs the checks that need an empty vault (header creation, log starting at seq 1). When the server
is not empty, `--fresh` exits non-zero before it sends its first write. Without `--fresh` the suite still writes
test data, so it is only ever pointed at a server that holds no real vault.
Its own checks of a reply apply every rule `PROTOCOL.md` gives a client, so a reply a client must treat as
unusable (for example a blob PUT reply whose ETag describes other bytes than those sent) is a `FAIL`. A field
the suite does not use is checked only for JSON syntax: its value (a number out of any range, a nested
object) never changes a verdict, in success and error replies alike; fields the suite does use are checked
exactly (`u64` where PROTOCOL says so).

## Process oracles and rehearsal suites

Three suites drive disposable real processes (the `ssync-server` binary itself, temporary directories,
127.0.0.1 only) where an in-process test cannot see the boundary; none of them touches a real vault, a
deployed server or anything outside its own temporary directory.

- `tests/interrupt_matrix.rs` is the combined interrupted/lost-reply matrix of §3: client drops
  mid-request, a severed local reverse proxy, a `SIGSTOP`/`SIGCONT` stall, a `SIGKILL` under parallel
  pressure, and a kill behind the proxy. After every interruption the acknowledged log is re-read byte for
  byte, every lost append settles by one identical retry into a typed outcome, a half-delivered blob is
  never served, and a vault write whose reply was dropped settles by read-back compare plus a conditional
  retry.
- `tests/managed_process.rs` is the managed-store process oracle of the checkpoint/crash/ABA/reclaim
  kind: lost stage and admission replies resume by replay, the three documented admission crash windows
  resume as their table promises, foreign retained occupants and swapped staged bytes and planted symlinks
  are refused without touching the retained namespace, the sealed sweep reclaims exactly the sealed
  reservations' staging blocks and only explicitly-aborted (released) records are ever sealed — an
  unresolved staged block, a live young block, foreign staging entries and the retained namespace survive;
  a seal naming a record inside the durable 14-day abort grace refuses `grace_pending` and removes nothing
  while keeping the seal valid — and receipts replay byte-identically while a different request id is
  refused.
- `deploy/test-recovery-rehearsal.sh` rehearses install → seed → offline `verify` → `backup.sh` →
  `restore-check.sh` → failed-backup legs → device loss (the live data directory is destroyed) →
  `restore.sh` → restart on the restored copy, and compares every seeded byte afterwards, the checkpoint
  sidecar included. It runs the owner's deploy tools with `SSYNC_RUN=native` on a temporary directory.
