# Server qualification ledger: 3e29cc7

**HOLD: not operationally qualified. Do not merge to `main` until overall gates are met.**

**Owner scope decision (Phase 3):** The target deployment uses a UPS with graceful shutdown. Abrupt power-loss testing is NOT REQUIRED / NOT RUN, not a pass or a release blocker. Historical harness results remain unchanged. This does not waive graceful shutdown/restart, process-crash integrity, or unrelated storage gates.

- **Pinned server source**: `3e29cc7a9108e350cc5dbaf12f37f6a8b5474d6d` (zero production server code, request limits, performance gates, durability contract, or deployment settings changed; `crates/` differs from `3e29cc7` only by the `#[cfg(test)]` fenced-tail regression added at `3119ed0` in `crates/ssync-server/src/packfile/lifecycle.rs`).
- **Consolidation lineage**: starts from `176b0fd` (`studio/client-transport-evidence`, which builds on `cc31ce1`, `fc6cfd8`, `020714c` over `3e29cc7`), integrates only the reviewed `docs/evidence/client-transport-tls/` bundle from `d1ffbce` (`studio/tls-client-evidence`, verbatim to preserve `versions.txt` hashes), and adds focused offline software-only gate verification ([`software-gates-3e29cc7.txt`](software-gates-3e29cc7.txt)).
- **Round `pipe_mxcft995pid3`**: based on `087b036`, fast-forwarded to `5c9623b` (S1 packed-micro ABBA re-gate), plus the Linux container preflight and full workspace regression recorded below. Every exit code and test count added in this round was recounted from the raw task logs and the original preflight logs, not copied from task summaries; [`linux-preflight-087b036/RAW-SHA256SUMS.txt`](linux-preflight-087b036/RAW-SHA256SUMS.txt) pins those originals. No server code, threshold or contract text changed, and no benchmark was rerun.
- **Scope**: this ledger applies strictly to `3e29cc7`, not `phase3/current` or another revision.

## Evidence credited at 3e29cc7 (by venue and contract)

