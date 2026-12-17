#!/bin/sh
# Reservations are by declared length, including a stalled client which has
# sent NO bytes. Expect: 100-continue is the body-poll rendezvous, not a sleep.
set -eu
"${DOCKER:-docker}" run --rm -i --network none \
  --tmpfs /disk:rw,size=300m,uid=10001,gid=10001,mode=0755 \
  --entrypoint bash "${SSYNC_IMAGE:-ssync-server:local}" -seu <<'TEST'
export SSYNC_DATA_DIR=/disk/data SSYNC_LISTEN=127.0.0.1:8787
export SSYNC_TOKENS=tttttttttttttttttttttttttttttttttttttttt
base=http://127.0.0.1:8787/v1
auth="Authorization: Bearer $SSYNC_TOKENS"
blob=blobs/6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85
ssync-server 2>/tmp/err & pid=$!
trap 'kill -TERM "$pid" 2>/dev/null || :; wait "$pid" || :' EXIT
for _ in $(seq 1 1200); do curl -fsS "$base/health" >/dev/null 2>&1 && break; kill -0 "$pid"; sleep .05; done
status() { curl -sS -o /tmp/reply -w '%{http_code}' -H "$auth" "$@"; }
vault=(-X PUT -H 'If-None-Match: *' --data abc "$base/vault")
record=(-H 'X-SSync-Record-Id: 00000000000000000000000000000001' --data abc "$base/log")
put=(-X PUT --data abc "$base/$blob")
test "$(status "${vault[@]}")" = 201
test "$(status "${record[@]}")" = 201
test "$(status "${put[@]}")" = 201
dd if=/dev/zero of=/disk/pad bs=1M count=20 2>/dev/null
headers() { printf 'PUT /v1/%s HTTP/1.1\r\nHost: localhost\r\n%s\r\nContent-Length: 16777216\r\nExpect: 100-continue\r\n\r\n' "$blob" "$auth"; }
for reason in disconnect timeout; do
  # Wait out cancellation of the previous request without waiting a guessed delay.
  end=$((SECONDS+120))
  while :; do
    exec 3<>/dev/tcp/127.0.0.1/8787; headers >&3; IFS= read -rt 60 line <&3
    [[ $line != *' 507 '* ]] && break
    exec 3>&-; (( SECONDS < end )); sleep .05
  done
  [[ $line == *' 100 '* ]]; IFS= read -rt 60 blank <&3
  exec 4<>/dev/tcp/127.0.0.1/8787; headers >&4; IFS= read -rt 60 line <&4
  [[ $line == *' 507 '* ]]; exec 4>&-
  if [[ $reason == timeout ]]; then
    # Timeout or EOF from server. Do not close our end to cause the cancellation.
    while IFS= read -rt 120 line <&3; do :; done
    exec 4<>/dev/tcp/127.0.0.1/8787; headers >&4; IFS= read -rt 60 line <&4
    [[ $line == *' 100 '* ]]; exec 4>&-
  fi
  exec 3>&-
done
# Under the floor, neither retries nor a stale header precondition bypass admission.
dd if=/dev/zero of=/disk/more bs=1M count=25 2>/dev/null
for kind in vault record put; do
  declare -n args="$kind"
  test "$(status "${args[@]}")" = 507
  grep -q '"code":"insufficient_storage"' /tmp/reply
done
test "$(curl -fsS -H "$auth" "$base/$blob")" = abc
test "$(curl -fsS -H "$auth" "$base/log/head")" = '{"seq":1}'
rm /disk/pad /disk/more
test "$(status "${record[@]}")" = 200
test "$(status "${put[@]}")" = 200
echo 'space reservations: concurrent, disconnected, timed out, refused and replayed bodies OK'
TEST
