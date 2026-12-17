#!/bin/sh
# A checkpoint PUT shares the legacy declared-space fence: when staging
# would leave the vault below the hard free-space floor, the reply is 507
# before any byte is staged, the current slot stays published and served,
# log appends are refused by the same fence, and a healthy publish
# succeeds again once space returns.
set -eu
"${DOCKER:-docker}" run --rm -i --network none \
    --tmpfs /disk:rw,size=420m,uid=10001,gid=10001,mode=0755 \
    --entrypoint sh "${SSYNC_IMAGE:-ssync-server:local}" -seu <<'TEST'
export SSYNC_DATA_DIR=/disk/data SSYNC_LISTEN=127.0.0.1:8787 \
       SSYNC_TOKENS='tttttttttttttttttttttttttttttttttttttttt,pppppppppppppppppppppppppppppppppppppppp' \
       SSYNC_ENABLE_CHECKPOINT=true \
       SSYNC_CHECKPOINT_PUBLISHERS_FILE=/disk/publishers
printf 'pppppppppppppppppppppppppppppppppppppppp\n' > /disk/publishers
RW='Authorization: Bearer tttttttttttttttttttttttttttttttttttttttt'
PUB='Authorization: Bearer pppppppppppppppppppppppppppppppppppppppp'
CT='Content-Type: application/octet-stream'
pid=''
trap 'if [ -n "$pid" ]; then kill "$pid" 2>/dev/null || :; wait "$pid" 2>/dev/null || :; fi' EXIT
start() {
    ssync-server >/tmp/ready 2>/tmp/err & pid=$!
    for _ in $(seq 1 600); do
        curl -fsS http://127.0.0.1:8787/v1/health >/dev/null 2>&1 && return
        if ! kill -0 "$pid" 2>/dev/null; then tail -6 /tmp/err; return 1; fi
        sleep .05
    done
    return 1
}
code() { curl -s -o /dev/null -w '%{http_code}' "$@"; }

start
# Fixture: vault header + one record with id 000...01 and 16 bytes of 0x2a.
head -c 64 /dev/zero > /disk/vault-body
head -c 16 /dev/zero | tr '\0' '*' > /disk/record-body
VETAG=$(curl -fsS -D - -o /dev/null -X PUT -H "$RW" \
    -H 'If-None-Match: *' -H 'Content-Type: application/octet-stream' \
    --data-binary @/disk/vault-body http://127.0.0.1:8787/v1/vault \
    | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}')
[ -n "$VETAG" ] || { echo "no vault etag"; exit 1; }
curl -fsS -X POST -H "$RW" -H 'Content-Type: application/octet-stream' \
    -H 'X-SSync-Device: space-script' -H "X-SSync-Vault-Etag: $VETAG" \
    -H 'X-SSync-Expect-Head: 0' \
    -H 'X-SSync-Record-Id: 00000000000000000000000000000001' \
    --data-binary @/disk/record-body http://127.0.0.1:8787/v1/log >/dev/null

# The canonical prefix of that single record (blake3 chain, see
# compute_prefix); a wrong constant would fail the publish below with 412.
PREFIX=410e3823926be07f603d8c2f70cbf67181c3c48a5af7a518fe6432d02ca324ee

head -c 4096 /dev/zero > /disk/ckpt-body
ETAG1=$(curl -fsS -D - -o /dev/null -X PUT -H "$PUB" -H "$CT" \
    -H 'If-None-Match: *' -H 'X-SSync-Checkpoint-Seq: 1' \
    -H "X-SSync-Vault-Etag: $VETAG" -H "X-SSync-Prefix: $PREFIX" \
    --data-binary @/disk/ckpt-body http://127.0.0.1:8787/v1/checkpoint \
    | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}')
[ -n "$ETAG1" ] || { echo "checkpoint publish failed"; exit 1; }
[ "$(code -H "$RW" http://127.0.0.1:8787/v1/checkpoint)" = 200 ] || exit 1

# Leave roughly 250 MiB free: above zero so the server stays healthy, but
# below the 256 MiB hard floor plus any staged body.
avail_kb=$(df -k /disk | awk 'NR==2{print $4}')
fill_mb=$((( avail_kb - 250*1024 ) / 1024))
[ "$fill_mb" -gt 0 ] || { echo "tmpfs too small: $avail_kb KiB free"; exit 1; }
dd if=/dev/zero of=/disk/fill bs=1048576 count="$fill_mb" 2>/dev/null
avail_kb=$(df -k /disk | awk 'NR==2{print $4}')
echo "free after fill: $(( avail_kb / 1024 )) MiB"
[ "$avail_kb" -lt $(( 260*1024 )) ] || { echo "fill did not reach the floor"; exit 1; }

head -c 1048576 /dev/zero > /disk/big-body
# The shared fence refuses both surfaces with the same typed envelope.
[ "$(code -X POST -H "$RW" -H 'Content-Type: application/octet-stream' \
    -H 'X-SSync-Device: space-script' -H "X-SSync-Vault-Etag: $VETAG" \
    -H 'X-SSync-Expect-Head: 1' \
    -H 'X-SSync-Record-Id: 00000000000000000000000000000002' \
    --data-binary @/disk/record-body http://127.0.0.1:8787/v1/log)" = 507 ] || exit 1
[ "$(code -X PUT -H "$PUB" -H "$CT" \
    -H "If-Match: $ETAG1" -H 'X-SSync-Checkpoint-Seq: 1' \
    -H "X-SSync-Vault-Etag: $VETAG" -H "X-SSync-Prefix: $PREFIX" \
    --data-binary @/disk/big-body http://127.0.0.1:8787/v1/checkpoint)" = 507 ] || exit 1
# Nothing was stored: the published slot is still served byte for byte.
[ "$(code -H "$RW" http://127.0.0.1:8787/v1/checkpoint)" = 200 ] || exit 1
BODY=$(curl -fsS -H "$RW" http://127.0.0.1:8787/v1/checkpoint | wc -c)
[ "$BODY" = 4096 ] || { echo "slot changed under pressure"; exit 1; }

rm /disk/fill
ETAG2=$(curl -fsS -D - -o /dev/null -X PUT -H "$PUB" -H "$CT" \
    -H "If-Match: $ETAG1" -H 'X-SSync-Checkpoint-Seq: 1' \
    -H "X-SSync-Vault-Etag: $VETAG" -H "X-SSync-Prefix: $PREFIX" \
    --data-binary @/disk/big-body http://127.0.0.1:8787/v1/checkpoint \
    | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}')
[ -n "$ETAG2" ] && [ "$ETAG2" != "$ETAG1" ] || { echo "recovery publish failed"; exit 1; }
BODY=$(curl -fsS -H "$RW" http://127.0.0.1:8787/v1/checkpoint | wc -c)
[ "$BODY" = 1048576 ] || exit 1
echo "checkpoint scratch fence: ok"
TEST
