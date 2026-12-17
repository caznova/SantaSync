import AppKit
import CoreServices
import CryptoKit
import Darwin
import Security
import XCTest

enum FixtureOwnership {
    struct KernelIdentity: Equatable {
        let startSeconds: Int
        let startMicroseconds: Int
        let isZombie: Bool
    }

    struct Instance: Equatable {
        let pid: pid_t
        let path: String?
        let bundleIdentifier: String?
        let isTerminated: Bool
    }

    struct Owned: Equatable {
        let pid: pid_t
        let start: KernelIdentity
        let path: String
        let bundleIdentifier: String
    }

    enum Kind {
        case queue, recovery

        /// The committed helper source. No copy of it is a file of the bundle: its text is a section
        /// of the signed executable (`embeddedHelper`), and the fixture app runs only that.
        var helperName: String { self == .queue ? "queue-fixture.py" : "recovery-fixture.py" }
        /// Names only this kind's fixture build carries.
        var wiring: [String] {
            switch self {
            case .queue: ["QueueFixtureSessionStore", "queueFixtureMountPath", "SSYNC_QUEUE_ALLOW_RUN",
                          "QueueFixtureLogin", "QueueFixtureWorkspace"]
            case .recovery: ["RecoveryFixtureSessionStore", "recoveryFixtureMountPath", "RecoveryFixtureLogin",
                             "RecoveryFixtureWorkspace"]
            }
        }
        /// The other kind's session store: a build is one fixture or the other, never both.
        var foreign: String { self == .queue ? "RecoveryFixtureSessionStore" : "QueueFixtureSessionStore" }
        var bundlePrefix: String { self == .queue ? "io.acaz.ssync.queue-ui-fixture." : "io.acaz.ssync.recovery-ui-fixture." }

        var bundleName: String {
            switch self {
            case .queue: "sSync UI Fixture.app"
            case .recovery: "sSync Recovery Fixture.app"
            }
        }
    }

    struct LaunchContract {
        let kind: Kind
        let appURL: URL
        let environment: [String: String]
        let arguments: [String]

        fileprivate init(kind: Kind, appURL: URL, environment: [String: String], arguments: [String]) {
            self.kind = kind
            self.appURL = appURL
            self.environment = environment
            self.arguments = arguments
        }
    }

    /// One fresh look at the process table. `executing` comes straight from the kernel (every PID
    /// whose executable image is the fixture's executable, nil if the scan failed); `running` is the
    /// Launch Services view, refreshed by draining the main run loop first.
    struct Observation {
        let kernel: KernelIdentity?
        let running: [Instance]
        let executing: [pid_t]?
    }

    /// A prepared Recovery fixture whose bundle signature matches the cdhash `prepare-recovery.sh`
    /// recorded in the runner's environment after proving the build omits the shipping monitor.
    struct TrustedFixture: Equatable {
        let path: String
        let bundleIdentifier: String
        let executable: URL
        let cdhash: String
    }

    struct Window: Equatable {
        let pid: pid_t
        let layer: Int
        let alpha: Double
        let bounds: CGRect
    }

    /// How input is bound to the owned fixture before it is used.
    enum PointerBinding {
        /// A window of the fixture, which must be frontmost.
        case window
        /// The status item or its popover while the fixture owns no standard window.
        case menuBar
    }

    /// What `check-queue-fixture.py` records about a built fixture once it has inspected it: the
    /// signed bundle's identity and the bytes of every file the runner binds before a spawn.
    struct QueueProof: Decodable {
        let bundleIdentifier: String
        let cdhash: String
        let sha256: [String: String]
    }

    enum Violation: Error, Equatable {
        case invalidLaunchContract
        case invalidFixtureBundle
        case untrustedProvenance
        case signatureMismatch
        case unexpectedExecutableFormat
        case shippingBinary
        case runningImageMismatch(pid_t)
        case processScanFailed
        case inputNotOwned(owner: pid_t?)
        case pointerMoved(validated: CGPoint, resolved: CGPoint)
        case pointerDispatchNotAccepted
        case keyboardDispatchNotAccepted
        /// The runner's acceptance names another prepared root or another build than the fixture
        /// about to be started; `expected` is the scope that would have been accepted.
        case pointerResidualOutOfScope(expected: ResidualScope)
        case embeddedHelperMismatch
        case alreadyRunning([pid_t])
        case ownedProcessGone(pid_t)
        case ownedProcessReplaced(pid_t)
        case ownedProcessNotListed(pid_t)
        case notUnique([pid_t])
        case notFrontmost
        case elementNotVisible
        /// The text for a schedule field is not exactly `HH:mm` in ASCII digits; nothing is typed.
        case notScheduleTime
        case reopenFailed(OSStatus)
        case unexpectedReopenReply(expected: pid_t, actual: pid_t?)
    }

    static func canonicalPath(for url: URL) -> String {
        if let canonical = try? url.resourceValues(forKeys: [.canonicalPathKey]).canonicalPath {
            return canonical
        }
        return url.resolvingSymlinksInPath().standardizedFileURL.path
    }

    static func kernelIdentity(of pid: pid_t) -> KernelIdentity? {
        guard pid > 0 else { return nil }
        var info = kinfo_proc()
        var size = MemoryLayout<kinfo_proc>.stride
        var mib: [Int32] = [CTL_KERN, KERN_PROC, KERN_PROC_PID, pid]
        guard sysctl(&mib, UInt32(mib.count), &info, &size, nil, 0) == 0,
              size == MemoryLayout<kinfo_proc>.stride, info.kp_proc.p_pid == pid else { return nil }
        let start = info.kp_proc.p_un.__p_starttime
        return KernelIdentity(startSeconds: Int(start.tv_sec), startMicroseconds: Int(start.tv_usec),
                              isZombie: Int32(info.kp_proc.p_stat) == SZOMB)
    }

    /// Names only the shipping app carries: its Keychain session store, its login-item service, its
    /// host path monitor and the host's standard defaults.
    static let shippingTokens = ["KeychainSessionStore", "SecItemCopyMatching", "SecItemAdd", "SecItemDelete", "LAContext",
                                 "SMAppService", "NWPathMonitor", "io.acaz.ssync.network-path", "standardUserDefaults"]

    static func isFixtureBinary(_ binary: Data, kind: Kind) -> Bool {
        func contains(_ token: String) -> Bool { binary.range(of: Data(token.utf8)) != nil }
        return kind.wiring.allSatisfy(contains) && !(shippingTokens + [kind.foreign]).contains(where: contains)
    }

    static func isQueueFixtureBinary(_ binary: Data) -> Bool { isFixtureBinary(binary, kind: .queue) }

    static func sha256(_ data: Data) -> String {
        SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
    }

    /// Frameworks only the shipping app links: its host path monitor, its Keychain session store and
    /// its login-item service. A credential-free fixture of either kind links none of them.
    static let queueIsolationFrameworks = ["/Network.framework/", "/Security.framework/",
                                           "/LocalAuthentication.framework/", "/ServiceManagement.framework/"]

    /// Every pre-spawn check of a prepared Queue fixture; nothing here starts a process. The bundle
    /// must still be the one its preparation inspected: the hashed files are the bundle's own and
    /// byte-identical to the recorded digests, its strict signature carries the recorded code directory
    /// hash, the record names the identifier it is launched under, the executable's Mach-O load commands
    /// name none of the shipping-only frameworks and it carries the fixture wiring.
    static let queueCDHashEnvironmentKey = "SSYNC_QUEUE_UI_CDHASH"

    @discardableResult
    static func requireIsolatedQueueBuild(root: URL, app: URL, executable: URL,
                                          bundleIdentifier: String, recordedCDHash: String?) throws -> String {
        let cdhash = try requireRecordedCDHash(recordedCDHash)
        let plist = app.appendingPathComponent("Contents/Info.plist")
        let files = [executable, plist]
        let proof = root.appendingPathComponent("queue-binary-proof.json")
        let rootPath = root.resolvingSymlinksInPath().path
        let appPath = rootPath + "/" + Kind.queue.bundleName
        func isBoundFile(_ url: URL, at path: String) -> Bool {
            var info = stat()
            return url.resolvingSymlinksInPath().path == path
               && lstat(url.path, &info) == 0 && info.st_mode & S_IFMT == S_IFREG
        }
        guard app.resolvingSymlinksInPath().path == appPath,
              isBoundFile(proof, at: rootPath + "/queue-binary-proof.json"),
              isBoundFile(executable, at: appPath + "/" + executableSubpath),
              isAbsent(app.appendingPathComponent("Contents/Resources")),
              isBoundFile(plist, at: appPath + "/Contents/Info.plist"),
              let bytes = try? Data(contentsOf: proof),
              let record = try? JSONDecoder().decode(QueueProof.self, from: bytes),
              record.bundleIdentifier == bundleIdentifier,
              record.cdhash == (try? requireRecordedCDHash(record.cdhash)),
              record.sha256.count == files.count + 1,
              let helperDigest = record.sha256[Kind.queue.helperName] else { throw Violation.invalidFixtureBundle }
        guard record.cdhash == cdhash else { throw Violation.signatureMismatch }
        try requireSigned(app, cdhash: cdhash)
        try requireNoShippingLinkage(executable, frameworks: queueIsolationFrameworks)
        guard let binary = try? Data(contentsOf: executable), isQueueFixtureBinary(binary) else {
            throw Violation.invalidFixtureBundle
        }
        for file in files {
            guard let data = try? Data(contentsOf: file), record.sha256[file.lastPathComponent] == sha256(data)
            else { throw Violation.invalidFixtureBundle }
        }
        // The helper that will run is the text inside the executable just verified, not a file.
        try requireEmbeddedHelper(in: executable, sha256: helperDigest)
        return cdhash
    }

    static func launchContract(kind: Kind, rootPath: String, gate: URL) throws -> LaunchContract {
        guard rootPath.hasPrefix("/"), !rootPath.utf8.contains(0), gate.isFileURL,
              !gate.path.utf8.contains(0) else { throw Violation.invalidLaunchContract }
        let root = URL(fileURLWithPath: rootPath, isDirectory: true).standardizedFileURL
        let temp = canonicalPath(for: FileManager.default.temporaryDirectory)
        let gateParent = canonicalPath(for: gate.deletingLastPathComponent())
        let gatePrefix = kind == .queue ? "ssync-queue-allow-run-" : "ssync-recovery-advance-header-"
        guard root.path != "/", gateParent == temp, gate.lastPathComponent.hasPrefix(gatePrefix),
              UUID(uuidString: String(gate.lastPathComponent.dropFirst(gatePrefix.count))) != nil,
              isAbsent(gate) else {
            throw Violation.invalidLaunchContract
        }
        if kind == .queue, !isPrivateOwnedDirectory(root) { throw Violation.invalidLaunchContract }
        let appURL = URL(fileURLWithPath: canonicalPath(for: root), isDirectory: true)
            .appendingPathComponent(kind.bundleName, isDirectory: true)
        let environment: [String: String]
        switch kind {
        case .queue:
            environment = ["SSYNC_QUEUE_ALLOW_RUN": gate.path]
        case .recovery:
            environment = ["SSYNC_RECOVERY_ADVANCE_HEADER": gate.path]
        }
        return LaunchContract(kind: kind, appURL: appURL, environment: environment,
                              arguments: kind == .queue ? [] : ["-rememberWithTouchID", "NO", "-autoMount", "NO", "-idleTimeout", "0"])
    }

    static func isPrivateOwnedDirectory(_ url: URL) -> Bool {
        var info = stat()
        return lstat(url.path, &info) == 0 && info.st_mode & S_IFMT == S_IFDIR
            && info.st_uid == geteuid() && info.st_mode & 0o077 == 0
    }

    static func isAbsent(_ url: URL) -> Bool {
        var info = stat()
        return lstat(url.path, &info) == -1 && errno == ENOENT
    }

    private static func related(_ running: [Instance], path: String, bundleIdentifier: String) -> [Instance] {
        running.filter { !$0.isTerminated && ($0.path == path || $0.bundleIdentifier == bundleIdentifier) }
    }

    static func requireNotRunning(path: String, bundleIdentifier: String, running: [Instance], executing: [pid_t]?) throws {
        guard let executing else { throw Violation.processScanFailed }
        let others = Set(related(running, path: path, bundleIdentifier: bundleIdentifier).map(\.pid) + executing)
        guard others.isEmpty else { throw Violation.alreadyRunning(others.sorted()) }
    }

    static func requireLiveUnique(_ owned: Owned, _ observation: Observation) throws {
        guard let kernel = observation.kernel, !kernel.isZombie else { throw Violation.ownedProcessGone(owned.pid) }
        guard kernel == owned.start else { throw Violation.ownedProcessReplaced(owned.pid) }
        guard let executing = observation.executing else { throw Violation.processScanFailed }
        guard executing == [owned.pid] else { throw Violation.notUnique(Set(executing + [owned.pid]).sorted()) }
        let matches = related(observation.running, path: owned.path, bundleIdentifier: owned.bundleIdentifier)
        if !matches.isEmpty && !matches.contains(where: { $0.pid == owned.pid }) {
            throw Violation.notUnique(matches.map(\.pid))
        }
        guard matches.contains(where: { $0.pid == owned.pid }),
              !observation.running.contains(where: { $0.pid == owned.pid && $0.isTerminated }) else {
            throw Violation.ownedProcessNotListed(owned.pid)
        }
        guard matches.count == 1, matches[0].path == owned.path,
              matches[0].bundleIdentifier == owned.bundleIdentifier else {
            throw Violation.notUnique(matches.map(\.pid))
        }
    }

    static func guardedReopen(_ owned: Owned, observe: () -> Observation, send: (pid_t) throws -> Void) throws {
        try requireLiveUnique(owned, observe())
        try send(owned.pid)
        try requireLiveUnique(owned, observe())
    }

    static func requireReopenReply(from actual: pid_t?, expected: pid_t) throws {
        guard actual == expected else { throw Violation.unexpectedReopenReply(expected: expected, actual: actual) }
    }

    // MARK: Provenance of the Recovery fixture binary

    static let cdhashEnvironmentKey = "SSYNC_RECOVERY_UI_CDHASH"
    static let executableSubpath = "Contents/MacOS/SsyncMacApp"
    static let helperDigestEnvironmentKey = "SSYNC_RECOVERY_UI_HELPER_SHA256"
    static let helperSection = (segment: "__TEXT", section: "__ssync_helper")
    static let fixtureIdentifierPrefix = "io.acaz.ssync.recovery-ui-fixture."

    static func requireRecordedCDHash(_ value: String?) throws -> String {
        guard let value, isCDHash(value) else { throw Violation.untrustedProvenance }
        return value
    }

    /// Exactly forty lowercase hexadecimal digits, the text form of a code directory hash.
    static func isCDHash(_ value: String) -> Bool {
        value.utf8.count == 40 && value.utf8.allSatisfy { (UInt8(ascii: "0")...UInt8(ascii: "9")).contains($0)
            || (UInt8(ascii: "a")...UInt8(ascii: "f")).contains($0) }
    }

    static func cdhashRequirement(_ cdhash: String) throws -> SecRequirement {
        let text = "cdhash H\"\(try requireRecordedCDHash(cdhash))\"" as CFString
        var requirement: SecRequirement?
        guard SecRequirementCreateWithString(text, [], &requirement) == errSecSuccess, let requirement else {
            throw Violation.untrustedProvenance
        }
        return requirement
    }

    /// Static check of the bundle on disk: valid, strictly sealed (executable with its helper, Info.plist) and
    /// exactly the recorded code directory. Ad-hoc validation is local; no revocation lookup is requested.
    static func requireSigned(_ url: URL, cdhash: String) throws {
        let requirement = try cdhashRequirement(cdhash)
        let flags = SecCSFlags(rawValue: kSecCSStrictValidate | kSecCSCheckAllArchitectures | kSecCSCheckNestedCode)
        var code: SecStaticCode?
        guard SecStaticCodeCreateWithPath(url as CFURL, [], &code) == errSecSuccess, let code,
              SecStaticCodeCheckValidity(code, flags, requirement) == errSecSuccess else {
            throw Violation.signatureMismatch
        }
    }

    /// Dynamic check of a (suspended) process: the kernel's code directory for its image must be valid
    /// and exactly the recorded one, so a file swapped after the static check cannot run.
    static func requireRunningImage(pid: pid_t, cdhash: String) throws {
        let requirement = try cdhashRequirement(cdhash)
        var code: SecCode?
        guard pid > 0,
              SecCodeCopyGuestWithAttributes(nil, [kSecGuestAttributePid: pid] as CFDictionary, [], &code) == errSecSuccess,
              let code, SecCodeCheckValidity(code, [], requirement) == errSecSuccess else {
            throw Violation.runningImageMismatch(pid)
        }
    }

    /// Reads a strict-signed bundle's CDHash for comparison in headless tests.
    static func signedBundleCDHash(_ appURL: URL) throws -> String {
        var code: SecStaticCode?
        guard SecStaticCodeCreateWithPath(appURL as CFURL, [], &code) == errSecSuccess, let code,
              SecStaticCodeCheckValidity(code, .init(rawValue: UInt32(kSecCSStrictValidate)), nil) == errSecSuccess else {
            throw Violation.signatureMismatch
        }
        var info: CFDictionary?
        guard SecCodeCopySigningInformation(code, [], &info) == errSecSuccess,
              let unique = (info as? [String: Any])?[kSecCodeInfoUnique as String] as? Data else {
            throw Violation.signatureMismatch
        }
        return try requireRecordedCDHash(unique.map { String(format: "%02x", $0) }.joined())
    }

