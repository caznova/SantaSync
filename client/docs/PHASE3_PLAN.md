# sSync Phase 3 Plan

**Status:** Active | **Owner:** `aof` | **Scope:** `sSync-server` and `sSync-client`

**Goal:** Qualify high-throughput storage and transport, vault Format v2, and full Core/CLI, macOS, iOS, and Android parity before first production use.

## 1. Convergence Baseline

Studio Round 33 (`w33`) was cancelled. Wave 0 reused verified Phase 2 baselines rather than waiting for an R33 result:

| Baseline | Verified reference |
|---|---|
| Server Phase 2 and initial `phase3/main` | `sSync-server` `phase3/main` at `90d9f5a`; GC, checkpoint, device credentials/audit, scrub/health, and rate limits |
| Client Phase 2 | `sSync-client` `p2/client30` at `c351821`; `android33` 73/73 PASS, `w4-scan` clean |
| Unified client trunk (`P3-W0B`) | `sSync-client` `phase3/main` at `6cf8dd7`; incorporates `feat/macos-app` (`18cbb3d`) and `feat/ios-app` (`a17e7e4`, Phase 1 R18 `0/0/0`) |

macOS and iOS catch up to the verified Phase 2 core within Phase 3 rather than running a separate Phase 2 release. Phase 1 never goes into production; there is no production dataset to migrate. No merge to `main` or production deployment to CazNas without explicit approval from `aof`.

Zero knowledge and local lock are release invariants: the server gets no keys or plaintext names, paths, or contents; client state is encrypted in SQLCipher 4 under `K_local`; no plaintext preview temp files; lock clears keys and decoded data. See [Vault Format](FORMAT.md) and [Client API](CLIENT_API.md). Every packet and the final integration must pass automated gates and independent reviews with `MUST-FIX = 0` and `SHOULD-FIX = 0`.

## 2. Five-Boss Topology

| Role | Host / session | Ownership |
|---|---|---|
| Server Boss | `studio/469f17e2` | Track S, `sSync-server` |
| Core Boss | Studio, `sSync-client` | Track C, Core/Net/Format/FFI/CLI and shared contracts |
| macOS Boss | `mac/e1a23f44` | Track M, macOS catch-up and parity |
| iOS Boss | `mac/a99c4030` | Track I, iOS catch-up and parity |
| Android Boss | `studio/3bac09a3` | Track A, Android catch-up and parity |

The **Coordinator** (`Studio/6cb075e3`) coordinates cross-host scheduling, integration, and verification across the five tracks; this is not a sixth implementation track. Track Q is jointly qualified across both hosts. Bosses retain ownership when an eligible packet moves hosts.

## 3. Contract Freeze (`P3-W0C`)

- [Wire protocol](PROTOCOL.md): keep `/v1/*` protocol 1 and all Phase 2 contracts; add revision 3 capability discovery, H2/H2C with HTTP/1.1 fallback, `16,781,312`-byte framed blobs, atomic validation for batch upload, and bounded prefix-order batch fetch. Server locking, packing, compaction, and scrub are wire-transparent. Mirror this file byte-for-byte in `sSync-server`.
- [Vault format](FORMAT.md): retain the v1 header, log, and encrypted checkpoint contract (and v1 writer limits of 128,000 chunks / 500 GiB / 4 MiB plaintext record); add v2 chunks, bounded adaptive Zstd (skipping already-compressed media, archives, and stream-heavy PDFs), adaptive 4/8/16 MiB defaults with a 131,072-chunk v2 writer cap and 6 MiB v2 record plaintext cap (preserving exact 1 TiB / 2 TiB binary tier maxima within the unchanged 8 MiB wire record limit), and opt-in same-file delta (`>= 8 MiB`) with encrypted local fingerprints.
- [Client API](CLIENT_API.md): shared bulk/resumable transfer engine, focus priority, bandwidth/schedule enforcement, and continuous/selective folder sync without relaxing lock or privacy invariants.
- This packet's client scope is those three docs and this plan. Server-side mirroring and server contract updates belong to the Server Boss; verify protocol byte equality before cross-repo integration.

## 4. Work Packets and Acceptance Gates

