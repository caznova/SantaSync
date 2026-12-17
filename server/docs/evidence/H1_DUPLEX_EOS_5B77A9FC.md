# HTTP/1.1 Duplex End-of-Stream Audit Evidence for `5b77a9fc`

2026-12-14 — Independent offline verification and sanitized summary of an in-memory HTTP/1.1 duplex experiment against server commit `5b77a9fc4f139241641b82683d6f9adf62ce7a75`, reconciled against the five-file probe phase receipt and contract-pairs audit findings. Nothing was rerun for this receipt; all inputs were read, hashed, and cross-checked against exact `5b77a9fc` git objects. Local paths, host details, process/thread identifiers, and private bundle names are omitted.

## Posture and Preserved Verdicts

- **Five-file probe verdict preserved: overall FAIL** (harness exit `1`, `missing_completed_audit_evidence`). No waiver, no reclassification, and no retrospective PASS.
- **No actual delivery attribution.** The in-memory duplex observations are consistent with, not proof of, the path that produced the five-file probe's `aborted` audit rows (`log_append` 2 aborted, `blob_get` 5 aborted). The five-file probe did not retain per-event audit lines, server logs, wire captures, or mark byte offsets.
- **No change to contract or qualification.** `docs/SERVER_CONTRACT.md`, `docs/PHASE3_PLAN.md`, the historical H1 Revision 2 FAIL (`9e82163f38f6c4b849e6eb6bc5f92e479ea519bf`), and H1 Revision 3 criteria are untouched. This receipt makes no qualification, readiness, or closure claim.

## Exact Server Pin and Source Cross-Check

| Item | Verified Value |
|---|---|
| Server commit | `5b77a9fc4f139241641b82683d6f9adf62ce7a75` (parent `17af3fc59d4c1d4e7906f9a03a4174e2bfa96180`) |
| Locked HTTP stack (`Cargo.lock`) | `hyper 1.13.0`, `hyper-util 0.1.21`, `http-body 1.1.0`, `http-body-util 0.1.5`, `axum 0.8.9`, `tokio 1.54.1` |
| Patch scope vs `5b77a9fc` | Two files touched: `crates/ssync-server/src/http/blob.rs` (behavior-preserving extraction of `blob::response`, identical hunk to the prior body-polling repro patch) and `crates/ssync-server/src/http/mod.rs` (test-only additions: `audit_eos_repro` and `audit_eos_h1_duplex`). Working-tree `git diff` SHA-256 matches the retained patch digest (`89a9296d...`). |
| Deferred audit mechanism (`crates/ssync-server/src/http/mod.rs:334-402`) | `emission_tracked` defers non-HEAD 2xx responses whose `size_hint().exact() != Some(0)` (`log_append` JSON body at `http/log.rs:47-55`, `blob_get` `Content-Length` stream at `http/blob.rs:80-120`). `TrackedBody` records `completed` only when `poll_frame` returns `None`, `aborted` on `Some(Err(_))`, and `aborted` in `Drop` when dropped before either observation. |
| Production HTTP/1 settings (`crates/ssync-server/src/transport.rs:42,510-564`) | `auto_config()` sets `.http1().half_close(true)` and `.max_buf_size(HTTP1_READ_BUFFER)` (`256 << 10` = 256 KiB), plus header timer. `InFlight` forwards `poll_frame`, `is_end_stream`, and `size_hint`. |
| Experiment scope and limits | `hyper::server::conn::http1::Builder` (`half_close(true)`, `max_buf_size(256 KiB)`) over `tokio::io::duplex(64 KiB)`. Production `auto::Builder`, `InFlight`, `ReadIdle`, and header timer are not exercised. `Probe` wraps the producer body only to forward and record polls; the test client never polls response bodies directly. No listener, socket, NAS, container, or network I/O. |
| Sandbox and execution mode | `cargo test --offline --locked -p ssync-server --lib http::audit_eos_h1_duplex -- --exact --nocapture` under macOS `sandbox-exec` profile `(version 1)(allow default)(deny network*)` with `CARGO_NET_OFFLINE=true`. Pre-exec `sandbox_check` returned `1` (denied) for `network-outbound`, `network-inbound`, and `network-bind` on parent and child before both `cargo` and the test binary in all three runs. |

## Retained Run Logs (`run1` Failure and `run2`/`run3` Passes)

Base `5b77a9fc` has 410 `--lib` unit tests; the patch adds 2 (`411 filtered out` per run).

