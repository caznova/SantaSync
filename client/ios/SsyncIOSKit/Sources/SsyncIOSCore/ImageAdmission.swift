import Foundation
import zlib

/// Container admission (not a codec). Offsets and lengths are checked against the current
/// enclosing box/chunk before inspecting fields; never allocate from untrusted dimensions.
struct ImageAdmission: Sendable {
    let width: Int, height: Int, cost: Int
    let type: String
    fileprivate(set) var maxPixelSize = 0
    init(_ data: Data, workingSetLimit: Int = ViewerBudget.maxWorkingSetBytes) throws {
        self = try Self.admit(data, workingSetLimit: workingSetLimit)
    }
    static func admit(_ data: Data, workingSetLimit: Int = ViewerBudget.maxWorkingSetBytes,
                      shouldContinue: (@Sendable () throws -> Void)? = nil) throws -> Self {
        try shouldContinue?()
        guard data.count <= ViewerBudget.encodedCap else { throw SsyncClientError.budgetExceeded }
        return try data.withUnsafeBytes {
            try Scanner(b: $0, budget: min(workingSetLimit, ViewerBudget.maxWorkingSetBytes), shouldContinue: shouldContinue).inspect()
        }
    }
    fileprivate init(_ w: Int, _ h: Int, _ cost: Int, _ type: String) { width = w; height = h; self.cost = cost; self.type = type }
}

private enum HEIFLimit {
    static let items = 256, properties = 256, references = 256, extents = 512
    static let codedBytes = 8 << 20, nalUnits = 4096
}

