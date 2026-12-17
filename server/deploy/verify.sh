#!/usr/bin/env bash
set -euo pipefail
[[ $# == 0 || ( $# == 1 && $1 == --source-stopped ) ]] || { echo "Usage: $0 [--source-stopped]" >&2; exit 2; }
source "$(dirname -- "$0")/offline-config.sh"
if [[ $SSYNC_RUN == native ]]; then
  exec "${SSYNC_BIN:-ssync-server}" verify --data-dir "$SSYNC_HOST_DATA_DIR" "$@"
fi
exec docker run --rm --network none --mount "type=bind,src=$SSYNC_HOST_DATA_DIR,dst=/data,readonly" \
  "${SSYNC_IMAGE:-ssync-server:local}" verify --data-dir /data "$@"
