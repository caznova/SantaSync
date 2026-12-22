import AVFoundation
import SwiftUI
import SsyncIOSCore
import UniformTypeIdentifiers

extension AppContainer {
    func copyRecoveryKey() {
        guard let key = vault.pendingRecoveryKey else { return }
        UIPasteboard.general.setItems([[UTType.utf8PlainText.identifier: key]], options: [
            .localOnly: true, .expirationDate: Date().addingTimeInterval(60)
        ])
        recoveryCopyChangeCount = UIPasteboard.general.changeCount
    }

    func finishRecovery() {
        if let count = recoveryCopyChangeCount, count == UIPasteboard.general.changeCount { UIPasteboard.general.items = [] }
        recoveryCopyChangeCount = nil
        vault.acknowledgeRecoveryKey()
    }
}

/// First-run screen: probe/create/join a vault against an sSync server.
struct SetupView: View {
    let container: AppContainer
    @State private var url = (Bundle.main.object(forInfoDictionaryKey: "SSYNCDefaultServerURL") as? String)
        ?? ProcessInfo.processInfo.environment["SSYNC_DEFAULT_SERVER_URL"]
        ?? ""
    @State private var token = ""
    @State private var deviceName = "iPhone"
    @State private var password = ""
    @State private var passwordAgain = ""
    private enum SetupMode { case create, join, pair }
    @State private var mode = SetupMode.create
    @State private var trustCheckpoint = false
    @State private var confirmForget = false
    @State private var confirmForgetFinal = false
    private var hasUnsupportedMetadata: Bool { container.vault.hasUnsupportedMetadata || container.paths.hasUnsupportedMetadata }
    private var isPairing: Bool { mode == .pair || container.vault.pendingPairing != nil }
    @State private var showScanner = false
    @State private var useRecoveryKey = false
    private enum Operation { case create, join, probe, pair, unlockPaired }
    @State private var pending: Operation?
    @State private var warnHTTP = false
    @State private var info: ServerInfo?
    @State private var importToken = false
    @State private var importRevision = UUID()
    @State private var submission: Task<Void, Never>?
    private enum Field { case address, token, device, password, confirmation }
    @FocusState private var focus: Field?

    private func scrub() {
        confirmForget = false; confirmForgetFinal = false
        invalidateProbe(); importRevision = UUID(); importToken = false
        submission?.cancel(); submission = nil; pending = nil; warnHTTP = false; showScanner = false
        token = ""; password = ""; passwordAgain = ""; trustCheckpoint = false; focus = nil
    }
    @State private var probeRevision: UInt64 = 0
    @State private var probeErrorKey: String?
    @Environment(\.scenePhase) private var scenePhase

    private func invalidateProbe() {
        probeRevision += 1; info = nil; probeErrorKey = nil
    }
    private func editing(_ input: Binding<String>) -> Binding<String> {
        Binding(get: { input.wrappedValue }, set: {
            invalidateProbe(); importRevision = UUID(); trustCheckpoint = false; input.wrappedValue = $0
        })
    }

    private func request(_ operation: Operation) {
        invalidateProbe()
        let address = operation == .pair ? PairingLink.serverURL(container.vault.pairingLink ?? "") ?? "" : url
        if VaultViewModel.isPlainHTTP(address) { pending = operation; warnHTTP = true }
        else { perform(operation) }
    }

    private func perform(_ operation: Operation) {
        invalidateProbe()
        if operation == .probe {
            let revision = probeRevision, address = url, credential = token, generation = container.vault.lockGeneration
            func current() -> Bool {
                revision == probeRevision && address == url && credential == token && generation == container.vault.lockGeneration && scenePhase == .active && container.vault.screen == .setup
            }
            Task {
                await container.vault.waitForClose()
                guard current(), !container.vault.closeUnconfirmed, !container.vault.eraseIncomplete, !container.vault.isResetting else { return }
                do {
                    // The view owns publication of both results; a superseded failure must not enqueue a vault banner.
                    let result = try await container.client.probeServer(url: ServerAddress.normalize(address), token: credential)
                    if current() { info = result }
                } catch { if current() { probeErrorKey = VaultMessage.key(for: error) } }
            }
            return
        }
        if operation == .pair || operation == .unlockPaired {
            let link = container.vault.pairingLink ?? "", device = deviceName, secret = password, recovery = useRecoveryKey
            let generation = container.privacy.wipeGeneration
            scrub()
            submission = Task {
                guard !Task.isCancelled, generation == container.privacy.wipeGeneration,
                      scenePhase == .active, container.vault.screen == .setup else { return }
                if operation == .pair { _ = await container.vault.joinWithPairingURI(link, deviceName: device) }
                else { _ = await container.vault.unlockPairedVault(secret: secret, useRecoveryKey: recovery) }
            }
            return
        }
        guard !password.isEmpty, password == passwordAgain else {
            scrub(); container.vault.showError("setup.passwordMismatch"); return
        }
        let address = url, credential = token, device = deviceName, secret = password
        let trust = operation == .join && mode == .join && trustCheckpoint
        let generation = container.privacy.wipeGeneration
        scrub()
        submission = Task {
            guard !Task.isCancelled, generation == container.privacy.wipeGeneration,
                  scenePhase == .active, container.vault.screen == .setup else { return }
            if operation == .create {
                _ = await container.vault.createVault(url: address, token: credential, deviceName: device, password: secret)
            } else {
                _ = await container.vault.joinVault(url: address, token: credential, deviceName: device, password: secret, trustCheckpoint: trust)
            }
        }
    }

