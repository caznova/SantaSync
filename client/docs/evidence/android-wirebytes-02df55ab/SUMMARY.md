Client commit 02df55ab. Private API36 AVD ssync-api36-wirebytes (emulator-5554, private ADB port 59596), fresh single-vault ssync-server peer per isolated test.
- app-debug.apk sha256: dcf4eeb997eda283d990872f44ee530df2cadaf5d57e53fa54bf737b50cb0e18
- app-debug-androidTest.apk sha256: 1ea62487747a03df936d816ae5327964bdfbd4f02d3abc02e8a4ac2da7a8af43
- ssync-server sha256: aad26086743033891efc97137abd63b4d0f83810c011e5d4941ca9c6f516e955
- budgetedGridDrainsInOneOrTwoBatches: thumbs:96 batches:2(4,92) perItemGets:0 bytes:sha256:96/96 reserve:NoSpace stale:zeroed focus:switched nativeHeap:23002160 jvm:9780400
  wire: pairs=[(277, 4689), (6173, 108077)] totals=6450/112766 frames=[4, 92] jpegBytes=105278 observedBlobGets=0
- browserSwitchPrioritizesLargeThumbnailsAndDrainsSmallOnes: retained:4@rev3 demoted-dropped:6@rev5 zeroed:10 windows:4@rev3,4@rev5,6@rev5 steps:[0, 0, 4, 4, 6, 0]
  wire: pairs=[(277, 4689), (277, 854291), (143, 2344)] totals=697/861324 frames=[4, 4, 2] jpegBytes=860544 observedBlobGets=0
- oversizedAndMixedThumbnailFallback: totalBatchPosts=7 totalBlobGets=3
  estimated dispatch budget (16384 B) vs hard limits (thumb 1048617 B, batch 33554432 B):
  - mixed batch req/resp=411/643925 B (exceeded soft estimate, stayed within hard caps); contractedGets=2
  - NoSpace claim.resize req/resp=210/428243 B published=0
  - oversize GET fallback batch req/resp=277/215985 B get=1048618 B (> 1048617 B) good=3 badFailed=1 badCached=0
  - batch >32 MiB hard cap req/declared=143/33554433 B err=Protocol published=0
  - next normal preview req/resp=143/2359 B sha256=2/2
- Scope note: W4 scanner omitted for this scoped gate; isolated disposable peer and AVD per run.