`ANY` is host-swappable (protocol/Rust/Core/CLI). Studio runs Linux crash/ext4 and Android AVD gates (`ssync-api36` plus `w4-scan.py`); Android unit/build prep is swappable. Mac runs SwiftPM/Xcode, Simulator, and iOS Device Release gates; macOS daemon/NFS development scope (`P3-M1`/`P3-M2`) is retained separately, with no M12 Finder/NFS mount release gate. Each row inherits the release invariants in §1.

**Throughput target (advisory; owner decision 2026-12-15).** This replaces the fixed `4x` speedup formerly required by `P3-S1` and `P3-C4`. Good = sustained sSync useful throughput `>= 0.75 × min(measured CazNas disk throughput, measured actual network/LAN throughput)` for the same tested path, direction, units, and comparable workload. Upload uses NAS write and client-to-NAS; download/export uses NAS read and NAS-to-client. Only actual physical measurements count, not nominal specs, local simulation, or an old speedup figure. A missing, nonpositive, or incomparable baseline means not assessed. A below-target or unmeasured result never blocks release, is not a `MUST-FIX` or `SHOULD-FIX`, and is not a sign-off item. There is no M12 Finder/NFS mount release gate (macOS `P3-M1`/`P3-M2` development scope is retained separately). Correctness, recovery, integrity, and resource gates remain mandatory. Prior historical performance measurements, gate labels, and verdicts stand as recorded historical diagnostics (not retroactive PASSes) and are distinct from these active owner criteria.

**Owner scope (2026-12-16).** M11 (Android, functional PASS): pin the app to the fixed peer URL with the exact dynamic port for that run. No OS-level IP enforcement is required; no PF or forwarding. Physical reclamation of GC candidates is deferred to protocol v2, not implemented. v1 remains report-only: sweep returns `409 sweep_disabled` without deleting data. For this release M13B replaces independent L3 IP wire measurement with complete bidirectional `app_tcp_socket_io` (TX + RX) for the overwrite, strictly `<2%` (`<80,000,000` bytes), with byte-exact restore.

### Wave 0: Convergence

| Packet | Depends on | Scope and exit gate |
|---|---|---|
| `P3-W0A` | Verified Phase 2 baselines | Record exact server/client SHAs and Phase 2 Trash/GC/checkpoint contract; reuse verified Android and security results. |
| `P3-W0B` | `P3-W0A` | Merge macOS and iOS into the client trunk from the verified Phase 2 base; workspace tests, zero clippy warnings, SwiftPM and Android build gates. |
| `P3-W0C` | `P3-W0B` | Freeze the four client docs, coordinate the server mirror, and verify protocol byte equality at integration. |

### Wave 1: Server and Core Foundations

| Packet | Depends on | Scope and exit gate |
|---|---|---|
| `P3-S1` | `P3-W0C` | 256 prefix shard locks, streaming BLAKE3 without redundant read-back, verify existing collisions, coalesce directory syncs, and raise the blob cap. Crash and unit gates pass. The fixed `4x` throughput gate (16 concurrent PUT workers on NVMe) is cancelled; upload throughput is advisory under the throughput target above. |
| `P3-S2` | `P3-S1` | Batch upload/fetch and capability advertisement; conformance covers duplicates, zero-publication rejection, caps/truncation, auth and rate limits. At least 5,000 micro-blobs/sec on LAN loopback. |
| `P3-S3` | `P3-W0C` | Dual HTTP/1.1 and H2/H2C listener and socket tuning. Verify multiplexed requests and slowloris/idle limits under both transports. |
| `P3-S4` | `P3-S2` | Crash-safe micro-blob packs, integrated with range/read/missing/fetch, GC inventory and sequential scrub. 100k micro-blobs in at most two packfiles for the benchmark fixture; verify torn-tail recovery, v1 sweep refusal without deletion, and packed/loose scrub. |
| `P3-C1` | `P3-W0C` | Safe TLS reuse, H2/H2C pool, capability negotiation and batch clients. One TLS handshake for 100 requests; verify multiplexing and batch interop on the real server. |
| `P3-C2` | `P3-W0C` | Format v2, adaptive Zstd/chunk size, key slots and privacy helpers. Verify v1/v2 round trips, compression decisions, bounded decoding, and delta re-key at the slot limit. |
| `P3-C3` | `P3-C1` | Fast sync via 4,096-record pages, pipelined fetch/apply, SQL batching, and auto-checkpoint. At least 5x baseline on 100k records, checkpoint join in seconds, and crash-safe resume. |

