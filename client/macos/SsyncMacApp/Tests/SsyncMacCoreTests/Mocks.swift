import Foundation
import LocalAuthentication
import Synchronization

@testable import SsyncMacCore

/// Scripted transport: records every request and answers from a handler.
final class MockTransport: DaemonTransport, @unchecked Sendable {
    struct State {
        var requests: [DaemonRequest] = []
        var handler: (@Sendable (DaemonRequest) throws -> String)?
        var beforeReply: (@Sendable (DaemonRequest) async -> Void)?
        var eventHandler: (@Sendable (DaemonEvent) -> Void)?
        var terminationHandler: (@Sendable (String) -> Void)?
        var started = 0
        var stopped = 0
    }

    let state = Mutex(State())

    init(_ handler: (@Sendable (DaemonRequest) throws -> String)? = nil) {
        state.withLock { $0.handler = handler }
    }

    var requests: [DaemonRequest] { state.withLock { $0.requests } }
    var methods: [String] { requests.map(\.method) }
    var stopCount: Int { state.withLock { $0.stopped } }

    func setHandler(_ h: @escaping @Sendable (DaemonRequest) throws -> String) { state.withLock { $0.handler = h } }

    func start() async throws { state.withLock { $0.started += 1 } }

    func send(_ request: DaemonRequest) async throws -> Data {
        // Round-trip through the real codec so the mock sees exactly what would go on the wire.
        let line = try NDJSONCodec.encodeRequest(id: 1, request)
        _ = try JSONSerialization.jsonObject(with: line)
        let (handler, beforeReply) = state.withLock { s in
            s.requests.append(request)
            return (s.handler, s.beforeReply)
        }
        let json = try handler?(request) ?? Self.defaultResult(request)
        await beforeReply?(request)
        let reply = "{\"id\":1,\"ok\":true,\"result\":\(json)}"
        guard case .response(_, let result) = try NDJSONCodec.decodeLine(Data(reply.utf8)) else {
            throw DaemonError(code: .protocol, message: "bad mock")
        }
        return try result.get()
    }

    func setEventHandler(_ handler: @escaping @Sendable (DaemonEvent) -> Void) {
        state.withLock { $0.eventHandler = handler }
    }

    func setTerminationHandler(_ handler: @escaping @Sendable (String) -> Void) {
        state.withLock { $0.terminationHandler = handler }
    }

    func stop() { state.withLock { $0.stopped += 1 } }

    func emit(_ event: DaemonEvent) { state.withLock { $0.eventHandler }?(event) }
    func terminate(_ message: String) { state.withLock { $0.terminationHandler }?(message) }

    static let sessionKey = Data(repeating: 7, count: 32).base64EncodedString()

    static func status(_ state: String, mounted: Bool = false, head: UInt64 = 10, syncing: Bool = false) -> String {
        """
        {"vault_state":"\(state)","mounted":\(mounted),"mount_path":\(mounted ? "\"/Users/me/sSync\"" : "null"),\
        "server_url":"https://s.example","device_name":"Mac","head_seq":\(head),"pending_uploads":0,"syncing":\(syncing)}
        """
    }

