package io.acaz.ssync

const val ROOT_ID = "00000000000000000000000000000000"
const val DEFAULT_VERSION_HISTORY_LIMIT = 5u
const val MIN_VERSION_HISTORY_LIMIT = 1u
const val MAX_VERSION_HISTORY_LIMIT = 50u

enum class VaultState { NotConfigured, Locked, Unlocked }
enum class NodeKind { Dir, File }
enum class NodeLifecycle { Live, Trashed, Purged }
enum class SortKey { Name, Mtime, Size, TakenAt }
enum class PinState { None, Pinned, Inherited }
enum class LocalState { None, Partial, Full }

data class TrashItem(
    val node: Node,
    val originalParentId: String,
    val originalParentPath: String,
    val trashedSeq: ULong,
    val trashedAtMs: Long,
)

data class NodeVersion(
    val nodeId: String,
    val versionSeq: ULong,
    val sourceSeq: ULong,
    val sourceOp: UInt,
    val name: String,
    val parentId: String,
    val parentPath: String,
    val kind: NodeKind,
    val size: ULong,
    val mtimeMs: Long,
    val createdAtMs: Long,
    val deviceName: String,
    val contentHashHex: String,
    val hasThumb: Boolean,
    val isCurrentHead: Boolean,
    val lifecycle: NodeLifecycle,
)

data class DeletedNode(
    val id: String,
    val name: String,
    val kind: NodeKind,
    val size: ULong,
    val mtimeMs: Long,
    val deletedSeq: ULong,
    val deletedAtMs: Long,
    val deviceName: String,
    val originalParentId: String,
    val originalParentPath: String,
    val versionCount: UInt,
)

data class Node(
    val id: String, val parent_id: String, val name: String, val display_name: String,
    val kind: NodeKind, val size: ULong, val mtime_ms: Long, val mime: String,
    val width: UInt, val height: UInt, val duration_ms: ULong, val taken_at_ms: Long,
    val has_thumb: Boolean, val pin: PinState, val local: LocalState,
)
/** [quota_bytes] is the server-enforced vault quota; null when the server reports none. */
data class ServerInfo(
    val protocol: UInt,
    val server_version: String,
    val vault_initialized: Boolean,
    val quota_bytes: ULong? = null,
    val used_bytes: ULong? = null,
)
data class SyncResult(val head_seq: ULong, val applied_records: ULong, val rejected_records: ULong, val changed: Boolean)
data class FolderStats(val file_count: ULong, val dir_count: ULong, val total_bytes: ULong, val local_bytes: ULong)
data class PinInfo(val node: Node, val file_count: ULong, val total_bytes: ULong, val local_file_count: ULong, val local_bytes: ULong)
data class PinProgress(val downloaded_bytes: ULong, val stored_bytes: ULong, val remaining_bytes: ULong, val remaining_files: ULong, val failed_files: ULong, val done: Boolean)
data class StorageStats(val pinned_bytes: ULong, val cache_bytes: ULong, val thumb_bytes: ULong, val index_bytes: ULong)

/** One entry of the server's device registry. [last_sync_at_ms] is null until that device synced once. */
data class RegisteredDevice(
    val device_id: String,
    val name: String,
    val role: String,
    val created_at_ms: ULong? = null,
    val last_sync_at_ms: ULong? = null,
    val is_current: Boolean = false,
    val revocable: Boolean = false,
)

/** A one-time pairing rendered as a QR code: [modules] is a `width x width` row-major matrix (true = dark). */
data class QrCodeData(
    val uri: String,
    val pairing_id: String,
    val pairing_code: String,
    val expires_at_ms: Long,
    val role: String,
    val width: UInt,
    val modules: List<Boolean>,
)

/** A claimed device identity. [token] is that device's own bearer: it never leaves the vault store. */
data class ClaimedDeviceCredentials(
    val server_url: String,
    val device_id: String,
    val device_name: String,
    val role: String,
    val token: String,
    val created_at_ms: Long,
)
/** Server storage extensions (CLIENT_API.md §5): absent on a plain v1 server. */
data class StorageFeatures(val checkpoint: Boolean, val max_checkpoint_bytes: Long?, val gc: GcMode?)
enum class GcMode { Plan, Sweep }

