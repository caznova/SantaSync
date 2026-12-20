import Darwin
import Photos
import PhotosUI
import SsyncIOSCore
import SwiftUI
import UIKit
import UniformTypeIdentifiers

struct PreparedPhotoAsset: Sendable {
    let source: PinnedUploadSource
    let dateMs: Int64
}

enum PhotoKitAssetStreamer {
    struct AssetPlan: Sendable {
        let localIdentifier: String
        let finalFilename: String
    }

    /// Pre-computes validated, collision-free filenames for all selected assets in display order.
    static func planAssets(identifiers: [String]) -> [AssetPlan] {
        guard !identifiers.isEmpty else { return [] }
        let fetched = PHAsset.fetchAssets(withLocalIdentifiers: identifiers, options: nil)
        var byID: [String: PHAsset] = [:]
        fetched.enumerateObjects { asset, _, _ in
            byID[asset.localIdentifier] = asset
        }
        var orderedIDs: [String] = []
        var rawNames: [String] = []
        for (index, id) in identifiers.enumerated() {
            guard let asset = byID[id] else { continue }
            orderedIDs.append(id)
            if let resource = preferredResource(for: asset),
               !resource.originalFilename.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                rawNames.append(resource.originalFilename)
            } else {
                let fallbackExt = asset.mediaType == .video ? "mov" : "jpg"
                rawNames.append("media-\(index + 1).\(fallbackExt)")
            }
        }
        let uniqueNames = PhotoDayGrouping.deduplicatedFilenames(rawNames)
        return zip(orderedIDs, uniqueNames).map { AssetPlan(localIdentifier: $0.0, finalFilename: $0.1) }
    }

    private static func preferredResource(for asset: PHAsset) -> PHAssetResource? {
        let resources = PHAssetResource.assetResources(for: asset)
        let preferredTypes: [PHAssetResourceType] = asset.mediaType == .video
            ? [.fullSizeVideo, .video]
            : [.fullSizePhoto, .photo, .alternatePhoto]
        for kind in preferredTypes {
            if let match = resources.first(where: { $0.type == kind }) {
                return match
            }
        }
        return resources.first { res in
            switch res.type {
            case .adjustmentData, .adjustmentBasePhoto, .adjustmentBaseVideo, .pairedVideo, .fullSizePairedVideo:
                return false
            default:
                return true
            }
        }
    }

    /// Streams a `PHAsset` into an unlinked file descriptor (`st_nlink == 0` BEFORE any media bytes
    /// are written), freezes its modification timestamp, and wraps it in a `PinnedUploadSource`.
    /// Zero plaintext directory entries remain on disk even if the process is killed mid-stream.
    static func materialize(_ plan: AssetPlan) async throws -> PreparedPhotoAsset {
        try Task.checkCancellation()
        let fetched = PHAsset.fetchAssets(withLocalIdentifiers: [plan.localIdentifier], options: nil)
        guard let asset = fetched.firstObject,
              let resource = preferredResource(for: asset) else {
            throw SsyncClientError.missingFile
        }

        let mime = UTType(resource.uniformTypeIdentifier)?.preferredMIMEType
            ?? UTType(filenameExtension: (plan.finalFilename as NSString).pathExtension)?.preferredMIMEType
            ?? (asset.mediaType == .video ? "video/quicktime" : "image/jpeg")
        let creationDate = asset.creationDate
        let dateMs = max(0, Int64((creationDate?.timeIntervalSince1970 ?? 0) * 1000))
        let modDate = asset.modificationDate ?? creationDate
        let modTimestampMs = max(0, Int64((modDate?.timeIntervalSince1970 ?? 0) * 1000))
        let pixelW = UInt32(clamping: max(0, asset.pixelWidth))
        let pixelH = UInt32(clamping: max(0, asset.pixelHeight))

        let tempURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("ssync-ph-\(UUID().uuidString)")
        let fd = tempURL.withUnsafeFileSystemRepresentation { path -> Int32 in
            guard let path else { return -1 }
            let opened = Darwin.open(path, O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC | O_NOFOLLOW, S_IRUSR | S_IWUSR)
            if opened >= 0 {
                // Unlink immediately at 0 bytes before streaming any media payload.
                if Darwin.unlink(path) != 0 {
                    Darwin.close(opened)
                    return -1
                }
            }
            return opened
        }
        guard fd >= 0 else { throw SsyncClientError.io }
        defer { Darwin.close(fd) }

        var initialStat = stat()
        guard fstat(fd, &initialStat) == 0, initialStat.st_nlink == 0 else {
            throw SsyncClientError.io
        }

        do {
            try await streamResource(resource, into: fd)
        } catch {
            throw PhotoDayGrouping.mapPhotoAssetError(error)
        }
        try Task.checkCancellation()

        // Always freeze a deterministic mtime on the temp fd (even when creationDate is nil)
        // so re-selecting the same PhotoKit asset produces the identical mtimeMs for durable resume.
        let frozenInterval = max(0, (creationDate ?? modDate)?.timeIntervalSince1970 ?? 0)
        let secs = Int(frozenInterval)
        let nanos = Int((frozenInterval - Double(secs)) * 1_000_000_000)
        var times = (
            timespec(tv_sec: secs, tv_nsec: max(0, min(999_999_999, nanos))),
            timespec(tv_sec: secs, tv_nsec: max(0, min(999_999_999, nanos)))
        )
        _ = withUnsafePointer(to: &times.0) { ptr in
            futimens(fd, ptr)
        }

        var finalStat = stat()
        guard fstat(fd, &finalStat) == 0, finalStat.st_size >= 0 else {
            throw SsyncClientError.io
        }
        let fileSize = UInt64(finalStat.st_size)
        let logicalID = "photokit:\(asset.localIdentifier):\(modTimestampMs):\(fileSize)"

        let pinned = try PinnedUploadSource.openOwnedDescriptor(
            fd: fd,
            displayName: plan.finalFilename,
            mime: mime,
            logicalIdentity: logicalID,
            takenAtMs: dateMs,
            pixelWidth: pixelW,
            pixelHeight: pixelH
        )
        return PreparedPhotoAsset(source: pinned, dateMs: pinned.size > 0 ? dateMs : 0)
    }

    private static func streamResource(_ resource: PHAssetResource, into fd: Int32) async throws {
        final class RequestBox: @unchecked Sendable {
            private let lock = NSLock()
            private var requestID: PHAssetResourceDataRequestID = PHInvalidAssetResourceDataRequestID
            private var cancelled = false
            private var writeError: Error?

            func setRequestID(_ id: PHAssetResourceDataRequestID) {
                let shouldCancel = lock.withLock { () -> Bool in
                    requestID = id
                    return cancelled
                }
                if shouldCancel && id != PHInvalidAssetResourceDataRequestID {
                    PHAssetResourceManager.default().cancelDataRequest(id)
                }
            }

            func cancel() {
                let id = lock.withLock { () -> PHAssetResourceDataRequestID in
                    cancelled = true
                    return requestID
                }
                if id != PHInvalidAssetResourceDataRequestID {
                    PHAssetResourceManager.default().cancelDataRequest(id)
                }
            }

            func recordWriteError(_ error: Error) {
                lock.withLock {
                    if writeError == nil { writeError = error }
                }
                cancel()
            }

            func currentWriteError() -> Error? {
                lock.withLock { writeError }
            }
        }

        let box = RequestBox()
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
                let options = PHAssetResourceRequestOptions()
                options.isNetworkAccessAllowed = true
                let reqID = PHAssetResourceManager.default().requestData(
                    for: resource,
                    options: options,
                    dataReceivedHandler: { chunk in
                        guard box.currentWriteError() == nil, !chunk.isEmpty else { return }
                        do {
                            try chunk.withUnsafeBytes { raw in
                                guard let base = raw.baseAddress else { return }
                                var written = 0
                                while written < raw.count {
                                    let n = Darwin.write(fd, base.advanced(by: written), raw.count - written)
                                    if n < 0 && errno == EINTR { continue }
                                    guard n > 0 else { throw SsyncClientError.io }
                                    written += n
                                }
                            }
                        } catch {
                            box.recordWriteError(error)
                        }
                    },
                    completionHandler: { error in
                        if let writeErr = box.currentWriteError() {
                            continuation.resume(throwing: writeErr)
                        } else if let error {
                            let mapped = PhotoDayGrouping.mapPhotoAssetError(error)
                            continuation.resume(throwing: mapped)
                        } else {
                            continuation.resume(returning: ())
                        }
                    }
                )
                box.setRequestID(reqID)
            }
        } onCancel: {
            box.cancel()
        }
    }
}

