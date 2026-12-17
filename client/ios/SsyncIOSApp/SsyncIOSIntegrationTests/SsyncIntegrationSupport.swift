import Foundation
import XCTest
import UIKit
import SsyncIOSCore
@testable import SsyncIOS

// Shared plumbing for the live-FFI integration tests hosted by the SsyncIOS app.
//
// Fixtures are spawned OUTSIDE the simulator by `ios/scripts/sim-test.sh`:
//   - `binding_fixture`        -> TEST_RUNNER_SSYNC_FIXTURE_URL/_TOKEN/_PASSWORD (prepopulated vault)
//   - `binding_fixture --empty` -> TEST_RUNNER_SSYNC_EMPTY_URL/_TOKEN            (empty server)
// xcodebuild forwards TEST_RUNNER_* variables to the test runner WITHOUT the prefix,
// so both spellings are checked.

enum FixtureEnv {
    static func string(_ name: String) -> String? {
        let env = ProcessInfo.processInfo.environment
        return env[name] ?? env["TEST_RUNNER_" + name]
    }
}

struct FixtureEndpoint {
    let url: String
    let token: String
    let password: String

    static func prepopulated() throws -> FixtureEndpoint {
        guard let url = FixtureEnv.string("SSYNC_FIXTURE_URL"),
              let token = FixtureEnv.string("SSYNC_FIXTURE_TOKEN"),
              let password = FixtureEnv.string("SSYNC_FIXTURE_PASSWORD")
        else {
            throw FixtureError.missingEnvironment
        }
        return FixtureEndpoint(url: url, token: token, password: password)
    }

    static func audit() throws -> FixtureEndpoint {
        guard let url = FixtureEnv.string("SSYNC_AUDIT_URL"), !url.isEmpty,
              let token = FixtureEnv.string("SSYNC_AUDIT_TOKEN"), !token.isEmpty,
              ![FixtureEnv.string("SSYNC_EMPTY_URL"), FixtureEnv.string("SSYNC_FIXTURE_URL")].contains(url) else {
            throw FixtureError.dedicatedAuditURLAndTokenRequired
        }
        return FixtureEndpoint(url: url, token: token, password: "audit-only-" + UUID().uuidString)
    }

    /// Optional companion fixture: `binding_fixture --storage`, with its handshake mapped to these variables.
    static func storageIfPresent() throws -> FixtureEndpoint? {
        guard let url = FixtureEnv.string("SSYNC_STORAGE_URL") else { return nil }
        guard let token = FixtureEnv.string("SSYNC_STORAGE_TOKEN"), let password = FixtureEnv.string("SSYNC_STORAGE_PASSWORD"),
              url != FixtureEnv.string("SSYNC_FIXTURE_URL") else { throw FixtureError.missingEnvironment }
        return FixtureEndpoint(url: url, token: token, password: password)
    }

    static func empty() throws -> FixtureEndpoint {
        guard let url = FixtureEnv.string("SSYNC_EMPTY_URL"),
              let token = FixtureEnv.string("SSYNC_EMPTY_TOKEN")
        else {
            throw FixtureError.missingEnvironment
        }
        return FixtureEndpoint(url: url, token: token, password: "binding-test-only")
    }

    /// Dedicated real server started with an ops config capping uploads (uploads_per_credential = 1,
    /// uploads_global = 1); the test holds that single permit with a stalled upload.
    static func uploadBusyIfPresent() throws -> FixtureEndpoint? {
        let url = FixtureEnv.string("SSYNC_UPLOADBUSY_URL")
        let token = FixtureEnv.string("SSYNC_UPLOADBUSY_TOKEN")
        let password = FixtureEnv.string("SSYNC_UPLOADBUSY_PASSWORD")
        if [url, token, password].allSatisfy({ $0 == nil || $0?.isEmpty == true }) { return nil }
        guard let url, !url.isEmpty, let token, !token.isEmpty, let password, !password.isEmpty else {
            throw FixtureError.missingEnvironment
        }
        return FixtureEndpoint(url: url, token: token, password: password)
    }
}

enum FixtureError: Error { case missingEnvironment, dedicatedAuditURLAndTokenRequired }

