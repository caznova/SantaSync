// File and folder name validation with Unicode-aware collision detection.
import Foundation

public enum NameValidator {
    /// Maximum accepted name length (after NFC normalization).
    public static let maxLength = 255

    /// Normalizes a candidate name to NFC and validates it.
    ///
    /// Mirrors the vault writer's NFC, separator, NUL and UTF-8 byte-length checks.
    ///
    /// - Returns: The NFC-normalized name.
    /// - Throws: `SsyncClientError.invalidName`.
    public static func validate(_ raw: String) throws -> String {
        let name = raw.precomposedStringWithCanonicalMapping
        guard !name.isEmpty else { throw SsyncClientError.invalidName }
        guard name != "." && name != ".." else { throw SsyncClientError.invalidName }
        if name.utf8.contains(47) || name.utf8.contains(0) {
            throw SsyncClientError.invalidName
        }
        guard name.utf8.count <= maxLength else { throw SsyncClientError.invalidName }
        return name
    }

    /// A local destination must also be representable as a single filesystem leaf.
    public static func exportLeaf(_ raw: String) throws -> String {
        // Backslash is a literal byte in a Darwin filename, not a separator.
        try validate(raw)
    }

    /// `leaf` is an already validated export name. Budget in bytes, truncate only at
    /// Character boundaries. A leading or trailing dot alone does not make an extension.
    public static func collisionCandidate(_ leaf: String, index: Int, maxUTF8Bytes: Int = 255) -> String {
        precondition(maxUTF8Bytes >= 0)
        let suffix = " (\(index))"
        guard suffix.utf8.count <= maxUTF8Bytes else { return String(String(index).suffix(maxUTF8Bytes)) }
        var base = leaf[...], ext = ""[...], remaining = maxUTF8Bytes - suffix.utf8.count
        if let dot = leaf.lastIndex(of: "."), dot != leaf.startIndex, leaf.index(after: dot) != leaf.endIndex {
            base = leaf[..<dot]
            if leaf[dot...].utf8.count <= remaining { ext = leaf[dot...]; remaining -= ext.utf8.count }
        }
        var end = base.startIndex
        while end < base.endIndex {
            let next = base.index(after: end), bytes = base[end..<next].utf8.count
            guard bytes <= remaining else { break }
            remaining -= bytes; end = next
        }
        return base[..<end] + suffix + ext
    }

    /// Swift String equality compares canonically equivalent scalar sequences.
    public static func collides(_ candidate: String, withSiblings siblings: [String]) -> Bool {
        siblings.contains(candidate)
    }

    /// Throws `nameExists` when `candidate` collides with a sibling.
    /// `ignore` may hold the current name of the node being renamed (self-collision is fine).
    public static func checkCollision(_ candidate: String, siblings: [String], ignoring ignore: String? = nil) throws {
        let others = siblings.filter { $0 != ignore }
        if collides(candidate, withSiblings: others) {
            throw SsyncClientError.nameExists
        }
    }

    /// The range of the base name (without extension) inside `name`, for rename UI pre-selection.
    ///
    /// Examples: `"photo.jpg"` → range of `"photo"`; `".gitignore"` → the whole name;
    /// `"archive.tar.gz"` → range of `"archive.tar"`; `"folder"` → the whole name.
    public static func baseNameRange(in name: String) -> Range<String.Index> {
        let ns = name as NSString
        let ext = ns.pathExtension
        guard !ext.isEmpty, name != ".\(ext)", ns.deletingPathExtension.count > 0 else {
            return name.startIndex..<name.endIndex
        }
        let base = ns.deletingPathExtension
        return name.startIndex..<name.index(name.startIndex, offsetBy: base.count)
    }
}
