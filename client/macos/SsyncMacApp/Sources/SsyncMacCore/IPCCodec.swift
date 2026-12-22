import Foundation

/// How a password change is authorised: the current password or the recovery key, never both or neither.
public enum PasswordChangeAuth: Sendable, Hashable {
    case currentPassword(String)
    case recoveryKey(String)
}

/// A daemon method together with its parameters.
///
/// `description` never contains secrets (passwords, tokens, recovery keys, session keys).
public enum DaemonRequest: Sendable, Hashable, CustomStringConvertible {
    case status
    case probeServer(url: String, token: String)
    case initVault(url: String, token: String, deviceName: String, password: String)
    /// `trustCheckpoint` opts the first sync into a signed server checkpoint (fast bootstrap); default off.
    case configureAndJoin(url: String, token: String, deviceName: String, password: String, trustCheckpoint: Bool = false)
    case unlockPassword(password: String, mountPath: String, autoMount: Bool, mountMode: MountMode = .folder)
    case unlockRecoveryKey(recoveryKey: String, mountPath: String, autoMount: Bool, mountMode: MountMode = .folder)
    case unlockSessionKey(sessionKeyB64: String, mountPath: String, autoMount: Bool, mountMode: MountMode = .folder)
    case exportSessionKey
    case mount(mountPath: String, mountMode: MountMode = .folder)
    case unmount
    case syncNow
    case importFolder(localPath: String, remoteDir: String, thumbnails: Bool, jobs: UInt32)
    case flushUploads
    case storageStats
    case clearCache
    case lock
    case reset
    case shutdown
    // Wave 24: browsing, preview, pins, storage policy, connection.
    case listChildren(parentID: String, sort: SortKey, descending: Bool, offset: UInt32, limit: UInt32)
    case getNode(id: String)
    case ancestors(id: String)
    case search(query: String, offset: UInt32, limit: UInt32)
    case thumbnail(id: String)
    case readFilePreview(id: String, maxBytes: UInt32)
    case exportFile(id: String, destPath: String)
    case setPinned(id: String, pinned: Bool)
    case listPins(offset: UInt32, limit: UInt32)
    case pinDownloadStep(maxBytes: UInt64)
    case setSpaceReserve(bytes: UInt64)
    case evictCache(bytesToFree: UInt64)
    case updateConnection(url: String, token: String, deviceName: String)