final class AppContractTests: XCTestCase {
    @MainActor func testSharedLaunchCoalescesWaitersAndRetriesAfterFailure() async throws {
        let run = try XCTUnwrap(FixtureEnv.string("SSYNC_ITEST_RUN"))
        guard UUID(uuidString: run) != nil else { return XCTFail("Invalid startup fixture") }
        let blocker = FileManager.default.temporaryDirectory.appendingPathComponent("ssync-itests-\(run)/UITestDemo/ssync-share-staging")
        do {
            _ = try await AppContainer.sharedLaunchContainer()
            XCTFail("Unexpected launch with blocked staging")
        } catch SsyncClientError.destinationInsideVault { /* Non-directory at the staging path. */ }
        try FileManager.default.removeItem(at: blocker)
        let waiters = (0..<8).map { _ in Task { @MainActor in try await AppContainer.sharedLaunchContainer() } }
        waiters[1].cancel()
        let first = try await waiters[0].value
        for waiter in waiters.dropFirst() {
            let value = try await waiter.value
            XCTAssertTrue(first === value)
        }
    }

    func testBundledEnglishAndThaiCatalogs() throws {
        var english: Set<String> = []
        let required = Set(SsyncClientError.allCases.map(\.localizationKey)).union([
            "unconfirmed", "import.splitSelection", "search.resultMissing", "Logical size: %@", "%@ received", "%lld files remaining",
            "vault.cleanupIncomplete", "vault.forgetNotRecordedLocked", "vault.forgetNotRecordedLockUnconfirmed",
            "transfer.uploadBusyExhausted", "Pause Transfers", "Wi-Fi or LAN Only Transfers",
            "export.locationUncertain", "Acknowledge Uncertain Export",
            "Destination not checked.", "Matching content is present at the destination.",
            "Different content is present at the destination.", "No file found at the destination.",
            "stats.scrub.never", "stats.scrub.corrupt %@", "vault.readOnlyBanner",
            "setup.mode", "setup.checkpoint.trust", "setup.checkpoint.trustNote",
            "maintenance.title", "maintenance.yes", "maintenance.no", "maintenance.state",
            "maintenance.state.collecting", "maintenance.state.report", "maintenance.state.reserved",
            "maintenance.state.staged", "maintenance.state.admitted", "maintenance.state.released",
            "maintenance.checkpoint.title", "maintenance.checkpoint.trust", "maintenance.checkpoint.trustNote", "maintenance.checkpoint.publish",
            "maintenance.checkpoint.unsupported", "maintenance.checkpoint.empty", "maintenance.checkpoint.notCurrent",
            "maintenance.checkpoint.unverified", "maintenance.checkpoint.diverged", "maintenance.checkpoint.tooLarge",
            "maintenance.checkpoint.published %@", "maintenance.checkpoint.superseded %@", "maintenance.checkpoint.unresolved",
            "maintenance.gc.title", "maintenance.gc.planOnly", "maintenance.gc.noV1Sweep", "maintenance.gc.preview",
            "maintenance.gc.live", "maintenance.gc.cursor", "maintenance.gc.declare", "maintenance.gc.confirm.title",
            "maintenance.gc.confirm.action", "maintenance.gc.confirm.message %@", "maintenance.gc.unsupported", "maintenance.gc.notCurrent",
            "maintenance.gc.report", "maintenance.gc.plan", "maintenance.gc.declared", "maintenance.gc.pages",
            "maintenance.gc.digest", "maintenance.gc.candidates", "maintenance.gc.candidateBytes", "maintenance.gc.truncated",
            "maintenance.gc.marked", "maintenance.gc.sweepable", "maintenance.gc.reason", "maintenance.gc.reason.legacyV1",
            "maintenance.gc.notBefore", "maintenance.gc.expiresAt", "maintenance.gc.manifestDigest", "maintenance.gc.sample", "maintenance.gc.blobID",
            "maintenance.sweep.title", "maintenance.sweep.lookOnly", "maintenance.sweep.preview", "maintenance.sweep.running",
            "maintenance.sweep.pending", "maintenance.sweep.cancelNote", "maintenance.sweep.manifest", "maintenance.sweep.request",
            "maintenance.sweep.created", "maintenance.sweep.cancel", "maintenance.sweep.sealedAt", "maintenance.sweep.entries",
            "maintenance.sweep.declaredBytes", "maintenance.sweep.empty", "maintenance.sweep.entryDetails", "maintenance.sweep.generation",
            "maintenance.sweep.confirm", "maintenance.sweep.confirm.title", "maintenance.sweep.confirm.action", "maintenance.sweep.confirm.message %@ %@",
            "maintenance.sweep.unsupported", "maintenance.sweep.absent", "maintenance.sweep.retired", "maintenance.sweep.gracePending",
            "maintenance.sweep.executed", "maintenance.sweep.done %@ %@",
            "settings.schedule.title", "settings.schedule.note", "settings.schedule.now %@ %@", "settings.schedule.status.allDay",
            "settings.schedule.status.eligible", "settings.schedule.status.waiting", "settings.schedule.status.repair",
            "settings.schedule.window %@ %@", "settings.schedule.start", "settings.schedule.end", "settings.schedule.add",
            "settings.schedule.remove", "settings.schedule.remove.label %@ %@", "settings.schedule.invalid", "settings.schedule.limit",
            "settings.schedule.execution", "settings.schedule.hint", "settings.schedule.placeholder", "settings.schedule.corrupt", "settings.schedule.clear"
        ])
        let neutral = Set(Self.neutralPins.keys)
        for lang in ["en", "th"] {
            let url = try XCTUnwrap(Bundle.main.url(forResource: "Localizable", withExtension: "strings", subdirectory: nil, localization: lang))
            XCTAssertEqual(url.deletingLastPathComponent().lastPathComponent, lang + ".lproj")
            var table = try XCTUnwrap(try PropertyListSerialization.propertyList(from: Data(contentsOf: url), format: nil) as? [String: String])
            let export = try XCTUnwrap(Bundle.main.url(forResource: "Export", withExtension: "strings", subdirectory: nil, localization: lang))
            let exportKeys = try XCTUnwrap(try PropertyListSerialization.propertyList(from: Data(contentsOf: export), format: nil) as? [String: String])
            table.merge(exportKeys) { existing, _ in existing }
            let keys = Set(table.keys)
            XCTAssertGreaterThanOrEqual(keys.count, 395)
            XCTAssertTrue(required.isSubset(of: keys), "Missing \(required.subtracting(keys))")
            XCTAssertTrue(neutral.isSubset(of: keys), "Stale neutral exemptions: \(neutral.subtracting(keys))")
            if lang == "en" { english = keys } else { XCTAssertEqual(keys, english) }
            for (key, value) in table {
                XCTAssertFalse(value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, key)
                if neutral.contains(key) {
                    XCTAssertEqual(Self.neutralViolations(key: key, value: value), [], "\(lang): \(key)")
                } else if lang == "th" {
                    XCTAssertNotNil(value.range(of: "[ก-ฮ]", options: .regularExpression), key)
                }
            }
        }
    }

