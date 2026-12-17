#!/usr/bin/env bash
# Isolated install/backup/restore/device-loss rehearsal (gate19 S05).
#
# Rehearses the complete lifecycle of a native installation inside one
# temporary directory, with a disposable real server binary and no
# production resource of any kind: nothing outside the rehearsal directory
# is read or written, the server binds 127.0.0.1 only, and every process
# started here is started and stopped by this script.
#
#   install -> seed (vault, log, blobs, checkpoint slot) -> offline verify
#   -> backup -> restore-check -> failed-backup legs (a held LOCK refuses;
#   a crash leftover stage never gets the finished name) -> device loss
#   (the live data directory is destroyed) -> restore into a fresh
#   directory -> restart -> every seeded byte is re-read and compared,
#   checkpoint slot included.
#
# The owner's tools (backup.sh, restore.sh, restore-check.sh, verify.sh)
# run the way SSYNC_RUN=native runs them; the rehearsal proves them end to
# end against the real binary, including the intact checkpoint sidecar of
# a restored copy.
#
# Usage: deploy/test-recovery-rehearsal.sh [path-to-ssync-server-binary]
set -euo pipefail

src=$(cd "$(dirname "$0")" && pwd -P)
bin=${1:-${SSYNC_REHEARSAL_BIN:-}}
if [[ -z $bin ]]; then
  for candidate in "$src/../target/release/ssync-server" "$src/../target/debug/ssync-server"; do
    if [[ -x $candidate ]]; then bin=$(cd "$(dirname -- "$candidate")" && pwd -P)/$(basename -- "$candidate"); break; fi
  done
fi
[[ -x $bin ]] || { echo "no ssync-server binary given or found (pass a path as \$1)" >&2; exit 2; }
python3 -c 'import blake3' 2>/dev/null || { echo 'python3 needs the blake3 module' >&2; exit 2; }

t=$(mktemp -d)
pids=()
cleanup() {
  local pid
  for pid in ${pids[@]+"${pids[@]}"}; do
    kill -TERM "$pid" 2>/dev/null || :
    wait "$pid" 2>/dev/null || :
  done
  rm -rf "$t"
}
trap cleanup EXIT
cd "$t"
mkdir tools data
cp "$src/"{backup.sh,restore.sh,restore-check.sh,verify.sh,offline-config.sh,sync-copy.py} tools/
printf 'SSYNC_RUN=native\nSSYNC_HOST_DATA_DIR=%s/data\nSSYNC_BIN=%s\n' "$t" "$bin" >tools/.env

TOKEN=$(printf 'r%.0s' $(seq 1 40))
printf '%s\n' "$TOKEN" >publisher-tokens
cat >rehearsal.py <<'PY'
import blake3, struct, sys

def chain(triples):
    d = blake3.blake3(b"ssync/checkpoint-prefix/1").digest()
    for seq, (rid, path) in enumerate(triples, start=1):
        rid = bytes.fromhex(rid)
        payload = open(path, 'rb').read()
        h = blake3.blake3()
        h.update(d)
        h.update(struct.pack('>Q', seq))
        h.update(struct.pack('>I', len(payload)))
        h.update(rid)
        h.update(payload)
        d = h.digest()
    return d.hex()

def check_log(page_path, triples):
    page = open(page_path, 'rb').read()
    pos = 0
    seen = []
    while pos < len(page):
        seq = int.from_bytes(page[pos:pos+8], 'big')
        ln = int.from_bytes(page[pos+8:pos+12], 'big')
        rid = page[pos+12:pos+28]
        payload = page[pos+28:pos+28+ln]
        want_id, want_path = triples[seq-1]
        assert rid.hex() == want_id, f'record id for seq {seq}'
        assert payload == open(want_path, 'rb').read(), f'record bytes for seq {seq}'
        seen.append(seq)
        pos += 28 + ln
    assert seen == list(range(1, len(triples)+1)), f'log frames {seen}'

