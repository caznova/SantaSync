import Foundation

public enum DaySelectionState: Sendable, Equatable {
    case none
    case partial
    case all
}

public struct PhotoDayEntry: Identifiable, Sendable, Equatable {
    public let id: String
    public let creationDate: Date?
    public let durationSeconds: Double
    public let isVideo: Bool
    public let pixelWidth: Int
    public let pixelHeight: Int

    public init(
        id: String,
        creationDate: Date?,
        durationSeconds: Double = 0,
        isVideo: Bool = false,
        pixelWidth: Int = 0,
        pixelHeight: Int = 0
    ) {
        self.id = id
        self.creationDate = creationDate
        self.durationSeconds = durationSeconds
        self.isVideo = isVideo
        self.pixelWidth = pixelWidth
        self.pixelHeight = pixelHeight
    }
}

public struct PhotoDayBucket: Identifiable, Sendable, Equatable {
    public let id: String
    public let dayStart: Date?
    public let items: [PhotoDayEntry]

    public init(id: String, dayStart: Date?, items: [PhotoDayEntry]) {
        self.id = id
        self.dayStart = dayStart
        self.items = items
    }

    public func selectedCount(in selectedIDs: Set<String>) -> Int {
        items.reduce(0) { count, entry in
            count + (selectedIDs.contains(entry.id) ? 1 : 0)
        }
    }

    public func selectionState(in selectedIDs: Set<String>) -> DaySelectionState {
        guard !items.isEmpty else { return .none }
        let count = selectedCount(in: selectedIDs)
        if count <= 0 { return .none }
        if count >= items.count { return .all }
        return .partial
    }
}

public enum PhotoDayGrouping {
    public static func group(
        _ entries: [PhotoDayEntry],
        calendar: Calendar = .current
    ) -> [PhotoDayBucket] {
        guard !entries.isEmpty else { return [] }
        let sorted = entries.sorted { a, b in
            switch (a.creationDate, b.creationDate) {
            case let (da?, db?):
                if da != db { return da > db }
                return a.id < b.id
            case (_?, nil):
                return true
            case (nil, _?):
                return false
            case (nil, nil):
                return a.id < b.id
            }
        }

        var order: [Date?] = []
        var grouped: [Date?: [PhotoDayEntry]] = [:]
        for entry in sorted {
            let key = entry.creationDate.map { calendar.startOfDay(for: $0) }
            if grouped[key] == nil {
                order.append(key)
                grouped[key] = [entry]
            } else {
                grouped[key]?.append(entry)
            }
        }

        return order.compactMap { dayStart in
            guard let bucketItems = grouped[dayStart], !bucketItems.isEmpty else { return nil }
            let bucketID: String
            if let dayStart {
                let comps = calendar.dateComponents([.year, .month, .day], from: dayStart)
                bucketID = String(
                    format: "%04d-%02d-%02d",
                    comps.year ?? 0,
                    comps.month ?? 0,
                    comps.day ?? 0
                )
            } else {
                bucketID = "unknown"
            }
            return PhotoDayBucket(id: bucketID, dayStart: dayStart, items: bucketItems)
        }
    }

    public static func toggleDay(
        _ bucket: PhotoDayBucket,
        in selectedIDs: Set<String>
    ) -> Set<String> {
        guard !bucket.items.isEmpty else { return selectedIDs }
        let dayIDs = Set(bucket.items.map(\.id))
        if dayIDs.isSubset(of: selectedIDs) {
            return selectedIDs.subtracting(dayIDs)
        } else {
            return selectedIDs.union(dayIDs)
        }
    }

