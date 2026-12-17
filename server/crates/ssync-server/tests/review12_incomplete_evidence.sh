#!/bin/sh
# Stopped copy from a filesystem that uses named evidence stages, resumed on tmpfs.
set -eu
"${DOCKER:-docker}" run --rm -i --network none --tmpfs /disk:rw,size=16m,uid=10001,gid=10001 \
    --entrypoint sh "${SSYNC_IMAGE:-ssync-server:local}" -seu <<'TEST'
export SSYNC_DATA_DIR=/disk/data SSYNC_LISTEN=127.0.0.1:8787 SSYNC_TOKENS=tttttttttttttttttttttttttttttttttttttttt
ssync-server >/tmp/out 2>/tmp/err & pid=$!
trap 'if [ -n "$pid" ]; then kill "$pid" 2>/dev/null || :; wait "$pid" || :; fi' EXIT
for _ in $(seq 1 100); do curl -fsS http://127.0.0.1:8787/v1/health >/dev/null 2>&1 && break; kill -0 "$pid"; sleep .05; done
kill -TERM "$pid"; wait "$pid"; pid=''
cd /disk/data
dd if=/dev/zero bs=1M count=9 >>journal 2>/dev/null
stage=journal-evidence-Ab3d4e.incomplete
dd if=journal of="$stage" bs=4096 count=1 2>/dev/null
dd if=/dev/zero of=/disk/fill bs=4096 2>/dev/null || :
sha256sum journal "$stage" >/tmp/before
if ssync-server recover >/tmp/report 2>/tmp/err; then exit 1; fi
grep -i 'space' /tmp/err | head -2
sha256sum -c /tmp/before
TEST
