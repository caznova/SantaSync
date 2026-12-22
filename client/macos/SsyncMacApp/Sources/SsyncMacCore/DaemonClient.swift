import Foundation
import Synchronization

/// Finds the `ssync-mac-daemon` executable.
public struct DaemonLocator: Sendable {
    public static let executableName = "ssync-mac-daemon"
    public static let environmentKey = "SSYNC_MAC_DAEMON"

    public var environment: [String: String]
    public var bundleURL: URL
    public var currentDirectory: URL
    public var isExecutable: @Sendable (URL) -> Bool

    public init(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        bundleURL: URL = Bundle.main.bundleURL,
        currentDirectory: URL = URL(fileURLWithPath: FileManager.default.currentDirectoryPath),
        isExecutable: @escaping @Sendable (URL) -> Bool = { FileManager.default.isExecutableFile(atPath: $0.path) }
    ) {
        self.environment = environment
        self.bundleURL = bundleURL
        self.currentDirectory = currentDirectory
        self.isExecutable = isExecutable
    }

    /// The only helper a shipping (Release) build will ever run: the one inside its own app bundle.
    public static func bundledHelper(in bundleURL: URL) -> URL {
        bundleURL.appendingPathComponent("Contents/MacOS/\(Self.executableName)")
    }

    /// True when `url`'s fully resolved path stays inside the fully resolved bundle directory,
    /// so a symlink at the helper's path cannot redirect execution outside the app bundle.
    public static func resolvesInsideBundle(_ url: URL, bundleURL: URL) -> Bool {
        var bundleRoot = bundleURL.resolvingSymlinksInPath().standardizedFileURL.path
        if !bundleRoot.hasSuffix("/") { bundleRoot += "/" }
        return url.resolvingSymlinksInPath().standardizedFileURL.path.hasPrefix(bundleRoot)
    }

    /// Candidates in order: `$SSYNC_MAC_DAEMON` (development builds only), inside the app bundle,
    /// then development build outputs (development builds only). Shipping builds list and accept
    /// only the bundled helper.
    public var candidates: [URL] {
        var list: [URL] = []
        #if DEBUG
        if let env = environment[Self.environmentKey], !env.isEmpty {
            list.append(URL(fileURLWithPath: (env as NSString).expandingTildeInPath))
        }
        #endif
        list.append(Self.bundledHelper(in: bundleURL))
        #if DEBUG
        // `swift run` puts the executable in macos/SsyncMacApp/.build/<cfg>/; the cargo workspace in macos/.
        let bases = [currentDirectory, bundleURL.deletingLastPathComponent()]
        for base in bases {
            for rel in ["../target/release", "../target/debug", "target/release", "target/debug"] {
                list.append(base.appendingPathComponent(rel).appendingPathComponent(Self.executableName).standardized)
            }
        }
        #endif
        var seen = Set<String>()
        return list.filter { seen.insert($0.path).inserted }
    }

    public func locate() -> URL? {
        #if DEBUG
        if let env = environment[Self.environmentKey], !env.isEmpty {
            // An explicit override is used even if missing, so the error names it.
            return URL(fileURLWithPath: (env as NSString).expandingTildeInPath)
        }
        return candidates.first(where: isExecutable)
        #else
        // Shipping: only the helper inside this app bundle — never an environment override, a
        // relative development path, or a path that escapes the bundle through a symlink.
        let exe = Self.bundledHelper(in: bundleURL)
        guard isExecutable(exe), Self.resolvesInsideBundle(exe, bundleURL: bundleURL) else { return nil }
        return exe
        #endif
    }

    public static var defaultStateDirectory: URL {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first!
            .appendingPathComponent("sSync", isDirectory: true)
    }
}

/// Runs `ssync-mac-daemon --state-dir <dir>` and talks NDJSON JSON-RPC over its stdin/stdout.
public final class DaemonClient: DaemonTransport, @unchecked Sendable {
    // @unchecked: every mutable field lives in `state`, guarded by a Mutex; `Process`/`Pipe` are only
    // touched while holding it or after being moved out of it.

    private struct State {
        var process: Process?
        var stdin: FileHandle?
        var nextID: UInt64 = 1
        var pending: [UInt64: CheckedContinuation<Data, any Error>] = [:]
        var lines = LineBuffer()
        var eventHandler: (@Sendable (DaemonEvent) -> Void)?
        var terminationHandler: (@Sendable (String) -> Void)?
        var stopping = false
        var generation: UUID?
        var stdoutAtEOF = false
        var processExited = false
        var exitStatus: Int32?
        var activeDirectory: URL?
    }