| Gate or slice | Venue | Contract | Status at 3e29cc7 | Measured result & boundary |
|---|---|---|---|---|
| Workspace fmt / clippy / focused software gates | Mac Studio (offline, in-process & loopback) | Unchanged v1 | **PASS (software-only)** | `cargo fmt --check` exit 0; `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` exit 0; `transport::tests` 34/34; `packfile::lifecycle::tests` 18/18 at `087b036`, expanded to **19/19** at `3119ed0`; `interrupt_matrix` 6/6 ([`software-gates-3e29cc7.txt`](software-gates-3e29cc7.txt)). Software/loopback only; not native power-loss or independent re-gate. |
| S4 independent reclaim crash-cut audit | Mac Studio APFS (`3e29cc7` export, loopback HTTP/1.1) | Unchanged v1 | **PASS (software cuts & loopback)** | Independent audit of all 3 reclaim cut families (`S4_INDEPENDENT_3E29CC7.md`): `r` and `p` exit 0 (9/9 integrity, 2/2 latency), `c` (20 SIGKILL rounds) exit 3 solely for `crash.power_loss=NOT_IMPLEMENTED`, plus `packfile::lifecycle::tests` **19/19** (adds `fenced_upload_beside_copy_survives_reclaim_publication_cuts`). |
| Offline deployment readiness regressions (`deploy/test-offline-readiness.py`) | Mac Studio host & Linux container (`network none`) | Unchanged v1 | **PASS (unit/harness)** | **5/5 PASS** on macOS host and **5/5 PASS** in Linux container: early exit after `listening on` banner fails fast with captured `stderr`, bounded timeouts, and `/v1/health` + authenticated `/v1/stats` 200 required ([`software-gates-3e29cc7.txt`](software-gates-3e29cc7.txt) §7a). |
| Offline deployment & lock gate (`deploy/test-offline.py`) — Mac host + Docker Desktop VM | Mac Studio + Docker Desktop 29.9.3 (`aarch64`, VirtioFS bind) | Unchanged v1 | **FAIL (VirtioFS bind startup)** | Fails fast at `wait_for_container_ready` (`StartupError: live container ... exited early (rc=1)`) after `listening on 0.0.0.0:8787` because VirtioFS bind mount returns `EINVAL` (`os error 22`) on `/data/control.sock` ([`software-gates-3e29cc7.txt`](software-gates-3e29cc7.txt) §6, §7b). No false readiness or misleading `verify.sh` LOCK bypass error. |
| Offline deployment & lock gate (`deploy/test-offline.py`) — Linux-only ext4 volume | Linux container runner + sibling containers on disposable VM-local ext4 Docker volume | Unchanged v1 | **PASS (Linux-only venue)** | Exit 0 (12s): exercises all sections of `deploy/test-offline.py` with `control.sock` enabled ([`software-gates-3e29cc7.txt`](software-gates-3e29cc7.txt) §7c–7d). **Not a Mac host/VM gate pass**: leaves Mac host + Docker Desktop bind-mount startup, dual-kernel (`Darwin` host + `Linux` VM) `flock` contention in `deploy/sync-copy.py`, and non-mocked `launchctl` unverified on this host. |
| Full workspace regression | Mac Studio (macOS, default features, offline) | Unchanged v1 | **PASS (software-only)** | `cargo test --workspace --locked --offline` exit 0: **550 passed / 0 failed / 0 ignored** over 17 test binaries plus 2 empty doc-test blocks. `deploy/test-recovery-tools.sh` and `deploy/test-recovery-rehearsal.sh` exit 0 with `PASS`. `deploy/test-offline.py` **not run** (server image absent) and not credited. Toolchain version and quiet-window sampling were not recorded for this run ([`workspace-regress-087b036.txt`](workspace-regress-087b036.txt)). |
| Linux container preflight | Docker VM on Mac Studio (`aarch64` linuxkit, overlay2, rustc 1.90.0) | Unchanged v1 | **PASS (preflight only)** | `qualification/linux-checks.sh` runner exit 0, 8/8 checks exit 0: fmt, clippy `--all-features -D warnings`, workspace suite **547 / 0 / 0** as root and again as uid 10001, permission-denial test exercised as uid 10001 with no `SKIP`, `gc_inventory` 20 × 18 = 360 / 0. The 547 vs 550 difference is platform `cfg` only ([`linux-preflight-087b036/README.md`](linux-preflight-087b036/README.md)). **Not native Linux storage, durability, quota or performance evidence; closes no gate below.** |
| S1 packed micro PUT re-gate | Mac Studio APFS (loopback HTTP/1.1) | Unchanged v1, unchanged 4.0× threshold | **FAIL: 0/5** | Recorded here because it is a completed measurement; see the remaining-gates table ([`S1_MICRO_ABBA_3E29CC7.md`](S1_MICRO_ABBA_3E29CC7.md)). The loose single-PUT gate is a separate row there and was not rerun. |
| S2 batch scale | Mac Studio APFS (loopback HTTP/1.1) | Unchanged v1 (GC compaction blocked on contract) | **PASS measured slice** | 5 quiet-by-sampling windows (`s4`–`s8`), 100,000 objects/run, batch 1,024, concurrency 8: **10,992.3–11,112.3 acknowledged objects/s** vs 5,000/s. 15/15 integrity gates; 100,000/100,000 byte-exact per run. Exit 3 solely for `gc.compaction_reclaim=NOT_IMPLEMENTED`. No LAN or client file throughput claim. |
| S4 process crash (SIGKILL) | Mac Studio APFS (loopback HTTP/1.1) | Unchanged v1 | **PASS measured slice** | 20 SIGKILL rounds (`c2`), batch 64 / concurrency 4, 6/6 integrity; 0 missing acknowledged objects, wrong bytes, failed restarts, or failed retries; 27,904 blobs verified. Exit 3 solely for `crash.power_loss=NOT_IMPLEMENTED` (SIGKILL preserves OS page cache). |
| S4 internal superseded-damage reclaim | Mac Studio APFS (loopback HTTP/1.1) | Unchanged v1 | **PASS measured slices** | Both load profiles (`r`, `p`) exited 0, 9/9 integrity + both latency gates: max overlapping upload 100.6 / 598.3 ms vs 1,000 ms; crossing PUT 76.6 / 170.3 ms vs dynamic 421 / 337 ms. Internal superseded-byte rewrite only; not GC-candidate deletion, independent crash-cut re-gate, or starvation bound. |
| S3 local conformance | Mac Studio (loopback) | Unchanged v1 | **PASS (HTTP/1.1) / PASS (loopback H2 functional matrix; 6 H1-wire N/A)** | Stock direct HTTP/1.1 suite 245/245; direct h2c and proxied TLS h2 smoke 3/3 each. Adapted TLS 1.3 ALPN `h2` -> h2c proxy suite 218 pass / 0 fail / 27 skipped (521 streams/replies on both legs). Native HTTP/2 matrix ([`h2-matrix`](h2-matrix/README.md)) maps all 27 skipped cases in both direct `h2c` and proxied TLS 1.3 ALPN `h2 -> h2c` (40/40 streams reconciled, 0 session errors, 0 GOAWAYs): **21/21 direct native H2 equivalents PASS**, **6/27 `Transfer-Encoding`/chunked cases explicitly N/A on HTTP/2 wire** (RFC 9113 §8.2.2, not counted as stock passes), plus **10/10 separately counted mapped native H2 invariants PASS** (streamed DATA without `content-length`, pre-body `411`, client-API `transfer-encoding` refusal, short `END_STREAM` `PROTOCOL_ERROR`, session reuse). Combined loopback H2: **239/245** stock assertions passed, **6/245** N/A on H2 wire, **0 failed**. No malformed-frame probing, production proxy, or capacity sign-off. |
| S3 integrated Rust client cleartext (`5d55f895`) | Mac Studio (loopback) | Unchanged v1 | **PASS (cleartext) / BLOCKED (stock TLS private-CA)** | Unmodified `ssync` CLI direct HTTP/1.1 48/48 byte-exact (6.57 MiB, 8 jobs; 46/46 HTTP/1.1 conns); public `ssync-net` `phase3_real` 2/2, direct h2c & h2c->h2c proxy 192/192 byte-exact (7.14 MiB, 142/142 streams), `RetryRemote` `RST_STREAM` 3/3, `--enable-limits` pressure + `UploadAdmission` recovery PASS. **BLOCKED** on disposable TLS h2 proxy (stock client hardcodes `RootCerts::WebPki`, alert 46, 0 streams). |
| S3 integrated Rust client TLS (`a5e0d5f5`, **test-trust build**) | Mac Studio (loopback TLS 1.3 proxy -> h2c upstream) | Unchanged v1 (default-off test-only client feature) | **PASS (test-trust build) / BLOCKED (stock-WebPKI binary)** | Real `ssync` CLI + `net_probe` built with default-off `test-trust-root` patch (`RootCerts::Specific`, fail-closed) through disposable 3-tier PKI proxy: 10/10 trust/identity controls PASS (controls 1–2 re-confirm unmodified stock binary rejects private CA); 2-device concurrent upload+download 96/96 byte-exact (`13,133,952 B`, 0 mismatches) in both `tls-h2` (ALPN `h2`, max 15 in-flight over 2 conns, 407/407 streams) and `tls-h1` (ALPN `http/1.1`, 85 handshakes, 407/407 streams); `--enable-limits` 429 pressure + recovery PASS in both modes. **Not a stock-binary, public-CA, production-proxy, or LAN claim.** |

