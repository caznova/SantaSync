# Phase 3 pack storage: candidate operating contract

**Candidate only / HOLD. Not permission to deploy or downgrade.** Independent Gate 11
reviewed `p3/s4joined11` (`5841aeba4e12113964aef6d35d62f51302962a4d`):
**Integrity FAIL; operationally NOT QUALIFIED**
(`~/work/ssync-server-work/s4-independent11.md`). Gate 10's reclaim entry
race and conflicting-repair publication defect were fixed before that review;
Gate 11 then found the concurrent-append restart failure described below.

This integration adds the durable reservation and store-owned maintenance
thread in `p3/s4recover12` (parent `edc092bdb9a94cc8c867e4f49f7cd47715c4abd0`),
plus the stats fixture and documentation follow-up from
`c9b61cd56eca546bc03de7e23e3b7834adf1d89b`. The reservation addresses Gate 11
Probe 11A's ambiguous concurrent-upload crash cut; maintenance moves the copy
off the acknowledging upload/fence path. These changes have **not** received an
independent integrity re-gate: the integrated candidate remains HOLD and
NOT QUALIFIED until review and external gates pass. This is not a closure claim
for all integrity or operational risks. See `PHASE3_SERVER_STATUS.md`; exact
candidate SHA, checks, exits and residual caveats belong in
`~/work/ssync-server-work/s4joined12.md`.

## Layout and authority

The v1 directory now includes `packs/` in addition to `LOCK`, `journal`, `tmp/`
and `blobs/`. New nonempty blobs smaller than 65,536 bytes use pack records;
64 KiB and larger blobs remain loose. Existing loose micro-blobs remain readable
and duplicate PUTs retain their loose representation. This is an internal disk
format change, not a change to opaque blob IDs or HTTP framing.

Segments are numbered `00000000.pack`, etc., with a nominal 256 MiB rotation
limit. Each record is `S4PK` (4 bytes), BLAKE3 blob ID (32), payload length
(u32 big endian), opaque payload, and BLAKE3 checksum (32) of header+payload.
Payload hashes must also equal the blob ID.

`committed` is a text `ssync-pack-committed 1` header, ascending decimal segment
number/end-offset rows, then `checksum <BLAKE3 of all preceding bytes>\n`.
It is published only after changed segment data is synced. It is the authority
for the acknowledged prefix. Missing authority with segment files, gaps,
invalid checksums or corruption inside that prefix refuse startup. Startup
validates every committed record before truncating a proven uncommitted suffix.
Never delete/rewrite this file to make an ambiguous store start.

`index` is derived, not authority. New publications use `ssync-pack-index 2`:
ID/segment/payload-offset/length rows in pack order, in blocks of at most 1024
rows, each followed by a BLAKE3 checksum of that block's row bytes. Startup
reconstructs locations from committed records without rewriting the sidecar.
The first fence after startup (or a damage mark) rebuilds it; later fences append
only new rows. Offline verify checks all rows against committed authority and
checks every block checksum; legacy v1 canonical indexes remain verifiable.
Missing, malformed or mismatched indexes refuse verified backup/restore;
a complete, checksummed index that is a correct prefix of the committed rows is
accepted as a stale derived cache after the boundary-before-index crash cut.
Verification is read-only and never rebuilds it; startup rebuilds the cache on
the next successful publication. A stale index whose rows point at different
records (for example after reclaim) still refuses verification.

Append verification, rollback and group fencing share a pack gate. Failed
rollback poisons writes until restart; a stale rollback cannot truncate committed
bytes. Reads use positional I/O on the pinned segment generation, not a fresh
pathname lookup or a shared seek cursor. Namespace replacement refuses later
writes; old readers retain their original inode. A short indexed extent is
reported missing. Same-length media corruption is detected by scrub/verify or
collision verification, not by hashing every GET.

