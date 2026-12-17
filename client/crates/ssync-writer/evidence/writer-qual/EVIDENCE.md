# ssync-writer encoding qualification (compression / delta / wire)

Scope: `crates/ssync-writer` tests and evidence only. No source change in writer, format, core, net,
CLI, Android or Apple. No regression was confirmed, so nothing was fixed.

## Pins

| Item | Value |
| --- | --- |
| Client base | `8c51b4a3` (branch `studio/writer-qual`) |
| Server source | sSync-server `3a94dfc`, `cargo build --release --locked --offline -p ssync-server` |
| Server binary SHA-256 | `cff5ab9deb566dfa0ce2e24d8ae80eb0c5b57883797eaed08b0a73094f895c5e` (the hash pinned in `macos/scripts`) |
| Server flags | `--enable-limits`, default tuning (2 uploads per credential, 8 global) |
| Host | macOS, rustc 1.94.1, loopback HTTP, debug test profile (`ssync-format` at opt-level 3) |

Fixtures are generated in temp directories and removed on exit. Log and test-file hashes: `SHA256SUMS`.

## What the gates are

- Writer gate (`af76ab19`, `36afe270`, `060b1f91`): CLI import writes adaptive v2 chunks with
  per-chunk adaptive Zstd and resumes with the staged encoding. It has **no** same-node delta; every
  changed file becomes a new node under a fresh key (`CLIENT_API.md`: "does not perform same-node overwrites").
- 1% wire gate (`81f47b7e`): `ssync-core` ordinary and durable uploads only
  (`adaptive_writer.rs`, `writer_wire.rs`), compression off, delta on, 800 MiB incompressible source.

No archived numeric output of the earlier 1% run exists in this repository or in
`~/work/ssync-server-work`; only the tests. The comparison below is a fresh run of those tests, unmodified.

## Results

### 1. Core 1% gate reproduced (`core-one-percent.log`)

| Path | Source | Changed | Overwrite bytes | Ratio | Reused |
| --- | --- | --- | --- | --- | --- |
| MemoryRemote bodies (PUT + log) | 838,860,800 | 8,388,608 | 8,392,247 | 1.000434% | 99/100 |
| Real HTTP, ordinary (TCP up) | 838,860,800 | 8,388,608 | 8,393,966 | 1.000639% | 99/100 |
| Real HTTP, durable (TCP up) | 838,860,800 | 8,388,608 | 8,394,115 | 1.000656% | 99/100 |

All three pass the `< 2%` bound; both HTTP runs read back all 838,860,800 bytes.

### 2. CLI import: a 1% edit is not a saving (`real-wire320.log`, `real-wire64.log`)

Two files per run (hex text, noise), 1% of each overwritten in place inside one chunk. TCP up counts
every client-to-server payload byte.

| Phase | 2 x 320 MiB TCP up | Ratio | 2 x 64 MiB TCP up | Ratio |
| --- | --- | --- | --- | --- |
| Initial, compression on | 510,132,999 | 76.0157% | 102,009,617 | 76.0031% |
| Unchanged re-import | 186 | 0.0000% | 186 | 0.0001% |
| 1% edit | 510,130,707 | 76.0154% | 102,009,795 | 76.0032% |
| Compression off (new destination) | 671,118,698 | 100.0045% | 134,230,504 | 100.0095% |

- **Safe no-op:** an unchanged re-import sends one 186-byte request, 0 blobs, 0 log bytes.
- **Actual saving:** compression only. The text file is stored at about 52% of its size; noise is
  stored raw to the byte (`plain + 46` per chunk). Compression-off blob bytes equal the raw
  size exactly (671,092,320 and 134,219,200).
- **No delta saving:** the 1% edit re-sends both files in full (80/80 and 32/32 new blobs, 0 reused)
  and the previous versions stay stored. This is the documented design, not a regression, but the
  `< 2%` claim does not apply to `ssync import`.
- Non-blob, non-log framing is 23,036 bytes per 80 PUTs (under 0.005%).
- Every phase was restored chunk by chunk over HTTP and matched the source BLAKE3.

### 3. Compression decisions (`encoding-default.log`)

