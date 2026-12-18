package io.acaz.ssync

import kotlinx.coroutines.flow.MutableStateFlow

/** Process-local, sanitized transfer status. Never put messages, counters or identifiers into WorkData. */
class TransferState {
    val issue = MutableStateFlow<TransferIssue?>(null)
    fun synced(result: SyncResult) {
        if (result.rejected_records > 0u) issue.value = TransferIssue(R.string.rejected_records, result.rejected_records.toLong())
    }
}
data class TransferIssue(val message: Int, val count: Long? = null)

internal fun SsyncError.messageId() = when (this) {
    is SsyncError.NotConfigured -> R.string.err_not_configured
    is SsyncError.Locked -> R.string.err_locked
    is SsyncError.WrongPassword -> R.string.err_wrong_password
    is SsyncError.Network -> R.string.err_network
    is SsyncError.Unauthorized -> R.string.err_unauthorized
    is SsyncError.Protocol -> R.string.err_protocol
    is SsyncError.NotFound -> R.string.err_not_found
    is SsyncError.AlreadyInitialized -> R.string.err_already_initialized
    is SsyncError.Conflict -> R.string.err_conflict
    is SsyncError.InvalidArgument -> R.string.err_invalid
    is SsyncError.Corrupt -> R.string.err_corrupt
    is SsyncError.NoSpace -> R.string.err_no_space
    is SsyncError.SessionEraseFailed -> R.string.erase_failed
    is SsyncError.Io -> when {
        isUnresolvedExport() -> R.string.err_forget_unresolved
        message == RELINK_REQUIRED -> R.string.err_source_unreadable
        else -> R.string.err_io
    }
    is SsyncError.Cancelled -> R.string.err_cancelled
    is SsyncError.PolicyBlocked -> R.string.err_cancelled
    is SsyncError.UploadBusy -> R.string.err_network
    is SsyncError.RateLimited -> R.string.err_rate_limited
}
