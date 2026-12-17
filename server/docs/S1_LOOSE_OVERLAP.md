# S1: loose PUT flush overlap and serialization bottleneck

**S1 remains open.** Starting revision: `5621438` (`studio/s1-compatible`).
Durability fences, fence ordering, readbacks, request limits, the 64 KiB
`MICRO_BLOB` pack bound, on-disk format, and the 4.0x S1 gate against pinned
`90d9f5a0459828ff6a1607a0ca060dccb2b555ed` are all preserved unchanged.

## Instrumentation (separate from timing builds)

Diagnostic tracing is gated behind an opt-in Cargo feature
(`--features s1-overlap-diag`, default off) in
`crates/ssync-server/src/overlap_diag.rs` and built in an isolated target
directory (`target/s1-overlap-diag`). Timing builds omit the feature and
compile zero instrumentation code into `target/s1-overlap-clean` (and
`target/s1-overlap-cand` for the A/B candidate).

When `SSYNC_OVERLAP_TRACE=<path>` is set on the diagnostic build, each loose
PUT records monotonic `(t0_ns, t1_ns)` spans and active in-flight concurrency
for every phase (`put_total`, `reserve`, `upload_temp`, `stage_write`,
`stage_sync`, `stage_verify`, `queue_wait`, `shard_lock_wait`, `aa_sync`,
`root_sync`, `root_turn_wait`, `persist`, `installed_verify`, `leaf_sync`,
`pack_fence`) and dumps JSONL on clean server shutdown (skipping empty
restart-readback runs).

## 1 / 4 / 16-worker measurements on APFS (`/dev/disk3s5`)

Exact fresh-shard `putbench` driver (`fcc950f40419e3caaf96a2f478ff47858e1e1b22fb6c5f8a72f79bf36ed5269c`),
2,000 objects, 65,536–131,072 bytes, `--seed 1`, fresh `/private/tmp` work dir
on `/dev/disk3s5` per run. All runs exited 0 and passed all six driver checks
(2,000 HTTP 201s, byte-exact GET before and after clean restart, matching
stats, clean offline `verify`, 2,000 loose files, 0 pack files).

### Clean (uninstrumented) `5621438` timing

| Workers | PUT/s | Scaling vs 1w | p50 ms | p99 ms | Pre-run `F_FULLFSYNC` p50 ms |
|---:|---:|---:|---:|---:|---:|
| 1 | 49.85 | 1.00x | 19.74 | 28.93 | 5.166 |
| 4 | 59.04 | 1.18x | 67.54 | 95.65 | 5.154 |
| 16 | 76.28 | 1.53x | 207.89 | 298.93 | 5.170 |

### Instrumented `5621438` overlap trace (`s1-overlap-diag`)

| Workers | PUT/s | Syncs/PUT | Syncs/s | Mean sync spacing (ms) | Overlap (active) | Sync busy frac | Completions <0.5 ms apart |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 50.28 | 3.708 | 186.44 | 5.364 | 1.000 | 0.8281 | 17.1% |
| 4 | 64.85 | 3.497 | 226.78 | 4.410 | 2.441 | 0.9911 | 21.8% |
| 16 | 87.56 | 3.325 | 291.22 | 3.434 | 4.144 | 0.9986 | 40.7% |

### Per-phase mean latency breakdown (ms) across 1 / 4 / 16 workers