    var body: some View {
        NavigationStack {
            Form {
                if container.preferences.vaultInstances.count > 1 {
                    Section {
                        LabeledContent("Instance", value: container.preferences.activeInstanceAlias)
                        Button("Back to Existing Vaults") {
                            Task { await container.cancelUnconfiguredHostInstance() }
                        }
                        .disabled(container.vault.isBusy || container.vault.isResetting)
                    }
                }
                if hasUnsupportedMetadata {
                    Section {
                        Text("vault.cleanupUnsupportedMetadata")
                        Button("Forget Local Vault…", role: .destructive) { confirmForget = true }
                            .disabled(container.vault.isBusy || container.vault.isResetting)
                            .accessibilityIdentifier("setup.forgetVault")
                    } header: {
                        Text("setup.unsupportedMetadata.title")
                    } footer: {
                        Text("setup.unsupportedMetadata.footer")
                    }
                }
                if container.vault.pendingPairing == nil { Section {
                    Picker("setup.mode", selection: $mode) {
                        Text("Create Vault").tag(SetupMode.create).accessibilityIdentifier("setup.mode.create")
                        Text("Join Existing Vault").tag(SetupMode.join).accessibilityIdentifier("setup.mode.join")
                    }.pickerStyle(.segmented).accessibilityIdentifier("setup.mode")
                        .disabled(container.vault.isBusy)
                        .onChange(of: mode) { _, _ in trustCheckpoint = false }
                    Button { mode = .pair } label: { Label("Pair via QR / Link", systemImage: "qrcode") }
                        .disabled(container.vault.isBusy).accessibilityAddTraits(isPairing ? .isSelected : [])
                        .accessibilityIdentifier("setup.mode.pair")
                } }
                if isPairing { pairingSections } else {
                    Section("Server") {
                        TextField("Server URL", text: editing($url))
                            .focused($focus, equals: .address).textContentType(.URL)
                            .keyboardType(.URL)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                            .accessibilityIdentifier("setup.server")
                        SecureField("Bearer token", text: editing($token)).focused($focus, equals: .token)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                            .accessibilityIdentifier("setup.token")
                        Button("Import Token") { importRevision = UUID(); importToken = true }
                        TextField("Device name", text: $deviceName)
                            .focused($focus, equals: .device).accessibilityIdentifier("setup.device")
                    }
                    Section("Vault password") {
                        SecureField("Password", text: $password)
                            .textContentType(.newPassword)
                            .focused($focus, equals: .password).accessibilityIdentifier("setup.password")
                        SecureField("Repeat password", text: $passwordAgain)
                            .textContentType(.newPassword)
                            .focused($focus, equals: .confirmation).accessibilityIdentifier("setup.passwordAgain")
                    }.keyboardType(.asciiCapable).textInputAutocapitalization(.never).autocorrectionDisabled()
                    if mode == .join {
                        Section {
                            Toggle("setup.checkpoint.trust", isOn: $trustCheckpoint)
                                .disabled(container.vault.isBusy).accessibilityIdentifier("setup.checkpoint.trust")
                        } footer: {
                            Text("setup.checkpoint.trustNote")
                        }
                    }
                    Section {
                        switch mode {
                        case .create:
                            Button("Create Vault") { request(.create) }
                                .disabled(url.isEmpty || token.isEmpty || container.vault.isBusy || info?.vaultInitialized == true)
                                .accessibilityIdentifier("setup.create")
                        case .join:
                            Button("Join Existing Vault") { request(.join) }
                                .disabled(url.isEmpty || token.isEmpty || container.vault.isBusy || info?.vaultInitialized == false)
                                .accessibilityIdentifier("setup.join")
                        case .pair: EmptyView()
                        }
                    }
                }
                if let probeErrorKey {
                    BannerView(text: probeErrorKey, style: .error) { self.probeErrorKey = nil }
                }
                if let info {
                    Section("Server") {
                        Text("Version \(info.serverVersion)")
                        Text("Protocol \(info.protocolVersion)")
                    }
                }
            }
            .disabled(container.vault.isResetting)
            .confirmationDialog("Forget the local vault?", isPresented: $confirmForget, titleVisibility: .visible) {
                Button("Continue", role: .destructive) { confirmForgetFinal = true }.accessibilityIdentifier("setup.forgetVault.continue")
                Button("Cancel", role: .cancel) {}
            } message: { Text("This removes the encrypted index, cached files, and saved session from this device. The server vault is not deleted.") }
            .confirmationDialog("Really forget the vault?", isPresented: $confirmForgetFinal, titleVisibility: .visible) {
                Button("Forget Local Vault", role: .destructive) { Task { await container.forgetActiveHostInstance() } }.accessibilityIdentifier("setup.forgetVault.confirm")
                Button("Cancel", role: .cancel) {}
            }
            .onChange(of: container.vault.pairingLink, initial: true) { _, link in if link != nil { mode = .pair } }
            .sheet(isPresented: $showScanner) {
                PairingScannerSheet { container.vault.pairingLink = $0; showScanner = false }
            }
            .navigationTitle("Set up sSync")
            .background(tokenPicker.id(importRevision))
            .modifier(PublicCredentialLifecycle(container: container, route: .setup, scrub: scrub))
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    if !isPairing {
                        Button("Test Connection") {
                            request(.probe)
                        }
                        .disabled(url.isEmpty || token.isEmpty)
                        .accessibilityIdentifier("setup.probe")
                    }
                }
            }
            .bannerMessages(container: container)
            .alert("Unencrypted connection", isPresented: $warnHTTP) {
                Button("Continue") { if let pending { perform(pending) }; pending = nil }
                Button("Cancel", role: .cancel) { pending = nil }
            } message: { Text("HTTP exposes your token and traffic to the network. Continue anyway?") }
        }
    }
}

