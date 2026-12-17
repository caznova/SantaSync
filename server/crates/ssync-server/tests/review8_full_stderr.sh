#!/bin/sh
# A full native supervisor log must not make a storage-floor response disappear.
set -eu
"${DOCKER:-docker}" run --rm -i --network none \
  --tmpfs /data:size=16m,uid=10001,gid=10001 \
  --entrypoint sh "${SSYNC_IMAGE:-ssync-server:local}" -seu <<'TEST'
export SSYNC_TOKENS=tttttttttttttttttttttttttttttttttttttttt
ssync-server --listen 127.0.0.1:8876 >/tmp/ready 2>/dev/full & pid=$!
trap 'kill -TERM "$pid" 2>/dev/null || true; wait "$pid" || true' EXIT
base=http://127.0.0.1:8876/v1
for i in $(seq 1 100); do
  if curl -fsS "$base/health" >/dev/null 2>&1; then break; fi
  sleep .05
done
curl -fsS "$base/health" >/dev/null
for i in 1 2; do
  code=$(curl -sS --max-time 5 -o /dev/null -w '%{http_code}' -X PUT \
    -H "Authorization: Bearer $SSYNC_TOKENS" -H 'If-None-Match: *' --data a "$base/vault" || :)
  test "$code" = 507 || { echo "PUT $i returned $code instead of 507" >&2; exit 1; }
done
TEST