private enum PhotoMediaFilter: Int, CaseIterable, Identifiable {
    case all = 0
    case photos = 1
    case videos = 2
    var id: Int { rawValue }
}

@MainActor
@Observable
private final class PhotoDayPickerModel {
    static let pageStep = 2500
    var authorization: PHAuthorizationStatus = PHPhotoLibrary.authorizationStatus(for: .readWrite)
    var loading = false
    var loadingMore = false
    var filter: PhotoMediaFilter = .all
    private(set) var allEntries: [PhotoDayEntry] = []
    private(set) var buckets: [PhotoDayBucket] = []
    private(set) var hasMoreAssets = false
    var selectedIDs: Set<String> = []
    let imageManager = PHCachingImageManager()
    private var assetsByID: [String: PHAsset] = [:]
    private var knownEntriesByID: [String: PhotoDayEntry] = [:]
    private var fetchLimit: Int = pageStep
    private var reloadRevision: UInt64 = 0

    var filteredEntries: [PhotoDayEntry] {
        allEntries
    }

    var canAccessLibrary: Bool {
        authorization == .authorized || authorization == .limited
    }

    func asset(for id: String) -> PHAsset? {
        assetsByID[id]
    }

    func ensureAuthorizedAndLoad() async {
        let current = PHPhotoLibrary.authorizationStatus(for: .readWrite)
        if current == .notDetermined {
            authorization = await PHPhotoLibrary.requestAuthorization(for: .readWrite)
        } else {
            authorization = current
        }
        guard canAccessLibrary else { return }
        await reloadAssets(resetLimit: true)
    }

