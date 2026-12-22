import AppIntents
import SwiftUI
import SsyncIOSCore

@main
struct SsyncIOSApp: App {
    @State private var container: AppContainer?
    @State private var failure: LaunchRecoveryState?
    @State private var recordingLaunchForget = false
    @State private var confirmLaunchForget = false
    @State private var confirmLaunchForgetFinal = false
    @State private var launchAttempt = 0
    @State private var pairingLink: String?
    @Environment(\.scenePhase) private var scenePhase

    var body: some Scene {
        WindowGroup {
            Group {
                if let container {
                    RootView(container: container)
                        .id(ObjectIdentifier(container))
                } else {
                    ZStack {
                        if let f = failure, f.pendingErase {
                            NavigationStack { RetryEraseForm(retry: retryLaunch, unsupportedMetadata: f.verifiedObstruction, pendingKeyDeletion: f.pendingKeyDeletion) }
                        } else if failure?.verifiedObstruction == true {
                            launchForgetForm
                        } else if failure != nil {
                            VStack {
                                Text("Protected vault storage is unavailable.")
                                Button("Retry", action: retryLaunch)
                            }
                        } else { ProgressView("Loading…") }
                        if AppContainer.shouldShield(active: scenePhase == .active) { PrivacyShieldView() }
                    }
                }
            }
            .onOpenURL { url in
                guard PairingLink.serverURL(url.absoluteString) != nil else { return }
                pairingLink = url.absoluteString
                Task { await deliverPairingLink() }
            }
            .task(id: launchAttempt) {
                guard container == nil else { return }
                do {
                    let loaded = try await AppContainer.sharedLaunchContainer()
                    bindReplacementHandler(to: loaded)
                    container = loaded
                    await deliverPairingLink()
                }
                catch let launch as AppContainer.LaunchFailure { failure = launch.state }
                catch { failure = .init(pendingErase: AppPreferences().pendingErase, verifiedObstruction: false, pendingKeyDeletion: true) }
            }
        }
        .onChange(of: scenePhase) { _, phase in
            if phase != .active { confirmLaunchForget = false; confirmLaunchForgetFinal = false }
            let state: SceneActivityState = switch phase {
            case .active: .active
            case .inactive: .inactive
            default: .background
            }
            container?.autoLock.scenePhaseChanged(state)
        }
    }

    /// Only prefills Setup; the user still confirms before the code is spent.
    private func deliverPairingLink() async {
        guard let container, let link = pairingLink else { return } // Launch delivers it later.
        pairingLink = nil
        await container.vault.waitForClose()
        guard !container.vault.eraseIncomplete else { return }
        if container.vault.screen == .setup { container.vault.pairingLink = link }
        else { container.vault.showError(VaultViewModel.pairingAlreadyConfiguredMessage) }
    }

    private var launchForgetForm: some View {
        NavigationStack {
            Form {
                Section {
                    Text("vault.cleanupUnsupportedMetadata")
                    if failure?.eraseRecordFailed == true {
                        Text("vault.launchForgetNotRecorded").foregroundStyle(.red)
                    }
                    Button("Forget Local Vault…", role: .destructive) { confirmLaunchForget = true }
                        .disabled(recordingLaunchForget)
                        .accessibilityIdentifier("launch.forgetVault")
                    if failure?.eraseRecordFailed != true {
                        Button("Retry", action: retryLaunch).disabled(recordingLaunchForget)
                    }
                } header: { Text("setup.unsupportedMetadata.title") } footer: { Text("setup.unsupportedMetadata.footer") }
            }
            .confirmationDialog("Forget the local vault?", isPresented: $confirmLaunchForget, titleVisibility: .visible) {
                Button("Continue", role: .destructive) { confirmLaunchForgetFinal = true }
                Button("Cancel", role: .cancel) {}
            } message: { Text("This removes the encrypted index, cached files, and saved session from this device. The server vault is not deleted.") }
            .confirmationDialog("Really forget the vault?", isPresented: $confirmLaunchForgetFinal, titleVisibility: .visible) {
                Button("Forget Local Vault", role: .destructive) {
                    Task {
                        recordingLaunchForget = true
                        var next = failure ?? LaunchRecoveryState(pendingErase: false, verifiedObstruction: true, pendingKeyDeletion: true)
                        let recorded = await next.confirmForget { await AppPreferences().requestLaunchErase() }
                        recordingLaunchForget = false
                        if recorded { retryLaunch() } else { failure = next }
                    }
                }
                Button("Cancel", role: .cancel) {}
            }
        }
    }