    /// The load commands of a thin 64-bit little-endian Mach-O, as (command, offset, size) over its
    /// bytes. Anything else (fat, 32-bit, malformed) is refused, so a slice that was not inspected
    /// can never be the one that runs.
    private static func loadCommands(of executable: URL) throws -> (bytes: [UInt8], commands: [(UInt32, Int, Int)]) {
        guard let data = try? Data(contentsOf: executable, options: .alwaysMapped) else {
            throw Violation.unexpectedExecutableFormat
        }
        let bytes = [UInt8](data)
        let header = 32
        guard bytes.count >= header, try word(bytes, 0) == 0xFEED_FACF, try word(bytes, 12) == 2 else {
            throw Violation.unexpectedExecutableFormat
        }
        let count = Int(try word(bytes, 16)), end = header + Int(try word(bytes, 20))
        guard end <= bytes.count, count <= (end - header) / 8 else { throw Violation.unexpectedExecutableFormat }
        var offset = header, commands: [(UInt32, Int, Int)] = []
        for _ in 0..<count {
            guard offset + 8 <= end else { throw Violation.unexpectedExecutableFormat }
            let command = try word(bytes, offset), size = Int(try word(bytes, offset + 4))
            guard size >= 8, size.isMultiple(of: 8), offset + size <= end else {
                throw Violation.unexpectedExecutableFormat
            }
            commands.append((command, offset, size))
            offset += size
        }
        guard offset == end else { throw Violation.unexpectedExecutableFormat }
        return (bytes, commands)
    }

    private static func word(_ bytes: [UInt8], _ offset: Int) throws -> UInt32 {
        guard offset >= 0, offset <= bytes.count - 4 else { throw Violation.unexpectedExecutableFormat }
        return bytes[offset..<offset + 4].reversed().reduce(0) { $0 << 8 | UInt32($1) }
    }

    /// Dynamic libraries a thin 64-bit little-endian Mach-O loads.
    static func linkedLibraries(of executable: URL) throws -> [String] {
        let (bytes, commands) = try loadCommands(of: executable)
        let dylibCommands: Set<UInt32> = [0xC, 0x8000_0018, 0x8000_001F, 0x20, 0x8000_0023]
        var names: [String] = []
        for (command, offset, size) in commands where dylibCommands.contains(command) {
            guard size >= 24 else { throw Violation.unexpectedExecutableFormat }
            let name = Int(try word(bytes, offset + 8))
            guard name >= 24, name < size else { throw Violation.unexpectedExecutableFormat }
            let field = bytes[(offset + name)..<(offset + size)]
            guard let nul = field.firstIndex(of: 0), nul > field.startIndex,
                  let library = String(bytes: field[..<nul], encoding: .utf8) else {
                throw Violation.unexpectedExecutableFormat
            }
            names.append(library)
        }
        return names
    }

    /// The helper source the fixture preparation linked into `executable` (`__TEXT,__ssync_helper`):
    /// the bytes of exactly one such section, inside the file. The fixture app reads the same section
    /// of its own running image and executes nothing else, and the signature's code directory covers
    /// it, so the helper verified here is the helper that runs. Nil if the executable has none.
    static func embeddedHelper(in executable: URL) throws -> Data? {
        let (bytes, commands) = try loadCommands(of: executable)
        func name(_ offset: Int) -> String {
            String(decoding: bytes[offset..<offset + 16].prefix { $0 != 0 }, as: UTF8.self)
        }
        var found: [Data] = []
        for (command, offset, size) in commands where command == 0x19 {
            guard size >= 72 else { throw Violation.unexpectedExecutableFormat }
            let sections = Int(try word(bytes, offset + 64))
            guard sections <= (size - 72) / 80 else { throw Violation.unexpectedExecutableFormat }
            for index in 0..<sections {
                let section = offset + 72 + index * 80
                guard name(section) == helperSection.section else { continue }
                let length = Int(try word(bytes, section + 40)), start = Int(try word(bytes, section + 48))
                guard name(section + 16) == helperSection.segment, name(offset + 8) == helperSection.segment,
                      try word(bytes, section + 44) == 0, length > 0, start > 0, start <= bytes.count - length else {
                    throw Violation.unexpectedExecutableFormat
                }
                found.append(Data(bytes[start..<start + length]))
            }
        }
        guard found.count <= 1 else { throw Violation.unexpectedExecutableFormat }
        return found.first
    }

    /// The executable embeds a helper and it is, byte for byte, the one whose digest was recorded.
    static func requireEmbeddedHelper(in executable: URL, sha256 recorded: String?) throws {
        guard let recorded, recorded.utf8.count == 64, let helper = try embeddedHelper(in: executable),
              sha256(helper) == recorded else { throw Violation.embeddedHelperMismatch }
    }

    /// A shipping app build links Network.framework for its host path monitor; the prepared fixture
    /// must not (see `prepare-recovery.sh` and `check-recovery-fixture.py`). `frameworks` adds dylibs,
    /// by install-name fragment, that must be absent just the same.
    static func requireNoShippingLinkage(_ executable: URL,
                                         frameworks: [String] = ["/Network.framework/"]) throws {
        let linked = try linkedLibraries(of: executable)
        guard !linked.contains(where: { name in frameworks.contains { name.contains($0) } }) else {
            throw Violation.shippingBinary
        }
    }

    /// Every pre-spawn check of a Recovery fixture bundle. Nothing here starts a process.
    static func trustedRecoveryFixture(appURL: URL, recordedCDHash: String?,
                                       recordedHelperDigest: String?) throws -> TrustedFixture {
        let cdhash = try requireRecordedCDHash(recordedCDHash)
        let root = appURL.deletingLastPathComponent()
        let path = canonicalPath(for: appURL)
        let executable = appURL.appendingPathComponent(executableSubpath)
        let fm = FileManager.default
        guard isAbsent(root.appendingPathComponent("state")),
              path == canonicalPath(for: root) + "/" + Kind.recovery.bundleName,
              canonicalPath(for: executable) == path + "/" + executableSubpath,
              isAbsent(appURL.appendingPathComponent("Contents/Resources")),
              fm.isExecutableFile(atPath: executable.path) else {
            throw Violation.invalidFixtureBundle
        }
        try requireNoShippingLinkage(executable, frameworks: queueIsolationFrameworks)
        try requireSigned(appURL, cdhash: cdhash)
        guard let plist = try? Data(contentsOf: appURL.appendingPathComponent("Contents/Info.plist")),
              let info = try? PropertyListSerialization.propertyList(from: plist, format: nil) as? [String: Any],
              info["CFBundleExecutable"] as? String == "SsyncMacApp",
              let id = info["CFBundleIdentifier"] as? String, id.hasPrefix(fixtureIdentifierPrefix),
              UUID(uuidString: String(id.dropFirst(fixtureIdentifierPrefix.count))) != nil else {
            throw Violation.invalidFixtureBundle
        }
        // A signed bundle with the recorded hash is still not the fixture unless its executable is
        // the credential-free Recovery build and embeds the recorded helper, the only one it can run.
        guard let binary = try? Data(contentsOf: executable), isFixtureBinary(binary, kind: .recovery) else {
            throw Violation.invalidFixtureBundle
        }
        try requireEmbeddedHelper(in: executable, sha256: recordedHelperDigest)
        return TrustedFixture(path: path, bundleIdentifier: id, executable: executable, cdhash: cdhash)
    }

    // MARK: Fresh observation

    /// Services pending main-thread work (how Launch Services delivers `runningApplications` updates)
    /// so a workspace read reflects every change already delivered to this process.
    @MainActor
    static func drainMainRunLoop() {
        var turns = 0
        while turns < 256, RunLoop.main.run(mode: .default, before: .distantPast) { turns += 1 }
    }

    /// PIDs whose executable image is `path`, read from the kernel now; nil if the scan failed.
    static func pids(executing path: String) -> [pid_t]? {
        let estimate = proc_listallpids(nil, 0)
        guard estimate > 0 else { return nil }
        var pids = [pid_t](repeating: 0, count: Int(estimate) + 256)
        let count = pids.withUnsafeMutableBytes { proc_listallpids($0.baseAddress, Int32($0.count)) }
        guard count > 0, Int(count) < pids.count else { return nil }
        var buffer = [CChar](repeating: 0, count: 4 * Int(MAXPATHLEN))
        return pids.prefix(Int(count)).filter { pid in
            pid > 0 && proc_pidpath(pid, &buffer, UInt32(buffer.count)) > 0 && String(cString: buffer) == path
        }.sorted()
    }

    // MARK: Input binding

    /// On-screen windows, front to back, straight from the window server; nil if any is unreadable.
    /// Owner PID, layer, alpha and bounds need no Screen Recording permission.
    static func onScreenWindows() -> [Window]? {
        guard let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as? [[String: Any]] else {
            return nil
        }
        var windows: [Window] = []
        for entry in list {
            guard let pid = (entry[kCGWindowOwnerPID as String] as? NSNumber)?.int32Value,
                  let layer = (entry[kCGWindowLayer as String] as? NSNumber)?.intValue,
                  let alpha = (entry[kCGWindowAlpha as String] as? NSNumber)?.doubleValue,
                  let bounds = entry[kCGWindowBounds as String] as? NSDictionary,
                  let rect = CGRect(dictionaryRepresentation: bounds) else { return nil }
            windows.append(Window(pid: pid, layer: layer, alpha: alpha, bounds: rect))
        }
        return windows
    }

    /// The process whose window is topmost at `point` (global, top-left origin), i.e. receives a click.
    static func pointerOwner(at point: CGPoint, windows: [Window]) -> pid_t? {
        windows.first { $0.layer >= 0 && $0.alpha > 0 && $0.bounds.contains(point) }?.pid
    }

    /// The process owning the frontmost normal window, i.e. the one keyboard input reaches.
    static func keyboardOwner(windows: [Window]) -> pid_t? {
        windows.first { $0.layer == 0 && $0.alpha > 0 && !$0.bounds.isEmpty }?.pid
    }

    static func requireInputOwner(_ owner: pid_t?, owned: Owned) throws {
        guard owner == owned.pid else { throw Violation.inputNotOwned(owner: owner) }
    }

    /// Waits, for at most `timeout`, until the owned fixture is frontmost. A window the fixture opens
    /// makes it the active application only some time later, so the frontmost rule is first asked
    /// here, never before. Nothing is activated or sent: each turn re-proves ownership (`owned`), reads
    /// `frontmost` and pauses. The wait ends in `notFrontmost` once the time is up.
    static func awaitFrontmost(timeout: TimeInterval, now: () -> TimeInterval, owned: () throws -> Void,
                               frontmost: () -> Bool, pause: () -> Void) throws {
        let deadline = now() + timeout
        while true {
            try owned()
            if frontmost() { return }
            guard now() < deadline else { throw Violation.notFrontmost }
            pause()
        }
    }

    /// The one prepared fixture an acceptance names: the canonical root it was prepared in and the
    /// CDHash its bundle was verified to carry and its process was launched under.
    struct ResidualScope: Equatable {
        let root: String
        let cdhash: String

        /// The runner value that accepts synthesized input for exactly this fixture.
        var acceptance: String { "\(pointerResidualAccepted):\(cdhash):\(root)" }
    }

    /// Set in the runner's environment by the operator of an isolated GUI session, never by a
    /// preparation script: `acceptance` for the one fixture whose input is being accepted. See
    /// `dispatchPointer`, which a keystroke goes through the same way (`dispatchKeyboard`).
    static let pointerResidualKey = "SSYNC_UI_POINTER_RESIDUAL"
    static let pointerResidualAccepted = "accepted-for-this-verified-gui-session"

    /// The only way a click or scroll is sent. `validated` is the screen point already proven to lie
    /// in a window of the owned PID. Immediately before `send`, the binding (`bound`) is proven again,
    /// the target must still `resolve` to exactly `validated`, and the window server must still show
    /// that point topmost in the owned PID's window; any difference refuses, and nothing is sent.
    /// Right after `send`, `after` proves the owned process is still the live, unique fixture before
    /// any further input. (The point itself is not asked about again: a click may rightly close or
    /// move what it hit.)
    ///
    /// XCTest synthesizes pointer events at a screen position and re-resolves the target itself when
    /// it sends; it offers no way to address an event to a process, and posting one to a PID directly
    /// needs an Accessibility grant these tests must not request. The interval between the last check
    /// here and XCTest's own event therefore cannot be closed from this runner. That is why no pointer
    /// event is sent at all unless `accepted`: the default is refusal (`pointerDispatchNotAccepted`).
    static func dispatchPointer(at validated: CGPoint, owned: Owned, accepted: Bool, bound: () throws -> Void,
                                resolve: () -> CGPoint, windows: () -> [Window]?, send: () -> Void,
                                after: () throws -> Void) throws {
        guard accepted else { throw Violation.pointerDispatchNotAccepted }
        try bound()
        let resolved = resolve()
        guard resolved == validated else { throw Violation.pointerMoved(validated: validated, resolved: resolved) }
        guard let windows = windows() else { throw Violation.processScanFailed }
        try requireInputOwner(pointerOwner(at: validated, windows: windows), owned: owned)
        send()
        try after()
    }

    /// The scope the runner's environment accepts input for, or nil when there is no acceptance. A
    /// value is an acceptance only as `pointerResidualAccepted`, a colon, the forty lowercase hex
    /// digits of a CDHash, a colon and an absolute root path: the bare word on its own, which would
    /// carry from one prepared root to the next in the same shell, is none, and so is every other
    /// spelling.
    static func pointerResidualScope(_ environment: [String: String]) -> ResidualScope? {
        guard let value = environment[pointerResidualKey] else { return nil }
        let parts = value.split(separator: ":", maxSplits: 2, omittingEmptySubsequences: false).map(String.init)
        guard parts.count == 3, parts[0] == pointerResidualAccepted, isCDHash(parts[1]),
              parts[2].hasPrefix("/"), !parts[2].hasSuffix("/") else { return nil }
        return ResidualScope(root: parts[2], cdhash: parts[1])
    }

    /// Whether the runner's acceptance is for exactly `scope`: this prepared root and the CDHash of
    /// the image that was verified and launched. An acceptance for any other root or build, and no
    /// acceptance, refuses a pointer event and a keystroke alike.
    static func pointerResidualIsAccepted(_ environment: [String: String], for scope: ResidualScope) -> Bool {
        pointerResidualScope(environment) == scope
    }

    /// The gate before anything is verified, read or started: the runner's environment must carry an
    /// acceptance at all. The default, none, refuses here (`pointerDispatchNotAccepted`).
    static func requirePointerResidualScope(_ environment: [String: String]) throws -> ResidualScope {
        guard let scope = pointerResidualScope(environment) else { throw Violation.pointerDispatchNotAccepted }
        return scope
    }

    /// The gate before the spawn: the acceptance must name exactly the fixture about to be started,
    /// by the canonical root it was prepared in and the CDHash its bundle was just verified to carry.
    /// An acceptance issued for any other prepared root or build, a copy of this bundle elsewhere or
    /// another build in this root, is refused like none at all.
    static func requireResidualScope(_ acceptance: ResidualScope, for scope: ResidualScope) throws {
        guard acceptance == scope else { throw Violation.pointerResidualOutOfScope(expected: scope) }
    }

    /// The digits of a schedule field's `HH:mm` value, one keystroke each, in the order they are
    /// typed: the two minute digits, then the two hour digits. Each element is exactly one ASCII
    /// digit, so each is sent by its own `dispatchKeyboard` and ownership is proven again before and
    /// after every digit, not once around several. Anything but exactly `HH:mm` is refused.
    static func scheduleDigits(_ text: String) throws -> (minutes: [String], hours: [String]) {
        let scalars = Array(text.unicodeScalars)
        let isDigit = { (scalar: Unicode.Scalar) in scalar.isASCII && ("0"..."9").contains(scalar) }
        guard scalars.count == 5, scalars[2] == ":",
              [0, 1, 3, 4].allSatisfy({ isDigit(scalars[$0]) }) else { throw Violation.notScheduleTime }
        let digit = { (index: Int) in String(scalars[index]) }
        return ([digit(3), digit(4)], [digit(0), digit(1)])
    }

    /// The only way a keystroke is sent, under the same acceptance as a pointer event. XCTest
    /// synthesizes keyboard input for whichever process the host has given keyboard focus and offers
    /// no way to address it to a process, so the same residual applies and the default is refusal
    /// (`keyboardDispatchNotAccepted`). Immediately before `send`, `bound` proves the owned process is
    /// still the live, unique, frontmost fixture, `target` proves the element typed into is still
    /// there to be typed into, and the window server must still show the owned PID owning the
    /// frontmost normal window; any difference refuses, and nothing is sent. Right after `send`,
    /// `after` proves the owned process is still the live, unique fixture before any further input.
    static func dispatchKeyboard(owned: Owned, accepted: Bool, bound: () throws -> Void, target: () throws -> Void,
                                 windows: () -> [Window]?, send: () -> Void, after: () throws -> Void) throws {
        guard accepted else { throw Violation.keyboardDispatchNotAccepted }
        try bound()
        try target()
        guard let windows = windows() else { throw Violation.processScanFailed }
        try requireInputOwner(keyboardOwner(windows: windows), owned: owned)
        send()
        try after()
    }

    /// Whether the status item or its popover may take a click from a process with `policy`. An
    /// accessory app (`LSUIElement`) owns no standard window: macOS need not make it the frontmost
    /// application and the runner cannot compel that, so it is never asked. Every other policy keeps
    /// the frontmost rule. Either way the click point is bound separately, to the owned PID's window
    /// the window server shows topmost there (`requireInputOwner`).
    static func allowMenuBarClick(policy: NSApplication.ActivationPolicy,
                                   frontmost: @autoclosure () -> Bool) -> Bool {
        // `.prohibited`, and any policy but the two named, is refused without asking.
        switch policy {
        case .accessory: true
        case .regular: frontmost()
        default: false
        }
    }

    static func reopenEvent(for pid: pid_t) -> NSAppleEventDescriptor {
        NSAppleEventDescriptor(eventClass: AEEventClass(kCoreEventClass), eventID: AEEventID(kAEReopenApplication),
                               targetDescriptor: NSAppleEventDescriptor(processIdentifier: pid),
                               returnID: AEReturnID(kAutoGenerateReturnID), transactionID: AETransactionID(kAnyTransactionID))
    }
}