    case createDevicePairing(nameHint: String?, role: String, ttlSeconds: UInt32)
    case joinWithPairingUri(pairingUri: String, deviceName: String)
    case listDevices
    case revokeDevice(deviceID: String)
    case listSyncFolders
    case upsertSyncFolder(
        id: String, localPath: String, remotePath: String, twoWay: Bool, intervalSecs: UInt64, enabled: Bool)
    case removeSyncFolder(id: String)
    case setSyncFolderEnabled(id: String, enabled: Bool)
    case runSyncFolder(id: String)
    // File Explorer: pre-upload conflict check, per-file uploads, folder and node mutations.
    case checkUploadConflicts(localPaths: [String], parentID: String?, remoteDir: String?, sync: Bool = false)
    case uploadFile(
        localPath: String, parentID: String?, remoteDir: String?, relativePath: String?,
        conflictPolicy: ConflictPolicy, thumbnails: Bool, jobID: String)
    case cancelUpload(jobID: String?)
    case createFolder(parentID: String, name: String)
    case renameNode(id: String, newName: String)
    case deleteNodes(ids: [String])
    case moveNodes(ids: [String], targetParentID: String)
    // Security: re-wraps the vault key under a new password or rotates the recovery key.
    case changePassword(auth: PasswordChangeAuth, newPassword: String)
    case rotateRecoveryKey(auth: PasswordChangeAuth)
    // V2: in-memory ranged reads, multi-node export, server stats, bandwidth limits.
    case readFileRange(id: String, offset: UInt64, length: UInt32)
    case exportNodes(ids: [String], destDir: String, jobID: String?)
    case cancelExport(jobID: String?)
    case serverStats
    case setTransferLimits(maxUploadBps: UInt64, maxDownloadBps: UInt64)
    // Server maintenance: checkpoint publication and plan-only GC declaration.
    case storageFeatures
    case checkpointTrust
    case setCheckpointTrust(allow: Bool)
    case publishCheckpoint
    case gcLivePreview
    /// A fresh declaration only, on the versioned wire name `gc_declare_fresh` (GC action contract v1). An
    /// older helper does not know the name and refuses it; the legacy resume-capable `gc_declare` is never sent.
    case gcDeclare
    // Phase 2: discard exactly the displayed pending declaration (never "whichever is current"), managed §11 sweep.
    /// Wire name `gc_declare_discard_exact` (GC action contract v1). Never the legacy `gc_declare_discard`, which
    /// an older helper would answer by clearing whichever declaration is current, ignoring the snapshot.
    case gcDeclareDiscard(GcPendingSnapshot)
    case managedSweepPending
    case managedSweepPreview
    case managedSweepConfirm(manifest: String)
    case managedSweepCancel(manifest: String)
    // Durable upload queue, focus and transfer policy (Core 7007 preview).
    case transferEnqueue(localPath: String, parentID: String, name: String, mime: String?, conflictPolicy: ConflictPolicy)
    case transferList(offset: UInt32, limit: UInt32)
    case transferRunQueue(maxJobs: UInt32)
    case transferCancel(jobID: UInt64)
    case transferResume(jobID: UInt64)
    case transferRemove(jobID: UInt64)
    case setActiveFolder(folderID: String?)
    case activeFolder
    case setTransferPolicy(paused: Bool, wifiLanOnly: Bool, windows: [TransferWindow])
    case setNetworkClass(NetworkClass)
    case transferPolicyBlock
    // Trash & Version History (soft-delete, version history cap, and purged node recovery).
    case versionHistoryLimit
    case setVersionHistoryLimit(maxVersions: UInt32)
    case trashNodes(ids: [String])
    case listTrash(offset: UInt32, limit: UInt32)
    case restoreTrashNodes(ids: [String])
    case purgeTrashNodes(ids: [String])
    case emptyTrash
    case listNodeVersions(id: String)
    case listDeletedNodes(parentID: String?, query: String?, offset: UInt32, limit: UInt32)
    case restoreNodeVersion(id: String, versionSeq: UInt64)
    case readNodeVersionPreview(id: String, versionSeq: UInt64, maxBytes: UInt32)
    case exportNodeVersion(id: String, versionSeq: UInt64, destPath: String)
    // Core's scoped GC pending snapshot (docs/GC_PENDING_SNAPSHOT.md): display, exact retry, local forget.
    case gcDeclarePending
    case gcDeclareRetry(GcPendingSnapshot)
    case gcDeclareForget(GcPendingSnapshot)
    /// The helper's GC action contract (`gc_capabilities`); an older helper refuses it.
    case gcCapabilities
    case gcInspectMismatch
    case gcRecoverMismatch(GcMismatchedRecord)