    /// Adversarial mutations of every pinned exemption must be rejected; the shipped values must pass.
    func testNeutralExemptionPinsRejectMutations() {
        // The pin table is self-consistent: every pin's bytes decode, and parse to its declared format.
        for (key, pin) in Self.neutralPins {
            let value = String(decoding: pin.utf8, as: UTF8.self)
            XCTAssertEqual(Array(value.utf8), pin.utf8, key)
            XCTAssertEqual(Self.formatSignature(Array(key.utf8)), pin.format, key)
            XCTAssertEqual(Self.formatSignature(pin.utf8), pin.format, key)
            XCTAssertEqual(Self.neutralViolations(key: key, value: value), [], key)
        }
        let window = "settings.schedule.window %@ %@", placeholder = "settings.schedule.placeholder"
        let mutations: [(key: String, value: String, why: String)] = [
            (window, "GB", "unit symbol in place of the window"),
            (placeholder, "GB", "unit symbol in place of the clock hint"),
            (window, "ช่วงเวลา %1$@ ถึง %2$@ UTC", "Thai prose"),
            (placeholder, "เวลา", "Thai prose"),
            (placeholder, "HH:MM %Choose %time", "malformed printf with English prose"),
            (window, "%1$@ – %2$ UTC", "malformed printf: positional without conversion"),
            (window, "%1$@ – %2$@ UTC %", "malformed printf: dangling percent"),
            (window, "%1$@ – %2$d UTC", "malformed printf: unsupported conversion"),
            (window, "%1$@ – UTC", "dropped second argument"),
            (window, "%1$@ – %1$@ UTC", "first argument repeated, second dropped"),
            (window, "%1$lld – %2$@ UTC", "first argument %@ -> %lld"),
            (window, "%2$@ – %1$@ UTC", "arguments swapped"),
            (window, "%@ – %@ UTC", "positions removed"),
            (window, "%1$@ - %2$@ UTC", "en dash -> ASCII hyphen"),
            (window, "%1$@ \u{2014} %2$@ UTC", "en dash -> em dash"),
            (window, "%1$@ – %2$@ UTC ", "trailing space"),
            (window, "%1$@\u{00A0}– %2$@ UTC", "NBSP in place of space"),
            (placeholder, "HH：MM", "fullwidth colon"),
            (placeholder, "hh:mm", "case change"),
            (placeholder, "HH:MM %@", "extra argument"),
            ("sSync", "sSync\u{200B}", "zero-width space appended"),
            ("%lld GB", "%lld MB", "unit changed"),
            ("%lld GB", "%@ GB", "%lld -> %@"),
            ("%lld", "%lld %lld", "extra argument"),
            ("99h+", "99ชม.+", "Thai abbreviation"),
            ("settings.schedule.title", "UTC", "key without a pin"),
        ]
        for m in mutations {
            XCTAssertNotEqual(Self.neutralViolations(key: m.key, value: m.value), [], "\(m.key) accepted \(m.why): \(m.value)")
        }
        // Swift `==` is canonical equivalence; the byte pin is not. NFC é vs NFD e+U+0301 compare equal as
        // Strings, so a String-equality pin would accept a renormalized catalog value. The byte pin must not.
        let nfc = "Caf\u{E9} %1$@", nfd = "Cafe\u{301} %1$@"
        XCTAssertEqual(nfc, nfd)
        XCTAssertNotEqual(Array(nfc.utf8), Array(nfd.utf8))
        let pins = ["cafe %@": NeutralPin(utf8: Array(nfc.utf8), format: [.object])]
        XCTAssertEqual(Self.neutralViolations(key: "cafe %@", value: nfc, pins: pins), [])
        XCTAssertNotEqual(Self.neutralViolations(key: "cafe %@", value: nfd, pins: pins), [])
        // Real pins are ASCII plus U+2013 (no decomposition), so NFC/NFD leave them byte-identical; a
        // compatibility (NFKC) fold is not identity-preserving for lookalikes and must not be accepted.
        for (key, pin) in Self.neutralPins {
            let value = String(decoding: pin.utf8, as: UTF8.self)
            XCTAssertEqual(Array(value.decomposedStringWithCanonicalMapping.utf8), pin.utf8, key)
            XCTAssertEqual(Array(value.precomposedStringWithCanonicalMapping.utf8), pin.utf8, key)
        }
        let fullwidth = "ＨＨ:ＭＭ"
        XCTAssertEqual(fullwidth.precomposedStringWithCompatibilityMapping, "HH:MM")
        XCTAssertNotEqual(Self.neutralViolations(key: placeholder, value: fullwidth), [])
        // Malformed printf never yields a signature.
        for malformed in ["%", "%1$", "%1$x", "%ll", "%l", "%0$@", "%$@", "% @", "%Choose"] {
            XCTAssertNil(Self.formatSignature(Array(malformed.utf8)), malformed)
        }
        XCTAssertEqual(Self.formatSignature(Array("100%% %@".utf8)), [.object])
    }

