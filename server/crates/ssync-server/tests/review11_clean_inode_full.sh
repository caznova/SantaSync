#!/bin/sh
# A clean journal has no storage work to do. Other users of the disk may
# have exhausted its inodes without filling any file in the server's tmp/.
set -eu
"${DOCKER:-docker}" run --rm -i --network none \
    --tmpfs /disk:rw,size=320m,nr_inodes=32,uid=10001,gid=10001,mode=0755 \
    --entrypoint sh "${SSYNC_IMAGE:-ssync-server:local}" -seu <<'TEST'
export SSYNC_DATA_DIR=/disk/data SSYNC_LISTEN=127.0.0.1:8787 SSYNC_TOKENS=tttttttttttttttttttttttttttttttttttttttt
pid=''
trap 'if [ -n "$pid" ]; then kill "$pid" 2>/dev/null || :; wait "$pid" || :; fi' EXIT
start() {
    ssync-server >/tmp/ready 2>/tmp/err & pid=$!
    for _ in $(seq 1 100); do
        curl -fsS http://127.0.0.1:8787/v1/health >/dev/null 2>&1 && return
        if ! kill -0 "$pid" 2>/dev/null; then tail -5 /tmp/err; return 1; fi
        sleep .05
    done
    return 1
}
start
kill -TERM "$pid"; wait "$pid"; pid=''
i=0
while touch "/disk/other-$i" 2>/dev/null; do i=$((i+1)); done
echo "unrelated filler files: $i"; df -i /disk | tail -1
start
TEST
