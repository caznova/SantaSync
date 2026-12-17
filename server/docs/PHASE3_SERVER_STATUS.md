# Phase 3 server convergence status

The approved directive in `PHASE3_PLAN.md` is a planning snapshot, not a completion claim.

**HOLD. Integrity re-gate pending; operationally NOT QUALIFIED.** Independent
Gate 11 reviewed `p3/s4joined11`
(`5841aeba4e12113964aef6d35d62f51302962a4d`); see
`~/work/ssync-server-work/s4-independent11.md`. Gate 10's reclaim entry race
and conflicting-repair publication defect were closed before that review.
Gate 11 Probe 11A then exposed a concurrent-append crash layout that restart
refused. The implementation follow-up in `p3/s4joined12` adds a durable target
reservation to distinguish the reclaim copy from the concurrent live tail, and
moves reclaim work to a store-owned maintenance thread. This candidate still
needs an independent integrity re-gate on that fix; code and happy-path tests
are not a passed integrity gate. See `PACK_STORAGE.md` for the cut and recovery
rules. A source and store-level recheck on `6010eda`
(`evidence/S4_REGATE_6010EDA.md`) found Probe 11A resolved and fixed one
further reservation defect (a row gap after a failed first append of a
rotation, refused at the next start); it ran no listener, process-kill, native
or latency case, so the gate below stays open for those.

Both single PUT and micro-blob batch fences can request internal reclaim. The
Gate 11 256 MiB VM run measured a 735.2 ms rewrite and 53.7 ms maximum
overlapping upload before the maintenance-thread follow-up; those measurements
do not qualify the new implementation. The Gate 11 triggering batch paid
synchronous rewrite cost, which this follow-up moves off the acknowledging
path but does not establish native latency or starvation bounds. The
`p3/s4check12` stats fixture follow-up is incorporated; its test isolation does
not qualify pack lifecycle behavior. Exact integration SHA, checks and exits:
`~/work/ssync-server-work/s4joined12.md`.

## Server implementation against the plan

| Packet | Present in the integrated server | Not signed off |
|---|---|---|
| S1 | 256 prefix shards, grouped loose publication, standalone micro-PUT pack cohorts, and the 16,781,312-byte framing ceiling. Disk-backed stages retain integrity read-back; in-memory micro-staging avoids that disk pass. | Native crash durability. The 16-worker 4x comparison against the S1 baseline is no longer a release threshold (owner decision below). |
| S2 | Revision 3 discovery, framed batch upload/fetch and their size, atomic-validation, authorization and admission rules. Live batch throughput and integrity passed (see below). | Representative LAN throughput and integrated client exercise. |
| S3 | HTTP/1.1 and prior-knowledge h2c on one listener, window/socket tuning, idle and slowloris controls. Both v1 discovery routes advertise `h2`; the managed health reply is unchanged. | TLS/ALPN through the deployment proxy and integrated client interop and capacity. |
| S4 | Micro-blob packing, read/fetch/range, scrub, torn-tail recovery and internal superseded-damage reclaim. Tests cover reopening with a reclaim copy and concurrent upload tail. The report-only GC path fences each mark page once before counting it. | Independent integrity re-gate of the current candidate and native durability. |

The plan's packet status board is a starting snapshot. Neither implementation
nor local test coverage marks these packets `DONE`.

## Native benchmark evidence (`ddaa149`, Mac Studio APFS NVMe)

> **Historical record vs. active owner criteria:** The measurements, gate labels (`>= 4.0x`, `>= 5,000/s`), and `FAIL` verdicts below and in `S1_*` are preserved historical `ddaa149` loopback benchmark records evaluated under prior criteria. They are **not** retroactive PASSes and are distinct from the current active owner criteria in `## Active owner gate decisions` below (fixed `4x` withdrawn; advisory `75%` target requires physical CazNas disk and actual LAN measurements; direct LAN small-file throughput is optional/informational only).

Persisted session in `target/nb/evidence` (`session.log`, `runs.jsonl`, `summary.json`, `tables.md`; 37 runs on `Mac13,2` Apple M1 Ultra 20c / 128 GB, internal `APPLE SSD AP4096R` APFS, `rustc 1.94.1`, loopback HTTP/1.1 synthetic opaque objects, fresh `0700` workdir per run):