    public static let allMethods: [String] = [
        "status", "probe_server", "init_vault", "configure_and_join", "unlock_password", "unlock_recovery_key",
        "unlock_session_key", "export_session_key", "mount", "unmount", "sync_now", "import_folder",
        "flush_uploads", "storage_stats", "clear_cache", "lock", "reset", "shutdown",
        "list_children", "get_node", "ancestors", "search", "thumbnail", "read_file_preview", "export_file",
        "set_pinned", "list_pins", "pin_download_step", "set_space_reserve", "evict_cache", "update_connection",
        "check_upload_conflicts", "upload_file", "cancel_upload", "create_folder", "rename_node", "delete_nodes",
        "move_nodes", "change_password", "rotate_recovery_key",
        "read_file_range", "export_nodes", "cancel_export", "server_stats", "set_transfer_limits",
        "storage_features", "checkpoint_trust", "set_checkpoint_trust", "publish_checkpoint",
        "gc_live_preview", "gc_declare_fresh",
        "gc_declare_discard_exact", "managed_sweep_pending", "managed_sweep_preview", "managed_sweep_confirm",
        "managed_sweep_cancel",
        "transfer_enqueue", "transfer_list", "transfer_run_queue", "transfer_cancel", "transfer_resume",
        "transfer_remove", "set_active_folder", "active_folder", "set_transfer_policy", "set_network_class",
        "transfer_policy_block",
        "version_history_limit", "set_version_history_limit", "trash_nodes", "list_trash", "restore_trash_nodes",
        "purge_trash_nodes", "empty_trash", "list_node_versions", "list_deleted_nodes", "restore_node_version",
        "read_node_version_preview", "export_node_version",
        "gc_declare_pending", "gc_declare_retry", "gc_declare_forget",
        "gc_capabilities", "gc_declare_inspect_mismatch_v1", "gc_declare_recover_mismatch_v1",
    ]

    public var method: String {
        switch self {
        case .status: "status"
        case .probeServer: "probe_server"
        case .initVault: "init_vault"
        case .configureAndJoin: "configure_and_join"
        case .unlockPassword: "unlock_password"
        case .unlockRecoveryKey: "unlock_recovery_key"
        case .unlockSessionKey: "unlock_session_key"
        case .exportSessionKey: "export_session_key"
        case .mount: "mount"
        case .unmount: "unmount"
        case .syncNow: "sync_now"
        case .importFolder: "import_folder"
        case .flushUploads: "flush_uploads"
        case .storageStats: "storage_stats"
        case .clearCache: "clear_cache"
        case .lock: "lock"
        case .reset: "reset"
        case .shutdown: "shutdown"
        case .listChildren: "list_children"
        case .getNode: "get_node"
        case .ancestors: "ancestors"
        case .search: "search"
        case .thumbnail: "thumbnail"
        case .readFilePreview: "read_file_preview"
        case .exportFile: "export_file"
        case .setPinned: "set_pinned"
        case .listPins: "list_pins"
        case .pinDownloadStep: "pin_download_step"
        case .setSpaceReserve: "set_space_reserve"
        case .evictCache: "evict_cache"
        case .updateConnection: "update_connection"
        case .createDevicePairing: "create_device_pairing"
        case .joinWithPairingUri: "join_with_pairing_uri"
        case .listDevices: "list_devices"
        case .revokeDevice: "revoke_device"
        case .listSyncFolders: "list_sync_folders"
        case .upsertSyncFolder: "upsert_sync_folder"
        case .removeSyncFolder: "remove_sync_folder"
        case .setSyncFolderEnabled: "set_sync_folder_enabled"
        case .runSyncFolder: "run_sync_folder"
        case .checkUploadConflicts: "check_upload_conflicts"
        case .uploadFile: "upload_file"
        case .cancelUpload: "cancel_upload"
        case .createFolder: "create_folder"
        case .renameNode: "rename_node"
        case .deleteNodes: "delete_nodes"
        case .moveNodes: "move_nodes"
        case .changePassword: "change_password"
        case .rotateRecoveryKey: "rotate_recovery_key"
        case .readFileRange: "read_file_range"
        case .exportNodes: "export_nodes"
        case .cancelExport: "cancel_export"
        case .serverStats: "server_stats"
        case .setTransferLimits: "set_transfer_limits"
        case .storageFeatures: "storage_features"
        case .checkpointTrust: "checkpoint_trust"
        case .setCheckpointTrust: "set_checkpoint_trust"
        case .publishCheckpoint: "publish_checkpoint"
        case .gcLivePreview: "gc_live_preview"
        case .gcDeclare: "gc_declare_fresh"
        case .gcDeclareDiscard: "gc_declare_discard_exact"
        case .managedSweepPending: "managed_sweep_pending"
        case .managedSweepPreview: "managed_sweep_preview"
        case .managedSweepConfirm: "managed_sweep_confirm"
        case .managedSweepCancel: "managed_sweep_cancel"
        case .transferEnqueue: "transfer_enqueue"
        case .transferList: "transfer_list"
        case .transferRunQueue: "transfer_run_queue"
        case .transferCancel: "transfer_cancel"
        case .transferResume: "transfer_resume"
        case .transferRemove: "transfer_remove"
        case .setActiveFolder: "set_active_folder"
        case .activeFolder: "active_folder"
        case .setTransferPolicy: "set_transfer_policy"
        case .setNetworkClass: "set_network_class"
        case .transferPolicyBlock: "transfer_policy_block"
        case .versionHistoryLimit: "version_history_limit"
        case .setVersionHistoryLimit: "set_version_history_limit"
        case .trashNodes: "trash_nodes"
        case .listTrash: "list_trash"
        case .restoreTrashNodes: "restore_trash_nodes"
        case .purgeTrashNodes: "purge_trash_nodes"
        case .emptyTrash: "empty_trash"
        case .listNodeVersions: "list_node_versions"
        case .listDeletedNodes: "list_deleted_nodes"
        case .restoreNodeVersion: "restore_node_version"
        case .readNodeVersionPreview: "read_node_version_preview"
        case .exportNodeVersion: "export_node_version"
        case .gcDeclarePending: "gc_declare_pending"
        case .gcDeclareRetry: "gc_declare_retry"
        case .gcDeclareForget: "gc_declare_forget"
        case .gcCapabilities: "gc_capabilities"
        case .gcInspectMismatch: "gc_declare_inspect_mismatch_v1"
        case .gcRecoverMismatch: "gc_declare_recover_mismatch_v1"
        }
    }

