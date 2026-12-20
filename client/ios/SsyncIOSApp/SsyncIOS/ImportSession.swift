import CoreTransferable
import Darwin
import PhotosUI
import os
import SsyncIOSCore
import SwiftUI
import UniformTypeIdentifiers

struct ConflictMetadata { let size: UInt64, mtimeMs: Int64 }

private struct SelectedFile: Sendable {
    let source: PinnedUploadSource
    let date: Int64
    var metadata: ConflictMetadata { .init(size: source.size, mtimeMs: date) }
}

private struct SelectedFolder {
    let name: String, date: Int64
    let files: [SelectedFile], folders: [SelectedFolder]
}

private struct DeliveredCleanupError: Error {}

/// The picker owns the URL (and may unlink it as soon as its callback returns).
/// Duplicate the actual descriptor while the representation is still open.
/// Attempt in-place access first; fall back to a system-delivered representation when
/// Photos cannot supply an openable in-place descriptor (e.g. a transcoded asset).
/// A pinned non-original is unlinked by identity inside coordination. Before pinning,
/// an undelivered copy remains system-managed; never retry deletion by bare path.
private struct PickedMediaInPlace: Transferable {
    let selection: Result<SelectedFile, Error>
    static var transferRepresentation: some TransferRepresentation {
        FileRepresentation(importedContentType: .image, shouldAttemptToOpenInPlace: true) { try Self(receiving: $0) }
        FileRepresentation(importedContentType: .movie, shouldAttemptToOpenInPlace: true) { try Self(receiving: $0) }
    }
    init(receiving file: ReceivedTransferredFile) throws {
        // A delivered copy's cleanup error must not be masked by the in-place fallback.
        do { selection = .success(try PickedMediaDelivered.receive(file)) }
        catch let error as DeliveredCleanupError { selection = .failure(error) }
    }
}

private struct PickedMediaDelivered: Transferable {
    let selected: SelectedFile
    static var transferRepresentation: some TransferRepresentation {
        FileRepresentation(importedContentType: .image, shouldAttemptToOpenInPlace: false) { try Self(receiving: $0) }
        FileRepresentation(importedContentType: .movie, shouldAttemptToOpenInPlace: false) { try Self(receiving: $0) }
    }
    init(receiving file: ReceivedTransferredFile) throws { selected = try Self.receive(file) }
    static func receive(_ file: ReceivedTransferredFile) throws -> SelectedFile {
        let url = file.file, scope = ScopedURL(url)
        defer { withExtendedLifetime(scope) {} }
        let unlinkCopy = !file.isOriginalFile
        return try ProviderDiscovery.coordinated(url) { location in
            let metadata = try ProviderMetadata(location)
            return try ProviderDiscovery.pin(location, metadata: metadata, unlinkDeliveredCopy: unlinkCopy)
        }
    }
}

private final class ScopedURL: Sendable {
    let url: URL
    let acquired: Bool
    init(_ url: URL) { self.url = url; acquired = url.startAccessingSecurityScopedResource() }
    deinit { if acquired { url.stopAccessingSecurityScopedResource() } }
}

private struct ProviderMetadata: Sendable {
    let name: String, mime: String, date: Int64, directory: Bool
    init(_ url: URL) throws {
        let info = try url.resourceValues(forKeys: [.isRegularFileKey, .isDirectoryKey, .isSymbolicLinkKey, .contentModificationDateKey, .contentTypeKey])
        guard info.isSymbolicLink != true, info.isRegularFile == true || info.isDirectory == true else { throw SsyncClientError.invalidArgument }
        directory = info.isDirectory == true; name = try NameValidator.validate(url.lastPathComponent)
        mime = info.contentType?.preferredMIMEType ?? UTType(filenameExtension: url.pathExtension)?.preferredMIMEType ?? ""
        date = Int64((info.contentModificationDate?.timeIntervalSince1970 ?? 0) * 1000)
    }
}

// Serialize provider access outside the UI actor; blocking a provider must not stall a wipe.
enum ProviderDiscovery {
    fileprivate struct SelectionLimit: Error {}

