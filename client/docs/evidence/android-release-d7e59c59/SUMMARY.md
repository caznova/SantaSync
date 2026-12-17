Base d7e59c59 + test commit 7304200c. Rust 1.99.0, NDK 28.2.13676358, API36 AVD ssync-api36 (private AVD home, adb port 15137, emulator-5598), fresh server data dir per test.
- Release Python binding_contract.py: 9 tests OK (dylib sha256 8460b26a...6d5, fixture 149c48e2...1d1914).
- budgetedGridDrainsInOneOrTwoBatches: 96 thumbs, 2 POSTs (4,92), 0 per-item GET, 96/96 sha256 match, reserve NoSpace, stale zeroed.
- browserSwitchPrioritizesLargeThumbnailsAndDrainsSmallOnes: 3 POST, 0 GET, stale dropped/zeroed.
- Not covered: wire POST byte totals and an explicit oversize case are not asserted/reported by the instrumentation.
- scripts/device-test.sh full gate not run (w4-scan.py absent).