- **Candidate binary**: `ssync-server-ddaa149` (`ddaa149`, SHA-256 `3aa6d901f6e0075b...`).
- **S1 baseline binary**: `ssync-server-s1base-90d9f5a` (`90d9f5a`, SHA-256 `19e4e08897ac26cc...`).
- **Host baseline probes**: quietest `F_FULLFSYNC` p50 `5.174 ms`, 256 MiB single-thread SHA-256 `111.9 ms`. Four early S1 runs were flagged `CONTENDED` (`s1-micro-base-2` load1 17.0, `s1-micro-cand-2` fsync 15.9 ms, `s1-loose-base-2` fsync 9.6 ms, `s1-loose-cand-3` fsync 10.4 ms) due to concurrent host VM/test activity.

| Suite | Runs / exit | Result | Key metrics & failures |
|---|---|---|---|
| S1 single-PUT micro (`16..8192 B`, 4,000 obj, 16w, ABBA, gate `>= 4.0x`) | 5 pairs / `exit 0` | **FAIL (2/5 pairs `>= 4.0x`)** | Integrity `10/10 PASS`. Candidate median `160.7/s` (quiet `167.7/s`) vs baseline `45.0/s` (quiet `41.2/s`); median ratio `3.57x` (quiet `4.07x`). Pair ratios: `5.56x` (quiet), `1.63x` (contended), `5.65x` (quiet), `3.07x` (quiet), `3.21x` (quiet). |
| S1 single-PUT loose (`64..128 KiB`, 2,000 obj, 16w, ABBA, gate `>= 4.0x`) | 5 pairs / `exit 0` | **FAIL (0/5 pairs `>= 4.0x`)** | Integrity `10/10 PASS`. Candidate median `68.7/s` (quiet `70.9/s`) vs baseline `47.7/s` (quiet `48.0/s`); median ratio `1.44x` (quiet `1.48x`). Pair ratios: `2.10x`, `2.12x` (contended), `1.27x` (contended), `1.42x`, `1.40x`. |
| S2 batch scale (`blobs/batch x1024`, 8c, 100k micro, gate `>= 5,000/s`) | 5 runs / `exit 3` | **PASS (throughput + 15/15 integrity)** | Quiet `5/5`. `10,831.7 / 10,894.2 / 10,960.4 obj/s` (min/med/max, `42.4–42.9 MiB/s`), req p50 `712.3–735.1 ms`, p99 `940.7–1009.6 ms`. `exit 3` solely from `gc.compaction_reclaim=NOT_IMPLEMENTED`. |
| S2 single-PUT scale (16c, 20k micro) | 3 runs / `exit 3` | **FAIL (`throughput.target`) / 15/15 integrity** | Quiet `3/3`. `151.9 / 156.0 / 156.5 obj/s` (`0.6 MiB/s`), req p50 `96.0–97.9 ms`, p99 `202.4–210.9 ms`. Fails harness 5,000/s batch target (`0/3`) and `gc.compaction_reclaim=NOT_IMPLEMENTED`; no separate single-PUT absolute target is defined. |
| Reclaim default load (2 batch writers x16 / 20 ms, 2 readers; ~98.6 MiB seg) | 5 runs / `exit 0` | **PASS (9/9 integrity + latency gates)** | Quiet `5/5`. Rewrite `649.1 / 821.7 / 863.8 ms`; max overlapping upload `193.0 / 250.8 / 300.7 ms` (bound `1000 ms`, 18–24 overlapping writes); crossing trigger PUT `52.3 / 79.6 / 165.1 ms` (dynamic bound `316–585 ms` vs slowest prior repair `88.5–178.4 ms`); max overlapping read `5.0–72.2 ms`. |
| Reclaim putload (`--bg-put-writers 2 --bg-put-probe`) | 3 initial / `exit 1`; 3 rerun / `exit 0` | **Initial FAIL (`SUN_LEN`); Rerun PASS (9/9 integrity + latency gates)** | Initial 3 runs exited in `0.2s` (`os error 2`) because `work_dir` (87 B) + `/data/control.sock` (18 B) = 105 B > macOS 103 B `SUN_LEN`; server exited after `listening on`. Corrected bounded reruns (`reclaim-putload-rerun-{1,2,3}` on private `0700` short-path storage on the same APFS volume, `control.sock` 43 B, quiet host): rewrite `827.1 / 878.2 / 914.6 ms`; max overlapping upload `430.7 / 754.2 / 824.9 ms` (bound `1000 ms`, 37–40 writes; pre-rewrite p99 `570.9–670.1 ms`); concurrent single-PUT during rewrite p50 `92.3–97.9 ms`, max `212.6–245.8 ms`; crossing trigger PUT `133.3 / 164.2 / 195.3 ms` (dynamic bounds `356 / 314 / 303 ms`); max overlapping read `197.1–267.8 ms`. |
| Crash (`crash-20`, 20 SIGKILL rounds, `--batch 64 --concurrency 4`) | 1 run / `exit 3` | **PASS (6/6 integrity) / `power_loss=NOT_IMPLEMENTED`** | Quiet. 20 kills, 0 failed restarts, 0 missing acked, 0 byte mismatches, 27,328 blobs (`224,646,010 B`) verified clean, pack bytes exact (`226,613,626 B`). |