    static func readToken(from url: URL) async throws -> String {
        try await read {
            let scope = ScopedURL(url)
            defer { withExtendedLifetime(scope) {} }
            return try coordinated(url) { location in
                let handle = try FileHandle(forReadingFrom: location)
                defer { try? handle.close() }
                var bytes = Data()
                defer { bytes.resetBytes(in: 0..<bytes.count) }
                let cap = 64 * 1024
                while let part = try handle.read(upToCount: min(8192, cap + 1 - bytes.count)), !part.isEmpty {
                    guard part.count <= cap - bytes.count else { throw CocoaError(.fileReadTooLarge) }
                    bytes.append(part)
                }
                guard let value = String(data: bytes, encoding: .utf8) else { throw CocoaError(.fileReadCorruptFile) }
                return value.trimmingCharacters(in: .whitespacesAndNewlines)
            }
        }
    }

    fileprivate static func coordinated<T>(_ url: URL, _ body: (URL) throws -> T) throws -> T {
        var result: Result<T, Error>?, error: NSError?
        NSFileCoordinator().coordinate(readingItemAt: url, options: [], error: &error) { location in
            result = Result { try body(location) }
        }
        guard let result else { throw error ?? CocoaError(.fileReadUnknown) as NSError }
        return try result.get()
    }

    /// NSFileCoordinator's accessor is synchronous. Wait only on our serial provider queue;
    /// pinFile runs on Core's independent transfer lane and uses its shared ParentAnchorCache.
    fileprivate static func pinFile(_ url: URL, metadata: ProviderMetadata) throws -> SelectedFile {
        dispatchPrecondition(condition: .onQueue(lane))
        let result = OSAllocatedUnfairLock<Result<PinnedUploadSource, Error>?>(initialState: nil)
        let ready = DispatchSemaphore(value: 0)
        Task.detached {
            let pin: Result<PinnedUploadSource, Error>
            do { pin = .success(try await PinnedUploadSource.pinFile(url: url, displayName: metadata.name, mime: metadata.mime)) }
            catch { pin = .failure(error) }
            result.withLock { $0 = pin }; ready.signal()
        }
        ready.wait()
        guard let pin = result.withLock({ $0 }) else { throw SsyncClientError.io }
        do { return try SelectedFile(source: pin.get(), date: metadata.date) }
        catch SsyncClientError.invalidArgument { throw SelectionLimit() }
    }

    fileprivate static func pin(_ url: URL, metadata: ProviderMetadata, unlinkDeliveredCopy: Bool) throws -> SelectedFile {
        let fd = url.withUnsafeFileSystemRepresentation { path in
            path.map { Darwin.open($0, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK) } ?? -1
        }
        guard fd >= 0 else { throw SsyncClientError.io }
        defer { Darwin.close(fd) }
        if unlinkDeliveredCopy {
            // Complete inside NSFileCoordinator's accessor and before FileVersion samples ctime.
            var pinned = stat(), named = stat()
            guard fstat(fd, &pinned) == 0, pinned.st_mode & S_IFMT == S_IFREG else { throw SsyncClientError.io }
            guard pinned.st_nlink == 1 else { throw DeliveredCleanupError() }
            let parent = url.deletingLastPathComponent().withUnsafeFileSystemRepresentation { path in
                path.map { Darwin.open($0, O_SEARCH | O_DIRECTORY | O_CLOEXEC) } ?? -1
            }
            guard parent >= 0 else { throw DeliveredCleanupError() }; defer { Darwin.close(parent) }
            let name = url.lastPathComponent
            guard fstatat(parent, name, &named, AT_SYMLINK_NOFOLLOW) == 0,
                  named.st_dev == pinned.st_dev, named.st_ino == pinned.st_ino,
                  unlinkat(parent, name, 0) == 0, fstat(fd, &pinned) == 0, pinned.st_nlink == 0 else { throw DeliveredCleanupError() }
        }
        do {
            let logicalID = try PinnedUploadSource.contentLogicalIdentity(fd: fd)
            // The public owned-descriptor API reserves from ParentAnchorCache.shared;
            // outstanding/failed/unconfirmed rows continue to consume its 64-slot budget.
            return try SelectedFile(
                source: .openOwnedDescriptor(
                    fd: fd,
                    displayName: metadata.name,
                    mime: metadata.mime,
                    logicalIdentity: logicalID
                ),
                date: metadata.date
            )
        } catch SsyncClientError.invalidArgument { throw SelectionLimit() }
    }

    static let lane = DispatchQueue(label: "io.acaz.ssync.ios.provider-discovery", qos: .userInitiated)
    static func read<T: Sendable>(_ body: @escaping @Sendable () throws -> T) async throws -> T {
        try Task.checkCancellation()
        let result: T = try await withCheckedThrowingContinuation { continuation in
            lane.async { continuation.resume(with: Result(catching: body)) }
        }
        try Task.checkCancellation(); return result
    }
}