@MainActor
final class FixtureChild {
    private(set) var pid: pid_t?

    /// Spawns `executable` with exactly `arguments` and `environment`. With `verify`, the child starts
    /// suspended and is resumed only if `verify` accepts its PID; otherwise it is killed and reaped
    /// before it executes a single instruction of its own.
    init(executable: URL, arguments: [String], environment: [String: String],
         verify: ((pid_t) throws -> Void)? = nil) throws {
        func withVector<T>(_ strings: [String], _ body: (inout [UnsafeMutablePointer<CChar>?]) throws -> T) throws -> T {
            var vector = strings.map { strdup($0) }
            defer { vector.forEach { free($0) } }
            guard vector.allSatisfy({ $0 != nil }) else { throw POSIXError(.ENOMEM) }
            vector.append(nil)
            return try body(&vector)
        }

        var attributes: posix_spawnattr_t?
        guard posix_spawnattr_init(&attributes) == 0 else { throw POSIXError(.ENOMEM) }
        defer { posix_spawnattr_destroy(&attributes) }
        if verify != nil {
            let flags = posix_spawnattr_setflags(&attributes, Int16(POSIX_SPAWN_START_SUSPENDED))
            guard flags == 0 else { throw NSError(domain: NSPOSIXErrorDomain, code: Int(flags)) }
        }
        var child: pid_t = 0
        let result = try withVector([executable.path] + arguments) { argv in
            try withVector(environment.map { "\($0.key)=\($0.value)" }) { env in
                posix_spawn(&child, executable.path, nil, &attributes, &argv, &env)
            }
        }
        guard result == 0 else { throw NSError(domain: NSPOSIXErrorDomain, code: Int(result)) }
        pid = child
        guard let verify else { return }
        do {
            try verify(child)
        } catch {
            kill(child, SIGKILL)
            var reaped: pid_t
            repeat { reaped = waitpid(child, nil, 0) } while reaped == -1 && errno == EINTR
            pid = nil
            throw error
        }
        guard kill(child, SIGCONT) == 0 else { throw NSError(domain: NSPOSIXErrorDomain, code: Int(errno)) }
    }

    func isLive() -> Bool {
        guard let pid else { return false }
        var info = siginfo_t()
        var result: Int32
        repeat { result = waitid(P_PID, id_t(pid), &info, WEXITED | WNOHANG | WNOWAIT) }
        while result == -1 && errno == EINTR
        return result == 0 && info.si_pid == 0
    }

    func stop(grace: TimeInterval = 5) throws {
        for signal in [SIGTERM, SIGKILL] {
            guard let pid else { return }
            if isLive(), kill(pid, signal) != 0, errno != ESRCH {
                throw NSError(domain: NSPOSIXErrorDomain, code: Int(errno))
            }
            let deadline = ProcessInfo.processInfo.systemUptime + grace
            repeat {
                let result = waitpid(pid, nil, WNOHANG)
                if result == pid || (result == -1 && errno == ECHILD) {
                    self.pid = nil
                    return
                }
                if result == -1 && errno != EINTR {
                    throw NSError(domain: NSPOSIXErrorDomain, code: Int(errno))
                }
                Thread.sleep(forTimeInterval: 0.05)
            } while ProcessInfo.processInfo.systemUptime < deadline
        }
        throw POSIXError(.ETIMEDOUT)
    }
}

/// A pointer target proven owned at `point`; see `FixtureOwnership.dispatchPointer`.
@MainActor
private struct OwnedPointer {
    let target: XCUICoordinate
    let point: CGPoint
    let app: XCUIApplication
    let fixture: OwnedFixture
    let binding: FixtureOwnership.PointerBinding
}

@MainActor
final class OwnedFixture {
    private let child: FixtureChild
    let owned: FixtureOwnership.Owned
    /// The one fixture an acceptance must name for input to be sent to this process: the canonical
    /// root it was prepared in and the CDHash its bundle was verified to carry before the spawn.
    let scope: FixtureOwnership.ResidualScope

    fileprivate init(child: FixtureChild, owned: FixtureOwnership.Owned, scope: FixtureOwnership.ResidualScope) {
        self.child = child
        self.owned = owned
        self.scope = scope
    }

    /// The XCTest proxy for the fixture, addressed by its per-preparation bundle identifier. Every
    /// input through it is preceded by a fresh check that the owned PID is the only such process.
    var application: XCUIApplication { XCUIApplication(bundleIdentifier: owned.bundleIdentifier) }

    /// Launch Services' list after draining the main run loop, so delivered updates are applied.
    static func runningApplications() -> [NSRunningApplication] {
        FixtureOwnership.drainMainRunLoop()
        return NSWorkspace.shared.runningApplications
    }

    static func instance(_ app: NSRunningApplication) -> FixtureOwnership.Instance {
        FixtureOwnership.Instance(pid: app.processIdentifier,
                                  path: app.bundleURL.map(FixtureOwnership.canonicalPath(for:)),
                                  bundleIdentifier: app.bundleIdentifier, isTerminated: app.isTerminated)
    }

    func observe() -> FixtureOwnership.Observation {
        let running = Self.runningApplications().map(Self.instance)
        let executing = FixtureOwnership.pids(executing: owned.path + "/" + FixtureOwnership.executableSubpath)
        return FixtureOwnership.Observation(kernel: child.isLive() ? FixtureOwnership.kernelIdentity(of: owned.pid) : nil,
                                            running: running, executing: executing)
    }

    func requireLiveUnique() throws {
        try FixtureOwnership.requireLiveUnique(owned, observe())
    }

    private func isFrontmost(_ app: XCUIApplication) -> Bool {
        child.isLive() && app.state == .runningForeground
            && NSWorkspace.shared.frontmostApplication?.processIdentifier == owned.pid
    }

    func requireFrontmost(_ app: XCUIApplication) throws {
        try requireLiveUnique()
        guard isFrontmost(app) else { throw FixtureOwnership.Violation.notFrontmost }
    }

    /// Menu-bar binding, for the status item and its popover while the fixture owns no standard
    /// window: the owned PID is live and unique and is either an accessory process or frontmost. The
    /// click point is bound by `requirePointer(binding: .menuBar)` like any other.
    func requireMenuBar(_ app: XCUIApplication) throws {
        try requireLiveUnique()
        guard child.isLive(), let running = NSRunningApplication(processIdentifier: owned.pid),
              FixtureOwnership.allowMenuBarClick(policy: running.activationPolicy, frontmost: isFrontmost(app)) else {
            throw FixtureOwnership.Violation.notFrontmost
        }
    }

    /// Before the first look at a window under `binding`: for a standard window, a bounded wait for
    /// the fixture's own asynchronous activation (`awaitFrontmost`), then the rule itself.
    func awaitBound(_ app: XCUIApplication, by binding: FixtureOwnership.PointerBinding, timeout: TimeInterval) throws {
        if binding == .window {
            try FixtureOwnership.awaitFrontmost(
                timeout: timeout, now: { ProcessInfo.processInfo.systemUptime }, owned: { try self.requireLiveUnique() },
                frontmost: { self.isFrontmost(app) }, pause: { RunLoop.main.run(until: Date().addingTimeInterval(0.05)) })
        }
        try requireBound(app, by: binding)
    }

    /// The precondition of every input under `binding`: a fresh check of the owned process, then the
    /// frontmost rule (`.window`) or the menu-bar rule (`.menuBar`).
    func requireBound(_ app: XCUIApplication, by binding: FixtureOwnership.PointerBinding) throws {
        switch binding {
        case .window: try requireFrontmost(app)
        case .menuBar: try requireMenuBar(app)
        }
    }

    /// A click or scroll at `point` must land in a window of the owned PID, per the window server now.
    func requirePointer(at point: CGPoint, app: XCUIApplication, binding: FixtureOwnership.PointerBinding) throws {
        try requireBound(app, by: binding)
        guard let windows = FixtureOwnership.onScreenWindows() else { throw FixtureOwnership.Violation.processScanFailed }
        try FixtureOwnership.requireInputOwner(FixtureOwnership.pointerOwner(at: point, windows: windows), owned: owned)
    }

    func reopen() throws {
        try FixtureOwnership.guardedReopen(owned, observe: observe) { pid in
            let event = FixtureOwnership.reopenEvent(for: pid)
            let sendOptions: NSAppleEventDescriptor.SendOptions = [
                .waitForReply, .neverInteract, .init(rawValue: UInt(kAEDoNotPromptForUserConsent)),
            ]
            let reply = try event.sendEvent(options: sendOptions, timeout: 10)
            if let status = reply.paramDescriptor(forKeyword: AEKeyword(keyErrorNumber))?.int32Value, status != 0 {
                throw FixtureOwnership.Violation.reopenFailed(status)
            }
            let sender = reply.attributeDescriptor(forKeyword: AEKeyword(keySenderPIDAttr))
            try FixtureOwnership.requireReopenReply(from: sender?.int32Value, expected: pid)
        }
    }
}

extension XCTestCase {
    /// Starts the prepared fixture only if its bundle is the exact signed build its preparation
    /// produced, helper included: the helper is a section of the executable, so the image the kernel
    /// reports for the resumed process contains the very helper text that process will run. The Recovery path binds `prepare-recovery.sh`'s recorded CDHash; the Queue path binds
    /// the proof manifest and the strict-signed bundle's own code directory hash. Either way the
    /// child is spawned suspended and resumed only once the kernel reports that same signed image
    /// for the running process; a mismatch kills and reaps it before it executes.
    @MainActor
    func launchOwnedFixture(_ contract: FixtureOwnership.LaunchContract) throws -> OwnedFixture {
        // Every GUI test sends pointer and keyboard input, both refused by default (`dispatchPointer`,
        // `dispatchKeyboard`): without an acceptance in the runner's environment nothing is verified,
        // read or started at all.
        let acceptance = try FixtureOwnership.requirePointerResidualScope(ProcessInfo.processInfo.environment)
        let appURL = contract.appURL
        let root = appURL.deletingLastPathComponent()
        let path = FixtureOwnership.canonicalPath(for: appURL)
        let executable = appURL.appendingPathComponent(FixtureOwnership.executableSubpath)
        let prefix = contract.kind.bundlePrefix
        let fm = FileManager.default
        let id: String
        let spawnExecutable: URL
        let cdhash: String
        switch contract.kind {
        case .recovery:
            let trusted = try FixtureOwnership.trustedRecoveryFixture(
                appURL: appURL,
                recordedCDHash: ProcessInfo.processInfo.environment[FixtureOwnership.cdhashEnvironmentKey],
                recordedHelperDigest: ProcessInfo.processInfo.environment[FixtureOwnership.helperDigestEnvironmentKey])
            id = trusted.bundleIdentifier
            spawnExecutable = trusted.executable
            cdhash = trusted.cdhash
        case .queue:
            guard FixtureOwnership.isAbsent(root.appendingPathComponent("state")),
                  path == FixtureOwnership.canonicalPath(for: root) + "/" + contract.kind.bundleName,
                  let bundle = Bundle(url: appURL), let bundleID = bundle.bundleIdentifier, bundleID.hasPrefix(prefix),
                  UUID(uuidString: String(bundleID.dropFirst(prefix.count))) != nil,
                  bundle.executableURL.map(FixtureOwnership.canonicalPath(for:)) == path + "/" + FixtureOwnership.executableSubpath,
                  FixtureOwnership.canonicalPath(for: executable) == path + "/" + FixtureOwnership.executableSubpath,
                  fm.isExecutableFile(atPath: executable.path),
                  root.path == FixtureOwnership.canonicalPath(for: root),
                  FixtureOwnership.isPrivateOwnedDirectory(root),
                  FixtureOwnership.isAbsent(root.appendingPathComponent("requests.ndjson")) else {
                throw FixtureOwnership.Violation.invalidFixtureBundle
            }
            id = bundleID
            spawnExecutable = executable
            cdhash = try FixtureOwnership.requireIsolatedQueueBuild(
                root: root, app: appURL, executable: executable, bundleIdentifier: id,
                recordedCDHash: ProcessInfo.processInfo.environment[FixtureOwnership.queueCDHashEnvironmentKey])
        }
        // The acceptance must name exactly this fixture: the root it was prepared in and the CDHash
        // its bundle was just verified to carry. One issued for any other prepared root or build is
        // refused here, before anything is spawned.
        let scope = FixtureOwnership.ResidualScope(root: FixtureOwnership.canonicalPath(for: root), cdhash: cdhash)
        try FixtureOwnership.requireResidualScope(acceptance, for: scope)
        try FixtureOwnership.requireNotRunning(
            path: path, bundleIdentifier: id, running: OwnedFixture.runningApplications().map(OwnedFixture.instance),
            executing: FixtureOwnership.pids(executing: path + "/" + FixtureOwnership.executableSubpath))
        let child = try FixtureChild(executable: spawnExecutable, arguments: contract.arguments,
                                     environment: contract.environment) { pid in
            try FixtureOwnership.requireRunningImage(pid: pid, cdhash: cdhash)
        }
        addTeardownBlock { @MainActor in try child.stop() }
        let pid = try XCTUnwrap(child.pid)
        guard child.isLive(), let start = FixtureOwnership.kernelIdentity(of: pid), !start.isZombie else {
            throw FixtureOwnership.Violation.ownedProcessGone(pid)
        }
        let fixture = OwnedFixture(child: child, owned: .init(pid: pid, start: start, path: path, bundleIdentifier: id),
                                   scope: scope)
        let deadline = ProcessInfo.processInfo.systemUptime + 10
        while true {
            do {
                try fixture.requireLiveUnique()
                return fixture
            } catch FixtureOwnership.Violation.ownedProcessNotListed where ProcessInfo.processInfo.systemUptime < deadline {
                RunLoop.main.run(until: Date().addingTimeInterval(0.05))
            }
        }
    }
    /// Records the status item's state for diagnosis only. It is never clicked here.
    @MainActor
    func recordStatusItemDiagnosis(_ app: XCUIApplication, fixture: OwnedFixture) throws {
        try fixture.requireLiveUnique()
        let status = app.statusItems["sSync"].firstMatch
        let exists = status.waitForExistence(timeout: 8)
        try fixture.requireLiveUnique()
        let detail = exists
            ? "status items=\(app.statusItems.count) frame=\(status.frame) hittable=\(status.isHittable)"
            : "status item absent"
        let attachment = XCTAttachment(string: "Not clicked (visible-window path): \(detail)")
        attachment.name = "status-item-diagnosis"
        attachment.lifetime = .keepAlways
        add(attachment)
        print("VISIBLE-WINDOW STATUS-ITEM DIAGNOSIS (not clicked): \(detail)")
    }

    /// Reopens the owned fixture and returns its Vault Browser window.
    @MainActor
    func reopenFixtureBrowser(_ app: XCUIApplication, fixture: OwnedFixture) throws -> XCUIElement {
        try fixture.reopen()
        guard app.wait(for: .runningForeground, timeout: 10) else { throw FixtureOwnership.Violation.notFrontmost }
        try fixture.requireFrontmost(app)
        let browser = app.windows["vault-browser"].firstMatch
        try requireVisible(browser, in: app, fixture: fixture, timeout: 10)
        return browser
    }
}

extension XCTestCase {
    @MainActor
    func replaceScheduleTime(_ field: XCUIElement, with text: String, in app: XCUIApplication, fixture: OwnedFixture) throws {
        let hhmm = NSPredicate(format: "SELF MATCHES %@", "[0-9]{2}:[0-9]{2}")
        // Each digit is its own keystroke and its own `dispatchKey`: ownership is proven again
        // between every two digits, never once around a multi-character `typeText`.
        let digits = try FixtureOwnership.scheduleDigits(text)
        try clickVisible(field, in: app, fixture: fixture)
        let before = field.value as? String ?? ""
        XCTAssertTrue(hhmm.evaluate(with: before), "unexpected field text: \(before)")
        func key(_ key: XCUIKeyboardKey, modifiers: XCUIElement.KeyModifierFlags = []) throws {
            try dispatchKey(field, in: app, fixture: fixture) { $0.typeKey(key, modifierFlags: modifiers) }
        }
        try key(.rightArrow, modifiers: .command)
        try key(.delete)
        try key(.delete)
        for digit in digits.minutes {
            try dispatchKey(field, in: app, fixture: fixture) { $0.typeText(digit) }
        }
        try key(.leftArrow, modifiers: .command)
        try key(.forwardDelete)
        try key(.forwardDelete)
        for digit in digits.hours {
            try dispatchKey(field, in: app, fixture: fixture) { $0.typeText(digit) }
        }
        XCTAssertEqual(field.value as? String, text, field.debugDescription)
    }

    /// Sends one keystroke to `element`, through `FixtureOwnership.dispatchKeyboard` and no other way.
    @MainActor
    private func dispatchKey(_ element: XCUIElement, in app: XCUIApplication, fixture: OwnedFixture,
                             _ send: (XCUIElement) -> Void) throws {
        let accepted = FixtureOwnership.pointerResidualIsAccepted(ProcessInfo.processInfo.environment, for: fixture.scope)
        try FixtureOwnership.dispatchKeyboard(
            owned: fixture.owned, accepted: accepted,
            bound: { try fixture.requireFrontmost(app) },
            target: {
                guard element.exists, element.isHittable, element.isEnabled else { throw FixtureOwnership.Violation.elementNotVisible }
            },
            windows: FixtureOwnership.onScreenWindows,
            send: { send(element) }, after: { try fixture.requireLiveUnique() })
    }

    /// Clicks the centre of `element` only once it is hittable in the frontmost fixture and the window
    /// server shows that point inside a window of the owned PID.
    @MainActor
    func clickVisible(_ element: XCUIElement, in app: XCUIApplication, fixture: OwnedFixture,
                      timeout: TimeInterval = 5) throws {
        let target = try ownedPointer(on: element, in: app, fixture: fixture, timeout: timeout, binding: .window)
        try dispatch(target) { $0.click() }
    }

