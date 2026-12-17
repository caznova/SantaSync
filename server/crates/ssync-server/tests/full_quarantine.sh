#!/bin/sh
# Run from the repository root with a matching image. No host vault or published port.
set -eu
"${DOCKER:-docker}" run --rm -i --network none \
  --tmpfs /disk:rw,size=272m,uid=10001,gid=10001,mode=0755 \
  --entrypoint sh "${SSYNC_IMAGE:-ssync-server:local}" -seu <<'TEST'
export SSYNC_DATA_DIR=/disk/data SSYNC_LISTEN=127.0.0.1:8787
export SSYNC_TOKENS=tttttttttttttttttttttttttttttttttttttttt
base=http://127.0.0.1:8787/v1
pid=
stop() {
  if [ -n "$pid" ]; then kill -TERM "$pid" 2>/dev/null || :; wait "$pid" || :; pid=; fi
}
trap stop EXIT
start() {
  ssync-server & pid=$!
  for _ in $(seq 1 200); do
    if curl -fsS "$base/health" >/dev/null 2>&1; then return 0; fi
    kill -0 "$pid" || return 1
    sleep .05
  done
  return 1
}
id=6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85
request() { curl -sS -H "Authorization: Bearer $SSYNC_TOKENS" -w '%{http_code}' -o /tmp/reply "$@" "$base/blobs/$id"; }
start
test "$(request -X PUT --data-binary abc)" = 201
stop
start
printf ab > "$SSYNC_DATA_DIR/blobs/64/37/$id"
# Fill only this container's 272 MiB tmpfs. SQLite cannot extend a clean WAL.
dd if=/dev/zero of=/disk/pad bs=4096 2>/dev/null || :
first=$(request)
case "$first" in 404|500|507) : ;; *) echo "corrupt blob returned $first before restart" >&2; exit 1 ;; esac
rm /disk/pad
stop
start
second=$(request)
echo "GET at diagnosis: $first; GET after restart with no PUT: $second"
test "$second" = 404
TEST
