// Auto-lock triggers for iOS.
//
// Locks the vault when the user is idle, the app moves to the background, or protected data
// becomes unavailable (device just locked). Notification centers, the idle clock and the timer
// are injected so tests can drive every trigger deterministically.
import Foundation
#if canImport(UIKit)
import UIKit
#endif

/// Platform notification names; abstracted so the controller compiles on macOS and iOS.
enum AutoLockNotifications {
    #if canImport(UIKit)
    static let didEnterBackground = UIApplication.didEnterBackgroundNotification
    static let protectedDataAvailable = UIApplication.protectedDataDidBecomeAvailableNotification
    static let protectedDataUnavailable = UIApplication.protectedDataWillBecomeUnavailableNotification
    static let willResignActive = UIApplication.willResignActiveNotification
    static let didBecomeActive = UIApplication.didBecomeActiveNotification
    static let willTerminate = UIApplication.willTerminateNotification
    #else
    static let didEnterBackground = Notification.Name("io.acaz.ssync.test.didEnterBackground")
    static let protectedDataAvailable = Notification.Name("io.acaz.ssync.test.protectedDataAvailable")
    static let protectedDataUnavailable = Notification.Name("io.acaz.ssync.test.protectedDataUnavailable")
    static let willResignActive = Notification.Name("io.acaz.ssync.test.willResignActive")
    static let didBecomeActive = Notification.Name("io.acaz.ssync.test.didBecomeActive")
    static let willTerminate = Notification.Name("io.acaz.ssync.test.willTerminate")
    #endif
}

public enum AutoLockReason: String, Sendable, Hashable {
    case idle
    case background
    case protectedDataUnavailable
    case manual
}

/// How long the app may sit idle before auto-locking.
public struct IdleTimeout: Sendable, Hashable {
    public let seconds: TimeInterval?

    public init(seconds: TimeInterval?) {
        self.seconds = seconds
    }

    public static let never = IdleTimeout(seconds: nil)
    public static let oneMinute = IdleTimeout(seconds: 60)
    public static let fiveMinutes = IdleTimeout(seconds: 5 * 60)
    public static let fifteenMinutes = IdleTimeout(seconds: 15 * 60)

    public init(secondsFromPreferences: Int) {
        self.seconds = secondsFromPreferences > 0 ? TimeInterval(secondsFromPreferences) : nil
    }
}

/// Scene activity state used by the privacy shield.
public enum SceneActivityState: String, Sendable, Hashable {
    case active
    case inactive
    case background
}

/// Drives the auto-lock triggers and the privacy shield.
///
/// Idle is armed on unlock. Device/background triggers also invalidate pending authentication.
/// `isPrivacyShieldVisible` is true when
/// the scene is inactive/background **or** the vault is locked.
@MainActor
public final class AutoLockController {
    public var lockOnBackground: Bool
    public var idleTimeout: IdleTimeout {
        didSet { idleFired = false }
    }
    /// Start the idle deadline when the vault opens.
    public var isArmed: Bool = false {
        didSet { if isArmed != oldValue { lastActivity = now(); idleFired = false } }
    }
    /// True while the vault is locked (drives the privacy shield).
    public var isVaultLocked: Bool = true
    /// Current scene activity (drives the privacy shield).
    public private(set) var sceneState: SceneActivityState = .active {
        didSet { if sceneState != oldValue { onSceneStateChange?(sceneState) } }
    }
    public var onProtectedDataAvailable: (@MainActor () -> Void)?
    public var onLock: (@MainActor (AutoLockReason) -> Void)?
    public var onSceneStateChange: (@MainActor (SceneActivityState) -> Void)?

    private let notificationCenter: NotificationCenter
    private let idleSeconds: (@Sendable () -> TimeInterval)?
    private let now: @Sendable () -> TimeInterval
    private let protectedDataAvailable: @MainActor () -> Bool
    private var dataVeto = false
    private var lastActivity: TimeInterval
    private let pollInterval: TimeInterval
    private var observers: [any NSObjectProtocol] = []
    private var timer: Timer?
    private var idleFired = false
    public private(set) var isRunning = false

