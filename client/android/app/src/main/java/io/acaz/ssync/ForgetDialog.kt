package io.acaz.ssync

import android.app.Notification
import android.app.NotificationManager
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

internal data class NoticeKey(val tag: String?, val id: Int, val posted: Long)
internal class ListedNotice(tag: String?, id: Int, posted: Long, val label: String) {
    val key = NoticeKey(tag, id, posted)
}
private fun activeKeys(app: VaultApp) = app.getSystemService(NotificationManager::class.java).activeNotifications
    .mapTo(mutableSetOf()) { NoticeKey(it.tag, it.id, it.postTime) }

internal fun cancelListed(app: VaultApp, approved: (NoticeKey) -> Boolean) {
    try {
        val nm = app.getSystemService(NotificationManager::class.java)
        for (n in activeKeys(app).filter(approved)) nm.cancel(n.tag, n.id)
    } catch (_: RuntimeException) { throw SsyncError.Io("Could not clear notifications") }
}

internal class ForgetApproval(val messages: Set<ShareIssue>, val notices: Set<ListedNotice>, private val revision: Long) {
    private val approvedKeys = notices.mapTo(mutableSetOf()) { it.key }
    fun authorize(app: VaultApp, owner: Installation) = synchronized(owner) {
        // Comparison and closing publication are a single admission decision. Never keep this
        // monitor while waiting for WorkManager or the blocking core calls to drain.
        val unchanged = owner.current && owner.noticeRevision == revision && app.shareInbox.pending.value.toSet() == messages &&
            try { activeKeys(app) == approvedKeys } catch (_: RuntimeException) { false }
        if (unchanged) {
            app.forgetJournal.record(approvedKeys)
            owner.retire()
        }
        unchanged
    }
    fun clear(app: VaultApp) = cancelListed(app, approvedKeys::contains)
}

private fun outstanding(app: VaultApp, owner: Installation): ForgetApproval? = try {
    synchronized(owner) { ForgetApproval(app.shareInbox.pending.value.toSet(), listedNotices(app), owner.noticeRevision) }
} catch (_: RuntimeException) { null }

/** Only app-authored categories and transfer counts, never a WorkSpec or exception message. */
private fun listedNotices(app: VaultApp): Set<ListedNotice> = buildSet {
    for (notice in app.getSystemService(NotificationManager::class.java).activeNotifications) {
        val notification = notice.notification
        val text = when {
            notice.id == Jobs.PROGRESS -> app.getString(R.string.notif_pins_title)
            notice.id == Jobs.ISSUE && notification.channelId == Jobs.CHANNEL ->
                notification.extras.getCharSequence(Notification.EXTRA_TEXT)?.toString()
            else -> ShareIssue.entries.find { it.message == notice.id }?.let { app.getString(it.message) }
        }
        add(ListedNotice(notice.tag, notice.id, notice.postTime, text ?: app.getString(R.string.notif_channel)))
    }
}

@Composable
internal fun ForgetDialog(app: VaultApp, onDismiss: () -> Unit, onConfirm: (ForgetApproval) -> Unit) {
    val admitted = LocalWindow.current.readers.owner
    val pending by app.shareInbox.pending.collectAsState()
    var notices by remember { mutableStateOf<ForgetApproval?>(null) }
    var attempt by remember { mutableIntStateOf(0) }
    var failed by remember { mutableStateOf(false) }
    LaunchedEffect(pending, attempt) {
        failed = false
        val current = withContext(Dispatchers.IO) {
            outstanding(app, admitted)
        }
        admitted.publish {
            notices = current
            failed = current == null
        }
    }
    AlertDialog(onDismissRequest = onDismiss, title = { Text(stringResource(R.string.reset_title)) }, text = {
        Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            when {
                failed -> ErrorLine(SsyncError.Io("Could not list notifications")) { attempt++ }
                notices == null -> CircularProgressIndicator()
                else -> {
                    Text(stringResource(R.string.reset_message))
                    notices?.let { snapshot ->
                        (snapshot.messages.map { app.getString(it.message) } + snapshot.notices.map { it.label }).distinct().forEach { Text(it) }
                    }
                }
            }
        }
    }, confirmButton = {
        notices?.let { listed -> TextButton(onClick = { onConfirm(listed) }) { Text(stringResource(R.string.ok)) } }
    }, dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.cancel)) } })
}