    func setFilter(_ newFilter: PhotoMediaFilter) async {
        guard filter != newFilter else { return }
        filter = newFilter
        await reloadAssets(resetLimit: true)
    }

    func loadOlderAssets() async {
        guard canAccessLibrary, hasMoreAssets, !loading, !loadingMore else { return }
        fetchLimit += Self.pageStep
        loadingMore = true
        defer { loadingMore = false }
        await performFetch(targetLimit: fetchLimit)
    }

    func reloadAssets(resetLimit: Bool = false) async {
        guard canAccessLibrary else { return }
        if resetLimit { fetchLimit = Self.pageStep }
        loading = true
        defer { loading = false }
        await performFetch(targetLimit: fetchLimit)
    }

    private func performFetch(targetLimit: Int) async {
        reloadRevision &+= 1
        let rev = reloadRevision
        let activeFilter = filter
        let currentSelected = selectedIDs
        let calendar = Calendar.current
        let fetched = await Task.detached(priority: .userInitiated) { () -> ([PhotoDayEntry], [PhotoDayBucket], [String: PHAsset], Bool, Set<String>) in
            let options = PHFetchOptions()
            options.sortDescriptors = [NSSortDescriptor(key: "creationDate", ascending: false)]
            switch activeFilter {
            case .all:
                options.predicate = NSPredicate(
                    format: "mediaType == %d OR mediaType == %d",
                    PHAssetMediaType.image.rawValue,
                    PHAssetMediaType.video.rawValue
                )
            case .photos:
                options.predicate = NSPredicate(format: "mediaType == %d", PHAssetMediaType.image.rawValue)
            case .videos:
                options.predicate = NSPredicate(format: "mediaType == %d", PHAssetMediaType.video.rawValue)
            }
            let result = PHAsset.fetchAssets(with: options)
            var entries: [PhotoDayEntry] = []
            var map: [String: PHAsset] = [:]
            entries.reserveCapacity(min(result.count, targetLimit + 64))
            var boundaryDaySet = false
            var boundaryDay: Date?
            var hasMore = false

            result.enumerateObjects { asset, _, stop in
                let assetDay = asset.creationDate.map { calendar.startOfDay(for: $0) }
                if entries.count >= targetLimit {
                    if !boundaryDaySet {
                        boundaryDay = entries.last?.creationDate.map { calendar.startOfDay(for: $0) }
                        boundaryDaySet = true
                    }
                    // Complete the entire calendar day before stopping so a day header never selects half a day.
                    if assetDay != boundaryDay {
                        hasMore = true
                        stop.pointee = true
                        return
                    }
                }
                let id = asset.localIdentifier
                map[id] = asset
                entries.append(
                    PhotoDayEntry(
                        id: id,
                        creationDate: asset.creationDate,
                        durationSeconds: asset.duration,
                        isVideo: asset.mediaType == .video,
                        pixelWidth: asset.pixelWidth,
                        pixelHeight: asset.pixelHeight
                    )
                )
            }
            let grouped = PhotoDayGrouping.group(entries, calendar: calendar)
            var survivingSelected = currentSelected
            if !currentSelected.isEmpty {
                let check = PHAsset.fetchAssets(withLocalIdentifiers: Array(currentSelected), options: nil)
                var existing = Set<String>()
                check.enumerateObjects { asset, _, _ in
                    existing.insert(asset.localIdentifier)
                }
                survivingSelected.formIntersection(existing)
            }
            return (entries, grouped, map, hasMore, survivingSelected)
        }.value

        guard rev == reloadRevision else { return }
        allEntries = fetched.0
        buckets = fetched.1
        assetsByID = fetched.2
        hasMoreAssets = fetched.3
        for entry in fetched.0 {
            knownEntriesByID[entry.id] = entry
        }
        selectedIDs = fetched.4
        knownEntriesByID = knownEntriesByID.filter { fetched.4.contains($0.key) || assetsByID[$0.key] != nil }
    }

