import Darwin
import Foundation
import SsyncBindings

/// A single allocation shared by reference (not Data's copy-on-write storage). Wiping any
/// reference wipes them all. Only the synchronous system/FFI boundary borrows a temporary copy.
public final class SecretBytes: RedactedDiagnostics, @unchecked Sendable {
    private let lock = NSLock()
    private let address: UnsafeMutableRawPointer
    private let length: Int
    private var wiped = false

    private let release: @Sendable (UnsafeMutableRawPointer, Int) -> Void

    init(copying bytes: UnsafeRawBufferPointer,
         allocate: @Sendable (Int) -> UnsafeMutableRawPointer = { .allocate(byteCount: $0, alignment: MemoryLayout<UInt>.alignment) },
         release: @escaping @Sendable (UnsafeMutableRawPointer, Int) -> Void = { p, _ in p.deallocate() }) {
        self.release = release
        length = bytes.count
        address = allocate(max(1, length))
        if let base = bytes.baseAddress { address.copyMemory(from: base, byteCount: length) }
    }

    private init(length: Int) {
        self.length = length
        address = .allocate(byteCount: max(1, length), alignment: 8)
        release = { pointer, _ in pointer.deallocate() }
    }

    static func taking(_ secret: NativeSecret) throws -> SecretBytes {
        defer { secret.wipe() }
        let owner = SecretBytes(length: Int(try secret.byteLen()))
        for i in stride(from: 0, to: owner.length, by: 8) {
            var word = try secret.readWord(offset: UInt32(i)).littleEndian
            withUnsafeBytes(of: &word) { owner.address.advanced(by: i).copyMemory(from: $0.baseAddress!, byteCount: min(8, owner.length - i)) }
        }
        return owner
    }

    func withNative<T>(_ body: (NativeSecret) throws -> T) throws -> T {
        guard let capacity = UInt32(exactly: length) else { throw SsyncClientError.invalidArgument }
        let secret = try NativeSecret.withCapacity(capacity: capacity)
        defer { secret.wipe() }
        try lock.withLock {
            guard !wiped else { throw SsyncClientError.locked }
            for i in stride(from: 0, to: length, by: 8) {
                let count = min(8, length - i)
                var word: UInt64 = 0
                withUnsafeMutableBytes(of: &word) { $0.baseAddress!.copyMemory(from: address.advanced(by: i), byteCount: count) }
                try secret.pushWord(word: UInt64(littleEndian: word), byteCount: UInt8(count))
            }
        }
        return try body(secret)
    }

    func sessionWords() throws -> (UInt64, UInt64, UInt64, UInt64) {
        try lock.withLock {
            guard !wiped, length == 32 else { throw SsyncClientError.invalidArgument }
            func word(_ i: Int) -> UInt64 { UInt64(littleEndian: address.load(fromByteOffset: i, as: UInt64.self)) }
            return (word(0), word(8), word(16), word(24))
        }
    }

    public static func copying(_ data: Data) -> SecretBytes { data.withUnsafeBytes { SecretBytes(copying: $0) } }
    static func consuming(_ data: inout Data) -> SecretBytes {
        defer { data.withUnsafeMutableBytes { bytes in
            if let p = bytes.baseAddress { _ = memset_s(p, bytes.count, 0, bytes.count) }
        } }
        return copying(data)
    }
    static func utf8(_ value: String) -> SecretBytes {
        var value = value
        return value.withUTF8 { SecretBytes(copying: UnsafeRawBufferPointer($0)) }
    }
    public var count: Int { lock.withLock { wiped ? 0 : length } }
    public func wipe() {
        lock.withLock {
            _ = memset_s(address, length, 0, length)
            wiped = true
        }
    }
    deinit { wipe(); release(address, length) }

    /// The bridge's separate allocation lets a lock wipe the owner without racing or waiting
    /// for a system call. Never retain the borrowed Data past `body`.
    func withData<T>(_ body: (Data) throws -> T) throws -> T {
        let p = try lock.withLock {
            guard !wiped else { throw SsyncClientError.locked }
            let p = UnsafeMutableRawPointer.allocate(byteCount: max(1, length), alignment: MemoryLayout<UInt>.alignment)
            p.copyMemory(from: address, byteCount: length); return p
        }
        defer { _ = memset_s(p, length, 0, length); p.deallocate() }
        return try body(Data(bytesNoCopy: p, count: length, deallocator: .none))
    }

    public func displayString() -> String? {
        lock.withLock { wiped ? nil : String(decoding: UnsafeRawBufferPointer(start: address, count: length), as: UTF8.self) }
    }
}
