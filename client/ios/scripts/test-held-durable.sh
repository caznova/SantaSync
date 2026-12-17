#!/usr/bin/env bash
# Run the hosted loopback test on a caller-selected, booted simulator.
set -euo pipefail
: "${SSYNC_SIM_ID:?}" "${SSYNC_BINDING_FIXTURE:?}" "${SSYNC_TEST_OUTPUT:?}"
cd "$(dirname "$0")/../.."
mkdir -p "$SSYNC_TEST_OUTPUT"
work=$(mktemp -d); peer=; fixture=; queue_fixture=
cleanup() { for pid in "$peer" "$fixture" "$queue_fixture"; do if [[ -n $pid ]]; then kill "$pid" 2>/dev/null || true; fi; done; rm -rf "$work"; }
trap cleanup EXIT
mkfifo "$work/lifetime"
exec 9<>"$work/lifetime"
"$SSYNC_BINDING_FIXTURE" --empty <&9 >"$work/fixture" & fixture=$!
for _ in {1..100}; do [[ $(wc -l <"$work/fixture") -ge 2 ]] && break; sleep .05; done
{ read -r upstream; read -r TEST_RUNNER_SSYNC_DURABLE_TOKEN; } <"$work/fixture"
python3 ios/scripts/durable-reply-peer.py "$upstream" >"$work/peer" & peer=$!
for _ in {1..100}; do [[ -s $work/peer ]] && break; sleep .05; done
read -r TEST_RUNNER_SSYNC_DURABLE_PEER <"$work/peer"
"$SSYNC_BINDING_FIXTURE" --empty <&9 >"$work/queue-fixture" & queue_fixture=$!
for _ in {1..100}; do [[ $(wc -l <"$work/queue-fixture") -ge 2 ]] && break; sleep .05; done
{ read -r TEST_RUNNER_SSYNC_QUEUE_URL; read -r TEST_RUNNER_SSYNC_QUEUE_TOKEN; } <"$work/queue-fixture"
export TEST_RUNNER_SSYNC_DURABLE_TOKEN TEST_RUNNER_SSYNC_DURABLE_PEER TEST_RUNNER_SSYNC_QUEUE_URL TEST_RUNNER_SSYNC_QUEUE_TOKEN
xcodebuild -project ios/SsyncIOSApp/SsyncIOS.xcodeproj -scheme SsyncIOS -destination "id=$SSYNC_SIM_ID" -derivedDataPath "$SSYNC_TEST_OUTPUT/dd" -resultBundlePath "$SSYNC_TEST_OUTPUT/result.xcresult" -parallel-testing-enabled NO -only-testing:SsyncIOSIntegrationTests/RealVaultIntegrationTests/testDurableDriverHeldBlobReply -only-testing:SsyncIOSIntegrationTests/RealVaultIntegrationTests/testLockDuringQueuedDurableReceiptBind test