    private func retryLaunch() {
        confirmLaunchForget = false; confirmLaunchForgetFinal = false; failure = nil; launchAttempt += 1
    }

    private func bindReplacementHandler(to c: AppContainer) {
        c.onReplaceContainer = { next in
            bindReplacementHandler(to: next)
            let state: SceneActivityState = switch scenePhase {
            case .active: .active
            case .inactive: .inactive
            default: .background
            }
            next.autoLock.scenePhaseChanged(state)
            next.privacy.sceneChanged(state)
            container = next
        }
    }
}

struct RootView: View {
    let container: AppContainer
    @Environment(\.scenePhase) private var scenePhase
    private var route: VaultScreen { container.vault.eraseIncomplete ? .unlock : container.vault.screen }

    var body: some View {
        ZStack {
            switch route {
            case .setup: SetupView(container: container)
            case .unlock: LockedView(container: container)
            case .unlocked:
                if container.vault.hasRecoveryKey { RecoveryKeyView(container: container) }
                else { MainTabView(container: container) }
            }
            if AppContainer.shouldShield(active: scenePhase == .active) { PrivacyShieldView() }
        }
        .background(WindowPrivacyGuard(container: container, screen: route, generation: container.privacy.wipeGeneration))
        .onChange(of: route, initial: true) { _, screen in
            container.autoLock.isArmed = screen == .unlocked
            container.autoLock.isVaultLocked = screen != .unlocked
            if screen == .unlocked, !UIApplication.shared.isProtectedDataAvailable ||
                (scenePhase == .background && container.preferences.lockOnBackground) { container.vault.lock() }
        }
    }
}

/// The cover belongs to the session, not a sheet or a particular SwiftUI route identity.
@MainActor @Observable final class WindowPrivacyCoordinator {
    private(set) var wipeGeneration: UInt64 = 0
    private var sceneProtected = true
    private var requiresPublicRoute = false
    private var rendered: VaultScreen?
    private var scrubbed: VaultScreen?
    private weak var window: UIWindow?
    private var cover: UIWindow?
    private var dismissing = false

    func detach() {
        cover?.isHidden = true
        cover?.rootViewController = nil
        cover?.windowScene = nil
        cover = nil
        window = nil
    }

    func attach(_ window: UIWindow?) {
        guard self.window !== window else { return }
        self.window = window; cover = nil; dismissing = false; rendered = nil
        guard let scene = window?.windowScene else { return }
        sceneProtected = scene.activationState != .foregroundActive
        let shield = UIWindow(windowScene: scene)
        shield.backgroundColor = .black
        shield.rootViewController = UIHostingController(rootView: PrivacyShieldView())
        shield.windowLevel = .alert + 1
        cover = shield
        reconcile()
    }

    func sceneChanged(_ state: SceneActivityState) {
        sceneProtected = state != .active
        if state == .background {
            beginScrubGeneration()
            cover?.isHidden = false
            dismissPresentations()
        }
        reconcile()
    }

    private func beginScrubGeneration() {
        wipeGeneration += 1
        scrubbed = nil; rendered = nil
    }

    func credentialsScrubbed(_ route: VaultScreen, generation: UInt64) {
        guard generation == wipeGeneration else { return }
        scrubbed = route
        reconcile()
    }