16 files, 19 chunks, 21,834,339 plaintext bytes: 17,296,291 stored with compression, 21,835,213
without (exactly `plain + 46 x chunks`). All round-trip in both modes.

| Class | Cases | Stored vs raw |
| --- | --- | --- |
| Saving kept | `notes.txt`, `zeros.bin`, `small.txt`, `dir.zip/readme`, second chunk of `mixed.dat` and `clip` | smaller by more than 10% |
| Safe no-op, nothing to gain | `noise.bin`, `tiny.txt`, `marginal.dat` (7.4 bits/byte), `head-zero.dat` | exactly raw |
| Safe no-op, saving missed | `Photo.JPG`, `scan.pdf`, `archive.tar.gz` (hex text under a skipped name), `gzip-magic`, `head-noise.dat` (4 KiB noise then 1 MiB zeros) | exactly raw |

A skipped or discarded attempt never costs more than the raw frame. The "saving missed" rows are the
name, magic and 4 KiB-probe heuristics of `FORMAT.md` working as specified: about 49% is left unclaimed
on mislabelled text, and nearly 100% on `head-noise.dat`. The decision is per chunk, so a later chunk
of a skipped-head file still compresses.

### 4. Resume and option change (`encoding-default.log`)

A two-chunk import interrupted after PUT 0 and resumed with `compression: false` keeps the compressed
chunk 0 (not re-sent), writes chunk 1 raw, and reads back intact. Mixed encodings in one file are valid.

### 5. Memory (`real-wire*.log`)

Process peak RSS of the whole test process. The baseline is taken after vault setup and fixture
generation, before the first import:

| Run | Chunk | Baseline peak | Final peak |
| --- | --- | --- | --- |
| 2 x 64 MiB, jobs 2 | 4 MiB | 81,756,160 | 124,452,864 |
| 2 x 320 MiB, jobs 2 | 8 MiB | 81,756,160 | 84,869,120 |

Peak stays under 125 MiB and does not grow with file size (640 MiB of source per run).

An earlier 2 x 320 MiB run at default `jobs` (16) gave identical wire numbers and a final peak of
105,152,512; its log was overwritten by the rerun and is not in `SHA256SUMS`.

### 6. Found while measuring: default `jobs` against upload limits (`real-busy.log`)

With the server's `--enable-limits` defaults, `ssync-writer` at default `jobs` (16) sends up to four
4 MiB PUTs at once. Eight 4 MiB files through `ImportRetries` failed with
`RateLimited { code: "upload_busy", retry_after: 1s }` after 5 blobs landed and nothing was
published. `ImportRetries` retries only `Network` errors. A rerun with `jobs: 2` imported all 8 with
exactly 8 blobs stored (33,554,800 bytes), so the landed candidates were reused and nothing was orphaned.
Files of 256 MiB and above use 8 MiB chunks, which caps the window at two PUTs, so the 320 MiB run
passed at default `jobs`.

Not fixed here: it is not a compression or delta regression, limits are opt-in, the failure is
resumable, and the choice of retry policy touches the CLI/net contract.

## Suite

`suite.log`: `cargo test -p ssync-writer --locked --offline` passes (115 integration tests, 27 unit,
doctests); `cargo clippy -p ssync-writer --tests -- -D warnings` and `cargo fmt --check` are clean.
New tests: `tests/cases/encoding.rs` (3 default, 2 `#[ignore]` needing `SSYNC_SERVER_BIN`).

## Remaining gaps

1. No delta for CLI import; a 1% edit costs the whole file. Needs a product decision, not a writer fix.
2. `upload_busy` aborts a default-`jobs` import against a limits-enabled server (section 6). Not fixed.
3. No earlier numeric 1% evidence was found to diff against; section 1 is a fresh run only.
4. Largest file measured is 320 MiB (8 MiB tier). The 16 MiB tier (over 1 TiB), the 10-50 GB
   `P3-Q1` scale and kill/resume at that scale were not run.
5. Loopback plain HTTP only: no TLS framing, no real network. RSS is a whole-process high-water mark
   in a debug build, not an allocator-level bound.