    static func defaultResult(_ r: DaemonRequest) -> String {
        switch r {
        case .status: status("locked")
        case .probeServer: #"{"protocol":"1","server_version":"0.9","vault_initialized":true}"#
        case .initVault: #"{"recovery_key":"ABCD-EFGH","vault_id":"v1"}"#
        case .configureAndJoin: #"{"head_seq":5}"#
        case .unlockPassword(_, let p, let m, let mode), .unlockRecoveryKey(_, let p, let m, let mode),
            .unlockSessionKey(_, let p, let m, let mode):
            #"{"mounted":\#(m),"mount_path":"\#(p)","head_seq":12,"mount_mode":"\#(mode.rawValue)"}"#
        case .exportSessionKey: #"{"session_key_b64":"\#(sessionKey)"}"#
        case .mount(let p, let mode): #"{"mounted":true,"mount_path":"\#(p)","mount_mode":"\#(mode.rawValue)"}"#
        case .unmount: #"{"mounted":false}"#
        case .syncNow: #"{"head_seq":20,"applied_records":3,"rejected_records":0,"changed":true}"#
        case .importFolder:
            #"{"job_id":"j1","imported_files":2,"unchanged_files":1,"created_directories":1,"failed_count":0,"skipped_count":0}"#
        case .flushUploads: #"{"flushed_files":2,"head_seq":21}"#
        case .storageStats: #"{"pinned_bytes":1,"cache_bytes":2,"thumb_bytes":3,"index_bytes":4}"#
        case .storageFeatures: #"{"supported":true,"checkpoint":true,"gc_sweep":false}"#
        case .checkpointTrust: #"{"trusted":false}"#
        case .setCheckpointTrust(let allow): #"{"trusted":\#(allow)}"#
        case .publishCheckpoint: #"{"outcome":"published","seq":21}"#
        case .gcLivePreview: #"{"live_ids":7,"cursor":21}"#
        case .gcDeclare: #"{"declared_ids":7,"pages":1,"digest":"ab","candidate_count":2,"sweepable":false,"reason":"legacy_v1"}"#
        case .gcDeclareDiscard: #"{"discarded":true}"#
        case .gcDeclarePending: #"{"pending":null}"#
        case .gcDeclareRetry: #"{"declared_ids":7,"pages":1,"digest":"ab","candidate_count":2,"sweepable":false,"reason":"legacy_v1"}"#
        case .gcDeclareForget: #"{"forgotten":true}"#
        case .gcCapabilities: #"{"version":1,"fresh_declare":true,"exact_discard":true,"cancellable_declare":true}"#
        case .gcInspectMismatch: #"{"record":null}"#
        case .gcRecoverMismatch: #"{"recovered":false}"#
        case .managedSweepPending: #"{"items":[]}"#
        case .managedSweepPreview:
            #"{"supported":true,"manifest":"m1","sealed_at":1700000000,"total_bytes":300,"entries":[{"id":"b1","generation":1,"state":"eligible","length":100},{"id":"b2","generation":2,"state":"eligible","length":200}]}"#
        case .managedSweepConfirm(let m):
            #"{"outcome":"done","receipt":{"manifest":"\#(m)","request":"r1","reclaimed_at":1700000100,"reclaimed_bytes":250,"entries":[{"id":"b1","target":"t1","length":100,"generation":1}]}}"#
        case .managedSweepCancel(let m): #"{"cancelled":true,"manifest":"\#(m)","request_id":"r1"}"#
        case .transferEnqueue: #"{"id":1,"kind":"upload","state":"queued","parent_id":"p","name":"n","size":1,"bytes_done":0}"#
        case .transferList: #"{"jobs":[]}"#
        case .transferRunQueue: #"{"done":0,"jobs":[]}"#
        case .transferCancel, .transferResume, .transferRemove, .setActiveFolder, .setTransferPolicy, .setNetworkClass: #"{"ok":true}"#
        case .activeFolder: #"{"folder_id":null}"#
        case .transferPolicyBlock: #"{"block":null}"#
        case .clearCache: #"{"freed_bytes":2}"#
        case .lock: #"{"locked":true}"#
        case .reset: #"{"reset":true}"#
        case .shutdown: #"{"ok":true}"#
        case .listChildren(let parent, _, _, let offset, let limit):
            nodePage(parent: parent, offset: offset, limit: limit, total: 3)
        case .getNode(let id): node(id, kind: "dir")
        case .ancestors: #"{"items":[]}"#
        case .search: #"{"items":[\#(node("s1", name: "match.txt"))]}"#
        case .thumbnail: #"{"data_b64":"\#(Data([0xFF, 0xD8, 0xFF]).base64EncodedString())"}"#
        case .readFilePreview:
            #"{"data_b64":"\#(Data("hello".utf8).base64EncodedString())","size":5,"mime":"text/plain","truncated":false}"#
        case .exportFile: #"{"ok":true}"#
        case .setPinned(let id, let pinned): node(id, pin: pinned ? "pinned" : "none")
        case .listPins: #"{"items":[],"total":0}"#
        case .pinDownloadStep:
            #"{"downloaded_bytes":0,"remaining_bytes":0,"remaining_files":0,"failed_files":0,"done":true}"#
        case .setSpaceReserve(let b): #"{"reserve_bytes":\#(b)}"#
        case .evictCache(let b): #"{"freed_bytes":\#(b)}"#
        case .updateConnection(let u, _, let d): #"{"server_url":"\#(u)","device_name":"\#(d)"}"#
        case .checkUploadConflicts(let paths, let parent, _, _):
            conflictCheck(paths: paths, parent: parent)
        case .uploadFile(let path, let parent, _, let rel, let policy, _, let job):
            uploadResult(path: path, parent: parent, relative: rel, policy: policy, job: job)
        case .cancelUpload: #"{"cancelled":true}"#
        case .createFolder(let parent, let name): node("new-" + name, parent: parent, name: name, kind: "dir")
        case .renameNode(let id, let name): node(id, name: name)
        case .deleteNodes(let ids): #"{"deleted_count":\#(ids.count),"head_seq":30}"#
        case .moveNodes(let ids, _): #"{"moved_count":\#(ids.count),"head_seq":31}"#
        case .changePassword: #"{"ok":true}"#
        case .rotateRecoveryKey: #"{"recovery_key":"ROTATED-RK-0001","vault_id":"0123456789abcdef0123456789abcdef","unconfirmed":false}"#
        case .readFileRange(_, let offset, let length):
            #"{"data_b64":"\#(Data(repeating: 0x61, count: Int(length)).base64EncodedString())","offset":\#(offset),"size":\#(offset + UInt64(length)),"mime":"text/plain","eof":true}"#
        case .exportNodes(let ids, _, let job):
            #"{"job_id":"\#(job ?? "j")","exported_files":\#(ids.count),"created_dirs":0,"bytes_written":\#(ids.count * 10)}"#
        case .cancelExport: #"{"cancelled":true}"#
        case .serverStats:
            #"{"protocol":1,"server_version":"0.9.1","vault_initialized":true,"blob_count":12,"blob_bytes":4096,"log_head":30,"log_bytes":2048,"disk_free_bytes":750,"disk_total_bytes":1000,"disk_warning":false,"last_scrub_ms":1700000000000,"scrub_corrupt_count":0}"#
        case .setTransferLimits(let up, let down): #"{"max_upload_bps":\#(up),"max_download_bps":\#(down)}"#
        case .versionHistoryLimit: #"{"max_versions":5}"#
        case .setVersionHistoryLimit(let max): #"{"max_versions":\#(max)}"#
        case .trashNodes(let ids): #"{"trashed_count":\#(ids.count),"head_seq":32}"#
        case .listTrash: #"{"items":[],"total":0}"#
        case .restoreTrashNodes(let ids):
            #"{"items":[\#(ids.map { node($0) }.joined(separator: ","))],"head_seq":33}"#
        case .purgeTrashNodes(let ids): #"{"purged_count":\#(ids.count),"head_seq":34}"#
        case .emptyTrash: #"{"emptied_count":0,"head_seq":35}"#
        case .listNodeVersions(let id):
            #"{"items":[{"node_id":"\#(id)","version_seq":10,"source_seq":10,"source_op":0,"name":"\#(id).txt","parent_id":"\#(VaultNode.rootID)","parent_path":"/","kind":"file","size":10,"mtime_ms":1700000000000,"created_at_ms":1700000000000,"device_name":"Mac","content_hash_hex":"abcd1234abcd1234","has_thumb":false,"is_current_head":true,"lifecycle":"live"}],"max_versions":5}"#
        case .listDeletedNodes: #"{"items":[],"total":0}"#
        case .restoreNodeVersion(let id, _): node(id)
        case .readNodeVersionPreview:
            #"{"data_b64":"\#(Data("v1".utf8).base64EncodedString())","size":2,"mime":"text/plain","truncated":false}"#
        case .createDevicePairing:
            #"{"uri":"ssync://pair?u=https%3A%2F%2Fs.example&c=AB12","pairing_id":"p1","pairing_code":"AB12","expires_at_ms":1700000060000,"role":"rw","width":2,"modules":[true,false,false,true]}"#
        case .joinWithPairingUri:
            #"{"server_url":"https://s.example","device_id":"d1","device_name":"Mac","role":"rw","created_at_ms":1700000000000}"#
        case .listDevices:
            #"{"devices":[{"device_id":"d1","name":"Mac","role":"rw","created_at_ms":1700000000000,"last_sync_at_ms":1700000001000,"is_current":true,"revocable":false},{"device_id":"d2","name":"Phone","role":"ro","created_at_ms":null,"last_sync_at_ms":null,"is_current":false,"revocable":true}]}"#
        case .revokeDevice: #"{"ok":true}"#
        case .listSyncFolders:
            #"{"folders":[{"id":"f1","local_path":"/Users/me/Docs","remote_path":"/Docs","two_way":true,"interval_secs":900,"enabled":true,"last_sync_at_ms":1700000002000,"last_status":"ok","last_error":null}]}"#
        case .upsertSyncFolder(let id, _, _, _, _, _): #"{"ok":true,"id":"\#(id)"}"#
        case .removeSyncFolder, .setSyncFolderEnabled: #"{"ok":true}"#
        case .runSyncFolder:
            #"{"uploaded_added":1,"uploaded_edited":2,"downloaded_added":3,"downloaded_edited":4,"local_deleted":0,"remote_trashed":1,"conflicts_preserved":0,"unchanged":9}"#
        case .exportNodeVersion: #"{"ok":true}"#
        }
    }

