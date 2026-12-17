# C1 opt-in test: compile-only receipt (base e929c2a3)

Scope: static, offline source and build-input verification only. No test was run. No runtime, release, or production acceptance is claimed.

- Base: `e929c2a32faac86909ea70ec34fcad73753cda73` (tree `d52069f13aaaf8c8f2c88864bd3d241337035feb`).
- Change: `crates/ssync-core/tests/cases/queue_recovery.rs` only. 395 insertions, 0 deletions.
- Source patch SHA-256: `b26c55a8bbe69ec4e8d279f297ef99599330c1dc8a4cbecf00578b4204633657`.
- Selector: `queue_recovery::c1_native_ack_before_settle_preserves_newer_edit`. It is `#[cfg(unix)]` and `#[ignore]` (opt-in). It needs supervisor-provided `SSYNC_C1_ENDPOINT`, `SSYNC_C1_TOKEN_FILE` and `SSYNC_C1_SCRATCH`.
- Patched file SHA-256: `2ae19b0cfd46c52392d6b1df8fefd265cd164d8fcb27169f088e487a7311199c` (base file: `ba9db7e2015ada496681d16813e70d2a5da117b997c80364ad380a17ed6d2a91`). Identical to the input of both builds.
- Two offline `release --no-run` builds (linux x86_64 ELF64 PIE) are byte-identical: 25,825,744 bytes, SHA-256 `f09518737ca674e73e87a7d2d07ead9a681ae39508f4015b2a54d3ea2209f57a`. Both contain the selector. `SOURCE_DATE_EPOCH=1797151605`.
- Source manifests (1,197 entries) and registry manifests (37,996 entries) are unchanged pre/post build and identical across the two builds.

Limits: not a signed build attestation. The binaries are not published. The test is not executed.
