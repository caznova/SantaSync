#!/usr/bin/env bash
set -euo pipefail
[[ $# == 0 ]] || { echo "Usage: $0" >&2; exit 2; }
echo "Recover keeps only the valid journal prefix. Make room for an evidence copy of the entire journal." >&2
source "$(dirname -- "$0")/offline-config.sh"
if [[ $SSYNC_RUN == container ]]; then
  compose=(docker compose --env-file "$script_dir/.env" -f "$script_dir/compose.yaml")
  "${compose[@]}" stop server
  echo 'Server stopped. After reviewing the result, start with: docker compose --env-file deploy/.env -f deploy/compose.yaml up -d server' >&2
  "${compose[@]}" run --rm --no-deps server recover --data-dir /data
else
  # A temporarily free LOCK alone cannot exclude a launchd restart loop.
  label=${SSYNC_LAUNCHD_LABEL:-org.ssync.server}
  [[ $label =~ ^[a-zA-Z0-9_.-]+$ ]] || { echo 'Invalid SSYNC_LAUNCHD_LABEL' >&2; exit 1; }
  # 113 is launchctl's service-not-found result. Do not confuse an access
  # error or an unavailable service manager with proof that the job is gone.
  if launchctl print "system/$label" >/dev/null; then
    sudo launchctl bootout "system/$label" || { echo 'Could not unload launchd job; recovery not run' >&2; exit 1; }
  else
    rc=$?; [[ $rc == 113 ]] || { echo "Cannot check launchd job system/$label; recovery not run" >&2; exit 1; }
  fi
  echo "Job unloaded or already absent. After comparing the result, reload with: sudo launchctl bootstrap system /Library/LaunchDaemons/$label.plist" >&2
  "${SSYNC_BIN:-ssync-server}" recover --data-dir "$SSYNC_HOST_DATA_DIR"
fi
