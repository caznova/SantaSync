# `--batch-small` stock vs opt-in A/B: CazNas DEV, loopback only

**Bounded functional PASS on one loopback tmpfs venue, for this binary pair only.** This is not a LAN result, not evidence of a speedup for stock (default-off) clients, not 100k-scale evidence and not a release gate.

## Binaries

| | Source | sha256 | Bytes |
|---|---|---|---|
| Client `ssync` | sSync-client `cf00d5c7` (this topic: `8d911ba2` + CLI flag) | `9ca3b7fad213d4f5487e0b5296f6d2a7ec678d5bee7eef05e561984d80f92f90` | 16,055,312 |
| Server `ssync-server` | sSync-server `53535387` | `b52b7c83f9b94619dca3c9f568ff5c80df4dc87a91cc40bfd7f084b468059866` | 8,506,752 |

Both came from a clean `git archive` and were built with `cargo build --offline --locked --release` in `rust:1.99.0-bookworm` (`rust@sha256:114c7a44…04d6`), linux/amd64 under emulation, with `--network none` and `OPENSSL_NO_VENDOR=1 OPENSSL_STATIC=1`. The Cargo.lock sha256 values are `c997d31e…bd5` for the client and `3d5c3861…a14` for the server. The builds are not bit-reproducible. The harness checked both digests on the NAS after upload, and the dynamic linker reported 0 unresolved libraries.

## Server capability and defaults at `53535387`

`capabilities()` always advertises `batch_blobs`, `fetch_batch`, `blob_16m_framed`, `packfile` and `h2`. It adds `checkpoint` and `gc` only when they are enabled. The live `/v1/health` of every arm returned exactly `batch_blobs,fetch_batch,blob_16m_framed,packfile,h2`. `POST /v1/blobs/batch` goes through the same upload admission as single PUTs: an auth-first role check, Content-Length enforcement under limits, and the upload permit. It is capped at 64 MiB per request with an 8 MiB in-memory staging cap, and it has a 120 s receive timeout under limits. The server ran with default flags plus `--audit-json`, which is only used to count requests. Limits, scrub, gc and checkpoint were off. The rate-refusal path was therefore not exercised live. It is covered by the CLI test below and by `tests/batch.rs`.

## Venue and procedure (`run.py`)

- NAS: x86_64, 12 cores, nonroot account. Private 0700 dir under `/dev/shm` (tmpfs). Server bound to `127.0.0.1:0`. Every arm got a fresh server, store, random token and password, and fresh client state. No Studio listener, no persistent service.
- Gates before every arm: `/dev/shm` at least 1 GiB free and load1 at most 6.0. Both held: load1 was 1.53–3.20 and free space 3.99 GB.
- Fixture: seeded (`ssync-batch-small-ab-v1`) and deterministic. N files across 50 directories, each 1–4096 B, generated once per invocation and shared by both arms.
- Each arm ran `init`, then `import --jobs 8 --no-thumbs [--batch-small]`, then `join` with a separate state, then `get / --jobs 8`, then `diff -r` and a manifest hash. Request counts are server `request_end` audit events within each step window. Wall time is `date` around a `timeout 600` command on the NAS and includes process start and exit.
- Order: 1k with 1 round (stock, opt-in). 10k with 3 rounds alternating as S,B / B,S / S,B.
- Cleanup was verified on every invocation: run dir removed, 0 residual dirs, 0 residual `ssync`/`ssync-server` processes, and `/dev/shm` free space back to 4,022,759,424.

## Results (all exits 0, every restore byte-identical)

| Fixture | Arm | Import s | Import files/s | Import requests | get s | Restore requests | Store B |
|---|---|---|---|---|---|---|---|
| 1k / 2,087,002 B | stock | 0.682 | 1,466 | 1000 PUT, 2 append, 1 log page, 1 vault | 1.174 | 1000 GET | 2,478,560 |
| 1k | batch_small | 0.377 | 2,653 | **32 batch**, 0 PUT, 2 append, 1 log page, 1 vault, 1 stats | 1.052 | 1000 GET | 2,469,681 |
| 10k / 20,297,847 B | stock ×3 | 5.446 / 5.781 / 5.434 | 1,836 / 1,730 / 1,840 | 10000 PUT, 11 append, 1 log page, 1 vault | 8.882 / 9.035 / 8.758 | 10000 GET | ~24.18 MB |
| 10k | batch_small ×3 | 2.608 / 2.689 / 2.707 | 3,834 / 3,719 / 3,694 | **313 batch**, 0 PUT, 11 append, 1 log page, 1 vault, 1 stats | 8.907 / 9.063 / 8.727 | 10000 GET | ~24.10 MB |

Fixture manifests: 1k `75a394cc…0ff2`, 10k `065357c2…cb0b`. The restored manifest equals the fixture manifest in every arm. All import responses were 2xx, and there were no 4xx/5xx responses. The full per-arm records are in `ab-1k.json` and `ab-10k.json`.

## Limitations

- Loopback on tmpfs on one host. These numbers say nothing about LAN transport, real disks or durability under power loss.
- Only one to three samples per arm. The files/s figures are arithmetic on those samples, not rates to compare with the Row 1 `≥5,000/s` gate.
- Restore is unchanged by design: it uses one GET per file, and `get` time is the same in both arms.
- Stock clients see no change because the flag defaults to off. Nothing here claims a stock speedup.
- The server ran without limits, so `rate_limited`/`upload_busy` were never produced live.
- No 100k run. Any 100k run should use this harness only after the owner signs off on the bounded result.
