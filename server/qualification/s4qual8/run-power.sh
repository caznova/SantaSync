#!/bin/bash
# Flush-cutpoint model (honest + drop) against one exact candidate binary.
#
#   run-power.sh <evidence dir with ssync-server-linux> <expected sha256>
#
# The expected SHA-256 is the candidate's, taken from that gate's build
# manifest; there is no default. When the evidence directory carries a
# SHA256SUMS manifest, the expected hash must also appear in it for
# `ssync-server` or `ssync-server-linux`, so a stale or hand-typed hash
# cannot silently select another build. The binary is re-hashed on the host
# and again inside the container before it runs.
set -eu
e=${1:?path to gate evidence with ssync-server-linux}
want=${2:?expected sha256 of ssync-server-linux (candidate manifest)}
case $want in
    *[!0-9a-f]* | '') echo "expected sha256 must be 64 lowercase hex" >&2; exit 2 ;;
esac
[ ${#want} -eq 64 ] || { echo "expected sha256 must be 64 lowercase hex" >&2; exit 2; }
p=$(cd "$(dirname "$0")" && pwd)
i=sha256:8508fafe4db9dd9d104f82678817ab9af88987953fe6775cc115535042d3c67e
sum=sha256sum; command -v sha256sum >/dev/null || sum="shasum -a 256"
have=$($sum "$e/ssync-server-linux" | cut -d' ' -f1)
if [ "$have" != "$want" ]; then
    echo "ssync-server-linux is $have, not the candidate $want" >&2
    exit 2
fi
if [ -f "$e/SHA256SUMS" ] &&
    ! grep -Eq "^$want [ *]?(.*/)?ssync-server(-linux)?\$" "$e/SHA256SUMS"; then
    echo "candidate $want is not listed for ssync-server in $e/SHA256SUMS" >&2
    exit 2
fi
echo "$want" >"$e/power-candidate.sha256"
status=0
for mode in honest drop; do
    rc=0
    docker run --rm --pull=never --network none --mount "type=bind,src=$e,dst=/evidence,readonly" \
        --mount "type=bind,src=$p,dst=/probe,readonly" --entrypoint bash "$i" -ec '
        echo "$2  /evidence/ssync-server-linux" | sha256sum -c -
        gcc -Wall -Wextra -Werror -shared -fPIC /probe/flush.c -o /tmp/flush.so
        if [[ $1 == drop ]]; then export DROP=1; fi
        timeout 80s python3 -u /probe/power.py' power "$mode" "$want" >"$e/$mode.log" 2>&1 || rc=$?
    echo "$rc" >"$e/$mode.exit"
    [ "$rc" = 0 ] || status=$rc
done
exit "$status"
