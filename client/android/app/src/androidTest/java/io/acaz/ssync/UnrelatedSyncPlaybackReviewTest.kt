package io.acaz.ssync

import android.os.Bundle
import android.view.View
import android.view.ViewGroup
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.media3.common.Player
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.ui.PlayerView
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test

class UnrelatedSyncPlaybackReviewTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()
    private fun playerIn(v: View): ExoPlayer? = when (v) {
        is PlayerView -> v.player as? ExoPlayer
        is ViewGroup -> (0 until v.childCount).firstNotNullOfOrNull { playerIn(v.getChildAt(it)) }
        else -> null
    }

    @Test fun unrelatedChangeDoesNotThrowAwayFullyBufferedVideo() {
        val app = ui.activity.application as VaultApp
        val name = "Cedar-labeled-730a.mkv"
        fun player() = playerIn(ui.activity.window.decorView)
        ui.waitUntil(60_000) { ui.onAllNodesWithText(name).fetchSemanticsNodes().isNotEmpty() }
        ui.onNodeWithText(name).performClick()
        ui.waitUntil(90_000) { ui.runOnUiThread {
            player()?.let { it.playbackState == Player.STATE_READY && it.duration > 0 && it.bufferedPosition >= it.duration } == true
        } }
        val reserve = app.settings.minFreeBytes
        val marker = app.cacheDir.resolve("review-unrelated-import-complete")
        try {
            app.settings.applyReserve(app.vault, Long.MAX_VALUE)
            assertTrue(app.vault.clear_cache() > 0uL)
            // Positive control after clearing the disk cache: Media3 can play its RAM buffer.
            ui.runOnUiThread { player()!!.play() }
            ui.waitUntil(30_000) { ui.runOnUiThread { player()!!.currentPosition > 100 } }
            ui.runOnUiThread { player()!!.pause() }
            assertNull(ui.runOnUiThread { player()!!.playerError })
            InstrumentationRegistry.getInstrumentation().sendStatus(2, Bundle().apply { putString("importUnrelatedFile", "ready") })
            ui.waitUntil(90_000) { marker.exists() }
            assertTrue(app.sync(app.installation).changed)
            ui.waitForIdle()
            ui.runOnUiThread { player()!!.play() }
            ui.waitUntil(90_000) { ui.runOnUiThread {
                player()?.let { it.playerError != null || it.playbackState == Player.STATE_ENDED } == true
            } }
            val error = ui.runOnUiThread { player()!!.playerError }
            assertNull("sync of an unrelated text file discarded playable buffered video; noSpace=${error?.let(::mediaError) == R.string.err_no_space}", error)
        } finally { app.settings.applyReserve(app.vault, reserve); marker.delete() }
    }
}
