package io.acaz.ssync

import android.app.LocaleManager
import android.app.NotificationManager
import android.os.LocaleList
import androidx.test.filters.SdkSuppress
import androidx.test.platform.app.InstrumentationRegistry
import java.util.Locale
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.*
import org.junit.Test

@SdkSuppress(minSdkVersion = 33)
class ForgetNoticeLocaleReviewTest {
    @Test fun approvedNoticeIsRemovedEvenIfTheLanguageChangesDuringReset() {
        val app = InstrumentationRegistry.getInstrumentation().targetContext.applicationContext as VaultApp
        val nm = app.getSystemService(NotificationManager::class.java)
        val locales = app.getSystemService(LocaleManager::class.java)
        val initial = locales.applicationLocales
        val issue = ShareIssue.Corrupt
        val ownerMessage = app.getString(issue.message)
        val otherLanguage = if (app.resources.configuration.locales[0].language == "en") "th" else "en"
        try {
            assertEquals(VaultState.Unlocked, app.gate.resolve())
            app.gate.lock()
            assertTrue(app.shareInbox.record(issue.message))
            Jobs.notifyIssue(app, TransferIssue(issue.message), issue.message)
            val n = runBlocking { withTimeout(30_000) {
                while (nm.activeNotifications.none { it.id == issue.message }) delay(50)
                nm.activeNotifications.single { it.id == issue.message }
            } }
            val owner = app.installation
            val listed = ForgetApproval(setOf(issue), setOf(ListedNotice(n.tag, n.id, n.postTime, ownerMessage)), owner.noticeRevision)
            var cleaned = false
            assertTrue(app.gate.confirmReset(app.gate.epoch.value, { listed.authorize(app, owner) }, {
                // Interleave an actual configuration change after approval, before notification cleanup.
                locales.applicationLocales = LocaleList(Locale.forLanguageTag(otherLanguage))
                runBlocking { withTimeout(30_000) { while (ownerMessage == app.getString(issue.message)) delay(50) } }
                assertEquals(n.postTime, nm.activeNotifications.single { it.id == n.id }.postTime)
                listed.clear(app)
                cleaned = true
            }))
            assertTrue(cleaned)
            assertEquals(VaultState.NotConfigured, app.gate.resolve())
            assertTrue(app.shareInbox.pending.value.isEmpty())
            // Observe a later publication from this UID, rather than assuming cancel() is synchronous.
            nm.notify("cleanup-barrier", n.id, n.notification)
            runBlocking { withTimeout(30_000) { while (nm.activeNotifications.none { it.tag == "cleanup-barrier" }) delay(50) } }
            assertFalse("successful Forget left the approved notification from the old installation", nm.activeNotifications.any { it.id == n.id && it.tag == n.tag })
        } finally { locales.applicationLocales = initial; nm.cancel("cleanup-barrier", issue.message); nm.cancel(issue.message) }
    }
}