**Measurement limits**: loopback HTTP/1.1 synthetic objects only (not LAN, TLS/H2, or integrated clients); shared host had foreign contention on 4 early S1 runs; `crash.power_loss` (SIGKILL keeps OS page cache) and `gc.compaction_reclaim` remain `NOT_IMPLEMENTED`; `ssync-server` binds `<data_dir>/control.sock` after printing `listening on`, so deep data paths (`>= 86 B` on macOS) fail `SUN_LEN` (`103 B`); under combined batch+PUT reclaim load, max overlapping upload reached `824.9 ms` (`82.5%` of the `1000 ms` bound).

The [S1 loose PUT profile](S1_LOOSE_PUT_PROFILE.md) diagnoses the 16-worker
bottleneck. The [bounded ancestor group-commit follow-up](S1_LOOSE_PUT_GROUP_COMMIT.md)
measures it again against the same pinned baseline. It does not close the S1 gate.
The [pack writer assessment](S1_PACK_WRITER_ASSESSMENT.md) finds that packing
64-128 KiB single PUTs is a disk-format change: current builds refuse such stores.
An isolated proof measured 3.53x pinned (0/3 at 4.0x), bounded by the serialized
pack fence. The [in-shard staging check](S1_LOOSE_SHARD_STAGING.md) finds that
staging a loose PUT inside its final shard conflicts with the contract's
`tmp/`-only crash cleanup and would remove no fence; it instead gives the
`aa/` fence a validated in-process receipt, which helps only stores whose
leaves already exist. The [loose PUT overlap trace](S1_LOOSE_OVERLAP.md)
attributes the remaining cost to APFS volume-journal serialization rather than
server locks (shard lock wait 0.000 ms at 16 workers; 291 syncs/s against a
408 syncs/s bare-metal `F_FULLFSYNC` ceiling), and a reverted write-coalescing
A/B did not move it. The [S1 design comparison](S1_DESIGN_COMPARISON.md)
measures the two remaining designs against the contract on the pinned volume: a
bounded multi-file fence through the SDK-declared `fsync_volume_np` (a 42-60 ms
whole-volume checkpoint; 117 items/s bare-metal at 16 workers, 1.23x the
two-fence contract floor) and durable preparation of all 65,536 leaves before
the first PUT (4.0 s on a fresh store, net -2% on the 2,000-PUT gate workload,
asymptote 1.8x). Under the contract the bare-metal ceiling on this host is
96-101 items/s, 1.9-2.3x pinned, and the server is at 85-95% of it; the loose
single-PUT gate is not reachable here without a contract amendment. Decision
options are listed there; none was implemented.

## Gates still open

- Independent integrity re-gate of the integrated reservation/maintenance-thread fix: the source trace and in-process crash cuts are recorded in `evidence/S4_REGATE_6010EDA.md`; real process-kill/native crash recovery beside a concurrent reclaim and latency/starvation behavior remain unmeasured on the current candidate. No approved operator repair for unrecorded committed damage beyond verified backup restore.
- Native ext4 hardware flush loss/reordering, torn sectors and journal replay; native APFS power-cut durability; mounted ext4/XFS quotas (native block/inode `EDQUOT` and recovery evidence remain open; by owner decision, the separate raw-`ENOSPC` / 10% free-space threshold volume-fill exercise is superseded by source review only). Docker tmpfs, injected EDQUOT and process kills do not qualify native quota/durability. `crash.power_loss` is `NOT_IMPLEMENTED`.
- Integrated S3 HTTP/1.1, H2 and H2C interop and pressure/capacity; native Mac durability. M12 Finder/NFS mount development remains separate from release qualification.
- Independent Q2 cross-track security/readiness review with zero unresolved MUSTFIX/SHOULDFIX. No landing or deployment approval.

