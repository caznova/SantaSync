import Foundation
import SsyncIOSCore
import XCTest

final class PhotoDayGroupingTests: XCTestCase {
    func testGroupBucketsByCalendarDayNewestFirstAndTogglesDaySelection() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "Asia/Bangkok"))

        func makeDate(_ year: Int, _ month: Int, _ day: Int, _ hour: Int, _ minute: Int) -> Date {
            calendar.date(from: DateComponents(year: year, month: month, day: day, hour: hour, minute: minute))!
        }

        let entries = [
            PhotoDayEntry(id: "dec17-1", creationDate: makeDate(2026, 12, 17, 10, 0)),
            PhotoDayEntry(id: "dec18-2", creationDate: makeDate(2026, 12, 18, 19, 30), durationSeconds: 14.2, isVideo: true),
            PhotoDayEntry(id: "dec18-1", creationDate: makeDate(2026, 12, 18, 8, 15)),
            PhotoDayEntry(id: "no-date", creationDate: nil),
        ]

        let buckets = PhotoDayGrouping.group(entries, calendar: calendar)
        XCTAssertEqual(buckets.map(\.id), ["2026-12-18", "2026-12-17", "unknown"])
        XCTAssertEqual(buckets[0].items.map(\.id), ["dec18-2", "dec18-1"])
        XCTAssertEqual(buckets[1].items.map(\.id), ["dec17-1"])
        XCTAssertEqual(buckets[2].items.map(\.id), ["no-date"])

        var selected: Set<String> = ["dec18-1", "dec17-1"]
        XCTAssertEqual(buckets[0].selectionState(in: selected), .partial)
        XCTAssertEqual(buckets[0].selectedCount(in: selected), 1)
        XCTAssertEqual(buckets[1].selectionState(in: selected), .all)

        // Tapping a partially selected day selects every item in that day without losing other days.
        selected = PhotoDayGrouping.toggleDay(buckets[0], in: selected)
        XCTAssertEqual(selected, ["dec18-1", "dec18-2", "dec17-1"])
        XCTAssertEqual(buckets[0].selectionState(in: selected), .all)

        // Tapping an already full day deselects only that day while preserving Dec 17.
        selected = PhotoDayGrouping.toggleDay(buckets[0], in: selected)
        XCTAssertEqual(selected, ["dec17-1"])
        XCTAssertEqual(buckets[0].selectionState(in: selected), .none)
        XCTAssertEqual(buckets[1].selectionState(in: selected), .all)
    }

    func testDeduplicatedFilenamesDisambiguatesCollisionsCaseInsensitively() {
        let names = PhotoDayGrouping.deduplicatedFilenames([
            "IMG_0001.HEIC",
            "img_0001.heic",
            "IMG_0001.HEIC",
            "FullSizeRender.jpg",
            "   ",
        ])
        XCTAssertEqual(
            names,
            [
                "IMG_0001.HEIC",
                "img_0001 (2).heic",
                "IMG_0001 (3).HEIC",
                "FullSizeRender.jpg",
                "media-5",
            ]
        )
    }

    func testDeduplicatedFilenamesTruncatesLongUTF8StemsPreservingExtensionAndValidates() throws {
        // 90 Thai characters = 270 UTF-8 bytes (> 255), plus ".heic" (5 bytes)
        let oversizedThai = String(repeating: "ก", count: 90) + ".heic"
        // Exactly 255 UTF-8 bytes ("a" * 250 + ".heic" = 255 bytes), colliding 3 times
        let exact255 = String(repeating: "a", count: 250) + ".heic"
        // 4-byte emoji stem near boundary colliding twice
        let emojiNearCap = String(repeating: "📸", count: 62) + ".mov" // 248 + 4 = 252 bytes

        let names = PhotoDayGrouping.deduplicatedFilenames([
            oversizedThai,
            oversizedThai,
            exact255,
            exact255,
            exact255,
            emojiNearCap,
            emojiNearCap,
        ])

        XCTAssertEqual(names.count, 7)
        XCTAssertEqual(Set(names.map { $0.lowercased() }).count, 7)
        for (i, name) in names.enumerated() {
            XCTAssertNoThrow(try NameValidator.validate(name), "Invalid name at index \(i): \(name)")
            XCTAssertLessThanOrEqual(name.utf8.count, NameValidator.maxLength)
            if i < 5 {
                XCTAssertTrue(name.lowercased().hasSuffix(".heic"), "Expected .heic preserved on \(name)")
            } else {
                XCTAssertTrue(name.lowercased().hasSuffix(".mov"), "Expected .mov preserved on \(name)")
            }
        }
    }

    func testMapPhotoAssetErrorMapsOfflineICloudAndNSURLToNetwork() {
        let phOffline = NSError(domain: "PHPhotosErrorDomain", code: 3164)
        XCTAssertEqual(PhotoDayGrouping.mapPhotoAssetError(phOffline) as? SsyncClientError, .network)

        let cloudErr = NSError(domain: "CloudPhotoLibraryErrorDomain", code: -1009)
        XCTAssertEqual(PhotoDayGrouping.mapPhotoAssetError(cloudErr) as? SsyncClientError, .network)

        let urlErr = NSError(domain: NSURLErrorDomain, code: NSURLErrorNotConnectedToInternet)
        let wrapped = NSError(domain: "PHPhotosErrorDomain", code: -1, userInfo: [NSUnderlyingErrorKey: urlErr])
        XCTAssertEqual(PhotoDayGrouping.mapPhotoAssetError(wrapped) as? SsyncClientError, .network)

        let phCancelled = NSError(domain: "PHPhotosErrorDomain", code: 3072)
        XCTAssertTrue(PhotoDayGrouping.mapPhotoAssetError(phCancelled) is CancellationError)

        let outOfSpace = NSError(domain: NSPOSIXErrorDomain, code: Int(ENOSPC))
        XCTAssertEqual(PhotoDayGrouping.mapPhotoAssetError(outOfSpace) as? SsyncClientError, .noSpace)

        let genericIO = NSError(domain: "CustomDomain", code: 99)
        XCTAssertEqual(PhotoDayGrouping.mapPhotoAssetError(genericIO) as? SsyncClientError, .io)
    }
}
