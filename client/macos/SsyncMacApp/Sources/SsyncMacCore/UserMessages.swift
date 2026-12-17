import Foundation

/// Turns errors into messages that say what happened and what the user can do. Never includes secrets.
public enum UserMessages {
    public static func describe(_ error: DaemonError) -> String {
        var detail = error.message.trimmingCharacters(in: .whitespacesAndNewlines)
        let base: String
        switch error.code {
        case .notConfigured: base = "This Mac is not set up yet. Enter the server and join or create a vault."
        case .locked: base = "The vault is locked. Unlock it and try again."
        case .wrongPassword: base = "The password or key is not correct."
        case .network: base = "The server cannot be reached. Check the address and your connection, then retry."
        case .unauthorized: base = "The server refused the token. Check the bearer token."
        case .protocol: base = "The server or helper answered in an unexpected way. Update sSync and retry."
        case .notFound: base = "Not found."
        case .invalidArgument: base = "The request was not accepted."
        case .corrupt:
            base = "Local vault data is damaged. Nothing was deleted; you can reset the local vault in Settings."
        case .noSpace: base = "The disk is full. Clear the cache or free some space."
        case .io: base = "A file could not be read or written."
        case .cancelled: base = "Cancelled."
        case .mountFailed: base = "The vault could not be mounted. Check that the mount folder exists and is empty."
        case .alreadyMounted: base = "The vault is already mounted."
        case .internal: base = "Something went wrong in the sSync helper."
        case .forbidden:
            base =
                "This server token is read-only. You can browse, preview, export and pin files, but changes need a token with write access."
        case .conflict:
            base = "The server reported a conflict. Review the vault state and retry when the conflicting change is resolved."
        case .policyBlocked:
            base = "Transfers are held by your transfer settings (paused, network or schedule). Start the queue again when those settings allow it."
        case .uploadBusy:
            // Shared by durable and one-shot paths; do not promise automatic retry.
            base = "The server is busy with other uploads right now. Retry when the server's waiting period has passed."
            if let ms = error.retryAfterMs { detail = "retry after \(retryDelay(ms: ms))" }
        case .rateLimited:
            base = "The server is rate limiting requests right now. Retry when the server's waiting period has passed."
            if let ms = error.retryAfterMs { detail = "retry after \(retryDelay(ms: ms))" }
        case .unknown: base = "The sSync helper reported an error."
        }
        return detail.isEmpty ? base : "\(base) (\(detail))"
    }

    /// "1 s", "45 s", "2 min", "1 h 05 min" for a server-stated `Retry-After` in milliseconds (rounded up).
    public static func retryDelay(ms: UInt64) -> String {
        let s = Int(clamping: ms / 1000 + (ms % 1000 == 0 ? 0 : 1))
        if s < 60 { return "\(s) s" }
        let minutes = (s + 59) / 60
        if minutes < 60 { return "\(minutes) min" }
        let remainder = minutes % 60
        return "\(minutes / 60) h \(remainder < 10 ? "0" : "")\(remainder) min"
    }

    public static func describe(_ error: any Error) -> String {
        if let e = error as? DaemonError { return describe(e) }
        if let e = error as? SessionKeyStoreError { return e.errorDescription ?? "Touch ID failed." }
        return error.localizedDescription
    }

    public static func bytes(_ count: UInt64) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(clamping: count), countStyle: .file)
    }

    public static func count(_ n: UInt64, _ singular: String, _ plural: String? = nil) -> String {
        "\(n.formatted()) \(n == 1 ? singular : (plural ?? singular + "s"))"
    }

    /// `1:05` / `1:02:03` for a duration in milliseconds.
    public static func duration(ms: UInt64) -> String {
        let total = Int(ms / 1000)
        let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60)
        return h > 0 ? String(format: "%d:%02d:%02d", h, m, s) : String(format: "%d:%02d", m, s)
    }

    public static func date(_ date: Date?) -> String {
        guard let date else { return "—" }
        return date.formatted(date: .abbreviated, time: .shortened)
    }

    public static let searchScopeNote = "Searches file and folder names only, never file contents."
    public static let noSpaceAfterEviction =
        "Not enough free space on this Mac. Downloads stopped to keep the minimum free space. Free some space or lower the reserve in Storage."

    /// "12 s left", "4 min left", "1 h 05 min left"; empty when unknown.
    public static func eta(_ seconds: Double?) -> String {
        guard let seconds, seconds.isFinite, seconds >= 0 else { return "" }
        let s = Int(seconds.rounded(.up))
        if s < 60 { return "\(max(1, s)) s left" }
        if s < 3600 { return "\((s + 59) / 60) min left" }
        return String(format: "%d h %02d min left", s / 3600, (s % 3600) / 60)
    }

    /// "64%" for a 0...1 fraction.
    public static func percent(_ fraction: Double) -> String {
        guard fraction.isFinite else { return "0%" }
        return "\(Int((min(1, max(0, fraction)) * 100).rounded(.down)))%"
    }

    public static func rate(_ bytesPerSecond: Double) -> String {
        guard bytesPerSecond.isFinite, bytesPerSecond > 0 else { return "" }
        return bytes(UInt64(bytesPerSecond)) + "/s"
    }
}