## Active owner gate decisions

- **P3-Q1 direct LAN small-file throughput (optional / informational):** Direct LAN small-file throughput measurement is OPTIONAL and informational only, with `1,000 files/s` as a reference (superseding both the earlier `≥5,000 files/s` LAN gate and the `1,000 files/s` blocking-threshold topic). Neither a missing LAN measurement nor a result below `1,000 files/s` blocks release. This does not relax the S2 batch loopback target or Q1 correctness gates.
- **10% free-space / raw-`ENOSPC` threshold (source-only review):** By owner decision, the separate raw-`ENOSPC` partition/volume-fill exercise for the `<10%` free-space write refusal threshold is superseded by scoped source review only (`53535387..cc45a1ea`, corrected at `b241a9f`, present in this release branch ancestry). Do not fill a volume or substitute simulated samples; no runtime volume-fill evidence is claimed. Single and batch blob staging reach `reserve_upload`; vault create/update, log append, and checkpoint PUT reach `reserve_write`; managed stage checks staging and records; direct admit and fresh log append check retained publication (with append also checking the log); reads do not require percentage headroom; the unconditional check compares `10 * f_bavail < f_blocks` in `u128` alongside the independent `256 MiB` floor and configurable `1 GiB` warning. Native block/inode `EDQUOT` and recovery evidence on disposable ext4/XFS remain open.
- **No 4x throughput gate; advisory 75% min(measured disk, measured LAN) target (2026-12-15):** By owner decision (aof), the mandatory `≥4x` threshold is withdrawn for both `P3-S1` (16-worker single-PUT micro and loose) and `P3-C4` (client parallel upload and download/export), with no replacement blocking threshold and no NVMe venue required solely to prove 4x. The non-blocking advisory target is sustained sSync useful throughput `>= 0.75 × min(measured CazNas disk throughput, measured actual network/LAN throughput)` for the same tested path, direction, units and comparable workload (upload: NAS write and client→NAS; download/export: NAS read and NAS→client), using actual physical measurements only (not nominal specs, local simulation or old speedup ratios); missing, nonpositive or incomparable baselines are not assessed, and below-target or unmeasured results never block release and are not a MUST-FIX/SHOULD-FIX or sign-off item. Historical S1 measurements, gate labels and `FAIL` verdicts above and in `S1_*` documents stand as historical diagnostics, not a retroactive PASS.
- **Owner scope (2026-12-16).** Physical reclamation of GC candidates is deferred to protocol v2, not implemented. v1 remains report-only: sweep returns `409 sweep_disabled` without deleting data. Internal superseded-damage reclaim is separate. For this release M13B replaces independent L3 IP wire measurement with complete bidirectional `app_tcp_socket_io` (TX + RX) for the overwrite, strictly `<2%` (`<80,000,000` bytes), with byte-exact restore.
- **Release posture:** Remains **HOLD** — no retrospective PASS, no deploy, and no merge to `main`.

## Recent CazNas qualification status

- R70 server-store sample: six files (81,292 bytes), zero synthetic marker hits, four positive controls detected. This does not cover deleted R62/R67 stores.
- R72 Linux 100k passed on client `434f00c1` with checkpoint sources `f0ebea5d` (Core) and `13084872` (Format), source manifest `6108ee6f`, binary `c4207bcb`, run `183a933b`. Catalog allocations are bounded, not constant. For the Apple native patch ID `9c611a3d`, Mac reported unsigned arm64 iOS Release markers 0/0 with all 12 controls detected and Simulator 51 passed, 0 failed, 5 skipped.
- R79 Android W4 strict and extensions: 73 numbered cases passed in each mode on isolated API 36 AVDs against the NAS. All 24 dispositions cleared under the existing policy; the replacement scanner reported WorkManager SQLite headers, not zero raw findings. No production signing or hardware qualification.
- R81 Android SAF passed all 11 numbered cases; four acknowledged uploads were not repeated after process death. R80–R82 covered seven Android focus selectors across isolated runs on the same app APK. Release stays HOLD pending independent review.