private extension SetupView {
    @ViewBuilder var pairingSections: some View {
        if let paired = container.vault.pendingPairing {
            Section {
                LabeledContent("Server") { Text(verbatim: paired.serverURL) }
                SecureField(useRecoveryKey ? "Recovery key" : "Password", text: $password)
                    .textContentType(useRecoveryKey ? nil : .password)
                    .keyboardType(.asciiCapable).textInputAutocapitalization(.never).autocorrectionDisabled()
                    .focused($focus, equals: .password).accessibilityIdentifier("setup.pair.secret")
                Button(useRecoveryKey ? "Unlock with Recovery Key" : "Unlock") { perform(.unlockPaired) }
                    .disabled(password.isEmpty || container.vault.isBusy).accessibilityIdentifier("setup.pair.unlock")
                Button(useRecoveryKey ? "Use Password" : "Use Recovery Key") { password = ""; useRecoveryKey.toggle() }
                    .accessibilityIdentifier("setup.pair.useRecovery")
                Button("Discard Pairing", role: .destructive) { password = ""; container.vault.abandonPairing() }
                    .disabled(container.vault.isBusy)
            } header: { Text("Device Paired") } footer: { Text("setup.pair.unlockNote") }
        } else {
            Section {
                Button { focus = nil; showScanner = true } label: { Label("Scan QR Code", systemImage: "qrcode.viewfinder") }
                    .accessibilityIdentifier("setup.pair.scan")
                TextField("Pairing link", text: Binding(get: { container.vault.pairingLink ?? "" }, set: { container.vault.pairingLink = $0 }))
                    .keyboardType(.URL).textInputAutocapitalization(.never).autocorrectionDisabled()
                    .privacySensitive().accessibilityIdentifier("setup.pair.link")
                PairingPasteButton { container.vault.pairingLink = $0 }
                TextField("Device name", text: $deviceName).focused($focus, equals: .device)
                Button("Connect") { request(.pair) }
                    .disabled(PairingLink.serverURL(container.vault.pairingLink ?? "") == nil || deviceName.isEmpty
                              || deviceName.utf8.count > 64 || container.vault.isBusy)
                    .accessibilityIdentifier("setup.pair.connect")
            } header: { Text("Pair via QR / Link") } footer: { Text("setup.pair.note") }
        }
    }

