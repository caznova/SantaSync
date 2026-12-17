#!/bin/sh
# An unlink is not proof that an inode's allocated blocks will become free.
set -eu
"${DOCKER:-docker}" run --rm -i --network none \
    --tmpfs /disk:rw,size=32m,uid=10001,gid=10001,mode=0755 \
    --entrypoint sh "${SSYNC_IMAGE:-ssync-server:local}" -seu <<'TEST'
export SSYNC_DATA_DIR=/disk/data SSYNC_LISTEN=127.0.0.1:8787 SSYNC_TOKENS=tttttttttttttttttttttttttttttttttttttttt
ssync-server >/tmp/out 2>/tmp/err & pid=$!
trap 'if [ -n "$pid" ]; then kill "$pid" 2>/dev/null || :; wait "$pid" || :; fi' EXIT
for _ in $(seq 1 200); do curl -fsS http://127.0.0.1:8787/v1/health >/dev/null 2>&1 && break; kill -0 "$pid"; sleep .05; done
curl -fsS http://127.0.0.1:8787/v1/health >/dev/null
kill -TERM "$pid"; wait "$pid"; pid=''
cd /disk/data
rm LOCK
# This test exercises actual allocation failure, not missing-name refusal.
: > LOCK
dd if=/dev/zero bs=1M count=2 >>journal 2>/dev/null
dd if=/dev/zero of=tmp/.ssync-left bs=1M count=4 2>/dev/null
exec 8<tmp/.ssync-left # e.g. an indexer inspecting a file left by a kill
dd if=/dev/zero of=/disk/fill bs=1M 2>/dev/null && exit 1
sha256sum journal >/tmp/journal
find . | sort >/tmp/before
if timeout 10 ssync-server >/tmp/out 2>/tmp/err; then exit 1; fi
grep -i -e evidence -e 'space left' /tmp/err
sha256sum -c /tmp/journal
find . | sort >/tmp/after
# Accepted journals may reclaim only their own scratch before saving evidence.
# All other names and the owner's empty LOCK must be unchanged.
test ! -s LOCK
grep -vxF './tmp/.ssync-left' /tmp/before >/tmp/expected
grep -vxF './tmp/.ssync-left' /tmp/after | diff -u /tmp/expected -
TEST