private struct Scanner {
    static let metadataCap = 512 << 10
    let b: UnsafeRawBufferPointer
    let budget: Int
    let shouldContinue: (@Sendable () throws -> Void)?
    var invalid: SsyncClientError { .unsupportedMedia }
    func be(_ i: Int, _ n: Int) -> Int { (i..<i+n).reduce(0) { $0 << 8 | Int(b[$1]) } }
    func le(_ i: Int, _ n: Int) -> Int { (i..<i+n).reversed().reduce(0) { $0 << 8 | Int(b[$1]) } }
    func tag(_ i: Int) -> String { String(decoding: b[i..<i+4], as: UTF8.self) }
    func pixels(_ w: Int, _ h: Int) throws -> Int {
        guard w > 0, h > 0, max(w,h) <= 16_384, w*h <= 64_000_000 else { throw SsyncClientError.budgetExceeded }
        return w*h
    }
    /// Choose output dimensions only after accounting for the source codec path. Only
    /// sequential JPEG can trade source workspace for a coarser DCT scale.
    func admit(_ w: Int, _ h: Int, _ cost: Int, _ type: String, source: Int, baseline: Bool = false) throws -> ImageAdmission {
        _ = try pixels(w,h)
        var profile = ImageAdmission(w,h,cost,type)
        let side = max(w,h)
        var limit = min(2048, ViewerBudget.pixelLimit(profile, length: b.count))
        while limit > 0 {
            let scale = [8,4,2,1].first { $0 * limit <= side } ?? 1
            let decoded = baseline ? ((w+scale-1)/scale) * ((h+scale-1)/scale) * 16 : 0
            let output = ((w*limit+side-1)/side) * ((h*limit+side-1)/side) * 4
            if source + decoded + output + b.count * 2 + ViewerBudget.baseCost <= budget {
                profile.maxPixelSize = limit; return profile
            }
            if !baseline { throw SsyncClientError.budgetExceeded }
            limit = side / (2 * scale); if scale == 8 { break }
        }
        throw SsyncClientError.budgetExceeded
    }
    func inspect() throws -> ImageAdmission {
        guard b.count >= 12 else { throw invalid }
        if be(0, 2) == 0xffd8 { return try jpeg() }
        if be(0, 4) == 0x89504e47, be(4, 4) == 0x0d0a1a0a { return try png() }
        if tag(0) == "RIFF", tag(8) == "WEBP" { return try webp() }
        if tag(4) == "ftyp" { return try heif() }; throw invalid
    }
    func jpeg() throws -> ImageAdmission {
        var parser = JPEG(scanner: self)
        return try parser.inspect()
    }
    func png() throws -> ImageAdmission {
        var i = 8, frame: ImageAdmission?, idat = false, endedData = false
        var ancillary = 0, seen = Set<String>(), paletteEntries = 0
        var scanlines: PNGScanlines?, palette = false, color: UInt8 = 0, depth: UInt8 = 0
        while i+12 <= b.count {
            try shouldContinue?()
            let n = be(i,4), t = tag(i+4), p = i+8
            guard n <= b.count-i-12 else { throw invalid }
            var crc: uLong = 0
            for start in stride(from: i+4, to: p+n, by: 64 << 10) {
                try shouldContinue?()
                crc = crc32(crc, b.baseAddress!.advanced(by: start).assumingMemoryBound(to: UInt8.self), uInt(min(64 << 10,p+n-start)))
            }
            guard Int(crc) == be(p+n,4), frame != nil || t == "IHDR" else { throw invalid }
            switch t {
            case "IHDR":
                guard i == 8, n == 13, b[p+10] == 0, b[p+11] == 0, b[p+12] <= 1 else { throw invalid }
                let depths: [UInt8: [UInt8]] = [0:[1,2,4,8,16],2:[8,16],3:[1,2,4,8],4:[8,16],6:[8,16]]
                guard depths[b[p+9]]?.contains(b[p+8]) == true else { throw invalid }
                color = b[p+9]; depth = b[p+8]
                scanlines = try PNGScanlines(width: be(p,4), height: be(p+4,4), depth: Int(depth), color: color, interlaced: b[p+12] == 1)
                let w = be(p,4), h = be(p+4,4), px = try pixels(w,h)
                let expanded = px * 4 * (depth > 8 ? 2 : 1) * (b[p+12] == 1 ? 2 : 1)
                frame = try admit(w,h,24,"public.png",source: expanded + scanlines!.inflatedBytes + (512 << 10))
            case "IDAT":
                guard !endedData, color != 3 || palette else { throw invalid }; idat = true
                // Bound work even for a single highly compressed IDAT: 128 input bytes
                // can expand to at most ~130 KiB of scanlines before the next poll.
                for start in stride(from: p, to: p+n, by: 128) {
                    try shouldContinue?()
                    try scanlines?.consume(UnsafeRawBufferPointer(rebasing: b[start..<min(start+128,p+n)]))
                }
            case "IEND": guard idat, scanlines?.complete == true, n == 0, i+12 == b.count, let frame else { throw invalid }; return frame
            case "acTL", "fcTL", "fdAT": throw invalid
            case "PLTE":
                guard !idat, !palette, color != 0, color != 4, n > 0, n <= 768, n % 3 == 0,
                    color != 3 || n / 3 <= 1 << depth else { throw invalid }; palette = true; paletteEntries = n / 3
            default:
                ancillary += n + 12; guard ancillary <= Self.metadataCap, seen.insert(t).inserted else { throw invalid }
                endedData = idat
                switch t {
                case "sRGB": guard !idat, !palette, !seen.contains("iCCP"), n == 1, b[p] <= 3 else { throw invalid }
                case "gAMA": guard !idat, !palette, n == 4, be(p,4) > 0 else { throw invalid }
                case "cHRM": guard !idat, !palette, n == 32 else { throw invalid }
                case "pHYs": guard !idat, n == 9, b[p+8] <= 1 else { throw invalid }
                case "tRNS", "bKGD":
                    let lengths = t == "bKGD" ? [0:2,2:6,3:1,4:2,6:6] : [0:2,2:6]
                    guard !idat else { throw invalid }
                    if color == 3 { guard palette, n > 0, (t == "tRNS" ? n <= paletteEntries : n == 1 && Int(b[p]) < paletteEntries) else { throw invalid } }
                    else { guard lengths[Int(color)] == n else { throw invalid } }
                case "eXIf":
                    guard !idat, let frame else { throw invalid }; try exif(p..<p+n,frame: frame)
                case "iCCP":
                    guard !idat, !palette, !seen.contains("sRGB"), let zero = b[p..<p+n].firstIndex(of: 0),
                          (1...79).contains(zero-p), zero+2 < p+n, b[zero+1] == 0 else { throw invalid }
                    var profile = [UInt8](repeating: 0,count: 512 << 10), size = uLongf(profile.count), input = uLong(p+n-zero-2)
                    let status = uncompress2(&profile,&size,b.baseAddress!.advanced(by: zero+2).assumingMemoryBound(to: UInt8.self),&input)
                    guard status == Z_OK, input == p+n-zero-2, size >= 132, profile[36..<40].elementsEqual("acsp".utf8),
                          profile.prefix(4).reduce(0, { $0 << 8 | Int($1) }) == size else { throw invalid }
                default: throw invalid // Unknown metadata, text and EXIF have no bounded decoder here.
                }
            }; i += n+12
        }; throw invalid
    }
    // Admit the small TIFF directories emitted by CGImageDestination. No unbounded
    // offsets, embedded thumbnails, MakerNotes or recursive IFD chains.
    func exif(_ r: Range<Int>, frame: ImageAdmission) throws {
        let p = r.lowerBound; guard (8...4096).contains(r.count) else { throw invalid }
        let endian = be(p,2); guard endian == 0x4949 || endian == 0x4d4d else { throw invalid }
        func field(_ i: Int,_ n: Int) throws -> Int {
            guard i >= 0, i+n <= r.count else { throw invalid }; return endian == 0x4949 ? le(p+i,n) : be(p+i,n)
        }
        guard try field(2,2) == 42 else { throw invalid }; var offset = try field(4,4)
        for level in 0...1 {
            guard offset >= 8 else { throw invalid }; let count = try field(offset,2); var next: Int?, seen = Set<Int>()
            guard count <= 8 else { throw invalid }
            for j in 0..<count {
                let i = offset+2+j*12, tag = try field(i,2), type = try field(i+2,2)
                guard try field(i+4,4) == 1, seen.insert(tag).inserted else { throw invalid }
                switch (level,tag,type) {
                case (0,0x8769,4): next = try field(i+8,4)
                case (0,0x112,3): guard try (1...8).contains(field(i+8,2)) else { throw invalid }
                case (1,0xa002,4), (1,0xa003,4): guard try field(i+8,4) == (tag == 0xa002 ? frame.width : frame.height) else { throw invalid }
                default: throw invalid
                }
            }
            guard try field(offset+2+count*12,4) == 0 else { throw invalid }
            guard let next else { return }; offset = next
        }; throw invalid
    }
    func webp() throws -> ImageAdmission {
        guard le(4,4) == b.count-8, b.count >= 25 else { throw invalid }; let n = le(16,4)
        guard 20+n+n%2 == b.count else { throw invalid }
        switch tag(12) {
        case "VP8 ":
            guard n >= 10, b[20] & 1 == 0, be(23,3) == 0x9d012a, le(20,3) >> 5 <= n-10 else { throw invalid }
            let w = le(26,2) & 16383, h = le(28,2) & 16383
            return try admit(w,h,32,"org.webmproject.webp",source: pixels(w,h)*8)
        case "VP8L":
            guard n > 5, b[20] == 0x2f, b[24] >> 5 == 0 else { throw invalid }; let dims = le(21,4)
            let w = 1+(dims & 16383), h = 1+((dims >> 14) & 16383)
            return try admit(w,h,32,"org.webmproject.webp",source: pixels(w,h)*8)
        default: throw invalid
        }
    }
    typealias Box = (type: String, payload: Range<Int>)
    /// Each local HEIF extent must fit inside its declared media box. ImageIO can otherwise
    /// display a partial grid when a referenced tile is missing from an intact container.
    func locations(_ r: Range<Int>, mdat: Range<Int>, idat: Range<Int>?) throws -> [Int: Range<Int>] {
        var cursor = r.lowerBound
        func field(_ n: Int) throws -> Int {
            guard n <= r.upperBound - cursor, n <= 8 else { throw invalid }
            defer { cursor += n }
            if n > 4 && be(cursor,n-4) != 0 { throw invalid }
            return be(cursor + max(0,n-4),min(n,4))
        }
        let version = try field(1); guard version <= 2, try field(3) == 0 else { throw invalid }
        let sizes = try field(1), base = try field(1), idWidth = version == 2 ? 4 : 2
        let count = try field(idWidth); var ids: [Int: Range<Int>] = [:]
        // This profile supports exactly one extent per location. Thus count is
        // also the cumulative extent count, not a per-item allowance.
        guard count <= HEIFLimit.extents else { throw SsyncClientError.budgetExceeded }
        for _ in 0..<count {
            try shouldContinue?()
            let id = try field(idWidth), method = version == 0 ? 0 : try field(2)
            guard ids[id] == nil, method <= 1, try field(2) == 0 else { throw invalid }
            let origin = try field(base >> 4), extents = try field(2)
            guard extents == 1, let box = method == 0 ? mdat : idat else { throw invalid }
            for _ in 0..<extents {
                if version != 0 { _ = try field(base & 15) }
                let offset = try field(sizes >> 4), n = try field(sizes & 15)
                let start = origin + offset + (method == 1 ? box.lowerBound : 0)
                guard n > 0, start >= box.lowerBound, start + n <= box.upperBound else { throw invalid }; ids[id] = start..<start+n
            }
        }
        guard cursor == r.upperBound else { throw invalid }; return ids
    }
    func heif() throws -> ImageAdmission {
        // Charge even ignored boxes: an encoded-length cap alone allows over a
        // million empty boxes. All recursive walks share this per-file allowance.
        var remainingBoxes = 2048
        func boxes(_ range: Range<Int>, _ visit: (Box) throws -> Void) throws {
            var i = range.lowerBound
            while i < range.upperBound {
                try shouldContinue?()
                guard remainingBoxes > 0 else { throw SsyncClientError.budgetExceeded }; remainingBoxes -= 1
                let remaining = range.upperBound - i
                guard remaining >= 8 else { throw invalid }
                let short = be(i, 4), header = short == 1 ? 16 : 8
                guard remaining >= header else { throw invalid }
                // Extended sizes fit in 32 bits under the encoded admission cap.
                if short == 1 && be(i + 8, 4) != 0 { throw invalid }
                let n = short == 1 ? be(i + 12, 4) : short
                guard n >= header, n <= remaining else { throw invalid }
                try visit((tag(i+4),i+header..<i+n)); i += n
            }
        }
        var meta: Range<Int>?, mdat: Range<Int>?, ftyp = false
        try boxes(0..<b.count) { t,r in
            switch t {
            case "ftyp":
                guard !ftyp, r.count >= 8, r.count % 4 == 0, ["heic","heix","mif1"].contains(tag(r.lowerBound)) else { throw invalid }; ftyp = true
                guard (r.count-8)/4 <= 256 else { throw SsyncClientError.budgetExceeded }
                for i in stride(from: r.lowerBound+8, to: r.upperBound, by: 4) {
                    if ["msf1","hevc","hevx","avif","avis"].contains(tag(i)) { throw invalid }
                }
            case "meta": guard meta == nil, r.count > 4, be(r.lowerBound,4) == 0 else { throw invalid }; meta = r.dropFirst(4)
            case "mdat": guard mdat == nil, !r.isEmpty else { throw invalid }; mdat = r
            case "moov", "moof", "trak": throw invalid
            default: break
            }
        }
        guard ftyp, let mdat, let meta else { throw invalid }
        var primary: Int?, properties: Range<Int>?, associations: Range<Int>?, items: Range<Int>?
        var iloc: Range<Int>?, idat: Range<Int>?, references: Range<Int>?
        try boxes(meta) { t,r in
            switch t {
            case "pitm": guard primary == nil, (r.count == 6 && be(r.lowerBound,4) == 0) || (r.count == 8 && be(r.lowerBound,4) == 0x01000000) else { throw invalid }; primary = be(r.lowerBound+4,r.count-4)
            case "iinf": guard items == nil else { throw invalid }; items = r
            case "iloc": guard iloc == nil else { throw invalid }; iloc = r
            case "idat": guard idat == nil else { throw invalid }; idat = r
            case "iref": guard references == nil else { throw invalid }; references = r
            case "iprp":
                guard properties == nil, associations == nil else { throw invalid }
                try boxes(r) { t,p in
                    if t == "ipco", properties == nil { properties = p }
                    else if t == "ipma", associations == nil { associations = p }
                    else { throw invalid }
                }
            default: break
            }
        }
        guard let primary, let properties, let associations, let items, let iloc, items.count >= 6 else { throw invalid }
        var kinds: [Int: String] = [:], visible: [Int] = []
        let skip = b[items.lowerBound] == 0 ? 6 : 8
        guard items.count >= skip, b[items.lowerBound] <= 1 else { throw invalid }
        let itemCount = be(items.lowerBound+4,skip-4)
        guard itemCount <= HEIFLimit.items, items.count <= Self.metadataCap else { throw SsyncClientError.budgetExceeded }
        let extents = try locations(iloc, mdat: mdat, idat: idat)
        let sorted = extents.values.sorted { $0.lowerBound < $1.lowerBound }
        for (left, right) in zip(sorted, sorted.dropFirst()) where left.overlaps(right) { throw invalid }

        var codedBytes = 0, metadataBytes = 0, visitedNALs = 0
        try boxes(items.dropFirst(skip)) { t,r in
            guard kinds.count < itemCount else { throw invalid }
            guard t == "infe", r.count >= 12 else { throw invalid }; let i = r.lowerBound, ver = b[i]
            guard ver == 2 || ver == 3 else { throw invalid }; let idLen = ver == 2 ? 2 : 4
            guard r.count >= 11+idLen, be(i+4+idLen,2) == 0 else { throw invalid }
            let kind = tag(i+6+idLen), id = be(i+4,idLen)
            guard kinds[id] == nil, let extent = extents[id], ["grid", "hvc1", "Exif", "mime"].contains(kind) else { throw invalid }
            if kind == "hvc1" {
                codedBytes += extent.count
                guard codedBytes <= HEIFLimit.codedBytes else { throw SsyncClientError.budgetExceeded }
            } else if kind == "Exif" || kind == "mime" {
                metadataBytes += extent.count
                guard metadataBytes <= Self.metadataCap else { throw SsyncClientError.budgetExceeded }
                guard kind != "mime" else { throw invalid }
            }
            kinds[id] = kind
            if ["grid","hvc1"].contains(kind), be(i+1,3) & 1 == 0 { visible.append(id) }
        }
        guard kinds.count == extents.count, kinds.count == itemCount, visible == [primary] else { throw invalid }
        var tiles: [Int: [Int]] = [:]
        if let r = references {
            guard r.count >= 4, be(r.lowerBound,4) == 0 || be(r.lowerBound,4) == 1<<24 else { throw invalid }
            let width = b[r.lowerBound] == 0 ? 2 : 4
            var totalReferences = 0
            try boxes(r.dropFirst(4)) { t,p in
                let i = p.lowerBound; guard p.count >= width+2 else { throw invalid }
                let id = be(i,width), count = be(i+width,2)
                guard kinds[id] != nil, count > 0, count <= kinds.count, p.count == width+2+count*width else { throw invalid }
                totalReferences += count
                guard totalReferences <= HEIFLimit.references else { throw SsyncClientError.budgetExceeded }
                let targets = (0..<count).map { be(i+width+2+$0*width,width) }
                guard targets.allSatisfy({ kinds[$0] != nil && $0 != id }), Set(targets).count == count else { throw invalid }
                switch t {
                case "dimg": guard kinds[id] == "grid", tiles[id] == nil, targets.allSatisfy({ kinds[$0] == "hvc1" }) else { throw invalid }; tiles[id] = targets
                case "auxl", "thmb": guard kinds[id] == "hvc1", targets == [primary] else { throw invalid }
                case "cdsc": guard ["Exif","mime"].contains(kinds[id]), targets == [primary] else { throw invalid }
                default: throw invalid
                }
            }
        }
        var props: [Box] = []
        try boxes(properties) { box in
            guard props.count < HEIFLimit.properties else { throw SsyncClientError.budgetExceeded }; props.append(box)
        }
        let a = associations.lowerBound, end = associations.upperBound
        guard associations.count >= 8, b[a] <= 1, be(a+1,3) <= 1 else { throw invalid }
        let idLen = b[a] == 0 ? 2 : 4, propLen = b[a+3] == 0 ? 1 : 2
        var i = a+8, dimensions: [Int: (w: Int,h: Int,depth: Int)] = [:], associated = Set<Int>()
        var configs: [Int: HEVC] = [:], pictureLengths: [Int: Int] = [:]
        for _ in 0..<be(a+4,4) {
            try shouldContinue?()
            guard i+idLen < end else { throw invalid }; let id = be(i,idLen), count = Int(b[i+idLen]); i += idLen+1
            guard kinds[id] != nil, associated.insert(id).inserted, i+count*propLen <= end else { throw invalid }
            var size: (Int,Int)?, depth: Int?, config: HEVC?, seen = Set<String>()
            for _ in 0..<count {
                let ix = be(i,propLen) & (propLen == 1 ? 127 : 32767); i += propLen
                guard ix > 0, ix <= props.count else { throw invalid }; let (t,r) = props[ix-1], p = r.lowerBound
                guard seen.insert(t).inserted else { throw invalid }
                switch t {
                case "ispe": guard r.count == 12, be(p,4) == 0 else { throw invalid }; size = (be(p+4,4),be(p+8,4)); _ = try pixels(size!.0,size!.1)
                case "pixi": guard r.count >= 6, be(p,4) == 0, (1...4).contains(b[p+4]), r.count == 5+Int(b[p+4]), b[p+5..<r.upperBound].allSatisfy({ [8,10,12,16].contains($0) }) else { throw invalid }; depth = Int(b[p+5..<r.upperBound].max()!)
                case "hvcC":
                    if configs[ix] == nil {
                        // The admitted configuration contains exactly one VPS, SPS and PPS.
                        codedBytes += r.count; visitedNALs += 3
                        guard codedBytes <= HEIFLimit.codedBytes, visitedNALs <= HEIFLimit.nalUnits else { throw SsyncClientError.budgetExceeded }
                        configs[ix] = try hevc(r)
                    }
                    config = configs[ix]
                case "colr": guard r.count == 11, tag(p) == "nclx" else { throw invalid }
                case "irot", "imir": guard r.count == 1, b[p] <= (t == "irot" ? 3 : 1) else { throw invalid }
                case "clli": guard r.count == 4 else { throw invalid }
                default: throw invalid
                }
            }
            if kinds[id] == "hvc1" {
                guard let size, let config, size.0 == config.w, size.1 == config.h, depth == nil || depth == config.depth else { throw invalid }
                pictureLengths[id] = config.length
                dimensions[id] = (size.0,size.1,config.depth)
            } else if kinds[id] == "grid" {
                guard let size, config == nil else { throw invalid }; dimensions[id] = (size.0,size.1,depth ?? 8)
            }
        }
        guard i == end, let primarySize = dimensions[primary] else { throw invalid }
        for (id, kind) in kinds where kind == "Exif" {
            guard let extent = extents[id], extent.count >= 4 else { throw invalid }
            let prefix = be(extent.lowerBound, 4)
            guard prefix <= extent.count - 4, prefix <= 4096 else { throw invalid }
            try exif((extent.lowerBound+4+prefix)..<extent.upperBound,
                     frame: ImageAdmission(primarySize.w, primarySize.h, 24, "public.heic"))
        }
        var workspace = 0, scratch = 0
        for (id,kind) in kinds where kind == "grid" || kind == "hvc1" {
            try shouldContinue?()
            guard let size = dimensions[id] else { throw invalid }; var depth = size.depth
            if kind == "grid" {
                let r = extents[id]!, p = r.lowerBound
                guard r.count >= 8, b[p] == 0, b[p+1] <= 1 else { throw invalid }; let n = b[p+1] == 0 ? 2 : 4
                let rows = Int(b[p+2])+1, cols = Int(b[p+3])+1
                guard r.count == 4+2*n, be(p+4,n) == size.w, be(p+4+n,n) == size.h,
                      let refs = tiles[id], refs.count == rows*cols, let tile = dimensions[refs[0]],
                      refs.allSatisfy({ dimensions[$0]?.w == tile.w && dimensions[$0]?.h == tile.h && dimensions[$0]?.depth == tile.depth }),
                      (cols-1)*tile.w < size.w, size.w <= cols*tile.w, (rows-1)*tile.h < size.h, size.h <= rows*tile.h else { throw invalid }
                depth = max(depth,tile.depth)
            }
            let bytes = size.w * size.h * 4 * (depth > 8 ? 2 : 1)
            workspace += bytes; if kind == "hvc1" { scratch = max(scratch,bytes*2) }
            guard workspace+scratch <= budget else { throw SsyncClientError.budgetExceeded }
        }
        // No picture NAL walk until *all* ranges and source workspaces fit.
        let result = try admit(primarySize.w,primarySize.h,24,"public.heic",source: workspace+scratch)
        for (id,length) in pictureLengths {
            try shouldContinue?()
            try checkPicture(extents[id]!, length: length, visited: &visitedNALs)
        }
        return result

    }
}

