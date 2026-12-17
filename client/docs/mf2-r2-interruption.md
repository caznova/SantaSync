# MF2 R2: durable-driver interruption audit

Base: `f34e4222d814c54faf2916b00e7384acd124de35` (detached).
Scope: Rust client core and core integration tests only; no Apple/server changes.

## Findings closed

- **MUSTFIX — stats reports Network after lock:** the capability read now checks
  both the caller token and original request/session identity. `remote_read`
  checks before dispatch, after the response/error, and before each retry. A
  retired socket therefore cannot consume the read retry budget and leak Network.
- **SHOULDFIX — enforce successor/cancel bounds:** replace injected-HttpRemote
  tests with normal `Vault::open` / configure / unlock against a loopback HTTP
  proxy and unchanged TestServer. Every arrival has a deadline. Completion
  channels timestamp results; lock, unlock, successor durable cancel, successor
  drain, token cancel, durable row cancel and retired-driver return each have a
  two-second assertion. The successor drain starts AND completes before the old
  driver's completion is received or joined, with its response still withheld.

## Retry and post-append audit

- Journal HEAD/missing reads already combine caller cancellation and policy/
  session admission through `remote_read`. Thumbnail and plain-v1 uploads share
  `put_chunk`; parallel windows use it too.
- Blob, batch and append writes now check local interruption on **every error**,
  including the final attempt, before interpreting the remote error or retrying.
  Successful blob/batch acknowledgements remain available for journaling.
  Append retries retain the exact sealed frame, record ID, counter and head.
- Post-append reconciliation now uses `sync_checked`, not token-blind
  `sync_request`. Header reads already honor that check. Log-page fetches,
  including speculative pages, now retain it before/after reads and retries;
  private closure bounds become `Sync` (no public host API change).
- Opt-in checkpoint bootstrap is reachable from the same reconciliation path.
  Its hint, prefix-validation and tail reads now carry both caller and session
  checks too. Hint failure still falls back to full replay, whose next admission
  returns the interruption. No retry continues on the retired transport.
- Queue cleanup, journals, settlement, catalog application and writer jobs retain
  the original Request identity and existing query/writer fences. A successor
  session does not grant old work authority over its store.

## Committed on-wire schedules

Both lock and explicit-token cases run at nine phases:

1. First stats response.
2. Final stats retry (three prior HTTP 503 replies).
3. Opt-in checkpoint hint response.
4. Parallel large-file blob response.
5. Final individual blob retry.
6. Final batch retry.
7. Final append retry.
8. Post-append header response.
9. Post-append log-page response.

The three write-final cases send two HTTP 503 replies first. Retry requests are
asserted byte-identical. The proxy forwards the held request to the unchanged
server and buffers its real reply; only delivery to the client stalls. It uses
blocking accepted sockets, finite I/O/release timeouts and handles 100-continue.
There is no injected core Remote, so production read retries execute.

Lock schedules verify adopted interrupted work and successor plaintext, terminal
cancelled rows, full queue snapshots before/after late-response release and
reopen, zero work on another drain, and exact log-head counts (no duplicate
publication). Token schedules first prove active `transfer_cancel` returns
Conflict, then interrupt via CancelToken, assert Queued, durably cancel, release,
reopen and drain without row resurrection. Accepted append cases explicitly sync
and read the already-published plaintext while the row remains Cancelled.
Cancellation is not rollback of accepted remote effects.

## Validation

Raw logs and SHA: `/Users/acaz/work/ssync-client-work/mf2-durable/r2*`.

- `cargo test --locked -p ssync-core --test vault transfer_queue:: -- --nocapture`:
  11 passed, including all 18 on-wire interruption schedules
  (`r2-final-queue-checkpoint.log`). Largest successor drain ~1.006 s; largest
  retired return ~83.1 ms; largest cancel-to-return ~80.3 ms, below 2 s.
- `cargo test --locked -p ssync-core`: 74 library, 3 portable-path and 207 vault
  tests passed; pre-existing ignored tests remain ignored (`r2-final-core.log`).
- `cargo check --locked -p ssync-ffi`: passed (`r2-final-ffi-check.log`).
- `git diff --check`: passed.
- Scratch negative control with baseline production sources and new tests:
  stats lock misclassified after ~719 ms; final blob cancel returned Network
  (`r2-control-rebuilt.log`, exit 101). A second control restoring only baseline
  index.rs failed post-append log cancellation with Network after ~720 ms
  (`r2-control-log-check.log`, exit 101). Controls preceded the checkpoint phase
  addition. Shared-target timestamp reuse invalidated the initial control;
  touching scratch sources forced the documented rebuild. That earlier log is
  retained, not counted as evidence.

Coverage limits: loopback HTTP/1, not device/FFI timing, TLS/H2, connect stalls or
forced interruption of foreign source/progress callbacks. The checkpoint hint
stall is on-wire; deeper checkpoint prefix/tail check propagation is audited and
covered by existing checkpoint tests, not separate timed stalls.