/** Outcome of publishing the encrypted checkpoint at the verified head. */
sealed class PublishOutcome {
    object Unsupported : PublishOutcome()
    object Empty : PublishOutcome()
    object NotCurrent : PublishOutcome()
    object Unverified : PublishOutcome()
    /** This device's catalog is not the reducer output of the verified prefix. */
    object Diverged : PublishOutcome()
    object TooLarge : PublishOutcome()
    /** The publication reply was lost and the stored slot could not be resolved. */
    object Unresolved : PublishOutcome()
    data class Superseded(val seq: Long) : PublishOutcome()
    data class Published(val seq: Long, val etag: String) : PublishOutcome()
}

/** Local-only summary of what a GC declaration would cover. */
data class GcLivePreview(val live_ids: Long, val cursor: Long)
data class GcCandidate(val id: String, val bytes: Long)
data class GcStatus(
    val plan: String, val state: String, val head: Long, val epoch: Long, val marked_ids: Long,
    val candidate_ids: Long?, val candidate_bytes: Long?, val sweepable: Boolean,
    val reason: String?, val not_before_ms: Long?, val expires_at_ms: Long?, val manifest_digest: String?,
)

/** The confirmed declaration report. Display-only: nothing is ever reclaimed by this client. */
data class GcReport(
    val plan: String, val state: String, val head: Long, val declared_ids: Long, val pages: Long,
    val digest: String, val status: GcStatus, val candidates: List<GcCandidate>,
    val candidate_count: Long, val candidate_bytes: Long, val candidates_truncated: Boolean,
)
sealed class GcInspection {
    object Unsupported : GcInspection()
    object NotCurrent : GcInspection()
    data class Done(val report: GcReport) : GcInspection()
}

/** How many sealed entries the preview lists; the totals always cover the whole manifest. */
const val SEALED_ENTRIES_SHOWN = 8

/** One reservation frozen inside a sealed manifest (§11), at the generation the seal bound. */
data class ManagedSweepEntry(val id: String, val generation: Long, val state: String, val length: Long)

/** The look-only sealed preview. Sealing reclaims nothing and writes nothing the app must keep. */
data class ManagedSweepManifest(val manifest: String, val sealed_at: Long, val entries: List<ManagedSweepEntry>) {
    /** The bytes a reclaim of this manifest would cover: the number the consent is about. */
    val totalBytes: Long get() = entries.sumOf { it.length }
    val shownEntries: List<ManagedSweepEntry> get() = entries.take(SEALED_ENTRIES_SHOWN)
}

/** One entry of an executed reclaim; `generation` is the sealed generation + 1. */
data class ManagedReceiptEntry(val id: String, val target: String, val length: Long, val generation: Long)

/** The durable receipt of an executed reclaim. `request` is the journaled idempotence key. */
data class ManagedSweepReceipt(
    val manifest: String, val request: String, val reclaimed_at: Long, val entries: List<ManagedReceiptEntry>,
) {
    val reclaimedBytes: Long get() = entries.sumOf { it.length }
}

/** A pending sweep execution the encrypted journal still holds; cancel sends nothing. */
data class ManagedSweepPending(val manifest: String, val request_id: String, val created_s: Long)

sealed class ManagedPreview {
    object Unsupported : ManagedPreview()
    data class Done(val manifest: ManagedSweepManifest) : ManagedPreview()
}

/** Every answer of the confirmed reclaim is durable; only an uncertain one is retried. */
sealed class ManagedSweepOutcome {
    object Unsupported : ManagedSweepOutcome()
    object Absent : ManagedSweepOutcome()
    object Retired : ManagedSweepOutcome()
    object GracePending : ManagedSweepOutcome()
    object Executed : ManagedSweepOutcome()
    data class Done(val receipt: ManagedSweepReceipt) : ManagedSweepOutcome()
}