    /// Never contains secrets, file names, search terms or paths.
    public var description: String { "DaemonRequest(\(method))" }

    /// The `params` object as JSON-compatible values.
    var params: [String: JSONValue] {
        switch self {
        case .status, .exportSessionKey, .unmount, .syncNow, .flushUploads, .storageStats, .clearCache, .lock,
            .reset, .shutdown, .serverStats, .storageFeatures, .checkpointTrust, .publishCheckpoint,
            .gcLivePreview, .gcDeclare, .managedSweepPending, .managedSweepPreview,
            .activeFolder, .transferPolicyBlock, .versionHistoryLimit, .emptyTrash,
            .gcDeclarePending, .gcCapabilities, .gcInspectMismatch, .listDevices, .listSyncFolders:
            return [:]
        case .gcRecoverMismatch(let r):
            return [
                "scope": .string(r.scope), "generation": .string(r.generation), "manifest": .string(r.manifest),
                "request_id": .string(r.requestID), "head": .uint(r.head), "fingerprint": .string(r.fingerprint),
                "recorded_vault_etag": .string(r.recordedVaultEtag), "current_vault_etag": .string(r.currentVaultEtag),
                "confirmation": .string(r.confirmation),
            ]
        case .gcDeclareRetry(let s), .gcDeclareForget(let s), .gcDeclareDiscard(let s):
            // The whole snapshot, verbatim: the helper and Core compare every field.
            return [
                "scope": .string(s.scope), "generation": .string(s.generation), "manifest": .string(s.manifest),
                "request_id": .string(s.requestID), "head": .uint(s.head),
            ]
        case .managedSweepConfirm(let manifest), .managedSweepCancel(let manifest):
            return ["manifest": .string(manifest)]
        case .probeServer(let url, let token):
            return ["url": .string(url), "token": .string(token)]
        case .initVault(let url, let token, let deviceName, let password):
            return [
                "url": .string(url), "token": .string(token), "device_name": .string(deviceName),
                "password": .string(password),
            ]
        case .configureAndJoin(let url, let token, let deviceName, let password, let trustCheckpoint):
            return [
                "url": .string(url), "token": .string(token), "device_name": .string(deviceName),
                "password": .string(password), "trust_checkpoint": .bool(trustCheckpoint),
            ]
        case .unlockPassword(let password, let mountPath, let autoMount, let mountMode):
            return [
                "password": .string(password), "mount_path": .string(mountPath), "auto_mount": .bool(autoMount),
                "mount_mode": .string(mountMode.rawValue),
            ]
        case .unlockRecoveryKey(let key, let mountPath, let autoMount, let mountMode):
            return [
                "recovery_key": .string(key), "mount_path": .string(mountPath), "auto_mount": .bool(autoMount),
                "mount_mode": .string(mountMode.rawValue),
            ]
        case .unlockSessionKey(let key, let mountPath, let autoMount, let mountMode):
            return [
                "session_key_b64": .string(key), "mount_path": .string(mountPath), "auto_mount": .bool(autoMount),
                "mount_mode": .string(mountMode.rawValue),
            ]
        case .mount(let mountPath, let mountMode):
            return ["mount_path": .string(mountPath), "mount_mode": .string(mountMode.rawValue)]
        case .importFolder(let localPath, let remoteDir, let thumbnails, let jobs):
            return [
                "local_path": .string(localPath), "remote_dir": .string(remoteDir), "thumbnails": .bool(thumbnails),
                "jobs": .uint(UInt64(jobs)),
            ]
        case .listChildren(let parentID, let sort, let descending, let offset, let limit):
            return [
                "parent_id": .string(parentID), "sort": .string(sort.rawValue), "descending": .bool(descending),
                "offset": .uint(UInt64(offset)), "limit": .uint(UInt64(limit)),
            ]
        case .getNode(let id), .ancestors(let id), .thumbnail(let id):
            return ["id": .string(id)]
        case .search(let query, let offset, let limit):
            return ["query": .string(query), "offset": .uint(UInt64(offset)), "limit": .uint(UInt64(limit))]
        case .readFilePreview(let id, let maxBytes):
            return ["id": .string(id), "max_bytes": .uint(UInt64(maxBytes))]
        case .exportFile(let id, let destPath):
            return ["id": .string(id), "dest_path": .string(destPath)]
        case .setPinned(let id, let pinned):
            return ["id": .string(id), "pinned": .bool(pinned)]
        case .listPins(let offset, let limit):
            return ["offset": .uint(UInt64(offset)), "limit": .uint(UInt64(limit))]
        case .pinDownloadStep(let maxBytes):
            return ["max_bytes": .uint(maxBytes)]
        case .setSpaceReserve(let bytes):
            return ["bytes": .uint(bytes)]
        case .evictCache(let bytes):
            return ["bytes_to_free": .uint(bytes)]
        case .updateConnection(let url, let token, let deviceName):
            return ["url": .string(url), "token": .string(token), "device_name": .string(deviceName)]
        case .createDevicePairing(let nameHint, let role, let ttlSeconds):
            var p: [String: JSONValue] = ["role": .string(role), "ttl_seconds": .uint(UInt64(ttlSeconds))]
            if let nameHint, !nameHint.isEmpty { p["name_hint"] = .string(nameHint) }
            return p
        case .joinWithPairingUri(let pairingUri, let deviceName):
            return ["pairing_uri": .string(pairingUri), "device_name": .string(deviceName)]
        case .revokeDevice(let deviceID):
            return ["device_id": .string(deviceID)]
        case .upsertSyncFolder(let id, let localPath, let remotePath, let twoWay, let intervalSecs, let enabled):
            return [
                "id": .string(id), "local_path": .string(localPath), "remote_path": .string(remotePath),
                "two_way": .bool(twoWay), "interval_secs": .uint(intervalSecs), "enabled": .bool(enabled),
            ]
        case .removeSyncFolder(let id), .runSyncFolder(let id):
            return ["id": .string(id)]
        case .setSyncFolderEnabled(let id, let enabled):
            return ["id": .string(id), "enabled": .bool(enabled)]
        case .checkUploadConflicts(let localPaths, let parentID, let remoteDir, let sync):
            var p: [String: JSONValue] = ["local_paths": .array(localPaths.map(JSONValue.string)), "sync": .bool(sync)]
            if let parentID { p["parent_id"] = .string(parentID) }
            if let remoteDir { p["remote_dir"] = .string(remoteDir) }
            return p
        case .uploadFile(
            let localPath, let parentID, let remoteDir, let relativePath, let policy, let thumbnails, let jobID):
            var p: [String: JSONValue] = [
                "local_path": .string(localPath), "conflict_policy": .string(policy.rawValue),
                "thumbnails": .bool(thumbnails), "job_id": .string(jobID),
            ]
            if let parentID { p["parent_id"] = .string(parentID) }
            if let remoteDir { p["remote_dir"] = .string(remoteDir) }
            if let relativePath { p["relative_path"] = .string(relativePath) }
            return p
        case .transferEnqueue(let path, let parent, let name, let mime, let policy):
            var p: [String: JSONValue] = [
                "local_path": .string(path), "parent_id": .string(parent), "name": .string(name),
                "conflict_policy": .string(policy.rawValue),
            ]
            if let mime { p["mime"] = .string(mime) }
            return p
        case .transferList(let offset, let limit):
            return ["offset": .uint(UInt64(offset)), "limit": .uint(UInt64(limit))]
        case .transferRunQueue(let max):
            return ["max_jobs": .uint(UInt64(max))]
        case .transferCancel(let id), .transferResume(let id), .transferRemove(let id):
            return ["job_id": .uint(id)]
        case .setActiveFolder(let id):
            return id.map { ["folder_id": .string($0)] } ?? [:]
        case .setTransferPolicy(let paused, let wifi, let windows):
            return [
                "paused": .bool(paused), "wifi_lan_only": .bool(wifi),
                "windows": .array(windows.map { .object(["start_minute": .uint(UInt64($0.startMinute)), "end_minute": .uint(UInt64($0.endMinute))]) }),
            ]
        case .setNetworkClass(let n):
            return ["network": .string(n.rawValue)]
        case .cancelUpload(let jobID):
            return jobID.map { ["job_id": .string($0)] } ?? [:]
        case .createFolder(let parentID, let name):
            return ["parent_id": .string(parentID), "name": .string(name)]
        case .renameNode(let id, let newName):
            return ["id": .string(id), "new_name": .string(newName)]
        case .deleteNodes(let ids), .trashNodes(let ids), .restoreTrashNodes(let ids), .purgeTrashNodes(let ids):
            return ["ids": .array(ids.map(JSONValue.string))]
        case .setVersionHistoryLimit(let maxVersions):
            return ["max_versions": .uint(UInt64(maxVersions))]
        case .listTrash(let offset, let limit):
            return ["offset": .uint(UInt64(offset)), "limit": .uint(UInt64(limit))]
        case .listNodeVersions(let id):
            return ["id": .string(id)]
        case .listDeletedNodes(let parentID, let query, let offset, let limit):
            var p: [String: JSONValue] = ["offset": .uint(UInt64(offset)), "limit": .uint(UInt64(limit))]
            if let parentID, !parentID.isEmpty { p["parent_id"] = .string(parentID) }
            if let query, !query.isEmpty { p["query"] = .string(query) }
            return p
        case .restoreNodeVersion(let id, let versionSeq):
            return ["id": .string(id), "version_seq": .uint(versionSeq)]
        case .readNodeVersionPreview(let id, let versionSeq, let maxBytes):
            return ["id": .string(id), "version_seq": .uint(versionSeq), "max_bytes": .uint(UInt64(maxBytes))]
        case .exportNodeVersion(let id, let versionSeq, let destPath):
            return ["id": .string(id), "version_seq": .uint(versionSeq), "dest_path": .string(destPath)]
        case .moveNodes(let ids, let target):
            return ["ids": .array(ids.map(JSONValue.string)), "target_parent_id": .string(target)]
        case .readFileRange(let id, let offset, let length):
            return ["id": .string(id), "offset": .uint(offset), "length": .uint(UInt64(length))]
        case .exportNodes(let ids, let destDir, let jobID):
            var p: [String: JSONValue] = ["ids": .array(ids.map(JSONValue.string)), "dest_dir": .string(destDir)]
            if let jobID { p["job_id"] = .string(jobID) }
            return p
        case .cancelExport(let jobID):
            return jobID.map { ["job_id": .string($0)] } ?? [:]
        case .setTransferLimits(let up, let down):
            return ["max_upload_bps": .uint(up), "max_download_bps": .uint(down)]
        case .setCheckpointTrust(let allow):
            return ["allow": .bool(allow)]
        case .changePassword(let auth, let newPassword):
            switch auth {
            case .currentPassword(let current):
                return ["current_password": .string(current), "new_password": .string(newPassword)]
            case .recoveryKey(let key):
                return ["recovery_key": .string(key), "new_password": .string(newPassword)]
            }
        case .rotateRecoveryKey(let auth):
            switch auth {
            case .currentPassword(let current):
                return ["current_password": .string(current)]
            case .recoveryKey(let key):
                return ["recovery_key": .string(key)]
            }
        }
    }
}