    enum FormatArgument: Equatable { case object, int64 }
    struct NeutralPin { let utf8: [UInt8]; let format: [FormatArgument] }

    /// Locale-neutral exemptions from the Thai-letter rule, each pinned to its exact UTF-8 value and its
    /// argument signature in BOTH catalogs. Brand, shared units and numeric-only format strings use no Thai
    /// letters. `settings.schedule.window %@ %@` is a listed window ("HH:MM – HH:MM UTC"): two clocks, an en
    /// dash and the ISO zone, which the Thai catalog spells UTC everywhere; VoiceOver gets the fully Thai
    /// `settings.schedule.remove.label %@ %@`. `settings.schedule.placeholder` is the HH:MM format hint the Thai
    /// hint and invalid texts name, under a Thai field label. Any change to these values must edit this table.
    static let neutralPins: [String: NeutralPin] = [
        "%lld GB": NeutralPin(utf8: [0x25, 0x6C, 0x6C, 0x64, 0x20, 0x47, 0x42], format: [.int64]),
        "512 MB": NeutralPin(utf8: [0x35, 0x31, 0x32, 0x20, 0x4D, 0x42], format: []),
        "sSync": NeutralPin(utf8: [0x73, 0x53, 0x79, 0x6E, 0x63], format: []),
        "99h+": NeutralPin(utf8: [0x39, 0x39, 0x68, 0x2B], format: []),
        "%lld": NeutralPin(utf8: [0x25, 0x6C, 0x6C, 0x64], format: [.int64]),
        // "%1$@ – %2$@ UTC" with U+2013 EN DASH (E2 80 93).
        "settings.schedule.window %@ %@": NeutralPin(
            utf8: [0x25, 0x31, 0x24, 0x40, 0x20, 0xE2, 0x80, 0x93, 0x20, 0x25, 0x32, 0x24, 0x40, 0x20, 0x55, 0x54, 0x43],
            format: [.object, .object]),
        // "HH:MM"
        "settings.schedule.placeholder": NeutralPin(utf8: [0x48, 0x48, 0x3A, 0x4D, 0x4D], format: []),
    ]

