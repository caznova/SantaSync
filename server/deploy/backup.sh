#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 1 ]]; then
  echo "Usage: $0 NEW_BACKUP_DIRECTORY" >&2
  exit 2
fi
source "$(dirname -- "$0")/offline-config.sh"
data=$(cd -- "$SSYNC_HOST_DATA_DIR" && pwd -P)
# The parent must exist; resolve it physically, then create only the leaf.
parent=$(cd -- "$(dirname -- "$1")" && pwd -P)
dest=$parent/$(basename -- "$1")
[[ -d $data && $data != / ]] || { echo "Invalid data directory: $data" >&2; exit 1; }
case "$dest/" in
  "$data/"*) echo "Backup destination must not be inside the data directory" >&2; exit 1 ;;
esac
[[ ! -e $dest && ! -L $dest ]] || { echo "Destination already exists: $dest" >&2; exit 1; }
compose=(docker compose --env-file "$script_dir/.env" -f "$script_dir/compose.yaml")
engine=0
was_running=
if [[ $SSYNC_RUN == container ]]; then
  engine=1
  was_running=$("${compose[@]}" ps --status running -q server)
fi
restart() {
  if [[ -n $was_running ]]; then
    echo "Restarting server..." >&2
    "${compose[@]}" start server || { echo "ERROR: restart failed; start the server manually" >&2; return 1; }
  fi
}
# A restart failure must make the whole command fail, even after a good copy.
trap 'rc=$?; restart || rc=1; exit "$rc"' EXIT
if ((engine)); then "${compose[@]}" stop server; fi
# flock(2), the same whole-file advisory lock as Rust File::try_lock on
# Linux/macOS. Pass the locked descriptor to cp, so even killing this script
# can't unlock an in-progress copy. The copy of LOCK is a different inode.
stage=$dest.incomplete
python3 "$script_dir/sync-copy.py" backup "$data" "$stage"
verify_copy "$stage"
[[ ! -e $dest && ! -L $dest ]] || { echo 'Backup destination appeared during copy' >&2; exit 1; }
python3 "$script_dir/sync-copy.py" tree "$stage"
python3 "$script_dir/sync-copy.py" publish "$stage" "$dest"
echo "Verified stopped copy (journal, loose blobs, packs and evidence) published to $dest"
