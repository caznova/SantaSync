import Foundation

public struct TransferWindow: Sendable, Hashable {
    public var startMinute: UInt16
    public var endMinute: UInt16
    public init(startMinute: UInt16, endMinute: UInt16) { self.startMinute = startMinute; self.endMinute = endMinute }

    public static let maximumCount = 32

    public var isValid: Bool {
        startMinute < 1440 && endMinute <= 1440 && startMinute != endMinute
    }

    public init?(startUTC: String, endUTC: String) {
        guard let start = Self.parse(startUTC), let end = Self.parse(endUTC) else { return nil }
        self.init(startMinute: start, endMinute: end)
        guard isValid else { return nil }
    }

    private static func parse(_ text: String) -> UInt16? {
        let bytes = Array(text.utf8)
        guard bytes.count == 5, bytes[2] == 58,
              [bytes[0], bytes[1], bytes[3], bytes[4]].allSatisfy({ (48...57).contains($0) }) else { return nil }
        let hours = UInt16(bytes[0] - 48) * 10 + UInt16(bytes[1] - 48)
        let minutes = UInt16(bytes[3] - 48) * 10 + UInt16(bytes[4] - 48)
        guard minutes < 60 else { return nil }
        return hours * 60 + minutes
    }

    public static func utcText(_ minute: UInt16) -> String {
        String(format: "%02d:%02d", Int(minute / 60), Int(minute % 60))
    }
}
public enum NetworkClass: String, Sendable, Hashable, CaseIterable {
    case unknown, offline, wifi, lan, cellular

    /// Expensive Wi-Fi (for example, a phone hotspot) must not satisfy a Wi-Fi-only policy.
    public static func classify(
        satisfied: Bool, wired: Bool, wifi: Bool, cellular: Bool, expensive: Bool
    ) -> Self {
        guard satisfied else { return .offline }
        if wired { return .lan }
        if wifi { return expensive ? .cellular : .wifi }
        if cellular { return .cellular }
        return .unknown
    }
}
public enum DurableTransferState: String, Sendable, Codable, Hashable {
    case queued, running, done, failed, cancelled
}
public struct DurableTransferJob: Sendable, Codable, Hashable, Identifiable {
    public var id: UInt64
    public var state: DurableTransferState
    public var parentID: String
    public var name: String
    public var size: UInt64
    public var bytesDone: UInt64
    public var nodeID: String?
    public var error: String?
    enum CodingKeys: String, CodingKey {
        case id, state, name, size, error
        case parentID = "parent_id", bytesDone = "bytes_done", nodeID = "node_id"
    }
}
public struct DurableTransferList: Sendable, Codable, Hashable { public var jobs: [DurableTransferJob] }
/// Aggregate progress for the current Core group; per-file bytes come from the job rows.
public struct DurableTransferProgress: Sendable, Codable, Hashable {
    public var bytesDone: UInt64
    public var bytesTotal: UInt64
    enum CodingKeys: String, CodingKey { case bytesDone = "bytes_done", bytesTotal = "bytes_total" }
}
public struct DurableRunResult: Sendable, Codable, Hashable {
    public var done: UInt64
    public var jobs: [DurableTransferJob]
}
public struct ActiveFolderResult: Sendable, Codable, Hashable {
    public var folderID: String?
    enum CodingKeys: String, CodingKey { case folderID = "folder_id" }
}
public struct PolicyBlockResult: Sendable, Codable, Hashable {
    public var block: String?
    private enum CodingKeys: String, CodingKey { case block }

    public init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        // Explicit null means admitted; a malformed reply must not start a transfer.
        block = try container.decode(Optional<String>.self, forKey: .block)
    }

    public func encode(to encoder: any Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(block, forKey: .block)
    }
}