    /// Empty when `value` is exactly the pinned UTF-8 for `key` and both the key and the value parse to the
    /// pinned argument signature. Bytes are compared, never `String ==` (which is canonical equivalence).
    static func neutralViolations(key: String, value: String, pins: [String: NeutralPin] = neutralPins) -> [String] {
        guard let pin = pins[key] else { return ["no pin"] }
        var out: [String] = []
        let bytes = Array(value.utf8)
        if bytes != pin.utf8 { out.append("bytes \(bytes.map { String(format: "%02X", $0) }) != pinned") }
        let valueFormat = formatSignature(bytes)
        if valueFormat != pin.format { out.append("value format \(String(describing: valueFormat)) != \(pin.format)") }
        let keyFormat = formatSignature(Array(key.utf8))
        if keyFormat != pin.format { out.append("key format \(String(describing: keyFormat)) != \(pin.format)") }
        return out
    }

    /// Strict scanner (no regex) for the only specifiers these catalogs use: `%@`, `%lld`, `%N$@`, `%N$lld`
    /// and `%%`. Returns arguments in position order, or nil if any `%` is malformed, positional and
    /// sequential forms are mixed, or positions are not exactly 1...n each used once.
    static func formatSignature(_ s: [UInt8]) -> [FormatArgument]? {
        var sequential: [FormatArgument] = [], positional: [Int: FormatArgument] = [:]
        var i = 0
        while i < s.count {
            guard s[i] == 0x25 else { i += 1; continue }
            i += 1
            guard i < s.count else { return nil }
            if s[i] == 0x25 { i += 1; continue }
            var position: Int?
            var j = i
            while j < s.count, (0x30...0x39).contains(s[j]) { j += 1 }
            if j > i {
                guard j < s.count, s[j] == 0x24, s[i] != 0x30, j - i <= 2 else { return nil }
                position = Int(String(decoding: s[i..<j], as: UTF8.self))
                i = j + 1
            }
            let arg: FormatArgument
            if i < s.count, s[i] == 0x40 {
                arg = .object; i += 1
            } else if i + 2 < s.count, s[i] == 0x6C, s[i + 1] == 0x6C, s[i + 2] == 0x64 {
                arg = .int64; i += 3
            } else {
                return nil
            }
            if let p = position {
                guard positional[p] == nil else { return nil }
                positional[p] = arg
            } else {
                sequential.append(arg)
            }
        }
        if positional.isEmpty { return sequential }
        guard sequential.isEmpty, Set(positional.keys) == Set(1...positional.count) else { return nil }
        return (1...positional.count).map { positional[$0]! }
    }
}