    var tokenPicker: some View {
        let revision = importRevision, lock = container.vault.lockGeneration, wipe = container.privacy.wipeGeneration
        func current() -> Bool {
            revision == importRevision && lock == container.vault.lockGeneration && wipe == container.privacy.wipeGeneration &&
                scenePhase == .active && container.vault.screen == .setup && !container.vault.eraseIncomplete
        }
        return Color.clear.fileImporter(isPresented: $importToken, allowedContentTypes: [.plainText, .data]) { result in
            Task {
                guard current() else { return }
                do {
                    let value = try await ProviderDiscovery.readToken(from: result.get())
                    guard current() else { return }
                    invalidateProbe(); trustCheckpoint = false; token = value
                } catch where current() && (error as NSError).code != NSUserCancelledError {
                    container.vault.showError(VaultMessage.key(for: error))
                } catch { }
            }
        }
    }
}

private struct PairingPasteButton: View {
    let onLink: (String) -> Void
    var body: some View {
        PasteButton(payloadType: String.self) { values in
            Task { @MainActor in if let link = values.first { onLink(link) } }
        }
    }
}

private struct PairingScannerSheet: View {
    let onLink: (String) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var cameraReady: Bool?

    var body: some View {
        NavigationStack {
            Group {
                switch cameraReady {
                case true?:
                    QRScanner(onLink: onLink) { cameraReady = false }.ignoresSafeArea(edges: .bottom)
                        .accessibilityElement().accessibilityLabel("Scan QR Code")
                case false?:
                    ContentUnavailableView {
                        Label("Camera Unavailable", systemImage: "camera")
                    } description: { Text("setup.pair.cameraUnavailable") } actions: { PairingPasteButton(onLink: onLink) }
                case nil: ProgressView()
                }
            }
            .navigationTitle("Scan QR Code").navigationBarTitleDisplayMode(.inline)
            .toolbar { Button("Cancel") { dismiss() } }
        }
        .task {
            guard AVCaptureDevice.default(for: .video) != nil else { cameraReady = false; return }
            cameraReady = await AVCaptureDevice.requestAccess(for: .video)
        }
    }
}

private struct QRScanner: UIViewControllerRepresentable {
    let onLink: (String) -> Void
    let onFailure: () -> Void

    func makeUIViewController(context: Context) -> Controller {
        let controller = Controller()
        controller.onLink = onLink; controller.onFailure = onFailure
        return controller
    }
    func updateUIViewController(_ controller: Controller, context: Context) {}

    final class Controller: UIViewController, AVCaptureMetadataOutputObjectsDelegate {
        var onLink: ((String) -> Void)?
        var onFailure: (() -> Void)?
        private let session = AVCaptureSession()
        private let queue = DispatchQueue(label: "ssync.qr-scanner")
        private lazy var preview = AVCaptureVideoPreviewLayer(session: session)
        private var rotation: AVCaptureDevice.RotationCoordinator?

        override func viewDidLoad() {
            super.viewDidLoad()
            let output = AVCaptureMetadataOutput()
            guard let device = AVCaptureDevice.default(for: .video), let input = try? AVCaptureDeviceInput(device: device),
                  session.canAddInput(input), session.canAddOutput(output) else { return fail() }
            session.addInput(input); session.addOutput(output)
            guard output.availableMetadataObjectTypes.contains(.qr) else { return fail() }
            output.setMetadataObjectsDelegate(self, queue: .main)
            output.metadataObjectTypes = [.qr]
            preview.videoGravity = .resizeAspectFill
            view.layer.addSublayer(preview)
            rotation = AVCaptureDevice.RotationCoordinator(device: device, previewLayer: preview)
        }
        private func fail() { DispatchQueue.main.async { [weak self] in self?.onFailure?() } }

        override func viewDidLayoutSubviews() {
            super.viewDidLayoutSubviews()
            preview.frame = view.bounds
            if let angle = rotation?.videoRotationAngleForHorizonLevelPreview, let connection = preview.connection,
               connection.isVideoRotationAngleSupported(angle) { connection.videoRotationAngle = angle }
        }
        override func viewWillAppear(_ animated: Bool) {
            super.viewWillAppear(animated)
            queue.async { [session] in session.startRunning() }
        }
        override func viewDidDisappear(_ animated: Bool) {
            super.viewDidDisappear(animated)
            queue.async { [session] in session.stopRunning() }
        }
        func metadataOutput(_ output: AVCaptureMetadataOutput, didOutput objects: [AVMetadataObject], from connection: AVCaptureConnection) {
            let values = objects.compactMap { ($0 as? AVMetadataMachineReadableCodeObject)?.stringValue }
            guard let link = values.first(where: { PairingLink.serverURL($0) != nil }), let onLink else { return }
            self.onLink = nil // One result per presentation.
            onLink(link)
        }
    }
}

