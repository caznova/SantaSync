#!/bin/sh
# Exhaust blocks but leave free inodes and room for empty probe names on tmpfs.
set -eu
"${DOCKER:-docker}" run --rm -i --network none --tmpfs /disk:rw,size=8m,uid=10001,gid=10001 \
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
start; kill -TERM "$pid"; wait "$pid"; pid=''
dd if=/dev/zero of=/disk/fill bs=4096 2>/dev/null || :
df -k /disk | tail -1
start
# An ordinary 200-id batch, within both endpoint limits.
awk 'BEGIN {printf "{\"ids\":["; for(i=0;i<200;i++) printf "%s\"%064d\"",(i?",":""),i; print "]}"}' >/tmp/batch
status=$(curl -sS -o /tmp/reply -w '%{http_code}' -H "Authorization: Bearer $SSYNC_TOKENS" --data-binary @/tmp/batch http://127.0.0.1:8787/v1/blobs/missing)
printf 'blobs/missing: %s\n' "$status"
[ "$status" = 200 ] || { head -c 300 /tmp/reply; exit 1; }
TEST
