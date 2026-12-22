import AppKit
import SsyncMacCore
import SwiftUI
import UniformTypeIdentifiers

struct SetupView: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var prefs: AppPreferences

    enum Mode: String, CaseIterable, Identifiable {
        case join = "Join Existing Vault"
        case create = "Create New Vault"
        var id: String { rawValue }
    }

    enum SetupMethod: String, CaseIterable, Identifiable {
        case manual = "Server URL + Token"
        case pairing = "Pair with Link / Code"
        var id: String { rawValue }
    }

    @State private var serverURL = (Bundle.main.object(forInfoDictionaryKey: "SSYNCDefaultServerURL") as? String)
        ?? ProcessInfo.processInfo.environment["SSYNC_DEFAULT_SERVER_URL"]
        ?? ""
    @State private var token = ""
    @State private var deviceName = Host.current().localizedName ?? "Mac"
    @State private var password = ""
    @State private var passwordConfirm = ""
    @State private var mode: Mode = .join
    @State private var setupMethod: SetupMethod = .manual
    @State private var pairingLink = ""
    @State private var insecureConfirmed = false
    @State private var showInsecureAlert = false
    @State private var pendingAction: (() -> Void)?
    /// Fast bootstrap from the server's signed checkpoint; opt-in, off by default, Join mode only.
    @State private var trustCheckpoint = false

    var body: some View {
        if let recovery = vm.pendingRecoveryKey {
            RecoveryKeyView(result: recovery)
        } else {
            form
        }
    }

    private var form: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                VStack(alignment: .leading, spacing: 1) {
                    Text("Connect this Mac").font(.title3.bold())
                    if prefs.hostInstances.count > 1 {
                        Text("Setting up \(prefs.activeInstanceAlias)")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                Spacer()
                if prefs.hostInstances.count > 1 {
                    Button("Back to Vaults") {
                        Task { await vm.cancelUnconfiguredHostInstance() }
                    }
                    .controlSize(.small)
                    .disabled(vm.isBusy)
                }
            }

            Picker("Setup method", selection: $setupMethod) {
                ForEach(SetupMethod.allCases) { Text($0.rawValue).tag($0) }
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .onChange(of: setupMethod) { _, _ in insecureConfirmed = false }

            if setupMethod == .pairing {
                LabeledField("Pairing Link") {
                    TextField("ssync://pair?u=…&c=…", text: $pairingLink)
                        .textFieldStyle(.roundedBorder)
                        .autocorrectionDisabled()
                }
                LabeledField("Device Name") {
                    TextField("My Mac", text: $deviceName)
                        .textFieldStyle(.roundedBorder)
                        .autocorrectionDisabled()
                }
                LabeledField("Vault Password") {
                    SecureField("Password", text: $password).textFieldStyle(.roundedBorder)
                }
                Text("Paste the pairing link shown on the device that shares the vault (ssync://pair?u=…&c=…). The link carries no password; this Mac claims its own device token.")
                    .font(.caption).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                Button {
                    submitPairing()
                } label: {
                    Text("Join with Pairing Link").frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.large)
                .disabled(
                    vm.isBusy || password.isEmpty
                        || pairingLink.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }

            if setupMethod == .manual {
            LabeledField("Server URL") {
                TextField("https://ssync.example.net", text: $serverURL)
                    .textFieldStyle(.roundedBorder)
                    .autocorrectionDisabled()
                    .textContentType(.URL)
                    .onChange(of: serverURL) { _, _ in insecureConfirmed = false }
                    .onSubmit { serverURL = ServerAddress.normalize(serverURL) }
            }
            if ServerAddress.isInsecure(serverURL) {
                Label("Plain HTTP: use only over a private tunnel such as Tailscale.", systemImage: "exclamationmark.shield")
                    .font(.caption)
                    .foregroundStyle(.orange)
            }
            LabeledField("Bearer Token") {
                HStack {
                    SecureField("Paste token", text: $token)
                        .textFieldStyle(.roundedBorder)
                    Button("Load Token File…", action: loadTokenFile)
                }
            }
            LabeledField("Device Name") {
                TextField("My Mac", text: $deviceName)
                    .textFieldStyle(.roundedBorder)
                    .autocorrectionDisabled()
            }

            HStack {
                Button("Test Connection") {
                    guarded {
                        let (u, t) = (serverURL, token)
                        Task { await vm.testConnection(url: u, token: t) }
                    }
                }
                .disabled(vm.isBusy || !ServerAddress.isValid(serverURL))
                if let probe = vm.probeResult {
                    Label(
                        probe.vaultInitialized ? "Vault found" : "No vault yet",
                        systemImage: probe.vaultInitialized ? "checkmark.seal.fill" : "plus.circle"
                    )
                    .font(.caption)
                    .foregroundStyle(probe.vaultInitialized ? .green : .orange)
                    .help("Server \(probe.serverVersion), protocol \(probe.protocol)")
                }
            }

            Divider()

            Picker("", selection: $mode) {
                ForEach(Mode.allCases) { Text($0.rawValue).tag($0) }
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .onChange(of: vm.probeResult) { _, probe in
                if let probe { mode = probe.vaultInitialized ? .join : .create }
            }
            .onChange(of: mode) { _, newMode in
                // Consent belongs to one join attempt in Join mode; never carried into Create.
                if newMode != .join { trustCheckpoint = false }
            }

            LabeledField(mode == .create ? "New Vault Password" : "Vault Password") {
                SecureField("Password", text: $password).textFieldStyle(.roundedBorder)
            }
            if mode == .create {
                LabeledField("Confirm Password") {
                    SecureField("Repeat password", text: $passwordConfirm).textFieldStyle(.roundedBorder)
                }
                Text("The password never leaves this Mac. You will get a recovery key to store safely.")
                    .font(.caption).foregroundStyle(.secondary)
            } else {
                FastBootstrapToggle(isOn: $trustCheckpoint)
            }

            if showInsecureAlert {
                VStack(alignment: .leading, spacing: 8) {
                    Label("Unencrypted connection", systemImage: "exclamationmark.triangle.fill")
                        .font(.callout.weight(.semibold))
                        .foregroundStyle(.orange)
                    Text(InsecureCopy.message)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                    HStack {
                        Button("Cancel") {
                            showInsecureAlert = false
                            pendingAction = nil
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                        Spacer()
                        Button(role: .destructive) {
                            showInsecureAlert = false
                            insecureConfirmed = true
                            serverURL = ServerAddress.normalize(serverURL)
                            let act = pendingAction
                            pendingAction = nil
                            act?()
                        } label: {
                            Text("Use HTTP Anyway").fontWeight(.semibold)
                        }
                        .buttonStyle(.borderedProminent)
                        .tint(.orange)
                        .controlSize(.small)
                    }
                }
                .padding(10)
                .background(Color.orange.opacity(0.1), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .strokeBorder(Color.orange.opacity(0.35), lineWidth: 1)
                )
            }

            Button {
                guarded { submit() }
            } label: {
                Text(mode == .create ? "Create Vault" : "Join Vault").frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .controlSize(.large)
            .disabled(vm.isBusy || password.isEmpty || (mode == .create && password != passwordConfirm))
            }
        }
        .onDisappear {
            // Also covers a lock switching the UI away mid-entry: no secret outlives the form.
            token = ""
            password = ""
            passwordConfirm = ""
        }
    }

    private func guarded(_ action: @escaping () -> Void) {
        if VaultViewModel.isInsecure(url: serverURL) && !insecureConfirmed {
            pendingAction = action
            showInsecureAlert = true
        } else {
            serverURL = ServerAddress.normalize(serverURL)
            action()
        }
    }

    private func submit() {
        let (u, t, d, p) = (ServerAddress.normalize(serverURL), token, deviceName, password)
        // Scrub the credential fields the moment they are captured: the async work holds its own
        // copies, and no secret keeps living in `@State` memory waiting on a server reply.
        token = ""
        password = ""
        passwordConfirm = ""
        Task {
            switch mode {
            case .create: await vm.createVault(url: u, token: t, deviceName: d, password: p)
            case .join:
                await vm.joinVault(url: u, token: t, deviceName: d, password: p, trustCheckpoint: trustCheckpoint)
            }
        }
    }

    private func loadTokenFile() {
        if let t = TokenFile.load(vm: vm) { token = t }
    }

    private func submitPairing() {
        let (link, name, p) = (pairingLink, deviceName, password)
        pairingLink = ""
        password = ""
        passwordConfirm = ""
        Task { await vm.joinVaultViaPairing(pairingUri: link, deviceName: name, password: p) }
    }
}

/// Opt-in consent for the first sync to start from the server's signed checkpoint (Join mode only).
struct FastBootstrapToggle: View {
    @Binding var isOn: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            Toggle("Fast bootstrap from signed server checkpoint", isOn: $isOn)
                .toggleStyle(.checkbox)
            Text(
                "A checkpoint is another device's signed claim about the vault's history. When on, this Mac trusts that signature and starts from the checkpoint instead of reading the whole change log. Leave it off to verify every record from the beginning."
            )
            .font(.caption)
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
        }
    }
}

/// Bounds the recovery key's lifetime in the general pasteboard. The copy is marked Concealed
/// and Transient (advisory nspasteboard.org markers: honouring them is up to each macOS version
/// and third-party tool, so they do not guarantee no sync or archiving) and is cleared
/// after 60 seconds, when `RecoveryKeyView` goes away (including a lock switching the UI away),
/// and at app termination — unless the user copied something else in the meantime (`changeCount`).
///
/// Tests drive this exact policy with a recording pasteboard, a private notification center and
/// a test-controlled delay, so they use no real clipboard, no process-wide notification and no
/// wall clock.
@MainActor
final class RecoveryKeyPasteboard {
    /// Stand-in for `Task.sleep`.
    typealias Delay = @MainActor @Sendable (Duration) async throws -> Void

    private let pasteboard: any RecoveryKeyPasteboardClient
    private let notificationCenter: NotificationCenter
    private let delay: Delay
    private var watchedChangeCount: Int?
    private var autoClear: Task<Void, Never>?
    private var terminateObserver: NSObjectProtocol?

    init(
        pasteboard: any RecoveryKeyPasteboardClient = NSPasteboard.general,
        notificationCenter: NotificationCenter = .default,
        delay: @escaping Delay = { try await Task.sleep(for: $0) }
    ) {
        self.pasteboard = pasteboard
        self.notificationCenter = notificationCenter
        self.delay = delay
    }

    func copy(_ text: String) {
        pasteboard.clearContents()
        pasteboard.setString(text, forType: .string)
        pasteboard.setData(Data(), forType: .init("org.nspasteboard.ConcealedType"))
        pasteboard.setData(Data(), forType: .init("org.nspasteboard.TransientType"))
        watchedChangeCount = pasteboard.changeCount
        autoClear?.cancel()
        autoClear = Task { [weak self, delay] in
            try? await delay(.seconds(60))
            guard !Task.isCancelled else { return }
            self?.clearIfUnchanged()
        }
    }

    /// Clears the copy only while it is still the pasteboard's last write; anything the user (or
    /// another app) copied afterwards is never wiped.
    func clearIfUnchanged() {
        if let watched = watchedChangeCount, pasteboard.changeCount == watched {
            pasteboard.clearContents()
        }
        watchedChangeCount = nil
        autoClear?.cancel()
        autoClear = nil
    }

    func observeTermination() {
        guard terminateObserver == nil else { return }
        terminateObserver = notificationCenter.addObserver(
            forName: NSApplication.willTerminateNotification, object: nil, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.clearIfUnchanged() }
        }
    }

    func stopObserving() {
        if let terminateObserver { notificationCenter.removeObserver(terminateObserver) }
        terminateObserver = nil
    }
}

