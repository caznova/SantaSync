# S1: remaining loose single-PUT designs against the contract

**S1 remains open. Verdict: the 4.0x loose single-PUT gate is not reachable on
the pinned APFS host under the current contract. The one platform primitive
that could reach it needs a contract amendment and rests on a header comment.**
Start `5621438`. The gate (4.0x at 16 workers against pinned
`90d9f5a0459828ff6a1607a0ca060dccb2b555ed`), durability ordering, request
limits, the 64 KiB pack bound and the on-disk schema are unchanged. Nothing in
the server was modified for this report; two bounded bare-metal probes were
added under `docs/evidence/s1-overlap/`.

The [overlap trace](S1_LOOSE_OVERLAP.md) located the remaining cost in APFS
volume-journal serialization, not in server locks. This report answers the two
designs that remain materially different from the measured knobs, with every
setup cost counted on a truly fresh store, and lists what else can be gated
now. No failed knob was retuned.

## The gate and what the pinned baseline pays

Gate: at least 4.0x the pinned rate, 16 workers, 2,000 fresh loose PUTs of
65,536-131,072 bytes, exact `putbench` driver. Pinned fresh rates measured in
this series: 43.59 and 44.08 PUT/s (two A/B rounds), 48.1-50.7 (eight runs);
three mature rounds gave 43.64, 50.76 and 56.10. The gate therefore needs
174-194 PUT/s at the rates the overlap report uses (43.59-48.60) and 203 at
50.76.

The pinned baseline (`90d9f5a:crates/ssync-server/src/blobs.rs`, `install`)
does per PUT: a staged-file `sync_all` (`F_FULLFSYNC`), then, under one global
publication mutex, the staged read-back, `ensure_child(blobs, aa)` (mkdir plus a
`blobs/` fence), `ensure_child(aa, bb)` (mkdir plus an `aa/` fence), the
rename and a `bb/` fence. That is four `F_FULLFSYNC` per PUT with three
serialized process-wide: a ceiling near 1 / (3 x 5.2 ms + read-back + rename),
about 60 PUT/s, and 43.6-50.8 measured. The current `5621438` pays 3.3 fences
per fresh PUT (stage, `aa/`, `bb/`, a `blobs/` turn 0.34 times), 76-78 PUT/s
fresh and 81-91 on a store whose 65,536 leaves already exist.

## What the contract fixes

`SERVER_CONTRACT.md`: "A blob upload is written to `tmp/`, hashed while
written, `fsync`ed, renamed into place, and the destination directory is
`fsync`ed, before the 2xx is sent. The hash that decides is the hash of the
bytes in the file that gets the blob name, read back after the `fsync`." The
journal rule names the primitives (`F_FULLFSYNC` on macOS, `fdatasync`
elsewhere). The `bb` entry in `aa/` must be durable before the
acknowledgment (`S1_LOOSE_SHARD_STAGING.md`).

So two per-PUT fences are contract text (staged data, destination directory),
and ancestor entries must be durable before the reply. The floor of any
compatible design is **2 fences per PUT plus amortized ancestors**.

## Ceilings on the pinned volume, without server code

Bare-metal probes on `/dev/disk3s5` (Mac13,2, APFS), 240 items of 96 KiB per
cell, same volume as every pinned run. Source and raw records:
`docs/evidence/s1-overlap/groupfence.rs`,
`apfs-group-fence-probe.jsonl`; the prior
`apfs-isolation-probe.json` is repeated for context.

