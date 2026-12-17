import Darwin
import Foundation

struct FileIdentity: Hashable, Codable, Sendable {
    let device: dev_t
    let inode: ino_t
    init(_ s: stat) { device = s.st_dev; inode = s.st_ino }
}

/// Each component is opened without following links and retained for identity checks after suspension.
final class AnchoredDirectory: Sendable {
    let fd: Int32
    let identity: FileIdentity
    let parent: AnchoredDirectory?
    let name: String
    let url: URL

    typealias Dispose = @Sendable (Int32) -> Void
    private let dispose: Dispose
    private init(fd: Int32, parent: AnchoredDirectory?, name: String, dispose: @escaping Dispose = BlockingIO.dispose(fd:)) throws {
        var s = stat()
        guard fd >= 0 else { throw SsyncClientError.io }
        guard fstat(fd, &s) == 0 else { close(fd); throw SsyncClientError.io }
        self.fd = fd; self.dispose = dispose; identity = FileIdentity(s); self.parent = parent; self.name = name
        url = parent?.url.appendingPathComponent(name, isDirectory: true) ?? URL(fileURLWithPath: "/")
    }
    deinit { dispose(fd) }
    static func root(dispose: @escaping Dispose = BlockingIO.dispose(fd:)) throws -> AnchoredDirectory {
        try Self(fd: Darwin.open("/", flags), parent: nil, name: "", dispose: dispose)
    }
    // Ancestors above the iOS sandbox can be traversable but not enumerable.
    private static let flags = O_SEARCH | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC
    static func validateLeaf(_ leaf: String) throws {
        let bytes = leaf.utf8
        guard !bytes.isEmpty, leaf != ".", leaf != "..", !bytes.contains(0x2f), !bytes.contains(0),
              leaf.withCString({ String(validatingCString: $0)?.utf8.elementsEqual(bytes) == true }) else { throw SsyncClientError.io }
    }

    private static func expandSystemAlias(_ parts: inout [String]) {
        // Foundation returns both spellings for the OS-owned /private/{var,tmp} aliases.
        if let first = parts.first, ["var", "tmp"].contains(first),
           let target = try? FileManager.default.destinationOfSymbolicLink(atPath: "/" + first),
           ["private/" + first, "/private/" + first].contains(target) { parts.insert("private", at: 0) }
    }

    static func strictUTF8<S: Sequence>(_ bytes: S) -> String? where S.Element == UInt8 {
        var decoder = UTF8(), iter = bytes.makeIterator()
        var scalars = String.UnicodeScalarView()
        while true {
            switch decoder.decode(&iter) {
            case .scalarValue(let scalar): scalars.append(scalar)
            case .emptyInput: return String(scalars)
            case .error: return nil
            }
        }
    }