| Phase | 1w mean ms | 4w mean ms | 16w mean ms | 16w sum (s) | 16w / 1w |
|---|---:|---:|---:|---:|---:|
| `upload_temp` (`tmp/` create+link+unlink) | 0.973 | 7.671 | 41.863 | 83.73 | 43.0x |
| `stage_write` (write 64–128 KiB to `tmp/`) | 0.779 | 11.801 | 49.391 | 98.78 | 63.4x |
| `stage_sync` (`F_FULLFSYNC` stage file) | 5.566 | 12.917 | 19.148 | 38.30 | 3.4x |
| `stage_verify` (open+read `tmp/`) | 0.264 | 0.435 | 11.286 | 22.57 | 42.8x |
| `queue_wait` | 0.022 | 0.083 | 0.402 | 0.80 | — |
| `shard_lock_wait` | 0.000 | 0.000 | 0.000 | 0.00 | — |
| `aa_sync` (`F_FULLFSYNC` `aa/`, 1,963x) | 5.265 | 9.866 | 10.637 | 20.88 | 2.0x |
| `root_sync` (`F_FULLFSYNC` `blobs/`, 686x at 16w) | 0.744 | 6.020 | 6.693 | 4.59 | — |
| `root_turn_wait` (771x at 16w) | — | 1.265 | 2.564 | 1.98 | — |
| `persist` (rename `tmp/` → `blobs/aa/bb/`) | 0.319 | 0.962 | 15.555 | 31.11 | 48.8x |
| `installed_verify` (open+read `blobs/aa/bb/`) | 0.185 | 0.165 | 0.175 | 0.35 | 0.95x |
| `leaf_sync` (`F_FULLFSYNC` `bb/`) | 5.194 | 11.600 | 15.356 | 30.71 | 3.0x |
| `pack_fence` | 0.001 | 0.001 | 0.001 | 0.00 | — |
| `put_total` | 19.627 | 61.376 | 182.020 | 364.04 | 9.3x |

## Bottleneck identification: server vs APFS volume serialization

1. **Server-side locking/scheduling is not the bottleneck (<1% of worker time):**
   At 16 workers, `shard_lock_wait` is `0.000 ms` (max `0.017 ms`),
   `pack_fence` is `0.001 ms`, `queue_wait` is `0.402 ms`, `reserve` is
   `0.101 ms`, `installed_verify` is `0.175 ms`, and `root_turn_wait` is
   `1.98 s` out of `364.04 s` total worker-seconds (`0.54%`).

2. **The serialized bottleneck is APFS volume-wide transaction commit and
   `F_FULLFSYNC` serialization on `/dev/disk3s5`.** To separate server code
   from APFS kernel behavior, we ran a bare-metal multi-threaded `F_FULLFSYNC`
   probe (`docs/evidence/s1-overlap/apfs-isolation-probe.json`) on
   `/private/tmp` (`/dev/disk3s5`) with 240 items (720 `F_FULLFSYNC` calls)
   across 1, 4, and 16 threads:

| Bare-metal APFS probe (zero server code) | 1w syncs/s (items/s, ov) | 4w syncs/s (items/s, ov) | 16w syncs/s (items/s, ov) | 16w non-sync mean ms |
|---|---:|---:|---:|---:|
| `shared_tmp_3fence` (1 `tmp/`, per-worker `aa/`) | 178.0 (59.3, 0.94) | 247.1 (82.4, 3.10) | 309.0 (103.0, 5.04) | 33.14 (p90 72.3) |
| `per_worker_tmp_3fence` (zero shared dirs) | 175.2 (58.4, 0.94) | 238.7 (79.6, 3.16) | 341.5 (113.8, 6.33) | 26.01 (p90 68.6) |
| `pure_file_sync` (zero dir ops, overwrite+sync) | 177.5 (59.2 eq, 0.98) | 278.2 (92.7 eq, 3.81) | 408.6 (136.2 eq, 12.88) | 2.10 (p90 0.40) |

- Even with **zero shared directories** (`per_worker_tmp_3fence`), APFS stalls
  metadata/allocating syscalls (`create`, `write`, `mkdir`, `rename`) from
  `0.31 ms` at 1w to `26.01 ms` mean (`68.6 ms` p90) at 16w while `F_FULLFSYNC`
  commits the volume journal, capping throughput at **341.5 syncs/s**
  (**113.8 items/s** at 3 fences/item).
- Even with **zero directory operations** (`pure_file_sync`), 16 threads peak
  at **408.6 syncs/s** (`2.30x` of 1 thread, `57.6%` of completions clustered
  `<0.5 ms` apart as APFS releases each ~5.1 ms flush batch).
- **S1 gate math on this volume:** At the pinned baseline rate of
  `43.6–48.6 PUT/s`, the 4.0x gate requires `174–194 PUT/s`, which at the
  fresh-shard 3-fence floor requires **`523–583 F_FULLFSYNC/s`** — exceeding
  even `pure_file_sync` (`408.6 syncs/s`) by 28–43%.

## Compatible fix tested and A/B verdict (reverted)

