#!/bin/sh
# The only blocks available for a torn-tail evidence copy may be our own.
set -eu
"${DOCKER:-docker}" run --rm -i --network none \
    --tmpfs /disk:rw,size=32m,uid=10001,gid=10001,mode=0755 \
    --entrypoint sh "${SSYNC_IMAGE:-ssync-server:local}" -seu <<'TEST'
export SSYNC_DATA_DIR=/disk/data SSYNC_LISTEN=127.0.0.1:8787 SSYNC_TOKENS=tttttttttttttttttttttttttttttttttttttttt
pid=''
trap 'if [ -n "$pid" ]; then kill "$pid" 2>/dev/null || :; wait "$pid" || :; fi' EXIT
start() {
    ssync-server >/tmp/out 2>/tmp/err & pid=$!
    for _ in $(seq 1 1200); do
        curl -fsS http://127.0.0.1:8787/v1/health >/dev/null 2>&1 && return
        if ! kill -0 "$pid" 2>/dev/null; then tail -6 /tmp/err; return 1; fi
        sleep .05
    done
    return 1
}
start
kill -TERM "$pid"; wait "$pid"; pid=''
cd /disk/data
sha256sum journal >/tmp/original
rm LOCK
# Confirm the stopped source before testing evidence reclamation.
: > LOCK
dd if=/dev/zero bs=1M count=1 >>journal 2>/dev/null
dd if=/dev/zero of=tmp/.ssync-crashed bs=1M count=4 2>/dev/null
dd if=/dev/zero of=/disk/fill bs=1M 2>/dev/null && exit 1
start
sha256sum -c /tmp/original
set -- journal.tail-*
test "$#" -eq 1 && test "$(wc -c < "$1")" -eq 1048576
test ! -e tmp/.ssync-crashed
echo 'RECLAIM EVIDENCE OK'
TEST