### Wave 2: Shared Client Engine

| Packet | Depends on | Scope and exit gate |
|---|---|---|
| `P3-C4` | `P3-C1`, `P3-C2`, `P3-C3` | Persistent SQLCipher transfer queue, streaming walk, dual upload lanes, 1,000-op log batching, parallel download prefetch. 100k-file bounded-memory upload, kill/resume without resending completed chunks, and 1% delta under the strict M13B bidirectional socket-byte bound. The fixed `4x` download/export speedup is no longer required; download/export throughput is advisory under the throughput target above. |
| `P3-C5` | `P3-C4` | Focus scheduling for pins, thumbnails and transfers plus bandwidth/schedule policy. Verify that switching A to B mid-flight prioritizes B and retains A's jobs and progress. |
| `P3-C6` | `P3-C4`, `P3-C5` | `FolderSyncEngine`, conflict-safe selective sync and CLI parity (`get --jobs N --resume`, `watch`/`sync-folder`, GC/checkpoint/scrub). Verify add/edit/rename/delete, exclusions, and restart skipping verified completed files. |

### Wave 3: Platform Parity

Catch-up and integration preparation run in parallel now; Phase 3 call-site integration and acceptance still wait for the listed Core dependencies.

| Packet | Depends on | Scope and exit gate |
|---|---|---|
| `P3-M1` | `P3-C4`, `P3-C5` | macOS health/stats, GC preview/confirmation and encrypted retry, checkpoint/bootstrap, Trash, read-only role, persistent transfer and NFS prefetch. Daemon Rust/clippy, SwiftPM, live daemon/NFS and plaintext-temp gates. |
| `P3-M2` | `P3-M1`, `P3-C6` | macOS focus, thumbnail, pin and transfer UI plus FSEvents selective sync and policy settings. SwiftPM, live FSEvents, preemption, lock/wipe gates. |
| `P3-I1` | `P3-C4`, `P3-C5` | iOS equivalents of Phase 2 health/stats, GC, checkpoint, Trash and read-only support, plus persistent transfer and prefetch. SwiftPM Debug/Plain Release, FFI checks, 100% EN/TH parity, arm64 Device Release 12-marker `strings`/`nm` at `0/0`. |
| `P3-I2` | `P3-I1` | iOS focus, thumbnail, pin and transfer UI and Zstd/delta/network/schedule settings. All iOS gates including Simulator integration and XCUITest. |
| `P3-A1` | `P3-C4`, `P3-C5` | Android persistent bulk/resume, prefetch and policy UI, with zero secrets in WorkManager/ForegroundService. Binding contract, unit/integration, lint, full AVD and `w4-scan.py` gates. |
| `P3-A2` | `P3-A1` | Android focus API, two-tier thumbnails and pin/transfer status. UI and AVD preemption tests with clean `w4-scan.py`. |

### Wave 4: Qualification

| Packet | Depends on | Scope and exit gate |
|---|---|---|
| `P3-Q1` | `P3-S4`, `P3-S3`, `P3-C6`, `P3-I2`, `P3-A2` | Studio + Mac scale and chaos: small-file batch upload across exactly 100 data folders (each <= 4,000 files, <= 400,000 total; not mandatory to fill each; replaces 500k while retaining independent 100k gates) plus byte-exact restore, checkpoint joins, max single file 4 GB decimal (`4,000,000,000` bytes, not 4 GiB; replaces 10–50 GB) kill/resume/restore plus 1%-delta overwrite at strictly `<80,000,000` bytes (`<2%`, complete `app_tcp_socket_io` TX + RX) with exact restore, focus preemption, torn append/GC inventory and sweep refusal/scrub, Android `w4-scan.py` and iOS 12-marker gate. Archive performance, memory and zero-plaintext evidence. Transfers use windowed buffers. Checkpoint and join materialize catalog state within encoded-size limits (16 MiB ciphertext, 128 MiB compact rows, 256 MiB join-tail budget), not constant RAM. Direct LAN small-file throughput is optional and informational only, with `1,000 files/s` as a reference; this supersedes the earlier `>= 5,000 files/sec` LAN gate, and a missing or below-reference LAN result never blocks release. Measured throughput against the advisory 75% target above is likewise informational only and is not a release condition. There is no M12 Finder/NFS mount release gate; macOS development scope (`P3-M1`/`P3-M2`) is retained separately and does not reintroduce an M12 Finder/NFS mount gate into Q1. |
| `P3-Q2` | `P3-Q1` | Independent Protocol/Crypto/Storage, Core/Concurrency/Recovery, and Platform UI/FFI/Security reviews. Fix and reverify to written `0 MUST-FIX / 0 SHOULD-FIX` across server, Core/CLI, and all platforms before asking for approval. |