if sys.argv[1] == 'prefix':
    print(chain([(sys.argv[i], sys.argv[i+1]) for i in range(2, len(sys.argv), 2)]))
elif sys.argv[1] == 'check-log':
    check_log(sys.argv[2], [(sys.argv[i], sys.argv[i+1]) for i in range(3, len(sys.argv), 2)])
elif sys.argv[1] == 'bytes':
    n = int(sys.argv[2])
    sys.stdout.buffer.write(bytes([200 + n]) * (n * 4096))
else:
    sys.exit('unknown subcommand')
PY

start() { # start <data-dir> <tag>: waits for readiness; address lands in <tag>.addr
  local dir=$1 tag=$2 pid
  SSYNC_TOKENS=$TOKEN "$bin" --enable-checkpoint \
    --checkpoint-publishers-file "$t/publisher-tokens" \
    --data-dir "$dir" --listen 127.0.0.1:0 \
    >"$tag.stdout" 2>"$tag.stderr" &
  pid=$!
  pids+=("$pid")
  for _ in $(seq 1 200); do
    if sed -n 's/^listening on //p' "$tag.stdout" | head -1 >"$tag.addr" \
       && [[ -s $tag.addr ]]; then
      return 0
    fi
    kill -0 "$pid" 2>/dev/null || { cat "$tag.stderr" >&2; return 1; }
    sleep 0.05
  done
  cat "$tag.stderr" >&2
  return 1
}

addr_of() { # addr_of <tag>
  cat "$1.addr"
}

stop_clean() { # stop_clean <pid> <tag>: SIGTERM must end the process, exit 0
  local pid=$1 tag=$2
  kill -TERM "$pid"
  wait "$pid"
  local rest=() p
  for p in ${pids[@]+"${pids[@]}"}; do [[ $p != "$pid" ]] && rest+=("$p"); done
  pids=("${rest[@]+"${rest[@]}"}")
  if [[ -s $tag.stderr ]] && grep -q 'panic' "$tag.stderr"; then
    cat "$tag.stderr" >&2; return 1
  fi
}

http() { # http <method> <url> <body-file|-> <out-base> [header...]
  local method=$1 url=$2 body=$3 base=$4
  shift 4
  local args=(-sS -X "$method" -H "Authorization: Bearer $TOKEN" -o "$base.body" -D "$base.hdr") h
  for h in "$@"; do args+=(-H "$h"); done
  if [[ $body != - ]]; then args+=(--data-binary "@$body"); fi
  curl "${args[@]}" "$url"
}

ok() { # ok <out-base> <expected-status>: assert the status line
  grep -q "^HTTP/.* $2" "$1.hdr" || { cat "$1.hdr" >&2; cat "$1.body" >&2; return 1; }
}

echo '== install: first start on an absent data directory'
start "$t/data" live
addr=$(addr_of live)
[[ $addr == 127.0.0.1:* ]]

echo '== seed: vault, three log records, two blobs, one checkpoint slot'
printf 'vault-header-v1-of-the-rehearsal' >v1.bin
http PUT "http://$addr/v1/vault" v1.bin vcreate 'If-None-Match: *' 'Content-Type: application/octet-stream'
ok vcreate 201
for n in 1 2 3; do
  python3 rehearsal.py bytes "$n" >r$n.bin
  printf '%032x' "$n" | tr -d '\n' >id$n.hex
  http POST "http://$addr/v1/log" r$n.bin rput$n \
    "X-SSync-Record-Id: $(cat id$n.hex)" 'Content-Type: application/octet-stream'
  ok rput$n 201
done
python3 - >blob1.bin <<'PY'
import sys
sys.stdout.buffer.write(b'B' * 70000)
PY
printf 'small-blob-bytes' >blob2.bin
for b in blob1 blob2; do
  bid=$(python3 - "$b.bin" <<'PY'
import blake3, sys
print(blake3.blake3(open(sys.argv[1], 'rb').read()).hexdigest())
PY
)
  printf '%s' "$bid" >"$b.id"
  http PUT "http://$addr/v1/blobs/$bid" "$b.bin" ${b}put 'Content-Type: application/octet-stream'
  ok ${b}put 201