sealed class SsyncError(message: String? = null) : Exception(message) {
    class NotConfigured : SsyncError()
    class Locked : SsyncError()
    class SessionEraseFailed : SsyncError()
    class WrongPassword : SsyncError()
    class Network(message: String) : SsyncError(message)
    class Unauthorized : SsyncError()
    class Protocol(message: String) : SsyncError(message)
    class NotFound : SsyncError()
    class InvalidArgument(message: String) : SsyncError(message)
    class Corrupt(message: String) : SsyncError(message)
    class NoSpace : SsyncError()
    class Io(message: String) : SsyncError(message)
    class Cancelled : SsyncError()
    class AlreadyInitialized : SsyncError()
    class Conflict(message: String) : SsyncError(message)
    class PolicyBlocked : SsyncError()
    class UploadBusy(val retryAfterMillis: Long? = null) : SsyncError("upload_busy")
    class RateLimited(val retryAfterMillis: Long? = null) : SsyncError("rate_limited")
}

/** Only a native request overtaken by another core operation is retried. Never retry a
 * coroutine cancellation or a transport/integrity error here. */
internal inline fun <T> retryOvertaken(onRetry: () -> Unit = {}, call: () -> T): T {
    while (true) {
        try { return call() } catch (_: SsyncError.Cancelled) { onRetry() }
    }
}

data class FileVersion(val id: String, val sequence: ULong)

interface FileReader : AutoCloseable {
    /** Only identified snapshots can keep a playing source across an index change. */
    val version: FileVersion? get() = null
    fun size(): ULong
    fun read(offset: ULong, len: UInt): ByteArray
    fun read_next(len: UInt): ByteArray
}