/// Canonical Huffman code bounds, indexed by code length. Only progressive refinement
/// needs per-block state: one bit per coefficient, never the coefficient values.
private struct Huffman {
    var first = [Int](repeating: 0, count: 16), count: [Int], start: [Int] = []
    let symbols: [UInt8]
    init(count: [Int], symbols: [UInt8]) throws {
        self.count = count; self.symbols = symbols
        var code = 0, offset = 0
        for i in 0..<16 {
            first[i] = code; start.append(offset); code += count[i]; offset += count[i]
            guard code < 1 << (i+1) else { throw SsyncClientError.unsupportedMedia }; code <<= 1
        }
    }
}
private struct JPEGBits {
    let b: UnsafeRawBufferPointer
    var pos: Int, byte = 0, left = 0
    mutating func bit() throws -> Int {
        if left == 0 {
            guard pos < b.count else { throw SsyncClientError.unsupportedMedia }
            byte = Int(b[pos]); pos += 1
            if byte == 255 {
                guard pos < b.count, b[pos] == 0 else { throw SsyncClientError.unsupportedMedia }; pos += 1
            }; left = 8
        }; left -= 1; return (byte >> left) & 1
    }
    mutating func bits(_ n: Int) throws -> Int {
        var result = 0; for _ in 0..<n { result = try (result << 1) | bit() }; return result
    }
    mutating func align() throws {
        let mask = (1 << left)-1; guard byte & mask == mask else { throw SsyncClientError.unsupportedMedia }; left = 0
    }
    mutating func symbol(_ table: Huffman) throws -> Int {
        var code = 0
        for i in 0..<16 {
            code = try (code << 1) | bit(); let index = code - table.first[i]
            if index >= 0 && index < table.count[i] { return Int(table.symbols[table.start[i]+index]) }
        }; throw SsyncClientError.unsupportedMedia
    }
}
private struct JPEG {
    struct Component {
        let id: Int, h: Int, v: Int, quant: Int
        var levels = [Int](repeating: -1,count: 64), nonzero: [UInt64] = []
    }
    let scanner: Scanner
    private var b: UnsafeRawBufferPointer { scanner.b }
    private var invalid: SsyncClientError { .unsupportedMedia }
    private var components: [Component] = [], hMax = 1, vMax = 1, cols = 0, rows = 0
    private var frame: ImageAdmission?, progressive = false, interval = 0, scans = 0
    private var tables: [Int: Huffman] = [:], quant = Set<Int>()
    init(scanner: Scanner) { self.scanner = scanner }