- **S2 live batch PASS** (`s2-live-01`, CazNas loopback, `batch_only`): 100,000 acknowledged objects, `21329.316/s` against `≥5,000/s`, integrity `15/15` PASS. Harness exit `3` is solely the separate `gc.compaction_reclaim=NOT_IMPLEMENTED` result, not a throughput or integrity failure. No single-PUT or external LAN result is inferred.
- **Live-08 recovery (PASS — recovery only; separate from 1% delta):** 4 GB decimal (`4,000,000,000` bytes, 954 chunks) upload to a disposable CazNas ext4 server (diagnostic proof-ledger server binary `3f200631`) was interrupted mid-flight by `SIGKILL` (`exit -9`) after 4 held chunks (`16,777,216` bytes, indices `0..3`), resumed cleanly (`before_bytes=16,777,216` → `after_bytes=4,000,000,000` without resending completed chunks), restored byte-exact (`4,000,000,000` bytes, `cmp` exit 0), passed sealed verification, and completed clean teardown and independent postcheck. This recovery result is separate from R37 1% delta and does not qualify independent L3 IP wire proof or native ext4 power-loss durability.
- **R37 1% delta — PASS under the 2026-12-16 release criterion:** The run overwrote `40,000,000` bytes at offset `3,355,443,200` on a 4 GB decimal baseline. Complete bidirectional `app_tcp_socket_io`: `41,963,122` TX + `21,949` RX = `41,985,071` bytes, strictly `<80,000,000` (`<2%`); both streams closed, no pending streams or handles. All `4,000,000,000` bytes restored byte-exact to the edited file. Kill/resume was tested separately in Live-08.
  - **Original wire verdict unchanged:** `application_only: PASS`, `local_observation_only`; independent L3 IP wire bytes were not measured (`unqualified` / `complete_unqualified`). Socket I/O replaces L3 for this release only; it does not measure IP headers, fragments or retransmissions.
