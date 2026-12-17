# S1: standalone 64-128 KiB PUT profile

**S1 is not signed off.** Scope: standalone loose PUTs, 16 workers, loopback
HTTP/1.1. The S1 threshold remains **4.0x** the pinned pre-S1 baseline.

## Diagnosis and change

Starting point: `ab6c9f77a342dd8e3bb08ba3eff250e1f22eacdd`. Its release
binary was byte-identical to the `ddaa149` binary in the prior
`task_reclaim/target/nb` evidence. The prior loose PUT series (2,000 objects,
five pairs) passed integrity in all ten runs, but the median rates were
68.7 vs 47.7 PUT/s (1.44x), and 0/5 pairs met 4.0x. A 512-object reproduction
on the same host and workload distribution measured 71.9 vs 44.9 PUT/s
(1.60x), with all six driver checks passing on each binary.

The leading hypothesis was filesystem fence cost, rather than journal worker
serialization, hash/readback CPU, or reservation overhead. An instrumented
`ab6c9f7` release build (separate from the timed comparison) measured these
elapsed times under 512 fresh loose PUTs at 16 workers. Phases include wait
and scheduling time, so they are not pure device service times:

| Phase | Samples | Mean ms | Median ms |
|---|---:|---:|---:|
| Staged file sync | 512 | 18.602 | 17.659 |
| Staging readback | 512 | 1.504 | 0.170 |
| Ensure `aa` and sync `blobs/` | 512 | 12.362 | 11.468 |
| Ensure `bb` and sync `aa/` | 512 | 12.709 | 11.678 |
| Installed readback | 512 | 0.134 | 0.126 |
| Sync `bb/` | 512 | 12.068 | 11.429 |
| Journal barrier | 1,024 | 0.040 | 0.034 |
| Reservation | 512 | 0.018 | 0.016 |

First checkpoint `7cce222f0592092e983f73aafab7286ab38b1863` coalesced the
shared `blobs/` parent sync behind a single fence gate. That version was a
throughput regression: 50.12 PUT/s median, vs 69.74 for `ab6c9f7` (-28.1%)
and 52.29 for the pinned baseline (0.96x). Its three ratios vs pinned were
1.09x, 0.94x and 1.02x, and all nine runs passed integrity. The separate
512-PUT trace counted 272 `blobs/` syncs instead of 512, but each caller
spent 33.960 ms mean in the root fence (31.605 ms median), vs 12.362 ms
mean for mkdir/check plus root sync on `ab6c9f7`. The shared gate moved
work into queueing rather than reducing request time.

The follow-up `30b464248cd46a185fbb6781827be14856a118a8` uses a publisher's
existing `aa/` sync as the collection window. A publisher enters after
creating or checking `aa/`. The first participant to complete its leaf
preparation closes admission before opening `blobs/` to sync it. A later
arrival can start a new turn without waiting for an earlier root sync. No
confirmation cache or intentional collection delay is used. Failed syncs
are shared by that turn only and must be retried. The staging file sync,
wire hash, staging and installed readbacks, distinct `aa/` and `bb/` fences,
and journal/auth/GC publication checks are retained. Both ancestor syncs
succeed before installation. Storage placement, file format, request limits
and thresholds are unchanged. In particular, the parent fsync moves after
`aa/` fsync but before installation; a crash before both can leave empty
directories but cannot acknowledge a blob relying on those names.

The deterministic regression originally went red on the unmodified code.
The updated test holds one root sync open, makes the next cohort reach its
own fence independently, and checks a shared `StorageFull` rejects both
publishers before either can install. It retries the failed requests with
preexisting `aa/` directories and counts fresh fences. It also removes the
fence executor's `aa/` and checks its own failure does not strand the other
publisher. Both builds passed all 497 server Rust tests with
`cargo test --offline --locked -p ssync-server`, including existing
covering-fence, corrupt retry, cancellation and restart tests. The existing
`review15_blob_staging.py` fault probe also passed on the refined release:
a staged-byte flip produced PUT 500 and GET 404.

A separate instrumented 512-PUT run on the refined build counted 179 root
syncs (65.0% fewer than the unmodified trace). The root fence wait was
16.871 ms mean (14.890 ms median), down from 33.960 ms in the checkpoint
but not lower than the original mkdir/check plus root sync. Staging file
sync still averaged 18.230 ms and leaf sync 11.991 ms. These instrumented
runs are diagnostic only, not part of the rate comparison. The phase
trace and totals are in `target/s1/profile-refined.server.log` and
`target/s1/profile-refined.out`.