private struct PublicCredentialLifecycle: ViewModifier {
    let container: AppContainer, route: VaultScreen, scrub: () -> Void
    @Environment(\.scenePhase) private var scenePhase
    @State private var receipt: UInt64?
    func body(content: Content) -> some View {
        content.onChange(of: container.privacy.wipeGeneration, initial: true) { _, generation in
            scrub(); receipt = generation
        }
        // Acknowledge on the update that renders the cleared fields, not on the wipe notification.
        .onChange(of: receipt) { _, generation in
            if let generation { container.privacy.credentialsScrubbed(route, generation: generation) }
        }
        .onReceive(NotificationCenter.default.publisher(for: AppContainer.didWipe, object: container)) { _ in scrub() }
        .onChange(of: scenePhase) { _, phase in if phase == .background { scrub() } }
        .onDisappear { scrub() }
    }
}

/// Shown once after vault creation; the recovery key is never persisted by the app.
struct RecoveryKeyView: View {
    let container: AppContainer

    var body: some View {
        NavigationStack {
            VStack(spacing: 16) {
                Text("Save Your Recovery Key").font(.title2.bold())
                Text("This key is shown only once. Store it somewhere safe — it can unlock your vault if you forget your password.")
                    .multilineTextAlignment(.center)
                    .foregroundStyle(.secondary)
                Text(verbatim: container.vault.pendingRecoveryKey ?? "")
                    .font(.system(.body, design: .monospaced))
                    .padding()
                    .frame(maxWidth: .infinity)
                    .background(.quaternary, in: RoundedRectangle(cornerRadius: 12))
                    .privacySensitive()
                    .accessibilityIdentifier("setup.recovery.text")
                Button("Copy") { container.copyRecoveryKey() }
                    .accessibilityIdentifier("setup.recovery.copy")
                Button("I Saved It") { container.finishRecovery() }
                    .buttonStyle(.borderedProminent)
                    .accessibilityIdentifier("setup.recovery.ack")
            }
            .padding()
            .navigationTitle("Recovery Key")
            .navigationBarTitleDisplayMode(.inline)
        }
    }
}

/// Unlock screen shown whenever the vault is configured but locked.
struct LockedView: View {
    let container: AppContainer
    @State private var password = ""
    @State private var recoveryKey = ""
    @State private var useRecoveryKey = false
    @State private var selectedSlotID: String
    @State private var submission: Task<Void, Never>?
    private enum Field { case password, recoveryKey }
    @FocusState private var focus: Field?
    @Environment(\.scenePhase) private var scenePhase

    init(container: AppContainer) {
        self.container = container
        _selectedSlotID = State(initialValue: container.preferences.stealthLockScreen ? "auto" : container.instanceID)
    }

    private func scrub() {
        password = ""; recoveryKey = ""; focus = nil
        submission?.cancel(); submission = nil
        confirmForget = false; confirmForgetFinal = false
    }

    private func submit(_ action: @escaping @MainActor () async -> Bool) {
        let generation = container.privacy.wipeGeneration
        scrub()
        submission = Task {
            guard !Task.isCancelled, generation == container.privacy.wipeGeneration, scenePhase == .active,
                  container.vault.screen == .unlock, !container.vault.eraseIncomplete else { return }
            _ = await action()
        }
    }
    @State private var confirmForget = false
    @State private var confirmForgetFinal = false

    var body: some View {
        NavigationStack {
            if container.vault.eraseIncomplete {
                RetryEraseForm(retry: { Task { await container.vault.resetVault() } },
                               acknowledge: container.paths.hasAmbiguousExportPublishes ? acknowledgeAndRetryErase : nil,
                               unsupportedMetadata: container.vault.hasUnsupportedMetadata || container.paths.hasUnsupportedMetadata,
                               pendingKeyDeletion: container.vault.erasePendingKeyDeletion)
                    .disabled(container.vault.isResetting).bannerMessages(container: container)
            } else { unlockForm }
        }
        .modifier(PublicCredentialLifecycle(container: container, route: .unlock, scrub: scrub))
        .accessibilityIdentifier("unlock.title")
    }

