import Foundation
// A credential-free UI fixture (Queue or Recovery) contains no login-item service at all: its app
// injects one, and the import is what links ServiceManagement.
#if !(SSYNC_QUEUE_UI_FIXTURE || SSYNC_RECOVERY_UI_FIXTURE)
import ServiceManagement
#endif

/// Registers the app as a login item. Abstracted so the view model is testable without touching the system.
@MainActor
public protocol LaunchAtLoginService: AnyObject {
    /// True when the app is registered (or waiting for the user's approval in System Settings).
    var isEnabled: Bool { get }
    /// Registers or unregisters the app. Throws when the system refuses.
    func setEnabled(_ enabled: Bool) throws
}

/// The real implementation, backed by `SMAppService.mainApp`.
///
/// An unsigned or non-bundled binary (tests, `swift run`) is never registered: `isEnabled` stays false and
/// `setEnabled` throws a readable error instead of crashing.
#if !(SSYNC_QUEUE_UI_FIXTURE || SSYNC_RECOVERY_UI_FIXTURE)
@MainActor
public final class SMAppServiceLaunchAtLogin: LaunchAtLoginService {
    public init() {}

    private var isBundledApp: Bool {
        Bundle.main.bundleURL.pathExtension == "app" && Bundle.main.bundleIdentifier != nil
    }

    public var isEnabled: Bool {
        guard isBundledApp else { return false }
        switch SMAppService.mainApp.status {
        case .enabled, .requiresApproval: return true
        default: return false
        }
    }

    public func setEnabled(_ enabled: Bool) throws {
        guard isBundledApp else {
            throw DaemonError(code: .invalidArgument, message: "Open at Login needs the sSync app bundle.")
        }
        if enabled {
            if SMAppService.mainApp.status != .enabled { try SMAppService.mainApp.register() }
        } else if SMAppService.mainApp.status != .notRegistered {
            try SMAppService.mainApp.unregister()
        }
    }
}
#endif