`damaged` (`ssync-pack-damaged 2`, rows `<segment> <payload offset> <length>
<id hex>` in BLAKE3-checksummed blocks; legacy `ssync-pack-damaged 1` remains
readable) is the durable packed equivalent of a loose `<id>.bad` mark. When a
read finds a short/unopenable extent, or a single PUT finds that a packed
record does not hash to its ID, the server acquires an independent damage-mark
capacity lease (allowed to dip below the 256 MiB upload floor while still
charging the shared ledger and failing closed when truly out of space/inodes),
and appends a single checksummed block in O(1) (or atomically publishes on
initial creation, v1 upgrade, or reclaim) and reads it back **before** the ID
stops being served (failure is the existing `BlobMark` 500 state). Nothing in a
segment is truncated, rewritten or deleted for damage. A single PUT then appends
and fences a fresh verified record (`200`, one repair log line); batch uploads
never repair (`500`, unchanged). A mark appends through the pinned generation
only (the leaf it writes is checked against the pinned inode and mount, and its
length against the last verified block, before the first byte), syncs,
revalidates the namespace and reads the block back; a short write, a full disk
or a lost generation cuts the file back to the verified boundary first, so a
later mark never appends behind unverified bytes. Startup skips only ledger
rows that sit exactly on committed record boundaries, refuses a ledger outside
the boundary, off a record boundary, or with a bad checksum, malformed or
duplicate row, and still refuses *unrecorded* committed damage. An unfinished
trailing block (a crash mid-append) names nothing that was acknowledged: a
read-only scan verifies the complete blocks alone and a start cuts the tail
under namespace validation; the mark that asked for it is retried by its
finding. A recorded ID without a later valid record stays
absent across restarts and is a verify/scrub problem and a GC inventory refusal,
like `.bad`. A ledger row is removed only together with the retired segment it
names, by the pack lifecycle below; its bytes are otherwise never touched for
damage.

## Pack lifecycle (internal reclaim, no sweep authority)

**Gate 11 Probe 11A, addressed by the reservation row below.** Before the
reservation, the target had no durable committed row: a crash after a
concurrent append created the later segment but before its fence could leave
two uncommitted files (or a gap after abandon). Startup still refuses any such
layout as `ambiguous uncommitted pack segment` or `ambiguous gap in committed
pack segments`; offline verify also refuses. Do not remove pack files or edit
boundaries to bypass a refusal. Source recheck and store-level cuts on
`6010eda`: `evidence/S4_REGATE_6010EDA.md`; native durability is not covered.

Two different things are called "dead bytes" and the server keeps them apart.

**Internal reclaim** is the only byte the server may drop from a segment: a
committed record it durably recorded as damaged (`damaged` row) that a later
verified record for the same ID has superseded. It is the packed equivalent of
the loose `<id>.bad` file the contract removes once a `PUT` has stored and
verified the blob: no blob ID, served byte or visibility changes when it goes.
The decision uses the pack's own durable state alone (`committed`, `damaged`,
the derived locations); it never reads a GC plan, a mark page or a candidate
manifest. A damaged record with no later verified record is the packed `.bad`
and is never moved.

The policy runs after a clean fence (the fence that acknowledged the PUT whose
repair made bytes superseded, or any later one): a segment is rewritten when
its superseded bytes are strictly more than 30% of its committed bytes and it
holds no damage waiting for repair. One segment per policy turn, lowest
eligible segment first. A clean fence posts a request to the store-owned
maintenance thread; the rewrite is not run synchronously on the acknowledging
PUT or batch-fence path. Each store has one worker, at most one request queued,
and the worker is joined when the store is dropped. If a request is already
queued, an eligible policy turn is covered by it; the worker keeps rewriting
until no segment is eligible or a refusal/failure stops that turn. This avoids
charging the triggering request for the copy, but is not a latency or
starvation qualification.

