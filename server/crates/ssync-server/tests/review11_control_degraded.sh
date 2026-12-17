#!/bin/sh
# The control socket lives in the data directory, so an inode-exhausted
# filesystem cannot provide it. Startup must degrade to serving without the
# control surface (M15 regression: the bind was startup-fatal and defeated
# the documented read-only degraded mode), while any socket path that cannot
# be established owner-only stays fatal. A clean start binds it again.
set -eu
"${DOCKER:-docker}" run --rm -i --network none \
    --tmpfs /disk:rw,size=320m,nr_inodes=32,uid=10001,gid=10001,mode=0755 \
    --entrypoint sh "${SSYNC_IMAGE:-ssync-server:local}" -seu <<'TEST'
export SSYNC_DATA_DIR=/disk/data SSYNC_LISTEN=127.0.0.1:8787 SSYNC_TOKENS=tttttttttttttttttttttttttttttttttttttttt
pid=''
trap 'if [ -n "$pid" ]; then kill "$pid" 2>/dev/null || :; wait "$pid" 2>/dev/null || :; fi' EXIT
start() {
    ssync-server >/tmp/out 2>/tmp/err & pid=$!
    for _ in $(seq 1 100); do
        curl -fsS http://127.0.0.1:8787/v1/health >/dev/null 2>&1 && return
        if ! kill -0 "$pid" 2>/dev/null; then tail -5 /tmp/err; return 1; fi
        sleep .05
    done
    return 1
}
base=http://127.0.0.1:8787/v1
auth="Authorization: Bearer $SSYNC_TOKENS"
code() { curl -sS -o /dev/null -w '%{http_code}' -H "$auth" "$@"; }

# A clean start binds an owner-only control socket and serves writes.
start
test "$(stat -c '%a' /disk/data/control.sock)" = 600
test "$(code -X PUT -H 'If-None-Match: *' --data-binary bytes "$base/vault")" = 201
kill -TERM "$pid"; wait "$pid"; pid=''

# Burn every remaining inode on the shared filesystem.
i=0
while touch "/disk/filler-$i" 2>/dev/null; do i=$((i+1)); done
echo "filler inodes: $i"; df -i /disk | tail -1

# The degraded start must serve reads without a control surface.
start
grep -q 'control socket unavailable' /tmp/err
test ! -e /disk/data/control.sock
test "$(code "$base/vault")" = 200
test "$(code "$base/log")" = 200
test "$(code -X PUT -H 'If-None-Match: *' --data-binary bytes "$base/vault")" = 507
kill -TERM "$pid"; wait "$pid"; pid=''

# A socket path that cannot be replaced stays fatal: no degraded serve.
rm /disk/filler-*
mkdir /disk/data/control.sock
ssync-server >/tmp/out 2>/tmp/errs </dev/null & pid=$!
sleep 1
if kill -0 "$pid" 2>/dev/null; then echo 'SQUATTED PATH MUST BE FATAL'; exit 1; fi
if wait "$pid"; then echo 'SQUATTED PATH MUST BE FATAL'; exit 1; fi
grep -q 'cannot bind control socket' /tmp/errs
pid=''
rmdir /disk/data/control.sock

# After the squat is gone, a clean start binds the surface again.
start
test -S /disk/data/control.sock
kill -TERM "$pid"; wait "$pid"; pid=''
echo 'DEGRADED CONTROL OK'
TEST
