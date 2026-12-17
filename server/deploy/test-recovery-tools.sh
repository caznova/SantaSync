#!/usr/bin/env bash
# Test job ordering without unloading a real LaunchDaemon on a developer's Mac.
set -eu
src=$(cd "$(dirname "$0")" && pwd -P)
t=$(mktemp -d); trap 'rm -rf "$t"' EXIT
cd "$t"
cp "$src/"{recover.sh,restore.sh,offline-config.sh} .
mkdir backup r.incomplete bin
printf 'keep' >r.incomplete/original
if bash restore.sh backup r >out 2>&1; then exit 1; fi
grep -q 'earlier restore did not finish' out; grep -q 'r.incomplete' out
[[ ! -e r && $(<r.incomplete/original) == keep ]]
printf 'SSYNC_RUN=native\nSSYNC_HOST_DATA_DIR=%s\nSSYNC_BIN=server\nSSYNC_LAUNCHD_LABEL=org.ssync.fixture\n' "$t" >.env
cat >bin/launchctl <<'SH'
#!/bin/sh
echo "$*" >>calls
case "$1" in print) exit "$PRINT_RC" ;; bootout) exit "$BOOT_RC" ;; *) exit 2 ;; esac
SH
printf '#!/bin/sh\nexec "$@"\n' >bin/sudo
printf '#!/bin/sh\necho "$*" >>calls\n' >bin/server
chmod +x bin/*
export PATH="$t/bin:$PATH" PRINT_RC=0 BOOT_RC=0
bash recover.sh </dev/null >out 2>&1
printf 'print system/org.ssync.fixture\nbootout system/org.ssync.fixture\nrecover --data-dir %s\n' "$t" >want
cmp calls want; grep -q 'bootstrap system' out
for pair in '0 1' '1 0'; do
  read -r PRINT_RC BOOT_RC <<<"$pair"; : >calls
  if bash recover.sh </dev/null >out 2>&1; then exit 1; fi
  ! grep -q '^recover' calls || exit 1
done
export PRINT_RC=113; : >calls
bash recover.sh </dev/null >out 2>&1; grep -q '^recover' calls
echo 'PASS: leftover not reused; bootout before recover; failed bootout/inspection fail closed; already absent can retry'
