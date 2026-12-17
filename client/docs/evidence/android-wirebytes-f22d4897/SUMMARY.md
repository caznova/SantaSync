Client commit f22d4897. Private API36 AVD ssync-api36-wirebytes (emulator-5556, private ADB port 64781), fresh single-vault ssync-server peer per isolated test.
- app-debug.apk sha256: 120cc787a23e6c2984e1bc3ea682133e6bb7686d9240257fd880538939a7d218
- app-debug-androidTest.apk sha256: 446b8cd5d12d87f6de4a0839d25bacf420477e46b27240c730bcaafba28d3074
- ssync-server sha256: 7645ed1d8ab5261d71dc0e6466ffe16154a1f2f6030a8476339e00f24fe52ba4
- budgetedGridDrainsInOneOrTwoBatches: thumbs:96 batches:2(4,92) perItemGets:0 bytes:sha256:96/96 reserve:NoSpace stale:zeroed focus:switched nativeHeap:23000320 jvm:9476960
  wire: pairs=[(277, 4689), (6173, 108077)] totals=6450/112766 frames=[4, 92] jpegBytes=105278 observedBlobGets=0
- browserSwitchPrioritizesLargeThumbnailsAndDrainsSmallOnes: retained:4@rev3 demoted-dropped:6@rev5 zeroed:10 windows:4@rev3,4@rev5,6@rev5 steps:[0, 0, 4, 4, 6, 0]
  wire: pairs=[(277, 4689), (277, 854291), (143, 2344)] totals=697/861324 frames=[4, 4, 2] jpegBytes=860544 observedBlobGets=0
- Scope note: oversized thumbnail case explicitly left as a separate follow-up; W4 scanner omitted for this scoped gate.
