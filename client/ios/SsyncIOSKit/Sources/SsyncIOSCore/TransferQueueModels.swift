// Phase 3 app-level models for the durable upload queue, focus and transfer policy
// (CLIENT_API §7.1–7.3). These mirror the generated UniFFI records; like the other
// `Vault*` models they are `Sendable`, `Hashable` value types and never carry secrets.
//
// Queue rows live encrypted in SQLCipher (Core-owned). The *source association* for
// each job id is host-owned and lives in `DurableUploadSources`, never in these values.
import Foundation
import SsyncBindings

// MARK: - Durable transfer queue (§7.1)

public enum VaultTransferKind: String, Sendable, Hashable, CaseIterable {
    case upload

    public init(_ kind: SsyncBindings.TransferKind) {
        switch kind { case .upload: self = .upload }
    }
}

public enum VaultTransferState: String, Sendable, Hashable, CaseIterable {
    case queued
    case running
    case done
    case failed
    case cancelled

    public init(_ state: SsyncBindings.TransferState) {
        switch state {
        case .queued: self = .queued
        case .running: self = .running
        case .done: self = .done
        case .failed: self = .failed
        case .cancelled: self = .cancelled
        }
    }

    /// Rows that still have work to do and a journal to resume from.
    public var isUnfinished: Bool { self == .queued || self == .running || self == .failed || self == .cancelled }
}

/// One durable queue row. `bytesDone` is the journaled (acknowledged) progress; `nodeID`
/// is set only once an upload published. `error` is Core's display-safe failure text.
public struct VaultTransferJob: Sendable, Hashable, Identifiable {
    public var id: UInt64
    public var kind: VaultTransferKind
    public var state: VaultTransferState
    public var parentID: String
    public var name: String
    public var size: UInt64
    public var bytesDone: UInt64
    public var nodeID: String
    public var error: String?

    public init(id: UInt64, kind: VaultTransferKind, state: VaultTransferState, parentID: String, name: String,
                size: UInt64, bytesDone: UInt64, nodeID: String, error: String? = nil) {
        self.id = id; self.kind = kind; self.state = state; self.parentID = parentID; self.name = name
        self.size = size; self.bytesDone = bytesDone; self.nodeID = nodeID; self.error = error
    }

    public init(_ job: SsyncBindings.TransferJob) {
        self.init(id: job.id, kind: VaultTransferKind(job.kind), state: VaultTransferState(job.state),
                  parentID: job.parentId, name: job.name, size: job.size, bytesDone: job.bytesDone,
                  nodeID: job.nodeId, error: job.error)
    }
}

// MARK: - Focus (§7.2)

/// Resolves the source of a queued job at run time. A durable job never owns a platform
/// handle: after a restart the host re-opens the source by job id, and the driver checks
/// the size and revalidates recorded chunk digests as it reads. An error from `open`
/// fails only that job.
public protocol VaultTransferSources: Sendable {
    func open(job: UInt64) throws -> any VaultByteSource
}

// MARK: - Transfer policy (§7.3)

/// Host-reported interface classification. Core does not infer connectivity.
public enum VaultNetworkClass: String, Sendable, Hashable, CaseIterable {
    case unknown
    case offline
    case wifi
    case lan
    case cellular

    public init(_ network: SsyncBindings.NetworkClass) {
        switch network {
        case .unknown: self = .unknown
        case .offline: self = .offline
        case .wifi: self = .wifi
        case .lan: self = .lan
        case .cellular: self = .cellular
        }
    }

    public var ffi: SsyncBindings.NetworkClass {
        switch self {
        case .unknown: return .unknown
        case .offline: return .offline
        case .wifi: return .wifi
        case .lan: return .lan
        case .cellular: return .cellular
        }
    }
}

/// Why admission currently refuses new network work, in Core's precedence order.
public enum VaultPolicyBlock: String, Sendable, Hashable, CaseIterable {
    case paused
    case network
    case schedule

    public init(_ block: SsyncBindings.PolicyBlock) {
        switch block {
        case .paused: self = .paused
        case .network: self = .network
        case .schedule: self = .schedule
        }
    }

    public var ffi: SsyncBindings.PolicyBlock {
        switch self {
        case .paused: return .paused
        case .network: return .network
        case .schedule: return .schedule
        }
    }

    /// Localization key for the row/banner explaining a `policyBlocked` stop.
    public var localizationKey: String { "transfer.policyBlocked.\(rawValue)" }

    /// English message for the paused row; the app localizes it through `VaultMessage`.
    public var message: String {
        switch self {
        case .paused: "Transfers are paused. Resume them in Settings."
        case .network: "Transfers wait for Wi-Fi or LAN. The queue keeps its progress."
        case .schedule: "Transfers wait for the allowed time window. The queue keeps its progress."
        }
    }
}

/// A daily **UTC**, half-open interval. Start is 0...1439, end is 0...1440; start > end
/// crosses midnight and equal endpoints are rejected. Core performs no timezone conversion.
public struct VaultTimeWindow: Sendable, Hashable {
    public var startMinute: UInt16
    public var endMinute: UInt16

    public init(startMinute: UInt16, endMinute: UInt16) {
        self.startMinute = startMinute; self.endMinute = endMinute
    }

    public init(_ window: SsyncBindings.TimeWindow) {
        self.init(startMinute: window.startMinute, endMinute: window.endMinute)
    }

    public var isValid: Bool { Self.validRange.contains(startMinute) && (0...1440).contains(endMinute) && startMinute != endMinute }
    public static let validRange: ClosedRange<UInt16> = 0...1439

    var ffi: SsyncBindings.TimeWindow { SsyncBindings.TimeWindow(startMinute: startMinute, endMinute: endMinute) }
}

/// Session-local transfer policy: explicit pause, Wi-Fi/LAN-only admission and allowed
/// UTC windows (ORed, at most 32; empty means all day). Core evaluates it on every
/// admission; a block suspends new network work without discarding queued work.
public struct VaultTransferPolicy: Sendable, Hashable {
    public static let maxWindows = 32
    public static let unrestricted = VaultTransferPolicy()
    public var paused: Bool
    public var wifiLanOnly: Bool
    public var windows: [VaultTimeWindow]

    public init(paused: Bool = false, wifiLanOnly: Bool = false, windows: [VaultTimeWindow] = []) {
        self.paused = paused; self.wifiLanOnly = wifiLanOnly; self.windows = windows
    }

    public init(_ policy: SsyncBindings.TransferPolicy) {
        self.init(paused: policy.paused, wifiLanOnly: policy.wifiLanOnly, windows: policy.windows.map(VaultTimeWindow.init))
    }

    /// Core rejects invalid updates as atomic no-ops; the host validates first so a bad
    /// preference never silently leaves a stale policy in force.
    public var isValid: Bool { windows.count <= Self.maxWindows && windows.allSatisfy(\.isValid) }

    public var ffi: SsyncBindings.TransferPolicy {
        SsyncBindings.TransferPolicy(paused: paused, wifiLanOnly: wifiLanOnly, windows: windows.map(\.ffi))
    }
}