    private let state = Mutex(State())
    private let locator: DaemonLocator
    public let baseStateDirectory: URL
    public var stateDirectory: URL {
        state.withLock { $0.activeDirectory } ?? baseStateDirectory
    }

    public static func slotStateDirectory(base: URL, slotID: String) -> URL {
        guard slotID != HostInstanceSlot.defaultID, HostInstanceSlot.isValidSlotID(slotID) else {
            return base
        }
        let parent = base.deletingLastPathComponent()
        let stem = base.lastPathComponent.isEmpty ? "sSync" : base.lastPathComponent
        return parent
            .appendingPathComponent("\(stem)-instances", isDirectory: true)
            .appendingPathComponent(slotID, isDirectory: true)
    }
    #if SSYNC_QUEUE_UI_FIXTURE || SSYNC_RECOVERY_UI_FIXTURE
    /// The synthetic helper's source, read from this executable's own signed image. A UI fixture
    /// build runs nothing else: no helper is ever located by path or by environment.
    private let embeddedHelperSource: String?
    #endif
    private let writeQueue = DispatchQueue(label: "io.acaz.ssync.mac.daemon.write")

    public init(
        locator: DaemonLocator = DaemonLocator(),
        stateDirectory: URL = DaemonLocator.defaultStateDirectory,
        initialSlotID: String = HostInstanceSlot.defaultID
    ) {
        self.locator = locator
        self.baseStateDirectory = stateDirectory
        let resolvedDir = Self.slotStateDirectory(base: stateDirectory, slotID: initialSlotID)
        state.withLock { $0.activeDirectory = resolvedDir }
        #if SSYNC_QUEUE_UI_FIXTURE || SSYNC_RECOVERY_UI_FIXTURE
        embeddedHelperSource = nil
        #endif
        // A write to a helper that just exited must fail with EPIPE, not kill the app.
        signal(SIGPIPE, SIG_IGN)
    }

    #if SSYNC_QUEUE_UI_FIXTURE || SSYNC_RECOVERY_UI_FIXTURE
    public init(embeddedHelperSource: String, stateDirectory: URL) {
        locator = DaemonLocator(environment: [:])
        self.baseStateDirectory = stateDirectory
        state.withLock { $0.activeDirectory = stateDirectory }
        self.embeddedHelperSource = embeddedHelperSource
        signal(SIGPIPE, SIG_IGN)
    }
    #endif

    deinit { stop() }

    public var isRunning: Bool { state.withLock { $0.process?.isRunning ?? false } }

    var processIdentifierForTesting: Int32? { state.withLock { $0.process?.processIdentifier } }

    public func setEventHandler(_ handler: @escaping @Sendable (DaemonEvent) -> Void) {
        state.withLock { $0.eventHandler = handler }
    }

    public func setTerminationHandler(_ handler: @escaping @Sendable (String) -> Void) {
        state.withLock { $0.terminationHandler = handler }
    }

    public func start() async throws {
        try startSync()
    }

    private func startSync() throws {
        if isRunning { return }
        let isDrainingExitedProcess = state.withLock { s in
            s.process != nil && !(s.processExited && s.stdoutAtEOF)
        }
        guard !isDrainingExitedProcess else {
            throw DaemonError.disconnected("The sSync helper is exiting; wait for its replies to drain.")
        }
        #if SSYNC_QUEUE_UI_FIXTURE || SSYNC_RECOVERY_UI_FIXTURE
        // The helper that runs is the text embedded in the verified image, handed to the system
        // interpreter as its program (`-I`: no environment or user site can redirect its imports).
        // No file of the bundle is opened to start it, so none can be swapped after verification.
        guard let source = embeddedHelperSource, !source.isEmpty else {
            throw DaemonError(code: .notFound, message: "A UI fixture build runs only its embedded helper.")
        }
        let exe = URL(fileURLWithPath: "/usr/bin/python3")
        let leadingArguments = ["-I", "-c", source]
        #else
        guard let exe = locator.locate() else {
            #if DEBUG
            throw DaemonError(
                code: .notFound,
                message: "Cannot find \(DaemonLocator.executableName). Set \(DaemonLocator.environmentKey) to the path of a built helper or rebuild the app.")
            #else
            throw DaemonError(
                code: .notFound,
                message: "The app bundle is missing a usable \(DaemonLocator.executableName) helper. Reinstall the app.")
            #endif
        }
        guard FileManager.default.isExecutableFile(atPath: exe.path) else {
            throw DaemonError(code: .notFound, message: "\(exe.path) is not an executable file.")
        }
        let leadingArguments: [String] = []
        #endif
        let activeDir = stateDirectory
        try FileManager.default.createDirectory(
            at: activeDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])