    func toggleItem(_ id: String) {
        if selectedIDs.contains(id) {
            selectedIDs.remove(id)
        } else {
            selectedIDs.insert(id)
        }
    }

    func toggleDay(_ bucket: PhotoDayBucket) {
        selectedIDs = PhotoDayGrouping.toggleDay(bucket, in: selectedIDs)
    }

    func toggleSelectAllVisible() {
        let visible = Set(filteredEntries.map(\.id))
        if !visible.isEmpty && visible.isSubset(of: selectedIDs) {
            selectedIDs.subtract(visible)
        } else {
            selectedIDs.formUnion(visible)
        }
    }

    var orderedSelectedIdentifiers: [String] {
        guard !selectedIDs.isEmpty else { return [] }
        let entries = selectedIDs.compactMap { id -> PhotoDayEntry? in
            knownEntriesByID[id] ?? PhotoDayEntry(id: id, creationDate: nil)
        }
        return entries.sorted { a, b in
            switch (a.creationDate, b.creationDate) {
            case let (da?, db?):
                if da != db { return da > db }
                return a.id < b.id
            case (_?, nil): return true
            case (nil, _?): return false
            case (nil, nil): return a.id < b.id
            }
        }.map(\.id)
    }
}

struct PhotoDayPickerSheet: View {
    let onUpload: ([String]) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var model = PhotoDayPickerModel()

    private var allVisibleSelected: Bool {
        let visible = model.filteredEntries
        return !visible.isEmpty && visible.allSatisfy { model.selectedIDs.contains($0.id) }
    }