done
http GET "http://$addr/v1/vault" - vget
ok vget 200
cmp v1.bin vget.body
vetag=$(grep -i '^etag:' vget.hdr | tr -d '\r' | sed 's/^[Ee][Tt]ag: *//')
[[ $vetag == \"*\" ]]
prefix=$(python3 rehearsal.py prefix "$(cat id1.hex)" r1.bin "$(cat id2.hex)" r2.bin "$(cat id3.hex)" r3.bin)
python3 - >ck.bin <<'PY'
import sys
sys.stdout.buffer.write(b'K' * 4096)
PY
http PUT "http://$addr/v1/checkpoint" ck.bin ckput 'If-None-Match: *' \
  'Content-Type: application/octet-stream' \
  'X-SSync-Checkpoint-Seq: 3' "X-SSync-Vault-Etag: $vetag" "X-SSync-Prefix: $prefix"
ok ckput 201
http GET "http://$addr/v1/checkpoint" - ckget
ok ckget 200
cmp ck.bin ckget.body
grep -i '^etag:' ckget.hdr | tr -d '\r' >ck.headers.wanted
grep -i '^x-ssync-checkpoint-seq:' ckget.hdr | tr -d '\r' >>ck.headers.wanted
grep -i '^x-ssync-vault-etag:' ckget.hdr | tr -d '\r' >>ck.headers.wanted
grep -i '^x-ssync-prefix:' ckget.hdr | tr -d '\r' >>ck.headers.wanted

echo '== graceful stop, then the offline check of the live directory'
live_pid=${pids[${#pids[@]}-1]}
stop_clean "$live_pid" live
bash tools/verify.sh >verify-live.out 2>&1
grep -q 'verified blobs=2 .*problems=0' verify-live.out
[[ -f data/packs/00000000.pack && -f data/packs/index && -f data/packs/committed ]]

echo '== backup, restore-check'
bash tools/backup.sh "$t/backup" >backup.out 2>&1
[[ -d $t/backup && ! -e $t/backup.incomplete ]]
grep -q 'verified blobs=2 .*problems=0' backup.out
bash tools/restore-check.sh "$t/backup" >rc.out 2>&1
grep -q 'verified blobs=2 .*problems=0' rc.out

echo '== failed-backup legs: a held LOCK refuses; a crash leftover never gets the finished name'
python3 - "$t/data" <<'PY' &
import fcntl, sys, time
fd = open(sys.argv[1] + '/LOCK', 'rb')
fcntl.flock(fd, fcntl.LOCK_EX)
time.sleep(3600)
PY
locker=$!
sleep 0.4
if bash tools/backup.sh "$t/backup2" >backup-locked.out 2>&1; then
  echo 'backup succeeded while the data LOCK was held' >&2; kill "$locker"; exit 1
fi
grep -q 'cannot acquire data directory LOCK' backup-locked.out
[[ ! -e $t/backup2 && ! -e $t/backup2.incomplete ]]
kill "$locker" 2>/dev/null || :
wait "$locker" 2>/dev/null || :
# The state a killed backup leaves behind: a partial stage that never got
# the finished name.
mkdir "$t/backup3.incomplete"
printf 'partial' >"$t/backup3.incomplete/leftover"
if bash tools/backup.sh "$t/backup3" >backup-crashed.out 2>&1; then
  echo 'backup reused a crash leftover stage' >&2; exit 1
fi
[[ ! -e $t/backup3 ]]
grep -qi 'exists' backup-crashed.out
rm -rf "$t/backup3.incomplete"
bash tools/backup.sh "$t/backup3" >backup-retry.out 2>&1
[[ -d $t/backup3 ]]

echo '== damaged packed bytes refuse backup publication; a bad index refuses restore'
printf X | dd of=data/packs/00000000.pack bs=1 seek=40 conv=notrunc 2>/dev/null
if bash tools/backup.sh "$t/backup-bad" >backup-bad.out 2>&1; then
  echo 'backup published corrupt packed bytes' >&2; exit 1
fi
grep -q 'corrupt committed pack record' backup-bad.out
[[ ! -e $t/backup-bad && -d $t/backup-bad.incomplete ]]
cp -Rp backup backup-bad-index
printf X >>backup-bad-index/packs/index
if bash tools/restore-check.sh "$t/backup-bad-index" >rc-bad.out 2>&1; then
  echo 'restore-check accepted a bad pack index' >&2; exit 1
fi
grep -q 'pack index' rc-bad.out
if bash tools/restore.sh "$t/backup-bad-index" "$t/restore-bad" >restore-bad.out 2>&1; then
  echo 'restore published a bad pack index' >&2; exit 1
fi
grep -q 'pack index' restore-bad.out
[[ ! -e $t/restore-bad && -d $t/restore-bad.incomplete ]]
if "$bin" finish-restore --data-dir "$t/restore-bad.incomplete" >finish-bad.out 2>&1; then
  echo 'finish-restore accepted a bad pack index' >&2; exit 1
fi
grep -q 'staged packs' finish-bad.out

echo '== device loss: the live data directory is destroyed, then restored'
rm -rf "$t/data"
[[ ! -e $t/data ]]
mkdir data3
printf 'x' >data3/occupied
if bash tools/restore.sh "$t/backup" "$t/data3" >restore-refused.out 2>&1; then
  echo 'restore reused a non-empty destination' >&2; exit 1
fi
grep -q 'not an empty directory' restore-refused.out
rm -rf data3
bash tools/restore.sh "$t/backup" "$t/data2" >restore.out 2>&1
[[ -d $t/data2 && ! -e $t/data2.incomplete ]]

echo '== restart on the restored copy: every seeded byte comes back'
start "$t/data2" live2
addr2=$(addr_of live2)
http GET "http://$addr2/v1/vault" - vget2
ok vget2 200
cmp v1.bin vget2.body
grep -i "^etag: $vetag" vget2.hdr >/dev/null
http GET "http://$addr2/v1/log?after=0&limit=128" - logget
ok logget 200
python3 rehearsal.py check-log logget.body \
  "$(cat id1.hex)" r1.bin "$(cat id2.hex)" r2.bin "$(cat id3.hex)" r3.bin
http GET "http://$addr2/v1/log/head" - headget
ok headget 200
grep -q '"seq":3' headget.body
for b in blob1 blob2; do
  http GET "http://$addr2/v1/blobs/$(cat "$b.id")" - ${b}get
  ok ${b}get 200
  cmp "$b.bin" "${b}get.body"
  grep -i "^etag: \"$(cat "$b.id")\"" "${b}get.hdr" >/dev/null
done
http GET "http://$addr2/v1/checkpoint" - ckget2
ok ckget2 200
cmp ck.bin ckget2.body
grep -i '^etag:' ckget2.hdr | tr -d '\r' >ck.headers.got
grep -i '^x-ssync-checkpoint-seq:' ckget2.hdr | tr -d '\r' >>ck.headers.got
grep -i '^x-ssync-vault-etag:' ckget2.hdr | tr -d '\r' >>ck.headers.got
grep -i '^x-ssync-prefix:' ckget2.hdr | tr -d '\r' >>ck.headers.got
cmp ck.headers.wanted ck.headers.got
http GET "http://$addr2/v1/stats" - statsget
ok statsget 200
grep -q '"blob_count":2' statsget.body

echo '== graceful stop of the restored server'
live2_pid=${pids[${#pids[@]}-1]}
stop_clean "$live2_pid" live2

echo 'PASS: install, seed, offline verify, backup, restore-check, failed-backup legs, device loss, restore, and byte-exact recovery of the vault, three log records, two blobs and the checkpoint slot'