    static func components(_ url: URL) throws -> [String] {
        guard url.isFileURL else { throw SsyncClientError.io }
        var parts = try url.withUnsafeFileSystemRepresentation { ptr -> [String] in
            guard let ptr, ptr.pointee == 0x2f else { throw SsyncClientError.io }
            let bytes = UnsafeBufferPointer(start: UnsafeRawPointer(ptr).assumingMemoryBound(to: UInt8.self), count: strlen(ptr))
            return try bytes.split(separator: 0x2f).map {
                guard let leaf = strictUTF8($0) else { throw SsyncClientError.io }
                try validateLeaf(leaf); return leaf
            }
        }
        expandSystemAlias(&parts); return parts
    }
    static func inspect(_ url: URL) throws -> (existing: AnchoredDirectory, missing: [String]) {
        let parts = try components(url)
        var dir = try root()
        for (i, part) in parts.enumerated() {
            var s = stat()
            if fstatat(dir.fd, part, &s, AT_SYMLINK_NOFOLLOW) != 0 {
                guard errno == ENOENT else { throw SsyncClientError.io }; return (dir, Array(parts[i...]))
            }
            guard s.st_mode & S_IFMT == S_IFDIR else { throw SsyncClientError.destinationInsideVault }
            dir = try dir.child(part)
            guard dir.identity == FileIdentity(s) else { throw SsyncClientError.io }
        }
        return (dir, [])
    }
    static func open(_ url: URL) throws -> AnchoredDirectory {
        let (dir, missing) = try inspect(url); guard missing.isEmpty else { throw SsyncClientError.io }; return dir
    }
    func child(_ leaf: String, dispose: @escaping Dispose = BlockingIO.dispose(fd:)) throws -> AnchoredDirectory {
        try Self.validateLeaf(leaf)
        return try Self(fd: openat(fd, leaf, Self.flags), parent: self, name: leaf, dispose: dispose)
    }
    func mkdir(_ leaf: String, exclusive: Bool) throws -> AnchoredDirectory {
        try Self.validateLeaf(leaf)
        try verify()
        if mkdirat(fd, leaf, 0o700) != 0 {
            guard !exclusive, errno == EEXIST else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
            return try child(leaf)
        }
        guard let created = try entry(leaf) else { throw SsyncClientError.io }
        do {
            let pinned = try child(leaf)
            guard pinned.identity == created else { throw SsyncClientError.io }
            try pinned.verify(); return pinned
        } catch {
            // In particular, an fd-limit failure must not strand an unjournalled folder.
            try remove(leaf, identity: created, directory: true); throw error
        }
    }
    /// Rebind the already-open descriptor to its intended parent; do not reopen a provider name.
    func rebound(to parent: AnchoredDirectory, name: String) throws -> AnchoredDirectory {
        try Self(fd: fcntl(fd, F_DUPFD_CLOEXEC, 0), parent: parent, name: name)
    }
    func containsAncestor(_ id: FileIdentity) -> Bool { identity == id || parent?.containsAncestor(id) == true }
    func verify() throws {
        if let parent { try parent.verify(); guard try parent.entry(name) == identity else { throw SsyncClientError.io } }
    }
    #if os(macOS)
    @TaskLocal static var entryStatOverride: (@Sendable (String) -> Int32?)?
    #endif
    func entry(_ leaf: String) throws -> FileIdentity? { try statEntry(leaf)?.identity }
    func statEntry(_ leaf: String) throws -> (identity: FileIdentity, isDirectory: Bool)? {
        try Self.validateLeaf(leaf)
        #if os(macOS)
        if let err = Self.entryStatOverride?(leaf) {
            errno = err; if err == ENOENT { return nil }; throw SsyncClientError.io
        }
        #endif
        var s = stat()
        if fstatat(fd, leaf, &s, AT_SYMLINK_NOFOLLOW) == 0 {
            return (FileIdentity(s), s.st_mode & S_IFMT == S_IFDIR)
        }
        if errno == ENOENT { return nil }; throw SsyncClientError.io
    }
    @discardableResult func remove(_ leaf: String, identity: FileIdentity, directory: Bool = false) throws -> Bool {
        try Self.validateLeaf(leaf)
        guard try entry(leaf) == identity else { return false }
        if unlinkat(fd, leaf, directory ? AT_REMOVEDIR : 0) == 0 { return true }
        if errno == ENOENT { return false }; throw SsyncClientError.io
    }
    func entries() throws -> [String] {
        var result: [String] = []
        try visitEntries { result.append($0) }
        return result
    }

    /// Snapshot before mutation, and process even a partial listing before reporting failure.
    func visitEntries(_ visit: (String) throws -> Void) throws {
        let scan = openat(fd, ".", O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
        guard scan >= 0 else { throw SsyncClientError.io }
        guard let stream = fdopendir(scan) else { close(scan); throw SsyncClientError.io }
        defer { closedir(stream) }
        var names: [String] = [], failed = false
        while true {
            errno = 0
            guard let item = readdir(stream) else { if errno != 0 { failed = true }; break }
            let length = Int(item.pointee.d_namlen)
            let name = withUnsafeBytes(of: &item.pointee.d_name) { Self.strictUTF8($0.prefix(length)) }
            guard let name else { failed = true; continue }
            if name != ".", name != ".." { names.append(name) }
        }
        for name in names {
            do { try visit(name) } catch { failed = true }
        }
        if failed { throw SsyncClientError.io }
    }
}

final class OwnedLeaf: Sendable {
    /// A cancelled writer can already be past its ticket check. Join that one local
    /// write and forbid subsequent writes *before* certifying a sanitized inode.
    final class Handle: @unchecked Sendable {
        private let file: FileHandle, lock = NSLock()
        private var writable = true
        init(fd: Int32) { file = FileHandle(fileDescriptor: fd, closeOnDealloc: true) }
        var fileDescriptor: Int32 { file.fileDescriptor }
        func write(contentsOf data: Data) throws {
            try lock.withLock {
                guard writable else { throw CancellationError() }
                try file.write(contentsOf: data)
            }
        }
        func stopWriting() { lock.withLock { writable = false } }
        func synchronize() throws { try file.synchronize() }
    }
    let parent: AnchoredDirectory, name: String, handle: Handle, identity: FileIdentity
    init(parent: AnchoredDirectory, name: String) throws {
        try AnchoredDirectory.validateLeaf(name)
        try parent.verify()
        let fd = openat(parent.fd, name, O_RDWR | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)
        guard fd >= 0 else { throw SsyncClientError.io }
        var s = stat(); guard fstat(fd, &s) == 0 else { close(fd); throw SsyncClientError.io }
        self.parent = parent; self.name = name; identity = FileIdentity(s); handle = Handle(fd: fd)
    }
    func remove() throws { try removeConfirmingUnlink() }
    func removeConfirmingUnlink() throws {
        try parent.remove(name, identity: identity)
        var s = stat()
        guard fstat(handle.fileDescriptor, &s) == 0, s.st_nlink == 0 else { throw SsyncClientError.io }
    }
}
