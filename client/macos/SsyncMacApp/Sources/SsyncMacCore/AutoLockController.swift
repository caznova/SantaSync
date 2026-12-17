import AppKit
import CoreGraphics
import Foundation

public enum AutoLockReason: String, Sendable, Hashable {
    case sleep
    case screenLocked
    case idle
    case terminate
}

/// Locks the vault when the Mac sleeps, the screen locks, the user is idle, or the app quits.
///
/// Notification centers, the idle clock and the timer are injected so tests can drive every trigger.
@MainActor
public final class AutoLockController {
    public static let screenLockedNotification = Notification.Name("com.apple.screenIsLocked")

    public var lockOnSleep: Bool
    public var lockOnScreenLock: Bool
    public var idleTimeout: IdleTimeout {
        didSet { idleFired = false }
    }
    /// Triggers fire only while armed (the vault is unlocked). `terminate` fires regardless.
    public var isArmed: Bool = false {
        didSet { if isArmed != oldValue { idleFired = false } }
    }
    public var onLock: (@MainActor (AutoLockReason) -> Void)?

    private let workspaceCenter: NotificationCenter
    private let distributedCenter: NotificationCenter
    private let appCenter: NotificationCenter
    private let idleSeconds: @Sendable () -> TimeInterval
    private let pollInterval: TimeInterval
    private var observers: [(NotificationCenter, any NSObjectProtocol)] = []
    private var timer: Timer?
    private var idleFired = false
    public private(set) var isRunning = false

    public static let systemIdleSeconds: @Sendable () -> TimeInterval = {
        // kCGAnyInputEventType (~0): time since any keyboard, mouse or trackpad input in this session.
        guard let any = CGEventType(rawValue: ~0) else { return 0 }
        return CGEventSource.secondsSinceLastEventType(.combinedSessionState, eventType: any)
    }

    public init(
        lockOnSleep: Bool = true,
        lockOnScreenLock: Bool = true,
        idleTimeout: IdleTimeout = .fifteenMinutes,
        workspaceCenter: NotificationCenter = NSWorkspace.shared.notificationCenter,
        distributedCenter: NotificationCenter = DistributedNotificationCenter.default(),
        appCenter: NotificationCenter = NotificationCenter.default,
        idleSeconds: @escaping @Sendable () -> TimeInterval = AutoLockController.systemIdleSeconds,
        pollInterval: TimeInterval = 15
    ) {
        self.lockOnSleep = lockOnSleep
        self.lockOnScreenLock = lockOnScreenLock
        self.idleTimeout = idleTimeout
        self.workspaceCenter = workspaceCenter
        self.distributedCenter = distributedCenter
        self.appCenter = appCenter
        self.idleSeconds = idleSeconds
        self.pollInterval = pollInterval
    }

    public func start(withTimer: Bool = true) {
        guard !isRunning else { return }
        isRunning = true
        observe(workspaceCenter, NSWorkspace.willSleepNotification) { $0.handle(.sleep) }
        observe(distributedCenter, Self.screenLockedNotification) { $0.handle(.screenLocked) }
        observe(appCenter, NSApplication.willTerminateNotification) { $0.handle(.terminate) }
        if withTimer {
            let t = Timer(timeInterval: pollInterval, repeats: true) { [weak self] _ in
                MainActor.assumeIsolated { self?.checkIdle() }
            }
            t.tolerance = pollInterval / 3
            RunLoop.main.add(t, forMode: .common)
            timer = t
        }
    }

    public func stop() {
        for (center, token) in observers { center.removeObserver(token) }
        observers.removeAll()
        timer?.invalidate()
        timer = nil
        isRunning = false
    }

    private func observe(
        _ center: NotificationCenter, _ name: Notification.Name, _ action: @escaping @MainActor (AutoLockController) -> Void
    ) {
        let token = center.addObserver(forName: name, object: nil, queue: nil) { [weak self] _ in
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
        observers.append((center, token))
    }

    /// Handles one trigger, applying the settings.
    public func handle(_ reason: AutoLockReason) {
        switch reason {
        case .sleep: guard lockOnSleep, isArmed else { return }
        case .screenLocked: guard lockOnScreenLock, isArmed else { return }
        case .idle: guard isArmed, idleTimeout.seconds != nil else { return }
        case .terminate: break
        }
        onLock?(reason)
    }

    /// Fires `.idle` once when the HID idle time reaches the timeout; re-arms after new input.
    public func checkIdle() {
        guard let limit = idleTimeout.seconds, isArmed else { return }
        let idle = idleSeconds()
        if idle >= limit {
            if !idleFired {
                idleFired = true
                handle(.idle)
            }
        } else {
            idleFired = false
        }
    }
}