| Items/s at 16 workers | 1w | 4w | 16w | Fences per item |
|---|---:|---:|---:|---:|
| `pure_file_sync` (prior probe: write + `F_FULLFSYNC`, no metadata op) | 59.2 | 92.7 | 136.2 | 1 (408.6 syncs/s) |
| `shared_tmp_3fence` (prior probe) | 59.3 | 82.4 | 103.0 | 3 |
| `Fresh3Fence`: the current fresh-store floor (stage, `aa/`, `bb/`) | 56.6 | 74.9 | 85.5 | 3 |
| `Mature2Fence`: the contract floor (stage, `bb/`; leaf exists) | 78.8 | 95.5 | 95.6 | 2 |
| `FreshVolumeGroup`: stage + one volume sync per cohort of 16 | 19.7 | 60.5 | 117.4 | 1.06 |
| `FreshVolumeSingle`: stage + one volume sync per item | 19.8 | 24.4 | 25.0 | 2 |
| `FreshVolumeNoStageSync`: no stage sync, one volume sync per cohort | 22.4 | 84.4 | 254.1 | 1.06 |

Primitive cost, quiet, single thread, after a 96 KiB write (40 samples):
`F_FULLFSYNC` 5.64 ms mean; `fsync(2)` 0.15 ms (not platter-durable);
`fsync_volume_np(SYNC_VOLUME_FULLSYNC | SYNC_VOLUME_WAIT)` 43.7 ms after a
write and 42.3 ms with nothing dirty. An earlier run on the same volume
measured the volume call at 54-60 ms; it is a whole-volume checkpoint whose
cost does not depend on what this process wrote.

Two conclusions, independent of any server code:

- **Under the contract the ceiling is 96-101 items/s at 16 workers**, 1.9-2.3x
  the 43.6-48.6 pinned rates. The server already reaches 81-91 PUT/s on a
  prepared store, 85-95% of that ceiling. Even a server that only issued the
  two mandatory fences and did nothing else would sit at 204 PUT/s
  (408.6 / 2), 5-17% above the gate. The gate cannot be met on this volume by
  a design that keeps the two per-file fences.
- **Dropping from three fences to two moves the bare-metal rate by 12%**
  (85.5 to 95.6), not 50%, because the metadata operations that remain
  (create, link, unlink, mkdir, rename) stall behind the volume journal while
  any flush is in flight (26-33 ms per operation at 16 workers under flush
  load in the prior probe). Fence count is not the only lever, and it is the
  only one the contract leaves.

## Design A: bounded multi-file sync through a platform primitive

### macOS, the gate host

The public SDK (`unistd.h`, since 10.8) declares
`fsync_volume_np(fd, SYNC_VOLUME_FULLSYNC | SYNC_VOLUME_WAIT)` and
`sync_volume_np(path, ...)`: "Flush data and metadata to platter, not just to
disk cache" and "Wait for sync to complete". There is no man page. It is the
only declared multi-file durability primitive:

- `F_BARRIERFSYNC` (`fcntl(2)`) "issues a barrier command to the drive ... no
  assumption should be made on what has been persisted or not when this call
  returns": not durable, excluded.
- `fsync(2)` returns in 0.15 ms here and does not flush the drive cache:
  excluded.
- `renameatx_np` flags are `RENAME_SECLUDE`, `SWAP`, `EXCL`,
  `RENAME_RESERVED1`, `NOFOLLOW_ANY`, `RESOLVE_BENEATH`: no fsync flag.

A compatible-shaped design: keep the staged-file `F_FULLFSYNC` and read-back in
contract order; rename without per-directory fences; close a bounded cohort
(at most 16, admission closes when its leader is ready, as the `blobs/` turn
does today); the leader issues one volume sync; success acknowledges every
member, failure fails every member and each retries.

Measured: 117 items/s at 16 workers, 1.37x the current three-fence floor and
**1.23x the two-fence contract floor**. The stage fence stays per PUT, and the
42-60 ms checkpoint stalls every other sync and metadata operation on the
volume while it runs. A cohort cannot exceed the 16 PUTs in flight.

The variant that also drops the stage fence (rename first, one fence per
cohort) reaches 199-254 items/s bare-metal, 4.1-5.2x pinned before any server
overhead. It is the upper bound of this family and it is not a candidate:

1. It reverses the contract order (data durable, then name) and its mismatch
   rule ("no blob name is created"): a torn stage would land under `blobs/`
   as `<id>` and be marked `.bad` at the next start.
2. Every PUT in a cohort waits for one 42-60 ms whole-volume checkpoint.
3. The sync covers everything dirty on the volume, so an unrelated writer
   delays the acknowledgment; it is bounded by the cohort, not by the store.
4. Durability rests on a header comment. The cost with nothing dirty equals
   the cost after a write, which is consistent with a full checkpoint plus a
   drive flush and is not proof of one. SIGKILL and restart tests keep the OS
   cache and cannot verify it, the limit the status document records for
   every fence on this host.

Verdict: not a candidate for the 4.0x gate. Its contract-preserving form is
1.11x the floor the server nearly reaches already; its gate-reaching form
needs a contract amendment on ordering and acknowledgment, owner acceptance of
whole-volume latency, and a durability basis the host cannot produce.

### Linux

`syncfs(2)` is documented to give "the same guarantees as `fsync()` called on
every file in the system or filesystem respectively", so a group fence is
implementable there without new trust, bounded only when the store has its own
filesystem. ext4 `data=ordered` makes a directory `fsync` after a rename imply
the data in practice; that is not a portable documented guarantee and is not
used. None of this is the gate host. Docker tmpfs and loop ext4 in a container
do not qualify native durability.

## Design B: amortized durable directory preparation before PUT

Prepare all 256 shards and 65,536 leaves durably before the first PUT (batched:
one `blobs/` fence, then 256 leaves and one `aa/` fence per shard). A PUT then
pays the two-fence contract floor and no ancestor fence. Measured on a fresh
store (`apfs-precreation-cost.jsonl`, two runs): 3.97 and 4.04 s, 60 us per
leaf, of which 256 `aa/` fences are 1.4 s.

Throughput proxy: the three mature rounds, whose 65,536 empty leaves were
created outside the timer, ran 81.3-90.9 PUT/s, 1.60-2.08x pinned. That is the
same saving the `aa/` receipt already gives a store with existing leaves.

Fresh-store accounting for the gate workload, all costs inside the clock:

| | Today (`5621438`) | Prepared before the first PUT |
|---|---:|---:|
| Preparation | 0 s | 4.0 s |
| 2,000 PUTs at | 76.3 PUT/s | 88 PUT/s (mature median) |
| Total | 26.2 s | 26.7 s |
| End-to-end | 76.3 PUT/s | 74.7 PUT/s (-2%) |

Break-even is about 2,300 PUTs; the asymptote is 88 PUT/s, 1.8x. Not counted
above: 65,792 inodes held before any blob (the space reservation counts three
per PUT today), a startup scan of 65,536 directories, empty leaves under
`blobs/` (the mature runs passed offline `verify`, so the tools tolerate them),
and a layout text that says "one file per blob". Lazy preparation (a shard's
256 leaves when its first PUT arrives) spreads the same 4.0 s over the first
~1,570 PUTs and saves nothing on a 2,000-PUT gate.

Verdict: contract-compatible, net negative on the gate's fresh workload, and
capped at 1.8-2.1x by the two-fence ceiling. Not a candidate.

## Knobs already measured (not repeated)

Write coalescing (reverted; 0.98x and 1.16x), `blobs/` cohort (+10% fresh),
`aa/` receipt (0% fresh, +10% mature), packing 64 KiB and above (disk format
change; 3.53x), in-shard staging (crash-cleanup invariant; removes no fence).

## Decision options

