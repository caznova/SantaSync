import Foundation
import XCTest

enum SsyncClientError: Error { case io }
private enum FixtureError: Error { case failed }

final class LibraryFixture {
    enum Authorization { case authorized, denied, restricted, limited, notDetermined }
    var authorization: Authorization = .authorized
    var journal: Foundation.Data?
    var active: Set<String> = []
    var refuseDeletion = false
    var failTransaction = false
    var events: [String] = []

    func dispose() {
        journal = nil
        active.removeAll()
        events.removeAll()
    }
}

enum Fixture {
    @TaskLocal static var library: LibraryFixture?
    static var current: LibraryFixture { library! }
}

struct FileManager {
    static let `default` = Self()

    func url(for directory: Foundation.FileManager.SearchPathDirectory,
             in domain: Foundation.FileManager.SearchPathDomainMask, appropriateFor: URL?, create: Bool) throws -> URL {
        URL(fileURLWithPath: "/mock-photo-library", isDirectory: true)
    }

    func fileExists(atPath path: String) -> Bool {
        precondition(path == "/mock-photo-library/UITestPhotoIDs.json")
        return Fixture.current.journal != nil
    }

    func removeItem(at url: URL) throws {
        precondition(fileExists(atPath: url.path))
        Fixture.current.events.append("remove journal")
        Fixture.current.journal = nil
    }
}

func Data(contentsOf url: URL) throws -> Foundation.Data {
    precondition(FileManager.default.fileExists(atPath: url.path))
    Fixture.current.events.append("read journal")
    return Fixture.current.journal!
}

struct PHPhotoLibrary {
    enum Access { case readWrite }
    static func shared() -> Self { Self() }
    static func requestAuthorization(for access: Access) async -> LibraryFixture.Authorization {
        Fixture.current.events.append("authorize readWrite")
        return Fixture.current.authorization
    }
    func performChanges(_ changes: () -> Void) async throws {
        Fixture.current.events.append("perform changes")
        if Fixture.current.failTransaction { throw FixtureError.failed }
        changes()
    }
}

enum PHAsset {
    static func fetchAssets(withLocalIdentifiers ids: [String], options: Never?) -> Set<String> {
        Fixture.current.events.append("fetch " + ids.joined(separator: ","))
        return Fixture.current.active.intersection(ids)
    }
}

enum PHAssetChangeRequest {
    static func deleteAssets(_ assets: Set<String>) {
        Fixture.current.events.append("delete " + assets.sorted().joined(separator: ","))
        if !Fixture.current.refuseDeletion { Fixture.current.active.subtract(assets) }
    }
}

struct SelectedFile: Equatable {
    let name: String
    let bytes: Foundation.Data
}

struct PickedMediaInPlace { let selection: Result<SelectedFile, Error> }
struct PickedMediaDelivered { let selected: SelectedFile }

final class MockPickerItem {
    let inPlace: Result<PickedMediaInPlace?, Error>
    let delivered: PickedMediaDelivered?
    var calls: [String] = []

    init(inPlace: Result<PickedMediaInPlace?, Error>, delivered: PickedMediaDelivered? = nil) {
        self.inPlace = inPlace
        self.delivered = delivered
    }

    func loadTransferable(type: PickedMediaInPlace.Type) async throws -> PickedMediaInPlace? {
        calls.append("in place")
        return try inPlace.get()
    }

    func loadTransferable(type: PickedMediaDelivered.Type) async throws -> PickedMediaDelivered? {
        calls.append("delivered")
        return delivered
    }
}

final class MockBudget {
    var depths: [Int] = []
    func countEntry(depth: Int) throws { depths.append(depth) }
}

final class PhotoLogicTests: XCTestCase {
    private func withLibrary(journal: Bool = true, _ test: (LibraryFixture) async throws -> Void) async throws {
        let library = LibraryFixture()
        library.active = ["owned-photo", "unrelated"]
        library.journal = journal ? try JSONEncoder().encode(["owned-photo", "already-missing"]) : nil
        defer {
            library.dispose()
            XCTAssertNil(library.journal)
            XCTAssertTrue(library.active.isEmpty)
            XCTAssertTrue(library.events.isEmpty)
            XCTAssertNil(Fixture.library)
        }
        try await Fixture.$library.withValue(library) { try await test(library) }
    }

    func testCleanupWithoutJournalDoesNotRequestAuthorization() async throws {
        try await withLibrary(journal: false) { library in
            try await CleanupLogic.prepare(seed: false)
            XCTAssertEqual(library.events, [])
            XCTAssertEqual(library.active, ["owned-photo", "unrelated"])
        }
    }