Sources: [software gates](software-gates-3e29cc7.txt),
[native storage reports](storagequal-3e29cc7/README.md),
[S1 packed-micro ABBA re-gate](S1_MICRO_ABBA_3E29CC7.md),
[preserved transport handoff](linuxtransport/README.md),
[TLS h2 conformance log and fixture](h2-conformance/README.md),
[native H2 27-case matrix](h2-matrix/README.md),
[integrated Rust client transport evidence](client-transport/README.md), and
[integrated Rust client TLS test-trust evidence](client-transport-tls/README.md).

## Independent audit of `docs/evidence/client-transport-tls` (`d1ffbce`)

Reviewed prior to integrating `d1ffbce:docs/evidence/client-transport-tls/` onto `176b0fd`:

1. **Sanitizer & artifact integrity — PASS (2 minor non-blocking notes)**:
   - Every SHA-256 hash in `versions.txt` matches the committed `Cargo.lock`, `test_trust_root.patch`, `proxy_tls.mjs`, `run.py`, and `176b0fd` `net_probe.rs`.
   - Zero private keys, PEM certificates, bearer tokens, passwords, or vault recovery keys appear in any committed file (all 6 `ssync init` recovery keys are `<recovery-key-redacted>`); zero `/tmp/sqtls.*` or `/Users/` paths appear in any captured log; all sockets bind `127.0.0.1:0`.
   - Minor notes (preserved verbatim to keep `versions.txt` hashes intact): `run.py:36` defines a CLI-overridable `DEFAULT_CLIENT_REPO` local path (matching `client-transport/run.py:27`); `README.md:7-8` says `../client-transport/README.md` is not on the branch (now present after consolidation on `176b0fd`).
