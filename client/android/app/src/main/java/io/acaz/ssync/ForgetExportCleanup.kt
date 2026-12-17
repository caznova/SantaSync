package io.acaz.ssync

/** A creation this installation asked a folder for and never learned the outcome of. Only its name is known. */
internal data class UncertainCreation(val name: String, val folder: Boolean)

internal const val UNRESOLVED_EXPORT = "Could not resolve uncertain exported files"
internal const val EXPORT_CLEANUP_FAILED = "Could not clean up exported files"

/** App errors carry no subtype for these; the sealed message is the identity, as for the source-changed error. */
internal fun SsyncError.isUnresolvedExport() = this is SsyncError.Io && message == UNRESOLVED_EXPORT

/**
 * Export half of a confirmed Forget, over the unlocked [DurableExportStore].
 *
 * Ownership of a document is proven only by a URI this installation recorded. Before a folder is
 * asked to create one, the reservation is sealed without a URI; when the process dies before the
 * reply, the outcome is never learned. A document with the same name is not proof (it may belong
 * to somebody else), so nothing may open, change or delete it, and the export fails closed on every
 * retry. Forget cannot finish while such a reservation exists.
 *
 * Every known document is removed first. A failure there is a cleanup failure that restoring folder
 * access or unlocking for cleanup can still fix. Only when nothing known is left does this report
 * what is unknown: as [UNRESOLVED_EXPORT] on the fail-closed path (Retry, the cleanup-only unlock,
 * the cold replay), or, when [abandonUncertain] was confirmed separately with the items named, by
 * dropping the local reservations. The provider is asked nothing about them.
 */
internal object ForgetExportCleanup {
    fun finish(store: DurableExportStore, abandonUncertain: Boolean, delete: (uri: String, tree: String) -> Boolean) {
        for (record in store.all()) {
            for (tree in record.pendingOwnedUris.values.toSet()) {
                store.cleanupPendingOwnedUris(record.jobId, tree) { delete(it, tree) }
            }
            val left = store.get(record.jobId)
            if (left != null && (left.pendingOwnedUris.isNotEmpty() || left.reservedSafNodes.values.any { '\u0000' in it })) {
                // Known to this installation, but the provider did not confirm removal.
                throw SsyncError.Io(EXPORT_CLEANUP_FAILED)
            }
        }
        val unknown = uncertain(store) ?: throw SsyncError.Io(UNRESOLVED_EXPORT)
        if (unknown.isEmpty()) return
        if (!abandonUncertain) throw SsyncError.Io(UNRESOLVED_EXPORT)
        for (record in store.all()) store.abandonUncertainSafNodes(record.jobId)
    }

    /** The unknown creations a confirmation can name, or null when one of them cannot be named and so never abandoned. */
    fun uncertain(store: DurableExportStore): List<UncertainCreation>? {
        val items = ArrayList<UncertainCreation>()
        for (record in store.all()) {
            val unknown = record.reservedSafNodes.filterValues { '\u0000' !in it }
            if (unknown.isEmpty()) continue
            for (nodeId in unknown.keys) {
                val node = record.nodes.firstOrNull { it.id == nodeId } ?: return null
                items += UncertainCreation(node.displayName, node.isDir)
            }
        }
        return items
    }
}