    /// Clicks the centre of `element` in the fixture's status item or menu bar popover, only once it
    /// is hittable there under the menu-bar binding (see `OwnedFixture.requireMenuBar`) and the window
    /// server shows that point inside a window of the owned PID. That is the only input the frontmost
    /// rule does not cover; a standard window is still reached through `clickVisible`.
    @MainActor
    func clickMenuBarItem(_ element: XCUIElement, in app: XCUIApplication, fixture: OwnedFixture,
                          timeout: TimeInterval = 5) throws {
        let target = try ownedPointer(on: element, in: app, fixture: fixture, timeout: timeout, binding: .menuBar)
        try dispatch(target) { $0.click() }
    }

    /// Scrolls at the centre of `element` under the same ownership binding as `clickVisible`.
    @MainActor
    func scrollVisible(_ element: XCUIElement, deltaY: CGFloat, in app: XCUIApplication, fixture: OwnedFixture,
                       timeout: TimeInterval = 1) throws {
        let target = try ownedPointer(on: element, in: app, fixture: fixture, timeout: timeout, binding: .window)
        try dispatch(target) { $0.scroll(byDeltaX: 0, deltaY: deltaY) }
    }

    /// The one computed pointer target: the element's centre, the screen point it resolved to when
    /// that point was proven to lie in the owned PID's window, and the binding it was proven under.
    @MainActor
    private func ownedPointer(on element: XCUIElement, in app: XCUIApplication, fixture: OwnedFixture,
                              timeout: TimeInterval, binding: FixtureOwnership.PointerBinding) throws -> OwnedPointer {
        try requireVisible(element, in: app, fixture: fixture, timeout: timeout, binding: binding)
        let target = element.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5))
        let point = target.screenPoint
        try fixture.requirePointer(at: point, app: app, binding: binding)
        return OwnedPointer(target: target, point: point, app: app, fixture: fixture, binding: binding)
    }

    /// Sends one pointer event to `pointer`, through `FixtureOwnership.dispatchPointer` and no other way.
    @MainActor
    private func dispatch(_ pointer: OwnedPointer, _ send: (XCUICoordinate) -> Void) throws {
        let accepted = FixtureOwnership.pointerResidualIsAccepted(ProcessInfo.processInfo.environment, for: pointer.fixture.scope)
        try FixtureOwnership.dispatchPointer(
            at: pointer.point, owned: pointer.fixture.owned, accepted: accepted,
            bound: { try pointer.fixture.requireBound(pointer.app, by: pointer.binding) },
            resolve: { pointer.target.screenPoint }, windows: FixtureOwnership.onScreenWindows,
            send: { send(pointer.target) }, after: { try pointer.fixture.requireLiveUnique() })
    }

    /// `element` exists and is hittable, with the owned fixture re-checked under `binding` before the
    /// wait, after it and once more immediately before the caller uses the element. A standard window
    /// is first given up to `timeout` for the fixture to become frontmost (`awaitBound`).
    @MainActor
    func requireVisible(_ element: XCUIElement, in app: XCUIApplication, fixture: OwnedFixture,
                       timeout: TimeInterval, binding: FixtureOwnership.PointerBinding = .window) throws {
        try fixture.awaitBound(app, by: binding, timeout: timeout)
        guard element.waitForExistence(timeout: timeout),
              element.wait(for: \.isHittable, toEqual: true, timeout: timeout) else {
            throw FixtureOwnership.Violation.elementNotVisible
        }
        try fixture.requireBound(app, by: binding)
        guard element.exists, element.isHittable, !element.frame.isEmpty else {
            throw FixtureOwnership.Violation.elementNotVisible
        }
        try fixture.requireBound(app, by: binding)
    }
}

/// Headless checks of the ownership guard. They launch, open and click no application; the only
/// process they start or stop is their own `/bin/sleep` child.
final class VisibleWindowReopenGuardTests: XCTestCase {
    private typealias Guard = FixtureOwnership
    private let path = "/fixture-root/sSync UI Fixture.app"
    private let id = "io.acaz.ssync.queue-ui-fixture"
    private let start = FixtureOwnership.KernelIdentity(startSeconds: 100, startMicroseconds: 7, isZombie: false)
    private var owned: FixtureOwnership.Owned { .init(pid: 41, start: start, path: path, bundleIdentifier: id) }

    private func instance(_ pid: pid_t, path: String? = nil, id: String? = nil,
                          terminated: Bool = false) -> FixtureOwnership.Instance {
        .init(pid: pid, path: path, bundleIdentifier: id, isTerminated: terminated)
    }
    private var fixture: FixtureOwnership.Instance { instance(41, path: path, id: id) }
    private var bystander: FixtureOwnership.Instance { instance(7, path: "/Applications/Other.app", id: "com.example.other") }

    private func violation(_ body: () throws -> Void) -> FixtureOwnership.Violation? {
        do { try body(); return nil } catch { return error as? FixtureOwnership.Violation }
    }

    func testLiveUniqueOwnedFixturePassesTheGuard() throws {
        try Guard.requireLiveUnique(owned, .init(kernel: start, running: [bystander, fixture], executing: [41]))
    }

    func testGuardRefusesDeadReplacedUnlistedOrAmbiguousFixture() {
        func refusal(kernel: FixtureOwnership.KernelIdentity?, _ running: [FixtureOwnership.Instance]) -> FixtureOwnership.Violation? {
            violation { try Guard.requireLiveUnique(owned, .init(kernel: kernel, running: running, executing: [41])) }
        }
        XCTAssertEqual(refusal(kernel: nil, [fixture]), .ownedProcessGone(41))
        XCTAssertEqual(refusal(kernel: .init(startSeconds: 100, startMicroseconds: 7, isZombie: true), [fixture]),
                       .ownedProcessGone(41))
        XCTAssertEqual(refusal(kernel: .init(startSeconds: 101, startMicroseconds: 7, isZombie: false), [fixture]),
                       .ownedProcessReplaced(41))
        XCTAssertEqual(refusal(kernel: start, [bystander]), .ownedProcessNotListed(41))
        XCTAssertEqual(refusal(kernel: start, [instance(41, path: path, id: id, terminated: true)]),
                       .ownedProcessNotListed(41))
        XCTAssertEqual(refusal(kernel: start, [fixture, instance(42, path: path, id: id)]), .notUnique([41, 42]))
        XCTAssertEqual(refusal(kernel: start, [fixture, instance(43, path: "/elsewhere/Copy.app", id: id)]),
                       .notUnique([41, 43]))
        XCTAssertEqual(refusal(kernel: start, [instance(41, path: "/elsewhere/Copy.app", id: id)]), .notUnique([41]))
        XCTAssertEqual(refusal(kernel: start, [instance(41, path: path, id: "com.example.other")]), .notUnique([41]))
    }

    func testReopenIsNeverRequestedWhenTheGuardRefuses() {
        var sends = 0
        let refused = violation {
            try Guard.guardedReopen(owned, observe: { .init(kernel: nil, running: [self.fixture], executing: [41]) },
                                    send: { _ in sends += 1 })
        }
        XCTAssertEqual(refused, .ownedProcessGone(41))
        XCTAssertEqual(sends, 0)
    }

    func testReopenTargetsOwnedPIDAndChecksAgainAfterReply() {
        func run(after: Guard.Observation, sendError: Guard.Violation? = nil) -> Guard.Violation? {
            var observations = 0
            let result = violation {
                try Guard.guardedReopen(owned, observe: {
                    observations += 1
                    return observations == 1 ? .init(kernel: start, running: [fixture], executing: [41]) : after
                }, send: { pid in
                    XCTAssertEqual(pid, owned.pid)
                    if let sendError { throw sendError }
                })
            }
            XCTAssertEqual(observations, sendError == nil ? 2 : 1)
            return result
        }
        XCTAssertNil(run(after: .init(kernel: start, running: [fixture], executing: [41])))
        XCTAssertEqual(run(after: .init(kernel: nil, running: [fixture], executing: [41])), .ownedProcessGone(41))
        XCTAssertEqual(run(after: .init(kernel: start, running: [fixture, instance(99, path: path, id: id)], executing: [41])),
                       .notUnique([41, 99]))
        XCTAssertEqual(run(after: .init(kernel: start, running: [fixture], executing: [41]), sendError: .reopenFailed(-1712)),
                       .reopenFailed(-1712))
    }

    func testUnknownOrForeignReplyCannotAuthorizeProgress() throws {
        try Guard.requireReopenReply(from: 41, expected: 41)
        XCTAssertEqual(violation { try Guard.requireReopenReply(from: nil, expected: 41) },
                       .unexpectedReopenReply(expected: 41, actual: nil))
        XCTAssertEqual(violation { try Guard.requireReopenReply(from: 99, expected: 41) },
                       .unexpectedReopenReply(expected: 41, actual: 99))
    }

    func testReopenEventUsesProcessAddressNotBundleOrURL() {
        let event = Guard.reopenEvent(for: 41)
        XCTAssertEqual(event.eventClass, AEEventClass(kCoreEventClass))
        XCTAssertEqual(event.eventID, AEEventID(kAEReopenApplication))
        XCTAssertEqual(event.attributeDescriptor(forKeyword: AEKeyword(keyAddressAttr)),
                       NSAppleEventDescriptor(processIdentifier: 41))
    }