        let process = Process()
        process.executableURL = exe
        process.arguments = leadingArguments + ["--state-dir", activeDir.path]
        let inPipe = Pipe()
        let outPipe = Pipe()
        process.standardInput = inPipe
        process.standardOutput = outPipe
        // The helper's stderr goes to ours (Console); it must never contain secrets.
        process.standardError = FileHandle.standardError

        let generation = UUID()
        outPipe.fileHandleForReading.readabilityHandler = { [weak self] handle in
            let chunk = handle.availableData
            guard let self else { return }
            if chunk.isEmpty {
                handle.readabilityHandler = nil
                self.stdoutClosed(generation: generation)
                return
            }
            self.consume(chunk, generation: generation)
        }
        process.terminationHandler = { [weak self] proc in
            self?.processExited(status: proc.terminationStatus, generation: generation)
        }

        state.withLock {
            $0.process = process
            $0.stdin = inPipe.fileHandleForWriting
            $0.stopping = false
            $0.lines = LineBuffer()
            $0.generation = generation
            $0.stdoutAtEOF = false
            $0.processExited = false
            $0.exitStatus = nil
        }
        do {
            try process.run()
        } catch {
            state.withLock { s in
                guard s.generation == generation else { return }
                s.process = nil
                s.stdin = nil
                s.generation = nil
            }
            throw error
        }
    }

    public func send(_ request: DaemonRequest) async throws -> Data {
        if !isRunning { try startSync() }
        return try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Data, any Error>) in
            let prepared: (FileHandle, Data, UInt64)? = state.withLock { s in
                guard let stdin = s.stdin, s.process?.isRunning == true else { return nil }
                let id = s.nextID
                s.nextID &+= 1
                guard let line = try? NDJSONCodec.encodeRequest(id: id, request) else { return nil }
                s.pending[id] = cont
                return (stdin, line, id)
            }
            guard let (stdin, line, id) = prepared else {
                cont.resume(throwing: DaemonError.disconnected())
                return
            }
            writeQueue.async { [weak self] in
                do {
                    try stdin.write(contentsOf: line)
                } catch {
                    let c = self?.state.withLock { $0.pending.removeValue(forKey: id) }
                    c?.resume(throwing: DaemonError.disconnected("Cannot write to the sSync helper."))
                }
            }
        }
    }

    private func consume(_ chunk: Data, generation: UUID) {
        let lines = state.withLock { s -> [Data] in
            guard s.generation == generation else { return [] }
            return s.lines.append(chunk)
        }
        for line in lines {
            guard let message = try? NDJSONCodec.decodeLine(line) else { continue }
            switch message {
            case .response(let id, let result):
                let cont = state.withLock { $0.pending.removeValue(forKey: id) }
                switch result {
                case .success(let data): cont?.resume(returning: data)
                case .failure(let error): cont?.resume(throwing: error)
                }
            case .event(let event):
                let handler = state.withLock { $0.eventHandler }
                handler?(event)
            }
        }
    }

    private func processExited(status: Int32, generation: UUID) {
        // Process termination can race bytes already buffered on stdout. Do not fail
        // pending RPCs or notify clients until the matching pipe reaches EOF and drains.
        let (handler, pending) = state.withLock { s -> ((@Sendable (String) -> Void)?, [UInt64: CheckedContinuation<Data, any Error>]) in
            guard s.generation == generation else { return (nil, [:]) }
            s.processExited = true
            s.exitStatus = status
            s.stdin = nil
            guard s.stdoutAtEOF else { return (nil, [:]) }
            s.process = nil
            let p = s.pending
            s.pending.removeAll()
            return (s.stopping ? nil : s.terminationHandler, p)
        }
        for (_, continuation) in pending {
            continuation.resume(throwing: DaemonError.disconnected("The sSync helper exited before replying."))
        }
        if let handler { handler("The sSync helper exited (status \(status)).") }
    }

    private func stdoutClosed(generation: UUID) {
        let (pending, handler, status) = state.withLock { s -> ([UInt64: CheckedContinuation<Data, any Error>], (@Sendable (String) -> Void)?, Int32?) in
            guard s.generation == generation else { return ([:], nil, nil) }
            s.stdoutAtEOF = true
            guard s.processExited else { return ([:], nil, nil) }
            s.process = nil
            s.stdin = nil
            let p = s.pending
            s.pending.removeAll()
            return (p, s.stopping ? nil : s.terminationHandler, s.exitStatus)
        }
        let err = DaemonError.disconnected("The sSync helper exited before replying.")
        for (_, continuation) in pending { continuation.resume(throwing: err) }
        if let handler, let status { handler("The sSync helper exited (status \(status)).") }
    }

    /// Switches the locked helper to `slotID`'s isolated state directory.
    public func switchInstanceSlot(_ slotID: String) async throws {
        guard HostInstanceSlot.isValidSlotID(slotID) else {
            throw DaemonError(code: .invalidArgument, message: "Invalid vault instance identifier.")
        }
        let targetDir = Self.slotStateDirectory(base: baseStateDirectory, slotID: slotID)
        let currentDir = stateDirectory
        if currentDir.standardizedFileURL == targetDir.standardizedFileURL && isRunning {
            return
        }
        let oldProcess: Process? = state.withLock { s in
            s.stopping = true
            let proc = s.process
            let pend = s.pending
            s.pending.removeAll()
            s.process = nil
            try? s.stdin?.close()
            s.stdin = nil
            s.generation = nil
            s.processExited = true
            s.stdoutAtEOF = true
            s.activeDirectory = targetDir
            for (_, c) in pend { c.resume(throwing: DaemonError.disconnected()) }
            return proc
        }
        if let oldProcess, oldProcess.isRunning {
            oldProcess.terminate()
            oldProcess.waitUntilExit()
        }
        try startSync()
    }

    /// Kills the helper without talking to it.
    public func stop() {
        let (process, pending) = state.withLock { s in
            s.stopping = true
            let p = s.process
            let pend = s.pending
            s.pending.removeAll()
            s.process = nil
            try? s.stdin?.close()
            s.stdin = nil
            return (p, pend)
        }
        for (_, c) in pending { c.resume(throwing: DaemonError.disconnected()) }
        if let process, process.isRunning { process.terminate() }
    }

    /// Safe app-termination protocol. A Busy refusal leaves the daemon's in-memory VFS stage alive;
    /// wait for its stated floor and retry lock once. Shutdown is sent only after lock is acknowledged.
    /// Any unconfirmed result throws and deliberately leaves the helper running for recovery.
    public func lockAndShutdown(timeout: TimeInterval = 5) async throws {
        guard isRunning else { return }
        _ = try await lockRetryingUploadBusy()
        try Task.checkCancellation()

        state.withLock { $0.stopping = true }
        do {
            _ = try await shutdown()
        } catch {
            state.withLock { $0.stopping = false }
            throw error
        }
        let deadline = Date().addingTimeInterval(timeout)
        while isRunning && Date() < deadline {
            try await Task.sleep(for: .milliseconds(20))
        }
        guard !isRunning else {
            throw DaemonError(code: .internal, message: "The helper acknowledged shutdown but did not exit; it was left running safely.")
        }
    }
}

