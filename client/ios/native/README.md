# sSync iOS ABI

`ssync-ios` is a standalone Cargo workspace. Its library re-exports the
`ssync-ffi` UniFFI surface and adds `openSnapshot`, which pairs a file reader
with its visible node sequence. Both sequence reads and the reader come from
the supplied vault; no separate store path or key is needed. If the node changes during open, the caller
gets `Cancelled` instead of a sequence for the wrong file version.

Use `NativeSecret` for token, password, recovery-key and session-key transport.
Transfer up to eight bytes per little-endian word; use `byteLen` for the tail.
Secret-input operations consume their handles, including on error. Explicitly
`wipe` exported handles after reading. These APIs avoid UniFFI string/byte
buffers for secrets; they do not erase copies retained by the caller or OS.

Phase 1 keeps `crates/**` read-only:

- `open_vault_anchored` holds read-only handles for both protected directories.
  It checks their paths, ancestors, and handle identities around `Vault::open`.
  The caller must still coordinate the namespace: fd-anchored open inside
  `ssync-core` is Phase 2. A post-open check cannot undo pathname side effects.
- For an approved overwrite, pass the reviewed node ID and sequence to
  `upload_stream_verified`. It syncs and checks `(nodeId, seq)` immediately
  before `upload_stream`. A concurrent change after the check is still possible;
  atomic server-side compare-and-swap in the core append transaction is Phase 2.
- `unlock_with_session_key_words` moves one 32-byte `Vec<u8>` into `ssync-core`,
  which wraps it in `Zeroizing` on entry to wipe it on drop. The bridge no
  longer owns the buffer; guaranteeing a wipe on any error before entry to
  that routine is Phase 2 core work.

Use `open_managed` (`openManaged` in Swift) with an unlocked vault and the
path, device, and inode for both `dataDir` and `dataDir/managed`. The bridge
holds both directory handles and rechecks their identities and paths before
and after open. Rust reads the endpoint and bearer token from SQLCipher
`store.db` through a read-only connection and closes it before opening the
managed journal. Swift receives a `ManagedVault` handle, never the token.
The encrypted pending journal lives at `dataDir/managed/pending.db`.
On a post-open identity failure, the bridge drops the managed handle and
attempts cleanup only for a fresh journal in the original directory, leaving
replacement paths and pre-existing journals alone. The caller must still
coordinate the namespace while the path-based core opens.

From the repository root on an Apple Silicon Mac with Xcode and the arm64
Rust targets for iOS, iOS Simulator and macOS installed:

```sh
export PATH="$HOME/.cargo/bin:$PATH"
./ios/scripts/build-ios-libs.sh
swift test --package-path ios/SsyncIOSKit
```

The script packages the three static archives and both UniFFI C modules into
`ios/build/SsyncIOSFFI.xcframework`. It generates matching Swift sources under
`ios/SsyncIOSKit/Sources/SsyncBindings/Generated/`. Both outputs are local
build products: regenerate them together before using the Swift package. Use
`--sim-only` to omit the device slice while retaining host smoke-test support.

The release gate regenerates these gitignored files rather than using `git diff`.
Check `ios/build/SsyncIOSFFI.provenance.json`: `input_fingerprint` must match
`ios/scripts/build-ios-libs.sh --print-fingerprint` (also pass `--sim-only` for
that mode). Check `mode`, `slices`, and each `sha256` entry against the archive
under `ios/build/` or the corresponding file in `SsyncBindings/Generated/`.
The full build includes the device, simulator and macOS slices.

Publication stages a complete generation and switches one shared link under
`ios/build/.publish.lock`. Run the initial migration from legacy outputs before
starting consumers. A verifier or compiler that must read multiple paths across
a concurrent rebuild should acquire the same `mkdir` lock for its entire read
and `rmdir` it afterwards. Do not remove another live publisher's lock.

For every slice, the script extracts the bundled SQLCipher object and checks its
symbols and strings for implementation markers and the absence of logging. It exports
`LIBSQLITE3_FLAGS="-DSQLCIPHER_OMIT_LOG -DSQLCIPHER_OMIT_LOG_DEVICE"` to
compile out SQLCipher logging, including the unredacted Apple `os_log` sink.
Set `SSYNC_IOS_TARGET_DIR` to override the slice build directory; otherwise
it uses `CARGO_TARGET_DIR` if set, or `target/ios-binding`.

The host Swift test starts a disposable loopback `binding_fixture` and closes
its stdin on completion. No external service or credentials are needed. For
the native ABI contract tests alone, run
`$HOME/.cargo/bin/cargo test --manifest-path ios/native/Cargo.toml`.
