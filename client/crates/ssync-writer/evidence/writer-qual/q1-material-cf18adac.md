# Q1 material: 10 GiB Writer interruption and resume (`cf18adac`)

One release-profile run on macOS 27.0.1 arm64, Rust/Cargo 1.94.1, with locked offline dependencies.
Production source and lockfile were unchanged from `cf18adac6f1ddd3e517d94c14b595b8c6afad1a2`;
only the integration test and its runner were added. The executable SHA-256 was
`b0d72dc17188791d4eeb36a13b953ec06019ea93a892d5277b41ff2ed3722021`.

| Observation | Result |
|---|---:|
| Generated and byte-compared | 10,737,418,240 bytes (10 GiB), 1,280 × 8 MiB |
| At interruption | 1,280 PUT attempts, 1,279 acknowledged, 1,280 staged; zero appends, head 0 |
| Resume presence probe | 1 missing-list call, 1,280 requested, 1 returned missing, zero single-blob HEAD probes |
| Resume upload | 1 PUT with a fresh ID; all 1,279 acknowledged IDs reused at their original offsets |
| Resume commit and readback | 1 append, head 1; 1,280 stored/referenced blobs, zero absent or excess |
| Wall time and peak RSS | 125.216 s; 105,168,896 bytes (100.30 MiB) |

Real `Writer::import` ran twice, with one worker and compression, thumbnails, and small-file batching
all off. The first test peer returned an injected transport error before storing the last PUT. The
second Writer and peer reopened the same SQLCipher state directory and local peer directory. The
peer wrote encrypted payloads to files, syncing each before acknowledgment; it retained only trace
metadata in memory. A third peer handle, without writer state, authenticated the persisted record,
opened each chunk, compared it byte-for-byte with the source, and checked EOF and the manifest digest.

Preflight found 2,344,423,772,160 bytes free on local APFS and 137,438,953,472 bytes of RAM with
55% system memory free. The mode-0700 scratch was disposable; the run sandbox denied networking
(loopback connect denied) and filesystem writes outside scratch except `/dev/null`. The runner
used a 240 s wall limit, 240 s soft/241 s hard CPU limit, 11 GiB per-file limit, and a 512 MiB
RSS watchdog polling every 20 ms. Peak RSS is macOS `wait4` high-water for the whole test process,
including the peer, not a kernel-enforced memory ceiling. An earlier unoptimized attempt was stopped
by the outer 120 s tool timeout during fixture generation and did not reach import.

This is an in-process transport interruption with persisted reopen, not a process kill, power-loss,
CLI HTTP, LAN, NAS, or low-space test. No listeners or shared payload data were used.

To reproduce on macOS with sufficient local headroom and a pre-populated offline Cargo registry:

```sh
umask 077
scratch=$(mktemp -d /private/tmp/ssync-q1.XXXXXXXX)
mkdir "$scratch/cargo" "$scratch/tmp"
cp -cR "${CARGO_HOME:-$HOME/.cargo}/registry" "$scratch/cargo/registry"
profile="(version 1) (allow default) (deny network*) (deny file-write*) (allow file-write* (subpath \"$scratch\") (literal \"/dev/null\"))"
/usr/bin/sandbox-exec -p "$profile" /usr/bin/env CARGO_HOME="$scratch/cargo" \
  CARGO_TARGET_DIR="$scratch/target" TMPDIR="$scratch/tmp" \
  cargo test --release --locked --offline -j 4 -p ssync-writer --test q1_material --no-run
python3 -I crates/ssync-writer/tests/run_q1_material.py "$scratch" "$scratch/target/release/deps/TEST_BINARY"
```

Substitute the executable name printed by Cargo. Remove only the private scratch directory after the runner exits.