    func testLaunchContractConstructsCompleteFixtureInputsAndRejectsBadPaths() throws {
        let temp = FileManager.default.temporaryDirectory
        let allow = temp.appendingPathComponent("ssync-queue-allow-run-\(UUID().uuidString)")
        let header = temp.appendingPathComponent("ssync-recovery-advance-header-\(UUID().uuidString)")
        let root = temp.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false,
                                                attributes: [.posixPermissions: 0o700])
        addTeardownBlock { try FileManager.default.removeItem(at: root) }
        let queue = try Guard.launchContract(kind: .queue, rootPath: root.path, gate: allow)
        let recovery = try Guard.launchContract(kind: .recovery, rootPath: "/fixture-root", gate: header)
        XCTAssertEqual(queue.appURL.path, Guard.canonicalPath(for: root) + "/sSync UI Fixture.app")
        XCTAssertEqual(queue.environment, ["SSYNC_QUEUE_ALLOW_RUN": allow.path])
        XCTAssertEqual(recovery.environment, ["SSYNC_RECOVERY_ADVANCE_HEADER": header.path])
        XCTAssertEqual(recovery.arguments, ["-rememberWithTouchID", "NO", "-autoMount", "NO", "-idleTimeout", "0"])
        XCTAssertTrue(queue.arguments.isEmpty)
        for root in ["", "relative", "/", "/embedded\0nul"] {
            XCTAssertEqual(violation { _ = try Guard.launchContract(kind: .queue, rootPath: root, gate: allow) },
                           .invalidLaunchContract)
        }
        for bad in [allow, temp.appendingPathComponent("ssync-recovery-advance-header-"),
                    URL(fileURLWithPath: "/fixture-root/\(header.lastPathComponent)")] {
            XCTAssertEqual(violation { _ = try Guard.launchContract(kind: .recovery, rootPath: "/fixture-root", gate: bad) },
                           .invalidLaunchContract)
        }
    }

    func testLaunchContractRefusesDanglingGateSymlink() throws {
        let gate = FileManager.default.temporaryDirectory
            .appendingPathComponent("ssync-recovery-advance-header-\(UUID().uuidString)")
        try FileManager.default.createSymbolicLink(at: gate, withDestinationURL: gate.appendingPathExtension("missing"))
        addTeardownBlock { try FileManager.default.removeItem(at: gate) }
        XCTAssertEqual(violation { _ = try Guard.launchContract(kind: .recovery, rootPath: "/fixture-root", gate: gate) },
                       .invalidLaunchContract)
    }

    func testQueueBinaryRequiresFixtureWiringAndRejectsShippingSymbols() {
        let fixture = "QueueFixtureSessionStore queueFixtureMountPath SSYNC_QUEUE_ALLOW_RUN "
            + "QueueFixtureLogin QueueFixtureWorkspace"
        XCTAssertTrue(Guard.isQueueFixtureBinary(Data(fixture.utf8)))
        XCTAssertFalse(Guard.isQueueFixtureBinary(Data("KeychainSessionStore".utf8)))
        for forbidden in ["KeychainSessionStore", "SecItemCopyMatching", "NWPathMonitor", "RecoveryFixtureSessionStore",
                          "SMAppService", "SecItemAdd", "SecItemDelete", "LAContext", "io.acaz.ssync.network-path",
                          "standardUserDefaults"] {
            XCTAssertFalse(Guard.isQueueFixtureBinary(Data((fixture + forbidden).utf8)), forbidden)
        }
        // Every token of the fixture wiring is required on its own.
        for token in fixture.split(separator: " ") {
            let missing = fixture.replacingOccurrences(of: String(token), with: "")
            XCTAssertFalse(Guard.isQueueFixtureBinary(Data(missing.utf8)), String(token))
        }
        // The Recovery fixture is held to the same rule with its own wiring; neither passes as the other.
        let recovery = "RecoveryFixtureSessionStore recoveryFixtureMountPath RecoveryFixtureLogin RecoveryFixtureWorkspace"
        XCTAssertTrue(Guard.isFixtureBinary(Data(recovery.utf8), kind: .recovery))
        XCTAssertFalse(Guard.isFixtureBinary(Data(recovery.utf8), kind: .queue))
        XCTAssertFalse(Guard.isFixtureBinary(Data(fixture.utf8), kind: .recovery))
        XCTAssertFalse(Guard.isFixtureBinary(Data((recovery + " " + fixture).utf8), kind: .recovery))
        for forbidden in Guard.shippingTokens + ["QueueFixtureSessionStore"] {
            XCTAssertFalse(Guard.isFixtureBinary(Data((recovery + forbidden).utf8), kind: .recovery), forbidden)
        }
        for token in recovery.split(separator: " ") {
            let missing = recovery.replacingOccurrences(of: String(token), with: "")
            XCTAssertFalse(Guard.isFixtureBinary(Data(missing.utf8), kind: .recovery), String(token))
        }
    }

    // MARK: Pointer dispatch and activation

    private let validated = CGPoint(x: 110, y: 12)
    private func window(_ pid: pid_t, _ bounds: CGRect = CGRect(x: 100, y: 0, width: 20, height: 24)) -> FixtureOwnership.Window {
        .init(pid: pid, layer: 25, alpha: 1, bounds: bounds)
    }

    /// One dispatch at `validated` with the given state of the world; returns the refusal, the number
    /// of events sent and the order of what was consulted.
    private func attempt(accepted: Bool = true, bound: FixtureOwnership.Violation? = nil, resolved: CGPoint? = nil,
                          windows: [FixtureOwnership.Window]?, after: FixtureOwnership.Violation? = nil)
        -> (refusal: FixtureOwnership.Violation?, sent: Int, order: [String]) {
        var sent = 0, order: [String] = []
        let refusal = violation {
            try Guard.dispatchPointer(
                at: validated, owned: owned, accepted: accepted,
                bound: { order.append("bound"); if let bound { throw bound } },
                resolve: { order.append("resolve"); return resolved ?? self.validated },
                windows: { order.append("windows"); return windows },
                send: { order.append("send"); sent += 1 },
                after: { order.append("after"); if let after { throw after } })
        }
        return (refusal, sent, order)
    }

    func testPointerIsSentOnlyAtTheValidatedPointInTheOwnedWindow() {
        let sent = attempt(windows: [window(owned.pid)])
        XCTAssertNil(sent.refusal)
        XCTAssertEqual(sent.sent, 1)
        XCTAssertEqual(sent.order, ["bound", "resolve", "windows", "send", "after"],
                       "every check is made again, in this order, immediately before the event")
    }

    func testPointerIsNeverSentWithoutTheOperatorsAcceptance() {
        // The default: the residual interval before XCTest's own event is not accepted, nothing is sent
        // and nothing is even consulted.
        let refused = attempt(accepted: false, windows: [window(owned.pid)])
        XCTAssertEqual(refused.refusal, .pointerDispatchNotAccepted)
        XCTAssertEqual(refused.sent, 0)
        XCTAssertEqual(refused.order, [])
        // The acceptance is a scoped value (`InputResidualGuardTests`): absent or bare, there is none.
        let scope = Guard.ResidualScope(root: "/prepared/ssync-queue-ui.XXXXXXXX", cdhash: String(repeating: "a", count: 40))
        XCTAssertFalse(Guard.pointerResidualIsAccepted([:], for: scope))
        for value in ["", "1", "YES", "true", Guard.pointerResidualAccepted, scope.acceptance + " "] {
            XCTAssertFalse(Guard.pointerResidualIsAccepted([Guard.pointerResidualKey: value], for: scope), value)
        }
        XCTAssertTrue(Guard.pointerResidualIsAccepted([Guard.pointerResidualKey: scope.acceptance], for: scope))
    }

    func testPointerIsNotSentOnceTheTargetResolvesAnywhereButTheValidatedPoint() {
        // The frame moved between validation and dispatch. The owned window even covers the new point:
        // it is still not the point that was validated, so nothing is sent.
        let wide = window(owned.pid, CGRect(x: 0, y: 0, width: 1000, height: 800))
        for moved in [CGPoint(x: 110, y: 13), CGPoint(x: 111, y: 12), CGPoint(x: 110.5, y: 12), CGPoint(x: 400, y: 300)] {
            let refused = attempt(resolved: moved, windows: [wide])
            XCTAssertEqual(refused.refusal, .pointerMoved(validated: validated, resolved: moved))
            XCTAssertEqual(refused.sent, 0)
            XCTAssertFalse(refused.order.contains("send"))
        }
    }

    func testPointerIsNotSentIntoAnotherProcessOrWithoutAFreshWindowList() {
        // Another process's window came to the front at the validated point after it was validated.
        let covered = attempt(windows: [window(bystander.pid), window(owned.pid)])
        XCTAssertEqual(covered.refusal, .inputNotOwned(owner: bystander.pid))
        // The owned window left the point, or the window server gave no list.
        let gone = attempt(windows: [window(owned.pid, CGRect(x: 500, y: 0, width: 20, height: 24))])
        XCTAssertEqual(gone.refusal, .inputNotOwned(owner: nil))
        let unreadable = attempt(windows: nil)
        XCTAssertEqual(unreadable.refusal, .processScanFailed)
        // The owned process is gone, replaced, ambiguous or no longer frontmost.
        for lost: FixtureOwnership.Violation in [.ownedProcessGone(41), .ownedProcessReplaced(41), .notUnique([41, 42]), .notFrontmost] {
            let refused = attempt(bound: lost, windows: [window(owned.pid)])
            XCTAssertEqual(refused.refusal, lost)
            XCTAssertEqual(refused.order, ["bound"])
            XCTAssertEqual(refused.sent, 0)
        }
        for refused in [covered, gone, unreadable] { XCTAssertEqual(refused.sent, 0) }
    }

    func testOwnershipIsProvenAgainRightAfterThePointerEvent() {
        let lost = attempt(windows: [window(owned.pid)], after: .ownedProcessGone(41))
        XCTAssertEqual(lost.refusal, .ownedProcessGone(41))
        XCTAssertEqual(lost.sent, 1)
        XCTAssertEqual(lost.order.last, "after")
    }

    /// `awaitFrontmost` against a clock that advances only when it pauses.
    private func activation(frontmostAfter turns: Int?, timeout: TimeInterval = 1, lostAt: Int? = nil)
        -> (refusal: FixtureOwnership.Violation?, pauses: Int, ownershipChecks: Int) {
        var clock: TimeInterval = 0, pauses = 0, checks = 0
        let refusal = violation {
            try Guard.awaitFrontmost(timeout: timeout, now: { clock },
                                     owned: { checks += 1; if checks == lostAt { throw Guard.Violation.ownedProcessGone(41) } },
                                     frontmost: { turns.map { pauses >= $0 } ?? false },
                                     pause: { pauses += 1; clock += 0.25 })
        }
        return (refusal, pauses, checks)
    }

    func testFrontmostRuleWaitsForTheFixturesOwnActivation() {
        // Already frontmost: no wait. Becoming frontmost later, within the time allowed: accepted then.
        XCTAssertEqual(activation(frontmostAfter: 0).pauses, 0)
        let later = activation(frontmostAfter: 3)
        XCTAssertNil(later.refusal)
        XCTAssertEqual(later.pauses, 3)
        XCTAssertEqual(later.ownershipChecks, 4, "ownership is proven before every look, never assumed while waiting")
    }

    func testActivationWaitIsBoundedAndFailsClosed() {
        let never = activation(frontmostAfter: nil)
        XCTAssertEqual(never.refusal, .notFrontmost)
        XCTAssertEqual(never.pauses, 4, "one second at a quarter of a second per pause")
        XCTAssertEqual(activation(frontmostAfter: 9).refusal, .notFrontmost, "too late is refused")
        XCTAssertEqual(activation(frontmostAfter: nil, timeout: 0).pauses, 0)
        // Losing the owned process while waiting ends the wait at once with that refusal.
        let lost = activation(frontmostAfter: 3, lostAt: 2)
        XCTAssertEqual(lost.refusal, .ownedProcessGone(41))
        XCTAssertEqual(lost.pauses, 1)
    }

    // MARK: Embedded helper

    /// A thin Mach-O with one segment holding one section per (segment, section, payload) given.
    private func machO(sections: [(segment: String, section: String, payload: [UInt8])], segment: String = "__TEXT",
                       sizeHigh: UInt32 = 0, offsetDelta: Int = 0) -> Data {
        func word(_ value: UInt32) -> [UInt8] { (0..<4).map { UInt8(truncatingIfNeeded: value >> (UInt32($0) * 8)) } }
        func name(_ text: String) -> [UInt8] { Array(text.utf8) + Array(repeating: 0, count: 16 - text.utf8.count) }
        let size = 72 + 80 * sections.count
        var command = word(0x19) + word(UInt32(size)) + name(segment) + Array(repeating: 0, count: 32)
            + word(7) + word(5) + word(UInt32(sections.count)) + word(0)
        var payloads: [UInt8] = [], start = 32 + size
        for entry in sections {
            command += name(entry.section) + name(entry.segment) + Array(repeating: 0, count: 8)
                + word(UInt32(entry.payload.count)) + word(sizeHigh) + word(UInt32(start + offsetDelta))
                + Array(repeating: 0, count: 28)
            payloads += entry.payload
            start += entry.payload.count
        }
        return Data(word(0xFEED_FACF) + word(0x0100_000C) + word(0) + word(2) + word(1) + word(UInt32(size))
                    + word(0) + word(0) + command + payloads)
    }

    func testEmbeddedHelperIsReadFromTheExecutableAndBoundToItsRecordedDigest() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false)
        addTeardownBlock { try FileManager.default.removeItem(at: dir) }
        func file(_ data: Data) throws -> URL {
            let url = dir.appendingPathComponent(UUID().uuidString)
            try data.write(to: url)
            return url
        }
        let helper = Array("print('synthetic helper')\n".utf8), other = Array("print('another helper')\n".utf8)
        let text = Array("code".utf8)
        let embedded = try file(machO(sections: [("__TEXT", "__text", text), ("__TEXT", "__ssync_helper", helper)]))
        XCTAssertEqual(try Guard.embeddedHelper(in: embedded), Data(helper))
        try Guard.requireEmbeddedHelper(in: embedded, sha256: Guard.sha256(Data(helper)))
        // An altered helper, a digest of other bytes, no digest: the executable is not the one recorded.
        let altered = try file(machO(sections: [("__TEXT", "__text", text), ("__TEXT", "__ssync_helper", other)]))
        XCTAssertEqual(try Guard.embeddedHelper(in: altered), Data(other))
        for (url, digest) in [(altered, Guard.sha256(Data(helper))), (embedded, Guard.sha256(Data(other))),
                              (embedded, nil), (embedded, ""), (embedded, String(Guard.sha256(Data(helper)).dropLast()))]
            as [(URL, String?)] {
            XCTAssertEqual(violation { try Guard.requireEmbeddedHelper(in: url, sha256: digest) }, .embeddedHelperMismatch)
        }
        // No helper at all: nothing to run, so nothing to accept.
        let missing = try file(machO(sections: [("__TEXT", "__text", text)]))
        XCTAssertNil(try Guard.embeddedHelper(in: missing))
        XCTAssertEqual(violation { try Guard.requireEmbeddedHelper(in: missing, sha256: Guard.sha256(Data())) },
                       .embeddedHelperMismatch)
        // A helper section that is ambiguous, empty, outside the file or outside `__TEXT` is malformed.
        let malformed: [(String, Data)] = [
            ("two helper sections", machO(sections: [("__TEXT", "__ssync_helper", helper), ("__TEXT", "__ssync_helper", other)])),
            ("empty", machO(sections: [("__TEXT", "__ssync_helper", [])])),
            ("past the end of the file", machO(sections: [("__TEXT", "__ssync_helper", helper)], offsetDelta: 1)),
            ("64-bit size", machO(sections: [("__TEXT", "__ssync_helper", helper)], sizeHigh: 1)),
            ("named for another segment", machO(sections: [("__DATA", "__ssync_helper", helper)])),
            ("inside another segment", machO(sections: [("__TEXT", "__ssync_helper", helper)], segment: "__DATA")),
            ("not a Mach-O", Data(helper)),
        ]
        for (label, bad) in malformed {
            XCTAssertEqual(violation { _ = try Guard.embeddedHelper(in: try file(bad)) }, .unexpectedExecutableFormat, label)
        }
    }

    func testMenuBarBindingAdmitsOnlyAnAccessoryOrFrontmostFixture() {
        // An accessory process owns no standard window, so macOS need not make it frontmost: it is
        // admitted without that question being asked. Every other policy keeps the frontmost rule.
        var asked = 0
        func frontmost(_ answer: Bool) -> Bool { asked += 1; return answer }
        XCTAssertTrue(Guard.allowMenuBarClick(policy: .accessory, frontmost: frontmost(false)))
        XCTAssertEqual(asked, 0)
        XCTAssertTrue(Guard.allowMenuBarClick(policy: .regular, frontmost: frontmost(true)))
        XCTAssertFalse(Guard.allowMenuBarClick(policy: .regular, frontmost: frontmost(false)))
        XCTAssertEqual(asked, 2)
        XCTAssertFalse(Guard.allowMenuBarClick(policy: .prohibited, frontmost: frontmost(true)))
        XCTAssertEqual(asked, 2, "a prohibited process is refused without asking")
    }

    func testAccessoryMenuBarPointMustStillBelongToTheFixture() throws {
        let bounds = CGRect(x: 100, y: 0, width: 20, height: 24)
        let point = CGPoint(x: bounds.midX, y: bounds.midY)
        let statusItem = Guard.Window(pid: owned.pid, layer: 25, alpha: 1, bounds: bounds)
        let obscurer = Guard.Window(pid: bystander.pid, layer: 25, alpha: 1, bounds: bounds)
        XCTAssertTrue(Guard.allowMenuBarClick(policy: .accessory, frontmost: false))
        try Guard.requireInputOwner(Guard.pointerOwner(at: point, windows: [statusItem]), owned: owned)
        XCTAssertEqual(violation {
            try Guard.requireInputOwner(Guard.pointerOwner(at: point, windows: [obscurer, statusItem]), owned: owned)
        }, .inputNotOwned(owner: bystander.pid))
        XCTAssertEqual(violation {
            try Guard.requireInputOwner(Guard.pointerOwner(at: point, windows: []), owned: owned)
        }, .inputNotOwned(owner: nil))
    }

    /// A thin little-endian 64-bit Mach-O holding only its header and one `command` per name.
    private func machO(_ names: [String], command: UInt32 = 0xC, magic: UInt32 = 0xFEED_FACF,
                       nameOffset: UInt32 = 24, extraCommands: UInt32 = 0) -> Data {
        func word(_ value: UInt32) -> [UInt8] { (0..<4).map { UInt8(truncatingIfNeeded: value >> (UInt32($0) * 8)) } }
        var commands: [UInt8] = []
        for name in names {
            let string = Array(name.utf8) + [0]
            let size = (24 + string.count + 7) & ~7
            commands += word(command) + word(UInt32(size)) + word(nameOffset) + word(0) + word(1) + word(1)
                + string + Array(repeating: 0, count: size - 24 - string.count)
        }
        return Data(word(magic) + word(0x0100_000C) + word(0) + word(2) + word(UInt32(names.count) + extraCommands)
                    + word(UInt32(commands.count)) + word(0) + word(0) + commands)
    }

    func testLinkageRefusalReadsTheMachOLoadCommands() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false)
        addTeardownBlock { try FileManager.default.removeItem(at: dir) }
        func file(_ data: Data) throws -> URL {
            let url = dir.appendingPathComponent(UUID().uuidString)
            try data.write(to: url)
            return url
        }
        let isolated = Guard.queueIsolationFrameworks
        XCTAssertEqual(Set(isolated), ["/Network.framework/", "/Security.framework/", "/LocalAuthentication.framework/",
                                       "/ServiceManagement.framework/"])
        // Every shipping-only framework, under each load command that makes the dynamic loader load it.
        for framework in isolated {
            let name = "/System/Library/Frameworks/Queue.framework/Versions/A/Queue"
                .replacingOccurrences(of: "/Queue.framework/", with: framework)
            for command: UInt32 in [0xC, 0x8000_0018, 0x8000_001F, 0x20, 0x8000_0023] {
                let url = try file(machO([name], command: command))
                XCTAssertEqual(try Guard.linkedLibraries(of: url), [name])
                XCTAssertEqual(violation { try Guard.requireNoShippingLinkage(url, frameworks: isolated) }, .shippingBinary)
            }
        }
        // A copy of such a framework inside the bundle is named the same way.
        let embedded = try file(machO(["@rpath/ServiceManagement.framework/ServiceManagement"]))
        XCTAssertEqual(violation { try Guard.requireNoShippingLinkage(embedded, frameworks: isolated) }, .shippingBinary)
        // Nothing else is refused: the Recovery default still names Network.framework alone, as before.
        let fixture = try file(machO(["/usr/lib/libSystem.B.dylib",
                                      "/System/Library/Frameworks/AppKit.framework/Versions/C/AppKit",
                                      "/System/Library/Frameworks/CoreGraphics.framework/Versions/A/CoreGraphics"]))
        try Guard.requireNoShippingLinkage(fixture, frameworks: isolated)
        try Guard.requireNoShippingLinkage(fixture)
        let security = try file(machO(["/System/Library/Frameworks/Security.framework/Versions/A/Security"]))
        try Guard.requireNoShippingLinkage(security)
        XCTAssertEqual(violation { try Guard.requireNoShippingLinkage(security, frameworks: isolated) }, .shippingBinary)
        let network = try file(machO(["/System/Library/Frameworks/Network.framework/Versions/A/Network"]))
        XCTAssertEqual(violation { try Guard.requireNoShippingLinkage(network) }, .shippingBinary)
        // What is not a thin 64-bit Mach-O, or whose load commands do not fit, is refused outright.
        let complete = machO(["/usr/lib/libSystem.B.dylib"])
        var unterminated = complete
        unterminated.replaceSubrange((32 + 24)..<complete.count, with: Data(repeating: 65, count: complete.count - 56))
        let malformed: [(String, Data)] = [
            ("empty", Data()), ("32-bit", machO([], magic: 0xFEED_FACE)), ("fat", machO([], magic: 0xCAFEBABE)),
            ("missing command", machO([], extraCommands: 1)), ("truncated command", complete.prefix(40)),
            ("name inside command header", machO(["a"], nameOffset: 8)),
            ("name outside command", machO(["a"], nameOffset: 32)), ("unterminated name", unterminated),
        ]
        for (label, bad) in malformed {
            XCTAssertEqual(violation { try Guard.requireNoShippingLinkage(try file(bad), frameworks: isolated) },
                           .unexpectedExecutableFormat, label)
        }
    }

    func testQueueRootMustBePrivateOwnedAndNotASymlink() throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let fm = FileManager.default
        try fm.createDirectory(at: root, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        addTeardownBlock { try fm.removeItem(at: root) }
        XCTAssertTrue(Guard.isPrivateOwnedDirectory(root))
        let link = root.appendingPathComponent("link")
        try fm.createSymbolicLink(at: link, withDestinationURL: root)
        XCTAssertFalse(Guard.isPrivateOwnedDirectory(link))
        try fm.setAttributes([.posixPermissions: 0o755], ofItemAtPath: root.path)
        XCTAssertFalse(Guard.isPrivateOwnedDirectory(root))
    }

    func testMissingQueueProofIsRefusedBeforeLaunch() {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        XCTAssertEqual(violation { try Guard.requireIsolatedQueueBuild(root: root, app: root, executable: root,
                                                                       bundleIdentifier: id, recordedCDHash: nil) },
                       .untrustedProvenance)
        XCTAssertEqual(violation { try Guard.requireIsolatedQueueBuild(root: root, app: root, executable: root,
                                                                       bundleIdentifier: id, recordedCDHash: String(repeating: "0", count: 40)) },
                       .invalidFixtureBundle)
    }

    func testPreparedQueueProofAcceptsOnlyTheBoundArtifacts() throws {
        guard let path = ProcessInfo.processInfo.environment["SSYNC_QUEUE_HEADLESS_PROOF_ROOT"] else {
            throw XCTSkip("Supply the prepared Queue fixture root for this headless test")
        }
        let root = URL(fileURLWithPath: path, isDirectory: true)
        let app = root.appendingPathComponent(Guard.Kind.queue.bundleName)
        let executable = app.appendingPathComponent("Contents/MacOS/SsyncMacApp")
        let id = try XCTUnwrap(Bundle(url: app)?.bundleIdentifier)
        let expected = try Guard.requireRecordedCDHash(ProcessInfo.processInfo.environment[Guard.queueCDHashEnvironmentKey])
        XCTAssertEqual(expected, try Guard.signedBundleCDHash(app))
        let cdhash = try Guard.requireIsolatedQueueBuild(root: root, app: app, executable: executable,
                                                        bundleIdentifier: id, recordedCDHash: expected)
        XCTAssertEqual(cdhash, expected)
        let wrong = String(expected.dropLast()) + (expected.hasSuffix("0") ? "1" : "0")
        XCTAssertEqual(violation {
            try Guard.requireIsolatedQueueBuild(root: root, app: app, executable: executable,
                                                bundleIdentifier: id, recordedCDHash: wrong)
        }, .signatureMismatch)
        // The same bundle launched under any other identifier, or with an executable outside it, is refused.
        for other in [id + ".other", "io.acaz.ssync.recovery-ui-fixture." + UUID().uuidString] {
            XCTAssertEqual(violation { try Guard.requireIsolatedQueueBuild(root: root, app: app, executable: executable,
                                                                           bundleIdentifier: other,
                                                                           recordedCDHash: expected) },
                           .invalidFixtureBundle)
        }
        let shipping = root.appendingPathComponent("shipping-build/release/SsyncMacApp")
        XCTAssertEqual(violation { try Guard.requireIsolatedQueueBuild(root: root, app: app, executable: shipping,
                                                                       bundleIdentifier: id,
                                                                       recordedCDHash: expected) },
                       .invalidFixtureBundle)
        // The helper the fixture will run is the committed one, inside the signed executable; the
        // shipping executable embeds none, and no helper file exists for anything to swap.
        let embedded = try XCTUnwrap(try Guard.embeddedHelper(in: executable))
        let record = try JSONDecoder().decode(Guard.QueueProof.self,
                                              from: Data(contentsOf: root.appendingPathComponent("queue-binary-proof.json")))
        XCTAssertEqual(record.sha256[Guard.Kind.queue.helperName], Guard.sha256(embedded))
        XCTAssertTrue(String(decoding: embedded, as: UTF8.self).contains("Invalid Queue fixture state path"))
        XCTAssertNil(try Guard.embeddedHelper(in: shipping))
        XCTAssertTrue(Guard.isAbsent(app.appendingPathComponent("Contents/Resources")))
        // The two real builds: the framework each imports reach. The prepared fixture links none of the
        // shipping-only frameworks; the shipping executable links every one and carries no fixture wiring.
        let shippingLinks = try Guard.linkedLibraries(of: shipping)
        for framework in Guard.queueIsolationFrameworks {
            XCTAssertFalse(try Guard.linkedLibraries(of: executable).contains { $0.contains(framework) }, framework)
            XCTAssertTrue(shippingLinks.contains { $0.contains(framework) }, framework)
        }
        XCTAssertFalse(Guard.isQueueFixtureBinary(try Data(contentsOf: shipping)))
        XCTAssertEqual(violation { try Guard.requireNoShippingLinkage(shipping, frameworks: Guard.queueIsolationFrameworks) },
                       .shippingBinary)
    }

    func testInitialRaceCannotAdoptSoleMatchingBystander() throws {
        try Guard.requireNotRunning(path: path, bundleIdentifier: id, running: [], executing: [])
        let raced = instance(99, path: path, id: id)
        XCTAssertEqual(violation { try Guard.requireLiveUnique(owned, .init(kernel: start, running: [raced], executing: [41])) },
                       .notUnique([99]))
        XCTAssertEqual(violation { try Guard.requireLiveUnique(owned, .init(kernel: start, running: [fixture, raced], executing: [41])) },
                       .notUnique([41, 99]))
        XCTAssertEqual(violation { try Guard.requireNotRunning(path: path, bundleIdentifier: id, running: [raced], executing: []) },
                       .alreadyRunning([99]))
    }

    @MainActor
    func testSpawnUsesOnlyTheGivenEnvironmentAndPreservesArguments() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false)
        addTeardownBlock { try FileManager.default.removeItem(at: dir) }
        let output = dir.appendingPathComponent("environment")
        let child = try FixtureChild(executable: URL(fileURLWithPath: "/bin/sh"),
                                     arguments: ["-c", "printf '%s\\n' \"$1\" \"$FIXTURE_TEST_VALUE\" \"${HOME-unset}\" > \"$2\"",
                                                 "fixture-test", "arg with spaces", output.path],
                                     environment: ["FIXTURE_TEST_VALUE": "only this test"])
        addTeardownBlock { @MainActor in try child.stop() }
        let deadline = ProcessInfo.processInfo.systemUptime + 5
        while child.isLive(), ProcessInfo.processInfo.systemUptime < deadline {
            RunLoop.current.run(until: Date().addingTimeInterval(0.01))
        }
        XCTAssertFalse(child.isLive())
        try child.stop()
        XCTAssertEqual(try String(contentsOf: output, encoding: .utf8), "arg with spaces\nonly this test\nunset\n")
    }

    @MainActor
    func testTeardownReapsOnlyTheChildEvenIfAnotherProcessIsListed() throws {
        let sleep = URL(fileURLWithPath: "/bin/sleep")
        let child = try FixtureChild(executable: sleep, arguments: ["60"], environment: [:])
        addTeardownBlock { @MainActor in try child.stop() }
        let other = try FixtureChild(executable: sleep, arguments: ["60"], environment: [:])
        addTeardownBlock { @MainActor in try other.stop() }
        let pid = try XCTUnwrap(child.pid)
        let otherPID = try XCTUnwrap(other.pid)
        let identity = try XCTUnwrap(Guard.kernelIdentity(of: pid))
        let owned = Guard.Owned(pid: pid, start: identity, path: path, bundleIdentifier: id)
        let raced = [instance(pid, path: path, id: id), instance(otherPID, path: path, id: id)]
        XCTAssertEqual(violation { try Guard.requireLiveUnique(owned, .init(kernel: identity, running: raced, executing: [pid])) },
                       .notUnique([pid, otherPID]))
        try child.stop()
        try child.stop()
        XCTAssertNil(child.pid)
        XCTAssertTrue(other.isLive())
    }

    @MainActor
    func testGuardFailsClosedIfChildExitsDuringReopenEvenWithStaleListing() throws {
        let child = try FixtureChild(executable: URL(fileURLWithPath: "/bin/sleep"), arguments: ["60"], environment: [:])
        addTeardownBlock { @MainActor in try child.stop() }
        let pid = try XCTUnwrap(child.pid)
        let live = try XCTUnwrap(Guard.kernelIdentity(of: pid))
        let owned = Guard.Owned(pid: pid, start: live, path: path, bundleIdentifier: id)
        let listed = [instance(pid, path: path, id: id)]
        func observe() -> Guard.Observation { .init(kernel: Guard.kernelIdentity(of: pid), running: listed, executing: [pid]) }
        var sends = 0
        XCTAssertEqual(violation {
            try Guard.guardedReopen(owned, observe: observe, send: { target in
                XCTAssertEqual(target, pid)
                sends += 1
                try child.stop()
            })
        }, .ownedProcessGone(pid))
        XCTAssertEqual(violation { try Guard.guardedReopen(owned, observe: observe, send: { _ in sends += 1 }) },
                       .ownedProcessGone(pid))
        XCTAssertEqual(sends, 1)
    }
}

