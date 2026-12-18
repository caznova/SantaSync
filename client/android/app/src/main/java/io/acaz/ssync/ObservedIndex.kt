package io.acaz.ssync

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update

/** The phone is read-only: only sync_now can change folder order. A failed sync can
 * have committed pages, so bracket the call, not just successful SyncResults. */
internal class ObservedIndex(private val delegate: SsyncVault,
                             private val owner: Installation = Installation()) : SsyncVault by delegate {
    private val changes = MutableStateFlow(0L)
    val invalidations = changes.asStateFlow()
    private val possibleReplacements = MutableStateFlow(0L)
    val mediaRevision = possibleReplacements.asStateFlow()
    private val writers = MutableStateFlow(0)
    val activeSyncs = writers.asStateFlow()
    private var revision = 0L

    @Synchronized fun stableRevision(): Long? = if (writers.value == 0) revision else null

    override fun sync_now(): SyncResult {
        if (!owner.current) throw SsyncError.Cancelled()
        synchronized(this) { writers.value++; revision++ }
        var mayHaveChanged = true // an unsuccessful sync can already have applied a page
        try { return delegate.sync_now().also { mayHaveChanged = it.changed } }
        finally {
            synchronized(this) { writers.value-- }
            owner.publish {
                if (mayHaveChanged) possibleReplacements.update { it + 1 }
                changes.update { it + 1 }
            }
        }
    }

    /** Local mutations change folder order too: bump the same observations sync does. */
    private fun <T> mutated(block: () -> T): T {
        synchronized(this) { writers.value++; revision++ }
        try { return block() }
        finally {
            synchronized(this) { writers.value-- }
            owner.publish {
                possibleReplacements.update { it + 1 }
                changes.update { it + 1 }
            }
        }
    }

    override fun createVault(url: String, token: String, device_name: String, password: String) =
        mutated { delegate.createVault(url, token, device_name, password) }
    override fun changePassword(auth: PasswordChangeAuth, new_password: String) =
        mutated { delegate.changePassword(auth, new_password) }
    override fun rotateRecoveryKey(auth: PasswordChangeAuth) =
        mutated { delegate.rotateRecoveryKey(auth) }
    override fun createFolder(parent_id: String, name: String) = mutated { delegate.createFolder(parent_id, name) }
    override fun renameNode(id: String, new_name: String) = mutated { delegate.renameNode(id, new_name) }
    override fun deleteNodes(ids: List<String>) = mutated { delegate.deleteNodes(ids) }
    override fun moveNodes(ids: List<String>, dest_parent_id: String) = mutated { delegate.moveNodes(ids, dest_parent_id) }
    override fun trashNodes(ids: List<String>) = mutated { delegate.trashNodes(ids) }
    override fun restoreTrashNodes(ids: List<String>) = mutated { delegate.restoreTrashNodes(ids) }
    override fun purgeTrashNodes(ids: List<String>) = mutated { delegate.purgeTrashNodes(ids) }
    override fun emptyTrash() = mutated { delegate.emptyTrash() }
    override fun restoreNodeVersion(id: String, version_seq: ULong) = mutated { delegate.restoreNodeVersion(id, version_seq) }
    override fun uploadStream(
        parent_id: String, relative_path: String, size: ULong, mtime_ms: Long,
        policy: ConflictPolicy, source: UploadByteSource, thumb_jpeg: ByteArray?,
        cancel: UploadCancel?, progress: TransferListener?,
        mime: String, width: UInt, height: UInt, duration_ms: ULong, taken_at_ms: Long,
    ) = mutated { delegate.uploadStream(parent_id, relative_path, size, mtime_ms, policy, source, thumb_jpeg, cancel, progress, mime, width, height, duration_ms, taken_at_ms) }
}