6. Compression corpus is synthetic. Real PDFs, office files and media were not sampled, so the size
   of the "saving missed" class in practice is unmeasured.
7. Thumbnails were off in every run; thumbnail blobs are not in these byte counts.
8. macOS only; not run on Linux.

## Q1 single-chunk identity probe (client base `f76be38d`)

```sh
cargo test --locked --offline -p ssync-writer --test writer recovery::single_chunk_identity_across_interrupted_append -- --exact --nocapture
```

`q1-identity.log` records the actual per-file plaintext digests, staged and authenticated blob IDs,
peer membership, and pending/final record IDs from the passing run. Each case used a fresh loopback
`ssync-testserver` peer and SQLCipher writer state, six unchanged single-chunk files, and no thumbnails.
The cut was armed after all six successful PUT replies, with zero files acknowledged by append.
The retry reopened the same writer state; a separate, state-free HTTP client opened the vault and
verified the final log record cryptographically.

| Cut | Workers | Cut head | Staged | Stored at cut | Referenced | Stored final | PUTs total | Missing referenced | Excess unreferenced |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| POST not dispatched | 1 | 0 | 6 | 6 | 6 | 6 | 6 | 0 | 0 |
| POST landed, reply lost | 1 | 1 | 6 | 6 | 6 | 6 | 6 | 0 | 0 |
| POST not dispatched | 4 | 0 | 6 | 6 | 6 | 6 | 6 | 0 | 0 |
| POST landed, reply lost | 4 | 1 | 6 | 6 | 6 | 6 | 6 | 0 | 0 |

All staged digest/ID pairs matched the fresh client's authenticated references by file name. The one
final record used a new record ID if the POST never landed and retained the original ID if it did.
No discrepancy reproduced, so there is no production fix. Untested: interruption after one worker's
successful PUT while siblings still have journal work or PUTs in flight, and a delayed original POST
landing after the retry has observed it absent. This probe does not exercise process or server restarts.

## Q1 sibling staging at the 1,000-op boundary

```sh
cargo test -p ssync-writer --test writer sibling_stages_past_the_record_boundary -- --nocapture
cargo test -p ssync-writer -- --nocapture
```

`659d65a1` preserves the diagnostic and `q1-sibling-boundary.log`. With only the test
invariant changed (`fe699c0e`), the named 16-worker reproduction failed in 11.06s:
all five interrupted-append variants reused 1,000 of 1,016 IDs, left 16 excess and
zero missing, and sent 1,032 PUTs. All 16 excess IDs were the original staged IDs
of `f01000.bin`–`f01015.bin`.

The upload group commits staging before `Batch::add` flushes the first 1,000 ops.
At the cut, the pending record has 1,000 file receipts and 16 live sibling stages
not named in those receipts. On reopen, marker 2 and the outstanding ID trigger
`overlay_evidence` and snapshot restore. The old overlay joined staging and its
children through the outstanding receipts, so the sibling rows were lost with the
live database. The fix overlays generation-current stages and their encoding,
chunks and thumbnails in the same SQLite transaction as the proposal witnesses;
it does not promote staging to receipts or change append/replay rules. Resume
still validates the source identity, plaintext digest and remote blob presence.

Verified on `5f9e2d7e`, which includes integration base `95a88432`. Each row covers
pre-POST interruption, undispatched POST, lost reply after acceptance, and both
orders of the late-original/retry CAS race (the loser gets `HeadMismatch`).

| Workers | Unchanged files | Staged at cut | Staged IDs reused | PUTs | Missing | Excess |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1,016 | 1,004 | 1,004 | 1,016 | 0 | 0 |
| 4 | 1,016 | 1,008 | 1,008 | 1,016 | 0 | 0 |
| 16 | 1,016 | 1,016 | 1,016 | 1,016 | 0 | 0 |

Replacing `f01000.bin` with different bytes but the same length and mtime gave
that file a fresh ID at every worker count. All other staged IDs were reused; the
only excess was the replaced file's original blob, left untouched. The settled
PUT-failure control had zero excess and replaced only the candidate never stored.
The default writer suite passed (31 unit, 121 integration, 1 compile-fail doctest;
6 ignored). No 100k run, production NAS, or power test was used.
