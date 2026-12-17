# Independent S4 reclaim crash-cut audit: `3e29cc7`

**Result: pass for the measured software cuts and loopback restart checks.** No loss or mutation of acknowledged blobs was observed. The audit found a test-coverage gap, not a confirmed production defect: the focused tests did not inject and re-read an independently fenced upload into the active segment beside the *same* interrupted copy across both sides of publication. The accompanying test closes that slice without changing production code. This is not a deployment decision or closure of the full S4 gate.

## Scope and source

- Audit base: `780c5adacb5ef83c422b43b9ad8e07fe60e0b9a5` (tree `396171e961506587e2dd8f397905ccb5fece9a2b`), detached in the task worktree. Measured source: immutable export of `3e29cc7a9108e350cc5dbaf12f37f6a8b5474d6d` (tree `01647902c6f2fcc974b72c5e8c72215e3ee81951`). The base differs only under `docs/`; `crates/` is `04b429726a0e8e62b8d605a2c9ff1b7d25ed0d8f` in both.
- Criteria: `docs/PHASE3_PLAN.md:137` (pack torn-append recovery and scrub; GC sweep is a separate requirement); `docs/PACK_STORAGE.md:106` and `docs/PACK_STORAGE.md:129` (internal reclaim authority and crash rules); `docs/evidence/SERVER_QUALIFICATION_3E29CC7.md:68` and `docs/evidence/SERVER_QUALIFICATION_3E29CC7.md:149` (independent review and three cut families). The Gate 11 warning at `docs/PACK_STORAGE.md:97` describes the older layout, not the reservation behavior measured here.
- Mac13,2, macOS 27.0.1 (26A434), aarch64-apple-darwin, local journaled APFS `/dev/disk3s5`, Homebrew cargo/rustc 1.94.1 (`e408947bfd200af42db322daf0fadfe7e26d3bd1`). Private mode-0700 `/tmp/s4.vCbvt`, `umask 077`, `TMPDIR=/tmp/s4.vCbvt/t`; fresh short harness children. Harness servers listened only on ephemeral loopback ports and were signalled by their owning harness. No live store or shared server was used. No competing-load sampling was done.

## Invariants and exact cut coverage

| Family | Code audit at `3e29cc7` | Existing deterministic checks rerun |
|---|---|---|
| Reservation and copy, before switch | `crates/ssync-server/src/packfile/lifecycle.rs:273` holds the append gate through the initial fence, zero-row reservation, active advance, and source capture. The gate is released for copying; the target is verified and synced (`lifecycle.rs:608`). A writer can fence a later segment without committing copy bytes (`crates/ssync-server/src/packfile.rs:1189`). Startup recognizes the reserved row and removes its leftover; a later file with no row must be the sole contiguous uncommitted file. Startup verifies the committed prefix before recovery cuts and keeps no bytes past that prefix (`packfile.rs:586`, `packfile.rs:737`), even from a complete but unfenced record. | `surveyed`, `reserved`, `created`, `payload` (header only), `record`, `copied`; reservation `committed-written`, `committed-synced`, `committed-renamed`, `committed-directory-synced`; unfenced upload beside an interrupted copy and beside an abandoned copy; two unreserved files refused without destructive recovery. |
| Switch boundary | Under the append gate, fence any pending writes; revalidate source boundary, eligibility and copied locations. Publish a single checksummed boundary from the latest committed map (source zero, copy live, later committed rows intact). A failed publication can have renamed already, so poison writes and keep both files (`lifecycle.rs:420`, `lifecycle.rs:475`; scratch sync, rename, directory sync and read-back at `crates/ssync-server/src/packfile/namespace.rs:226`). | `switched` immediately after boundary publication, before in-memory relocation; separate concurrent repair/mark conflict checks refuse stale copies, then retry through a switched cut. Existing fenced-upload-during-copy check completes the rewrite before reopening. |
| Retired leftovers | Boundary, not index or file existence, determines authority. Startup filters stale retired ledger rows, drops the leftover file and preserves the zero row (`packfile.rs:560`, `packfile.rs:767`). An offline scan skips zero rows; a relocated stale index is rejected until rebuilt by a later successful publication. Existing pinned readers finish on the old inode; a live scrub that encounters retirement can recapture, while an offline capture refuses the changed generation (`lifecycle.rs:485`, `lifecycle.rs:509`, `lifecycle.rs:544`, `crates/ssync-server/src/packfile/scan.rs:207`, `scan.rs:313`). | `ledger`, `indexed` (both pre-unlink), synthetic retired leftover and stale ledger, scrub recapture and pinned reader, offline verify before/after index refresh as applicable. |