    private func acknowledgeAndRetryErase() {
        Task {
            do {
                try await Task.detached { [paths = container.paths] in try paths.acknowledgeAmbiguousPublishes() }.value
                if container.vault.eraseIncomplete { await container.vault.resetVault() }
            } catch { container.vault.showError(VaultMessage.key(for: error)) }
        }
    }

    private var unlockForm: some View {
            Form {
                if !container.preferences.stealthLockScreen {
                    Section("Host Instance") {
                        Picker("Host", selection: $selectedSlotID) {
                            Text("Auto (match password)").tag("auto")
                            ForEach(container.preferences.vaultInstances) { slot in
                                Text(slot.alias).tag(slot.id)
                            }
                        }
                        .onChange(of: selectedSlotID) { _, chosen in
                            if chosen != "auto" && chosen != container.instanceID {
                                Task {
                                    await container.switchToInstance(chosen)
                                    if container.instanceID != chosen {
                                        selectedSlotID = container.instanceID
                                    }
                                }
                            }
                        }
                        .onChange(of: container.instanceID) { _, newID in
                            if !container.preferences.stealthLockScreen && selectedSlotID != "auto" {
                                selectedSlotID = newID
                            }
                        }
                        Button {
                            Task { await container.beginAddHostInstance() }
                        } label: {
                            Label("Add New Host Instance…", systemImage: "plus.circle")
                        }
                        .disabled(container.vault.isBusy || container.preferences.vaultInstances.count >= VaultInstanceSlot.maxSlots)
                    }
                }
                Section {
                    if useRecoveryKey {
                        SecureField("Recovery key", text: $recoveryKey)
                            .keyboardType(.asciiCapable).textInputAutocapitalization(.never).autocorrectionDisabled()
                            .focused($focus, equals: .recoveryKey).accessibilityIdentifier("unlock.recoveryField")
                        Button("Unlock with Recovery Key") {
                            let target = selectedSlotID
                            submit { [recoveryKey] in
                                await container.unlockAutoRouting(secret: recoveryKey, useRecoveryKey: true, explicitSlotID: target)
                            }
                        }
                        .disabled(recoveryKey.isEmpty)
                        .accessibilityIdentifier("unlock.recoveryUnlock")
                    } else {
                        SecureField("Password", text: $password)
                            .keyboardType(.asciiCapable).textInputAutocapitalization(.never).autocorrectionDisabled()
                            .textContentType(.password)
                            .focused($focus, equals: .password).accessibilityIdentifier("unlock.password")
                        Button("Unlock") {
                            let target = selectedSlotID
                            submit { [password] in
                                await container.unlockAutoRouting(secret: password, useRecoveryKey: false, explicitSlotID: target)
                            }
                        }
                        .disabled(password.isEmpty)
                        .accessibilityIdentifier("unlock.button")
                    }
                    if container.vault.canUnlockWithBiometrics {
                        Button("Unlock with Face ID / Touch ID") {
                            submit { await container.vault.unlockWithBiometrics(reason: String(localized: "Unlock your sSync vault")) }
                        }
                        .accessibilityIdentifier("locked.biometric")
                    }
                    Toggle("Remember with Face ID", isOn: Binding(get: { container.preferences.biometricEnabled }, set: container.rememberSession))
                    Button(useRecoveryKey ? "Use Password" : "Use Recovery Key") {
                        scrub(); useRecoveryKey.toggle()
                    }
                    .accessibilityIdentifier("unlock.useRecovery")
                } footer: {
                    Text("Your vault is locked. Files are encrypted at rest.")
                }
                Section {
                    Button("Forget Local Vault…", role: .destructive) { confirmForget = true }
                        .accessibilityIdentifier("locked.forgetVault")
                } footer: {
                    Text("Use this if you forgot your password. It removes the local vault from this device; the server vault is not deleted.")
                }
            }
            .disabled(container.vault.isResetting)
            // MUST-1: double confirmation (matching Settings) before wiping the local vault.
            .confirmationDialog("Forget the local vault?", isPresented: $confirmForget, titleVisibility: .visible) {
                Button("Continue", role: .destructive) { confirmForgetFinal = true }.accessibilityIdentifier("locked.forgetVault.continue")
                Button("Cancel", role: .cancel) {}
            } message: { Text("This removes the encrypted index, cached files, and saved session from this device. The server vault is not deleted.") }
            .confirmationDialog("Really forget the vault?", isPresented: $confirmForgetFinal, titleVisibility: .visible) {
                Button("Forget Local Vault", role: .destructive) { Task { await container.forgetActiveHostInstance() } }.accessibilityIdentifier("locked.forgetVault.confirm")
                Button("Cancel", role: .cancel) {}
            }
            .navigationTitle("Vault Locked")
            .overlay { if container.vault.isBusy { ProgressView() } }
            .bannerMessages(container: container)
    }
}