2. **Trace counts — PASS (1 minor wording note)**:
   - **Controls**: all 7 `tls-reject` cases show `exit=1`, `tls_handshakes_ok=0`, `tls_client_errors=4` (1 initial + 3 `RetryRemote` attempts), `downstream_requests=0`, `upstream_streams=0`, `replies=0`. Both `accept` cases (8, 10) show `exit=0`, `tls_handshakes_ok=2`, `downstream_requests=3 == upstream_streams=3 == replies=3` (`GET:2 PUT:1`, `200:2 201:1`). `no-dial` (9) shows `exit=1`, `0` TLS attempts.
   - **Workloads (`tls-h2`, `tls-h1`)**: both restore 96/96 files (`13,133,952 B`, 0 mismatches); `server_stats` confirms `blob_count=96`, `blob_bytes=13,138,368` (exact `+46 B/blob` framing); proxy counts reconcile identically: `downstream_requests=407 == upstream_streams=407 == replies=407`, `GET:306 + PUT:97 + POST:4 = 407`, `200:306 + 201:101 = 407`, `request_bytes=13,157,477`, `response_bytes=39,467,772`, `0` errors. Wording note: `README.md:74` says "15 h2 sessions, one per CLI process", whereas the workload runs 11 CLI invocations (some commands such as `init` open 2 sessions).
   - **429 pressure**: `tls-h2` methods sum to `75` (`6+68+1`), `upstream_streams=73 == replies=73`, statuses sum to `73` (`6+10+57`), `server_ops` `43+14=57 == proxy 429s`, `net_probe` `3+20+8+1=32`; the 2-request delta (`75 - 73 = 2`) matches `transport_errors=4` (2 upstream + 2 downstream `ERR_HTTP2_STREAM_ERROR`). `tls-h1` reconciles exactly (`73 == 73 == 73`, `6+9+58=73`, `server_ops` `44+14=58`, `net_probe` `2+22+8+0=32`, `transport_errors=0`).
3. **Certificate controls — PASS within test-trust scope (stock-WebPKI gate remains OPEN)**:
   - `test_trust_root.patch` is default-off (`test-trust-root = []`), replaces roots via `RootCerts::new_with_certs`, fails closed on unreadable/empty/non-certificate PEM, and does not alter rustls/webpki chain building, EKU, `basicConstraints`/`pathlen`, validity, or SAN checks.
   - Controls 1–2 confirm stock `a5e0d5f5` rejects the private CA with or without `SSYNC_TEST_TRUST_ROOT_PEM`. Controls 3–7 confirm default WebPKI, wrong root (`rootB`), IP-SAN mismatch, DNS-vs-IP SAN mismatch (`localhost`), and withheld intermediate all fail at handshake (`UNKNOWN_CA` / `BAD_CERTIFICATE`). Control 8 documents expected rustls intermediate-anchor semantics. Out of scope: DNS-SAN positive path, expired/not-yet-valid certs, wrong EKU, TLS 1.2, RSA, OCSP/CRL, mTLS, and stock binary reachability.
4. **429 / GOAWAY interpretation — CONFIRMED server HTTP/2 behavior (not a TLS defect)**:
   - Verified in `crates/ssync-server/src/transport.rs:626-635,728-732` (and unit test `http2_connection_close_header_triggers_graceful_shutdown`): on HTTP/2, any response carrying `Connection: close` (including `429` rate-limited / `upload_busy`) cancels `close_conn` and triggers hyper's two-phase `graceful_shutdown()` (`GOAWAY`), causing `proxy_tls.mjs` to open a new upstream h2c session (`upstream_goaways=9 / 11`).
   - Concurrent h2 streams racing `GOAWAY` can fail with `ERR_HTTP2_STREAM_ERROR` -> `Network("HTTP/2 exchange failed")` (`other_err=1` in `tls-h2`, matching `other_err=7` on direct `h2c` with no proxy in `176b0fd`).
   - **Operational implications for owner decision**: (a) any production reverse proxy in front of `ssync-server` h2c must be verified for upstream `GOAWAY` / `REFUSED_STREAM` handling under `429` pressure, and (b) `ssync-cli` `ImportRetries` retries `Network` errors but not `429 RateLimited`/`upload_busy` (import aborts and requires rerun).

## Remaining gates (pass / fail / blocked, by blocker class)

Blocker classes used below. A gate with two classes needs both cleared.

- **HARDWARE**: needs a venue this host cannot provide (native Linux NVMe or disposable quota hardware, a second host, devices). More software work on the Studio cannot close it.
- **CONTRACT**: the frozen v1 contract forbids or does not define the behavior. Needs an owner-authorized amendment before any implementation or test.
- **DECISION**: the measurement or product fact is in; an owner ruling is outstanding. No amendment is implied unless stated.
- **REVIEW**: needs a reviewer independent of the implementing track.
- **SOFTWARE**: runnable on the Studio now, with no new venue, amendment or ruling.

