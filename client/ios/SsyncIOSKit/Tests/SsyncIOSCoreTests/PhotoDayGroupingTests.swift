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
}