    public init(
        lockOnBackground: Bool = true,
        idleTimeout: IdleTimeout = .fifteenMinutes,
        notificationCenter: NotificationCenter = .default,
        idleSeconds: (@Sendable () -> TimeInterval)? = nil,
        now: @escaping @Sendable () -> TimeInterval = { TimeInterval(clock_gettime_nsec_np(CLOCK_MONOTONIC)) / 1e9 },
        protectedDataAvailable: @escaping @MainActor () -> Bool = {
            #if canImport(UIKit)
            UIApplication.shared.isProtectedDataAvailable
            #else
            true
            #endif
        },
        pollInterval: TimeInterval = 15
    ) {
        self.lockOnBackground = lockOnBackground
        self.idleTimeout = idleTimeout
        self.notificationCenter = notificationCenter
        self.idleSeconds = idleSeconds
        self.pollInterval = pollInterval
        self.now = now; self.lastActivity = now(); self.protectedDataAvailable = protectedDataAvailable
    }

    public func start(withTimer: Bool = true) {
        guard !isRunning else { return }
        isRunning = true
        observe(AutoLockNotifications.didEnterBackground) { $0.handle(.background) }
        observe(AutoLockNotifications.protectedDataUnavailable) { $0.handle(.protectedDataUnavailable) }
        observe(AutoLockNotifications.protectedDataAvailable) { $0.dataVeto = false; $0.onProtectedDataAvailable?() }
        observe(AutoLockNotifications.willResignActive) { $0.scenePhaseChanged(.inactive) }
        observe(AutoLockNotifications.didBecomeActive) { $0.scenePhaseChanged(.active) }
        observe(AutoLockNotifications.willTerminate) { $0.handle(.manual) }
        if withTimer {
            let timer = Timer(timeInterval: pollInterval, repeats: true) { [weak self] _ in
                MainActor.assumeIsolated { self?.checkIdle() }
            }
            timer.tolerance = pollInterval / 3
            RunLoop.main.add(timer, forMode: .common)
            self.timer = timer
        }
    }

    public func stop() {
        for token in observers { notificationCenter.removeObserver(token) }
        observers.removeAll()
        timer?.invalidate()
        timer = nil
        isRunning = false
    }

    private func observe(
        _ name: Notification.Name, _ action: @escaping @MainActor (AutoLockController) -> Void
    ) {
        let token = notificationCenter.addObserver(forName: name, object: nil, queue: nil) { [weak self] _ in
            if Thread.isMainThread {
                MainActor.assumeIsolated {
                    if let self { action(self) }
                }
            } else {
                Task { @MainActor [weak self] in
                    if let self { action(self) }
                }
            }
        }
        observers.append(token)
    }

    /// Handles one trigger, applying the settings.
    public func handle(_ reason: AutoLockReason) {
        switch reason {
        case .background:
            let entering = sceneState != .background
            sceneState = .background
            guard entering, lockOnBackground else { return }
        case .protectedDataUnavailable:
            dataVeto = true
        case .idle:
            guard isArmed, idleTimeout.seconds != nil else { return }
        case .manual:
            break
        }
        isVaultLocked = true
        onLock?(reason)
    }

    /// Fires `.idle` once when the idle time reaches the timeout; re-arms after activity.
    public func recordActivity() {
        guard sceneState == .active, isArmed, allowsOpen else { return }
        checkIdle()
        guard !idleFired else { return }
        lastActivity = now()
    }

    public func checkIdle() {
        guard let limit = idleTimeout.seconds, isArmed else { return }
        let idle = idleSeconds?() ?? (now() - lastActivity)
        if idle >= limit {
            if !idleFired {
                idleFired = true
                handle(.idle)
            }
        } else {
            idleFired = false
        }
    }

    /// The privacy shield must cover the UI whenever the scene is not active or the vault is locked.
    public var isPrivacyShieldVisible: Bool {
        if isVaultLocked { return true }
        return sceneState != .active
    }

    public var allowsOpen: Bool {
        !dataVeto && protectedDataAvailable() && !(sceneState == .background && lockOnBackground)
    }

    /// Called by the app when the scene phase changes.
    public func scenePhaseChanged(_ state: SceneActivityState) {
        switch state {
        case .background: handle(.background)
        case .inactive: sceneState = .inactive
        case .active:
            // Polling is suspended during sleep. Check *before* observers can reveal UI.
            if !protectedDataAvailable() { handle(.protectedDataUnavailable) }
            checkIdle()
            sceneState = .active
        }
    }
}
