# Independent Android review: two prior SHOULDs

Reviewed client `90fab04d4ae49bc8d260d78d2a602f136f929636`. Scoped MUST: 0; SHOULD: 0. Evidence inspection, not a new build or emulator invocation by the reviewer.

**Ownership.** The naive IO return loses the cursor on cancelled resume. The parent revision fixed that window but cleared the slot before calling the receiver: a throw before admission leaked the tail. `UploadFlow.kt:36–49` now keeps the slot until normal return; unwinding abandons an unstarted plan, while `markStarted` prevents abandon from closing an admission-owned tail. A failed producer leaves no slot. At lines 61–70 and 88–93, empty plans are abandoned; normal review retains the plan; cancel and keyed composition disposal abandon idempotently; confirmation starts synchronously before disposal, leaving release to admission. The deterministic counting-tail tests cover cancelled resume, successful and failed delivery on both sides of ownership, review retention and repeated abandon. These model ownership, not UI instrumentation. Retained red XML: 1 failure in 7; green: 7/7, no skips or errors.

**Named run.** The attached instrumentation stdout is the actual synthetic wide-folder test, inspected for identifiers and copied unchanged. The run manifest records the exact SHA above, clean at build and install, API 36 arm64-v8a default emulator. One test passed in 2.298 s; walk cursors 1 opened/1 closed, 512 pulled/admitted, peak resident 256. Not a provider-wide memory guarantee. `apk.sha256` lists independently rehashed retained builds. Installed SHA-256 values (from the successful driver equality checks, not a second device pull):

| Installed package | Installed SHA-256 |
|---|---|
| io.acaz.ssync | ca37eec4f6eaaeb23028f85d4340cac1c787dfe6faa9f986dec53bb7c2d56a93 |
| io.acaz.ssync.test | 2221e36804a80b065d96cbeb0a3e806fb82d74edbd9dcd459f5f9d61c98ff52c |

The driver checks each installed `pm path` with on-device `sha256sum` before instrumentation. Verify this attachment with `shasum -a 256 -c records.sha256` here. No binaries, peer logs or device data attached.

**Historical attribution.** All 21 entries in `../device-record-recovery/originals.sha256` verified. Its precommit wide runs and later unpinned pass are not clean `51d139d5` proof; the separate exact `3ddadaa0` regate covers three other cases. Neither those records nor mixed-focus at `fb98ce55` are retests here. Independently hashing the retained final-review generated Kotlin file yielded `0c6ae40709572757948d78923887dd37848f716d760717514accf0e866b1da29`, matching the binding manifest and current review prose; no further transcription change needed.

**Independent residual ledger.** Scoped SAF queue evidence at `d4faf591` remains separate: not the official wrapper, extension/retry pair or a repeat here. Original cold strict + extension-enabled W4 scanner pair remains blocked; W4 not run. Physical-device and full Android mixed-load/multi-window qualification not established. Server S1 remains independent and unverified here. Apple acceptance at current build, Q1 scale/chaos, A1 delta/compression savings and Q2 release sign-off remain outside this proof. No release or main approval.