Because `stage_write` accounted for `49.39 ms` mean (`98.78 s` sum) at 16w and
a bare-metal APFS probe showed coalescing `16 x 8 KiB` writes into `1 x write`
reduced write stall `7.1x` (`87.0 ms` → `12.2 ms`, `+15%` items/s in
isolation), we tested a contract-compatible **128 KiB bounded write-coalescing
buffer** on `UploadTemp` (flushing immediately on `Poll::Pending` so stalled
partial stages still reach `tmp/` on disk, and writing the tail inside
`UploadTemp::finish` before `sync_all`).

- **Regression validation:** Passed a new multi-chunk/hash-mismatch unit test,
  all 10 `loose_` unit tests, `loose_put_kill_preserves_acknowledged_bytes_and_retries`,
  and `cargo clippy --offline --locked -p ssync-server --all-targets -- -D warnings`.
- **2-round reversed-order interleaved A/B** (`docs/evidence/s1-overlap/ab.jsonl`,
  16 workers, 2,000 fresh loose objects, all 6 runs exited 0 with all 6 checks
  passing):

| Round | Order | Candidate PUT/s | Baseline `5621438` PUT/s | Pinned `90d9f5a` PUT/s | Cand/Base | Cand/Pinned |
|---:|---|---:|---:|---:|---:|---:|
| 1 | cand → base → pin | 67.27 (5.44 ms probe) | 68.48 (5.20 ms probe) | 44.08 (5.16 ms probe) | 0.982x | 1.526x |
| 2 | pin → base → cand | 76.22 (5.16 ms probe) | 65.79 (5.94 ms probe) | 43.59 (5.17 ms probe) | 1.159x | 1.749x |

- **Verdict:** Not a repeatable win (`-1.8%` in round 1, `+15.9%` in round 2
  confounded by a `5.94 ms` baseline `F_FULLFSYNC` probe), and `0/2` toward
  4.0x. Reducing per-chunk write calls shifts wait time to `upload_temp` /
  `persist` under the same APFS volume transaction ceiling. The write-buffer
  change was therefore **reverted**, leaving production code unchanged from
  `5621438` and retaining only the opt-in `s1-overlap-diag` feature and
  evidence.

## Verification of the instrumentation change

- The feature-off view of `blobs.rs`, `blobs/batch.rs` and `lib.rs` is
  byte-identical to `5621438` once the gated items are removed; the one
  ungated restructure found in the uncommitted diff (`Fence { loose, pack }`)
  was gated before committing, and `cargo fmt` was applied. `Cargo.toml` gains
  only `[features] s1-overlap-diag = []`. No write-buffer code remains.
- `cargo clippy --offline --locked -p ssync-server --all-targets -- -D
  warnings`: clean with and without the feature.
- `cargo test --offline --locked -p ssync-server`: 504 passed, 0 failed. With
  `--features s1-overlap-diag` the `loose_` subset passes, and a run with
  `SSYNC_OVERLAP_TRACE` set writes JSONL spans on clean shutdown.
- Release binaries are not byte-reproducible across the edit (inserted lines
  shift the locations embedded in panic messages), so the recorded clean
  binary `a109b8a6...` remains the timing reference and the source comparison
  is the production-unchanged evidence.

## Evidence files

- `docs/evidence/s1-overlap/runs.jsonl`: 1/4/16-worker diagnostic and clean
  `5621438` run records with pre-run load and `F_FULLFSYNC` probes.
- `docs/evidence/s1-overlap/diag-c{1,4,16}-n2000.overlap.json`: full overlap,
  active-sync histogram, completion-gap, and per-phase latency summaries.
- `docs/evidence/s1-overlap/apfs-probe.json` and
  `docs/evidence/s1-overlap/apfs-isolation-probe.json`: bare-metal APFS
  `F_FULLFSYNC` overlap and directory-isolation probes on `/dev/disk3s5`.
- `docs/evidence/s1-overlap/ab.jsonl` and `ab-r{1,2}-*.putbench.json`:
  2-round interleaved A/B reports and binary SHA-256 hashes.
- `docs/evidence/s1-overlap/groupfence.rs`, `apfs-group-fence-probe.jsonl` and
  `apfs-precreation-cost.jsonl`: the bare-metal probes behind
  [S1_DESIGN_COMPARISON.md](S1_DESIGN_COMPARISON.md).
