#!/usr/bin/env bash
# Replay the server-only S4/Q1 storage runs in a disposable Linux container.
#
#   run-linux.sh <source.tar from `git archive`> <evidence dir> [builder image]
#
# Builds ssync-server and ssync-storage-q1 (--locked, release) from the
# archive, then runs the scale and crash scenarios with data on a fresh named
# Docker volume (ext4 on the Docker VM disk), --network none, loopback only.
# Nothing outside the evidence directory and that volume is written; the
# volume is removed at the end. Exit 0 = all gates pass, 3 = only
# qualification targets (throughput/GC compaction/reclaim stall/power loss)
# unmet or unimplemented, else failure.
set -euo pipefail
src=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
out=$(mkdir -p "$2" && cd "$2" && pwd)
image=${3:-ssync-server:fence3-4d204321-builder}
objects=${Q1_OBJECTS:-100000}
vol=ssync-q1-$$-$(date +%s)
docker volume create "$vol" >/dev/null
trap 'docker volume rm -f "$vol" >/dev/null' EXIT

docker run --rm --pull=never --entrypoint bash -v "$src:/in/source.tar:ro" -v "$out:/out" "$image" -ec '
  mkdir /b && cd /b && tar xf /in/source.tar
  rustc -V; cargo -V
  cargo build --jobs 8 --locked --release -p ssync-server -p ssync-storage-q1
  cp target/release/ssync-server target/release/ssync-storage-q1 /out/
  cargo test --jobs 8 --locked --release -p ssync-storage-q1
  sha256sum /out/ssync-server /out/ssync-storage-q1
' > "$out/linux-build.log" 2>&1
echo $? > "$out/linux-build.exit"

status=0
run() {
  local name=$1; shift
  set +e
  docker run --rm --pull=never --network none --entrypoint bash \
    -v "$out:/out" -v "$vol:/q1" "$image" -c '
      set -e; grep -E " /q1 " /proc/mounts; uname -a
      exec /out/ssync-storage-q1 --server /out/ssync-server --work /q1/'"$name"' \
        --report /out/'"$name"'.json "$@"' run "$@" > "$out/$name.log" 2>&1
  local rc=$?
  set -e
  echo "$rc" > "$out/$name.exit"
  if [ "$rc" -ne 0 ] && [ "$rc" -ne 3 ]; then status=1; elif [ "$rc" -eq 3 ] && [ "$status" -eq 0 ]; then status=3; fi
}
run scale-batch scale --objects "$objects" --batch 1024 --concurrency 8
run scale-put scale --objects "${Q1_PUT_OBJECTS:-20000}" --batch 0 --concurrency 8
run crash crash --rounds "${Q1_CRASH_ROUNDS:-20}" --batch 64 --concurrency 4
run reclaim reclaim
sum=sha256sum; command -v sha256sum >/dev/null || sum="shasum -a 256"
(cd "$out" && $sum ssync-server ssync-storage-q1 ./*.json ./*.log ./*.exit > SHA256SUMS)
exit "$status"