/** CLIENT_API.md §3: blocking, thread-safe; UInt/ULong retain the full wire ranges. */
interface SsyncVault {
    companion object {
        fun open(data_dir: String, cache_dir: String): SsyncVault = VaultFactory.open(data_dir, cache_dir)
    }
    fun state(): VaultState
    fun probe_server(url: String, token: String): ServerInfo
    fun configure(url: String, token: String, device_name: String)
    fun unlock_with_password(password: String)
    fun unlock_with_recovery_key(recovery_key: String)
    fun export_session_key(): ByteArray
    fun unlock_with_session_key(key: ByteArray)
    fun lock()
    fun reset()
    fun sync_now(): SyncResult
    fun wait_for_changes(timeout_s: UInt): Boolean
    fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt): List<Node>
    fun child_count(parent_id: String): ULong
    fun get_node(id: String): Node
    fun ancestors(id: String): List<Node>
    fun folder_stats(id: String): FolderStats
    fun search(query: String, offset: UInt, limit: UInt): List<Node>
    fun thumbnail(id: String): ByteArray?
    fun read_file(id: String, offset: ULong, len: UInt): ByteArray
    fun open_file(id: String): FileReader
    fun export_file(id: String, dest_path: String)
    fun set_pinned(id: String, pinned: Boolean)
    fun set_space_reserve(bytes: ULong)
    fun list_pins(offset: UInt, limit: UInt): List<PinInfo>
    fun pin_count(): ULong
    fun pin_download_step(max_bytes: ULong): PinProgress
    fun storage_stats(): StorageStats
    fun clear_cache(): ULong
    fun evict_cache(bytes_to_free: ULong): ULong

    // -- Data layer: create / mutate / transfer (see CLIENT_API.md §3.1) --
    /** Creates the vault on the server and returns the one-time recovery key. */
    fun createVault(url: String, token: String, device_name: String, password: String): String
    fun serverStats(): ServerStats
    fun changePassword(auth: PasswordChangeAuth, new_password: String)
    /** Mints a new one-time recovery key and invalidates the previous one. */
    fun rotateRecoveryKey(auth: PasswordChangeAuth): String
    fun createFolder(parent_id: String, name: String): Node
    fun renameNode(id: String, new_name: String): Node
    fun deleteNodes(ids: List<String>): ULong
    fun moveNodes(ids: List<String>, dest_parent_id: String): List<Node>
    fun lookupExactChildren(parent_id: String, name: String): List<Node>
    fun resolveDirPath(remote_dir: String): String?
    /** Resolve name/kind collisions before uploading; ids echo the candidates' `local_id`. */
    fun checkUploadConflicts(parent_id: String, candidates: List<UploadCandidate>): List<UploadConflict>
    fun uploadStream(
        parent_id: String,
        relative_path: String,
        size: ULong,
        mtime_ms: Long,
        policy: ConflictPolicy = ConflictPolicy.Overwrite,
        source: UploadByteSource,
        thumb_jpeg: ByteArray? = null,
        cancel: UploadCancel? = null,
        progress: TransferListener? = null,
        mime: String = "",
        width: UInt = 0u,
        height: UInt = 0u,
        duration_ms: ULong = 0uL,
        taken_at_ms: Long = 0L,
    ): UploadOutcome
    fun setTransferLimits(max_upload_bps: ULong, max_download_bps: ULong)
    fun isDescendant(ancestor_id: String, candidate_id: String): Boolean
    fun readFileRange(id: String, offset: ULong, len: UInt): ByteArray

    // -- Storage extensions (CLIENT_API.md §5): null features = plain v1 server --
    fun storageFeatures(): StorageFeatures?
    fun publishCheckpoint(): PublishOutcome
    fun gcLivePreview(): GcLivePreview
    fun gcDeclare(): GcInspection

    /** The sealed sweep preview (§11). Look-only: sealing reclaims nothing. */
    fun managedPreview(): ManagedPreview

    /** The confirmed reclaim of exactly one sealed manifest, once per journaled request id. */
    fun sweepConfirm(manifest: String): ManagedSweepOutcome

    /** Local-only: forget one pending sweep identity and send nothing. */
    fun sweepCancel(manifest: String): ManagedSweepPending

    /** The pending sweep identities the encrypted journal holds. No network traffic. */
    fun listSweepPending(): List<ManagedSweepPending>

    // -- First-sync trust: a shared bearer alone is never a publisher to trust --
    fun setCheckpointTrust(allow: Boolean)
    fun checkpointTrust(): Boolean

    // -- Phase 3: Focus, Policy, and Durable Transfer Queue (C4/C5) --
    fun setActiveFolder(folder: String?)
    fun activeFolder(): String?
    /** Vault-persisted (SQLCipher) writer controls; both require unlock (CLIENT_API §7.1). */
    fun writerOptions(): WriterSettings
    fun setWriterOptions(options: WriterSettings)
    fun setTransferPolicy(policy: TransferPolicyConfig)
    fun setNetworkClass(network: NetworkClassification)
    fun transferPolicyBlock(): PolicyBlockReason?
    fun transferEnqueue(
        parent_id: String,
        relative_path: String,
        size: ULong,
        mtime_ms: Long,
        policy: ConflictPolicy = ConflictPolicy.Overwrite,
        thumb_jpeg: ByteArray? = null,
        mime: String = "",
        width: UInt = 0u,
        height: UInt = 0u,
        duration_ms: ULong = 0uL,
        taken_at_ms: Long = 0L,
    ): ULong
    fun transferList(offset: UInt, limit: UInt): List<TransferJobInfo>
    fun transferCancel(job_id: ULong)
    fun transferResume(job_id: ULong)
    fun transferRemove(job_id: ULong)
    fun transferRunQueue(
        max_jobs: UInt,
        open_source: (ULong) -> UploadByteSource,
        progress: TransferListener? = null,
        cancel: UploadCancel? = null,
    ): UInt

    // -- C5 focus lease (CLIENT_API §7.2): one owner per Browser window, increasing revisions --
    fun beginFocus(): String
    fun replaceFocus(owner: String, revision: ULong, folder: String?, thumbnails: List<String>): Boolean
    fun releaseFocus(owner: String): Boolean
    fun thumbnailStep(owner: String): List<FocusedThumbnail>
    /** [thumbnailStep] sized by a payload budget instead of four files (CLIENT_API §7.2). */
    fun thumbnailStepBudgeted(owner: String, maxBytes: ULong): List<FocusedThumbnail>

    // -- Durable export queue (CLIENT_API §7.1); dest_dir is an existing filesystem directory --
    fun exportEnqueueFile(node_id: String, dest_dir: String, name: String? = null): ULong
    fun exportEnqueueTree(dir_id: String, dest_dir: String, name: String? = null): ULong
    fun exportList(offset: UInt, limit: UInt): List<ExportJobInfo>
    fun exportCancel(job_id: ULong)
    fun exportResume(job_id: ULong)
    fun exportRemove(job_id: ULong)
    fun exportRunQueue(max_jobs: UInt, progress: TransferListener? = null, cancel: UploadCancel? = null): UInt

    // -- Trash & Version History (persisted inside SQLCipher store.db, never in SharedPreferences) --
    fun versionHistoryLimit(): UInt
    fun setVersionHistoryLimit(limit: UInt)
    fun trashNodes(ids: List<String>): ULong
    fun trashCount(): ULong
    fun listTrash(offset: UInt = 0u, limit: UInt = 200u): List<TrashItem>
    fun restoreTrashNodes(ids: List<String>): List<Node>
    fun purgeTrashNodes(ids: List<String>): ULong
    fun emptyTrash(): ULong
    fun listNodeVersions(id: String): List<NodeVersion>
    fun deletedNodeCount(parent_id: String? = null): ULong
    fun listDeletedNodes(parent_id: String? = null, query: String? = null, offset: UInt = 0u, limit: UInt = 200u): List<DeletedNode>
    fun restoreNodeVersion(id: String, version_seq: ULong): Node
    fun openNodeVersion(id: String, version_seq: ULong): FileReader
    fun readNodeVersionRange(id: String, version_seq: ULong, offset: ULong, len: UInt): ByteArray
    fun nodeVersionThumbnail(id: String, version_seq: ULong): ByteArray?
    fun exportNodeVersion(id: String, version_seq: ULong, dest_path: String)

    // -- Devices & pairing. A pairing link is `ssync://pair?u=<server url>&c=<one-time code>` --
    /** Local time of the last successful sync; null until the first one. */
    fun lastSyncAtMs(): Long?
    /** Role is "rw" or "ro"; ttlSeconds is 60..=900. */
    fun createDevicePairing(nameHint: String?, role: String, ttlSeconds: UInt): QrCodeData
    /** Claims the one-time code and attaches this vault with the claimed per-device token. The vault stays locked. */
    fun joinWithPairingUri(pairingUri: String, deviceName: String): ClaimedDeviceCredentials
    fun listDevices(): List<RegisteredDevice>
    fun revokeDevice(deviceId: String)
}

