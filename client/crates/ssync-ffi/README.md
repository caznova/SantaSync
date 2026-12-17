# ssync-ffi

UniFFI bindings for the blocking `ssync-core` API. Core records and errors are described as remote types; `Vault` and `FileReader` are objects. Release readers when finished (Kotlin `use`); locking the vault immediately invalidates all of them. Read a whole file with `readNext` so it is version-stable and the final bytes are released only after the content hash passes.

See [scripts/README.md](../../scripts/README.md) for Android generation and the host binding checks. The `binding_fixture` example is a loopback test peer, not part of the shared library.

`SSYNC_SERVER_BIN=/path/to/ssync-server cargo test -p ssync-ffi --test rate_limited -- --nocapture`
exercises the exported `Vault::configure` through Core/HTTP against a disposable, loopback-only
release peer with a one-request budget. It asserts the typed nullable duration, recovery after
the hint and actual peer audit request counts (no inline retry), allowing up to three calls
if host scheduling refills the bucket. The separate synthetic test rejects missing, malformed,
date and duplicate hints and read-side `upload_busy`, and checks zero/capped hints. Without
`SSYNC_SERVER_BIN`, the release-peer test prints a skip notice; it is not real-peer evidence.
The Android MF1 evidence run pins server `3a94dfc4aa0c54e0be999bd38166c49001e89783`.