    func wipe() {
        beginScrubGeneration()
        requiresPublicRoute = true
        cover?.isHidden = false
        dismissPresentations()
        reconcile()
    }

    func mounted(_ route: VaultScreen, generation: UInt64) {
        guard generation == wipeGeneration else { return }
        rendered = route
        reconcile()
    }

    private func dismissPresentations() {
        guard !dismissing, let root = window?.rootViewController, let modal = root.presentedViewController else { return }
        dismissing = true
        let completed = { [weak self, weak root] in
            guard let self, let root, root === self.window?.rootViewController else { return }
            self.dismissing = false
            self.reconcile() // Recheck the latest generation and presentation stack, not the initiating wipe.
        }
        // SwiftUI may already have started an interactive presentation or dismissal.
        if (modal.isBeingDismissed || modal.isBeingPresented), let transition = modal.transitionCoordinator,
           transition.animate(alongsideTransition: nil, completion: { _ in completed() }) { return }
        root.dismiss(animated: false, completion: completed)
    }

    private func reconcile() {
        guard !sceneProtected, !dismissing, let rendered else { cover?.isHidden = false; return }
        if rendered != .unlocked, scrubbed != rendered { cover?.isHidden = false; return }
        if requiresPublicRoute {
            guard rendered != .unlocked else { cover?.isHidden = false; return }
            if window?.rootViewController?.presentedViewController != nil { dismissPresentations(); return }
            requiresPublicRoute = false
        }
        cover?.isHidden = true
    }
}

private struct WindowPrivacyGuard: UIViewRepresentable {
    let container: AppContainer
    let screen: VaultScreen
    let generation: UInt64
    final class ActivityObserver: UIGestureRecognizer {
        var record: (() -> Void)?
        override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent) { record?(); state = .failed }
    }
    final class Anchor: UIView {
        weak var container: AppContainer?
        var route: (VaultScreen, UInt64)?
        let activity = ActivityObserver()
        override func willMove(toWindow newWindow: UIWindow?) {
            window?.removeGestureRecognizer(activity)
            super.willMove(toWindow: newWindow)
        }
        override func didMoveToWindow() {
            super.didMoveToWindow()
            NotificationCenter.default.removeObserver(self)
            container?.privacy.attach(window)
            guard let scene = window?.windowScene else { return }
            window?.addGestureRecognizer(activity)
            if let route { container?.privacy.mounted(route.0, generation: route.1) }
            NotificationCenter.default.addObserver(self, selector: #selector(deactivate), name: UIScene.willDeactivateNotification, object: scene)
            NotificationCenter.default.addObserver(self, selector: #selector(activate), name: UIScene.didActivateNotification, object: scene)
        }
        @objc func deactivate() { container?.privacy.sceneChanged(.inactive) }
        @objc func activate() {
            container?.autoLock.scenePhaseChanged(.active)
            container?.privacy.sceneChanged(.active)
        }
    }
    func makeUIView(context: Context) -> Anchor {
        let anchor = Anchor(); anchor.container = container
        anchor.route = (screen, generation)
        anchor.activity.cancelsTouchesInView = false
        anchor.activity.delaysTouchesBegan = false; anchor.activity.delaysTouchesEnded = false
        anchor.activity.record = { [weak container] in container?.autoLock.recordActivity() }
        return anchor
    }
    func updateUIView(_ view: Anchor, context: Context) {
        if view.container !== container {
            view.container = container
            view.activity.record = { [weak container] in container?.autoLock.recordActivity() }
            if let win = view.window { container.privacy.attach(win) }
        }
        view.route = (screen, generation)
        if view.window != nil { container.privacy.mounted(screen, generation: generation) }
    }
}

struct PrivacyShieldView: View {
    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()
            Image(systemName: "lock.shield.fill").font(.system(size: 72)).foregroundStyle(.white.opacity(0.85))
        }
        .accessibilityIdentifier("privacyShield")
    }
}
