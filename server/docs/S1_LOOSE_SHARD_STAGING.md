# S1: loose single PUT staging inside the final shard

**S1 remains open. Verdict: not contract-compatible, and it removes no fence.**
Start `f386322`. The S1 gate (4.0x at 16 workers against pinned
`90d9f5a0459828ff6a1607a0ca060dccb2b555ed`), durability ordering, request
limits, the 64 KiB pack bound and the on-disk schema are unchanged. This
change documents an invariant check that refused one design, then
implements and measures a different, compatible one.

## Question

The loose path stages a 64-128 KiB single PUT in `tmp/`, syncs it there,
reads it back, and only then creates `blobs/aa/bb/` and renames the file
across directories into place. Could the file instead be staged inside its
final shard as `blobs/aa/bb/.ssync-*`, so that the mandatory staged-file
sync already leaves the bytes in the directory they will live in, and then
be published with an atomic no-replace link/rename followed by one explicit
`bb/` directory sync? That would avoid the `tmp/` -> `blobs/aa/bb/` move
and, if the in-shard stage sync also covered an ancestor, one fence per
PUT. The pack writer is not involved (`MICRO_BLOB` is untouched).

## The path as it is at `f386322`

For one loose PUT (`crates/ssync-server/src/blobs.rs`):

1. `upload_temp`: a `.ssync-*` file in `tmp/`, hard-linked to
   `.ssync-*.upload`, original name unlinked, so an append-only `tmp/`
   cannot keep scratch alive.
2. `UploadTemp::finish`: `sync_all`, then `stage_verify` reads the staged
   bytes back against the id and records a `Version` receipt.
3. `prepare`: journal barrier, staging receipt re-check, existing-blob
   check, then `prepare_loose_leaf`: create or check `aa/`, join a
   `blobs/` fence cohort, `ensure_child(aa, bb)` (mkdir `bb` and **sync
   `aa/` on every call**), `blobs/` sync for the cohort turn.
4. Publication: `persist_noclobber` for a new id, `persist` for a repair.
   tempfile 3.27 implements the former as `renameatx_np(RENAME_EXCL)` on
   macOS and `renameat2(RENAME_NOREPLACE)` on Linux, with `hard_link` plus
   `unlink` as the fallback. **The publication step is already an atomic
   no-replace link/rename.** The installed file is read back again.
5. `fence`: `sync_dir(bb/)`. `fence_pack` is a no-op without pending
   records.
6. `finish`: barrier, `<id>.bad` removal, index insert, reply.

Fences per PUT into a new leaf: the staged file, `aa/`, `bb/`, and
`blobs/` once per cohort turn (179 per 512 PUTs in the refined profile,
about 0.35 per PUT). The cross-directory rename is metadata only; it
costs no fence.

## Invariant check against `SERVER_CONTRACT.md`

### Same filesystem: holds

The contract requires `tmp/` and `blobs/` on one filesystem with hard
links and atomic rename, tested at start (`Directory::probe_storage`,
`check_shape`). Staging inside `blobs/aa/bb/` is on `blobs/`'s
filesystem by construction, and the stage-to-name step becomes
same-directory. The startup tests stay valid for every other `tmp/` user
(journal initialization, tail and evidence copies, probes, spill). Nothing
in this invariant forbids the design.

### Crash cleanup: fails

This is the blocking invariant, stated three ways:

- "Every file the server creates in `tmp/` has a name starting with
  `.ssync-`. At startup, once the journal is accepted and before it creates
  any file of its own (probes included), it removes exactly those files,
  never a directory, so a start after a crash never needs a free inode or
  block that its own leftovers hold." The removal authority of a start is
  scoped to `tmp/` (`Directory::clean_tmp`).
- "A regular file under `blobs/` whose name starts with a dot ... is
  neither a blob nor an error: the server skips it at startup and names it
  in one log line, never serves it and never removes it."
- "A `<id>.bad` file is removed once a `PUT` has stored and verified the
  blob, and is the only thing the server ever removes under `blobs/`."
  And: "Unfinished copies are written only in `tmp/` under names starting
  with `.ssync-` ... nothing else is ever removed by a start or
  `recover`."

An in-shard stage has three crash windows that leave a `.ssync-*` regular
file under `blobs/aa/bb/`: before the stage sync, between the stage sync
and the link, and between a `hard_link` publish and its unlink (which
also leaves `<id>` with two names). `scan_shard` logs and skips such a
file, `scrub`, `gc_inventory` and `verify` ignore or note it, and nothing
ever removes it. Each crash could strand up to `MAX` (16 MiB) under the
authoritative namespace for the life of the vault, which is exactly what
the `tmp/`-only rule exists to prevent. `probe_storage` records the design
rule in code: "Keep ALL probe names in tmp: even a kill here can't
contaminate a blob shard."

