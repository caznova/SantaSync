# Mixed UI/Worker Combined-Focus Device Evidence

- Test: `io.acaz.ssync.MixedLoadDeviceTest#mixedLoadRetainsPerLaneProgressAcrossBrowserFocusSwitch`
- Server commit: `3a94dfc4aa0c54e0be999bd38166c49001e89783`
- Server binary sha256: `67902f32d5a4e3015d02bfbff53893514d1bad9737ed78b66633e994d0b10203`
- App APK sha256 (unchanged across both runs; zero Rust/app edits): `91dcec7de0df794d52219013629fb6b97c3521fd721278131b029c36647ef2e4`

## Initial Run at Client `4c9e3f4e`

- Client commit: `4c9e3f4e3d414ef205da4c4d7ab75cacc86140dd`
- Test APK sha256: `b205f0b9595526c9bd3e16677116e6b89e723d6a6c67ae25ee5d792a57996db5`
- Result: **FAIL** (`Time: 16.853`, `kotlinx.coroutines.TimeoutCancellationException: Timed out waiting for 15000 ms`)
- Checkpoint reached: `focus=A->B accepted; upload=Running:0; export=Done:4194341 err=null; pinA=Partial; pinB=None; pinDownloaded=4194350`
- Isolated single failing assertion: thumbnail wait (`while (reader.thumbnail(bVisible.id) == null)`) timed out after 15,000 ms.
- Root cause: `MixedLoadDeviceTest.kt` generated `B/visible.png` with `fixtureBytes("B/visible.png", 256 * 256)` (non-PNG raw bytes) instead of a valid 256x256 PNG matching `scripts/device/fixture.py:create_combined`, so `upload_stream` auto-thumbnail decoding returned `None` (`has_thumb == false`).

## Verified Re-Run at Client `dfc146d4`

- Client commit: `dfc146d470ab256f72bc412dd2fd0cfa527ff1a1` (test-wiring fix in `MixedLoadDeviceTest.kt` only: valid 256x256 grayscale PNG matching `fixture.py:create_combined`, `assertTrue(bVisible.has_thumb)`, and event-driven `FocusedThumbnailStore.consumeFocused` + `reader.thumbnail` verification)
- Test APK sha256: `50e5bb28ba90f7faa79f97ddfc0bddb260bf68cc200c32795399e2a9708feeb4`
- Result: **PASS** (`Time: 1.918`, `OK (1 test)`)
- Checkpoint: `focus=A->B accepted; upload=Running:0; export=Done:4194341 err=null; pinA=Partial; pinB=None; pinDownloaded=4194350`
- Final per-lane progress & bytes: `upload=Done:4194341; export=Done:4194341:4194341; pinA=Full; pinB=Full; thumbFocusedBytes=3718; thumbCachedBytes=3718`

Per-lane retained progress/bytes asserted without global cross-lane ordering; actual UI+workers retained, no sleeps/weakening.