@MainActor @Observable final class ImportSession {
    private(set) var busy = false
    private(set) var preparedCount = 0
    private(set) var totalToPrepare = 0
    private(set) var specs: [ConflictMetadata] = []
    private(set) var folderConflict: UploadConflict?
    private(set) var folderChoice: ConflictPolicy = .skip
    private var decision: CheckedContinuation<ConflictPolicy, Never>?
    private var task: Task<Void, Never>?
    private var operation = UUID()
    private var priorRows: Set<UUID> = []
    private(set) var exporting = false
    private final class Lease {
        let session: SessionLease
        init(_ session: SessionLease) { self.session = session }
        var scopes: [ScopedURL] = []
    }
    private var leases: [UUID: Lease] = [:]

    /// Keep scope/descriptor access for queued, paused and retryable failed transfers only.
    func prune(_ items: [TransferItem]) {
        let live = Set(items.filter { !$0.status.isTerminal || $0.status == .failed || $0.status == .unconfirmed }.map(\.id))
        leases = leases.filter { live.contains($0.key) }
    }
    func clear() {
        operation = UUID(); task?.cancel(); task = nil; busy = false
        preparedCount = 0; totalToPrepare = 0
        decision?.resume(returning: .cancelAll); decision = nil
        specs = []; folderConflict = nil; leases = [:]; priorRows = []; exporting = false
    }
    func cancel(_ container: AppContainer) {
        guard busy || container.transfers.isAwaitingConflictDecision else { return }
        // Also invalidate a preflight that has not returned yet; cancelling our Task alone
        // cannot stop the manager from starting the batch when that reply arrives.
        container.transfers.cancelConflictResolution()
        task?.cancel(); resolve(.cancelAll)
        if busy {
            for row in container.transfers.items where row.direction == .upload && !priorRows.contains(row.id) {
                container.transfers.cancelItem(row.id)
            }
        }
    }
    func choose(_ policy: ConflictPolicy, at index: UInt64?, in container: AppContainer) {
        if let folderConflict { folderChoice = folderConflict.conflictKind == .kindMismatch ? .skip : policy }
        else { container.transfers.applyConflictPolicy(policy, to: index, toAll: index == nil) }
    }
    func confirm(_ container: AppContainer) {
        guard !container.vault.isReadOnlySession else { cancel(container); return }
        if folderConflict != nil { resolve(folderChoice) }
        else { container.transfers.confirmConflictChoices(); resolve(.overwrite) }
    }
    private func resolve(_ choice: ConflictPolicy) {
        folderConflict = nil
        decision?.resume(returning: choice); decision = nil
    }
    private func waitForDecision() async throws -> ConflictPolicy {
        try Task.checkCancellation()
        let choice = await withCheckedContinuation { decision = $0 }
        guard choice != .cancelAll else { throw CancellationError() }; return choice
    }

    func start(urls: [URL] = [], photos: [PhotosPickerItem] = [], parent: String, in container: AppContainer) {
        guard !busy, !container.vault.isReadOnlySession, let session = container.vault.gate.lease else { return }
        let id = UUID(); operation = id; priorRows = Set(container.transfers.items.map(\.id)); busy = true
        task = Task {
            defer { if operation == id { busy = false; specs = []; priorRows = []; task = nil } }
            let lease = Lease(session)
            do {
                try session.check()
                var seen = Set<ObjectIdentifier>()
                let grants = leases.values.filter { seen.insert(ObjectIdentifier($0)).inserted }.reduce(0) { $0 + $1.scopes.count }
                guard grants + urls.count <= 64, photos.count + urls.count <= 64 else { throw ProviderDiscovery.SelectionLimit() }
                let budget = ImportDirectoryBudget(), cancelled = OSAllocatedUnfairLock(initialState: false)
                var (files, folders) = try await withTaskCancellationHandler {
                    try await discover(urls, lease: lease, depth: 1, budget: budget, cancelled: cancelled, in: container)
                } onCancel: { cancelled.withLock { $0 = true } }
                for photo in photos {
                    try Task.checkCancellation(); try budget.countEntry(depth: 1)
                    let media: SelectedFile
                    if let inPlace = try? await photo.loadTransferable(type: PickedMediaInPlace.self) {
                        media = try inPlace.selection.get()
                    } else if let delivered = try await photo.loadTransferable(type: PickedMediaDelivered.self) {
                        media = delivered.selected
                    } else {
                        throw CocoaError(.fileReadUnknown)
                    }
                    files.append(media)
                }
                try await enqueue(files, parent: parent, lease: lease, in: container)
                for folder in folders { try await importFolder(folder, parent: parent, lease: lease, in: container) }
                try Task.checkCancellation(); await container.browser.reload()
            } catch let error where error is ProviderDiscovery.SelectionLimit || error is ImportDirectoryBudget.LimitExceeded {
                if operation == id { container.vault.showError("import.splitSelection") }
            } catch is CancellationError { } catch {
                if operation == id, session.isValid {
                    if error as? SsyncClientError == .readOnly { container.vault.markReadOnlySession() }
                    container.vault.showError(VaultMessage.key(for: error))
                }
            }
        }
    }