    /// Every local path is one file named after its last component; no conflicts.
    static func conflictCheck(paths: [String], parent: String?, conflicts: [String] = []) -> String {
        let items = paths.map { p in
            let name = (p as NSString).lastPathComponent
            return #"{"local_path":"\#(p)","relative_path":"\#(name)","size":100,"mtime_ms":1700000000000,"kind":"file"}"#
        }
        let parentJSON = parent.map { "\"\($0)\"" } ?? "null"
        return #"{"parent_id":\#(parentJSON),"total_files":\#(paths.count),"total_bytes":\#(paths.count * 100),"items":[\#(items.joined(separator: ","))],"conflicts":[\#(conflicts.joined(separator: ","))]}"#
    }

    static func conflict(_ path: String, kind: String = "same_name", identical: Bool = false) -> String {
        let name = (path as NSString).lastPathComponent
        return #"{"local_path":"\#(path)","relative_path":"\#(name)","local_size":100,"local_mtime_ms":1700000000000,"local_kind":"file","conflict_kind":"\#(kind)","likely_identical":\#(identical),"existing":\#(node("ex-" + name, name: name))}"#
    }

    static func uploadResult(path: String, parent: String?, relative: String?, policy: ConflictPolicy, job: String) -> String {
        let status: String =
            switch policy {
            case .overwrite: "overwritten"
            case .skip: "skipped"
            case .keepBoth: "uploaded"
            }
        let name = relative.map { ($0 as NSString).lastPathComponent } ?? (path as NSString).lastPathComponent
        return #"{"job_id":"\#(job)","status":"\#(status)","node":\#(node("up-" + name, parent: parent ?? VaultNode.rootID, name: name)),"head_seq":22}"#
    }

