# iOS request-rate denial qualification

Core pin: `c45bc93b241b267d2ff08e1904afa05bb8731f62`; Apple base: `32e7be0d8fc659c895aafda83343a2a504115506`.

Regenerate **both** bindings and archives with `ios/scripts/build-ios-libs.sh`.
The generated artifacts are gitignored; preserve `ios/build/SsyncIOSFFI.provenance.json`
and verify its fingerprint with `ios/scripts/build-ios-libs.sh --print-fingerprint`.

`SsyncClientError.rateLimited(retryAfter:)` is distinct from upload-slot saturation,
protocol failure, credentials rejection, and read-only admission. The optional hint
is preserved (including nil and zero). Banners use closed-set localization keys and
render only validated numeric hints, not remote detail.

The shipping authentication caller remains closed on a refusal, performs no inline
or automatic retry, and applies a monotonic floor to subsequent user attempts.
The floor is at least the hint, or one second for nil/zero. It survives lock/close.
This is not a general transfer scheduler change: notably, a multi-request mutation
must not infer "nothing committed" just from a rate denial. Upload-busy scheduling
and the active lifecycle remediation are deliberately untouched.

## Actual server and app/native path

Use the synthetic-only harness with a server binary SHA-256 of
`cff5ab9deb566dfa0ce2e24d8ae80eb0c5b57883797eaed08b0a73094f895c5e`
(recorded server source `3a94dfc4aa0c54e0be999bd38166c49001e89783`).
The default pin validates the historical artifact. For the Mac Simulator, the
separately built macOS arm64 artifact of the same source commit has SHA-256
`5bc26aaebf0fcaf2b057e5d1806f0861996e41041ba663281e120e8f3bca94bd`; select
that exact pin with `--macos-arm64-pin`. The harness still rejects any other
binary and records the verified hash in `PASS.json`.

```sh
python3 ios/scripts/test-rate-limit-real.py --server /path/to/ssync-server \
  --output /fresh/evidence
```

Default: Swift package `RateLimitTests`, using `RealVaultClient` and the shipping
`VaultViewModel`. For the hosted iOS app path, first build-for-testing for an arm64
simulator (the archive has no x86_64 slice), then:

```sh
python3 ios/scripts/test-rate-limit-real.py --server /path/to/ssync-server \
  --output /fresh/hosted-evidence -- \
  xcodebuild test-without-building \
  -project ios/SsyncIOSApp/SsyncIOS.xcodeproj -scheme SsyncIOS \
  -derivedDataPath /path/to/DerivedData \
  -destination 'platform=iOS Simulator,id=OWNED_SIMULATOR_UUID' \
  -parallel-testing-enabled NO \
  -only-testing:SsyncIOSIntegrationTests/RateLimitRealServerTests/testRealVaultDenialStaysTypedAndClosed \
  CODE_SIGNING_ALLOWED=NO
```

The harness launches an isolated real server with limits enabled and synthetic
credentials. Before each app GET, the relay consumes the real request bucket,
then forwards the app's GET `/v1/vault` and the actual server response. It does not
manufacture 429s. `wire.jsonl` records the two real 429 `rate_limited` bodies and
`Retry-After: 1`; `server.log` supplies audit corroboration. Exactly two app GETs
are required (one native API assertion, one shipping caller assertion), followed
by a blocked immediate user attempt and a 1.2-second no-automatic-retry window.
Wire accounting snapshots `events` immediately upon client process exit before
`relay.shutdown()`, so coverage applies only to responses/requests completed before
client exit, not in-flight sockets still active at exit.

The app-hosted tests also verify the localized numeric banner and distinguish
nil, zero, fractional hints, upload-busy, and protocol errors. Fixture-only tests
are supplementary, not substitutes for the real-server receipt.

## Gates and ownership

The separate active `pipe_mx8m78b6h284` iOS remediation owns lifecycle/transfer
qualification and the duplicate `assertHeld` test helper fix at the Apple base.
Do not duplicate those fixes here. If package tests are blocked by that helper,
record the baseline failure and any validation-only overlay explicitly.

Simulator/host success does **not** satisfy the physical-device gate (protected
data, lock/background, Keychain, Files/provider semantics). No push, deployment,
or joined release approval is implied by this candidate.
