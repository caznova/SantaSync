# S1: routing 64-128 KiB single PUTs through the existing pack writer

**S1 remains open. Verdict: incompatible without a disk format change.**
Start `eab41e6`. The S1 gate (4.0x at 16 workers against pinned
`90d9f5a0459828ff6a1607a0ca060dccb2b555ed`), durability ordering, request
limits and the production format are unchanged. This change adds tests and
this report only. The bounded loose fence grouping from
[S1_LOOSE_PUT_GROUP_COMMIT.md](S1_LOOSE_PUT_GROUP_COMMIT.md) was not tuned
further.

## Question

The S1 loose corpus is 2,000 objects of 65,536-131,072 bytes. Every object is
at or above the pack bound `MICRO_BLOB = 64 KiB`, so each one takes the loose
path: a staged-file sync, ancestor syncs and a `bb/` sync. Could the existing
durable pack writer, with its shared cohort fence, accept these sizes without
breaking the [pack contract](PACK_STORAGE.md) or the
[server contract](SERVER_CONTRACT.md)?

## Contract assessment

The record header holds a `u32` length, but the bound is part of the disk
format, not a routing knob. Records with a length of 64 KiB or more are
rejected by:

- the writer (`append_inner`), returning `InvalidInput`;
- startup validation (`invalid committed packed blob length`);
- the verify/scrub scan (`invalid packed length`);
- the index parser (`invalid pack index location`);
- the damage ledger parser (`invalid pack damage ledger extent`);
- reclaim copy validation, whose buffer is sized to `MICRO_BLOB`.

`PACK_STORAGE.md`, `SERVER_CONTRACT.md` and `PROTOCOL.md` all document packed
blobs as `< 64 KiB`. A store written with a raised bound is refused by every
pack-aware build that exists today. That was measured below, not inferred.
Packing this corpus therefore needs a versioned format, plus downgrade,
backup/restore, reclaim and quota decisions. That is a human format decision,
so it was not made here.

## Isolated proof (not committed, not a candidate)

An isolated copy of `eab41e6` under `target/s1alt/src-exp` changes one line,
`MICRO_BLOB = 256 KiB`. Nothing else differs. Release binaries:

| Label | Code | Server SHA-256 |
|---|---|---|
| Exp | `eab41e6` with only the bound raised (proof only) | `36169979aad2cd8c53f8efb6f1d8737d9a087c361f58db35858c75b0b759844e` |
| Start | `eab41e6` (byte-identical to the prior `5798477` candidate) | `ca5c697a1835ac22acbd8c7a057a2ce7569d1587c5d67728abe5f3b3db32f784` |
| Pinned | `90d9f5a` | `19e4e08897ac26cc07690c1530f25c022c5f65332d39bb95193ddbea798fa22b` |

Compatibility results (`compat-*.out`):

- A 64-object store written by Exp verified clean with Exp.
- The current `eab41e6` binary refused the same store. `verify` exited 1 with
  `packs: invalid packed length`.
- Starting the current binary on that store also failed: `invalid committed
  packed blob length`.
- Exp started and served the store.

On these results, Exp is a one-way disk format change.

