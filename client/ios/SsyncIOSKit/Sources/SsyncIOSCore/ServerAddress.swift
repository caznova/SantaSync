import Foundation
import Network

public enum ServerAddress {
    /// Validate the literal credential destination. Never use a parser that discards fragments,
    /// resolves dot segments or unescapes the path before validation (ssync-net/address.rs).
    public static func normalize(_ raw: String) throws -> String {
        let value = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let separator = value.range(of: "://") else { throw SsyncClientError.invalidServer }
        let scheme = value[..<separator.lowerBound].lowercased()
        guard scheme == "http" || scheme == "https" else { throw SsyncClientError.invalidServer }
        let rest = value[separator.upperBound...]
        let parts = rest.split(separator: "/", omittingEmptySubsequences: false)
        guard let authority = parts.first, !authority.isEmpty else { throw SsyncClientError.invalidServer }
        let port: Substring?
        if authority.first == "[" {
            guard let end = authority.firstIndex(of: "]"),
                  !authority.contains("%"), IPv6Address(String(authority[authority.index(after: authority.startIndex)..<end])) != nil
            else { throw SsyncClientError.invalidServer }
            let suffix = authority[authority.index(after: end)...]
            guard suffix.isEmpty || suffix.first == ":" else { throw SsyncClientError.invalidServer }
            port = suffix.isEmpty ? nil : suffix.dropFirst()
        } else {
            let fields = authority.split(separator: ":", maxSplits: 1, omittingEmptySubsequences: false)
            let host = fields[0], short = host.last == "." ? host.dropLast() : host
            let labels = short.split(separator: ".", omittingEmptySubsequences: false)
            guard !short.isEmpty, labels.allSatisfy({ !$0.isEmpty }),
                  host.utf8.allSatisfy({ asciiAlphaNumeric($0) || "-_.".utf8.contains($0) }) else { throw SsyncClientError.invalidServer }
            if labels.allSatisfy({ label in label.allSatisfy(\.isNumber) || (label.lowercased().hasPrefix("0x") && label.dropFirst(2).allSatisfy(\.isHexDigit)) }) {
                guard host == short, labels.count == 4, labels.allSatisfy({ UInt8($0) != nil }) else { throw SsyncClientError.invalidServer }
            }
            port = fields.count == 2 ? fields[1] : nil
        }
        if let port {
            guard port.utf8.allSatisfy({ (48...57).contains($0) }), let n = UInt16(port), n != 0 else { throw SsyncClientError.invalidServer }
        }
        if !(parts.count == 2 && parts[1].isEmpty) {
            for part in parts.dropFirst() {
                guard !part.isEmpty, part != ".", part != "..", part.utf8.allSatisfy({ asciiAlphaNumeric($0) || "-._~!$&'()*+,;=:@".utf8.contains($0) }) else { throw SsyncClientError.invalidServer }
            }
        }
        return scheme + "://" + rest
    }

    /// Identity of the authenticated HTTP destination, matching Core's admission scope:
    /// canonical scheme/host/effective port and the normalized deployment prefix.
    /// This is intentionally separate from `normalize`, which preserves the caller's
    /// literal endpoint for the native client.
    public static func admissionScope(_ raw: String) throws -> String {
        let normalized = try normalize(raw)
        let separator = normalized.range(of: "://")!
        let scheme = String(normalized[..<separator.lowerBound])
        let rest = normalized[separator.upperBound...]
        let parts = rest.split(separator: "/", omittingEmptySubsequences: false)
        let authority = parts[0]
        let host: String
        let portText: Substring?
        if authority.first == "[" {
            let end = authority.firstIndex(of: "]")!
            let address = IPv6Address(String(authority[authority.index(after: authority.startIndex)..<end]))!
            host = "[" + canonicalIPv6(address) + "]"
            let suffix = authority[authority.index(after: end)...]
            portText = suffix.isEmpty ? nil : suffix.dropFirst()
        } else {
            let fields = authority.split(separator: ":", maxSplits: 1, omittingEmptySubsequences: false)
            let rawHost = String(fields[0])
            let labels = rawHost.split(separator: ".", omittingEmptySubsequences: false)
            let octets = labels.compactMap { UInt8($0) }
            if labels.count == 4, octets.count == 4 {
                host = octets.map(String.init).joined(separator: ".")
            } else {
                host = rawHost.lowercased()
            }
            portText = fields.count == 2 ? fields[1] : nil
        }
        let port = portText.flatMap { UInt16($0) }.map(String.init)
            ?? (scheme == "https" ? "443" : "80")
        var prefix = parts.dropFirst().filter { !$0.isEmpty }.map(String.init)
        if prefix.last != "v1" { prefix.append("v1") }
        return "\(scheme)://\(host):\(port)/\(prefix.joined(separator: "/"))"
    }

    private static func canonicalIPv6(_ address: IPv6Address) -> String {
        let bytes = Array(address.rawValue)
        if bytes.prefix(10).allSatisfy({ $0 == 0 }), bytes[10] == 0xff, bytes[11] == 0xff {
            return "::ffff:" + bytes[12...15].map(String.init).joined(separator: ".")
        }
        let words = stride(from: 0, to: 16, by: 2).map { Int(bytes[$0]) << 8 | Int(bytes[$0 + 1]) }
        var bestStart: Int?; var bestLength = 1; var index = 0
        while index < words.count {
            guard words[index] == 0 else { index += 1; continue }
            let start = index
            while index < words.count && words[index] == 0 { index += 1 }
            if index - start > bestLength { bestStart = start; bestLength = index - start }
        }
        guard let start = bestStart else { return words.map { String($0, radix: 16) }.joined(separator: ":") }
        let left = words[..<start].map { String($0, radix: 16) }.joined(separator: ":")
        let right = words[(start + bestLength)...].map { String($0, radix: 16) }.joined(separator: ":")
        return left + "::" + right
    }

    private static func asciiAlphaNumeric(_ byte: UInt8) -> Bool {
        (65...90).contains(byte) || (97...122).contains(byte) || (48...57).contains(byte)
    }

    public static func isInsecureHTTP(_ raw: String) -> Bool {
        raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased().hasPrefix("http://")
    }

    public static func warnIfPlainHTTP(_ raw: String) -> Bool {
        (try? normalize(raw).hasPrefix("http://")) ?? false
    }
}
