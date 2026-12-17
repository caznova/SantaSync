# Sourced by the owner tools. Never infer the lock domain from whether a
# daemon happens to answer in this process's environment.
script_dir=$(cd -- "$(dirname -- "$0")" && pwd -P)
unset SSYNC_RUN SSYNC_ENGINE_ID
set -a
source "$script_dir/.env"
set +a
case ${SSYNC_RUN:-} in
  native|container) ;;
  *) echo 'Set SSYNC_RUN=container or SSYNC_RUN=native in deploy/.env' >&2; exit 1 ;;
esac
: "${SSYNC_HOST_DATA_DIR:?Set SSYNC_HOST_DATA_DIR in deploy/.env}"
if [[ $SSYNC_RUN == container ]]; then
  : "${SSYNC_ENGINE_ID:?Set SSYNC_ENGINE_ID in deploy/.env to the server Docker engine ID}"
  engine_id=$(docker info --format '{{.ID}}') || { echo 'Docker engine unavailable; refusing offline operation' >&2; exit 1; }
  [[ $engine_id == "$SSYNC_ENGINE_ID" ]] || { echo 'Wrong Docker engine for this data directory; nothing copied' >&2; exit 1; }
fi

backup_path() {
  local resolved
  resolved=$(cd -- "$1" && pwd -P) || return 1
  [[ $resolved != / && $resolved != *.incomplete && $(basename -- "$1") != *.incomplete ]] || {
    echo 'Refusing incomplete backup or filesystem root' >&2; return 1;
  }
  printf '%s\n' "$resolved"
}

verify_copy() {
  local copy=$1
  shift
  if [[ $SSYNC_RUN == native ]]; then
    "${SSYNC_BIN:-ssync-server}" verify --data-dir "$copy" "$@"
  else
    docker run --rm --network none --mount "type=bind,src=$copy,dst=/data,readonly" \
      "${SSYNC_IMAGE:-ssync-server:local}" verify --data-dir /data "$@"
  fi
}
