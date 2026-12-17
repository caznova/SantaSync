package io.acaz.ssync

import android.content.res.Configuration
import android.os.LocaleList
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.test.assertCountEquals
import androidx.compose.ui.test.assertTextEquals
import androidx.activity.compose.setContent
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithTag
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.test.platform.app.InstrumentationRegistry
import java.util.Locale
import org.junit.Rule
import org.junit.Test

/** Renders the real Transfers row in each shipped locale; only accepted focus shows the priority label. */
class TransferFocusPriorityUiTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()

    private val folder = "a".repeat(32)
    private val jobs = listOf(
        TransferJobInfo(1uL, TransferJobKind.Upload, TransferJobState.Queued, folder, "queued.bin", 10uL, 0uL, "n1", null),
    )
    private val row = TransferItem("j1", TransferKind.Upload, "queued.bin", bytesTotal = 10, status = TransferStatus.Pending, jobId = 1uL)

    private fun localized(tag: String): android.content.Context {
        val base = InstrumentationRegistry.getInstrumentation().targetContext
        val config = Configuration(base.resources.configuration).apply { setLocales(LocaleList(Locale.forLanguageTag(tag))) }
        return base.createConfigurationContext(config)
    }

    private fun check(tag: String, expected: String) {
        val context = localized(tag)
        var focus by mutableStateOf<BrowserFocus.Selection?>(null)
        ui.runOnUiThread { ui.activity.setContent {
            CompositionLocalProvider(
                LocalContext provides context,
                LocalConfiguration provides context.resources.configuration,
                LocalResources provides context.resources,
            ) {
                MaterialTheme {
                    TransferRow(row, prioritized = row.showsFocusPriority(focusPriorityJobs(focus, jobs)), {}, {}, {}, {})
                }
            }
        } }
        ui.onNodeWithText("queued.bin").assertExists()
        // No lease: no label.
        ui.onAllNodesWithTag(FOCUS_PRIORITY_TAG).assertCountEquals(0)
        // A claimed lease whose revision is not (yet) accepted: still no label.
        ui.runOnIdle { focus = BrowserFocus.Selection("owner") }
        ui.onAllNodesWithTag(FOCUS_PRIORITY_TAG).assertCountEquals(0)
        // Accepted focus on the job's destination: localized priority label only.
        ui.runOnIdle { focus = BrowserFocus.Selection("owner", folder) }
        ui.onNodeWithTag(FOCUS_PRIORITY_TAG).assertTextEquals(expected)
        // Focus moved elsewhere or rejected: the label goes away rather than going stale.
        ui.runOnIdle { focus = BrowserFocus.Selection("owner", "b".repeat(32)) }
        ui.onAllNodesWithTag(FOCUS_PRIORITY_TAG).assertCountEquals(0)
        ui.runOnIdle { focus = BrowserFocus.Selection("owner", folder) }
        ui.onNodeWithTag(FOCUS_PRIORITY_TAG).assertTextEquals(expected)
        ui.runOnIdle { focus = null }
        ui.onAllNodesWithTag(FOCUS_PRIORITY_TAG).assertCountEquals(0)
        ui.runOnUiThread { ui.activity.setContent {} }
    }

    @Test fun englishLabelFollowsOnlyAcceptedFocus() = check("en", "Priority: in the folder you are browsing")

    @Test fun thaiLabelFollowsOnlyAcceptedFocus() = check("th", "จัดลำดับก่อน: อยู่ในโฟลเดอร์ที่คุณกำลังเปิดดู")
}