    func testCleanupNonAuthorizedLeavesJournalAndAssetsUntouched() async throws {
        for status: LibraryFixture.Authorization in [.denied, .restricted, .limited, .notDetermined] {
            try await withLibrary { library in
                library.authorization = status
                let journal = library.journal
                do {
                    try await CleanupLogic.prepare(seed: false)
                    XCTFail("Expected authorization failure: \(status)")
                } catch SsyncClientError.io {}
                XCTAssertEqual(library.events, ["authorize readWrite"])
                XCTAssertEqual(library.journal, journal)
                XCTAssertEqual(library.active, ["owned-photo", "unrelated"])
            }
        }
    }

    func testCleanupDeletesOnlyTrackedAssetsAndClearsJournalAfterRefetch() async throws {
        try await withLibrary { library in
            try await CleanupLogic.prepare(seed: false)
            XCTAssertEqual(library.active, ["unrelated"])
            XCTAssertNil(library.journal)
            XCTAssertEqual(library.events, ["authorize readWrite", "read journal", "fetch owned-photo,already-missing",
                                            "perform changes", "delete owned-photo", "fetch owned-photo,already-missing", "remove journal"])
        }
    }

    func testCleanupAlreadyMissingSkipsDeleteAndClearsJournal() async throws {
        try await withLibrary { library in
            library.active = ["unrelated"]
            try await CleanupLogic.prepare(seed: false)
            XCTAssertNil(library.journal)
            XCTAssertEqual(library.active, ["unrelated"])
            XCTAssertEqual(library.events, ["authorize readWrite", "read journal", "fetch owned-photo,already-missing",
                                            "fetch owned-photo,already-missing", "remove journal"])
        }
    }

    func testCleanupRetainsJournalWhenRefetchStillFindsTrackedAsset() async throws {
        try await withLibrary { library in
            library.refuseDeletion = true
            let journal = library.journal
            do {
                try await CleanupLogic.prepare(seed: false)
                XCTFail("Expected refetch failure")
            } catch SsyncClientError.io {}
            XCTAssertEqual(library.events.suffix(2), ["delete owned-photo", "fetch owned-photo,already-missing"])
            XCTAssertEqual(library.journal, journal)
            XCTAssertEqual(library.active, ["owned-photo", "unrelated"])
        }
    }

    func testCleanupRetainsJournalWhenDeletionTransactionThrows() async throws {
        try await withLibrary { library in
            library.failTransaction = true
            let journal = library.journal
            do {
                try await CleanupLogic.prepare(seed: false)
                XCTFail("Expected transaction failure")
            } catch FixtureError.failed {}
            XCTAssertEqual(library.events, ["authorize readWrite", "read journal", "fetch owned-photo,already-missing", "perform changes"])
            XCTAssertEqual(library.journal, journal)
            XCTAssertEqual(library.active, ["owned-photo", "unrelated"])
        }
    }

    func testPickerPassesJPEGAndVideoInOrderUsingInPlaceThenDelivered() async throws {
        let jpeg = SelectedFile(name: "AuditPhoto.jpg", bytes: .init([0xff, 0xd8, 0xff]))
        let video = SelectedFile(name: "AuditVideo.mp4", bytes: .init([0x66, 0x74, 0x79, 0x70]))
        for unavailable: Result<PickedMediaInPlace?, Error> in [.success(nil), .failure(FixtureError.failed)] {
            let photoItem = MockPickerItem(inPlace: .success(.init(selection: .success(jpeg))))
            let videoItem = MockPickerItem(inPlace: unavailable, delivered: .init(selected: video))
            let budget = MockBudget()
            var submissions: [[SelectedFile]] = []
            try await enqueuePicked([photoItem, videoItem], budget: budget) { submissions.append($0) }
            XCTAssertEqual(submissions, [[jpeg, video]])
            XCTAssertEqual(photoItem.calls, ["in place"])
            XCTAssertEqual(videoItem.calls, ["in place", "delivered"])
            XCTAssertEqual(budget.depths, [1, 1])
        }
    }

    func testPickerDoesNotFallbackAfterCapturedCleanupErrorOrSubmitPartialBatch() async throws {
        let jpeg = SelectedFile(name: "AuditPhoto.jpg", bytes: .init([0xff]))
        let photoItem = MockPickerItem(inPlace: .success(.init(selection: .success(jpeg))))
        let videoItem = MockPickerItem(inPlace: .success(.init(selection: .failure(FixtureError.failed))))
        do {
            try await enqueuePicked([photoItem, videoItem], budget: MockBudget()) { _ in XCTFail("Unexpected enqueue") }
            XCTFail("Expected captured failure")
        } catch FixtureError.failed {}
        XCTAssertEqual(videoItem.calls, ["in place"])
    }

    func testPickerMissingBothRepresentationsDoesNotEnqueue() async throws {
        let item = MockPickerItem(inPlace: .success(nil))
        do {
            try await enqueuePicked([item], budget: MockBudget()) { _ in XCTFail("Unexpected enqueue") }
            XCTFail("Expected unreadable selection")
        } catch let error as CocoaError {
            XCTAssertEqual(error.code, .fileReadUnknown)
        }
        XCTAssertEqual(item.calls, ["in place", "delivered"])
    }
}
