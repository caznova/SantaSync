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
            let cleaned = raw
                .replacingOccurrences(of: "/", with: "_")
                .trimmingCharacters(in: .whitespacesAndNewlines)
            let baseValid = (try? NameValidator.validate(cleaned)) ?? "media-\(idx + 1)"
            var candidate = baseValid
            if usedLowercased.contains(candidate.lowercased()) {
                let ns = baseValid as NSString
                let ext = ns.pathExtension
                let stem = ext.isEmpty ? baseValid : ns.deletingPathExtension
                var n = 2
                repeat {
                    let next = ext.isEmpty ? "\(stem) (\(n))" : "\(stem) (\(n)).\(ext)"
                    candidate = (try? NameValidator.validate(next)) ?? next
                    n += 1
                } while usedLowercased.contains(candidate.lowercased())
            }
            usedLowercased.insert(candidate.lowercased())
            results.append(candidate)
        }
        return results
    }
}
