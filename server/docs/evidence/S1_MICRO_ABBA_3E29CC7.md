# S1 packed-micro single-PUT re-gate at `3e29cc7`

**FAIL on APFS: 0/5 quiet pairs reached the unchanged 4.0× threshold. Integrity passed in all 10 runs.**

| Pair | Order | A PUT/s | B PUT/s | A/B | Both quiet | ≥4.0× |
|---:|:---:|---:|---:|---:|:---:|:---:|
| 1 | AB | 173.72 | 53.86 | 3.226× | Yes | No |
| 2 | BA | 175.24 | 53.79 | 3.258× | Yes | No |
| 3 | AB | 169.89 | 53.09 | 3.200× | Yes | No |
| 4 | BA | 177.90 | 54.42 | 3.269× | Yes | No |
| 5 | AB | 173.82 | 52.79 | 3.292× | Yes | No |

Median throughputs: **173.82 PUT/s** (A) and **53.79 PUT/s** (B); ratio of medians **3.231×**, median paired ratio **3.258×**. All-run and quiet-only results are identical; nothing was excluded. The [per-run evidence](s1-micro-abba-3e29cc7.jsonl) contains the `putbench` reports (local paths and hostname masked) and sampled-window summaries in execution order.

## Method

| Role | Revision / build | Binary SHA-256 |
|---|---|---|
| A: candidate | `3e29cc7a9108e350cc5dbaf12f37f6a8b5474d6d`, clean `git archive` | `fd3df14e145013ea3f6686e2873c269f87419c8036a8f99b62193d44267e94cc` |
| B: pinned baseline | `90d9f5a0459828ff6a1607a0ca060dccb2b555ed`, reused and hash-checked against the prior pinned artifact | `19e4e08897ac26cc07690c1530f25c022c5f65332d39bb95193ddbea798fa22b` |
| Driver | Existing native `putbench` from the `ddaa149` session, used unchanged for both sides | `fcc950f40419e3caaf96a2f478ff47858e1e1b22fb6c5f8a72f79bf36ed5269c` |

Built A with `cargo build --offline --locked --release -p ssync-server --bin ssync-server`, default features, Rust 1.94.1 (`aarch64-apple-darwin`). `Cargo.lock` SHA-256: `3d5c3861ebc87017b9ef09e63680ea07329c8494a2cec15ff54cd3537ea46a14`.

Mac Studio (`Mac13,2`, M1 Ultra, 20 cores, 128 GiB, macOS 27.0.1 build `26A434`); `/dev/disk3s5` APFS Data volume on the internal APPLE SSD AP4096R (`disk0`). Each invocation used a nonexistent short child of a unique mode-`0700` `/private/tmp` scratch root with `umask 077`; all resulting work directories were `0700`. The driver started its own server at `127.0.0.1:0`, with isolated environment and synthetic data only. No live server, store, or configuration was used.

`putbench --server BIN --work FRESH --report REPORT --label A_OR_B --objects 4000 --min-bytes 16 --max-bytes 8192 --concurrency 16 --seed 1`

Five sequential pairs: `AB | BA | AB | BA | AB`. Throughput is acknowledged objects divided by monotonic ingest time; fresh-store PUT-path work is included, initial server launch and post-ingest checks are not. Pair ratios use unrounded throughputs and are evaluated individually at the unchanged `>=4.0x` threshold. The ratio of the two throughput medians is reported separately from the median of the five paired ratios.

## Quiet-window checks

Sampled one-minute load and the process table before launch, about every three seconds during each invocation, and immediately after. Checked for other ssync processes, builds (including Cargo/Rust and Xcode) and common storage/load benchmarks; excluded the owned harness and its direct children. Bracketed each invocation with 40 × 4 KiB append + `F_FULLFSYNC` on the same APFS volume and single-thread SHA-256 over 256 MiB. Used the historical contention bounds: one-minute load `<=16` and probe results `<=1.5×` the earlier quiet reference (5.174 ms flush p50; 111.9 ms SHA-256), with no sampled competing benchmark/build. All 10 windows passed these checks (2026-12-06 UTC, 23:01–23:10): one-minute load 2.369–4.831, flush p50 5.138–5.562 ms, SHA-256 113.4–153.5 ms, and zero competing matches across 166 in-run samples. This was a shared host, not an idle or reserved machine; system services (including `syspolicyd`) and a virtualization process remained active.

## Integrity

All ten runs exited `0` and passed all six harness integrity checks. Each run used the same 4,000 distinct objects totaling 16,510,414 payload bytes. The report validation checks HTTP `201` for every PUT (zero failures or existing-object replies), byte-for-byte GET of every object before and after a clean restart, exact `/v1/stats` counts and bytes, and offline verify of all 4,000 objects and 16,510,414 bytes with zero problems. The reported storage layout distinguishes the two paths: A stored the workload in packs (no loose blobs); B stored 4,000 loose blobs with exactly 16,510,414 loose bytes (no packs).

This is **packed micro single PUT**, not the 2,000-object 64–128 KiB **loose single-PUT** gate that failed on APFS. No loose re-gate was run, and no threshold or durability requirement changed. Loopback throughput and clean restart do not qualify LAN throughput or power-loss durability.
