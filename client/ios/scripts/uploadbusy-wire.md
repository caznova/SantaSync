# App-hosted upload-busy wire qualification

Run from the client checkout, with native Simulator artifacts already built and an
available iOS Simulator. Requires Python 3, Xcode, and an independently built real
`ssync-server` at `f5716909a26b5a1583850ea5c6714be77a040922`. No server/Core edits or
deployment are involved. Record the server executable SHA-256 alongside evidence.

```sh
export SSYNC_TEST_OUTPUT=/absolute/path/to/new-evidence-directory
export SSYNC_UPLOADBUSY_SERVER=/absolute/path/to/ssync-server
export SSYNC_SIM_ID=<simulator-UUID>
mkdir -p "$SSYNC_TEST_OUTPUT/logs"
xcodebuild build-for-testing \
  -project ios/SsyncIOSApp/SsyncIOS.xcodeproj -scheme SsyncIOS \
  -derivedDataPath "$SSYNC_TEST_OUTPUT/DerivedData" \
  -destination "platform=iOS Simulator,id=$SSYNC_SIM_ID" \
  -parallel-testing-enabled NO CODE_SIGNING_ALLOWED=NO ONLY_ACTIVE_ARCH=YES
python3 ios/scripts/test-uploadbusy-wire.py durable \
  testUploadBusySuspendsDurableUploadAndResumesSameJobWhenServerAdmits \
  /v1/blobs/batch > "$SSYNC_TEST_OUTPUT/logs/durable-wire.log" 2>&1
python3 ios/scripts/test-uploadbusy-wire.py one-shot \
  testUploadBusySuspendsOneShotUploadAndResumesWhenServerAdmits \
  /v1/blobs/ > "$SSYNC_TEST_OUTPUT/logs/one-shot-wire.log" 2>&1
```

`SSYNC_DERIVED_DATA` optionally selects an existing build-for-testing directory.
Use a new tag/output directory for reruns: existing server state is refused.
The script starts a fresh loopback server per case, caps uploads at one, forwards
app HTTP bytes unchanged, and terminates only its own server child. A separate
loopback control port serves the observer trace to XCTest through
`SSYNC_UPLOADBUSY_TRACE_URL`. This is fixture telemetry, not a mocked app response.
Configured XCTest runs fail if trace instrumentation is missing. With all three
URL/token/password variables unset, real-server cases still skip explicitly.

Both XCTest and the runner require **1 refusal / 2 uploads / 1 body**:
exactly one typed `429 upload_busy` response with `Retry-After: 1`, one
corresponding `upload_busy` JSON body, and two upload attempts (the refused
initial attempt and the resumed attempt after explicit `resume(_:)`). They
correlate connection IDs (`uploads[0].conn == refusal.conn == body.conn`) and
enforce monotonic ordering (`uploads[0].time <= refusal.time <= body.time <=
uploads[1].time`) using one fixture-side monotonic clock. Swift suspends on the
first refusal until explicit `resume(_:)`, so there is no automatic
`Retry-After` timer or `1.0 s / 2.0 s` backoff bound.

These small-payload real-peer tests exercise one-shot `Upload::put`
(`PUT /v1/blobs/...`) and small-payload durable `flush_small` /
`put_blobs_batch` (`POST /v1/blobs/batch`), neither of which retries
`429 upload_busy` inline in Core. By contrast, Core's native large-chunk
`put_blob` path can retry `429 upload_busy` inline via `retry_busy` when
`UploadBusyPolicy` is not `Defer`; scoped FFI calls use the default
`RetryInline` policy.

Fragmented request headers retain the timestamp of their first bytes. The 50 ms
`/v1/stats` polling (`waitForActiveUploadsZero`) waits for `active_uploads == 0`
after releasing the occupied permit so explicit `resume(_:)` does not race
connection teardown into a second `429`. The observer supports the HTTP/1
framing used by this f571 fixture; missing bodies, unexpected counts, or parse
failures fail qualification. This loopback observer measures receipt at the
proxy, not the client's internal socket-send instant.

Artifacts include raw monotonic JSON events, server logs,
xcodebuild logs and `.xcresult` bundles. Durable assertions additionally check
that the same queued Core job becomes done, while one-shot asserts no Core jobs.
Both verify exact published bytes, cleared errors and zero active uploads.