## Bounded comparison

Same `putbench` binary from `task_reclaim/target/nb` (SHA-256
`fcc950f40419e3caaf96a2f478ff47858e1e1b22fb6c5f8a72f79bf36ed5269c`).
Mac13,2 (M1 Ultra, Darwin arm64, internal APFS NVMe); fresh private short-path
directory per run on the same volume; 2,000 unique deterministic objects,
`--seed 1 --objects 2000 --min-bytes 65536 --max-bytes 131072 --concurrency 16`.
No injected load. One aborted follow-up launch copied the instrumented
checkpoint executable from a shared Cargo target directory; that launch was
excluded and the follow-up was rebuilt in an isolated target directory.
The driver times only ingestion, over keep-alive connections;
fixture generation, full GET readback, offline verify and restart are outside
that clock. Each run has a 150-second wall timeout. The initial three
rounds alternate checkpoint/pinned/before and before/pinned/checkpoint.
The follow-up uses two rounds: refined/pinned/before and
before/pinned/refined.

| Label | Revision | Server SHA-256 |
|---|---|---|
| Pinned | `90d9f5a0459828ff6a1607a0ca060dccb2b555ed` | `19e4e08897ac26cc07690c1530f25c022c5f65332d39bb95193ddbea798fa22b` |
| Before | `ab6c9f7` | `3aa6d901f6e0075b64eefbab00b43fbf3896327032b588757395ca5fc3e6adb5` |
| Checkpoint | `7cce222` | `d61274e28fdde0a9b8da73474c2b45b59a81c47bc64319999061d9dd4b154ea1` |
| Refined | `30b4642` | `dfa2b06716d3a07c0c9b378bd6ff4c099db2d1fe9a406587b4ab97ffcf4b6f27` |

| Round | Label | PUT/s | p50 ms | p99 ms | Max ms | Load1 | F_FULLFSYNC p50 ms | SHA-256 probe ms |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| 1 | Refined | 79.72 | 198.74 | 286.97 | 333.72 | 8.16 | 5.186 | 113.2 |
| 1 | Pinned | 48.23 | 328.39 | 411.03 | 428.31 | 8.25 | 6.157 | 139.1 |
| 1 | Before | 72.59 | 218.46 | 322.29 | 354.74 | 7.34 | 6.211 | 112.1 |
| 2 | Before | 68.25 | 226.59 | 405.71 | 543.74 | 6.72 | 5.201 | 111.8 |
| 2 | Pinned | 49.16 | 323.30 | 394.56 | 470.94 | 6.63 | 6.142 | 114.3 |
| 2 | Refined | 75.87 | 205.24 | 341.64 | 436.25 | 6.86 | 6.176 | 114.0 |

Rates (medians): **77.79 refined / 70.42 before / 48.69 pinned PUT/s**.
Refined/before improved 9.82% and 11.16% in the two rounds (10.47% by
ratio of medians). Refined/pinned was **1.653x and 1.543x** (1.598x by
medians); **0/2** reached 4.0x. All six runs were quiet under the prior
probe rubric (load1 <= 16, disk and CPU probes <= 1.5x their session
minima of 5.186 and 111.8 ms). This is not a host isolation guarantee.

All six runs exited 0 and passed all six driver checks: 2,000 HTTP 201s,
no failed PUTs, 2,000 byte-exact GETs both before and after clean restart,
stats matched 2,000 objects / 195,196,715 bytes, and offline `verify`
reported zero problems. Every run stored 2,000 loose files and zero pack
files. Raw reports, including binary hashes, per-run argv, host probes
and wall times: `target/s1/refined-loose-*.json`, `target/s1/refined.jsonl`;
earlier comparison: `target/s1/ab-loose-*.json`, `target/s1/ab.jsonl`.

## Remaining limits

This is below S1's throughput gate. One file-data sync and per-shard and
per-leaf directory work remain on the loose PUT path. A shared ancestor
fence alone cannot remove those costs. Micro PUTs were not requalified;
the prior micro run cleared the 4.0x gate in only 2/5 pairs. This small
loopback series does not qualify long-running, mixed/reclaim, integrated
LAN or Linux workloads. It checks readback, fault handling and restart,
not device flush loss, torn writes or power-cut durability.
