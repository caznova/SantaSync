# Exact-server macOS regression evidence

Use synthetic vaults, loopback servers, and fresh owned NFS mount roots only.
Do not reuse production state, deploy, or publish joined builds. Mount failures
are failures, not skips. Keep historical failed-run evidence untouched.

## Reproducible run record

Choose a new evidence directory outside the checkout. Record `git rev-parse HEAD`,
`git rev-parse HEAD^{tree}`, the working diff (if any), tool versions, and the
complete command, combined output and **raw exit status** of every command.
Do not infer a build's success from a binary's existence or a piped `tee` exit.

From `macos/`, capture separate logs for:

- `cargo build --release --locked`
- `cargo build --locked`
- `cargo test --locked` (includes supervised kernel-mount lifecycle tests; a
  failure reports the retained `$TMPDIR/ssync-mount-test-*` root and log)

Hash both newly built daemon binaries with SHA-256. Set `SSYNC_DAEMON_BIN` to the
release binary and `SSYNC_DAEMON_SHA256` to its trusted build-record digest.
Set `SSYNC_SERVER_BIN` to the exact `3a94dfc4aa0c54e0be999bd38166c49001e89783`
server, SHA-256 `cff5ab9deb566dfa0ce2e24d8ae80eb0c5b57883797eaed08b0a73094f895c5e`.
First-busy and teardown runners reject mismatches before launching processes;
first-busy also rejects a missing daemon digest, including under Python `-O`.
Run actual assertion-based regressions **without** `-O`.

Set `PYTHONDONTWRITEBYTECODE=1` (or use `python3 -B`). Run:

- `test-mac-review-harness.py` (timing boundary, hash rejection, wrapper lifecycle)
- `test-upload-cooldown-real.py`
- `test-vfs-upload-cooldown-real.py`
- `test-firstbusy-caller-real.py` with `SSYNC_EVIDENCE_DIR` pointing to a new,
  **not pre-created** directory; it records verified binary hashes itself.

Use `SSYNC_AUDIT_LOG` for the cooldown runners' server audit output.

## Shipping Swift callers and build hygiene

Set `SSYNC_VFS_EVIDENCE` to a fresh evidence directory. From `macos/SsyncMacApp/`
(or with explicit `--package-path`), run:

```sh
swift build --build-tests --scratch-path "$SSYNC_VFS_EVIDENCE/build"
swift test --skip-build --scratch-path "$SSYNC_VFS_EVIDENCE/build"
```

Then run `test-vfs-teardown-callers-real.py`. The prebuild and runner must use
**the same scratch path**. Do not run Swift builds from `macos/` without an
explicit package/scratch path: that leaves stray `macos/.build` files.
The runner records live/final mounts, IPC, wire traffic, readback hashes and
helper/server/Swift exits for lock, termination and recovery. Successful owned
runtime roots are removed only after readback, clean exits and a final mount
check; failed roots/helpers are retained for investigation, not force-killed.
Never clean another run's root or source worktree artifacts.

The mounted unmount check still requires completion strictly inside the original
1.0-second floor. It logs denial-to-start, unmount duration and denial-to-end;
a delayed completion fails with these measurements rather than silently
weakening cooldown coverage. No Retry-After header is fabricated or extended.

Finish with source `git status --porcelain -uall`, owned-root/mount checks, exact
final commit SHA and binary digests in the report. Do not create unused parallel
evidence directories. Preserve old evidence separately; a historical failure is
not a new passing run. GUI, sandbox, signing, notarization, distribution and iOS
gates are not closed by these command-line tests.