    var body: some View {
        NavigationStack {
            Group {
                if !model.canAccessLibrary && model.authorization != .notDetermined {
                    permissionDeniedView
                } else if model.loading && model.allEntries.isEmpty {
                    ProgressView("Loading…")
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                } else {
                    pickerBody
                }
            }
            .navigationTitle("Select by Day")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button("Cancel") { dismiss() }
                        .accessibilityIdentifier("photoDayPicker.cancel")
                }
                ToolbarItem(placement: .topBarTrailing) {
                    Button {
                        submit()
                    } label: {
                        Text("Upload (\(model.selectedIDs.count))")
                            .fontWeight(.semibold)
                    }
                    .disabled(model.selectedIDs.isEmpty)
                    .accessibilityIdentifier("photoDayPicker.uploadTop")
                }
            }
            .safeAreaInset(edge: .bottom, spacing: 0) {
                if model.canAccessLibrary {
                    bottomActionBar
                }
            }
            .task {
                await model.ensureAuthorizedAndLoad()
            }
        }
    }

    private func submit() {
        let chosen = model.orderedSelectedIdentifiers
        guard !chosen.isEmpty else { return }
        dismiss()
        onUpload(chosen)
    }

    private var permissionDeniedView: some View {
        ContentUnavailableView {
            Label("Photos Access Required", systemImage: "photo.on.rectangle.angled")
        } description: {
            Text("Allow Photos access in Settings to browse photos and videos grouped by day and select an entire day in one tap.")
        } actions: {
            Button("Open Settings") {
                if let url = URL(string: UIApplication.openSettingsURLString) {
                    UIApplication.shared.open(url)
                }
            }
            .buttonStyle(.borderedProminent)
        }
    }

    private var pickerBody: some View {
        VStack(spacing: 0) {
            VStack(spacing: 8) {
                HStack(spacing: 10) {
                    Picker("Filter", selection: Binding(
                        get: { model.filter },
                        set: { chosen in Task { await model.setFilter(chosen) } }
                    )) {
                        Text("All").tag(PhotoMediaFilter.all)
                        Text("Photos").tag(PhotoMediaFilter.photos)
                        Text("Videos").tag(PhotoMediaFilter.videos)
                    }
                    .pickerStyle(.segmented)

                    if !model.filteredEntries.isEmpty {
                        Button(allVisibleSelected ? "Deselect All" : "Select All") {
                            model.toggleSelectAllVisible()
                        }
                        .font(.footnote.weight(.medium))
                    }
                }

                if model.authorization == .limited {
                    HStack {
                        Text("Limited photo access is active.")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Spacer()
                        Button("Select More Photos…") {
                            presentLimitedPicker()
                        }
                        .font(.caption.weight(.semibold))
                    }
                }
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 8)
            .background(.bar)

            Divider()

            if model.buckets.isEmpty {
                ContentUnavailableView(
                    "No Photos or Videos",
                    systemImage: "photo.on.rectangle"
                )
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 14, pinnedViews: [.sectionHeaders]) {
                        ForEach(model.buckets) { bucket in
                            Section {
                                LazyVGrid(
                                    columns: [GridItem(.adaptive(minimum: 104, maximum: 156), spacing: 6)],
                                    spacing: 6
                                ) {
                                    ForEach(bucket.items) { entry in
                                        PhotoDayGridCell(
                                            entry: entry,
                                            asset: model.asset(for: entry.id),
                                            imageManager: model.imageManager,
                                            selected: model.selectedIDs.contains(entry.id)
                                        ) {
                                            model.toggleItem(entry.id)
                                        }
                                    }
                                }
                                .padding(.horizontal, 12)
                            } header: {
                                PhotoDaySectionHeader(
                                    bucket: bucket,
                                    state: bucket.selectionState(in: model.selectedIDs),
                                    selectedCount: bucket.selectedCount(in: model.selectedIDs)
                                ) {
                                    model.toggleDay(bucket)
                                }
                            }
                        }

                        if model.hasMoreAssets {
                            HStack {
                                Spacer()
                                if model.loadingMore {
                                    ProgressView()
                                } else {
                                    Button("Load Older") {
                                        Task { await model.loadOlderAssets() }
                                    }
                                    .buttonStyle(.bordered)
                                    .accessibilityIdentifier("photoDayPicker.loadOlder")
                                }
                                Spacer()
                            }
                            .padding(.vertical, 8)
                        }
                    }
                    .padding(.vertical, 8)
                }
            }
        }
    }

    private var bottomActionBar: some View {
        VStack(spacing: 0) {
            Divider()
            HStack(spacing: 12) {
                if !model.selectedIDs.isEmpty {
                    Text("\(model.selectedIDs.count) selected")
                        .font(.subheadline.weight(.medium))
                    Button("Clear") {
                        model.selectedIDs.removeAll()
                    }
                    .font(.subheadline)
                } else {
                    Text("Tap a date header to select the whole day")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
                Spacer(minLength: 4)
                Button {
                    submit()
                } label: {
                    Text("Upload (\(model.selectedIDs.count))")
                        .fontWeight(.semibold)
                }
                .buttonStyle(.borderedProminent)
                .disabled(model.selectedIDs.isEmpty)
                .accessibilityIdentifier("photoDayPicker.uploadBottom")
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 10)
            .background(.bar)
        }
    }

    private func presentLimitedPicker() {
        guard let scene = UIApplication.shared.connectedScenes.first as? UIWindowScene,
              var top = scene.windows.first(where: \.isKeyWindow)?.rootViewController else {
            return
        }
        while let presented = top.presentedViewController {
            top = presented
        }
        PHPhotoLibrary.shared().presentLimitedLibraryPicker(from: top) { _ in
            Task { @MainActor in
                await model.reloadAssets()
            }
        }
    }
}

