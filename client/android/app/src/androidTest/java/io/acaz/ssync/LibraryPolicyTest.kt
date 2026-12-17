package io.acaz.ssync

import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.util.Log
import androidx.media3.exoplayer.ExoPlayer
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Test
import java.util.concurrent.CompletableFuture
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

@androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
class LibraryPolicyTest {
    private val inst get() = InstrumentationRegistry.getInstrumentation()
    private val app get() = inst.targetContext.applicationContext as VaultApp

    @Test fun mediaLoggingDisabled() {
        assertEquals("Media3 diagnostics can include private parser/renderer input", Log.LOG_LEVEL_OFF, Log.getLogLevel())
    }

    @Test fun schedulerInitializationHandler() {
        val handler = app.workManagerConfiguration.initializationExceptionHandler
        assertNotNull("WorkManager would rethrow on its background thread", handler)
        handler!!.accept(android.database.sqlite.SQLiteFullException())
        assertNotNull("owner needs an actionable message", app.transfers.issue.value)
    }

    @Test fun playerStopsAfterGuardRetry() {
        val reads = AtomicInteger(); val evictions = AtomicInteger()
        val core = object : SsyncVault by app.vault {
            override fun evict_cache(bytes_to_free: ULong): ULong { evictions.incrementAndGet(); return 0u }
            override fun open_file(id: String) = object : FileReader {
                override fun size() = 8192uL
                override fun read(offset: ULong, len: UInt): ByteArray { reads.incrementAndGet(); throw SsyncError.NoSpace() }
                override fun read_next(len: UInt): ByteArray = error("expected a range read")
                override fun close() = Unit
            }
        }
        val failure = CompletableFuture<Int>()
        val source = VaultDataSource.Factory(DownloadGuard(core, MemorySettings()), "fixture")
        lateinit var player: ExoPlayer
        inst.runOnMainSync {
            player = ExoPlayer.Builder(app).build().apply {
                addListener(object : Player.Listener {
                    override fun onPlayerError(error: PlaybackException) { failure.complete(mediaError(error)) }
                })
                setMediaSource(source.mediaSource()); prepare()
            }
        }
        try {
            assertEquals(R.string.err_no_space, failure.get(120, TimeUnit.SECONDS))
            assertEquals("reads through the real Media3 loader", 2, reads.get()); assertEquals(1, evictions.get())
        } finally { inst.runOnMainSync { player.release(); source.close() } }
    }
}