struct RetryEraseForm: View {
    let retry: () -> Void
    var acknowledge: (() -> Void)? = nil
    var unsupportedMetadata = false
    var pendingKeyDeletion = false
    var body: some View {
        Form {
            if unsupportedMetadata && !pendingKeyDeletion {
                Section {
                    Text("vault.unsupportedMetadata.body")
                } header: {
                    Text("vault.unsupportedMetadata.title")
                } footer: {
                    Text("vault.unsupportedMetadata.footer")
                }
            } else if unsupportedMetadata {
                Section("vault.eraseKeyThenReinstall.title") {
                    Text("vault.eraseKeyThenReinstall.body")
                }
            } else if pendingKeyDeletion {
                Section("vault.eraseKeyOnly.title") { Text("vault.eraseKeyOnly.body") }
            } else {
                Text("Local erase is incomplete. Retry to finish removing this vault from the device.")
            }
            if let acknowledge { UncertainExportAcknowledgement(action: acknowledge) }
            Button("Retry Erase", role: .destructive, action: retry).accessibilityIdentifier("locked.retryErase")
        }.navigationTitle("Local Erase Incomplete")
    }
}

struct UncertainExportAcknowledgement: View {
    let action: () -> Void
    var body: some View {
        Section {
            Button("Acknowledge Uncertain Export", action: action)
        } footer: {
            Text("error.ambiguousExportPublication", tableName: "Export")
        }
    }
}

extension View {
    /// Banners for error/info messages produced by `VaultViewModel`.
    func bannerMessages(container: AppContainer) -> some View {
        modifier(BannerModifier(vault: container.vault))
    }
}

private struct BannerModifier: ViewModifier {
    @Bindable var vault: VaultViewModel

    func body(content: Content) -> some View {
        content
            .safeAreaInset(edge: .top) {
                VStack(spacing: 4) {
                    if vault.isOffline && vault.screen == .unlocked {
                        HStack {
                            Label("Offline", systemImage: "wifi.slash"); Spacer()
                            Button("Retry") { Task { await vault.syncNow() } }
                        }.padding(8).background(.regularMaterial)
                    }
                    if vault.isReadOnlySession { ReadOnlyTokenBanner() }
                    messages
                }
            }
    }
    @ViewBuilder private var messages: some View {
        if let message = vault.currentError {
            BannerView(text: message, style: .error) { vault.dismissError() }
                .accessibilityElement(children: .contain).accessibilityIdentifier("banner.error")
        } else if let message = vault.infoMessage {
            BannerView(text: message, style: .info) { vault.dismissInfo() }
                .accessibilityElement(children: .contain).accessibilityIdentifier("banner.info")
        }
    }
}

struct ReadOnlyTokenBanner: View {
    var body: some View {
        Label("vault.readOnlyBanner", systemImage: "lock.shield")
            .font(.footnote.weight(.semibold))
            .padding(8).frame(maxWidth: .infinity)
            .background(.regularMaterial)
            .accessibilityElement(children: .ignore).accessibilityLabel("vault.readOnlyBanner")
            .accessibilityIdentifier("banner.readOnly")
    }
}