@MainActor
private enum PhotoDayHeaderFormatters {
    private static var cachedLocale: Locale?
    private static var cachedTimeZone: TimeZone?
    private static let shortFormatter: DateFormatter = {
        let fmt = DateFormatter()
        fmt.dateStyle = .medium
        fmt.timeStyle = .none
        return fmt
    }()
    private static let fullFormatter = DateFormatter()

    private static func syncIfNeeded() {
        let locale = Locale.current
        let tz = TimeZone.current
        if cachedLocale != locale || cachedTimeZone != tz {
            cachedLocale = locale
            cachedTimeZone = tz
            shortFormatter.locale = locale
            shortFormatter.timeZone = tz
            fullFormatter.locale = locale
            fullFormatter.timeZone = tz
            fullFormatter.setLocalizedDateFormatFromTemplate("EEEEdMMMyyyy")
        }
    }

    static func shortString(from date: Date) -> String {
        syncIfNeeded()
        return shortFormatter.string(from: date)
    }

    static func fullString(from date: Date) -> String {
        syncIfNeeded()
        return fullFormatter.string(from: date)
    }
}

private struct PhotoDaySectionHeader: View {
    let bucket: PhotoDayBucket
    let state: DaySelectionState
    let selectedCount: Int
    let onToggle: () -> Void

    private var iconName: String {
        switch state {
        case .none: "circle"
        case .partial: "minus.circle.fill"
        case .all: "checkmark.circle.fill"
        }
    }

    private var title: String {
        guard let date = bucket.dayStart else {
            return String(localized: "Unknown Date")
        }
        let cal = Calendar.current
        let short = PhotoDayHeaderFormatters.shortString(from: date)
        if cal.isDateInToday(date) {
            return String(format: String(localized: "Today · %@"), short)
        }
        if cal.isDateInYesterday(date) {
            return String(format: String(localized: "Yesterday · %@"), short)
        }
        return PhotoDayHeaderFormatters.fullString(from: date)
    }

    private var summary: String {
        if selectedCount > 0 {
            return String(
                format: String(localized: "%lld/%lld selected"),
                Int64(selectedCount),
                Int64(bucket.items.count)
            )
        }
        return String(
            format: String(localized: "%lld items"),
            Int64(bucket.items.count)
        )
    }