// MARK: - Device pairing, registry & configured sync folders

extension DaemonTransport {
    /// Renders a pairing QR from the server's pairing (never carries vault secrets).
    public func createDevicePairing(
        nameHint: String?, role: String = "rw", ttlSeconds: UInt32 = 300
    ) async throws -> DevicePairingQr {
        try await call(.createDevicePairing(nameHint: nameHint, role: role, ttlSeconds: ttlSeconds))
    }

    /// Claims the per-device token from an `ssync://pair?…` link and configures the vault endpoint.
    public func joinWithPairingUri(pairingUri: String, deviceName: String) async throws -> JoinPairingResult {
        try await call(.joinWithPairingUri(pairingUri: pairingUri, deviceName: deviceName))
    }

    public func listDevices() async throws -> DeviceListResult { try await call(.listDevices) }

    public func revokeDevice(deviceID: String) async throws -> OkResult {
        try await call(.revokeDevice(deviceID: deviceID))
    }

    public func listSyncFolders() async throws -> SyncFolderListResult { try await call(.listSyncFolders) }

    public func upsertSyncFolder(_ folder: SyncFolderInfo) async throws -> OkResult {
        try await call(.upsertSyncFolder(
            id: folder.id, localPath: folder.localPath, remotePath: folder.remotePath,
            twoWay: folder.twoWay, intervalSecs: folder.intervalSecs, enabled: folder.enabled))
    }

    public func removeSyncFolder(id: String) async throws -> OkResult {
        try await call(.removeSyncFolder(id: id))
    }

    public func setSyncFolderEnabled(id: String, enabled: Bool) async throws -> OkResult {
        try await call(.setSyncFolderEnabled(id: id, enabled: enabled))
    }

    public func runSyncFolder(id: String) async throws -> SyncFolderRunResult {
        try await call(.runSyncFolder(id: id))
    }
}
