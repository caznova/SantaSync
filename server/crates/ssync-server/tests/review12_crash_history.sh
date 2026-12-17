#!/bin/sh
# Identical small journal and torn tail, with and without archived one-byte-different tails.
set -eu
"${DOCKER:-docker}" run --rm -i --network none --tmpfs /disk:rw,size=64m,uid=10001,gid=10001 \
    --entrypoint sh "${SSYNC_IMAGE:-ssync-server:local}" -seu <<'TEST'
export SSYNC_DATA_DIR=/disk/data SSYNC_LISTEN=127.0.0.1:8787 SSYNC_TOKENS=tttttttttttttttttttttttttttttttttttttttt
pid=''
trap 'if [ -n "$pid" ]; then kill "$pid" 2>/dev/null || :; wait "$pid" || :; fi' EXIT
start() {
    ssync-server >/tmp/ready 2>/tmp/err & pid=$!
    for _ in $(seq 1 100); do
        curl -fsS http://127.0.0.1:8787/v1/health >/dev/null 2>&1 && return
        kill -0 "$pid" || return 1
        sleep .05
    done
    return 1
}
stop() { kill -TERM "$pid"; wait "$pid"; pid=''; }
start; stop; cd /disk/data
dd if=/dev/zero of=/tmp/tail bs=1M count=1 2>/dev/null
for n in 0 24; do
    i=0
    while [ "$i" -lt "$n" ]; do
        cp /tmp/tail "journal.tail-$i"
        printf '%02d' "$i" | dd of="journal.tail-$i" bs=1 seek=1048574 conv=notrunc 2>/dev/null
        i=$((i+1))
    done
    dd if=/tmp/tail bs=1M >>journal 2>/dev/null
    start
    bytes=$(awk '$1=="rchar:" {print $2}' /proc/$pid/io)
    echo "prior evidence=$n, process bytes read=$bytes"
    stop
    if [ "$n" = 0 ]; then base=$bytes; rm journal.tail-*; fi
done
# Allow a full extra pass of the current journal, not 24 additional passes.
[ "$bytes" -le $((base+2097152)) ]
TEST
