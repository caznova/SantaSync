#!/bin/sh
# Exercise read-only service above the byte floor, with only inodes exhausted.
set -eu
"${DOCKER:-docker}" run --rm -i --network none \
  --tmpfs /disk:rw,size=320m,nr_inodes=80,uid=10001,gid=10001,mode=0755 \
  --entrypoint sh "${SSYNC_IMAGE:-ssync-server:local}" -seu <<'TEST'
export SSYNC_DATA_DIR=/disk/data SSYNC_LISTEN=127.0.0.1:8787 SSYNC_TOKENS=tttttttttttttttttttttttttttttttttttttttt
base=http://127.0.0.1:8787/v1
auth="Authorization: Bearer $SSYNC_TOKENS"
pid=''
trap 'if [ -n "$pid" ]; then kill "$pid" || :; wait "$pid" || :; fi' EXIT
start() {
    ssync-server >/tmp/out 2>>/tmp/err & pid=$!
    until curl -fsS "$base/health" >/dev/null 2>&1; do kill -0 "$pid"; sleep .05; done
}
code() { curl -sS -o /tmp/reply -w '%{http_code}' -H "$auth" "$@"; }
post() { code -H "X-SSync-Record-Id: $(printf %032x "$1")" --data-binary abc "$base/log"; }
start
test "$(code -X PUT -H 'If-None-Match: *' --data-binary bytes "$base/vault")" = 201
test "$(post 1)" = 201
kill -TERM "$pid"; wait "$pid"; pid=''
i=0; while touch "/disk/fill-$i" 2>/dev/null; do i=$((i+1)); done
start
test "$(code "$base/log")" = 200
test "$(code "$base/vault")" = 200
# Large JSON reads normally spool in tmp; a refused probe must not disable them.
{ printf '{"ids":['; head -c 16384 /dev/zero | tr '\000' ' '; printf ']}'; } >/tmp/json
test "$(code --data-binary @/tmp/json "$base/blobs/missing")" = 200
test "$(post 2)" = 507
test "$(code -X PUT -H 'If-None-Match: *' --data-binary bytes "$base/vault")" = 507
test "$(code -X PUT --data-binary abc "$base/blobs/$(printf '%064d' 0)")" = 507
# Only a write can run the retry. No upper bound on how fast the server must
# restart relative to an earlier wall clock sample.
rm /disk/fill-*
sleep 61
test "$(post 2)" = 201
test "$(code "$base/log/head")" = 200
grep -q '"seq":2' /tmp/reply
echo 'PROBE RETRY OK'
TEST