/// Headless checks of the scoped acceptance every synthesized input needs and of the keyboard
/// dispatch guard. They launch, open and click no application and start no process at all: every
/// acceptance under test is passed as a value, never placed in this runner's environment.
final class InputResidualGuardTests: XCTestCase {
    private typealias Guard = FixtureOwnership
    private let root = "/prepared/ssync-queue-ui.XXXXXXXX"
    private let cdhash = "0123456789abcdef0123456789abcdef01234567"
    private var scope: Guard.ResidualScope { .init(root: root, cdhash: cdhash) }
    private let start = Guard.KernelIdentity(startSeconds: 100, startMicroseconds: 7, isZombie: false)
    private var owned: Guard.Owned {
        .init(pid: 41, start: start, path: root + "/sSync UI Fixture.app", bundleIdentifier: "io.acaz.ssync.queue-ui-fixture")
    }

    private func violation(_ body: () throws -> Void) -> Guard.Violation? {
        do { try body(); return nil } catch { return error as? Guard.Violation }
    }

    /// The environment of a runner that carries `value` under the acceptance key, or none at all.
    private func environment(_ value: String? = nil) -> [String: String] {
        value.map { [Guard.pointerResidualKey: $0] } ?? [:]
    }

    // MARK: Scope of the acceptance

    func testAcceptanceNamesExactlyOneRootAndOneCDHash() throws {
        let scope = self.scope
        // Three fields: the word, the CDHash of the verified image, the canonical root it was prepared in.
        XCTAssertEqual(scope.acceptance.components(separatedBy: ":").prefix(2), [Guard.pointerResidualAccepted, cdhash])
        XCTAssertEqual(Guard.pointerResidualScope(environment(scope.acceptance)), scope)
        XCTAssertEqual(try Guard.requirePointerResidualScope(environment(scope.acceptance)), scope)
        XCTAssertTrue(Guard.pointerResidualIsAccepted(environment(scope.acceptance), for: scope))
        func record(_ hash: String, _ path: String, word: String = Guard.pointerResidualAccepted) -> String {
            "\(word):\(hash):\(path)"
        }
        // No acceptance at all: absent, empty, another word, or the bare word the earlier opt-in took,
        // which carried from one prepared root to the next in the same shell.
        var none: [String?] = [nil, "", "1", "YES", "true", Guard.pointerResidualAccepted, Guard.pointerResidualAccepted + ":",
                               " " + scope.acceptance]
        // A malformed record: no CDHash, one of the wrong length, case or alphabet, a relative, empty or
        // non-canonical root.
        none += [record(cdhash, "", word: Guard.pointerResidualAccepted.uppercased()), record(String(cdhash.dropLast()), root),
                 record(cdhash + "0", root), record(cdhash.uppercased(), root),
                 record(String(cdhash.dropLast()) + "g", root), record("", root),
                 record(cdhash, "relative/root"), record(cdhash, ""), record(cdhash, "/"), record(cdhash, root + "/")]
        for value in none {
            let env = environment(value)
            XCTAssertNil(Guard.pointerResidualScope(env), value ?? "<absent>")
            XCTAssertFalse(Guard.pointerResidualIsAccepted(env, for: scope), value ?? "<absent>")
            XCTAssertEqual(violation { _ = try Guard.requirePointerResidualScope(env) }, .pointerDispatchNotAccepted,
                           value ?? "<absent>")
        }
        // Whitespace is not trimmed: the same acceptance with a space at its end names another root.
        let padded = environment(scope.acceptance + " ")
        XCTAssertEqual(Guard.pointerResidualScope(padded), Guard.ResidualScope(root: scope.root + " ", cdhash: scope.cdhash))
        XCTAssertFalse(Guard.pointerResidualIsAccepted(padded, for: scope))
        // A root may itself contain colons: the CDHash fixes where the root begins.
        let colons = Guard.ResidualScope(root: "/prepared/with:colons", cdhash: cdhash)
        XCTAssertEqual(Guard.pointerResidualScope(environment(colons.acceptance)), colons)
    }

    func testAnAcceptanceForAnotherRootOrBuildIsNotAnAcceptanceForThisFixture() throws {
        let scope = self.scope
        try Guard.requireResidualScope(scope, for: scope)
        // The same build copied to another root, another build in this root, and roots that merely
        // share a prefix with this one: each is a well-formed acceptance, for another fixture.
        let others = [Guard.ResidualScope(root: "/prepared/ssync-queue-ui.YYYYYYYY", cdhash: scope.cdhash),
                      Guard.ResidualScope(root: scope.root, cdhash: String(repeating: "f", count: 40)),
                      Guard.ResidualScope(root: String(scope.root.dropLast(8)), cdhash: scope.cdhash),
                      Guard.ResidualScope(root: scope.root + "-copy", cdhash: scope.cdhash)]
        for other in others {
            let env = environment(other.acceptance)
            XCTAssertEqual(Guard.pointerResidualScope(env), other)
            XCTAssertTrue(Guard.pointerResidualIsAccepted(env, for: other))
            XCTAssertFalse(Guard.pointerResidualIsAccepted(env, for: scope), other.root)
            // The gate before the spawn refuses it, naming the scope it would have accepted.
            XCTAssertEqual(violation { try Guard.requireResidualScope(other, for: scope) },
                           .pointerResidualOutOfScope(expected: scope), other.root)
        }
    }

    @MainActor
    func testLaunchIsRefusedByTheGateBeforeTheBundleIsReadWhenNothingIsAccepted() throws {
        // No headless run carries an acceptance, so a fixture that does not even exist is refused by
        // the gate (`pointerDispatchNotAccepted`), not by the bundle checks that follow it. Nothing is
        // read of it and no process is started.
        try XCTSkipIf(Guard.pointerResidualScope(ProcessInfo.processInfo.environment) != nil)
        let header = FileManager.default.temporaryDirectory
            .appendingPathComponent("ssync-recovery-advance-header-\(UUID().uuidString)")
        let contract = try Guard.launchContract(kind: .recovery, rootPath: "/fixture-root", gate: header)
        XCTAssertEqual(violation { _ = try launchOwnedFixture(contract) }, .pointerDispatchNotAccepted)
    }

    // MARK: Keyboard dispatch

    private var menuBar: Guard.Window { .init(pid: 9, layer: 25, alpha: 1, bounds: CGRect(x: 0, y: 0, width: 1400, height: 24)) }
    private var fixtureWindow: Guard.Window { .init(pid: owned.pid, layer: 0, alpha: 1, bounds: CGRect(x: 100, y: 100, width: 400, height: 300)) }
    private var bystanderWindow: Guard.Window { .init(pid: 7, layer: 0, alpha: 1, bounds: CGRect(x: 0, y: 0, width: 400, height: 300)) }

    /// One keystroke with the given state of the world; returns the refusal, the number of events
    /// sent and the order of what was consulted.
    private func keystroke(accepted: Bool = true, bound: Guard.Violation? = nil, target: Guard.Violation? = nil,
                           windows: [Guard.Window]?, after: Guard.Violation? = nil)
        -> (refusal: Guard.Violation?, sent: Int, order: [String]) {
        var sent = 0, order: [String] = []
        let refusal = violation {
            try Guard.dispatchKeyboard(
                owned: owned, accepted: accepted,
                bound: { order.append("bound"); if let bound { throw bound } },
                target: { order.append("target"); if let target { throw target } },
                windows: { order.append("windows"); return windows },
                send: { order.append("send"); sent += 1 },
                after: { order.append("after"); if let after { throw after } })
        }
        return (refusal, sent, order)
    }

    func testKeystrokeIsSentOnlyToTheFrontmostWindowOfTheOwnedProcess() {
        let sent = keystroke(windows: [menuBar, fixtureWindow, bystanderWindow])
        XCTAssertNil(sent.refusal)
        XCTAssertEqual(sent.sent, 1)
        XCTAssertEqual(sent.order, ["bound", "target", "windows", "send", "after"],
                       "every check is made again, in this order, immediately before the event")
    }

    func testKeystrokeIsNeverSentWithoutTheOperatorsAcceptance() {
        let refused = keystroke(accepted: false, windows: [fixtureWindow])
        XCTAssertEqual(refused.refusal, .keyboardDispatchNotAccepted)
        XCTAssertEqual(refused.sent, 0)
        XCTAssertEqual(refused.order, [], "nothing is even consulted")
    }

    func testKeystrokeIsNotSentUnlessTheOwnedProcessStillOwnsTheKeyboard() {
        // Another process owns the frontmost normal window, none is on screen, or the window server
        // gave no list.
        let stolen = keystroke(windows: [menuBar, bystanderWindow, fixtureWindow])
        XCTAssertEqual(stolen.refusal, .inputNotOwned(owner: 7))
        let bare = keystroke(windows: [menuBar])
        XCTAssertEqual(bare.refusal, .inputNotOwned(owner: nil))
        let unreadable = keystroke(windows: nil)
        XCTAssertEqual(unreadable.refusal, .processScanFailed)
        for refused in [stolen, bare, unreadable] {
            XCTAssertEqual(refused.sent, 0)
            XCTAssertEqual(refused.order, ["bound", "target", "windows"])
        }
        // The owned process is gone, replaced, ambiguous or no longer frontmost.
        for lost: Guard.Violation in [.ownedProcessGone(41), .ownedProcessReplaced(41), .notUnique([41, 42]), .notFrontmost] {
            let refused = keystroke(bound: lost, windows: [fixtureWindow])
            XCTAssertEqual(refused.refusal, lost)
            XCTAssertEqual(refused.order, ["bound"])
            XCTAssertEqual(refused.sent, 0)
        }
        // The element typed into is gone, obscured or disabled.
        let gone = keystroke(target: .elementNotVisible, windows: [fixtureWindow])
        XCTAssertEqual(gone.refusal, .elementNotVisible)
        XCTAssertEqual(gone.order, ["bound", "target"])
        XCTAssertEqual(gone.sent, 0)
    }

    func testOwnershipIsProvenAgainRightAfterEveryKeystroke() {
        for lost: Guard.Violation in [.ownedProcessGone(41), .ownedProcessReplaced(41), .notUnique([41, 42])] {
            let result = keystroke(windows: [fixtureWindow], after: lost)
            XCTAssertEqual(result.refusal, lost)
            XCTAssertEqual(result.sent, 1, "the refusal follows the event already sent; it ends the sequence")
            XCTAssertEqual(result.order.last, "after")
        }
    }

    /// The keystrokes `replaceScheduleTime` sends for `text`, one per event, every digit its own.
    private func scheduleEvents(_ text: String) throws -> [String] {
        let digits = try Guard.scheduleDigits(text)
        return ["command-right", "delete", "delete"] + digits.minutes.map { "digit " + $0 }
            + ["command-left", "forward-delete", "forward-delete"] + digits.hours.map { "digit " + $0 }
    }

    /// Sends `events` one `dispatchKeyboard` each, against a desktop whose keyboard another process
    /// takes once `stolenAfter` events have been sent; returns what was sent and the refusal.
    private func sendSchedule(_ events: [String], stolenAfter: Int) -> (sent: [String], refusal: Guard.Violation?) {
        var windows = [menuBar, fixtureWindow], sent: [String] = []
        for event in events {
            if sent.count == stolenAfter { windows = [menuBar, bystanderWindow, fixtureWindow] }
            let result = keystroke(windows: windows)
            if let refused = result.refusal { return (sent, refused) }
            XCTAssertEqual(result.sent, 1)
            sent.append(event)
        }
        return (sent, nil)
    }

    func testScheduleTimeIsTypedOneDigitPerKeystroke() throws {
        let digits = try Guard.scheduleDigits("07:45")
        XCTAssertEqual(digits.minutes, ["4", "5"])
        XCTAssertEqual(digits.hours, ["0", "7"])
        for digit in digits.minutes + digits.hours {
            XCTAssertEqual(digit.unicodeScalars.count, 1, "never more than one character per dispatch")
        }
        XCTAssertEqual(try scheduleEvents("23:09"),
                       ["command-right", "delete", "delete", "digit 0", "digit 9",
                        "command-left", "forward-delete", "forward-delete", "digit 2", "digit 3"])
    }