- **R62 Mac and R67 Studio independent exact-LAN Q1 (PASS, non-diagnostic server binary `9be91191`):** Each side ran separately against a fixed app URL with the exact dynamic port, no OS IP enforcement, PF or forwarding. Each uploaded and restored `100,000` files / `63,998,485` bytes (same corpus manifest `adee31fd`), checkpoint `seq: 101`, `trusted_at_head` join, deep verification, sampled client-state plaintext checks, clean custody, postcheck and cleanup. Peak client RSS: Mac `356,597,760`, Studio `230,264,832` bytes. Not a combined Mac+Studio run, not an M13A 400,000-file run, and no L3 or throughput claim.
- **R65 Android live (PASS, AVD only):** `RealPeerImportRestoreTest.uploadThenFreshRestore` against a live peer: `OK (1 test)`, `5` files / `3` dirs / `8,700,987` bytes, `head=9`, fresh restore. M11 passed on the emulator with both password and recovery-key restores, the fixed app endpoint and exact dynamic port, and clean postchecks. No PF or forwarding, OS-level IP filtering, physical-device or wire-byte claim.
- **R68 focus (PASS, split):** Live (admitted external checkpoint-enabled server `9be91191`, two runs, custody and cleanup clean; first run's harness filter dropped the line, second `live_ok`): `focus_consumers::real_peer_focus_batch_switch_admitted_external_checkpoint_mode` for live pins/thumbnails batch switching, via a private test-only copy and unchanged product source. Offline only (not live transfers): transfer-queue and export-queue focus-switch preemption plus `21` passing `focus_consumers` tests. R82 separately verified base mode with checkpoint capability absent (3 thumbnail and 10 pin batches). Android focus used a private NAS-side response barrier; mixed load and both thumbnail reruns cleared their W4 scans.
- **Diagnostic recovery, approved delta, GC:** Live-08 recovery and the R37 `41,985,071`-byte `<80,000,000` socket-I/O delta above are the approved evidence; GC-candidate reclamation stays deferred to protocol v2 (v1 `409 sweep_disabled`).
- **M10 native supervised case (`r1-live-02` — functional/diagnostic PASS; not full acceptance):** Verified native supervised `C1` case (`kind: c1_native_supervised`, non-diagnostic server `5b77a9fc` / binary `9be91191`, client `434f00c1`, test binary `cef1059d`) passed on disposable CazNas ext4 (`verdict: PASS`, `passed: 1`, `failed: 0`, `test_rc: 0`, `server_rc: 0`, `elapsed_s: 12.3`) with jailed server/test isolation, verified binary hashes before/after, and clean root/non-root/independent namespace and teardown postchecks (`owned_pids_alive: 0`, `leftover: 0`, `indep_private_ns_live: 0`, `secret_scan_clean: true`). `r1-live-02` is explicitly scoped `diagnostic_only: not acceptance evidence, not authorization` and establishes functional verification rather than full release acceptance.
- **M13C live CazNas ext4 runs (functional/diagnostic PASS vs. full acceptance; diagnostic 100k vs. non-diagnostic 2 files):**
  - **Diagnostic 2-file functional smoke (`nas-41` run `947590daf4fd4e9c552f4c6d4039f14d` — PASS, diagnostic server):** Non-diagnostic client `ssync` (`f8facbaf`, base `434f00c1`, `strict_h2c: true`) against diagnostic server `ssync-server` (`8883d556`, base `5b77a9fc`, feature `diag-http-version`) passed (`overall_exit=0`, `total_s: 2.158`, `2` files / `535` bytes, `1` `blob_batch` / `0` `blob_put`, checkpoint `seq: 2`, graceful restart + `trusted_at_head` join, byte-exact restore, `client_verify_deep` `bad_files: 0`, server `offline_verify` `problems: 0`, `transport_proof: server_request_end_http_version` with all client requests logged `h2`, `h1_requests: 0`, `audit_dropped_total: 0`, clean root/non-root postcheck and teardown). Functional smoke on a diagnostic binary only; not full acceptance.
  - **Diagnostic 100k-file scale run (`scale-bind-46` run `953489356cf41ca05f8071133fa8cbdb` — PASS, diagnostic server):** Same non-diagnostic client `ssync` (`f8facbaf`, `jobs: 4`, `strict_h2c: true`) against diagnostic server `ssync-server` (`8883d556`, `diag-http-version`) passed `100,000` distinct files across `100` directories (`1,000` files/dir, `63,998,485` bytes; `overall_exit=0`, `total_s: 287.362`; `import` `46.158 s` via `6,250` `blob_batch` `h2` requests and `0` `blob_put`, `max_rss_kib: 74352`; checkpoint `seq: 101` in `24.257 s`; graceful restart + `trusted_at_head` join in `6.406 s`; `get` restore in `156.986 s`, byte-exact `restore_compare`; `client_verify_deep` `100,000` files / `bad_files: 0`; server `offline_verify` `problems: 0`; server `data_dir` compacted into `6` files; `transport_proof: server_request_end_http_version` with all client requests logged `h2`, `h1_requests: 0`, `audit_dropped_total: 0`; `teardown_clean: true` and `postcheck_clean: true`, with postcheck `load1: 4.36` > `4.0` noted). Because this 100k run used the diagnostic `diag-http-version` server binary (`8883d556`) on loopback, it is functional/diagnostic 100k evidence and does **not** by itself constitute full non-diagnostic M13A/Q1 acceptance.
  - **Non-diagnostic 2-file functional smoke (`normal-bind-47` run `59707583b79f3ce44d19808b8855d28b` — PASS, non-diagnostic server, no HTTP version proof):** Non-diagnostic client `ssync` (`f8facbaf`, `strict_h2c: true`) against non-diagnostic server `ssync-server` (`9be91191`, base `5b77a9fc`, `feature: null`) passed (`overall_exit=0`, `total_s: 2.035`, `2` files / `535` bytes, `1` `blob_batch` / `0` `blob_put`, checkpoint `seq: 2`, graceful restart + `trusted_at_head` join, byte-exact restore, `client_verify_deep` `bad_files: 0`, server `offline_verify` `problems: 0`, `audit_dropped_total: 0`, clean root/non-root postcheck and teardown). **No server-side HTTP version proof** is established for this run (`transport_proof: null`; the non-diagnostic server audit log omits `http_version`). Because it covers only `2` files without server-side HTTP version proof, it is functional smoke only and does **not** constitute full 100k/M13A or full release acceptance.