/// Minimal JSON value used to build request lines with a stable key order.
public enum JSONValue: Sendable, Hashable, Encodable {
    case string(String)
    case bool(Bool)
    case uint(UInt64)
    case object([String: JSONValue])
    case array([JSONValue])

    public func encode(to encoder: any Encoder) throws {
        var c = encoder.singleValueContainer()
        switch self {
        case .string(let s): try c.encode(s)
        case .bool(let b): try c.encode(b)
        case .uint(let u): try c.encode(u)
        case .object(let o): try c.encode(o)
        case .array(let a): try c.encode(a)
        }
    }
}

/// A decoded line read from the daemon's stdout.
public enum IncomingMessage: Sendable, Hashable {
    /// Reply to request `id`: the raw JSON bytes of `result`, or the error.
    case response(id: UInt64, result: Result<Data, DaemonError>)
    case event(DaemonEvent)
}

/// Encoder / decoder for the newline-delimited JSON-RPC protocol of `ssync-mac-daemon`.
public enum NDJSONCodec {
    private struct RequestEnvelope: Encodable {
        let id: UInt64
        let method: String
        let params: [String: JSONValue]
    }

    private static func makeEncoder() -> JSONEncoder {
        let e = JSONEncoder()
        e.outputFormatting = [.sortedKeys, .withoutEscapingSlashes]
        return e
    }