## 5. Claim, Handoff, and Landing

1. Fetch and check both `phase3/main` trunks, this board, and Agent Mail. Claim a packet with host, branch and base SHA before editing; do not overlap owned paths. Keep each packet on `p3/<packet-id>` cut from the relevant integration trunk.
2. Push milestones and send the next host an Agent Mail `HANDOFF` with packet, branch, SHA and remaining gates. The receiving host fetches that branch, verifies the recorded SHA and reruns the relevant checks before continuing. Host-specific gates stay with the capable host.
3. Land to `phase3/main` only after packet gates and independent review; reverify on the integration base, update the row to `DONE(<sha>)`, and notify Agent Mail. Do not land to `main` or deploy without human approval.
4. For any wire contract change, coordinate the counterpart in the same packet and verify both checked-out copies with `cmp sSync-server/docs/PROTOCOL.md sSync-client/docs/PROTOCOL.md`. This board is canonical in the client repo; the server keeps a synced reference.

## 6. Live Status Board

| Packet | Track | Status | Assigned host / evidence |
|---|---|---|---|
| `P3-W0A` | Both | `DONE(90d9f5a/c351821)` | `studio`: verified Phase 2 baselines reused |
| `P3-W0B` | Client | `DONE(6cf8dd7)` | Unified client trunk |
| `P3-W0C` | Contracts | `DONE(pending-commit)` | Client contract freeze; server mirror is a separate integration check |
| `P3-S1` | S | `IN_PROGRESS` | `studio` |
| `P3-S2` | S | `PENDING` | Live batch throughput and integrity PASS (§7); not full packet sign-off. |
| `P3-S3` | S | `IN_PROGRESS` | `studio` |
| `P3-S4` | S | `PENDING` | - |
| `P3-C1` | C | `IN_PROGRESS` | `studio` |
| `P3-C2` | C | `IN_PROGRESS` | `studio` |
| `P3-C3` | C | `PENDING` | - |
| `P3-C4` | C | `PENDING` | - |
| `P3-C5` | C | `PENDING` | - |
| `P3-C6` | C | `PENDING` | - |
| `P3-M1` | M | `IN_PROGRESS` | `mac`: Phase 2 catch-up / prep |
| `P3-M2` | M | `PENDING` | - |
| `P3-I1` | I | `IN_PROGRESS` | `mac`: Phase 2 catch-up / prep |
| `P3-I2` | I | `PENDING` | - |
| `P3-A1` | A | `IN_PROGRESS` | `studio`: Phase 2 catch-up / prep |
| `P3-A2` | A | `PENDING` | - |
| `P3-Q1` | Q | `PENDING` | Studio + Mac |
| `P3-Q2` | Q | `PENDING` | Studio + Mac |

## 7. Current Qualification Notes