/**
 * Upload writer controls stored per vault inside the encrypted store, never in Android prefs.
 * Both default to on. [delta] lets the server see which chunks stay unchanged between versions
 * of the **same** file (FORMAT.md §5.4); off means every overwrite is fully re-keyed.
 */
data class WriterSettings(val compression: Boolean = true, val delta: Boolean = true)

data class FocusedThumbnail(val id: String, val revision: ULong, val bytes: ByteArray?, val failed: Boolean)

enum class ExportJobKind { File, Tree }
data class ExportJobInfo(
    val id: ULong,
    val kind: ExportJobKind,
    val state: TransferJobState,
    val nodeId: String,
    val destDir: String,
    val name: String,
    val feeding: Boolean,
    val filesTotal: ULong,
    val filesDone: ULong,
    val filesFailed: ULong,
    val bytesTotal: ULong,
    val bytesDone: ULong,
    val error: String?,
)

enum class NetworkClassification { Unknown, Offline, Wifi, Lan, Cellular }
enum class PolicyBlockReason { Paused, Network, Schedule }
data class TimeWindowConfig(val startMinute: UShort, val endMinute: UShort)
data class TransferPolicyConfig(
    val paused: Boolean = false,
    val wifiLanOnly: Boolean = false,
    val windows: List<TimeWindowConfig> = emptyList(),
)

enum class TransferJobKind { Upload }
enum class TransferJobState { Queued, Running, Done, Failed, Cancelled }
data class TransferJobInfo(
    val id: ULong,
    val kind: TransferJobKind,
    val state: TransferJobState,
    val parentId: String,
    val name: String,
    val size: ULong,
    val bytesDone: ULong,
    val nodeId: String,
    val error: String?,
)