    func testOnlyAnExactScheduleTimeIsTyped() {
        for text in ["", "7:45", "07:4", "07-45", "0745", "07:455", " 07:45", "07:45\n", "a7:45", "07:4b",
                     "\u{FF10}7:45", "\u{0660}7:45", "07\u{FF1A}45", "07:4\u{0301}5"] {
            XCTAssertEqual(violation { _ = try Guard.scheduleDigits(text) }, .notScheduleTime, text.debugDescription)
        }
    }

    func testAStolenKeyboardEndsTheSequenceWithTheKeystrokeBeforeIt() throws {
        // The ten events `replaceScheduleTime` sends, against a desktop whose keyboard another
        // process takes after the third: no fourth event is sent.
        let events = try scheduleEvents("07:45")
        XCTAssertEqual(events.count, 10)
        let result = sendSchedule(events, stolenAfter: 3)
        XCTAssertEqual(result.sent, Array(events.prefix(3)))
        XCTAssertEqual(result.refusal, .inputNotOwned(owner: 7))
    }

    func testAKeyboardStolenBetweenTwoDigitsStopsTheSecondDigit() throws {
        // Ownership is proven between the two digits of each pair, not once around both: a theft
        // after the first minute digit, or the first hour digit, sends neither second digit.
        let events = try scheduleEvents("07:45")
        for (stolenAfter, lastSent) in [(4, "digit 4"), (9, "digit 0")] {
            let result = sendSchedule(events, stolenAfter: stolenAfter)
            XCTAssertEqual(result.sent, Array(events.prefix(stolenAfter)))
            XCTAssertEqual(result.sent.last, lastSent)
            XCTAssertEqual(result.refusal, .inputNotOwned(owner: 7))
        }
    }
}

/// Headless checks of the Queue fixture's pre-spawn proof. They build throwaway bundles in a private
/// temporary directory, from a thin copy of `/usr/bin/nc` (stand-in shipping-linked executable: it
/// links Network.framework) or of `/bin/sleep` (links none of the shipping-only frameworks), or from
/// a copy of the prepared fixture, and write the proof record themselves. The stand-ins are only
/// copied, parsed and signed: `lipo` and `codesign` are the only processes started, and no
/// application is launched, opened or clicked.
final class QueueFixtureProvenanceTests: XCTestCase {
    private typealias Guard = FixtureOwnership
    private let proofName = "queue-binary-proof.json"
    private var preparedRoot: URL? { ProcessInfo.processInfo.environment["SSYNC_QUEUE_HEADLESS_PROOF_ROOT"].map { URL(fileURLWithPath: $0, isDirectory: true) } }
    #if arch(arm64)
    private let arch = "arm64e"
    #else
    private let arch = "x86_64"
    #endif

    private func violation(_ body: () throws -> Void) -> FixtureOwnership.Violation? {
        do { try body(); return nil } catch { return error as? FixtureOwnership.Violation }
    }

    private func run(_ tool: String, _ arguments: [String]) throws {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: tool)
        process.arguments = arguments
        process.environment = [:]
        process.standardOutput = FileHandle.nullDevice
        process.standardError = FileHandle.nullDevice
        try process.run()
        process.waitUntilExit()
        XCTAssertEqual(process.terminationStatus, 0, "\(tool) \(arguments)")
    }

    private func scratch() throws -> URL {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("ssync-queue-proof-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false,
                                                attributes: [.posixPermissions: 0o700])
        addTeardownBlock { try FileManager.default.removeItem(at: dir) }
        return dir
    }

    /// A Queue-shaped bundle in a private scratch root: a thin copy of the system `binary` as the
    /// executable, ad-hoc signed.
    private func standInBundle(executable binary: String) throws -> (root: URL, app: URL) {
        let root = try scratch()
        let app = root.appendingPathComponent(Guard.Kind.queue.bundleName, isDirectory: true)
        try FileManager.default.createDirectory(at: app.appendingPathComponent("Contents/MacOS"), withIntermediateDirectories: true)
        try run("/usr/bin/lipo", [binary, "-thin", arch, "-output", app.appendingPathComponent(Guard.executableSubpath).path])
        let info: [String: Any] = ["CFBundleIdentifier": Guard.Kind.queue.bundlePrefix + UUID().uuidString,
                                    "CFBundleExecutable": "SsyncMacApp", "CFBundleName": "sSync UI Fixture",
                                    "CFBundlePackageType": "APPL", "LSUIElement": true]
        try PropertyListSerialization.data(fromPropertyList: info, format: .xml, options: 0)
            .write(to: app.appendingPathComponent("Contents/Info.plist"))
        try run("/usr/bin/codesign", ["--force", "--sign", "-", app.path])
        return (root, app)
    }

    /// The prepared fixture bundle copied into a private scratch root, its executable replaced by
    /// `replacement` and the bundle signed again when one is given.
    private func preparedCopy(executable replacement: URL? = nil) throws -> (root: URL, app: URL) {
        let prepared = try XCTUnwrap(preparedRoot, "Supply the prepared Queue fixture root for this headless test")
        let root = try scratch()
        let app = root.appendingPathComponent(Guard.Kind.queue.bundleName, isDirectory: true)
        try FileManager.default.copyItem(at: prepared.appendingPathComponent(Guard.Kind.queue.bundleName), to: app)
        if let replacement {
            let executable = app.appendingPathComponent(Guard.executableSubpath)
            try FileManager.default.removeItem(at: executable)
            try FileManager.default.copyItem(at: replacement, to: executable)
            try run("/usr/bin/codesign", ["--force", "--sign", "-", app.path])
        }
        return (root, app)
    }

    /// What `check-queue-fixture.py` records: the signed bundle's identity, its code directory hash
    /// and the digests of the two bound files and of the helper embedded in the executable.
    private struct Truth {
        let identifier: String
        let cdhash: String
        let digests: [String: String]
    }

    private func truth(of app: URL) throws -> Truth {
        let executable = app.appendingPathComponent(Guard.executableSubpath)
        var digests = [Guard.Kind.queue.helperName: Guard.sha256(try Guard.embeddedHelper(in: executable) ?? Data())]
        for file in [executable, app.appendingPathComponent("Contents/Info.plist")] {
            digests[file.lastPathComponent] = Guard.sha256(try Data(contentsOf: file))
        }
        return .init(identifier: try XCTUnwrap(Bundle(url: app)?.bundleIdentifier), cdhash: try Guard.signedBundleCDHash(app),
                     digests: digests)
    }

    private func proof(_ truth: Truth, identifier: String? = nil, cdhash: String? = nil,
                        digests: [String: String]? = nil) -> [String: Any] {
        ["bundleIdentifier": identifier ?? truth.identifier, "cdhash": cdhash ?? truth.cdhash, "sha256": digests ?? truth.digests]
    }

    /// Writes `record` as the bundle root's proof, then runs the launcher's pre-spawn check on it.
    private func launchCheck(_ record: [String: Any], root: URL, app: URL, pinnedCDHash: String? = nil) throws {
        try JSONSerialization.data(withJSONObject: record).write(to: root.appendingPathComponent(proofName))
        let executable = app.appendingPathComponent(Guard.executableSubpath)
        let id = try XCTUnwrap(Bundle(url: app)?.bundleIdentifier)
        let expected = try pinnedCDHash ?? Guard.signedBundleCDHash(app)
        try Guard.requireIsolatedQueueBuild(root: root, app: app, executable: executable,
                                            bundleIdentifier: id, recordedCDHash: expected)
    }

    func testShippingLinkedExecutableIsRefusedWhateverTheRecordSays() throws {
        // `/usr/bin/nc` links Network.framework, as the shipping app does. A record that describes it
        // exactly does not make it the fixture; the departures a record can carry are told apart.
        let bundle = try standInBundle(executable: "/usr/bin/nc")
        let truth = try self.truth(of: bundle.app)
        XCTAssertEqual(violation { try launchCheck(proof(truth), root: bundle.root, app: bundle.app) }, .shippingBinary)
        let departures: [(departure: String, proof: [String: Any], refused: FixtureOwnership.Violation)] = [
            ("another identifier", proof(truth, identifier: "io.acaz.ssync.recovery-ui-fixture." + UUID().uuidString),
             .invalidFixtureBundle),
            ("the flat digest map of an older proof", truth.digests as [String: Any], .invalidFixtureBundle),
            ("another code directory", proof(truth, cdhash: String(truth.cdhash.dropLast())
                                              + (truth.cdhash.hasSuffix("0") ? "1" : "0")), .signatureMismatch),
        ]
        for departure in departures {
            XCTAssertEqual(violation { try launchCheck(departure.proof, root: bundle.root, app: bundle.app) },
                           departure.refused, departure.departure)
        }
    }

    func testConsistentRecordAloneDoesNotMakeAnExecutableTheFixture() throws {
        // `/bin/sleep` links none of the shipping-only frameworks and carries no fixture wiring.
        let bundle = try standInBundle(executable: "/bin/sleep")
        XCTAssertEqual(violation { try launchCheck(proof(try truth(of: bundle.app)), root: bundle.root, app: bundle.app) },
                       .invalidFixtureBundle)
    }

    func testPreparedFixtureIsAcceptedOnlyAsRecorded() throws {
        guard preparedRoot != nil else { throw XCTSkip("Supply the prepared Queue fixture root for this headless test") }
        // A record written from the bundle's own truth is accepted.
        let truthful = try preparedCopy()
        let truth = try self.truth(of: truthful.app)
        XCTAssertNil(violation { try launchCheck(proof(truth), root: truthful.root, app: truthful.app) })
        // The recorded digests are compared as well: the same signed bundle is refused under a record
        // that names other bytes for any bound file.
        var otherDigests = truth.digests
        otherDigests["Info.plist"] = try XCTUnwrap(otherDigests["queue-fixture.py"])
        XCTAssertEqual(violation { try launchCheck(proof(truth, digests: otherDigests), root: truthful.root, app: truthful.app) },
                       .invalidFixtureBundle)
        // So is the embedded helper's: a record naming any other helper, or none, is refused.
        var otherHelper = truth.digests
        otherHelper["queue-fixture.py"] = try XCTUnwrap(truth.digests["Info.plist"])
        XCTAssertEqual(violation { try launchCheck(proof(truth, digests: otherHelper), root: truthful.root, app: truthful.app) },
                       .embeddedHelperMismatch)
        var noHelper = truth.digests
        noHelper["queue-fixture.py"] = nil
        XCTAssertEqual(violation { try launchCheck(proof(truth, digests: noHelper), root: truthful.root, app: truthful.app) },
                       .invalidFixtureBundle)
        // A helper file beside the executable is not how the fixture runs its helper: a bundle that
        // carries one is not the prepared bundle, signed or not.
        let withFile = try preparedCopy()
        let resources = withFile.app.appendingPathComponent("Contents/Resources")
        try FileManager.default.createDirectory(at: resources, withIntermediateDirectories: false)
        try Data("# not the embedded helper\n".utf8).write(to: resources.appendingPathComponent(Guard.Kind.queue.helperName))
        try run("/usr/bin/codesign", ["--force", "--sign", "-", withFile.app.path])
        XCTAssertEqual(violation { try launchCheck(proof(try self.truth(of: withFile.app)), root: withFile.root, app: withFile.app) },
                       .invalidFixtureBundle)
        // A bound file changed after preparation breaks the signature, before any digest is read.
        let changed = try preparedCopy()
        let changedPlist = changed.app.appendingPathComponent("Contents/Info.plist")
        try String(contentsOf: changedPlist, encoding: .utf8).replacingOccurrences(of: "sSync UI Fixture", with: "sSync UI Fixturf")
            .write(to: changedPlist, atomically: true, encoding: .utf8)
        XCTAssertEqual(violation {
            try launchCheck(proof(truth), root: changed.root, app: changed.app, pinnedCDHash: truth.cdhash)
        }, .signatureMismatch)
        try run("/usr/bin/codesign", ["--force", "--sign", "-", changed.app.path])
        let rewritten = proof(try self.truth(of: changed.app))
        XCTAssertEqual(violation {
            try launchCheck(rewritten, root: changed.root, app: changed.app, pinnedCDHash: truth.cdhash)
        }, .signatureMismatch)
        let plist = truthful.app.appendingPathComponent("Contents/Info.plist")
        let external = truthful.root.appendingPathComponent("Info.plist")
        try FileManager.default.moveItem(at: plist, to: external)
        try FileManager.default.createSymbolicLink(at: plist, withDestinationURL: external)
        XCTAssertEqual(violation {
            try Guard.requireIsolatedQueueBuild(root: truthful.root, app: truthful.app,
                                                executable: truthful.app.appendingPathComponent(Guard.executableSubpath),
                                                bundleIdentifier: truth.identifier, recordedCDHash: truth.cdhash)
        }, .invalidFixtureBundle)
        // The standard release executable, signed into the fixture bundle and recorded truthfully, is
        // still refused: it links the shipping-only frameworks.
        let shipping = try XCTUnwrap(preparedRoot).appendingPathComponent("shipping-build/release/SsyncMacApp")
        let swapped = try preparedCopy(executable: shipping)
        XCTAssertEqual(violation { try launchCheck(proof(try self.truth(of: swapped.app)), root: swapped.root, app: swapped.app) },
                       .shippingBinary)
    }
}

/// Headless checks that only the prepared, signed Recovery fixture image can start, that observations
/// are fresh and that input is bound to the owned PID. They build throwaway bundles from copies of
/// `/bin/sleep` (a signed executable that is not the fixture), of `/usr/bin/nc` (stand-in shipping
/// binary: it links Network.framework) or of the prepared fixture, in a private temporary directory.
/// `nc` and the fixture are only parsed, copied and signed, never run; the only processes started
/// are the test's own suspended or `sleep`/`sh` children.
final class RecoveryFixtureProvenanceTests: XCTestCase {
    private typealias Guard = FixtureOwnership
    #if arch(arm64)
    private let arch = "arm64e"
    #else
    private let arch = "x86_64"
    #endif

    private func violation(_ body: () throws -> Void) -> FixtureOwnership.Violation? {
        do { try body(); return nil } catch { return error as? FixtureOwnership.Violation }
    }

