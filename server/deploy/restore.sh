#!/usr/bin/env bash
# Restore into a new sibling tree, not on top of an earlier SQLite generation.
set -euo pipefail
flag=''
if [[ ${1:-} == --source-stopped ]]; then flag=$1; shift; fi
[[ $# == 2 && -d $1 ]] || { echo "Usage: $0 [--source-stopped] BACKUP NEW_DATA_DIRECTORY" >&2; exit 2; }
parent=$(cd -- "$(dirname -- "$2")" && pwd -P)
leaf=$(basename -- "$2")
[[ $leaf != / && $leaf != . && $leaf != .. && $leaf != *.incomplete ]] || { echo 'Invalid destination' >&2; exit 1; }
dest=$parent/$leaf
stage=$dest.incomplete
if [[ -e $stage || -L $stage ]]; then
  echo "An earlier restore did not finish. Remove '$stage' after checking it, or choose a new destination. Nothing was reused." >&2
  exit 1
fi
source "$(dirname -- "$0")/offline-config.sh"
backup=$(backup_path "$1")
case "$dest/" in "$backup/"*) echo 'Destination inside backup' >&2; exit 1 ;; esac
python3 - "$dest" <<'PY'
import os, sys
p = sys.argv[1]
if os.path.lexists(p) and (os.path.islink(p) or not os.path.isdir(p) or os.listdir(p)):
    sys.exit('Destination exists and is not an empty directory: ' + p)
PY
python3 "$script_dir/sync-copy.py" restore "$backup" "$stage" ${flag:+"$flag"}
verify_copy "$stage" ${flag:+"$flag"}
# Run in the service's permission domain, on the verified copy only. Do not
# infer container access from host uid numbers (Desktop and user namespaces).
if [[ $SSYNC_RUN == container ]]; then
  check=(docker run --rm -i --network none --user 10001:10001 --mount "type=bind,src=$stage,dst=/data" --entrypoint sh "${SSYNC_IMAGE:-ssync-server:local}" -se -- /data)
else
  [[ $(id -u) != 0 ]] || { echo 'Run native restore as the service user, not root' >&2; exit 1; }
  check=(sh -se -- "$stage")
fi
"${check[@]}" "$flag" <<'ACCESS'
cd "$1"
# Add owner bits only when needed. If not the owner (or blocked by ACLs,
# immutable flags or the mount), report the path and do not publish.
check_dir() {
  if ! { [ -r "$1" ] && [ -w "$1" ] && [ -x "$1" ]; }; then chmod u+rwx "$1"; fi
  if ! { [ -r "$1" ] && [ -w "$1" ] && (cd "$1"); }; then echo "Service cannot use directory: $1" >&2; exit 1; fi
}
check_dir .
if [ "$2" = --source-stopped ] && [ ! -e LOCK ]; then
  # Never alter the source; make the confirmed, checked copy startable.
  ( set -C; : > LOCK )
fi
if [ -d tmp ]; then
  check_dir tmp
  # Match startup cleanup: immediate, regular, server-named files only.
  for p in tmp/.ssync-*; do
    if [ ! -L "$p" ] && [ -f "$p" ]; then
      rm -- "$p" || { echo "Service cannot remove scratch file: $p" >&2; exit 1; }
    fi
  done
fi
find blobs -type d -exec sh -ec '
  for p do
    if ! { [ -r "$p" ] && [ -w "$p" ] && [ -x "$p" ]; }; then chmod u+rwx "$p"; fi
    if ! { [ -r "$p" ] && [ -w "$p" ] && (cd "$p"); }; then echo "Service cannot use directory: $p" >&2; exit 1; fi
  done' check {} +
# Blob quarantine may need to truncate an individual canonical file. Dot
# notes and evidence are never written. No truncation or write for the test.
check_file() {
  if [ ! -w "$1" ]; then chmod u+rw "$1"; fi
  : 3<>"$1" || { echo "Service cannot open $1 read/write" >&2; exit 1; }
}
check_file journal
if [ -f LOCK ]; then check_file LOCK; fi
if [ -d packs ]; then
  check_dir packs
  for p in packs/*.pack; do
    if [ -f "$p" ]; then check_file "$p"; fi
  done
fi
find blobs -type f ! -name '.*' -exec sh -ec '
  for p do
    if [ ! -w "$p" ]; then chmod u+rw "$p"; fi
    : 3<>"$p" || { echo "Service cannot open $p read/write" >&2; exit 1; }
  done' check {} +
ACCESS
if [[ $SSYNC_RUN == native ]]; then
  "${SSYNC_BIN:-ssync-server}" finish-restore --data-dir "$stage"
else
  docker run --rm --network none --user 10001:10001 --mount "type=bind,src=$stage,dst=/data" \
    "${SSYNC_IMAGE:-ssync-server:local}" finish-restore --data-dir /data
fi
python3 "$script_dir/sync-copy.py" tree "$stage"
python3 "$script_dir/sync-copy.py" publish "$stage" "$dest"
printf 'Journal, loose blobs and committed packs restored and verified. Keep the old directory. Set SSYNC_HOST_DATA_DIR=%s in deploy/.env before starting.\n' "$dest"
[[ $SSYNC_RUN != native ]] || echo 'Also change --data-dir in the native service.'
