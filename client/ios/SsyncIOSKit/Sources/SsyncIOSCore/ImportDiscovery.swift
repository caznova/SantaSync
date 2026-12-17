import Darwin
import Foundation
import os

/// A single allowance for the whole picker operation, including empty folders and selected roots.
public final class ImportDirectoryBudget: Sendable {
    public struct LimitExceeded: Error {}
    public static let maxDepth = 64, maxEntries = 5_000
    private let depthLimit: Int, entryLimit: Int
    private let count = OSAllocatedUnfairLock(initialState: 0)

    public convenience init() { self.init(maxDepth: Self.maxDepth, maxEntries: Self.maxEntries) }
    init(maxDepth: Int, maxEntries: Int) { depthLimit = maxDepth; entryLimit = maxEntries }

    public func countEntry(depth: Int) throws {
        try count.withLock { count in
            guard depth > 0, depth <= depthLimit, count < entryLimit else { throw LimitExceeded() }
            count += 1
        }
    }
}

public enum ImportDirectoryScanner {
    /// Read one coordinated directory, charging each child before retaining its URL.
    public static func children(of directory: URL, depth: Int, budget: ImportDirectoryBudget,
                                checkCancellation: () throws -> Void = { try Task.checkCancellation() }) throws -> [URL] {
        try checkCancellation()
        let fd = directory.withUnsafeFileSystemRepresentation { path in
            path.map { Darwin.open($0, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC) } ?? -1
        }
        guard fd >= 0 else { throw SsyncClientError.io }
        guard let stream = fdopendir(fd) else { close(fd); throw SsyncClientError.io }
        defer { closedir(stream) }
        var urls: [URL] = []
        while true {
            try checkCancellation()
            errno = 0
            guard let entry = readdir(stream) else {
                guard errno == 0 else { throw SsyncClientError.io }; return urls
            }
            let length = Int(entry.pointee.d_namlen)
            guard let name = withUnsafeBytes(of: &entry.pointee.d_name, { AnchoredDirectory.strictUTF8($0.prefix(length)) }) else { throw SsyncClientError.io }
            guard name != ".", name != ".." else { continue }
            try budget.countEntry(depth: depth + 1)
            urls.append(directory.appendingPathComponent(name, isDirectory: entry.pointee.d_type == DT_DIR))
        }
    }
}