    func start(photoAssetIDs: [String], parent: String, in container: AppContainer) {
        guard !photoAssetIDs.isEmpty, !busy, !container.vault.isReadOnlySession,
              let session = container.vault.gate.lease else { return }
        let id = UUID(); operation = id; priorRows = Set(container.transfers.items.map(\.id))
        busy = true; preparedCount = 0; totalToPrepare = photoAssetIDs.count
        task = Task {
            defer {
                if operation == id {
                    busy = false; preparedCount = 0; totalToPrepare = 0
                    specs = []; priorRows = []; task = nil
                }
            }
            let lease = Lease(session)
            do {
                try session.check()
                let plans = await Task.detached(priority: .userInitiated) {
                    PhotoKitAssetStreamer.planAssets(identifiers: photoAssetIDs)
                }.value
                totalToPrepare = plans.count
                guard !plans.isEmpty else { return }

                let batchSize = 16
                let softCeiling = 48
                let hardCeiling = PinnedUploadSource.maxDescriptorCount
                var cursor = 0
                var firstAssetError: Error?
                while cursor < plans.count {
                    try Task.checkCancellation(); try session.check()
                    var drainChecks = 0
                    while PinnedUploadSource.activeDescriptorCount >= softCeiling {
                        try Task.checkCancellation(); try session.check()
                        if container.transfers.isProcessing || container.transfers.hasPendingDurableEnqueues {
                            drainChecks = 0
                            try await Task.sleep(for: .milliseconds(150))
                        } else if drainChecks < 6 {
                            // Allow ParentAnchorCache's async close(fd) queue to release slots just retired.
                            drainChecks += 1
                            try await Task.sleep(for: .milliseconds(50))
                        } else {
                            break
                        }
                    }
                    let active = PinnedUploadSource.activeDescriptorCount
                    let hardHeadroom = hardCeiling - active
                    guard hardHeadroom > 0 else {
                        throw ProviderDiscovery.SelectionLimit()
                    }
                    let softHeadroom = softCeiling - active
                    let budget = softHeadroom > 0 ? softHeadroom : hardHeadroom
                    let take = min(batchSize, plans.count - cursor, budget)
                    let chunk = Array(plans[cursor..<(cursor + take)])

                    var batchFiles: [SelectedFile] = []
                    batchFiles.reserveCapacity(chunk.count)
                    var consumed = 0
                    for plan in chunk {
                        try Task.checkCancellation(); try session.check()
                        do {
                            let prepared = try await PhotoKitAssetStreamer.materialize(plan)
                            batchFiles.append(SelectedFile(source: prepared.source, date: prepared.dateMs))
                            consumed += 1
                            preparedCount += 1
                        } catch is CancellationError {
                            throw CancellationError()
                        } catch let error as SsyncClientError where error == .locked {
                            throw error
                        } catch let error as SsyncClientError where error == .invalidArgument {
                            // Descriptor budget filled mid-chunk: enqueue already-prepared items first,
                            // or report SelectionLimit if zero slots could be acquired.
                            if batchFiles.isEmpty {
                                throw ProviderDiscovery.SelectionLimit()
                            }
                            break
                        } catch {
                            if firstAssetError == nil { firstAssetError = error }
                            consumed += 1
                            preparedCount += 1
                        }
                    }
                    if !batchFiles.isEmpty {
                        try await enqueue(batchFiles, parent: parent, lease: lease, in: container)
                    }
                    cursor += max(1, consumed)
                }
                try Task.checkCancellation(); await container.browser.reload()
                if let firstAssetError, operation == id, session.isValid {
                    if firstAssetError as? SsyncClientError == .readOnly { container.vault.markReadOnlySession() }
                    container.vault.showError(VaultMessage.key(for: firstAssetError))
                }
            } catch let error where error is ProviderDiscovery.SelectionLimit || error is ImportDirectoryBudget.LimitExceeded {
                if operation == id { container.vault.showError("import.splitSelection") }
            } catch is CancellationError { } catch {
                if operation == id, session.isValid {
                    if error as? SsyncClientError == .readOnly { container.vault.markReadOnlySession() }
                    container.vault.showError(VaultMessage.key(for: error))
                }
            }
        }
    }