/// Deterministic `many-chunks.bin` byte stream from `crates/ssync-ffi/examples/binding_fixture.rs`.
enum FixtureBytes {
    static func manyChunksByte(_ i: Int) -> UInt8 {
        UInt8(truncatingIfNeeded: (i % 251) ^ (i >> 17))
    }

    static func manyChunksRange(offset: Int, count: Int) -> Data {
        var out = Data(capacity: count)
        for i in offset..<(offset + count) { out.append(manyChunksByte(i)) }
        return out
    }
}

enum TestSupport {
    @MainActor static func withRealContainer(_ tag: String, _ exercise: (AppContainer) async throws -> Void) async throws {
        let paths = try uniquePaths(tag)
        let suite = "io.acaz.ssync.itest." + UUID().uuidString
        defer { UserDefaults.standard.removePersistentDomain(forName: suite) }
        let preferences = AppPreferences(suiteName: suite)
        preferences.autoLockSeconds = 0
        let client = try await RealVaultClient.open(paths: paths)
        let container = AppContainer(client: client, preferences: preferences, sessionStore: nil, paths: paths)
        await container.vault.setup()
        do {
            try await exercise(container)
        } catch {
            await container.vault.resetVault()
            throw error
        }
        await container.vault.resetVault()
        XCTAssertEqual(container.vault.screen, .setup)
        try await client.verifyErase()
    }

    /// Per-test storage roots inside the app container (the audit scans the whole container).
    static func uniquePaths(_ tag: String) throws -> VaultStoragePaths {
        let tag = tag + "-" + UUID().uuidString
        var support = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        var temporary = FileManager.default.temporaryDirectory
        if let run = FixtureEnv.string("SSYNC_ITEST_RUN") {
            guard UUID(uuidString: run) != nil else { throw FixtureError.missingEnvironment }
            support.appendPathComponent("ssync-itests-" + run, isDirectory: true)
            temporary.appendPathComponent("ssync-itests-" + run, isDirectory: true)
        }
        let base = support.appendingPathComponent("sSync-itest-\(tag)", isDirectory: true)
        let tmp = temporary.appendingPathComponent("ssync-itest-\(tag)", isDirectory: true)
        return try VaultStoragePaths(
            applicationSupport: base,
            temporary: tmp
        )
    }

    static func upload(_ client: any VaultClient, parent: String, name: String, mime: String, data: Data,
                       thumb: Data? = nil, policy: ConflictPolicy = .skip, cancel: VaultCancellationToken = VaultCancellationToken()) async throws -> UploadOutcome {
        let request = UploadRequest(parentID: parent, name: name, mime: mime, size: UInt64(data.count), thumb: thumb, conflictPolicy: policy)
        return try await client.uploadStream(request: request, source: SsyncIOSCore.DataByteSource(data: data), progress: nil, cancel: cancel)
    }

    static func assertState(_ client: any VaultClient, _ expected: VaultState, file: StaticString = #filePath, line: UInt = #line) async {
        let actual = await client.state()
        XCTAssertEqual(actual, expected, file: file, line: line)
    }

    static func jpegData() throws -> Data {
        let renderer = UIGraphicsImageRenderer(size: CGSize(width: 8, height: 8))
        let image = renderer.image { context in
            UIColor.red.setFill()
            context.fill(CGRect(x: 0, y: 0, width: 8, height: 8))
        }
        return try XCTUnwrap(image.jpegData(compressionQuality: 0.6))
    }

    static func lookup(_ client: any VaultClient, path: [String]) async throws -> VaultNode {
        var node: VaultNode?
        for name in path {
            let matches = try await client.lookupExactChildren(parentId: node?.id ?? VaultNode.rootID, name: name)
            node = try XCTUnwrap(matches.first, "fixture path component missing: \(name)")
        }
        return try XCTUnwrap(node)
    }
}