    static func node(
        _ id: String, parent: String = VaultNode.rootID, name: String? = nil, kind: String = "file", size: UInt64 = 10,
        mime: String = "text/plain", thumb: Bool = false, pin: String = "none", local: String = "none"
    ) -> String {
        let n = name ?? "\(id).txt"
        let m = kind == "dir" ? "" : mime
        return #"{"id":"\#(id)","parent_id":"\#(parent)","name":"\#(n)","display_name":"\#(n)","kind":"\#(kind)","size":\#(size),"mtime_ms":1700000000000,"mime":"\#(m)","width":0,"height":0,"duration_ms":0,"taken_at_ms":0,"has_thumb":\#(thumb),"pin":"\#(pin)","local":"\#(local)"}"#
    }

    static func nodePage(parent: String, offset: UInt32, limit: UInt32, total: Int) -> String {
        let end = min(total, Int(offset) + Int(limit))
        let items = (Int(offset)..<max(Int(offset), end)).map { node("\(parent.prefix(4))-\($0)", parent: parent) }
        return #"{"items":[\#(items.joined(separator: ","))],"total":\#(total)}"#
    }
}

/// In-memory session store with switchable failures.
final class MockSessionStore: SessionKeyStore, @unchecked Sendable {
    struct State {
        var key: String?
        var lockedMark = false
        var biometry: BiometryStatus = .touchID
        var deleteFails = false
        var markFails = false
        var loadError: SessionKeyStoreError?
        var loads = 0
    }

