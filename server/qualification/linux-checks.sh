#!/usr/bin/env bash
# Run inside the disposable tooling image, with a writable source copy at /work.
# Provision dependencies with cargo fetch --locked before disabling networking.
# Logs are evidence, not a qualification/deployment approval.
set -uo pipefail
out=${1:?usage: linux-checks.sh /absolute/evidence-directory}
mkdir -p "$out"
# Refuse overlapping runs: root/non-root phases share Cargo output ownership.
exec 9>/tmp/ssync-linux-checks.lock
flock -n 9 || { echo 'another check runner is active' >&2; exit 2; }
failed=0
run() {
    local name=$1
    shift
    "$@" >"$out/$name.log" 2>&1
    local code=$?
    printf '%s\n' "$code" >"$out/$name.exit"
    printf '%s: exit %s\n' "$name" "$code"
    if (( code != 0 )); then failed=1; fi
}
if [[ $(id -u) != 0 ]]; then
    echo 'Run as container root: the runner also executes the suite as uid 10001.' >&2
    exit 2
fi
run toolchain bash -ec 'id; uname -a; rustc -Vv; cargo -V; cargo fmt --version; cargo clippy --version; runuser -u checker -- id'
run fmt cargo fmt --all --check
run clippy cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
run parallel-root cargo test --workspace --all-features --locked --offline
permission=checkpoint::tests::unwritable_staging_directory_fails_without_touching_the_slot
run permission-root cargo test -p ssync-server --lib --locked --offline "$permission" -- --exact --nocapture
# Cargo needs writable target/source/cache for the non-root invocation. This
# runner must only be used on disposable copies, never host-mounted checkouts.
chown -R 10001:10001 /work /usr/local/cargo || exit 2
run parallel-nonroot runuser -u checker -- cargo test --workspace --all-features --locked --offline
run permission-nonroot runuser -u checker -- cargo test -p ssync-server --lib --locked --offline "$permission" -- --exact --nocapture
run fd-repeat runuser -u checker -- bash -c '
    set -e
    for i in {1..20}; do
        cargo test -p ssync-server --lib --locked --offline gc_inventory::tests:: -- --test-threads=16
    done
'
exit "$failed"