    mutating func inspect() throws -> ImageAdmission {
        var i = 2
        while i < b.count {
            try scanner.shouldContinue?()
            guard b[i] == 255 else { throw invalid }
            while i < b.count && b[i] == 255 {
                if i % 4096 == 0 { try scanner.shouldContinue?() }; i += 1
            }; guard i < b.count else { throw invalid }
            let marker = b[i]; i += 1
            if marker == 0xd9 {
                guard i == b.count, let frame, components.allSatisfy({ $0.levels.allSatisfy { $0 >= 0 } }) else { throw invalid }; return frame
            }
            guard i+2 <= b.count else { throw invalid }; let n = scanner.be(i,2), end = i+n
            guard n >= 2, end <= b.count else { throw invalid }; var p = i+2
            switch marker {
            case 0xc0, 0xc2:
                guard frame == nil, n >= 11, b[p] == 8 else { throw invalid }
                let h = scanner.be(p+1,2), w = scanner.be(p+3,2), count = Int(b[p+5]); p += 6
                guard [1,3,4].contains(count), n == 8+3*count else { throw invalid }
                for _ in 0..<count {
                    let id = Int(b[p]), x = Int(b[p+1] >> 4), y = Int(b[p+1] & 15), q = Int(b[p+2]); p += 3
                    guard !components.contains(where: { $0.id == id }), (1...4).contains(x), (1...4).contains(y), q < 4 else { throw invalid }
                    components.append(Component(id: id,h: x,v: y,quant: q)); hMax = max(hMax,x); vMax = max(vMax,y)
                }
                guard components.reduce(0, { $0 + $1.h*$1.v }) <= 10 else { throw invalid }
                progressive = marker == 0xc2; let px = try scanner.pixels(w,h)
                cols = (w + hMax*8-1)/(hMax*8); rows = (h + vMax*8-1)/(vMax*8)
                let blocks = components.reduce(0) { $0 + cols*rows*$1.h*$1.v }
                frame = try scanner.admit(w,h,progressive ? 32 : 16,"public.jpeg",source: progressive ? max(px*(2*count+4),blocks*128+px*4) : w*vMax*8*16,baseline: !progressive)
                if progressive {
                    for k in components.indices { components[k].nonzero = Array(repeating: 0,count: rows*cols*components[k].h*components[k].v) }
                }
            case 0xdb:
                guard p < end else { throw invalid }
                while p < end {
                    let q = Int(b[p]); p += 1
                    guard q < 4, p+64 <= end, !b[p..<p+64].contains(0) else { throw invalid }; quant.insert(q); p += 64
                }
            case 0xc4:
                guard p < end else { throw invalid }
                while p < end {
                    guard p+17 <= end else { throw invalid }; let key = Int(b[p]); p += 1
                    let counts = b[p..<p+16].map(Int.init), total = counts.reduce(0,+); p += 16
                    guard key & ~0x13 == 0, (1...256).contains(total), p+total <= end else { throw invalid }
                    tables[key] = try Huffman(count: counts,symbols: Array(b[p..<p+total])); p += total
                }
            case 0xdd: guard n == 4 else { throw invalid }; interval = scanner.be(p,2)
            case 0xe0...0xef, 0xfe: break
            case 0xda: i = try scan(p,end); continue
            default: throw invalid
            }; i = end
        }; throw invalid
    }
    private mutating func scan(_ start: Int, _ end: Int) throws -> Int {
        guard let frame, end-start >= 6, scans < 64 else { throw invalid }; scans += 1
        let ns = Int(b[start]); guard ns > 0, ns <= components.count, end-start == 4+ns*2 else { throw invalid }
        let ss = Int(b[end-3]), se = Int(b[end-2]), ah = Int(b[end-1] >> 4), al = Int(b[end-1] & 15)
        if progressive {
            guard ss <= se, se < 64, ss == 0 ? se == 0 : ns == 1, al <= 13, ah == 0 || ah == al+1 else { throw invalid }
        } else {
            // The cheap sequential DCT path assumes one interleaved scan. Separate
            // component scans may require full-frame coefficient storage.
            guard ns == components.count, ss == 0, se == 63, ah == 0, al == 0 else { throw invalid }
        }
        var selected: [(k: Int, dc: Huffman?, ac: Huffman?)] = []
        for j in 0..<ns {
            let id = Int(b[start+1+2*j]), tab = Int(b[start+2+2*j])
            guard let k = components.firstIndex(where: { $0.id == id }), !selected.contains(where: { $0.k == k }),
                  quant.contains(components[k].quant), tab & ~0x33 == 0 else { throw invalid }
            let dc = tables[tab >> 4], ac = tables[16+(tab & 15)]
            guard ss != 0 || ah != 0 || dc != nil, se == 0 || ac != nil,
                  ss == 0 || components[k].levels[0] >= 0 else { throw invalid }
            for q in ss...se {
                guard components[k].levels[q] == (ah == 0 ? -1 : ah) else { throw invalid }; components[k].levels[q] = al
            }; selected.append((k,dc,ac))
        }
        let c = selected[0].k
        let nx = ns == 1 ? (frame.width*components[c].h+hMax*8-1)/(hMax*8) : cols
        let ny = ns == 1 ? (frame.height*components[c].v+vMax*8-1)/(vMax*8) : rows
        var bits = JPEGBits(b: b,pos: end), eob = 0, rst = 0
        for mcu in 0..<nx*ny {
            if mcu % 128 == 0 { try scanner.shouldContinue?() }
            if interval > 0 && mcu > 0 && mcu % interval == 0 {
                try bits.align(); guard eob == 0, bits.pos < b.count, b[bits.pos] == 255 else { throw invalid }
                while bits.pos < b.count && b[bits.pos] == 255 {
                    if bits.pos % 4096 == 0 { try scanner.shouldContinue?() }; bits.pos += 1
                }
                guard bits.pos < b.count, b[bits.pos] == 0xd0+rst else { throw invalid }; bits.pos += 1; rst = (rst+1)%8
            }
            for (k,dc,ac) in selected {
                let h = components[k].h, v = components[k].v
                for block in 0..<(ns == 1 ? 1 : h*v) {
                    if ss == 0 {
                        if ah != 0 { _ = try bits.bit() } else {
                            let category = try bits.symbol(dc!); guard category <= 11 else { throw invalid }; _ = try bits.bits(category)
                        }
                    }
                    if se == 0 { continue }
                    let index = ns == 1 ? (mcu/nx)*(cols*h)+mcu%nx : ((mcu/nx)*v+block/h)*(cols*h)+(mcu%nx)*h+block%h
                    var mask = progressive ? components[k].nonzero[index] : 0
                    try Self.acBlock(&bits, ac!, max(1,ss), se, ah, progressive, &mask, &eob)
                    if progressive { components[k].nonzero[index] = mask }
                }
            }
        }
        try bits.align(); guard eob == 0, bits.pos > end else { throw invalid }; return bits.pos
    }
    private static func acBlock(_ bits: inout JPEGBits, _ table: Huffman, _ first: Int, _ last: Int, _ ah: Int,
                                _ progressive: Bool, _ mask: inout UInt64, _ eob: inout Int) throws {
        var k = first
        while k <= last && eob == 0 {
            let rs = try bits.symbol(table), size = rs & 15; var zeros = rs >> 4
            if size == 0 && zeros < 15 {
                guard progressive || zeros == 0 else { throw SsyncClientError.unsupportedMedia }
                eob = try (1 << zeros) + bits.bits(zeros); break
            }
            guard size <= (ah == 0 ? 10 : 1) else { throw SsyncClientError.unsupportedMedia }
            _ = try bits.bits(size)
            // A ZRL consumes exactly 16 zero coefficients (interspersed nonzeros have refinement bits).
            if size == 0 { zeros = 16 }
            while k <= last {
                let bit: UInt64 = 1 << k
                if ah > 0 && mask & bit != 0 { _ = try bits.bit() }
                else if zeros == 0 { break } else { zeros -= 1; k += 1; if size == 0 && zeros == 0 { break }; continue }
                k += 1
            }
            guard zeros == 0 else { throw SsyncClientError.unsupportedMedia }
            if size != 0 { guard k <= last else { throw SsyncClientError.unsupportedMedia }; mask |= 1 << k; k += 1 }
        }
        if eob > 0 {
            if ah > 0 { while k <= last { if mask & (1 << k) != 0 { _ = try bits.bit() }; k += 1 } }; eob -= 1
        }
    }
}

