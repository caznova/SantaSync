import Foundation
import SsyncMacCore

private func emit(_ fields: [String: Any]) {
    let data = try! JSONSerialization.data(withJSONObject: fields, options: [.sortedKeys, .fragmentsAllowed])
    FileHandle.standardOutput.write(data + Data([0x0a]))
}

private final class EmptyStore: SessionKeyStore, Sendable {
    var biometryStatus: BiometryStatus { .unavailable }
    func hasUsableSession() -> Bool { false }
    func save(sessionKeyB64: String) throws { fatalError("unexpected session save") }
    func load(reason: String) async throws -> String? { fatalError("unexpected session load") }
    func eraseAndMarkLocked() -> SessionEraseOutcome { fatalError("unexpected session erase") }
}

/// Exercises the same VaultViewModel setup methods used by SetupView, through the
/// real DaemonClient/helper. It emits labels/methods only, never URL/token/password.
@main private struct SetupCooldownProbe {
    @MainActor static func main() async throws {
        let env = ProcessInfo.processInfo.environment
        let url = try required("SSYNC_SETUP_URL", env)
        let token = try required("SSYNC_SETUP_TOKEN", env)
        let otherToken = try required("SSYNC_SETUP_OTHER_TOKEN", env)
        let otherURL = try required("SSYNC_SETUP_OTHER_URL", env)
        let scenario = try required("SSYNC_SETUP_SCENARIO", env)
        let state = URL(fileURLWithPath: try required("SSYNC_SETUP_STATE", env))
        let client = DaemonClient(stateDirectory: state)
        let transport = RecordingTransport(client)
        let suite = "setup-cooldown-\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suite)!
        defer { defaults.removePersistentDomain(forName: suite) }
        let vm = VaultViewModel(transport: transport, sessionStore: EmptyStore(), preferences: AppPreferences(defaults: defaults))
        await vm.start()

        func act(_ label: String, _ kind: String, _ endpoint: String, _ bearer: String) async {
            while vm.currentError != nil { vm.dismissError() }
            transport.label = label
            emit(["event": "begin", "label": label])
            if kind == "create" {
                await vm.createVault(url: endpoint, token: bearer, deviceName: "gate", password: "synthetic-only-password")
            } else {
                await vm.joinVault(url: endpoint, token: bearer, deviceName: "gate", password: "synthetic-only-password")
            }
            let error = vm.currentError ?? ""
            emit(["event": "end", "label": label,
                  "rateLimited": error.contains("rate limiting requests"),
                  "setup": vm.screen == .setup,
                  "notConfigured": vm.vaultState == .notConfigured,
                  "busy": vm.isBusy])
        }

        try await client.start()
        emit(["event": "started"])
        if scenario == "forward" {
            await act("first", "join", url, token)
            await act("sameJoin", "join", url, token)
            await act("sameCreate", "create", url, token)
            await act("otherBearer", "join", url, otherToken)
            await act("otherEndpoint", "join", otherURL, token)
            await act("slashJoin", "join", url + "/", token)
            await act("v1Create", "create", url + "/v1", token)
            emit(["event": "idle"])
            try await Task.sleep(for: .milliseconds(1150))
            await act("eligible", "join", url, token)
        } else {
            await act("first", "create", url, token)
            await act("sameJoin", "join", url, token)
            await act("slashJoin", "join", url + "/", token)
        }
        try await client.lockAndShutdown(timeout: 5)
        emit(["event": "shutdown", "stopped": !client.isRunning])
    }

    private static func required(_ key: String, _ env: [String: String]) throws -> String {
        guard let value = env[key], !value.isEmpty else {
            throw DaemonError(code: .invalidArgument, message: "missing gate configuration")
        }
        return value
    }
}

private final class RecordingTransport: DaemonTransport, @unchecked Sendable {
    private let client: DaemonClient
    private let lock = NSLock()
    private var currentLabel = ""
    var label: String {
        get { lock.lock(); defer { lock.unlock() }; return currentLabel }
        set { lock.lock(); currentLabel = newValue; lock.unlock() }
    }

    init(_ client: DaemonClient) { self.client = client }
    func start() async throws { try await client.start() }
    func setEventHandler(_ handler: @escaping @Sendable (DaemonEvent) -> Void) { client.setEventHandler(handler) }
    func setTerminationHandler(_ handler: @escaping @Sendable (String) -> Void) { client.setTerminationHandler(handler) }
    func stop() { client.stop() }
    func send(_ request: DaemonRequest) async throws -> Data {
        let method: String
        switch request {
        case .configureAndJoin: method = "join"
        case .initVault: method = "create"
        case .probeServer: method = "probe"
        default: method = "other"
        }
        if method != "other" { emit(["event": "ipc", "label": label, "method": method]) }
        return try await client.send(request)
    }
}
