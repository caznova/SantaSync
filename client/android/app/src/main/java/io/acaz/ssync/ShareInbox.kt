package io.acaz.ssync

import android.content.Context
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow

/** Stable codes, not resource IDs, localized messages, file identifiers or exception text. */
internal enum class ShareIssue(val message: Int) {
    NotConfigured(R.string.err_not_configured), Locked(R.string.err_locked), WrongPassword(R.string.err_wrong_password),
    Network(R.string.err_network), Unauthorized(R.string.err_unauthorized), Protocol(R.string.err_protocol),
    NotFound(R.string.err_not_found), Invalid(R.string.err_invalid), Corrupt(R.string.err_corrupt),
    NoSpace(R.string.err_no_space), Io(R.string.err_io), Cancelled(R.string.err_cancelled), Erase(R.string.erase_failed)
}

internal class ShareInbox(context: Context) {
    private val prefs = context.getSharedPreferences("settings", Context.MODE_PRIVATE)
    private val queue = MutableStateFlow(prefs.getString(KEY, "").orEmpty().split(',').mapNotNull { code ->
        ShareIssue.entries.find { it.name == code }
    }.distinct())
    val pending = queue.asStateFlow()

    // Called on the provider thread. Commit before returning the recipient's plain EIO;
    // neither force-stop nor an unrelated background status can consume this notice.
    @Synchronized fun record(message: Int): Boolean {
        val category = ShareIssue.entries.find { it.message == message } ?: ShareIssue.Io
        val next = (queue.value + category).distinct()
        queue.value = next
        return store(next)
    }

    @Synchronized fun acknowledge(issue: ShareIssue) {
        val next = queue.value - issue
        if (store(next)) queue.value = next
    }

    @Synchronized fun clear() {
        if (!store(emptyList())) throw SsyncError.Io("Could not clear kept messages")
        queue.value = emptyList()
    }

    private fun store(issues: List<ShareIssue>): Boolean = try {
        prefs.edit().apply {
            if (issues.isEmpty()) remove(KEY) else putString(KEY, issues.joinToString(",") { it.name })
        }.commit()
    } catch (_: RuntimeException) { false }

    private companion object { const val KEY = "unread_share" }
}