    private enum Discovery: Sendable { case file(SelectedFile), folder(ProviderMetadata, [URL]) }
    private func discover(_ urls: [URL], lease: Lease, depth: Int, budget: ImportDirectoryBudget,
                          cancelled: OSAllocatedUnfairLock<Bool>, in container: AppContainer) async throws -> ([SelectedFile], [SelectedFolder]) {
        var files: [SelectedFile] = [], folders: [SelectedFolder] = []
        for url in urls {
            try Task.checkCancellation()
            guard await !container.transfers.isProtectedPath(url) else { throw SsyncClientError.destinationInsideVault }
            let (entry, scope) = try await ProviderDiscovery.read { () -> (Discovery, ScopedURL?) in
                let scope = depth == 1 ? ScopedURL(url) : nil
                if depth == 1 { try budget.countEntry(depth: depth) }
                let entry: Discovery = try ProviderDiscovery.coordinated(url) { location in
                    let info = try ProviderMetadata(location)
                    if info.directory {
                        return .folder(info, try ImportDirectoryScanner.children(of: location, depth: depth, budget: budget) {
                            if cancelled.withLock({ $0 }) { throw CancellationError() }
                        })
                    }
                    return .file(try ProviderDiscovery.pinFile(location, metadata: info))
                }
                return (entry, scope)
            }
            if let scope { lease.scopes.append(scope) }
            switch entry {
            case .file(let file): files.append(file)
            case let .folder(info, children):
                let (files, subfolders) = try await discover(children, lease: lease, depth: depth + 1, budget: budget, cancelled: cancelled, in: container)
                folders.append(.init(name: info.name, date: info.date, files: files, folders: subfolders))
            }
        }
        try Task.checkCancellation(); return (files, folders)
    }

    private func enqueue(_ files: [SelectedFile], parent: String, lease: Lease, ancestors: [NodeSourceInfo] = [], in container: AppContainer) async throws {
        try lease.session.check(); try Task.checkCancellation()
        guard !container.vault.isReadOnlySession, !files.isEmpty else { return }
        let before = Set(container.transfers.items.map(\.id)); specs = files.map(\.metadata)
        try await container.transfers.beginUpload(parentID: parent, sources: files.map(\.source), expectedAncestors: ancestors)
        try Task.checkCancellation()
        if container.transfers.isAwaitingConflictDecision { _ = try await waitForDecision() }
        try Task.checkCancellation()
        for row in container.transfers.items where row.direction == .upload && !before.contains(row.id) {
            leases[row.id] = lease
        }
        prune(container.transfers.items); specs = []
    }