    /// Encodes `{"id":…,"method":…,"params":{…}}` followed by a single `\n`.
    public static func encodeRequest(id: UInt64, _ request: DaemonRequest) throws -> Data {
        var data = try makeEncoder().encode(RequestEnvelope(id: id, method: request.method, params: request.params))
        data.append(0x0A)
        return data
    }

    public enum DecodeFailure: Error, Sendable, Hashable {
        case notJSONObject
        case malformed(String)
    }

    /// Decodes one line (with or without its trailing newline).
    public static func decodeLine(_ line: Data) throws -> IncomingMessage {
        var line = line
        while let last = line.last, last == 0x0A || last == 0x0D { line.removeLast() }
        let any: Any
        do {
            any = try JSONSerialization.jsonObject(with: line, options: [.fragmentsAllowed])
        } catch {
            throw DecodeFailure.malformed("invalid JSON")
        }
        guard let obj = any as? [String: Any] else { throw DecodeFailure.notJSONObject }

        if let eventName = obj["event"] as? String {
            let dataObj = obj["data"] ?? [String: Any]()
            let raw = try JSONSerialization.data(withJSONObject: dataObj, options: [.fragmentsAllowed])
            return .event(try decodeEvent(name: eventName, data: raw))
        }

        guard let idNum = obj["id"] as? NSNumber, CFGetTypeID(idNum) != CFBooleanGetTypeID() else {
            throw DecodeFailure.malformed("missing id")
        }
        let id = idNum.uint64Value
        guard let ok = obj["ok"] as? Bool else { throw DecodeFailure.malformed("missing ok") }
        if ok {
            let resultObj = obj["result"] ?? [String: Any]()
            let raw = try JSONSerialization.data(withJSONObject: resultObj, options: [.fragmentsAllowed])
            return .response(id: id, result: .success(raw))
        }
        guard obj["error"] is [String: Any] else {
            return .response(id: id, result: .failure(DaemonError(code: .protocol, message: "error reply without error")))
        }
        if let envelope = try? JSONDecoder().decode(ErrorResponseEnvelope.self, from: line),
           let decoded = envelope.error {
            return .response(id: id, result: .failure(decoded))
        }
        let err = obj["error"] as? [String: Any] ?? [:]
        let code = DaemonErrorCode(rawValue: (err["code"] as? String) ?? "internal")
        let message = (err["message"] as? String) ?? ""
        let retryAfterMs: UInt64?
        if code == .uploadBusy || code == .rateLimited,
           let envelope = try? JSONDecoder().decode(ErrorResponseRetryAfterEnvelope.self, from: line) {
            retryAfterMs = envelope.error?.retryAfterMs.map { min($0, DaemonError.maxRetryAfterMs) }
        } else {
            retryAfterMs = nil
        }
        return .response(
            id: id,
            result: .failure(DaemonError(code: code, message: message, retryAfterMs: retryAfterMs))
        )
    }