A rewrite holds the append gate through its initial fence, survey, durable
target reservation, active-segment advance and source snapshot. An empty
segment file with no boundary row (a rotation whose first append failed or was
rolled back) is removed first, as a start would, so the reserved number never
skips a row; one that holds bytes refuses the rewrite. It **reserves**
the next segment number by publishing its row in the committed boundary at `0`
before the file exists, and moves the active segment past it. It then creates
the file and copies every live record verbatim into it (each source record is
verified while it streams; the target is synced and read back whole against
the plan) **without the gate**. Uploads, marks and fences proceed into the later
active segment beside the copy. Under the gate again, it fences pending writes
and rechecks the source boundary, eligibility and copied locations; a conflict
abandons the target instead of publishing stale relocations. On success it
publishes one committed boundary with the old row at `0` (**retired**) and the
reserved target row carrying the copied bytes. Only then does it republish the
ledger without the retired rows,
rewrite the derived index and unlink the retired file. Readers hold a pinned
descriptor of the old inode and finish with their original bytes; an online
scrub capture taken before the rewrite re-captures from the live generation
when it reaches the retired segment (and verifies everything again), while an
offline capture refuses to continue rather than verify a generation it cannot
know is the store's own. Room for the rewrite (live bytes, one inode, metadata
replacements) is reserved under the same 256 MiB floor as an upload; without
it the policy declines and nothing changes.

Crash rules. The durable reservation row addresses Gate 11 Probe 11A: a
crash beside a concurrent upload no longer leaves the copy and live tail
indistinguishable. A start names segment files above the last live row: a file
on a reserved row (`0`) is a copy that never became authority, cut to nothing
and removed while its row stays `0`; the highest file with no row is the live
tail, cut to its last complete record. Anything else is still refused before
any recovery cut. Because the reservation is already in the boundary, a
concurrent upload's acknowledged fence preserves its tail on restart. Before
the switch boundary, the old segment remains authoritative. After the switch,
the committed boundary is authority: a start
serves every moved record from the new segment, drops ledger rows that name a
retired segment, removes a retired leftover file, and keeps the `0` row so the
numbering stays gapless; a derived index left stale by the crash is reported
by an offline `verify` until the next fence rewrites it, and is never trusted
over the boundary. A retired row is never opened by a scan and is no account.

**Sweep authority is not here.** Which live blobs a client still needs is
knowledge only its GC marks carry, and the frozen protocol makes a v1 store
permanently `409 sweep_disabled` (`SERVER_CONTRACT.md`, sealed sweep): a plan
candidate is a report, never a deletion list. Every live record in a segment,
including every GC candidate, is ineligible for anything. The master plan's
">30% dead" compaction is therefore applied to internally authorized dead
bytes only; reclaiming GC candidates would need a protocol change (a v1 sweep
seal) that this build does not make.

## Storage and permissions

Use a local filesystem with working file/directory sync and advisory locks.
`packs/` must be on the data-root mount/device. Root and pack directory must be
owned by the service identity without other-principal write grants (including
macOS ACL grants). Segment hard-link aliases and final symlinks are refused
before destructive recovery. Do not mutate/replace pack names while serving.
These checks are not a native-filesystem power-loss qualification or a claim of
protection against a malicious process running as the service UID.

Uploads reserve staged/packed payload, framing, rounding, directory/inode slack
and serialized metadata scratch before polling the body. The integrated allowance
includes v2 block overhead and historical damage-ledger rows. Reservations survive
detached staging and pending appends (deduplicated per batch). This is
conservative admission, not a quota reservation or complete filesystem allocation
guarantee. Read-triggered damage marks take an independent capacity lease
(permitted below the 256 MiB upload floor) and fail closed if space/inodes are
exhausted or publication fails.

A batch stages micro frames into globally bounded 256 KiB memory slabs (8 MiB
cross-request cap counting resident bytes: a frame's lease belongs to its slab
and ends with the slab's last slice, so a duplicate dropped at verification
keeps counting; past the cap frames stage to disk, already covered by the
upload reservation), validates the pack write namespace once before Phase 1,
again every 64 unvalidated appends and once more at the covering fence,
prepares all leaves, pays one covering pack fence, then publishes its items. Only changed segments are synced. Micro staging does not
need its own fsync; loose staging retains it. Index block parsing and rewriting
are streamed with bounded blocks (the authoritative location map remains
O(objects)). Repeated single PUTs trigger amortized O(1) geometric index
compaction once small blocks accumulate (`>= 256` blocks and `2 * blocks >=
objects`). Live scrub and offline verify revalidate the pack namespace at slice
and segment boundaries rather than per record. Do not infer throughput or
crash/power-loss qualification from functional tests.

