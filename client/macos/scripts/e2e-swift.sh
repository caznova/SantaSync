#!/bin/bash
# Unshimmed paired test: real Swift DaemonClient -> real ssync-mac-daemon -> Core test server.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="$PWD/target"
cargo build --locked -p ssync-mac-daemon --bin ssync-mac-daemon --example testserver
scratch=$(mktemp -d)
fifo="$scratch/server.stdin"
output="$scratch/server.out"
srv=
cleanup() {
    exec 3>&-
    if [[ -n "$srv" ]]; then
        kill "$srv" 2>/dev/null || true
        wait "$srv" 2>/dev/null || true
    fi
    rm -f "$fifo" "$output"
    rmdir "$scratch"
}
trap cleanup EXIT
mkfifo "$fifo"
# Opening read/write avoids blocking startup if the server fails before opening stdin.
exec 3<>"$fifo"
"$CARGO_TARGET_DIR/debug/examples/testserver" < "$fifo" > "$output" 3>&- & srv=$!
for _ in $(seq 50); do
    [[ -s "$output" ]] && break
    kill -0 "$srv" 2>/dev/null || break
    sleep 0.1
done
if ! IFS= read -r SSYNC_E2E_SERVER < "$output" || [[ "$SSYNC_E2E_SERVER" != http://*\ * ]]; then
    echo 'sSync test server did not report an endpoint' >&2
    exit 1
fi
export SSYNC_E2E_SERVER
export SSYNC_MAC_DAEMON="$CARGO_TARGET_DIR/debug/ssync-mac-daemon"
cd SsyncMacApp && swift test --filter RealDaemonDurableTests