    private struct ErrorResponseEnvelope: Decodable {
        let error: DaemonError?
    }

    /// Reads the delay independently so an invalid/missing message does not discard a valid cooldown.
    private struct ErrorResponseRetryAfterEnvelope: Decodable {
        let error: RetryAfterPayload?
    }

    private struct RetryAfterPayload: Decodable {
        let retryAfterMs: UInt64?

        private enum CodingKeys: String, CodingKey {
            case retryAfterMs = "retry_after_ms"
        }
    }

    public static func decodeEvent(name: String, data: Data) throws -> DaemonEvent {
        let d = JSONDecoder()
        switch name {
        case "state_changed": return .stateChanged(try d.decode(DaemonStatus.self, from: data))
        case "sync_update": return .syncUpdate(try d.decode(SyncUpdate.self, from: data))
        case "upload_progress": return .uploadProgress(try d.decode(UploadProgress.self, from: data))
        case "mount_changed": return .mountChanged(try d.decode(MountChanged.self, from: data))
        case "export_progress": return .exportProgress(try d.decode(ExportProgress.self, from: data))
        case "durable_transfer_progress": return .durableTransferProgress(try d.decode(DurableTransferProgress.self, from: data))
        case "durable_transfers_changed": return .durableTransfersChanged(try d.decode(DurableTransferList.self, from: data))
        case "error": return .error(try d.decode(DaemonError.self, from: data))
        default: return .unknown(name)
        }
    }

    /// Decodes a `result` payload into its typed form.
    public static func decodeResult<T: Decodable>(_ type: T.Type, from data: Data) throws -> T {
        do {
            return try JSONDecoder().decode(T.self, from: data)
        } catch {
            throw DaemonError(code: .protocol, message: "Unexpected reply from the sSync helper.")
        }
    }
}

/// Splits a byte stream into lines at `\n`. Not thread safe; owned by one reader.
public struct LineBuffer: Sendable {
    private var buffer = Data()
    /// Lines longer than this are dropped to bound memory.
    public let maxLineLength: Int

    public init(maxLineLength: Int = 16 * 1024 * 1024) { self.maxLineLength = maxLineLength }

    public mutating func append(_ chunk: Data) -> [Data] {
        buffer.append(chunk)
        var lines: [Data] = []
        while let nl = buffer.firstIndex(of: 0x0A) {
            let line = buffer[buffer.startIndex..<nl]
            if !line.isEmpty { lines.append(Data(line)) }
            buffer.removeSubrange(buffer.startIndex...nl)
        }
        if buffer.count > maxLineLength { buffer.removeAll() }
        return lines
    }
}