| Gate | Status | Blocker class | What is known | Closure criteria |
|---|---|---|---|---|
| **S1: native 4.0x loose single PUT** (2,000 fresh 64–128 KiB PUTs) | **FAIL on APFS; not measured on Linux NVMe** | HARDWARE or DECISION | Pinned APFS two-fence bare-metal ceiling is ~1.9–2.3x (server at 85–95% of ceiling), so no compatible design passes on this volume. No authorized native Linux NVMe host is allocated. Not rerun in this round. | Either (a) matched `putbench` ABBA pairs (`>=4.0x` vs `90d9f5a`, 16 workers, counting fresh setup, preserving file/dir fences) on quiet native Linux NVMe, or (b) an owner decision on the S1 wording (`docs/S1_DESIGN_COMPARISON.md` options 1–4; option 4 is additionally CONTRACT), followed by whatever implementation and requalification the authorized contract requires. A ruling alone is not a pass; no exception approved. |
| **S1: packed micro PUT** (4,000 fresh 16–8,192 B PUTs) | **FAIL on APFS: 0/5 pairs; not measured on Linux NVMe** | HARDWARE or DECISION | Five quiet-by-sampling 16-worker ABBA pairs vs `90d9f5a` at exact `3e29cc7`: paired ratios 3.226 / 3.258 / 3.200 / 3.269 / 3.292×, **0/5 at ≥4.0×**, median paired ratio 3.258×, ratio of medians 3.231×, 10/10 runs exit 0 with 6/6 integrity. [Exact-SHA re-gate](S1_MICRO_ABBA_3E29CC7.md). | A separate gate from the loose row: different object class, storage path and result, and neither result stands in for the other. Unchanged 4.0× criterion not met. Requires a passing native Linux NVMe run of the same five-pair protocol, or an explicit owner decision naming the micro class followed by any authorized implementation and requalification. The documented options 1–4 were written for the loose gate; a ruling alone is not a pass. |
| **S4: GC-candidate compaction** | **BLOCKED** | CONTRACT | Frozen v1 is report-only (`409 sweep_disabled`); `gc.compaction_reclaim=NOT_IMPLEMENTED`. This is also the sole reason the S2 scale runs exit 3. | Contract owner must authorize a protocol amendment with explicit sweep/seal authority before implementation, deletion tests, and restart/crash integrity verification. |
| **S4: independent reclaim integrity & ops** | **PASS (software) / OPEN (HARDWARE)** | HARDWARE | Independent software cutpoint audit & fenced-tail regression (`19/19`) plus `r`/`p`/`c` loopback checks pass ([`S4_INDEPENDENT_3E29CC7.md`](S4_INDEPENDENT_3E29CC7.md)). | HARDWARE: native Linux scale latency/starvation verification. Abrupt power-loss testing is outside Phase 3 scope. Unrecorded committed damage still uses verified backup restore. |
| **Offline deployment & dual-kernel lock gate (`deploy/test-offline.py`)** | **FAIL on Mac+VM bind; PASS on Linux-only ext4 volume** | HARDWARE or DECISION | Linux-only container runner + disposable ext4 Docker volume passes all sections with `control.sock` enabled; Mac host + Docker Desktop VM fails fast at `wait_for_container_ready` on VirtioFS `control.sock` `EINVAL` (`os error 22`). | Provide a shared filesystem supporting owner-only Unix sockets and the required distinct host/container kernels, then pass the lock test; a native Linux host/container shares a kernel and cannot alone prove dual-kernel coverage. Owner must decide how to address the Mac+Docker Desktop bind-mount failure without silently waiving it. Non-mocked `launchctl` also remains unverified in this suite. |
| **Native durability: `crash.power_loss`** | **NOT REQUIRED / NOT RUN** | OWNER SCOPE | UPS and graceful shutdown are the deployment model. Historical harness status: `crash.power_loss=NOT_IMPLEMENTED`. | No power-cut test or fault-injection substitute is requested. No claim of hard-power-loss durability. |
| **Mounted quota / full filesystem** | **BLOCKED** | HARDWARE | No disposable mounted ext4/XFS quota partition allocated. | Exercise real non-root `EDQUOT`/`ENOSPC` (blocks and inodes) during writes and restart/recovery on disposable native ext4/XFS (see runbook below). Injected `EDQUOT` and Docker tmpfs do not qualify. |
| **Native Linux filesystem behavior** | **Preflight only** | HARDWARE | The [Linux container preflight](linux-preflight-087b036/README.md) compiles, lints and runs the suite on Linux as root and uid 10001. It ran on an overlay2 layer inside the Docker VM. | Not a gate closure and not a substitute for any HARDWARE row above. Native ext4/XFS runs per the runbook. |
| **S3: stock-client TLS trust** | **BLOCKED** | DECISION | Unmodified client hardcodes `RootCerts::WebPki` and rejects a private CA (alert 46, 0 streams). The passing TLS evidence uses a default-off test-only trust patch. | Owner chooses: public-CA certificate on the deployment endpoint, or an approved client trust feature (a client change, outside this server ledger). Then rerun the TLS workloads with the stock binary. |
| **S3: production proxy and LAN** | **BLOCKED** | DECISION + HARDWARE | No production reverse proxy is named; the evidence uses a disposable Node proxy on loopback. Server sends `GOAWAY` after any HTTP/2 response carrying `Connection: close`, including `429`. | Owner names the proxy and configuration; exercise it across HTTP/1.1, TLS H2 and h2c; verify upstream `429 -> GOAWAY` / `REFUSED_STREAM` handling; run representative LAN concurrency/pressure/capacity (second host). |
| **S3: native HTTP/2 conformance (loopback functional)** | **PASS (loopback functional; 6 H1-wire N/A)** | Closed (loopback software scope) | Adapted TLS h2 suite 218 pass / 0 fail / 27 skipped + native H2 matrix (`h2c` & `tls-h2`): 21/21 direct H2 equivalents pass, 6/27 `Transfer-Encoding` cases N/A on H2 wire (RFC 9113 §8.2.2, not counted as passes), 10/10 separately counted mapped native H2 invariants pass ([`h2-matrix`](h2-matrix/README.md)). | Loopback functional coverage closed for `3e29cc7`; production proxy, `429 -> GOAWAY`, and LAN remain tracked in the S3 production proxy row above. |
| **Q1/S2: integrated LAN scale, chaos & platforms** | **BLOCKED** | HARDWARE | Requires Studio + Mac LAN, Mac FSEvents/daemon/SwiftPM/Xcode, iOS Simulator + arm64 Device Release, Android `ssync-api36` AVD + `w4-scan.py`. | Complete 100k–500k small files `>=5,000 files/s`, 10–50 GB kill/resume/restore, 1% delta `<2%` wire, checkpoint join, focus preemption, constant memory, zero plaintext, and all platform marker gates. |
| **Q2 and release** | **OPEN (post-Q1)** | REVIEW + DECISION | Requires independent cross-track reviewers after Q1. | Independent protocol/security, concurrency/recovery, and platform reviews with zero unresolved MUST-FIX/SHOULD-FIX, followed by explicit human landing/deployment approval. |