Regression results for Exp under `cargo test -p ssync-server --no-fail-fast`:
**13 failures** (1 unit, 1 interrupt-matrix, 11 server integration). Most of
these fixtures assume a 64 KiB+ blob is a loose file (`NotFound` on
`blobs/aa/bb/<id>`, expected repair/spill `500` got `201`). The interruption
test's partial loose stage never appeared. `verify_compares_the_checked_index_
to_mixed_store_authority` reported `pack index differs from committed records`.
The failures were not triaged one by one. They show that the loose-path
contract tests (repair, spill, bad-mark, kill/restart) would need packed
equivalents before any such change could be qualified.

## Exact pinned 16-worker A/B

Native Mac13,2 arm64, internal APFS NVMe (disk3s5), loopback HTTP/1.1. The
driver is the same `putbench`
(`fcc950f40419e3caaf96a2f478ff47858e1e1b22fb6c5f8a72f79bf36ed5269c`) used for
the previous S1 reports. Settings:

- `--seed 1 --objects 2000 --min-bytes 65536 --max-bytes 131072 --concurrency 16`
- a fresh private short-path directory per run on the same volume;
- a 150-second wall timeout per run;
- run order exp/pinned/start, then start/pinned/exp, then exp/pinned/start.

Only ingestion is timed. No builds or tests ran during the series.

| Round | Label | PUT/s | p50 ms | p99 ms | Max ms | Load1 | F_FULLFSYNC p50 ms | SHA-256 probe ms | Restart ms |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | Exp | 174.33 | 84.87 | 179.41 | 285.43 | 7.83 | 5.276 | 112.9 | 291 |
| 1 | Pinned | 50.34 | 316.33 | 366.08 | 394.25 | 7.13 | 5.149 | 110.7 | 50 |
| 1 | Start | 76.25 | 207.11 | 304.23 | 329.77 | 7.32 | 5.202 | 120.5 | 63 |
| 2 | Start | 77.68 | 203.31 | 295.10 | 349.95 | 7.76 | 5.118 | 117.4 | 59 |
| 2 | Pinned | 50.26 | 316.15 | 390.72 | 406.85 | 6.84 | 5.097 | 114.7 | 52 |
| 2 | Exp | 181.05 | 82.52 | 171.16 | 240.35 | 6.92 | 5.746 | 125.7 | 291 |
| 3 | Exp | 177.89 | 83.11 | 169.13 | 227.29 | 6.70 | 5.210 | 120.6 | 288 |
| 3 | Pinned | 50.68 | 313.21 | 378.82 | 408.01 | 6.53 | 5.152 | 125.0 | 65 |
| 3 | Start | 78.18 | 203.26 | 296.61 | 331.89 | 4.94 | 5.128 | 115.5 | 52 |

- **Exp vs pinned:** 3.46x, 3.60x and 3.51x; 3.53x by medians
  (177.89 / 50.34). **0/3 rounds reached 4.0x.**
- **Exp vs start:** 2.29x by medians. **Start vs pinned:** 1.52-1.55x, which
  matches the earlier reports.
- **Integrity:** all nine runs exited 0 and passed all six driver checks:
  2,000 `201`s, byte-exact GET before and after restart, stats, and offline
  verify with that run's binary. Exp stored 3 pack files and 0 loose files.
  Start and pinned stored 2,000 loose files and 0 packs.
- **Host conditions:** every run met the prior quiet rubric: load1 <= 16;
  fsync and CPU probes <= 1.5x the session minima of 5.097 and 110.7 ms. The
  host was shared, not isolated.
- **Restart:** Exp's restart readback took about 290 ms, against 50-65 ms for
  the loose store. Startup validates every committed record, so it now hashes
  the 195 MB pack. Restart cost grows with packed bytes, which loose blobs do
  not incur.

Raw data is in `target/s1alt/`: `runs.jsonl`, per-run JSON and server logs,
`ab.py`, the build logs and the source trees.

## Measured bottleneck of the packed path

A separate instrumented copy of Exp (`src-prof`, diagnostic only, not part of
the A/B) ran one 2,000-object pass at 169.6 PUT/s
(`profile-exp.server.log`):

| Pack fence phase (serialized under the append gate) | Calls | Mean ms | Median ms |
|---|---:|---:|---:|
| `packs/` directory sync (`fence_pack_locked`) | 344 | 6.83 | 7.43 |
| Segment data `sync_all` | 304 | 5.03 | 4.90 |
| `committed` publish (scratch write + sync + rename + dir sync + readback) | 304 | 13.17 | 13.15 |
| Index block append + sync + readback | 304 | 6.65 | 6.47 |

There were 304 fences for 2,000 records, a mean of 6.6 records per fence
(median 6). Each serialized fence costs about 31.7 ms. That puts the ceiling
at roughly 6.6 / 31.7 ms ≈ 208 PUT/s, or about 4.1x pinned in the best case,
which is consistent with the measured 3.5x. The publish wait per request
averaged 91 ms (median 101 ms).

The writer's per-fence metadata chain dominates: 4 full syncs (`packs/`, data,
`committed` and its directory, index). Payload size does not. So raising the
bound alone would not reliably clear the gate on this host, even if a format
change were approved.

## Viable alternatives (not implemented; each needs explicit review)

1. **Versioned large-record pack class.** Add a new record magic/version and a
   committed header version. Specify downgrade refusal, verify/scrub,
   reclaim buffer sizing, damage ledger, quota/reservation accounting for
   payloads up to 128 KiB, and the restart validation cost. Add packed
   equivalents of the loose repair/spill/kill tests. This is a format decision
   for the owner. The expected gain is about 3.5x pinned, so it would not
   close the gate by itself.
2. **Shorten the serialized pack fence (both micro and this case).** The index
   is derived and not authority. `PACK_STORAGE.md` already accepts a
   checksummed stale-prefix index after a crash, and startup rebuilds it. In
   principle, the index append (about 6.7 ms) could leave the acknowledging
   fence. The `packs/` sync could also be skipped when no namespace entry
   changed since the last fence. Both change the fence sequence documented in
   the pack contract, so they need an integrity review first. Neither was
   applied here.
3. **Loose path.** The prior profile still applies: per request, a staged-file
   sync of about 18 ms plus distinct ancestor and `bb/` syncs. Removing
   any of these changes the documented loose durability contract.

## Validation of this change

- New `packfile::tests::committed_record_at_or_above_the_micro_bound_refuses_without_mutation`
  covers 64 KiB and 128 KiB records. It checks:
  - the writer refuses them;
  - a forged committed record of either size is refused by startup and by the
    verify scan;
  - nothing under `packs/` is mutated.
- New `blobs::tests::single_put_routes_the_s1_loose_corpus_loose_and_below_the_bound_packed`
  checks routing at 65,535 (packed), 65,536 and 131,072 (loose) bytes. All
  three read back byte-exact after reopen, and offline verify of the pack
  passes.
- Both new tests fail against the Exp tree (`new-tests-on-exp.log`).
- `cargo test --offline --locked -p ssync-server`: 502 passed, 0 failed.
- `cargo clippy --offline --locked -p ssync-server --all-targets -- -D warnings`:
  clean. `cargo fmt --check`: clean.

## Limits

This is a short loopback series on one shared host. It does not qualify
sustained or mixed load, LAN, Linux or other filesystems. SIGKILL and clean
restarts keep the OS cache, so nothing here validates power-loss durability,
torn writes or device flush reordering. The Exp binary is a measurement
instrument, not a candidate.
