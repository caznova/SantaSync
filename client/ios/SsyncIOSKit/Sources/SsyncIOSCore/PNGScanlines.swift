import zlib

/// ImageIO can recover pixels from a damaged PNG. Check the zlib checksum, filter bytes
/// and exact scanline lengths without materializing the inflated image (including Adam7).
final class PNGScanlines {
    private var stream = z_stream()
    private var passes: [(bytes: Int, rows: Int)] = []
    private(set) var inflatedBytes = 0
    private let stride: Int
    private var previous: [UInt8] = [], row: [UInt8] = [], filter: UInt8 = 0
    private var pass = 0, rowOffset = 0
    private var finished = false
    private var scratch = [UInt8](repeating: 0, count: 16 << 10)

    init(width: Int, height: Int, depth: Int, color: UInt8, interlaced: Bool) throws {
        guard width > 0, height > 0, max(width, height) <= 16_384, width * height <= 64_000_000 else {
            throw SsyncClientError.budgetExceeded
        }
        let channels = [0: 1, 2: 3, 3: 1, 4: 2, 6: 4][Int(color)]!
        stride = max(1, (channels * depth + 7) / 8)
        let steps = interlaced ? [(0,0,8,8), (4,0,8,8), (0,4,4,8), (2,0,4,4), (0,2,2,4), (1,0,2,2), (0,1,1,2)] : [(0,0,1,1)]
        for (x,y,dx,dy) in steps where x < width && y < height {
            let pixels = (width - x + dx - 1) / dx
            passes.append((1 + (pixels * channels * depth + 7) / 8, (height - y + dy - 1) / dy))
        }
        inflatedBytes = passes.reduce(0) { $0 + $1.bytes * $1.rows }
        resetRows()
        guard inflateInit_(&stream, ZLIB_VERSION, Int32(MemoryLayout<z_stream>.size)) == Z_OK else { throw SsyncClientError.io }
    }
    deinit { inflateEnd(&stream) }

    private func resetRows() {
        guard pass < passes.count else { return }
        previous = Array(repeating: 0,count: passes[pass].bytes-1); row = previous
    }
    private func unfilter(_ value: UInt8, at x: Int) -> UInt8 {
        let a = x >= stride ? row[x-stride] : 0, b = previous[x], c = x >= stride ? previous[x-stride] : 0
        switch filter {
        case 0: return value
        case 1: return value &+ a
        case 2: return value &+ b
        case 3: return value &+ UInt8((Int(a)+Int(b))/2)
        default:
            let p = Int(a)+Int(b)-Int(c), da = abs(p-Int(a)), db = abs(p-Int(b)), dc = abs(p-Int(c))
            return value &+ (da <= db && da <= dc ? a : db <= dc ? b : c)
        }
    }
    func consume(_ bytes: UnsafeRawBufferPointer) throws {
        if bytes.isEmpty { return }
        guard !finished else { throw SsyncClientError.unsupportedMedia }
        stream.next_in = UnsafeMutablePointer(mutating: bytes.bindMemory(to: UInt8.self).baseAddress)
        stream.avail_in = uInt(bytes.count)
        defer { stream.next_in = nil; stream.next_out = nil }
        while stream.avail_in > 0 {
            let status = scratch.withUnsafeMutableBufferPointer { buffer in
                stream.next_out = buffer.baseAddress; stream.avail_out = uInt(buffer.count)
                return inflate(&stream, Z_NO_FLUSH)
            }
            guard status == Z_OK || status == Z_STREAM_END else { throw SsyncClientError.unsupportedMedia }
            let count = scratch.count - Int(stream.avail_out)
            var i = 0
            while i < count {
                guard pass < passes.count, rowOffset != 0 || scratch[i] <= 4 else { throw SsyncClientError.unsupportedMedia }
                let n = min(count - i, passes[pass].bytes - rowOffset)
                if rowOffset == 0 { filter = scratch[i] }
                for j in (rowOffset == 0 ? 1 : 0)..<n {
                    let x = rowOffset+j-1; row[x] = unfilter(scratch[i+j], at: x)
                }
                rowOffset += n; i += n
                if rowOffset == passes[pass].bytes {
                    rowOffset = 0; passes[pass].rows -= 1
                    if passes[pass].rows == 0 { pass += 1; resetRows() } else { swap(&previous, &row) }
                }
            }
            if status == Z_STREAM_END {
                guard stream.avail_in == 0, pass == passes.count else { throw SsyncClientError.unsupportedMedia }
                finished = true; break
            }
        }
    }
    var complete: Bool { finished }
}
