// Phase 3 transfer schedule (CLIENT_API §7.3): host-side helpers for the daily **UTC**
// policy windows — the Settings editor's text parsing/formatting, the persisted
// preference encoding, and a pure mirror of Core's admission decision for display and
// tests. Core remains the only evaluator that gates work; nothing here converts time
// zones, consults the device calendar, or creates a timer of its own.
import Foundation

public extension VaultTimeWindow {
    /// The UTC minute of the day (0...1439) of a wall-clock instant, exactly as Core derives it.
    /// A clock before the Unix epoch (or not finite) has no minute: Core treats that as missing
    /// wall time and blocks scheduled work, so it must not be shown as minute zero.
    static func utcMinute(of date: Date) -> UInt16? {
        let seconds = date.timeIntervalSince1970
        guard seconds.isFinite, seconds >= 0, seconds < 9.0e15 else { return nil }
        return UInt16((UInt64(seconds.rounded(.down)) / 60) % 1440)
    }

    /// `HH:MM` in UTC for a minute since midnight. 1440 renders as `24:00` (the end of the day).
    static func clockLabel(minute: UInt16) -> String { String(format: "%02d:%02d", minute / 60, minute % 60) }

    var startLabel: String { Self.clockLabel(minute: startMinute) }
    var endLabel: String { Self.clockLabel(minute: endMinute) }

    /// `true` when the window wraps past midnight (start > end).
    var crossesMidnight: Bool { startMinute > endMinute }

    /// Length of the window in minutes.
    var durationMinutes: Int { crossesMidnight ? Int(1440 - startMinute + endMinute) : Int(endMinute - startMinute) }

    /// Half-open membership with midnight crossing, mirroring Core `TransferPolicy::blocked`:
    /// `start < end` is `[start, end)`; otherwise `>= start || < end`. `end == 0` therefore
    /// means "until midnight" exactly like `1440`.
    func contains(_ minute: UInt16) -> Bool {
        guard minute < 1440 else { return false }
        return startMinute < endMinute ? (minute >= startMinute && minute < endMinute)
                                       : (minute >= startMinute || minute < endMinute)
    }

    /// Parses a UTC clock as `H:MM` or `HH:MM` into minutes since midnight. `24:00` is the end
    /// of the day (1440); `24:01`, minutes above 59, signs and non-ASCII digits are rejected.
    static func parseClock(_ text: String) -> UInt16? {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        let parts = trimmed.split(separator: ":", omittingEmptySubsequences: false)
        guard parts.count == 2, (1...2).contains(parts[0].count), parts[1].count == 2,
              parts.allSatisfy({ VaultTimeWindow.asciiDigits($0) }) else { return nil }
        let hour = Int(parts[0])!, minute = Int(parts[1])!
        guard (0...24).contains(hour), (0...59).contains(minute) else { return nil }
        let total = hour * 60 + minute
        return total <= 1440 ? UInt16(total) : nil
    }

    /// ASCII `0...9` only: no signs, separators, whitespace or other Unicode digits.
    fileprivate static func asciiDigits(_ text: some StringProtocol) -> Bool {
        !text.isEmpty && text.allSatisfy { $0.isASCII && $0.isNumber }
    }
}

public extension VaultTransferPolicy {
    /// The persisted form of the windows: `"start-end,start-end"` in UTC minutes, for example
    /// `"0-360,1380-1440"`. The empty list is the empty string.
    static func encodeWindows(_ windows: [VaultTimeWindow]) -> String {
        windows.map { "\($0.startMinute)-\($0.endMinute)" }.joined(separator: ",")
    }

    /// Decodes the persisted form. Returns nil unless *every* entry is well-formed and the whole
    /// list is a valid policy (at most `maxWindows`, every window valid): a partly corrupted
    /// schedule is never trusted as a shorter one. The value is machine-written, so it is
    /// parsed strictly (no whitespace or sign tolerance); only the empty string means no windows.
    static func decodeWindows(_ encoded: String) -> [VaultTimeWindow]? {
        if encoded.isEmpty { return [] }
        var windows: [VaultTimeWindow] = []
        for entry in encoded.split(separator: ",", omittingEmptySubsequences: false) {
            let pair = entry.split(separator: "-", omittingEmptySubsequences: false)
            guard pair.count == 2, pair.allSatisfy(VaultTimeWindow.asciiDigits),
                  let start = UInt16(pair[0]), let end = UInt16(pair[1]) else { return nil }
            windows.append(VaultTimeWindow(startMinute: start, endMinute: end))
        }
        guard VaultTransferPolicy(windows: windows).isValid else { return nil }
        return windows
    }

    /// Pure mirror of Core's admission decision, in its precedence: pause, then network
    /// (offline always; unknown/cellular when Wi-Fi/LAN-only), then schedule. A missing wall
    /// clock minute fails closed for scheduled work, as it does in Core.
    func block(network: VaultNetworkClass, utcMinute: UInt16?) -> VaultPolicyBlock? {
        if paused { return .paused }
        if network == .offline || (wifiLanOnly && network != .wifi && network != .lan) { return .network }
        if !windows.isEmpty && !(utcMinute.map { minute in windows.contains { $0.contains(minute) } } ?? false) {
            return .schedule
        }
        return nil
    }

    /// The schedule's contribution alone (ignoring pause and network): `.schedule` when
    /// `minute` is outside every window, nil when windows admit it (or there are none).
    func scheduleBlock(utcMinute: UInt16?) -> VaultPolicyBlock? {
        VaultTransferPolicy(windows: windows).block(network: .wifi, utcMinute: utcMinute)
    }

    /// The next instant at which the schedule decision can change: the first UTC minute boundary
    /// at a window start or end strictly after `date` (today or tomorrow). Returns `date` itself
    /// when there are no windows, so a caller without a schedule never waits.
    static func nextBoundary(after date: Date, windows: [VaultTimeWindow]) -> Date {
        guard !windows.isEmpty else { return date }
        let seconds = date.timeIntervalSince1970
        guard seconds.isFinite, seconds < 9.0e15 else { return date }
        // Before the epoch Core has no wall-clock minute and blocks; minute zero is the first
        // instant at which that can change.
        guard seconds >= 0 else { return Date(timeIntervalSince1970: 1) }
        let absoluteMinute = UInt64(seconds.rounded(.down)) / 60
        let dayStart = absoluteMinute - (absoluteMinute % 1440)
        // `end == 0` and `end == 1440` are both the midnight boundary.
        let boundaries = Set(windows.flatMap { [UInt64($0.startMinute), UInt64($0.endMinute % 1440)] })
        var next: UInt64?
        for boundary in boundaries {
            for day in UInt64(0)...1 {
                let candidate = dayStart + day * 1440 + boundary
                if candidate > absoluteMinute { next = min(next ?? .max, candidate) }
            }
        }
        guard let next else { return date }
        // One second past the minute boundary: Core derives the minute from wall time, and the
        // timer must observe the *new* minute even with a slightly early wake-up.
        return Date(timeIntervalSince1970: TimeInterval(next * 60 + 1))
    }
}
