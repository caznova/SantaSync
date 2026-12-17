#!/bin/sh
# Requires the release image. All writes are on a private container tmpfs.
set -eu
"${DOCKER:-docker}" run --rm -i --network none \
  --tmpfs /disk:rw,size=32m,uid=10001,gid=10001,mode=0755 \
  --entrypoint sh "${SSYNC_IMAGE:-ssync-server:local}" -seu <<'TEST'
export SSYNC_DATA_DIR=/disk/data SSYNC_LISTEN=127.0.0.1:8787 SSYNC_TOKENS=tttttttttttttttttttttttttttttttttttttttt
ssync-server >/tmp/out 2>/tmp/err & pid=$!
trap 'if [ -n "$pid" ]; then kill "$pid" 2>/dev/null || :; wait "$pid" || :; fi' EXIT
for _ in $(seq 1 1200); do curl -fsS http://127.0.0.1:8787/v1/health >/dev/null 2>&1 && break; kill -0 "$pid"; sleep .05; done
curl -fsS http://127.0.0.1:8787/v1/health >/dev/null
kill -TERM "$pid"; wait "$pid"; pid=''
cd /disk/data
printf 'keep' >tmp/.ssync-leftover
for cmd in start recover; do
  if [ "$cmd" = start ]; then dd if=/dev/zero bs=1M count=1 >>journal 2>/dev/null
  else dd if=/dev/zero bs=1M count=8 >>journal 2>/dev/null; fi
  dd if=/dev/zero of=/disk/fill bs=1M 2>/dev/null && exit 1
  # No admission floor for maintenance, but never truncate before a durable copy.
  find . -printf '%p %s %T@\n' | sort >/tmp/before
  sha256sum journal >/tmp/hash
  if [ "$cmd" = start ]; then set --; else set -- recover; fi
  if timeout 15 ssync-server "$@" >/tmp/out 2>/tmp/err; then exit 1; fi
  grep -qi space /tmp/err; grep -q /disk/data /tmp/err
  sha256sum -c /tmp/hash
  find . -printf '%p %s %T@\n' | sort >/tmp/after
  # SERVER_CONTRACT: only the server's own .ssync-* scratch in tmp/ may be reclaimed before the copy.
  grep -v -e '^\./tmp ' -e '^\./tmp/\.ssync-leftover ' /tmp/before >/tmp/before.k
  grep -v -e '^\./tmp ' /tmp/after >/tmp/after.k
  cmp /tmp/before.k /tmp/after.k || { diff -u /tmp/before.k /tmp/after.k; exit 1; }
  rm /disk/fill
done
ssync-server recover | grep 'recovered log_head=0'
sha256sum journal.damaged-* | cut -d' ' -f1 | grep -F "$(cut -d' ' -f1 /tmp/hash)"
echo 'EVIDENCE SPACE OK'
TEST