/// The part of `NSPasteboard` the recovery-key copy policy uses. The write results are not consulted.
@MainActor
protocol RecoveryKeyPasteboardClient: AnyObject {
    var changeCount: Int { get }
    @discardableResult func clearContents() -> Int
    @discardableResult func setString(_ string: String, forType dataType: NSPasteboard.PasteboardType) -> Bool
    @discardableResult func setData(_ data: Data?, forType dataType: NSPasteboard.PasteboardType) -> Bool
}

extension NSPasteboard: RecoveryKeyPasteboardClient {}

struct RecoveryKeyView: View {
    @EnvironmentObject private var vm: VaultViewModel
    let result: InitVaultResult
    @State private var confirmed = false
    @State private var copied = false
    @State private var pasteboard = RecoveryKeyPasteboard()

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Label("Save your recovery key", systemImage: "key.fill").font(.title3.bold())
            if result.isUnconfirmed {
                UnconfirmedVaultBanner(result: result)
            }
            Text(
                "This key is shown only once. It unlocks the vault if you forget the password. Store it somewhere safe, away from this Mac."
            )
            .font(.callout)
            .foregroundStyle(.secondary)

            Text(result.recoveryKey)
                .font(.system(.body, design: .monospaced))
                .textSelection(.enabled)
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(.quaternary, in: RoundedRectangle(cornerRadius: 8))