private extension Scanner {
    struct HEVC { let w: Int, h: Int, depth: Int, length: Int }
    /// A single spatial layer, one VPS/SPS/PPS, no in-band parameter-set changes.
    /// Read geometry from the coded SPS too: an ispe alone cannot bound an HEVC decoder.
    func hevc(_ r: Range<Int>) throws -> HEVC {
        let p = r.lowerBound, end = r.upperBound
        guard r.count >= 23, r.count <= 65536, b[p] == 1, b[p+22] == 3 else { throw invalid }
        let depth = 8+Int(b[p+17]&7), length = 1+Int(b[p+21]&3)
        guard depth == 8+Int(b[p+18]&7), [8,10,12].contains(depth), [1,2,4].contains(length) else { throw invalid }
        var i = p+23, seen = Set<Int>(), result: HEVC?
        for _ in 0..<3 {
            guard i+5 <= end else { throw invalid }; let type = Int(b[i]&63), n = be(i+3,2)
            guard (32...34).contains(type), seen.insert(type).inserted, be(i+1,2) == 1, n >= 3, n <= end-i-5 else { throw invalid }; i += 5
            guard b[i] == type*2, b[i+1] == 1 else { throw invalid }
            if type == 33 {
                var rbsp: [UInt8] = [], zeros = 0
                for j in i+2..<i+n {
                    if j % 4096 == 0 { try shouldContinue?() }
                    let byte = b[j]
                    if zeros == 2 && byte == 3 { zeros = 0; continue }; rbsp.append(byte); zeros = byte == 0 ? zeros+1 : 0
                }
                var bit = 0
                func take(_ count: Int) throws -> Int {
                    guard bit+count <= rbsp.count*8 else { throw invalid }; var v = 0
                    for _ in 0..<count { v = v*2+Int((rbsp[bit/8] >> (7-bit%8))&1); bit += 1 }; return v
                }
                func ue() throws -> Int {
                    var zeros = 0; while try take(1) == 0 { zeros += 1; guard zeros <= 20 else { throw invalid } }
                    return try (1<<zeros)-1+take(zeros)
                }
                _ = try take(4); guard try take(3) == 0 else { throw invalid }; _ = try take(1)
                // general_profile_tier_level for max_sub_layers_minus1 == 0.
                bit += 96; _ = try ue(); let chroma = try ue()
                guard chroma == Int(b[p+16]&3), chroma <= 3 else { throw invalid }
                if chroma == 3 { guard try take(1) == 0 else { throw invalid } }
                let w = try ue(), h = try ue(); _ = try pixels(w,h)
                guard try take(1) == 0, try ue()+8 == depth, try ue()+8 == depth else { throw invalid }
                result = HEVC(w: w,h: h,depth: depth,length: length)
            }; i += n
        }
        guard i == end, let result else { throw invalid }; return result
    }
    func checkPicture(_ r: Range<Int>, length: Int, visited: inout Int) throws {
        var i = r.lowerBound
        while i < r.upperBound {
            if visited % 128 == 0 { try shouldContinue?() }
            guard visited < HEIFLimit.nalUnits else { throw SsyncClientError.budgetExceeded }; visited += 1
            let first = i == r.lowerBound
            guard i+length <= r.upperBound else { throw invalid }; let n = be(i,length); i += length
            guard n >= 3, n <= r.upperBound-i, (16...21).contains(b[i]>>1), b[i]&1 == 0, b[i+1] == 1,
                  (b[i+2]&128 != 0) == first else { throw invalid }; i += n
        }
    }
}