### Remaining runnable protocol/software gates on Studio

The Linux container preflight and the full workspace sweep from the previous list are now recorded above. The S2, S4-crash, S4-reclaim, S1-micro and h2c items listed as runnable in `docs/S1_DESIGN_COMPARISON.md` have also been run at `3e29cc7`; rerunning any of them on this host would duplicate recorded evidence and cannot change a gate.

These previously listed items are completed, not new runnable gates:

1. **Native HTTP/2 matrix**: 218 prior stock assertions + 21 direct equivalents = **239/245** stock-equivalent passes; six H1 transfer-coding cases are N/A, not passes. The matrix separately passes ten additional H2 invariants in each of h2c and proxied TLS-h2, with zero failures, session errors or GOAWAYs. See [`h2-matrix/README.md`](h2-matrix/README.md); this is loopback functional evidence, not production proxy qualification.
2. **Offline readiness and deployment**: readiness 5/5 on Mac and Linux; Linux-only ext4 deployment passes; Mac host + Docker Desktop VirtioFS bind fails on `control.sock` EINVAL. The latter and dual-kernel lock venue remain open. See `software-gates-3e29cc7.txt` §6–7.
3. **Independent S4 software audit**: completed at `3119ed0`, with 19/19 lifecycle tests ([`S4_INDEPENDENT_3E29CC7.md`](S4_INDEPENDENT_3E29CC7.md)); Linux scale/starvation remains open; native power-loss testing is not required.

No further server qualification gate above is established as runnable here without its stated operator decision or venue. Do not repeat these qualified slices as a substitute.

### Independent work beyond the server ledger

The original plan's C1–C6 and A1–A2 remain separate from server qualification. Inspection of client `0e367039` (not a client qualification) identifies the following prioritized, independent work:

1. **C1/C4 rate-limit behavior:** `ssync-writer/src/transport.rs` uses `RetryRemote`; `ssync-net/src/retry.rs` retries only `Network`, not `RateLimited`. Design and test bounded `Retry-After` handling for safe reads and immutable uploads without replaying committing POSTs; verify ambiguous prior outcomes and cancellation. This is local software work, not a production-proxy gate pass.
2. **A1 durable exports and large folder ingestion:** client `android/PHASE3_MATRIX.md` identifies missing resumable SAF exports, a directory export scheduler and 100k/500k bounded ingestion evidence. Define the Core/FFI destination and restart contract, then implement and test; user-selected outputs are plaintext by design. No assumption of completed scale qualification.
3. **A2 focus and thumbnails:** the same matrix says thumbnail fetch is per node; implement bounded batch consumers and focus tier/fairness behavior, with independent Core/FFI tests before device preemption verification.
4. **C2/C4 compression and delta:** Android's matrix records controls unavailable and negotiated writer, unlinkability and wire-savings unqualified. Audit current Core implementation and add focused tests or implementation where missing; the 1% delta wire gate still needs the Q1 venue.

Android build/unit preparation is host-swappable, but exact-pair device qualification requires a private rootable API 36 AVD, supplied `w4-scan.py`, pinned disposable peer and isolation as described in client `scripts/README.md`; its runner uninstalls both test packages. Do not claim it runnable without confirming those prerequisites. C3 checkpoint performance, C4 transfer scaling and C6 folder sync also retain their original acceptance criteria; inspect existing exact-SHA evidence before selecting further tests. Cross-repo `PROTOCOL.md` matched byte-for-byte against client `0e367039` at this integration check, not a substitute for contract review.

Available but unable to close any gate, so not recommended: `crates/ssync-storage-q1/run-linux.sh` (repeats the S2/S4 scenarios on a Docker-VM volume, a non-qualifying venue) and `qualification/s4qual8/run-power.sh` (userspace flush-cutpoint model; the power-loss row excludes userspace flush injection). Neither tool's pinned builder image was found on this host.

### Decisions required from the owner

1. **S1 loose**: pick among `docs/S1_DESIGN_COMPARISON.md` options 1–4, or allocate a native Linux NVMe host. The APFS result is final for this volume.
2. **S1 micro**: rule on the 0/5 result separately. Say whether the loose ruling extends to the packed micro class or whether micro waits for Linux NVMe. The 4.0× threshold is unchanged and no exception exists.
3. **GC compaction**: authorize or decline the sweep/seal contract amendment. Until then S2 scale runs keep exiting 3 for this reason alone.
4. **Client TLS trust**: public-CA certificate or an approved client trust feature.
5. **Production proxy**: name it, so the `429 -> GOAWAY` behavior can be tested against it. Related client behavior already flagged above: `ImportRetries` does not retry `429`.
6. **Hardware**: disposable native Linux NVMe (ext4/XFS, quota) and the Q1 LAN/device set. No power-cut venue is required.
7. **Offline venue**: provide a shared host/container filesystem supporting owner-only Unix sockets and the required distinct host/container kernels; a Linux-only volume pass does not close that gate. Any alternative requires an explicit contract/venue decision, not an implicit waiver.
8. **Reviewers and release**: assign independent Q2 reviewers after Q1 and explicitly approve landing and deployment only after all gates pass. The independent S4 software audit is already complete.
9. **Candidate**: `studio/phase3-qualification-candidate` integrates `fe853f4` and `7badb2b` with history; its runtime remains pinned to `3e29cc7`, with a test-only S4 regression. Topic publication is not main landing or deployment approval. Any subsequent runtime change requires requalification against its exact SHA; no gate is waived.

## Safe runbook for owner-provisioned disposable Linux NVMe, power-loss, and quota gates

> **Safety invariants (mandatory before running any command below):**
> 1. Run **only** on an owner-provisioned **disposable** physical NVMe host/partition/LV. Never target a host root filesystem, production volume, shared checkout, or VM/Docker virtual disk.
> 2. Verify physical NVMe backing and filesystem type before writing:
>    ```bash
>    lsblk -d -o NAME,MODEL,TRAN,ROTA,SIZE
>    findmnt -T "$MOUNT" -o TARGET,SOURCE,FSTYPE,OPTIONS
>    sudo nvme list
>    ```
>    Require `TRAN=nvme`, `ROTA=0`, native `ext4` or `xfs`, and a quiet host (`uptime`, baseline `fsync` p50/p99).
> 3. Export exact immutable archives (`git archive 3e29cc7` and `90d9f5a`), record `Cargo.lock` and binary SHA-256s, use `umask 077`, and keep `--work` paths short (`< 80 B`, e.g. `/mnt/ssync-qual/r1`) so `<data_dir>/control.sock` stays well below `SUN_LEN`.

### 1. Native Linux NVMe S1 / S2 / S4-reclaim qualification

