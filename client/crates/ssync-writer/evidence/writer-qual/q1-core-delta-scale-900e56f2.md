# Q1 Core delta at 10 GiB — 2026-12-13

Test-only changes on `900e56f2ff07d98fdcab25937d527489ff130f5b`. One passing macOS 27.0.1 arm64 release run (Rust/Cargo 1.94.1), locked and offline. Test executable SHA-256: `62a8e9939a6b666c2699ce134446675b7befc04a0e9cb68729d2e75f8ebf6cb6`.

## Overwrite payload, not wire

| Body type | Newly stored/committed | Attempted at the `Remote` boundary |
|---|---:|---:|
| Encrypted blob PUT | 13 / 109,052,502 B | 14 / 117,441,156 B |
| Encrypted log append | 1 / 42,545 B | 2 / 85,090 B |
| Total | **109,095,047 B (1.016027%)** | **117,526,246 B (1.094548%)** |

Denominator: 10,737,418,240 logical file bytes (10 GiB). The overwrite flipped one bit in each of 107,374,182 consecutive bytes (`floor(size / 100)`) starting at offset 4,294,967,296. It touched 13 of 1,280 8 MiB chunks, including a partial final chunk. The same node was overwritten; exactly those 13 IDs changed and 1,267 were reused. The baseline, excluded from the percentages, stored 1,280 blob bodies (10,737,477,120 B) and one 41,226 B log frame.

Core `Vault::upload_stream` used delta on and compression off. The in-process peer counted actual body lengths at call entry, counted new storage only after file sync, and cross-checked new storage against on-disk blob sizes and committed log frames. The peer rejected the first overwrite PUT before storing it, then lost the first overwrite append acknowledgement after committing it. Core retried both; the append replay matched the same record ID and bytes. Success acknowledgements accounted for 13 blob bodies and one append body; no batch or checkpoint PUT was permitted. Fixture record IDs stored alongside log frames are not counted as log payload.

A new Core client with separate, initially empty database and cache directories synced a reopened peer. `FileReader::read_next` streamed 8 MiB at a time, comparing every byte against the edited generator, verifying Core's whole-file digest at the final chunk, and checking EOF. The reader made exactly 1,280 peer GETs. No source, restore output, or entire blob collection was held in RAM.

## Run bounds

Before running, source inspection confirmed that Core fingerprints/seals chunk-by-chunk and retains manifest metadata, and that `read_next` supports bounded reads with a rolling whole-file hash. Scratch was mode 0700 on local internal APFS; passing preflight saw 2,333,757,419,520 free bytes and 137,438,953,472 bytes RAM with 56% system memory free. The runner requires at least 40 GiB free disk, 8 GiB RAM and 30% system memory free. The sandbox denied `network*` (same-profile loopback refusal verified) and writes outside scratch except `/dev/null`. No listeners, HTTP servers, NAS, or low-space tests were used.

- Pass: 1 test, 184.433 s wall time, peak RSS **98,025,472 B (93.48 MiB)** for the Core + peer process, measured by macOS `wait4`.
- Limits: 512 MiB RSS watchdog (20 ms polls, final high-water check, not a kernel RSS ceiling), 240 s wall, 240/241 s soft/hard CPU, 11 GiB per file. Fixture caps stored blob count and log size/count and bounds each payload read before allocation.
- An earlier run with the same limits tripped the watchdog during restore (542,998,528 B peak, 125.729 s). The passing run pre-sized each fixture read from validated file metadata rather than growing a buffer, and explicitly locked the writer before opening the reader. The RSS limit was not raised.
- Also passed under the deny-network sandbox: the prior 800 MiB body/restore gate and ordinary delta restart/unlinkability regression. The runner refused a binary missing the selected ignored test.

This advances the Core **payload** qualification only. It does not prove the `<2% wire` gate (`docs/PHASE3_PLAN.md:89`): request/control metadata, HTTP/TLS framing, and transport traffic were not measured. No queued or scattered edit was run. Writer CLI directory import and key reuse policy were unchanged.

## Reproduce

From the repo root on macOS with a populated offline Cargo registry:

```sh
umask 077
scratch=$(mktemp -d /private/tmp/ssync-q1.XXXXXXXX)
mkdir "$scratch/cargo" "$scratch/tmp"
cp -cR "${CARGO_HOME:-$HOME/.cargo}/registry" "$scratch/cargo/registry"
cargo_bin=$(command -v cargo)
profile="(version 1) (allow default) (deny network*) (deny file-write*) (allow file-write* (subpath \"$scratch\") (literal \"/dev/null\"))"
/usr/bin/sandbox-exec -p "$profile" /usr/bin/env -i PATH="$(dirname "$cargo_bin"):/usr/bin:/bin" \
  HOME="$scratch" CARGO_HOME="$scratch/cargo" CARGO_TARGET_DIR="$scratch/target" \
  TMPDIR="$scratch/tmp" "$cargo_bin" test --offline --locked --release -j 4 \
  -p ssync-core --test vault --no-run
python3 -I crates/ssync-writer/tests/run_q1_material.py \
  "$scratch" "$scratch/target/release/deps/VAULT_TEST_BINARY" core-delta
```

Use the executable name printed by Cargo. Remove only your private scratch directory after the runner exits.