    let state = Mutex(State())

    var biometryStatus: BiometryStatus { state.withLock { $0.biometry } }
    var savedKey: String? { state.withLock { $0.key } }
    var lockedMark: Bool { state.withLock { $0.lockedMark } }

    func hasUsableSession() -> Bool { state.withLock { !$0.lockedMark && $0.key != nil } }

    func save(sessionKeyB64: String) throws {
        guard SessionKeyValidation.isValid(sessionKeyB64) else { throw SessionKeyStoreError.invalidKey }
        state.withLock {
            $0.key = sessionKeyB64
            $0.lockedMark = false
        }
    }

    func load(reason: String) async throws -> String? {
        try state.withLock { s in
            s.loads += 1
            if let e = s.loadError { throw e }
            return s.lockedMark ? nil : s.key
        }
    }

    func eraseAndMarkLocked() -> SessionEraseOutcome {
        state.withLock { s in
            if !s.deleteFails { s.key = nil }
            if !s.markFails { s.lockedMark = true }
            return SessionEraseOutcome(keyErased: !s.deleteFails, lockedMarkStored: !s.markFails)
        }
    }
}

final class MockKeychain: KeychainBackend, @unchecked Sendable {
    struct State {
        var data: Data?
        /// True when the stored item behaves like the login Keychain fallback: no access
        /// control, so a read hands over bytes without any system prompt.
        var legacyItem = false
        var requireBiometry: Bool?
        var deleteFails = false
        var storeError: SessionKeyStoreError?
        var readError: SessionKeyStoreError?
        var deletes = 0
    }
    let state = Mutex(State())

    func store(_ data: Data, requireBiometry: Bool) throws(SessionKeyStoreError) {
        let err: SessionKeyStoreError? = state.withLock { s in
            if let e = s.storeError { return e }
            s.data = data
            s.requireBiometry = requireBiometry
            return nil
        }
        if let err { throw err }
    }

    func read(context: LAContext?, reason: String) throws(SessionKeyStoreError) -> KeychainItem? {
        let (data, legacy, err) = state.withLock { ($0.data, $0.legacyItem, $0.readError) }
        if let err { throw err }
        return data.map { KeychainItem(data: $0, userProtected: !legacy) }
    }

    func exists() -> Bool { state.withLock { $0.data != nil } }

    func delete() -> Bool {
        state.withLock { s in
            s.deletes += 1
            if s.deleteFails { return false }
            s.data = nil
            return true
        }
    }
}

final class MockMarks: MarkStore, @unchecked Sendable {
    let state = Mutex<(values: [String: Bool], fails: Bool)>(([:], false))
    func bool(forKey key: String) -> Bool { state.withLock { $0.values[key] ?? false } }
    func set(_ value: Bool, forKey key: String) -> Bool {
        state.withLock { s in
            if s.fails { return false }
            s.values[key] = value
            return true
        }
    }
}

final class MockProbe: BiometryProbe, @unchecked Sendable {
    struct State {
        var confirms = 0
        var failConfirmWith: SessionKeyStoreError?
    }
    let status: BiometryStatus
    let state = Mutex(State())

    init(status: BiometryStatus = .touchID) { self.status = status }

    func currentStatus() -> BiometryStatus { status }

    func confirmUser(reason: String) async throws(SessionKeyStoreError) {
        let fail: SessionKeyStoreError? = state.withLock { s in
            s.confirms += 1
            return s.failConfirmWith
        }
        if let fail { throw fail }
    }
}

@MainActor
final class MockWorkspace: WorkspaceActions {
    var opened: [String] = []
    var revealed: [String] = []
    func openInFinder(_ path: String) { opened.append(path) }
    func reveal(_ path: String) { revealed.append(path) }
}

func freshDefaults() -> UserDefaults {
    let name = "ssync.tests.\(UUID().uuidString)"
    let d = UserDefaults(suiteName: name)!
    d.removePersistentDomain(forName: name)
    return d
}