`lifecycle.rs` and `packfile.rs` above refer to `crates/ssync-server/src/packfile/lifecycle.rs` and `crates/ssync-server/src/packfile.rs`. Eligibility uses only authoritative pack state: strictly >30% superseded damage, none awaiting repair, no GC-plan input (`lifecycle.rs:108`, `lifecycle.rs:150`, `lifecycle.rs:225`).

The added regression (`crates/ssync-server/src/packfile/lifecycle.rs:1971`) fences one new record into segment 2 from the first `record` hook while segment 1 is still the copy. It then interrupts the **same** reclaim at `record`, `copied`, all four low-level `committed-*` hooks **on the switch publication** (not the reservation or nested append fence), `switched`, `ledger`, and `indexed`. At each cut it checks exact boundary rows, which generation is live, leftover removal, and bytes of all four seeded IDs and the fenced upload on reopen. It checks the full scrub ID set and no unrepaired damage, the exact offline stale-index refusal where expected, retry beyond the committed tail on pre-switch cuts, clean offline verification after recovery, and byte-exact second reopen. This is a deterministic append/fence interleaving inside an unlocked copy, not concurrent HTTP and not a process killed at those hooks. The post-rename result is what a same-kernel reopen sees; it is not a statement about which rename survives power loss. The test-only delta was run separately against the same exported production source.

## Reproduction and results

Run from `git archive 3e29cc7` extracted under the private root; preserve the short `TMPDIR` and use a fresh root per repeat:

```sh
umask 077
export TMPDIR="$S/t"
cargo test --locked --offline --no-default-features -j 4 -p ssync-server --lib packfile::lifecycle::tests
cargo build --release --locked --offline --no-default-features -j 4 -p ssync-server -p ssync-storage-q1
B="$S/src/target/release"
"$B/ssync-storage-q1" --server "$B/ssync-server" --work "$S/r" --report "$S/r.json" reclaim
"$B/ssync-storage-q1" --server "$B/ssync-server" --work "$S/p" --report "$S/p.json" reclaim --bg-put-writers 2 --bg-put-probe
"$B/ssync-storage-q1" --server "$B/ssync-server" --work "$S/c" --report "$S/c.json" crash --rounds 20 --batch 64 --concurrency 4
```

Existing lifecycle suite: exit 0, **18/18** (9.07 s). Release build: exit 0, no diagnostic feature. Same lifecycle command with only the new test applied: exit 0, **19/19** (11.50 s; nine iterations in the added test).

All harness runs used seed 1 on loopback HTTP/1.1, serially:

| Run (UTC, 2026-12-06) | Exit and exact measured coverage |
|---|---|
| `r` 23:37:51–23:38:44 | **0**, 9/9 integrity and 2/2 latency checks. Two batch writers (16 frames/request), two readers, plus repair PUTs. 714 repair acknowledgments, 25 overlapping background batch requests, 57 overlapping reads. 5,504/5,504 exact before and after graceful restart (3,504 background objects); scrub complete, offline verify 100,288,143 payload B, zero problems. 42,724,247 superseded record B; output pack bytes exactly live records. Max overlapping upload 198.8 ms (limit 1,000 ms); crossing PUT 116.3 ms (dynamic bound 432 ms). |
| `p` 23:38:44–23:39:37 | **0**, 9/9 integrity and 2/2 latency checks. Same, plus two single-PUT writers and same-shard probe. 708 repair acknowledgments, 13 overlapping background batch requests, 33 overlapping background PUTs, 34 overlapping reads. 3,425/3,425 exact before and after graceful restart (1,425 background objects); scrub complete, offline verify 99,199,384 payload B, zero problems. 42,400,365 superseded record B; output pack bytes exactly live records. Max overlapping upload 897.6 ms (limit 1,000 ms); crossing PUT 237.7 ms (dynamic bound 470 ms). |
| `c` 23:39:37–23:40:22 | **3**, 6/6 integrity; solely `crash.power_loss=NOT_IMPLEMENTED`. 20 own-child SIGKILLs during batch traffic; 350 acknowledged batches (22,400 objects) and 80 unknown batches (5,120 objects retried). Zero failed restarts, missing acknowledged objects, wrong bytes or failed retries. Final offline verify: 27,520 blobs, 226,119,237 payload B, zero problems; 228,100,677 pack B equals expected framed bytes. No active reclaim or single-PUT/log workload in this run. |

`r` and `p` used 2,000 seeded packed objects (32,768–65,535 B) each and both had zero failed background uploads or failed/inexact background reads. Their clean shutdown/restart, scrub and offline verify occur **after** the rewrite, not at a forced cut (`crates/ssync-storage-q1/src/reclaim.rs:695`). The SIGKILL drill is an independent batch-only process-restart check (`crates/ssync-storage-q1/src/main.rs:1032`).

## Provenance (SHA-256)

Raw local logs/reports in `/tmp/s4.vCbvt`; do not depend on scratch surviving for the summary above. Binary paths relative to the compiled export:

| Artifact | SHA-256 |
|---|---|
| `source.tar` (`git archive --format=tar 3e29cc7`) | `641553edc3deda81b5ed8876b7274c04d6ad9496ae1247a65089fd76e4d67611` |
| `Cargo.lock` | `3d5c3861ebc87017b9ef09e63680ea07329c8494a2cec15ff54cd3537ea46a14` |
| `target/release/ssync-server` | `fd3df14e145013ea3f6686e2873c269f87419c8036a8f99b62193d44267e94cc` |
| `target/release/ssync-storage-q1` | `dcb3200282828f5bdeaf1707ea2c8b083cb29735b85c0b5dc312e43c33c644cc` |
| `lifecycle.log` (baseline) | `cce3fbffa56698ec925cf7aa0888ac46635c82b8aa9021c0c74f5e8d466127d1` |
| `build.log` | `29020c908c626dc4f6073b302472873d3ff2c5e8cf1e1ffcd9e5752eb9952833` |
| `r.json` | `d86537a8b24d84be2d943f607b806163ca5fd9319c6f2747845523aa6d968984` |
| `p.json` | `f712c275ec65a7f3a7dc0c18f3f03087c3eea8bb8e0909ae113e57bd611033b0` |
| `c.json` | `8dad7795175deeca96cf2a7f72b8890a631b701a20599c5865c6d637624aa15d` |
| `regression.log` (test-only delta) | `d9612af74b9a13ba19a48217b32d1b5ad42baef324f0fe68ae74797913502475` |

Each JSON independently reports the same server SHA-256 as above; that hash also matches the prior evidence. The harness was built from the same pinned source here, but its binary hash differs from the earlier build; the hashes are not substituted for one another.

## Exclusions and remaining gates

- No real crash timed at a reclaim hook, no storage flush/drop model, power cut, reboot/remount, native NVMe/Linux scale or starvation qualification. SIGKILL preserves OS cache. One latency sample per workload is not a bound.
- No GC-candidate signoff: frozen v1 `409 sweep_disabled` leaves candidates report-only. No GC candidate was deleted or authorized by this audit. Internal reclaim discards superseded damaged bytes only.
- No breadth claims for plan-scale pack count, mixed loose/pack scrub, all read APIs, quota/media fault repair, or another candidate SHA. The post-cut scrub is packed-only. Unrecorded committed damage remains a fail-closed case, not covered by a new operator recovery claim.