    private func importFolder(_ selected: SelectedFolder, parent: String, lease: Lease, ancestors: [NodeSourceInfo] = [], in container: AppContainer) async throws {
        try Task.checkCancellation()
        guard !container.vault.isReadOnlySession else { return }
        if !ancestors.isEmpty {
            try await lease.session.call {
                try await TransferManager.verifyFolderMergeAncestors(client: container.client, ancestors: ancestors, expectedDestinationParentID: parent)
            }
        }
        var name = selected.name
        let date = selected.date
        let candidate = UploadCandidate(relativePath: name, kind: .dir, size: 0, mtimeMs: date)
        let conflicts = try await lease.session.call { try await container.client.checkUploadConflicts(parentId: parent, candidates: [candidate]) }
        try Task.checkCancellation()
        var existing: VaultNode?, childAncestors = ancestors
        if let conflict = conflicts.first {
            let reviewed: NodeSourceInfo? = conflict.existingNode.isDirectory ? try await lease.session.call {
                try await TransferManager.sampleFolderMergeTarget(client: container.client, existing: conflict.existingNode, expectedParentID: parent)
            } : nil
            try Task.checkCancellation()
            folderConflict = conflict; folderChoice = .skip
            specs = [.init(size: 0, mtimeMs: date)]
            switch try await waitForDecision() {
            case .skip, .cancelAll: return
            case .overwrite:
                guard let reviewed else { return }
                existing = try await lease.session.call {
                    try await TransferManager.verifyFolderMergeAncestors(client: container.client, ancestors: ancestors, expectedDestinationParentID: ancestors.isEmpty ? nil : parent)
                    return try await TransferManager.verifyFolderMergeTarget(client: container.client, reviewed: reviewed, expectedParentID: parent)
                }
                childAncestors = ancestors + [reviewed]
            case .keepBoth:
                var n = 2
                repeat {
                    try Task.checkCancellation(); name = "\(selected.name) (\(n))"; n += 1
                } while !(try await lease.session.call { try await container.client.lookupExactChildren(parentId: parent, name: name) }).isEmpty
            }
        }
        try Task.checkCancellation()
        guard !container.vault.isReadOnlySession else { return }
        let folder: VaultNode
        if let existing { folder = existing } else {
            (folder, childAncestors) = try await lease.session.call {
                try Task.checkCancellation(); try lease.session.check()
                return try await TransferManager.createFencedChildFolder(client: container.client, parentID: parent, name: name, ancestors: ancestors)
            }
        }
        try Task.checkCancellation()
        try await enqueue(selected.files, parent: folder.id, lease: lease, ancestors: childAncestors, in: container)
        for child in selected.folders { try await importFolder(child, parent: folder.id, lease: lease, ancestors: childAncestors, in: container) }
    }

    /// Take directory authority in the picker callback, before the first suspension.
    func export(_ nodes: [VaultNode], to url: URL, in container: AppContainer) throws {
        guard container.vault.gate.lease != nil, !exporting else { return }
        let selection = try SelectedExportDirectory.open(url: url)
        let gen = container.vault.lockGeneration
        exporting = true
        Task {
            defer { if gen == container.vault.lockGeneration { exporting = false } }
            guard gen == container.vault.lockGeneration else { return }
            await container.transfers.exportNodes(nodes, to: selection)
        }
    }
}

struct UploadConflictSheet: View {
    let container: AppContainer
    private let choices: [ConflictPolicy] = [.skip, .overwrite, .keepBoth]
    private func label(_ policy: ConflictPolicy) -> LocalizedStringKey {
        switch policy { case .skip: "Skip"; case .overwrite: "Overwrite"; case .keepBoth: "Keep Both"; case .cancelAll: "Cancel All" }
    }
    var body: some View {
        NavigationStack {
            List {
                Menu {
                    ForEach(choices, id: \.self) { policy in Button(label(policy)) { container.imports.choose(policy, at: nil, in: container) } }
                } label: {
                    Text("Apply to All").frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
                }
                ForEach(container.imports.folderConflict.map { [$0] } ?? container.transfers.pendingConflicts) { conflict in
                    Section {
                        Text(conflict.relativePath).font(.headline)
                        if conflict.index < UInt64(container.imports.specs.count) {
                            let local = container.imports.specs[Int(conflict.index)]
                            LabeledContent("Local", value: metadata(size: local.size, date: local.mtimeMs))
                        }
                        LabeledContent("Vault", value: metadata(size: conflict.existingNode.size, date: conflict.existingNode.mtimeMs))
                        if conflict.likelyIdentical { Label("Likely Identical", systemImage: "equal.circle").foregroundStyle(.secondary) }
                        Picker("Resolution", selection: Binding(get: {
                            container.imports.folderConflict != nil ? container.imports.folderChoice : container.transfers.conflictPolicies[conflict.index] ?? .skip
                        }, set: { container.imports.choose($0, at: conflict.index, in: container) })) {
                            ForEach(conflict.conflictKind == .kindMismatch ? [.skip] : choices, id: \.self) { Text(label($0)).tag($0) }
                        }.disabled(conflict.conflictKind == .kindMismatch)
                        .accessibilityIdentifier("conflict.resolution.\(conflict.relativePath)")
                    }
                }
                Button("Continue Upload") { container.imports.confirm(container) }
                Button("Cancel All", role: .destructive) { container.imports.cancel(container) }
            }.navigationTitle("Duplicate Resolution").interactiveDismissDisabled()
        }
    }
    private func metadata(size: UInt64, date: Int64) -> String {
        date > 0 ? "\(byteLabel(size)) · \(dateLabel(date))" : byteLabel(size)
    }
}