Making the design sound needs a contract amendment granting a start a new
removal authority under `blobs/` (`.ssync-*` regular files in shard
leaves, no-follow, after the journal decision). That is an owner decision
on the authoritative namespace, not a tuning change, and it was not made
here. Linux `O_TMPFILE` plus `linkat(AT_EMPTY_PATH)` would leave no name
at all, but it does not exist on the macOS host the pinned workload runs
on.

### Concurrent readers: holds

Readers resolve an id through the in-memory index, which names `<id>` only
in `finish`, after the `bb/` fence. A `.ssync-*` stage name is never a
blob id. Live scrub skips dot names before counting, `gc_inventory` skips
them at both levels, offline `verify` prints a note, startup logs one
`skipping` line per file. No reader would serve a stage, and a reader
that races the publish sees either no `<id>` or the complete, synced
file, as today. The only observable difference is a `skipping` diagnostic
per leftover after a crash.

### Quota and the space floor: holds

A loose PUT reserves `stages: 1` and `loose: 1`: three inodes and the body
plus nine blocks (`space.rs`), against the minimum free space of
`journal`, `blobs`, `tmp` and `packs` above the 256 MiB floor. The stage
inode would move from `tmp/` to `blobs/` on the same filesystem; the
count is unchanged, and a `hard_link` publish adds a name, not an inode.
The floor, the ledger and the `507` path are unaffected.

### Validation and acknowledgment fences: hold, and nothing is saved

The staged-file sync, both readbacks, the staging receipt, the journal
barriers, the GC bracket and the reply order would all remain. But the
sequence would still be: stage sync, `aa/` sync, `blobs/` sync (cohort),
publish, `bb/` sync. The `aa/` fence cannot be dropped: the `bb` entry in
`aa/` must be durable before the acknowledgment, and nothing in POSIX ties
it to a sync of a file inside `bb/`. The `bb/` fence cannot be dropped
either: the link creates a new directory entry after the stage sync. So
the design keeps 3.35 fences per PUT, exactly as today, and only replaces
one cross-directory rename with a same-directory link and unlink. It
would not weaken durability, but it cannot improve throughput either.

For scale: at 75 PUT/s and 16 workers the refined build issues about 250
serialized syncs per second (75 x 3.35), which at the device's 4-5 ms per
flush saturates it. The contract's two mandatory fences per PUT (staged
file and `bb/`) put the ceiling of any compatible loose path near 2.5x
pinned on this host even if every ancestor fence were shared away. The
fresh-store pinned workload is already at its floor: every PUT creates
its `bb/`, so `aa/` changed and must be synced.

## Decision

The in-shard staging candidate is not implemented. It conflicts with the
crash-cleanup invariant above and, even with an amendment, would remove
no fence. A one-line proof that ignores the invariant was not built, so
no measurement below depends on it.

## Distinct compatible optimization: an `aa/` fence receipt

`ensure_child(aa, bb)` syncs `aa/` on every loose PUT, including a PUT
into a leaf that already exists and whose entry in `aa/` an earlier PUT in
this process already made durable. The group-commit change caches exactly
this kind of proof for `blobs/` (a validated `LooseRootReceipt`); this
change extends the same mechanism one level down:

- `prepare_loose_leaf` creates or checks `bb` with `create_child_status`
  and snapshots `aa/` (device, inode, length, change time) under the
  shard's publication lock, which is the only mutator of `aa/`.
- It syncs `aa/` unless `bb` already existed and a receipt for this
  `aa/` inode with that exact snapshot exists. A successful sync stores
  the receipt only after the whole leaf preparation succeeded; a failed
  sync, a failed `bb` creation, a failed root turn or a fresh `mkdir`
  stores none.
- A receipt proves: every entry in `aa/` now was present when a sync of
  `aa/` succeeded. An unchanged snapshot (same inode, length and change
  time) therefore covers `bb`'s entry. A new `bb`, a replaced `aa/`, any
  other namespace change or a restart invalidates it, as for `blobs/`.
- The `aa/` sync now goes through `sync_dir_for_publish`, so the test hook
  sees it. The root cohort keeps its collection window: the `aa/` fence
  still runs before the root turn whenever it is needed.

Nothing else moves: staging stays in `tmp/`, publication, both readbacks,
the `bb/` fence, barriers, brackets, reply order, the pack bound, request
limits and thresholds are untouched. The receipt is in memory only;
restart starts with none, so the first PUT into each shard after a start
still pays `aa/` once. The check is conservative in the same way the root
receipt is: a change anywhere in `aa/` forces a fresh fence.

Expected effect: none on the pinned fresh-store workload (every `bb` is
new). On a mature vault, where every leaf already exists, it removes one
of the three remaining fences per PUT.

## Validation

- `loose_root_receipt_covers_only_the_unchanged_shard_entry` now also
  observes the `aa/` fence and its reuse, its refusal after the shard
  directory was replaced, and that no receipt survives reopening.