/// Core's legacy banner queues contain sanitized messages, not Error values. Adapt them
/// at this boundary. Only closed-set keys ever reach Foundation's localization diagnostics.
enum VaultMessage {
    private static let keys: [String: String] = {
        var map = Dictionary(uniqueKeysWithValues: SsyncClientError.allCases.map { ($0.message, $0.localizationKey) })
        for block in VaultPolicyBlock.allCases { map[block.message] = block.localizationKey }
        map[TransferManager.restoredSourceMessage] = "transfer.restoredSource"
        map[TransferManager.uploadBusyExhaustedMessage] = "transfer.uploadBusyExhausted"
        map[TransferManager.unconfirmedJobMissingMessage] = "transfer.unconfirmedJobMissing"
        let statuses = [
            "Password changed.": "vault.passwordChanged",
            "Private app storage cleanup is blocked. Use Forget Local Vault if you want to remove local data.": "vault.cleanupUnsupportedMetadata",
            "Saved Keychain session key has not been deleted yet. Tap Retry Erase to finish removing it.": "vault.eraseKeyOnly",
            "Saved Keychain session key has not been deleted yet, and private app storage cleanup is also blocked. Tap Retry Erase before reinstalling the app.": "vault.eraseKeyThenReinstall",
            "Local cleanup is blocked in private app storage. Tap Retry Erase, or delete and reinstall the app if retrying does not resolve this.": "vault.unsupportedMetadata",
            "Secure session storage is unavailable.": "vault.sessionUnavailable",
            "Saved session revocation failed. Retry Lock & Require Password before leaving the app.": "vault.revocationFailed",
            "Could not confirm vault lock. Access is blocked until lock succeeds.": "vault.lockUnconfirmed",
            "Local erase is incomplete. Retry Forget Local Vault.": "vault.eraseIncomplete",
            "Local staging cleanup is incomplete. Retry when protected data is available.": "vault.cleanupIncomplete",
            "Could not record Forget Local Vault; vault is locked.": "vault.forgetNotRecordedLocked",
            "Could not record Forget Local Vault and could not confirm vault lock.": "vault.forgetNotRecordedLockUnconfirmed",
            "Could not remove a shared copy. Cleanup will be retried.": "share.cleanupFailed",
            "Upload cancelled.": "transfer.uploadCancelled",
            "Upload outcome unknown. Check the vault before uploading again.": "transfer.outcomeUnknown",
            "Upload not found after sync. Retry explicitly.": "transfer.uploadNotFound",
            "File was exported, but the destination folder changed immediately afterward. Verify the exported file in Files.": "export.locationUncertain",
            "Export cleanup unconfirmed. Retry cleanup before exporting again.": "transfer.cleanupUnconfirmed",
            "Pinned downloads require Wi-Fi.": "pins.wifiRequired",
            "Some pins could not be downloaded. Retry when ready.": "pins.partialFailure",
            "Passwords do not match.": "setup.passwordMismatch",
            VaultViewModel.pairingRefusedMessage: "pairing.refused",
            VaultViewModel.pairingAlreadyConfiguredMessage: "pairing.alreadyConfigured",
            "import.splitSelection": "import.splitSelection",
            "search.resultMissing": "search.resultMissing"
        ]
        map.merge(statuses) { _, status in status }
        for key in Array(map.values) { map[key] = key }
        return map
    }()
    static func key(for error: Error) -> String {
        if let typed = error as? SsyncClientError { return typed.localizationKey }
        if error is CancellationError { return SsyncClientError.cancelled.localizationKey }
        if error is SessionKeyStoreError { return "vault.sessionUnavailable" }
        return SsyncClientError.io.localizationKey
    }
    private static let exportKeys: Set<String> = [
        SsyncClientError.exportDestinationChanged.localizationKey, SsyncClientError.crossVolumeExportUnsupported.localizationKey,
        SsyncClientError.ambiguousExportPublication.localizationKey, SsyncClientError.exportFolderOnly.localizationKey, "export.locationUncertain"
    ]
    static func localized(_ message: String) -> String {
        // The legacy banner queue carries sanitized strings. Accept only the exact
        // typed numeric spelling, never remote detail as a localization key/value.
        let prefix = "The server is limiting requests. Wait at least "
        let suffix = " seconds before trying again."
        if message.hasPrefix(prefix), message.hasSuffix(suffix),
           let seconds = Double(message.dropFirst(prefix.count).dropLast(suffix.count)),
           seconds.isFinite, seconds >= 0,
           message == SsyncClientError.rateLimited(retryAfter: seconds).message {
            return String(format: NSLocalizedString("error.rateLimited.retryAfter", comment: "Rate limit wait in seconds"), String(seconds))
        }
        let key = keys[message] ?? SsyncClientError.internalError.localizationKey
        return NSLocalizedString(key, tableName: exportKeys.contains(key) ? "Export" : nil, comment: "Vault status")
    }
}

struct BannerView: View {
    enum Style { case error, info }
    let text: String
    let style: Style
    let onDismiss: () -> Void


    var body: some View {
        HStack {
            Image(systemName: style == .error ? "exclamationmark.triangle.fill" : "info.circle.fill")
            Text(verbatim: VaultMessage.localized(text)).lineLimit(3)
            Spacer()
            Button(action: onDismiss) { Label("Dismiss", systemImage: "xmark").labelStyle(.iconOnly) }
                .accessibilityIdentifier("banner.dismiss")
        }
        .padding(10)
        .background(style == .error ? Color.red.opacity(0.85) : Color.blue.opacity(0.85))
        .foregroundStyle(.white)
        .clipShape(RoundedRectangle(cornerRadius: 10))
        .padding(.horizontal)
    }
}