- **Release HOLD.** M9 and M11 passed their functional gates. Independent Q2 review and delivery remain open. M12 GUI/Finder/NFS is excluded.
- **M9 iOS Simulator:** Run `035160af` on `434f00c1` with private test changes passed import and fresh restore (both XCTest exits 0; 9/9 files, 22,385,822 bytes, SHA-256 and direct comparison matched). The controller exited 1 after duplicate STOP; cleanup and independent postcheck passed. This is not a release-binary or physical-device result.
- **R65 Android / M11:** `uploadThenFreshRestore` passed on an API 36 AVD against a fixed CazNas endpoint and the run-specific port. Both password and recovery-key restores verified SHA-256 for 5 files in 3 directories (8,700,987 bytes, head 9). The private debug test used base `434f00c1`; cleanup passed. No wire measurement or release APK qualification is implied.
- **R62 Mac and R67 Studio Linux:** Independent LAN runs each imported and restored 100,000 files (63,998,485 bytes) byte-for-byte, joined at trusted checkpoint 101 and passed deep verification, sampled client-state plaintext checks and cleanup. Peak RSS was 356,597,760 bytes on Mac and 230,264,832 bytes on Linux. Transfer buffers are windowed; checkpoint publication and bootstrap materialize catalog state. Peak RSS does not prove constant memory.
- **R68 focus:** Offline queue preemption tests and 21 non-real-peer consumer tests passed; the adapted Core real-peer test passed with checkpoint extensions enabled and clean custody. R82 repeated the external Core check with checkpoint support disabled: three thumbnail and ten pin batches verified dispatch order and retained progress. Neither run spawned a local server.
- **R70 server-store sample:** No synthetic path or content matches in six files (81,292 bytes); all four split-boundary controls detected. This was a fresh sample, not a scan of the deleted scale stores.
- **R72 checkpoint candidate:** Linux repeated the 100,000-file gate with exact restore, trusted join at 101 and deep verification. Checkpoint peak RSS fell from 224,868 to 140,324 KiB. Encoded-size limits bound materialization; catalog memory is not constant.
- **R72 Apple qualification:** Native patch ID `9c611a3d`, full FFI fingerprint `502c3916`. Unsigned arm64 iOS Release: no marker hits in strings or symbols; all 12 controls detected. Simulator: 51 passed, 0 failed, 5 skipped, exported bytes verified. Skips cover real-server and device-protection cases. The CLI build passed; its separate pin script exited 1 on a non-executable dependency file.
- **R79 Android W4:** The isolated API 36 controller passed strict and extensions (73 numbered cases each, plus 4 and 6 standalone gates). Both used the R72 debug pair and replacement scanner `62c43cd5`, not the historical scanner. All 24 snapshot and MediaStore dispositions cleared. Each of the 12 snapshot scans reported the known WorkManager SQLite header; raw exits were nonzero, not blanket clean scans. The interrupted-queue scans passed and positive controls detected the planted marker. Both NAS slots and emulator runtimes were removed.
- **R81 Android SAF:** The upload-only run passed all 11 numbered cases after waiting for grant admission in the test. Four acknowledged uploads survived the process kill without repeats. All four storage and four MediaStore dispositions cleared, including lock, forget and admission cleanup.
- **R80–R82 Android focus:** Seven selectors passed across separate runs on the same R72 app APK: English and Thai priority labels, pin switching, oversized thumbnail fallback, mixed load, browser switching and grid budget. The private test APK used NAS-side response barriers. After isolating writer traffic and fixing barrier delivery, the browser fetched batches of 4, 4 and 2; the grid fetched 4 and 92 without per-item GETs. The R81 mixed-load snapshot failed on the test export. R82 used a per-test temporary export directory; all three snapshots cleared after the tests deleted their temporary vaults (0–3 files, at most 177 bytes per snapshot). These are residue checks only; R79 and R81 SAF provide at-rest content coverage.
- **S2 live batch PASS** (`s2-live-01`, CazNas loopback, `batch_only`): 100,000 acknowledged objects, `21329.316/s` against `≥5,000/s`, integrity `15/15` PASS. Harness exit `3` is solely the separate `gc.compaction_reclaim=NOT_IMPLEMENTED` result, not a throughput or integrity failure. No single-PUT or external LAN result is inferred.
- **Live-08 recovery (PASS — recovery only; separate from 1% delta):** 4 GB decimal (`4,000,000,000` bytes, 954 chunks) upload to a disposable CazNas ext4 server (diagnostic proof-ledger server binary `3f200631`) survived mid-flight `SIGKILL` (`exit -9`) after 4 held chunks (`16,777,216` bytes, indices `0..3`), resumed cleanly to `4,000,000,000` bytes without resending completed chunks, restored byte-exact (`4,000,000,000` bytes, `cmp` exit 0), and passed sealed verification and independent postcheck. This recovery result is separate from R37 1% delta and does not qualify independent L3 IP wire proof or native ext4 power-loss durability.
- **R37 1% delta — PASS under the 2026-12-16 release criterion:** The run overwrote `40,000,000` bytes at offset `3,355,443,200` on a 4 GB decimal baseline. Complete bidirectional `app_tcp_socket_io`: `41,963,122` TX + `21,949` RX = `41,985,071` bytes, strictly `<80,000,000` (`<2%`); both streams closed, no pending streams or handles. All `4,000,000,000` bytes restored byte-exact to the edited file. Kill/resume was tested separately in Live-08.
  - **Original wire verdict unchanged:** `application_only: PASS`, `local_observation_only`; independent L3 IP wire bytes were not measured (`unqualified` / `complete_unqualified`). Socket I/O replaces L3 for this release only; it does not measure IP headers, fragments or retransmissions.