- New `loose_shard_receipt_skips_the_aa_fence_only_for_an_existing_leaf`:
  a second PUT under the same `aa/` into a different, existing `bb/`
  pays the leaf fence but no `aa/` fence; creating a new `bb` pays and
  refreshes it; a failed `aa/` sync leaves no receipt and is retried.
- New `loose_shard_receipt_is_not_created_by_a_failed_root_turn`: a root
  `StorageFull` after a successful `aa/` sync creates no `aa/` receipt,
  and the retry fences again.
- The loose kill/restart matrix test (`loose_put_kill_preserves_
  acknowledged_bytes_and_retries`) and the full server suite pass.
- Results are recorded below.

## Comparable 16-worker runs

Initial evidence at `1e31c54`, before resuming the interrupted comparison:

| objects/s | pinned `90d9f5a` | start `f386322` | receipt | receipt/start | receipt/pinned |
|---|---:|---:|---:|---:|---:|
| Mature round 1 | 56.10 | 79.98 | 88.36 | 1.10x | 1.58x |
| Mature round 2 | 43.64 | 81.42 | 90.90 | 1.12x | 2.08x |
| Fresh, exact driver | pending | 77.16 | 78.03 | 1.01x | pending |

`docs/evidence/s1-receipt/` holds the individual reports and corresponding
runner records (argv, exit, pre-run probes and SHA-256). Each completed run
created 2,000 loose objects, zero packed files, and passed all six checks.
The two mature rounds used the v2 driver and explicitly report precreated
shards. Order reversed between rounds; host load was not controlled
(concurrent tests in several probes). Do not count the earlier v1 runs
labelled mature: the flag was ineffective. The fresh pair from that runner
used the exact pinned driver, not v1. Start is not the pinned baseline.

At inspection no comparison process remained. Round 3 had only an empty
start stdout, no result or exit record. Do not replay completed rounds.
The existing server suite log reports zero failures, including receipt
invalidation, failed fences, staged-byte substitution and the loose PUT
kill/restart matrix; these are functional checks, not power-loss tests.

### Completed comparison: S1 remains open

Only four missing measurements were run, each with the original 150 s
limit: fresh pinned, then mature start/pinned/candidate in planned order.
Same 16 workers, 2,000 single PUTs, seed 1 and 65,536-131,072 byte range.
All four exited zero with all six checks true and 2,000 loose files only.

| objects/s | pinned | start | receipt | receipt/start | receipt/pinned |
|---|---:|---:|---:|---:|---:|
| Fresh gate (one sample each) | 48.60 | 77.16 | 78.03 | 1.01x | **1.61x** |
| Mature round 3 | 50.76 | 79.29 | 81.32 | 1.03x | 1.60x |
| Mature (median of three rates per build) | 50.76 | 79.98 | 88.36 | 1.10x | 1.74x |

The fresh gate requires 194.39 PUT/s at this pinned rate. The fresh
pinned sample was taken later than the existing pair, not interleaved;
there is no basis for attributing a 1% fresh improvement to the receipt.
Precreating 65,536 empty leaves **outside** the timer makes reuse common;
it is neither a fresh-store pass nor a populated-vault restart test.

**Measured constraint.** In the existing instrumented fresh run
(`target/s1c/profile-fresh.server.log`, not a gate binary), 2,000 PUTs
issued 2,000 stage syncs, 1,963 `aa` syncs, 650 root syncs and 2,000 leaf
syncs: 3.31 sync calls/PUT. Only 37 parent fences could be skipped.
Mean elapsed time inside each sync was respectively 15.4, 10.0, 9.7
and 10.3 ms; staged and installed readbacks together averaged 1.23 ms
per PUT. These are concurrent call times, not additive wall time or a
hard device ceiling. The receipt does not change the dominant fresh work.

**Next distinct safe experiment:** measure flush overlap on the same
volume with a bounded scratch microbenchmark: distinct synced stage
files, distinct parent/leaf directories, 1 vs 4 vs 16 concurrent chains,
identical ordering and no skipped calls. Compare throughput and tail
latency to the fresh target before changing publication scheduling. If
independent chains scale, instrument queue-to-drain and root-turn waits
to locate avoidable serialization; if not, test lower-latency durable
storage separately, not as a pass against this host's pin. Neither option
moves an acknowledgment ahead of a fence or changes the pack threshold.

After benchmarking, six focused tests passed again (see
`docs/evidence/s1-receipt/targeted-tests.txt`): shard/root invalidation,
failed-turn retry, staged-byte substitution, SIGKILL/restart and damaged
read eviction/repair. No server or threshold change in this follow-up.

## Limits

Loopback HTTP/1.1 on one shared macOS host; APFS only. Functional kill
and restart tests keep the OS cache and say nothing about power loss,
torn writes or device flush reordering. The receipt trusts the server's
exclusive store ownership, as the root receipt does; it is not a defense
against another process editing `blobs/`.
