# S1: bounded loose PUT ancestor group commit

**S1 remains open.** This follow-up starts at `947f2d1`, using the
[loose PUT profile](S1_LOOSE_PUT_PROFILE.md) and the
[server contract](SERVER_CONTRACT.md). The throughput gate remains **4.0x at
16 workers** against `90d9f5a0459828ff6a1607a0ca060dccb2b555ed`. The Phase 3
plan's streaming-hash optimization does not replace the contract's on-disk
validation requirement.

## Design

- The first observation of a shard, or a changed shard entry, joins a
  `blobs/` fence cohort after creating/checking `aa/`. Admission closes at 16
  participants or as soon as the first participant is ready to fence. Creating
  or checking `bb/` and syncing `aa/` supplies the collection window; there is
  no sleep, dedicated worker, or inode/descriptor held for the cohort. Later
  cohorts can fence independently. The admission mutex is not held over I/O.
- A successful cohort fence can be reused for its participating `aa/` entries
  in this process, under the existing shard publication lock. A receipt checks
  the shard's device/inode and a pre-fence snapshot of the root's device, inode,
  size and change time. A fresh `mkdir`, any different root snapshot, or a
  different shard inode forces a fresh fence. The root check is conservative:
  creating another shard can invalidate receipts even though the other entries
  are still durable. Neither an errored root fence nor a failed leaf
  preparation creates a receipt. There are 256 receipt slots and no on-disk
  cache. Restart starts with no receipts. This uses the server's exclusive
  store ownership; metadata checks are not a guarantee against arbitrary live
  namespace changes by a separate process.
- There is still a staged-file sync followed by staged hash readback and a
  staging version check. For a new or repaired loose blob, both ancestor
  requirements pass before installation; the installed file is read back and
  the destination `bb/` is synced before publishing/indexing the result. No
  `aa/` or `bb/` fence is cached. Existing-blob validation, damage handling,
  both journal barriers, auth/GC publication guards and reply ordering remain
  unchanged. Micro pack cohorts and their fences are unchanged. No protocol,
  on-disk format, request limit or performance threshold was lowered.

## Validation

- Unit coverage: cohort cap and late admission, independent progress while a
  root fence stalls, shared `StorageFull` and retries, leader leaf failure
  without stranding a follower, receipt reuse and invalidation on live shard
  replacement, destination re-fencing, idempotent retry and fresh fencing on
  reopen.
- The loose PUT interruption test kills a server during a 16-PUT burst after
  observing at least eight `201`s, with a separate partially staged loose PUT.
  It requires byte-exact recovery of every observed success, permits either
  outcome for a fully sent PUT with a lost reply, and verifies retry status,
  staging cleanup, and byte-exact readback after restart. It does not pin the
  kill to an exact fence instruction. The staged-byte flip probe returned
  `PUT=500`, `GET=404`.
- `cargo test --offline --locked -p ssync-server`: 500 passed, including
  the interruption matrix. The targeted loose-root and loose-kill runs also
  passed. `cargo clippy --offline --locked -p ssync-server --all-targets --
  -D warnings` passed after removing an unnecessary cast in the cohort test.

## Comparable 16-worker runs

Native Mac13,2 arm64, internal APFS NVMe, HTTP/1.1 loopback. Same pinned
`putbench` (`fcc950f40419e3caaf96a2f478ff47858e1e1b22fb6c5f8a72f79bf36ed5269c`),
fresh private short-path directory on the same volume per run, `--seed 1`,
16 concurrent PUTs over keep-alive, 150-second wall timeout per run. Micro:
4,000 objects of 16-8,192 bytes. Loose: 2,000 objects of 65,536-131,072 bytes.
Only ingestion is timed; fixture generation, GET/readback, offline verify
and clean restart are outside the timer. Run order reverses in round 2. The
start reference is included for loose only because the micro path was not
changed.

| Label | Code | Server SHA-256 |
|---|---|---|
| Candidate | `5798477` (subsequent commit adds tests only) | `ca5c697a1835ac22acbd8c7a057a2ce7569d1587c5d67728abe5f3b3db32f784` |
| Pinned | `90d9f5a` | `19e4e08897ac26cc07690c1530f25c022c5f65332d39bb95193ddbea798fa22b` |
| Start | profiled `30b4642` release; no source diff to `947f2d1` | `dfa2b06716d3a07c0c9b378bd6ff4c099db2d1fe9a406587b4ab97ffcf4b6f27` |

| Round | Workload | Label | PUT/s | p50 ms | p99 ms | Max ms | Load1 | F_FULLFSYNC p50 ms | SHA-256 probe ms |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|
| 1 | Micro | Candidate | 204.17 | 73.68 | 149.29 | 244.51 | 12.09 | 5.263 | 112.1 |
| 1 | Micro | Pinned | 52.09 | 303.86 | 387.84 | 423.45 | 9.73 | 5.190 | 114.9 |
| 1 | Loose | Candidate | 75.33 | 210.28 | 303.88 | 355.40 | 5.72 | 5.179 | 126.4 |
| 1 | Loose | Pinned | 48.10 | 331.41 | 400.57 | 422.87 | 5.12 | 5.185 | 128.0 |
| 1 | Loose | Start | 73.39 | 216.95 | 304.17 | 348.97 | 4.77 | 5.205 | 118.5 |
| 2 | Micro | Pinned | 52.24 | 304.09 | 364.14 | 399.68 | 6.13 | 5.221 | 116.4 |
| 2 | Micro | Candidate | 170.64 | 89.53 | 189.50 | 276.19 | 4.66 | 5.233 | 122.9 |
| 2 | Loose | Start | 75.11 | 212.33 | 303.06 | 324.89 | 3.96 | 5.172 | 125.7 |
| 2 | Loose | Pinned | 48.22 | 332.22 | 380.69 | 405.46 | 6.10 | 5.192 | 112.0 |
| 2 | Loose | Candidate | 74.74 | 212.08 | 306.10 | 363.98 | 5.05 | 5.176 | 124.5 |

- **Loose:** medians 75.04 candidate, 48.16 pinned and 74.25 start PUT/s.
  Candidate/pinned was 1.57x and 1.55x (1.56x by medians), 0/2 at 4.0x.
  Candidate/start was +2.65% and -0.50% (+1.05% by medians). This does
  not show a repeatable throughput gain over the start revision.
- **Micro:** medians 187.40 candidate and 52.17 pinned PUT/s. Candidate/pinned
  was 3.92x and 3.27x (3.59x by medians), 0/2 at 4.0x. There was no micro
  comparison against the start revision; this is not attribution of a change
  to micro performance.
- All ten runs exited zero and passed all six driver checks: all fresh PUTs
  returned 201, no failed PUTs, byte-exact GET before and after clean restart,
  matching stats and a clean offline verify. Loose runs used only loose
  storage; micro used pack storage on the candidate, loose on the pinned
  baseline. The load, disk and CPU probes passed the prior quiet rubric
  (load1 <= 16; disk and CPU <= 1.5x the session minima of 5.172 and 112.0
  ms), but the shared host was not isolated. Raw reports, binaries' hashes,
  probes and argv are under `target/s1next/` (`runs.jsonl`, per-run JSON,
  server logs and `ab.py`).

## Limits

Separate staged-file, shard-directory and destination-directory fences
still dominate potential savings. This change is not a throughput sign-off
or a measured improvement warranting rollout on performance grounds. The
short loopback runs do not qualify sustained or mixed load, LAN, Linux, or
other filesystems. SIGKILL retains the OS cache; neither these tests nor this
benchmark validate power-loss durability, torn writes, filesystem journal
replay, or device flush loss/reordering.