    /// Validates and disambiguates duplicate filenames across distinct assets in one selection
    /// (for example, multiple Messaging/Camera exports sharing `IMG_0001.JPG` on the same day).
    public static func deduplicatedFilenames(_ rawNames: [String]) -> [String] {
        var usedLowercased = Set<String>()
        var results: [String] = []
        results.reserveCapacity(rawNames.count)

        for (idx, raw) in rawNames.enumerated() {
            let baseValid = sanitizedValidFilename(raw, fallbackIndex: idx + 1)
            var candidate = baseValid
            if usedLowercased.contains(candidate.lowercased()) {
                var n = 2
                repeat {
                    let next = NameValidator.collisionCandidate(
                        baseValid,
                        index: n,
                        maxUTF8Bytes: NameValidator.maxLength
                    )
                    candidate = (try? NameValidator.validate(next)) ?? "media-\(idx + 1)-\(n)"
                    n += 1
                } while usedLowercased.contains(candidate.lowercased())
            }
            usedLowercased.insert(candidate.lowercased())
            results.append(candidate)
        }
        return results
    }

    private static func sanitizedValidFilename(_ raw: String, fallbackIndex: Int) -> String {
        let cleaned = raw
            .precomposedStringWithCanonicalMapping
            .replacingOccurrences(of: "\0", with: "")
            .replacingOccurrences(of: "/", with: "_")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        if let valid = try? NameValidator.validate(cleaned) {
            return valid
        }
        let fallbackStem = "media-\(fallbackIndex)"
        guard !cleaned.isEmpty, cleaned != ".", cleaned != ".." else {
            return fallbackStem
        }
        var stem = cleaned[...]
        var ext = ""[...]
        if let dot = cleaned.lastIndex(of: "."),
           dot != cleaned.startIndex,
           cleaned.index(after: dot) != cleaned.endIndex {
            let candidateExt = cleaned[dot...]
            // Preserve valid extensions within a sensible byte budget so MIME/viewer detection stays intact.
            if candidateExt.utf8.count <= 64 {
                stem = cleaned[..<dot]
                ext = candidateExt
            }
        }
        let maxStemBytes = NameValidator.maxLength - ext.utf8.count
        var end = stem.startIndex
        var remaining = max(0, maxStemBytes)
        while end < stem.endIndex {
            let next = stem.index(after: end)
            let bytes = stem[end..<next].utf8.count
            guard bytes <= remaining else { break }
            remaining -= bytes
            end = next
        }
        let truncatedStem = stem[..<end]
        let rebuilt = (truncatedStem.isEmpty ? fallbackStem[...] : truncatedStem) + ext
        if let valid = try? NameValidator.validate(String(rebuilt)) {
            return valid
        }
        if !ext.isEmpty, let validFallbackWithExt = try? NameValidator.validate(fallbackStem + ext) {
            return validFallbackWithExt
        }
        return fallbackStem
    }

    /// Maps PhotoKit / iCloud Photo Library / NSURL errors to typed `SsyncClientError` or `CancellationError`
    /// so offline iCloud fetches surface `.network` instead of generic `"Local storage I/O failed."`.
    public static func mapPhotoAssetError(_ error: Error) -> Error {
        if error is CancellationError { return error }
        if let typed = error as? SsyncClientError { return typed }

        var current: NSError? = error as NSError
        var depth = 0
        while let ns = current, depth < 5 {
            if (ns.domain == NSCocoaErrorDomain && ns.code == NSUserCancelledError)
                || (ns.domain == "PHPhotosErrorDomain" && ns.code == 3072) {
                return CancellationError()
            }
            if ns.domain == NSURLErrorDomain
                || ns.domain == "CloudPhotoLibraryErrorDomain"
                || ns.domain == "CKErrorDomain"
                || (ns.domain == "PHPhotosErrorDomain" && (ns.code == 3164 || ns.code == 3303)) {
                return SsyncClientError.network
            }
            if (ns.domain == NSCocoaErrorDomain && ns.code == NSFileWriteOutOfSpaceError)
                || (ns.domain == NSPOSIXErrorDomain && ns.code == Int(ENOSPC)) {
                return SsyncClientError.noSpace
            }
            current = ns.userInfo[NSUnderlyingErrorKey] as? NSError
            depth += 1
        }
        return SsyncClientError.io
    }
}