    private func run(_ tool: String, _ arguments: [String]) throws {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: tool)
        process.arguments = arguments
        process.environment = [:]
        process.standardOutput = FileHandle.nullDevice
        process.standardError = FileHandle.nullDevice
        try process.run()
        process.waitUntilExit()
        XCTAssertEqual(process.terminationStatus, 0, "\(tool) \(arguments)")
    }

    private func scratch() throws -> URL {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("ssync-provenance-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false,
                                                attributes: [.posixPermissions: 0o700])
        addTeardownBlock { try FileManager.default.removeItem(at: dir) }
        return dir
    }

    private func realPath(_ url: URL) throws -> String {
        guard let resolved = realpath(url.path, nil) else { throw POSIXError(.ENOENT) }
        defer { free(resolved) }
        return String(cString: resolved)
    }

    private func cdhash(of url: URL) throws -> String {
        var code: SecStaticCode?
        var info: CFDictionary?
        guard SecStaticCodeCreateWithPath(url as CFURL, [], &code) == errSecSuccess, let code,
              SecCodeCopySigningInformation(code, [], &info) == errSecSuccess,
              let unique = (info as? [String: Any])?[kSecCodeInfoUnique as String] as? Data else {
            throw Guard.Violation.signatureMismatch
        }
        return unique.map { String(format: "%02x", $0) }.joined()
    }

    /// A thin, ad-hoc signed copy of `binary`, standalone.
    private func signedThinCopy(of binary: String, in dir: URL, name: String) throws -> URL {
        let copy = dir.appendingPathComponent(name)
        try run("/usr/bin/lipo", [binary, "-thin", arch, "-output", copy.path])
        try run("/usr/bin/codesign", ["--force", "--sign", "-", copy.path])
        return copy
    }

    /// The root `prepare-recovery.sh` produced, with what it recorded for the runner, when supplied.
    private struct Prepared {
        let root: URL
        let app: URL
        let cdhash: String
        let helperDigest: String
    }

    private func prepared() throws -> Prepared {
        let environment = ProcessInfo.processInfo.environment
        guard let path = environment["SSYNC_RECOVERY_HEADLESS_PROOF_ROOT"] else {
            throw XCTSkip("Supply the prepared Recovery fixture root for this headless test")
        }
        let root = URL(fileURLWithPath: path, isDirectory: true)
        return Prepared(root: root, app: root.appendingPathComponent(Guard.Kind.recovery.bundleName, isDirectory: true),
                        cdhash: try XCTUnwrap(environment[Guard.cdhashEnvironmentKey]),
                        helperDigest: try XCTUnwrap(environment[Guard.helperDigestEnvironmentKey]))
    }

    /// A bundle shaped exactly like `prepare-recovery.sh` output, with `binary` as its executable.
    private func preparedRoot(executable binary: String, thin: Bool = true) throws -> (app: URL, cdhash: String) {
        let root = try scratch()
        let app = root.appendingPathComponent(Guard.Kind.recovery.bundleName, isDirectory: true)
        try FileManager.default.createDirectory(at: app.appendingPathComponent("Contents/MacOS"), withIntermediateDirectories: true)
        let executable = app.appendingPathComponent(Guard.executableSubpath)
        if thin {
            try run("/usr/bin/lipo", [binary, "-thin", arch, "-output", executable.path])
        } else {
            try FileManager.default.copyItem(atPath: binary, toPath: executable.path)
        }
        let info: [String: Any] = ["CFBundleIdentifier": Guard.fixtureIdentifierPrefix + UUID().uuidString,
                                   "CFBundleExecutable": "SsyncMacApp", "CFBundleName": "sSync Recovery Fixture",
                                   "CFBundlePackageType": "APPL", "LSUIElement": true]
        try PropertyListSerialization.data(fromPropertyList: info, format: .xml, options: 0)
            .write(to: app.appendingPathComponent("Contents/Info.plist"))
        FileManager.default.createFile(atPath: root.appendingPathComponent("recovery-fixture-root").path, contents: nil)
        try run("/usr/bin/codesign", ["--force", "--sign", "-", app.path])
        return (app, try cdhash(of: app))
    }

    func testRecordedCDHashMustBeExactlyFortyLowercaseHexDigits() throws {
        let good = String(repeating: "0123456789abcdef", count: 3).prefix(40)
        XCTAssertEqual(try Guard.requireRecordedCDHash(String(good)), String(good))
        for bad: String? in [nil, "", String(good.uppercased()), String(good.dropLast()), String(good) + "0",
                             String(good.dropLast()) + "g", String(good.dropLast()) + "\"",
                             String(good.prefix(20)) + "\" or anchor apple \"" ] {
            XCTAssertEqual(violation { _ = try Guard.requireRecordedCDHash(bad) }, .untrustedProvenance, String(describing: bad))
            XCTAssertEqual(violation { _ = try Guard.trustedRecoveryFixture(appURL: URL(fileURLWithPath: "/nonexistent/x.app"),
                                                                          recordedCDHash: bad, recordedHelperDigest: nil) },
                           .untrustedProvenance)
        }
    }

    func testSignedBundleWithItsOwnHashRecordedIsStillNotTheFixture() throws {
        // `/bin/sleep` links nothing of the shipping app and its bundle is validly signed under the
        // recorded hash. It carries neither the Recovery wiring nor an embedded helper: refused.
        let standIn = try preparedRoot(executable: "/bin/sleep")
        for digest in [nil, Guard.sha256(Data()), String(repeating: "0", count: 64)] {
            XCTAssertEqual(violation { _ = try Guard.trustedRecoveryFixture(appURL: standIn.app, recordedCDHash: standIn.cdhash,
                                                                          recordedHelperDigest: digest) },
                           .invalidFixtureBundle)
        }
    }

    func testPreparedFixtureIsTrustedOnlyWithItsRecordedHashAndEmbeddedHelper() throws {
        let prepared = try prepared()
        let trusted = try Guard.trustedRecoveryFixture(appURL: prepared.app, recordedCDHash: prepared.cdhash,
                                                       recordedHelperDigest: prepared.helperDigest)
        XCTAssertEqual(trusted.cdhash, prepared.cdhash)
        XCTAssertEqual(trusted.cdhash, try Guard.signedBundleCDHash(prepared.app))
        XCTAssertEqual(trusted.path, Guard.canonicalPath(for: prepared.app))
        XCTAssertTrue(trusted.bundleIdentifier.hasPrefix(Guard.fixtureIdentifierPrefix))
        XCTAssertEqual(trusted.executable.lastPathComponent, "SsyncMacApp")
        // The helper it will run is inside the signed executable; no helper file exists to be swapped.
        let embedded = try XCTUnwrap(try Guard.embeddedHelper(in: trusted.executable))
        XCTAssertEqual(Guard.sha256(embedded), prepared.helperDigest)
        XCTAssertTrue(String(decoding: embedded, as: UTF8.self).contains("recovery-fixture-root"))
        XCTAssertTrue(Guard.isAbsent(prepared.app.appendingPathComponent("Contents/Resources")))
        // Any other recorded helper, or none, is refused; so is any other recorded code directory.
        let otherDigest = String(prepared.helperDigest.dropLast()) + (prepared.helperDigest.hasSuffix("0") ? "1" : "0")
        for digest in [nil, "", otherDigest, Guard.sha256(Data())] {
            XCTAssertEqual(violation { _ = try Guard.trustedRecoveryFixture(appURL: prepared.app, recordedCDHash: prepared.cdhash,
                                                                          recordedHelperDigest: digest) },
                           .embeddedHelperMismatch, String(describing: digest))
        }
        let otherHash = String(prepared.cdhash.dropLast()) + (prepared.cdhash.hasSuffix("0") ? "1" : "0")
        XCTAssertEqual(violation { _ = try Guard.trustedRecoveryFixture(appURL: prepared.app, recordedCDHash: otherHash,
                                                                      recordedHelperDigest: prepared.helperDigest) },
                       .signatureMismatch)
        // The fixture links none of the frameworks only the shipping app links, and none of its names.
        let shipping = prepared.root.appendingPathComponent("shipping-build/release/SsyncMacApp")
        let shippingLinks = try Guard.linkedLibraries(of: shipping)
        for framework in Guard.queueIsolationFrameworks {
            XCTAssertFalse(try Guard.linkedLibraries(of: trusted.executable).contains { $0.contains(framework) }, framework)
            XCTAssertTrue(shippingLinks.contains { $0.contains(framework) }, framework)
        }
        XCTAssertTrue(Guard.isFixtureBinary(try Data(contentsOf: trusted.executable), kind: .recovery))
        XCTAssertFalse(Guard.isFixtureBinary(try Data(contentsOf: trusted.executable), kind: .queue))
        XCTAssertFalse(Guard.isFixtureBinary(try Data(contentsOf: shipping), kind: .recovery))
        XCTAssertNil(try Guard.embeddedHelper(in: shipping))
    }

    func testOtherBuildsSignedIntoTheRecoveryBundleAreRefusedWithTheirOwnHashRecorded() throws {
        let prepared = try prepared()
        // The standard release executable: it links the shipping-only frameworks.
        let shipping = try preparedRoot(
            executable: prepared.root.appendingPathComponent("shipping-build/release/SsyncMacApp").path, thin: false)
        XCTAssertEqual(violation { _ = try Guard.trustedRecoveryFixture(appURL: shipping.app, recordedCDHash: shipping.cdhash,
                                                                      recordedHelperDigest: prepared.helperDigest) },
                       .shippingBinary)
        // The Queue fixture: credential-free too, but not this fixture, whatever helper digest is named.
        guard let queueRoot = ProcessInfo.processInfo.environment["SSYNC_QUEUE_HEADLESS_PROOF_ROOT"] else { return }
        let queueExecutable = URL(fileURLWithPath: queueRoot, isDirectory: true)
            .appendingPathComponent(Guard.Kind.queue.bundleName).appendingPathComponent(Guard.executableSubpath)
        let queue = try preparedRoot(executable: queueExecutable.path, thin: false)
        let queueHelper = Guard.sha256(try XCTUnwrap(try Guard.embeddedHelper(in: queueExecutable)))
        for digest in [prepared.helperDigest, queueHelper] {
            XCTAssertEqual(violation { _ = try Guard.trustedRecoveryFixture(appURL: queue.app, recordedCDHash: queue.cdhash,
                                                                          recordedHelperDigest: digest) },
                           .invalidFixtureBundle)
        }
    }

    func testRenamedShippingBinaryIsRefusedBeforeSpawnEvenWithItsOwnHashRecorded() throws {
        let shipping = try preparedRoot(executable: "/usr/bin/nc")
        let fixture = try preparedRoot(executable: "/bin/sleep")
        let executable = try realPath(shipping.app.appendingPathComponent(Guard.executableSubpath))
        XCTAssertTrue(try Guard.linkedLibraries(of: shipping.app.appendingPathComponent(Guard.executableSubpath))
            .contains { $0.contains("/Network.framework/") })
        for recorded in [shipping.cdhash, fixture.cdhash] {
            XCTAssertEqual(violation { _ = try Guard.trustedRecoveryFixture(appURL: shipping.app, recordedCDHash: recorded,
                                                                          recordedHelperDigest: nil) },
                           .shippingBinary)
        }
        XCTAssertEqual(Guard.pids(executing: executable), [], "nothing was started")
    }

    func testBundleNotMatchingTheRecordedPreparationIsRefused() throws {
        let fixture = try preparedRoot(executable: "/bin/sleep")
        let other = try preparedRoot(executable: "/bin/sleep")
        XCTAssertNotEqual(fixture.cdhash, other.cdhash, "Each preparation has its own identity")
        XCTAssertEqual(violation { _ = try Guard.trustedRecoveryFixture(appURL: fixture.app, recordedCDHash: other.cdhash,
                                                                      recordedHelperDigest: nil) },
                       .signatureMismatch)

        // A helper file in the bundle is not how the fixture runs its helper: refused outright.
        let helper = try preparedRoot(executable: "/bin/sleep")
        let resources = helper.app.appendingPathComponent("Contents/Resources")
        try FileManager.default.createDirectory(at: resources, withIntermediateDirectories: false)
        try Data("#!/bin/sh\nexit 0\n".utf8).write(to: resources.appendingPathComponent(Guard.Kind.recovery.helperName))
        XCTAssertEqual(violation { _ = try Guard.trustedRecoveryFixture(appURL: helper.app, recordedCDHash: helper.cdhash,
                                                                      recordedHelperDigest: nil) },
                       .invalidFixtureBundle)
        let plist = try preparedRoot(executable: "/bin/sleep")
        let plistURL = plist.app.appendingPathComponent("Contents/Info.plist")
        let edited = try String(contentsOf: plistURL, encoding: .utf8).replacingOccurrences(of: "sSync Recovery Fixture",
                                                                                             with: "sSync Recovery Fixturf")
        try edited.write(to: plistURL, atomically: true, encoding: .utf8)
        let swapped = try preparedRoot(executable: "/bin/sleep")
        let binary = swapped.app.appendingPathComponent(Guard.executableSubpath)
        try FileManager.default.removeItem(at: binary)
        try FileManager.default.copyItem(at: try signedThinCopy(of: "/bin/sleep", in: try scratch(), name: "sleep"), to: binary)
        let unsigned = try preparedRoot(executable: "/bin/sleep")
        try run("/usr/bin/codesign", ["--remove-signature", unsigned.app.path])
        for tampered in [plist, swapped, unsigned] {
            XCTAssertEqual(violation { _ = try Guard.trustedRecoveryFixture(appURL: tampered.app, recordedCDHash: tampered.cdhash,
                                                                          recordedHelperDigest: nil) },
                           .signatureMismatch, tampered.app.path)
        }
    }

    func testOnlyThinMachOExecutablesAreInspectedAndAccepted() throws {
        let dir = try scratch()
        let text = dir.appendingPathComponent("text")
        try Data("#!/bin/sh\n".utf8).write(to: text)
        for path in [URL(fileURLWithPath: "/bin/sleep"), text, dir.appendingPathComponent("missing")] {
            XCTAssertEqual(violation { _ = try Guard.linkedLibraries(of: path) }, .unexpectedExecutableFormat, path.path)
        }
        let sleep = try Guard.linkedLibraries(of: try signedThinCopy(of: "/bin/sleep", in: dir, name: "sleep"))
        XCTAssertTrue(sleep.contains("/usr/lib/libSystem.B.dylib"), "\(sleep)")
        XCTAssertFalse(sleep.contains { $0.contains("/Network.framework/") })
        let truncated = dir.appendingPathComponent("truncated")
        try Data(try Data(contentsOf: dir.appendingPathComponent("sleep")).prefix(64)).write(to: truncated)
        XCTAssertEqual(violation { _ = try Guard.linkedLibraries(of: truncated) }, .unexpectedExecutableFormat)
    }

    @MainActor
    func testChildFailingImageVerificationIsKilledBeforeItRuns() throws {
        let marker = try scratch().appendingPathComponent("ran")
        var verified: pid_t = 0
        XCTAssertThrowsError(try FixtureChild(executable: URL(fileURLWithPath: "/bin/sh"),
                                              arguments: ["-c", "touch \"$0\"", marker.path], environment: [:]) { pid in
            verified = pid
            XCTAssertEqual(Guard.kernelIdentity(of: pid)?.isZombie, false)
            try Guard.requireRunningImage(pid: pid, cdhash: String(repeating: "0", count: 40))
        }) { XCTAssertEqual($0 as? Guard.Violation, .runningImageMismatch(verified)) }
        XCTAssertGreaterThan(verified, 0)
        XCTAssertEqual(waitpid(verified, nil, WNOHANG), -1, "already reaped")
        Thread.sleep(forTimeInterval: 0.3)
        XCTAssertFalse(FileManager.default.fileExists(atPath: marker.path), "the refused image never executed")
    }

    @MainActor
    func testChildMatchingTheRecordedImageIsResumed() throws {
        let sleep = try signedThinCopy(of: "/bin/sleep", in: try scratch(), name: "sleep")
        let expected = try cdhash(of: sleep)
        var checked = false
        let child = try FixtureChild(executable: sleep, arguments: ["0"], environment: [:]) { pid in
            try Guard.requireRunningImage(pid: pid, cdhash: expected)
            checked = true
        }
        addTeardownBlock { @MainActor in try child.stop() }
        XCTAssertTrue(checked)
        let deadline = ProcessInfo.processInfo.systemUptime + 5
        while child.isLive(), ProcessInfo.processInfo.systemUptime < deadline { Thread.sleep(forTimeInterval: 0.02) }
        XCTAssertFalse(child.isLive(), "resumed and ran to completion")
    }

    @MainActor
    func testKernelScanIsFreshWithoutAnyRunLoopTurnAndOverridesAStaleListing() throws {
        let sleep = try signedThinCopy(of: "/bin/sleep", in: try scratch(), name: "SsyncMacApp")
        let path = try realPath(sleep)
        XCTAssertEqual(Guard.canonicalPath(for: sleep), path, "owned paths use the kernel's spelling")
        XCTAssertEqual(Guard.pids(executing: path), [])
        let first = try FixtureChild(executable: sleep, arguments: ["60"], environment: [:])
        addTeardownBlock { @MainActor in try first.stop() }
        let second = try FixtureChild(executable: sleep, arguments: ["60"], environment: [:])
        addTeardownBlock { @MainActor in try second.stop() }
        let a = try XCTUnwrap(first.pid), b = try XCTUnwrap(second.pid)
        XCTAssertEqual(Guard.pids(executing: path), [a, b].sorted())
        let start = try XCTUnwrap(Guard.kernelIdentity(of: a))
        let owned = Guard.Owned(pid: a, start: start, path: "/r/sSync Recovery Fixture.app", bundleIdentifier: "x")
        let staleListing = [Guard.Instance(pid: a, path: owned.path, bundleIdentifier: "x", isTerminated: false)]
        XCTAssertEqual(violation { try Guard.requireLiveUnique(owned, .init(kernel: start, running: staleListing,
                                                                            executing: Guard.pids(executing: path))) },
                       .notUnique([a, b].sorted()))
        XCTAssertEqual(violation { try Guard.requireLiveUnique(owned, .init(kernel: start, running: staleListing,
                                                                            executing: nil)) }, .processScanFailed)
        XCTAssertEqual(violation { try Guard.requireNotRunning(path: owned.path, bundleIdentifier: "x", running: [],
                                                               executing: Guard.pids(executing: path)) },
                       .alreadyRunning([a, b].sorted()))
        XCTAssertEqual(violation { try Guard.requireNotRunning(path: owned.path, bundleIdentifier: "x", running: [],
                                                               executing: nil) }, .processScanFailed)
        try second.stop()
        XCTAssertEqual(Guard.pids(executing: path), [a])
        try Guard.requireLiveUnique(owned, .init(kernel: start, running: staleListing, executing: Guard.pids(executing: path)))
    }

    @MainActor
    func testWorkspaceReadsFirstServicePendingMainThreadDeliveries() {
        var dispatched = false, performed = false
        DispatchQueue.main.async { dispatched = true }
        RunLoop.main.perform { performed = true }
        XCTAssertFalse(dispatched || performed)
        _ = OwnedFixture.runningApplications()
        XCTAssertTrue(dispatched)
        XCTAssertTrue(performed)
    }

    func testPointerAndKeyboardInputMustReachTheOwnedPID() throws {
        let owned = Guard.Owned(pid: 41, start: .init(startSeconds: 1, startMicroseconds: 0, isZombie: false),
                                path: "/r/sSync Recovery Fixture.app", bundleIdentifier: "x")
        let menuBar = Guard.Window(pid: 9, layer: 25, alpha: 1, bounds: CGRect(x: 0, y: 0, width: 1000, height: 24))
        let overlay = Guard.Window(pid: 8, layer: 0, alpha: 0, bounds: CGRect(x: 0, y: 0, width: 1000, height: 800))
        let fixture = Guard.Window(pid: 41, layer: 0, alpha: 1, bounds: CGRect(x: 100, y: 100, width: 400, height: 300))
        let other = Guard.Window(pid: 7, layer: 0, alpha: 1, bounds: CGRect(x: 300, y: 200, width: 400, height: 300))
        let desktop = Guard.Window(pid: 6, layer: -2147483623, alpha: 1, bounds: CGRect(x: 0, y: 0, width: 1000, height: 800))
        let front = [menuBar, overlay, fixture, other, desktop]
        try Guard.requireInputOwner(Guard.pointerOwner(at: CGPoint(x: 150, y: 150), windows: front), owned: owned)
        try Guard.requireInputOwner(Guard.pointerOwner(at: CGPoint(x: 350, y: 250), windows: front), owned: owned)
        try Guard.requireInputOwner(Guard.keyboardOwner(windows: front), owned: owned)
        let behind = [menuBar, other, fixture, desktop]
        XCTAssertEqual(violation { try Guard.requireInputOwner(Guard.pointerOwner(at: CGPoint(x: 350, y: 250), windows: behind),
                                                               owned: owned) }, .inputNotOwned(owner: 7))
        XCTAssertEqual(violation { try Guard.requireInputOwner(Guard.keyboardOwner(windows: behind), owned: owned) },
                       .inputNotOwned(owner: 7))
        XCTAssertEqual(violation { try Guard.requireInputOwner(Guard.pointerOwner(at: CGPoint(x: 10, y: 10), windows: front),
                                                               owned: owned) }, .inputNotOwned(owner: 9))
        XCTAssertEqual(violation { try Guard.requireInputOwner(Guard.pointerOwner(at: CGPoint(x: 950, y: 750), windows: [fixture]),
                                                               owned: owned) }, .inputNotOwned(owner: nil))
        XCTAssertEqual(violation { try Guard.requireInputOwner(Guard.keyboardOwner(windows: [menuBar, desktop]), owned: owned) },
                       .inputNotOwned(owner: nil))
    }
}
