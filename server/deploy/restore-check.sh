#!/usr/bin/env bash
set -euo pipefail
flag=''
if [[ ${1:-} == --source-stopped ]]; then flag=$1; shift; fi
[[ $# == 1 && -d $1 ]] || { echo "Usage: $0 [--source-stopped] STOPPED_SERVER_BACKUP_DIRECTORY" >&2; exit 2; }
source "$(dirname -- "$0")/offline-config.sh"
backup=$(backup_path "$1")
echo "Checking journal and hashing blobs in $backup (read only)" >&2
verify_copy "$backup" ${flag:+"$flag"}