| Run | Exit | Result | Notes |
|---|---|---|---|
| `run1` | `101` | `0 passed; 1 failed; 411 filtered out` (1.21s) | First-draft test client panicked with `UnexpectedEof: "early eof"` on case 8 (`tail_late_error`, `chunked`) because it assumed a response head always arrives; hyper polled `data:1` then `err` and closed the duplex before flushing any head bytes (`0` head / `0` body bytes). Cases 1–7 logged results identical to `run2`/`run3`. |
| `run2` | `0` | `1 passed; 0 failed; 411 filtered out` (1.71s) | Final test client handling early EOF on head read; recompiled `ssync-server` only (5.56s); all 10 cases passed. |
| `run3` | `0` | `1 passed; 0 failed; 411 filtered out` (1.70s) | Repeat against the same compiled test binary (0.07s build check); all 10 cases passed with identical wire lengths, poll sequences, outcomes, and connection statuses. |

### Observed 10-Case Matrix (`run2` and `run3`, identical)

`chunked` is the explicit-EOF control using the same producer with `Content-Length` removed and exact size hint hidden; no `TE: trailers` header is sent.

| # | Case | Framing | Client | Wire (head / body B) | `client_eof` | Producer polls | Outcome at stop | Final outcome | Connection |
|---|---|---|---|---|---|---|---|---|---|
| 1 | `log_append` | `length` | `full` | 112 / 9 | `false` | `["data:9"]` | `aborted` | `aborted` | `Ok(())` |
| 2 | `log_append` | `chunked` | `full` | 121 / 19 | `false` | `["data:9", "None"]` | `completed` | `completed` | `Ok(())` |
| 3 | `blob_get` | `length` | `full` | 215 / 65537 | `false` | `["data:65536", "data:1"]` | `aborted` | `aborted` | `Ok(())` |
| 4 | `blob_get` | `chunked` | `full` | 220 / 65556 | `false` | `["data:65536", "data:1", "None"]` | `completed` | `completed` | `Ok(())` |
| 5 | `blob_get` | `length` | `early` | 215 / 65536 | `false` | `["data:65536", "data:1"]` | `aborted` | `aborted` | `Ok(())` |
| 6 | `blob_get_short` | `length` | `full` | 215 / 65449 | `true` | `["data:65536", "err"]` | `aborted` | `aborted` | `Err(User(Body), UnexpectedEof)` |
| 7 | `tail_late_error` | `length` | `full` | 75 / 1 | `false` | `["data:1"]` | `aborted` | `aborted` | `Ok(())` |
| 8 | `tail_late_error` | `chunked` | `full` | 0 / 0 | `true` | `["data:1", "err"]` | `aborted` | `aborted` | `Err(User(Body), Other("late"))` |
| 9 | `tail_trailers` | `length` | `full` | 75 / 1 | `false` | `["data:1"]` | `aborted` | `aborted` | `Ok(())` |
| 10 | `tail_trailers` | `chunked` | `full` | 84 / 11 | `false` | `["data:1", "trailers"]` | `aborted` | `aborted` | `Ok(())` |

**Observed mechanism in memory:** Under HTTP/1.1 `Content-Length` framing with locked `hyper 1.13.0`, once hyper reads the declared byte count from the producer (`data:9` for `log_append`, `data:65536` + `data:1` for `blob_get`, `data:1` for `tail_*`), it completes the response and drops `TrackedBody` without polling `None`. `TrackedBody::drop` therefore records `aborted` even when the peer reads every byte and the connection ends `Ok(())`. Under chunked framing (explicit-EOF control), hyper polls until `None` to emit `0\r\n\r\n`, so `TrackedBody` observes `None` and records `completed` for `log_append` and `blob_get`.

## Reconciliation with Five-File Probe Receipt and Contract-Pairs Audit

### Five-File Probe Summary (Unchanged FAIL)

- **Verdict:** **FAIL** (exit `1`, `missing_completed_audit_evidence`).
- **Phase isolation:** Separate server processes and captures for import vs get, disjoint route sets, bounded by `/v1/stats` audit marks; however, mark byte offsets and raw audit lines were not retained.
- **Observed 2xx audit counts:**
  - Import phase: `blob_put` 5 completed / 0 aborted; `blob_batch` 0 / 0; `log_append` 0 completed / 2 aborted.
  - Get phase: `blob_get` 0 completed / 5 aborted; `blob_fetch_batch` 0 / 0.
