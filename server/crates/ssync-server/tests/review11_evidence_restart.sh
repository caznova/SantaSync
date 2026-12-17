#!/bin/sh
# States immediately on either side of evidence publication, on a private disk.
set -eu
"${DOCKER:-docker}" run --rm -i --network none \
    --tmpfs /disk:rw,size=32m,uid=10001,gid=10001,mode=0755 \
    --entrypoint sh "${SSYNC_IMAGE:-ssync-server:local}" -seu <<'TEST'
export SSYNC_DATA_DIR=/disk/data SSYNC_LISTEN=127.0.0.1:8787 SSYNC_TOKENS=tttttttttttttttttttttttttttttttttttttttt
pid=''
trap 'if [ -n "$pid" ]; then kill "$pid" 2>/dev/null || :; wait "$pid" || :; fi' EXIT
start() {
    ssync-server >/tmp/out 2>/tmp/err & pid=$!
    for _ in $(seq 1 200); do
        curl -fsS http://127.0.0.1:8787/v1/health >/dev/null 2>&1 && return 0
        if ! kill -0 "$pid" 2>/dev/null; then tail -4 /tmp/err; return 1; fi
        sleep .05
    done
    return 1
}
start
kill -TERM "$pid"; wait "$pid"; pid=''
cd /disk/data
sha256sum journal >/tmp/good
# Use the actual server to generate the synced tail file with an honest name.
dd if=/dev/zero bs=1M count=4 >>journal 2>/dev/null
start
kill -TERM "$pid"; wait "$pid"; pid=''
sha256sum -c /tmp/good
# Reconstruct exactly the journal namespace/content if killed before its cut.
set -- journal.tail-*
dd if="$1" bs=1M >>journal 2>/dev/null
# Leave metadata room but <4 MiB free, as it would be after publication.
dd if=/dev/zero of=/disk/fill bs=1M 2>/dev/null && exit 1
truncate -s -1M /disk/fill
wc -c journal "$1"
start
sha256sum -c /tmp/good
TEST