    var body: some View {
        Button(action: onToggle) {
            HStack(spacing: 10) {
                Image(systemName: iconName)
                    .font(.system(size: 21, weight: .semibold))
                    .foregroundStyle(state == .none ? Color.secondary : Color.accentColor)
                Text(title)
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                Spacer(minLength: 6)
                Text(summary)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(selectedCount > 0 ? Color.accentColor : Color.secondary)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 9)
            .background(
                RoundedRectangle(cornerRadius: 10)
                    .fill(selectedCount > 0 ? Color.accentColor.opacity(0.14) : Color(.secondarySystemBackground))
            )
            .padding(.horizontal, 12)
            .background(.background.opacity(0.95))
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("photoDayPicker.day.\(bucket.id)")
    }
}

private struct PhotoDayGridCell: View {
    let entry: PhotoDayEntry
    let asset: PHAsset?
    let imageManager: PHCachingImageManager
    let selected: Bool
    let onTap: () -> Void
    @State private var thumbnail: UIImage?
    @State private var requestID: PHImageRequestID = PHInvalidImageRequestID

    private var durationText: String {
        let total = max(0, Int(entry.durationSeconds.rounded()))
        let m = total / 60
        let s = total % 60
        return String(format: "%d:%02d", m, s)
    }

    var body: some View {
        Button(action: onTap) {
            ZStack {
                if let thumbnail {
                    GeometryReader { geo in
                        Image(uiImage: thumbnail)
                            .resizable()
                            .scaledToFill()
                            .frame(width: geo.size.width, height: geo.size.height)
                            .clipped()
                    }
                } else {
                    Color(.secondarySystemFill)
                    Image(systemName: entry.isVideo ? "video" : "photo")
                        .font(.system(size: 24))
                        .foregroundStyle(.secondary)
                }
            }
            .aspectRatio(1, contentMode: .fit)
            .clipShape(RoundedRectangle(cornerRadius: 8))
            .overlay(
                RoundedRectangle(cornerRadius: 8)
                    .strokeBorder(selected ? Color.accentColor : Color.clear, lineWidth: 3)
            )
            .overlay(alignment: .topTrailing) {
                Image(systemName: selected ? "checkmark.circle.fill" : "circle")
                    .font(.system(size: 20, weight: .semibold))
                    .foregroundStyle(selected ? Color.accentColor : .white)
                    .background(Circle().fill(.black.opacity(0.35)))
                    .padding(6)
            }
            .overlay(alignment: .bottomTrailing) {
                if entry.isVideo {
                    HStack(spacing: 3) {
                        Image(systemName: "video.fill")
                            .font(.system(size: 9))
                        Text(durationText)
                            .font(.system(size: 10, weight: .semibold).monospacedDigit())
                    }
                    .foregroundStyle(.white)
                    .padding(.horizontal, 6)
                    .padding(.vertical, 2)
                    .background(.black.opacity(0.65), in: Capsule())
                    .padding(5)
                }
            }
        }
        .buttonStyle(.plain)
        .task(id: entry.id) {
            guard thumbnail == nil, let asset else { return }
            let options = PHImageRequestOptions()
            options.deliveryMode = .opportunistic
            options.resizeMode = .fast
            options.isNetworkAccessAllowed = true
            let entryID = entry.id
            let id = imageManager.requestImage(
                for: asset,
                targetSize: CGSize(width: 240, height: 240),
                contentMode: .aspectFill,
                options: options
            ) { image, info in
                let isDegraded = (info?[PHImageResultIsDegradedKey] as? Bool) ?? false
                Task { @MainActor in
                    guard self.entry.id == entryID else { return }
                    if let image {
                        self.thumbnail = image
                    }
                    if !isDegraded {
                        self.requestID = PHInvalidImageRequestID
                    }
                }
            }
            requestID = id
            await withTaskCancellationHandler {
                while !Task.isCancelled && requestID == id {
                    try? await Task.sleep(for: .milliseconds(250))
                }
            } onCancel: {
                imageManager.cancelImageRequest(id)
            }
        }
        .onDisappear {
            if requestID != PHInvalidImageRequestID {
                imageManager.cancelImageRequest(requestID)
                requestID = PHInvalidImageRequestID
            }
        }
    }
}