- **M10 native supervised case (`r1-live-02` — functional/diagnostic PASS; not full acceptance):** Verified native supervised `C1` case (`kind: c1_native_supervised`, non-diagnostic server `5b77a9fc` / binary `9be91191`, client `434f00c1`, test binary `cef1059d`) passed on disposable CazNas ext4 (`verdict: PASS`, `passed: 1`, `failed: 0`, `test_rc: 0`, `server_rc: 0`, `elapsed_s: 12.3`) with jailed server/test isolation, verified binary hashes before/after, and clean root/non-root/independent namespace and teardown postchecks (`owned_pids_alive: 0`, `leftover: 0`, `indep_private_ns_live: 0`, `secret_scan_clean: true`). `r1-live-02` is scoped `diagnostic_only: not acceptance evidence, not authorization` (functional verification, not full release acceptance).
- **M13C live CazNas ext4 runs (functional/diagnostic PASS vs. full acceptance; diagnostic 100k vs. non-diagnostic 2 files):**
  - **Diagnostic 2-file smoke (`nas-41` run `947590daf4fd4e9c552f4c6d4039f14d` — PASS, diagnostic server):** Non-diagnostic client `ssync` (`f8facbaf`, base `434f00c1`, `strict_h2c: true`) against diagnostic server `ssync-server` (`8883d556`, base `5b77a9fc`, `diag-http-version`) passed (`overall_exit=0`, `total_s: 2.158`, `2` files / `535` bytes, `blob_batch`, checkpoint `seq: 2`, graceful restart + `trusted_at_head` join, byte-exact restore, `client_verify_deep` `bad_files: 0`, server `offline_verify` `problems: 0`, `transport_proof: server_request_end_http_version` with all client requests `h2`, clean postcheck/teardown). Functional smoke on a diagnostic binary only; not full acceptance.
  - **Diagnostic 100k-file scale run (`scale-bind-46` run `953489356cf41ca05f8071133fa8cbdb` — PASS, diagnostic server):** Same non-diagnostic client `ssync` (`f8facbaf`, `jobs: 4`, `strict_h2c: true`) against diagnostic server `ssync-server` (`8883d556`, `diag-http-version`) passed `100,000` distinct files across `100` directories (`1,000` files/dir, `63,998,485` bytes; `overall_exit=0`, `total_s: 287.362`; `import` `46.158 s` via `6,250` `blob_batch` `h2` requests and `0` `blob_put`, `max_rss_kib: 74352`; checkpoint `seq: 101` in `24.257 s`; graceful restart + `trusted_at_head` join in `6.406 s`; `get` restore in `156.986 s`, byte-exact `restore_compare`; `client_verify_deep` `100,000` files / `bad_files: 0`; server `offline_verify` `problems: 0`; server `data_dir` compacted into `6` files; `transport_proof: server_request_end_http_version` with all client requests `h2`, `h1_requests: 0`, `audit_dropped_total: 0`; `teardown_clean: true`, `postcheck_clean: true`, postcheck `load1: 4.36` > `4.0` noted). Diagnostic-binary loopback 100k evidence only; does **not** by itself constitute full non-diagnostic M13A/Q1 acceptance.
  - **Non-diagnostic 2-file smoke (`normal-bind-47` run `59707583b79f3ce44d19808b8855d28b` — PASS, non-diagnostic server, no HTTP version proof):** Non-diagnostic client `ssync` (`f8facbaf`, `strict_h2c: true`) against non-diagnostic server `ssync-server` (`9be91191`, base `5b77a9fc`, `feature: null`) passed (`overall_exit=0`, `total_s: 2.035`, `2` files / `535` bytes, `blob_batch`, checkpoint `seq: 2`, graceful restart + `trusted_at_head` join, byte-exact restore, `client_verify_deep` `bad_files: 0`, server `offline_verify` `problems: 0`, `audit_dropped_total: 0`, clean postcheck/teardown). **No server-side HTTP version proof** is established (`transport_proof: null`; non-diagnostic server audit omits `http_version`). Functional 2-file smoke only; does **not** constitute full 100k/M13A or full release acceptance.
