package io.acaz.ssync

import androidx.activity.compose.setContent
import androidx.compose.runtime.SideEffect
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.media3.common.Player
import androidx.media3.exoplayer.ExoPlayer
import java.util.concurrent.atomic.AtomicBoolean
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test

/** Node has no content hash or sequence. Exercise equal listing metadata with two distinct
 * real, versioned media sources rather than treating a row's display fields as a version. */
@androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
class PlaybackReplacementTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()

    @Test fun authenticatedReplacementChangesSequenceAndPlayback() {
        val app = ui.activity.application as VaultApp
        ui.waitUntil(90_000) { ui.onAllNodesWithText(DeviceTest.PAGES).fetchSemanticsNodes().isNotEmpty() }
        val index = app.readers.index
        val movie = index.search("Cedar-labeled-730a.mkv", 0u, 2u).single()
        val firstLabel = "PrivateTrackLabelCedar730a"
        val nextLabel = "PrivateTrackLabelCedar730b"
        val old = index.open_file(movie.id)
        old.use {
            val size = old.size().toUInt()
            val bytes = old.read(0u, size)
            val offset = bytes.toString(Charsets.ISO_8859_1).indexOf(firstLabel)
            assertTrue(offset >= 0)
            var player: ExoPlayer? = null
            fun ready(label: String) = ui.runOnUiThread {
                player?.let { p -> p.playbackState == Player.STATE_READY && p.currentTracks.groups.any { g ->
                    (0 until g.length).any { g.getTrackFormat(it).label == label }
                } } == true
            }
            ui.runOnUiThread { ui.activity.setContent {
                val playback = rememberPlayback(movie, index)
                SideEffect { player = playback?.player }
            } }
            ui.waitUntil(60_000) { ready(firstLabel) }
            ui.runOnUiThread { player!!.seekTo(750) }
            ui.waitUntil(30_000) { ready(firstLabel) && ui.runOnUiThread { player!!.currentPosition == 750L } }
            androidx.test.platform.app.InstrumentationRegistry.getInstrumentation().sendStatus(2, android.os.Bundle().apply {
                putString("replaceSameId", "ready")
            })
            ui.waitUntil(90_000) { app.cacheDir.resolve("replacement-ready").delete() }
            assertTrue(app.sync(app.installation).changed)
            assertEquals(movie, index.get_node(movie.id).copy(local = movie.local))
            index.open_file(movie.id).use { current ->
                assertEquals(movie.id, old.version!!.id); assertEquals(movie.id, current.version!!.id)
                assertTrue(current.version!!.sequence > old.version!!.sequence)
                assertEquals(nextLabel, current.read(offset.toULong(), nextLabel.length.toUInt()).decodeToString())
                assertArrayEquals(bytes, old.read(0u, size))
            }
            ui.waitUntil(30_000) { ready(nextLabel) }
            ui.runOnUiThread { assertEquals(750L, player!!.currentPosition); assertFalse(player!!.playWhenReady) }
        }
    }

    @Test fun changedSyncReopensVersionAtPausedPosition() {
        val app = ui.activity.application as VaultApp
        ui.waitUntil(90_000) { ui.onAllNodesWithText(DeviceTest.PAGES).fetchSemanticsNodes().isNotEmpty() }
        val vault = app.vault
        val movie = vault.search(DeviceTest.MOVIE, 0u, 2u).single()
        val replacement = vault.search("Cedar-labeled-730a.mkv", 0u, 2u).single()
        val changed = AtomicBoolean(false)
        val index = ObservedIndex(object : SsyncVault by vault {
            override fun open_file(id: String) = vault.open_file(if (changed.get()) replacement.id else id)
            override fun sync_now() = SyncResult(1u, 1u, 0u, !changed.getAndSet(true))
        })
        var player: ExoPlayer? = null
        ui.runOnUiThread { ui.activity.setContent {
            val playback = rememberPlayback(movie, index)
            SideEffect { player = playback?.player }
        } }
        ui.waitUntil(90_000) { ui.runOnUiThread { player?.playbackState == Player.STATE_READY } }
        ui.runOnUiThread { player!!.seekTo(750) }
        ui.waitUntil(30_000) { ui.runOnUiThread { player!!.playbackState == Player.STATE_READY && player!!.currentPosition == 750L } }
        assertTrue(index.sync_now().changed)
        ui.waitUntil("still playing the retired reader after content changed", 30_000) { ui.runOnUiThread {
            val p = player!!
            p.playbackState == Player.STATE_READY && p.currentTracks.groups.any { g -> (0 until g.length).any {
                g.getTrackFormat(it).label == "PrivateTrackLabelCedar730a"
            } }
        } }
        ui.runOnUiThread { assertEquals(750L, player!!.currentPosition); assertFalse(player!!.playWhenReady) }
    }
}
