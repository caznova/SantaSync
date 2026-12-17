import Foundation

/// The schedule editor's text before it becomes a confirmed policy. The wire contract is
/// `TransferWindow` (UTC `HH:mm`, start inclusive, end exclusive, end before start wraps midnight,
/// `24:00` only as an end); a draft only tracks what the user typed.
public struct ScheduleDraft: Sendable, Hashable {
    public struct Row: Sendable, Hashable, Identifiable {
        public let id: UUID
        public var start: String
        public var end: String
        /// Nil while the text is not a valid window (including equal start and end).
        public var window: TransferWindow? { TransferWindow(startUTC: start, endUTC: end) }

        public init(id: UUID = UUID(), start: String, end: String) {
            self.id = id
            self.start = start
            self.end = end
        }
    }

    public static let newWindowStart = "09:00"
    public static let newWindowEnd = "17:00"

    public var rows: [Row]

    public init(windows: [TransferWindow] = []) {
        rows = windows.map { Row(start: TransferWindow.utcText($0.startMinute), end: TransferWindow.utcText($0.endMinute)) }
    }

    /// Every window in row order, or nil while any row is not a valid window.
    public var windows: [TransferWindow]? {
        let parsed = rows.compactMap(\.window)
        return parsed.count == rows.count ? parsed : nil
    }

    public var canAddRow: Bool { rows.count < TransferWindow.maximumCount }
    /// Apply needs valid text in every row; an empty draft means "all day".
    public var canApply: Bool { windows != nil }

    public mutating func addRow() {
        guard canAddRow else { return }
        rows.append(Row(start: Self.newWindowStart, end: Self.newWindowEnd))
    }

    public mutating func removeRow(id: UUID) { rows.removeAll { $0.id == id } }

    /// The queue pane's one-line description of the confirmed schedule.
    public static func summary(_ windows: [TransferWindow]) -> String {
        windows.isEmpty ? "All day" : "\(windows.count) UTC window\(windows.count == 1 ? "" : "s")"
    }
}

/// Why the persistent queue is not being admitted right now, as the queue pane says it. The local
/// reasons (paused, offline, Wi-Fi/Ethernet-only) come first; then the helper's `transfer_policy_block`
/// code. Nil means nothing is blocking.
public enum DurablePolicyBlock {
    public static func message(helperBlock: String?, paused: Bool, wifiLANOnly: Bool, network: NetworkClass) -> String? {
        if paused { return "Queue paused" }
        if network == .offline { return "No network connection" }
        if wifiLANOnly, network != .wifi, network != .lan { return "Waiting for Wi-Fi or Ethernet" }
        switch helperBlock {
        case "schedule": return "Outside the allowed UTC schedule"
        case "paused": return "Queue paused"
        case "network": return "Waiting for an allowed network"
        default: return nil
        }
    }
}