## Backup, restore, refusal and disk downgrade

1. Stop the source server and keep its full data directory, including **all**
   packs, committed boundary, loose blobs and journal. Copy consistently using
   the existing offline locked backup/copy workflow; never copy individual live
   segments into an older backup.
2. Preserve an untouched copy before trying recovery. Run the **pack-aware**
   candidate's `ssync-server verify --data-dir <copy>` as the service account;
   use `--source-stopped` only when appropriate for a lockless stopped copy.
   Verification is non-mutating. It checks loose hashes, packed record hashes
   and committed boundaries, derived-index equality, journal and checkpoint.
   Backup verifies its stopped staged copy before publishing; restore finalization
   rechecks under the staged lock. Packed failures must reject
   restore, not be treated as `blobs=0` success.
3. Live opt-in scrub includes a captured committed pack prefix, bounded by the
   existing slice budgets. Replacement/truncation or malformed records produce
   an error, not a clean verdict. Later appends belong to a later scrub session.
4. On committed damage, stop and preserve evidence. Restore a verified complete
   backup or obtain an explicit recovery decision. `recover` is journal recovery,
   **not pack repair**. This candidate has no supported packed media-repair or
   migration/export command. A single PUT repairs a packed record the running
   server can still open (see `damaged` above); it cannot repair committed
   damage that refuses startup before any finding was recorded.
5. **Never roll back to a binary that does not understand packs.** HTTP v1
   compatibility does not imply disk downgrade compatibility. Roll forward with
   a qualified pack-aware binary; if rolling back software, use a separate
   pre-upgrade snapshot with its explicitly acknowledged data-loss boundary.

## GC and release restrictions

Packed v1 IDs now participate in bounded sorted inventory/estimates. This grants
no deletion authority. V1 history remains permanently non-sweepable; the separate
managed-format store's explicit-abort authority does not authorize deleting v1
packed IDs. The pack lifecycle above reclaims superseded damage only: there is
no >30%-dead policy over live records, and a plan candidate or an unmarked ID is
**not** authority to delete.

Two gates, never one. **GC-candidate (live-record) compaction is
NOT_IMPLEMENTED**: it needs sweep authority the frozen v1 protocol withholds,
and `ssync-storage-q1 scale` reports `gc.compaction_reclaim` as
`NOT_IMPLEMENTED` (exit 3) until a protocol decision exists. **Internal
superseded-damage reclaim is implemented, but the integrated candidate has not
passed an independent integrity re-gate.** Its happy-path behavior is exercised
separately by `ssync-storage-q1 reclaim`, which reaches it only through the
supported route (an injected single-byte fault in a disposable store, then the
`PUT` repair), holds concurrent batch uploads and byte-checked reads across the
rewrite, and reports overlapping upload latency while the copy runs without
the append gate. Reclaim requests now run on a store-owned maintenance thread,
not synchronously on the triggering PUT or batch fence. Prior Gate 11's
256 MiB Docker VM run predates this follow-up; it is not evidence for the new
thread/reservation behavior or a native-media latency qualification.

Required follow-up: independent integrity re-gate of this exact integrated
candidate, including concurrent-append crash recovery, native Linux storage
qualification of the pack lifecycle and reclaim timing at scale, a policy
latency/starvation assessment, repair for unrecorded committed damage found at
startup (currently refusal), and real mounted quota coverage. The server-only `ssync-storage-q1` harness reports unmet
qualification targets separately from integrity failures; adding that harness
or passing its Docker/Darwin runs is not a passed operational gate. Main merge and
production deployment require explicit human approval; none is authorized here.