| Option | Contract | Loose single-PUT on the pinned APFS host | Needs |
|---|---|---|---|
| 1. Keep the gate as written | unchanged | fails under every compatible design (ceiling 1.9-2.3x bare-metal) | nothing; it fails |
| 2. Run the unchanged `5621438` candidate on the Studio Linux NVMe host, where the plan locates the gate | unchanged | unknown there; 3.3 fences at a sub-millisecond flush are a different regime | the same `putbench` driver and a quiet NVMe host; runnable now on Studio |
| 3. Judge single PUT against its contract floor and keep the batch endpoint as the bulk-throughput sign-off | unchanged | met: 81-91 of 96-101 bare-metal (85-95%); S2 batch 10,832 obj/s against 5,000 | owner decision on the S1 wording |
| 4. Amend the contract for cohort acknowledgment through `fsync_volume_np` / `syncfs` | ordering and acknowledgment change; names a primitive with no man page | 199-254 items/s bare-metal ideal, before server overhead | (a), (b) and (c) above, plus a power-cut test the host cannot run |

Recommendation: option 3, with option 2 if a Linux NVMe host is available. No
further single-PUT tuning on this volume can move the result; the remaining
gap is the device's flush serialization, which the server already uses at
85-95% of the bare-metal contract floor.

## Phase 3 server gates independent of S1 that can run on this host now

Harness: `crates/ssync-storage-q1` (evidence tooling, starts the exact server
binary on loopback). The integrated head is `3a94dfc` (`phase3/current`); the
native evidence in `PHASE3_SERVER_STATUS.md` is for `ddaa149`, before the batch
spill, admission and discard changes.

1. **S2 batch scale on the integrated head**: `scale --objects 100000`, gate
   5,000 obj/s and 15/15 integrity; five runs, about 20 s each.
2. **Crash matrix on the integrated head**: `crash --rounds 20 --batch 64
   --concurrency 4`, 6/6 integrity; `crash.power_loss` stays `NOT_IMPLEMENTED`.
3. **Reclaim latency bounds on the integrated head**: `reclaim`, then
   `--bg-put-writers 2 --bg-put-probe` on a short private path, 9/9 integrity
   and latency gates. This is evidence for the independent re-gate, not the
   re-gate.
4. **S1 micro (packed) pair on the integrated head**: the pack path changed
   after `ddaa149`; five ABBA pairs against the pinned binary.
5. **S3 prior-knowledge h2c on loopback**: `curl --http2-prior-knowledge`
   plus concurrent streams for interop and capacity. TLS/ALPN through the
   deployment proxy and the integrated client are not runnable here.
6. **Linux tooling checks for the exact SHA**: the `ssync-linux-checks` image
   is present (Docker 29.9.3, linux/aarch64); `qualification/linux-checks.sh`
   runs fmt, clippy and all-feature tests as root and uid 10001. Pre-flight
   evidence, not native durability.

Not runnable on this host: the GC compaction amendment (owner), native ext4,
XFS and quota behavior and APFS power-cut durability (hardware), Q1 LAN
(two hosts), the Q2 independent review (independent reviewer).

## Verification of the diagnostics commit

- The feature-off view of `blobs.rs`, `blobs/batch.rs` and `lib.rs` is
  byte-identical to `5621438` once the gated items are removed; the one
  ungated restructure in the uncommitted diff (`Fence { loose, pack }`) was
  gated. `Cargo.toml` gains only `[features] s1-overlap-diag = []`.
- `cargo clippy --offline --locked -p ssync-server --all-targets -- -D
  warnings`: clean with and without the feature. `cargo fmt --check`: clean.
- `cargo test --offline --locked -p ssync-server`: 504 passed, 0 failed. With
  the feature, the `loose_` subset passes and a run with
  `SSYNC_OVERLAP_TRACE` set writes JSONL spans on clean shutdown.
- Release binaries are not byte-reproducible across the edit because the
  inserted lines shift the locations embedded in panic messages; the recorded
  `5621438` clean binary (`a109b8a6...`) is the timing reference, and the
  source comparison above is the production-unchanged evidence.

## Limits

Bare-metal probes are not server measurements and bound, not predict, a server
rate. Loopback on one shared macOS host, APFS only. SIGKILL, clean restart and
the volume-sync cost say nothing about power loss, torn writes or device flush
reordering. The volume primitive's durability claim is the SDK header's.