            Text("Vault ID: \(result.vaultID)")
                .font(.caption.monospaced())
                .foregroundStyle(.secondary)
                .textSelection(.enabled)

            Button {
                pasteboard.copy("\(result.recoveryKey)\nVault ID: \(result.vaultID)")
                copied = true
            } label: {
                Label(copied ? "Copied" : "Copy Recovery Key", systemImage: copied ? "checkmark" : "doc.on.doc")
            }

            Toggle("I have stored the recovery key safely", isOn: $confirmed)

            Button {
                pasteboard.clearIfUnchanged()
                vm.confirmRecoveryKeySaved()
            } label: {
                Text("Continue").frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .controlSize(.large)
            .disabled(!confirmed)
        }
        .onAppear { pasteboard.observeTermination() }
        .onDisappear {
            pasteboard.stopObserving()
            pasteboard.clearIfUnchanged()
        }
    }
}

/// Shown when `init_vault` could not confirm that the server stored the new vault.
struct UnconfirmedVaultBanner: View {
    let result: InitVaultResult

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Label("The server did not confirm the new vault", systemImage: "exclamationmark.triangle.fill")
                .font(.callout.bold())
                .foregroundStyle(.orange)
            Text(
                "Keep this recovery key and vault ID. Before adding files, check on the server or with Test Connection on another device that vault \(result.vaultID) exists."
            )
            .font(.callout)
            .fixedSize(horizontal: false, vertical: true)
            if let served = result.servedVaultID, served != result.vaultID {
                Text("The server now reports vault \(served).")
                    .font(.caption.monospaced())
                    .textSelection(.enabled)
            }
            if let warning = result.warning, !warning.isEmpty {
                Text(warning).font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.orange.opacity(0.12), in: RoundedRectangle(cornerRadius: 8))
        .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(Color.orange.opacity(0.5)))
    }
}

struct LabeledField<Content: View>: View {
    let title: String
    let content: Content

    init(_ title: String, @ViewBuilder content: () -> Content) {
        self.title = title
        self.content = content()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            Text(title).font(.caption).foregroundStyle(.secondary)
            content
        }
    }
}