```bash
# Build exact 3e29cc7 release binaries (no s1-overlap-diag)
cargo build --release --locked --no-default-features -p ssync-server -p ssync-storage-q1
SRV="$(realpath target/release/ssync-server)"
Q1="$(realpath target/release/ssync-storage-q1)"

# S2 batch scale: 5 quiet runs (gate: >= 5,000 acked obj/s, 15/15 integrity; exit 3 until GC contract)
for i in 1 2 3 4 5; do
  "$Q1" --server "$SRV" --work "$MOUNT/s2-$i" --report "$OUT/s2-$i.json" \
    scale --objects 100000 --batch 1024 --concurrency 8
done

# S4 internal reclaim under concurrent batch + single-PUT load (gate: exit 0, 9/9 integrity, latency bounds)
"$Q1" --server "$SRV" --work "$MOUNT/rec-1" --report "$OUT/rec-1.json" reclaim
"$Q1" --server "$SRV" --work "$MOUNT/rec-2" --report "$OUT/rec-2.json" \
  reclaim --bg-put-writers 2 --bg-put-probe

# S1 loose single PUT (2,000 fresh 64-128 KiB PUTs, 16 workers, >= 4.0x vs 90d9f5a)
# and S1 packed micro PUT (4,000 fresh 16-8,192 B PUTs, 16 workers, 5 ABBA pairs vs 90d9f5a):
# run the pinned putbench driver alternating 90d9f5a and 3e29cc7 on fresh "$MOUNT/s1-*" dirs,
# preserving file+directory fences and counting fresh setup.
```

### 2. Historical reference only — native power-loss durability (`crash.power_loss`)

**Out of scope. Do not execute this procedure for Phase 3.**

- **Venue**: disposable physical NVMe `ext4` (`data=ordered,barrier=1`) with either `dm-flakey` (`drop_writes` / flush-order drop on a dedicated disposable LV/partition) or real switched-PDU / IPMI hard power cut; plus a disposable Mac with physical power cut for native APFS sign-off.
- **Required scenarios**:
  1. Concurrent `blobs/batch` + single `PUT` + log appends during active `dm-flakey` write-drop / hard power cut (repeat across multiple cut timings).
  2. Active S4 reclaim cutpoints: (a) reservation/copy before switch, (b) switch boundary, (c) retired leftovers after switch.
- **Verification after remount / reboot**:
  1. Run filesystem check (`sudo e2fsck -fn "$DEV"` on ext4) and capture journal-replay dmesg lines.
  2. Restart `ssync-server` on the same `--data-dir` (must start cleanly without data loss).
  3. Run `ssync-server verify --data-dir "$DATA"` (must report zero corrupt/missing blobs, valid pack/journal/namespace state).
  4. Re-read every acknowledged blob and log record byte-for-byte against client/driver manifests, and confirm every in-flight unknown write cleanly reconciles on retry.

### 3. Real mounted quota and full-filesystem (`EDQUOT` / `ENOSPC`)

- **Venue**: disposable native `ext4` (mounted with `usrquota,grpquota` or `prjquota`) or `xfs` (mounted with `uquota,pquota`), running `ssync-server` under a **non-root** UID (e.g. `ssync-qual`, UID 10001; never `root`).
- **Setup & execution**:
  ```bash
  # Example (ext4): set tight hard/soft block and inode limits for non-root UID on disposable $MOUNT
  sudo setquota -u ssync-qual 65536 65536 1000 1000 "$MOUNT"
  # Example (XFS):
  # sudo xfs_quota -x -c "limit -u bsoft=64m bhard=64m isoft=1000 ihard=1000 ssync-qual" "$MOUNT"

  # Start ssync-server as ssync-qual with --data-dir "$MOUNT/data" --enable-limits --ops-stats
  # 1) Exhaust byte/block quota (EDQUOT), then separately exhaust inode quota (EDQUOT),
  #    and repeat on a small dedicated disposable partition for raw ENOSPC.
  # 2) Confirm writes return HTTP 507 insufficient_storage with no partial/corrupt publication.
  # 3) Confirm existing acknowledged blobs/log remain readable (HTTP 200, byte-exact).
  # 4) Restart ssync-server while still at quota/full limit; confirm non-destructive recovery
  #    and contract-compliant control-socket degradation/rebind.
  # 5) Run `ssync-server verify --data-dir "$MOUNT/data"` -> clean.
  # 6) Raise/clear quota and confirm new writes are re-admitted and byte-exact.
  ```

References: [S1 workload and design comparison](../S1_DESIGN_COMPARISON.md),
[pack storage and release restrictions](../PACK_STORAGE.md),
[server contract](../SERVER_CONTRACT.md), and [Phase 3 plan](../PHASE3_PLAN.md).