- **Audit drops/loss:** Reported `0` across both phases (covers server-side sink drops only; does not prove completeness for events outside the mark window or after the final stop-time mark).
- **Data path:** 5/5 files (1510/1510 bytes) imported, restarted gracefully, restored with exact byte/hash match, and verified (`verify --deep` exit 0, server offline verify exit 0). No scale claim.

### Contract and Criterion Trace at `5b77a9fc`

| Source | Requires `completed` for `log_append`? | Requires `completed` for `blob_get`? |
|---|---|---|
| `docs/SERVER_CONTRACT.md:118-124` (`5b77a9fc`) | No (defines local body-lifecycle semantics; notes HTTP/1.1 `Content-Length` can drop before `None` so full client read can coexist with `aborted`) | No (same) |
| `docs/SERVER_CONTRACT.md:126-131` (`5b77a9fc`) | No (deferred data-carrying 2xx, not an immediate-outcome case) | No (same) |
| `docs/PHASE3_PLAN.md` (`5b77a9fc`) | No audit-outcome gate | No audit-outcome gate |
| H1 Revision 2 (historical, superseded) | No (route absent) | Yes (`blob_get:200:completed` x1; historical FAIL `9e82163f` unchanged) |
| H1 Revision 3 | No (route absent) | No (`completed` or `aborted` accepted, counted separately, never equated; strict `completed` only on immediate empty `blob_put:201`) |
| Ad hoc five-file probe harness | **Yes** (>= 1) | **Yes** (>= 1, or `blob_fetch_batch`) |

The ad hoc five-file probe criterion was stricter than `docs/SERVER_CONTRACT.md`, `docs/PHASE3_PLAN.md`, and H1 Revision 3 on `log_append` and `blob_get` (while agreeing with H1 Revision 3 on immediate empty `blob_put:201`, observed 5/5). Whether to revise that probe criterion for a future run is a prospective owner decision only. A separate offline, record-only diagnostic diff (not applied to any live or reviewed artifact) was prepared to retain sanitized mark offsets and ordered audit traces without altering verdict logic.

## Verified Offline Artifact Digests (SHA-256)

All listed files were re-hashed and verified against their offline manifests during this check:

| Artifact Role | SHA-256 |
|---|---|
| Full duplex patch vs `5b77a9fc` | `89a9296dafa42a26ef9e7a6c03d00a379bcaa2c653b10556ed96f8f52300ccaf` |
| Prior body-polling repro patch (shared `blob.rs` hunk) | `209fe29b71827bc2121601be4100e64c3784613c74e20fd40afc3f394c187875` |
| Sandboxed runner script | `839232fd8e12f7a6fe0826f11a8ee775b0499e370d3bcabb00e386c6126d806b` |
| Pre-exec `sandbox_check` guard | `147194e2aaafb0ebb09ef695309fb542b9e5e64ab17e90ef9a2130d0b56edbca` |
| Duplex assumptions note | `543b277ccae0cf5a2b806c5f48731a89e65a89c6d9e469dd72c56fc8fef1f44a` |
| `run1` log | `265db563b29e83f3979e514c2f63ec77257665ae39dc16a3a44d909cc8b9f696` |
| `run1` exit (`101`) | `39b8dc3fc8b44765c8e6f1adee04c5b465e555ab791cc42d0d9e810d5b64297c` |
| `run2` log | `c6c33dfb01f891403f5344151d642ee258882eaa33d7971bd972644f52488017` |
| `run2` exit (`0`) | `9a271f2a916b0b6ee6cecb2426f0b3206ef074578be55d9bc94f6f3fe3ab86aa` |
| `run3` log | `0abd52d5fa48ed611059eb615313d7a374a7b46c8ccc1074a242593304845624` |
| `run3` exit (`0`) | `9a271f2a916b0b6ee6cecb2426f0b3206ef074578be55d9bc94f6f3fe3ab86aa` |
| Five-file phase receipt | `ab58c18d41e8e6ddadc5b98acef1ccda99907a6acf6cd6d50e54297d235a3881` |
| Contract-pairs audit findings | `b6521b43c4415f155200b2d909d38555ffa9b06e85269a8905f28e8976b13e84` |
| Unapplied record-only diagnostic diff | `be85ef9172fbd8c0d7d800a5103a4ff7fed53a60d726cf533812f9ae0db933b4` |
