# ssync-storage-q1

Server-only P3-S4 / Q1 storage qualification harness. It starts the exact
`ssync-server` binary under test as a disposable subprocess on loopback,
drives it with deterministic synthetic opaque objects, and writes a raw JSON
report plus `GATE` lines. It is evidence tooling, not part of the server.

```sh
cargo build --release --locked -p ssync-server -p ssync-storage-q1
target/release/ssync-storage-q1 --server target/release/ssync-server \
  --work /tmp/q1-new-dir --report q1-scale.json scale --objects 100000
target/release/ssync-storage-q1 --server target/release/ssync-server \
  --work /tmp/q1-crash-dir --report q1-crash.json crash --rounds 20
target/release/ssync-storage-q1 --server target/release/ssync-server \
  --work /tmp/q1-reclaim-dir --report q1-reclaim.json reclaim
crates/ssync-storage-q1/run-linux.sh source.tar evidence-dir   # Docker replay
```

`--work` must not exist; the harness never touches existing data and never
enables a sweep. Every object is regenerated from `--seed` and byte-checked.

## Scenarios and gates

`scale`: concurrent `blobs/batch` (or single `PUT` with `--batch 0`) ingest
with attempted/acknowledged counts, monotonic wall time and request latency (the server-only `throughput.target` remains qualification tooling, not a P3-Q1 direct-LAN release gate);
stats/missing totals; every object fetched byte-exact via `fetch-batch`;
HEAD/GET/Range probes; packfile count versus `--max-packs` and the greedy
rotation prediction; exact pack byte accounting (payload + 72 bytes per
record) and absence of per-object inodes; a complete live scrub over the
control socket; a GC plan in which `--gc-unmarked` objects are left unmarked
(the candidates must equal exactly those, the sweep must be refused, and they
must stay readable); clean stop, offline `verify`, restart and full re-read.

`crash`: repeated SIGKILL of the server child during concurrent batch
uploads at seeded random delays. After each restart, every acknowledged
object must be present and exact; unacknowledged batches may be partly
present but must reconcile on retry. Ends with offline `verify` and a check
that pack files contain no orphaned bytes.

`scale` reports two distinct reclaim gates. `gc.compaction_reclaim` is
GC-candidate / live-record compaction: always `NOT_IMPLEMENTED` on v1 (no
sweep authority; `409 sweep_disabled`), so a passing `scale` run exits 3.
`internal_reclaim.idle_without_damage` is an integrity gate: with no recorded
damage the internal policy must drop no byte.

`reclaim`: the server's internal superseded-damage reclaim through its
supported route only. Seeds one segment, then repeatedly flips one payload
byte of a committed record in the disposable store and `PUT`s that id; the
server records the damage and repairs it. When superseded bytes cross 30%,
the policy rewrites the segment while background writers (`blobs/batch`) and
readers (byte-checked `fetch-batch`) run. The rewrite window is timed from the
store's files (reservation row, target segment, retired row); requests
overlapping it are reported separately, and the crossing `PUT` is timed on
its own against the repair `PUT`s before the crossing. Gates: every repair
and background request succeeds byte-exact, exactly one rewrite, pack bytes
afterwards equal the live records exactly with an empty damage ledger,
scrub/offline verify/restart clean (integrity), `reclaim.upload_stall` (any
upload overlapping the rewrite within `--max-stall-ms`, qualification) and
`reclaim.trigger_not_billed_for_rewrite` (the crossing `PUT` within
`--max-stall-ms` and within 3x the slowest repair before the crossing plus
50 ms; the rewrite runs on the store's own maintenance thread, after the
fence replied). No GC plan, mark or sweep is used.

Integrity gates failing exit 1. Exit 3 means integrity passed but a
server-only qualification target was unmet or is not implemented on this server
(throughput target, GC-candidate compaction, reclaim upload stall,
power-loss). The throughput target describes this isolated loopback harness,
not direct-LAN end-to-end throughput; that measurement is optional/informational
for P3-Q1, with 1,000 files/s as a reference only. Missing or below-reference
LAN throughput is not a release failure, and these tooling results do not
retroactively establish a PASS. Process kills keep
the page cache; they are not power-loss or flush-drop evidence. Docker runs
use ext4 on the Docker VM disk, not native hardware ext4. These are isolated
server metrics, not end-to-end LAN client numbers.
