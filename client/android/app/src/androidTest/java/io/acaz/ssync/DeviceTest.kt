package io.acaz.ssync

import android.annotation.SuppressLint
import android.os.Bundle
import android.os.SystemClock
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager.LayoutParams.FLAG_SECURE
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.test.*
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.ui.PlayerView
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test

/** Phases are launched in fresh app processes by device-test.sh (including real kills and a reboot).
 * Interact only with the installed app. The extra observations are read-only, not test backdoors.
 */
@androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
class DeviceTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()
    private val inst get() = InstrumentationRegistry.getInstrumentation()
    private val app get() = inst.targetContext.applicationContext as VaultApp
    private fun arg(name: String) = requireNotNull(InstrumentationRegistry.getArguments().getString(name))
    private fun label(id: Int) = app.getString(id)
    private fun signal(name: String, value: Long) = inst.sendStatus(2, Bundle().apply { putString(name, "$value") })
    private fun exists(m: SemanticsMatcher) = ui.onAllNodes(m).fetchSemanticsNodes().isNotEmpty()
    private fun waitFor(m: SemanticsMatcher) = ui.waitUntil(90_000) { exists(m) }
    private fun shown(s: String) = waitFor(hasText(s))
    private fun tap(s: String) { shown(s); ui.onNodeWithText(s).performClick() }
    private fun click(id: Int) = tap(label(id))
    private fun back() = ui.onNodeWithContentDescription(label(R.string.back)).performClick()
    // Storage's toolbar scrolls with the settings. Bring Back on screen before tapping it.
    private fun storageBack() = ui.onNodeWithContentDescription(label(R.string.back)).performScrollTo().performClick()
    private fun menu(id: Int) { click(R.string.menu); click(id) }
    private fun pull() = ui.onNode(hasScrollAction() and !hasSetTextAction()).performTouchInput { swipeDown() }
    private fun password(s: String) {
        shown(label(R.string.unlock_title)); ui.onNode(hasSetTextAction()).performTextReplacement(s); click(R.string.unlock_action)
    }
    private fun root() { shown(PAGES); shown(PIN); shown(COLD) }
    private fun stamp() = SystemClock.elapsedRealtime()

    @Test fun firstRunAndSync() {
        shown(label(R.string.setup_title))
        val fields = ui.onAllNodes(hasSetTextAction())
        fields[0].performTextReplacement(arg("url")); fields[1].performTextReplacement(arg("token")); fields[2].performTextReplacement("Cedar-phone-730a")
        click(R.string.setup_connect); shown(label(R.string.http_warning))
        // A separate host controller samples the tap before releasing this barrier.
        signal("awaitingHttpApproval", 1)
        ui.waitUntil(60_000) { app.cacheDir.resolve("test-http-approved").delete() }
        click(R.string.ok)
        password("Cedar-incorrect-730a"); shown(label(R.string.err_wrong_password))
        assertTrue(ui.onNode(hasSetTextAction()).fetchSemanticsNode().config[
            androidx.compose.ui.semantics.SemanticsProperties.EditableText].text.isEmpty())
        val start = stamp(); password(arg("password")); root(); signal("syncMs", stamp() - start)
        assertTrue(ui.activity.window.attributes.flags and FLAG_SECURE != 0)
        val keystore = java.security.KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        assertNull(keystore.getKey("ssync_session_wrap", null).encoded)
        // Only a one-way fingerprint leaves the test process. The controller checks logcat for a
        // hex/base64 serialization of this key without ever creating a file containing the key.
        val key = app.vault.export_session_key()
        try {
            val digest = java.security.MessageDigest.getInstance("SHA-256").digest(key)
            inst.sendStatus(2, Bundle().apply { putString("sessionFingerprint", digest.joinToString("") { "%02x".format(it) }) })
        } finally { key.fill(0) }
    }

    @Test fun browseAndSearch() {
        root(); tap(PAGES)
        fun leaf(i: Int) = "Cedar-leaf-" + i.toString().padStart(4, '0') + ".txt"
        fun sort(id: Int, prefix: String, first: Int) {
            click(R.string.sort); tap(prefix + label(id)); shown(leaf(first))
        }
        shown(leaf(0)); sort(R.string.sort_name, "▲ ", 1999)
        sort(R.string.sort_date, "", 1000); sort(R.string.sort_date, "▲ ", 999)
        sort(R.string.sort_size, "", 1999); sort(R.string.sort_size, "▲ ", 0)
        sort(R.string.sort_taken, "", 0); sort(R.string.sort_taken, "▲ ", 0)
        sort(R.string.sort_name, "", 0)
        // Each scroll is to the end of a *loaded* page. Wait for the next page to be composed before advancing.
        for (end in 199..1999 step 200) {
            val folder = ui.onNode(SemanticsMatcher.keyIsDefined(SemanticsActions.ScrollToIndex) and
                !hasAnyDescendant(hasText(label(R.string.home))))
            val before = end - 199
            shown(leaf(before)); folder.performScrollToIndex(end); shown(leaf(end))
            if (end < 1999) {
                // At a page boundary the viewport can stop just before the newly appended items.
                folder.performScrollToIndex(end + 1); shown(leaf(end + 1))
            }
        }
        back(); root(); tap(PIN)
        fun above(a: String, b: String) = ui.onNodeWithText(a).fetchSemanticsNode().boundsInRoot.top <
            ui.onNodeWithText(b).fetchSemanticsNode().boundsInRoot.top
        shown(MOVIE); shown(PHOTO); assertTrue(above(MOVIE, PHOTO))
        click(R.string.sort); click(R.string.sort_taken)
        ui.waitUntil(30_000) { exists(hasText(PHOTO)) && exists(hasText(MOVIE)) && above(PHOTO, MOVIE) }
        click(R.string.sort); tap("▲ " + label(R.string.sort_taken))
        ui.waitUntil(30_000) { exists(hasText(PHOTO)) && exists(hasText(MOVIE)) && above(MOVIE, PHOTO) }
        back(); root(); search()
    }

    private fun search() {
        tap("🔍"); val field = ui.onNode(hasSetTextAction()); field.performTextReplacement("ทะเล")
        shown(PIN); shown(PHOTO)
        val results = ui.onNode(hasScrollAction() and !hasSetTextAction())
        results.onChildren().assertCountEquals(2)
        field.performTextReplacement(BODY); shown(label(R.string.search_empty)); results.onChildren().assertCountEquals(0)
        back()
    }

    private fun View.players(): List<PlayerView> = when (this) {
        is PlayerView -> listOf(this)
        is ViewGroup -> (0 until childCount).flatMap { getChildAt(it).players() }
        else -> emptyList()
    }
    private fun play(online: Boolean) {
        val start = stamp(); tap(MOVIE)
        fun player() = ui.activity.window.decorView.players().singleOrNull()?.player as? ExoPlayer
        ui.waitUntil(90_000) { ui.runOnUiThread { (player()?.videoDecoderCounters?.renderedOutputBufferCount ?: 0) > 0 } }
        signal("frameMs", stamp() - start)
        fun playerView() = ui.activity.window.decorView.players().single()
        ui.runOnUiThread {
            val v = playerView(); v.showController(); assertTrue(v.findViewById<View>(androidx.media3.ui.R.id.exo_play_pause).performClick())
        }
        ui.waitUntil(30_000) { ui.runOnUiThread { player()!!.currentPosition >= 500L } }
        val duration = ui.runOnUiThread { player()!!.duration }; assertTrue(duration >= 99_000)
        ui.runOnUiThread {
            val v = playerView(); v.showController()
            val bar = v.findViewById<View>(androidx.media3.ui.R.id.exo_progress)
            val t = SystemClock.uptimeMillis()
            for (action in listOf(MotionEvent.ACTION_DOWN, MotionEvent.ACTION_UP)) {
                val event = MotionEvent.obtain(t, t, action, bar.width * 0.93f, bar.height * 0.5f, 0)
                try { assertTrue(bar.dispatchTouchEvent(event)) } finally { event.recycle() }
            }
        }
        ui.waitUntil(30_000) { ui.runOnUiThread { player()!!.currentPosition > duration * 0.88 && player()!!.isPlaying } }
        val position = ui.runOnUiThread { player()!!.currentPosition }
        ui.waitUntil(20_000) { ui.runOnUiThread { player()!!.currentPosition > position + 400 } }
        if (online) {
            val cached = app.vault.storage_stats().cache_bytes.toLong()
            signal("streamCacheBytes", cached)
            assertTrue("seek fetched the whole movie", cached in 1 until arg("movieSize").toLong())
        }
        back()
    }

    @Test fun strictImageDecode() {
        // A valid digest does not imply a decodable image. Supply authenticated reader bytes to
        // the same fetcher the viewer uses; exercise the real API 36 decoder (not JVM stubs).
        val out = java.io.ByteArrayOutputStream()
        val bitmap = android.graphics.Bitmap.createBitmap(160, 80, android.graphics.Bitmap.Config.ARGB_8888)
        try { assertTrue(bitmap.compress(android.graphics.Bitmap.CompressFormat.JPEG, 95, out)) } finally { bitmap.recycle() }
        val jpeg = out.toByteArray()
        val exif = byteArrayOf(69,120,105,102,0,0,77,77,0,42,0,0,0,8,0,1,1,18,0,3,0,0,0,1,0,6,0,0,0,0,0,0)
        val largePrefix = java.io.ByteArrayOutputStream().apply {
            write(jpeg, 0, 2); write(byteArrayOf(-1,-31,0,(exif.size+2).toByte())); write(exif)
            repeat(5) { write(byteArrayOf(-1,-2,-1,-1)); write(ByteArray(65533)) }
            write(jpeg, 2, jpeg.size-2)
        }.toByteArray()
        fun decode(bytes: ByteArray): coil3.fetch.ImageFetchResult {
            val v = object : SsyncVault by app.vault {
                override fun open_file(id: String) = object : FileReader {
                    var pos = 0
                    override fun size() = bytes.size.toULong()
                    override fun read_next(len: UInt) = bytes.copyOfRange(pos, minOf(bytes.size, pos+len.toInt())).also { pos += it.size }
                    override fun read(offset: ULong, len: UInt): ByteArray = error("must verify sequentially")
                    override fun close() = Unit
                }
            }
            return kotlinx.coroutines.runBlocking { VaultImageFetcher(v, VaultImage("test", true)).fetch() } as coil3.fetch.ImageFetchResult
        }
        val image = decode(largePrefix).image
        assertEquals(80, image.width); assertEquals(160, image.height)
        val scan = (0 until jpeg.size-1).first { jpeg[it] == (-1).toByte() && jpeg[it+1] == 0xda.toByte() }
        assertThrows(android.graphics.ImageDecoder.DecodeException::class.java) { decode(jpeg.copyOf((scan+jpeg.size)/2)) }
    }
    @Test fun imagesAndVideo() {
        root(); waitFor(hasContentDescription(label(R.string.thumbnail))); tap(COLD)
        waitFor(hasContentDescription(COLD)); back(); tap(PIN)
        waitFor(hasContentDescription(label(R.string.thumbnail))); tap(PHOTO); waitFor(hasContentDescription(PHOTO)); back(); play(true)
    }

    @Test fun noChangeSyncKeepsCurrentPlayback() {
        root(); tap(PIN); tap(MOVIE)
        fun current() = ui.activity.window.decorView.players().singleOrNull()?.player as? ExoPlayer
        ui.waitUntil(90_000) { ui.runOnUiThread { (current()?.videoDecoderCounters?.renderedOutputBufferCount ?: 0) > 0 } }
        ui.runOnUiThread { current()!!.apply { seekTo(30_000); play() } }
        ui.waitUntil(90_000) { ui.runOnUiThread { current()!!.currentPosition >= 30_500 && current()!!.isPlaying } }
        assertFalse(app.vault.sync_now().changed)
        // Wait for the refreshed viewer to settle before inspecting its playable frame.
        ui.waitForIdle()
        ui.waitUntil(90_000) { ui.runOnUiThread { (current()?.videoDecoderCounters?.renderedOutputBufferCount ?: 0) > 0 } }
        ui.runOnUiThread {
            val p = current()!!
            assertTrue("no-change sync rewound or paused playback: ${p.currentPosition}ms playing=${p.isPlaying}",
                p.currentPosition >= 30_500 && p.playWhenReady)
        }
    }

    @Test fun labeledPlayback() {
        root(); tap("Cedar-labeled-730a.mkv")
        ui.waitUntil(90_000) { ui.runOnUiThread {
            val player = ui.activity.window.decorView.players().singleOrNull()?.player as? ExoPlayer
            (player?.videoDecoderCounters?.renderedOutputBufferCount ?: 0) > 0 &&
                player!!.currentTracks.groups.any { group -> (0 until group.length).any {
                    group.getTrackFormat(it).label == "PrivateTrackLabelCedar730a"
                } }
        } }
        ui.runOnUiThread { ui.activity.window.decorView.players().single().player!!.play() }
        ui.waitUntil(90_000) { ui.runOnUiThread {
            val p = ui.activity.window.decorView.players().single().player!!
            p.currentPosition > 0 && p.currentCues.cues.any { it.text.toString() == "PrivateSubtitleCedar730a" }
        } }
    }

    @Test fun pinWhileRunning() {
        root(); signal("ownedPid", android.os.Process.myPid().toLong())
        // This AVD can route 10.0.2.2 over emulated LTE. Opt in exactly as a user would;
        // never relax the shipped default or bypass WorkManager's actual network constraint.
        menu(R.string.menu_storage)
        val mobile = ui.onNode(isToggleable() and hasContentDescription(label(R.string.settings_mobile)))
        mobile.performScrollTo(); mobile.assertIsOff(); mobile.performClick(); mobile.assertIsOn()
        storageBack(); shown(PIN)
        ui.onNodeWithText(PIN).performTouchInput { longClick() }; click(R.string.pin)
        // Host stops this process only once the real server has served several complete chunks.
        menu(R.string.menu_offline); shown(PIN)
        val wm = androidx.work.WorkManager.getInstance(app)
        var running: androidx.work.WorkInfo? = null
        ui.waitUntil(90_000) {
            running = wm.getWorkInfosForUniqueWork(Jobs.PINS).get().firstOrNull { it.state == androidx.work.WorkInfo.State.RUNNING }
            running != null
        }
        inst.sendStatus(2, Bundle().apply { putString("pinJob", running!!.id.toString()) })
        shown(completed())
    }
    private fun completed() = app.getString(R.string.offline_files, 4, 4)

    @Test fun resumePin() {
        signal("ownedPid", android.os.Process.myPid().toLong()); root(); menu(R.string.menu_offline)
        shown(PIN)
        // Force-stop + SIGKILL can put the unique job into WorkManager backoff.
        // Wait for the actual automatic download, then check that Offline reflects it.
        ui.waitUntil(270_000) { app.vault.list_pins(0u, 1000u).singleOrNull()?.let { it.local_file_count == 4uL } == true }
        shown(completed()) // no click on Download now
    }

    @Test fun clearCache() {
        root()
        val v = app.vault
        val pinnedPhoto = v.search(PHOTO, 0u, 1u).single()
        val coldPhoto = v.search(COLD, 0u, 1u).single()
        assertNotNull(v.thumbnail(coldPhoto.id)); val pinnedThumb = requireNotNull(v.thumbnail(pinnedPhoto.id))
        // Seed both thumbnails before Storage samples the local cache totals.
        menu(R.string.menu_storage)
        val before = v.storage_stats()
        signal("cacheBytesBeforeClear", before.cache_bytes.toLong())
        signal("pinnedBytesBeforeClear", before.pinned_bytes.toLong())
        assertTrue("cache_bytes=${before.cache_bytes}", before.cache_bytes > 0u)
        val expectedPinned = arg("pinnedContentBytes").toULong()
        signal("expectedPinnedContentBytes", expectedPinned.toLong())
        assertTrue("fixture must contain protected content", expectedPinned > 0u)
        assertEquals("physical pinned content must match the authenticated fixture", expectedPinned, before.pinned_bytes)
        fun checkStorage(s: StorageStats) {
            val blobs = app.noBackupFilesDir.resolve("vault-cache/blobs").walk().filter { it.isFile }.sumOf { it.length() }
            val index = app.filesDir.resolve("vault").listFiles()!!.filter { it.name.startsWith("store.db") }.sumOf { it.length() }
            assertEquals(blobs, (s.cache_bytes + s.pinned_bytes + s.thumb_bytes).toLong())
            assertEquals(index, s.index_bytes.toLong())
            for (bytes in listOf(s.cache_bytes, s.pinned_bytes, s.thumb_bytes, s.index_bytes)) shown(formatBytes(bytes.toLong()))
        }
        checkStorage(before)
        ui.onNodeWithText(label(R.string.storage_clear_cache)).performScrollTo().performClick()
        ui.waitUntil(90_000) { v.storage_stats().cache_bytes == 0uL }
        val after = v.storage_stats(); assertEquals(0uL, after.cache_bytes); assertEquals(before.pinned_bytes, after.pinned_bytes)
        // The screen reports the actual released bytes, including any unpinned thumbnails.
        val freed = before.cache_bytes + before.thumb_bytes - after.thumb_bytes
        shown(app.getString(R.string.storage_cleared, formatBytes(freed.toLong())))
        checkStorage(after); signal("pinnedBytes", after.pinned_bytes.toLong())
        // Force misses to fail before GET (no refetch allowed); hits must not evict or pause.
        // This AVD's data partition can exceed even the largest preset. Use the actual
        // storage-settings action; leave zero admissible bytes without filling the host disk.
        val reserve = Long.MAX_VALUE
        kotlinx.coroutines.runBlocking { StorageViewModel(v, app.settings, app::freeSpace).setMinFree(reserve) }
        assertEquals(reserve, app.settings.minFreeBytes)
        assertTrue(app.freeSpace() < reserve)
        assertArrayEquals(pinnedThumb, v.thumbnail(pinnedPhoto.id))
        assertThrows(SsyncError.NoSpace::class.java) { v.thumbnail(coldPhoto.id) }
        // Keep the device setting for the offline cold-start/restore phase.
    }

    /** Cold Activity, no server, WorkManager DB path obstructed before the process starts. */
    @Test fun schedulerInitializationFailure() {
        assertTrue("phase did not make the WorkManager database unavailable",
            app.noBackupFilesDir.resolve("androidx.work.workdb").isDirectory)
        root()
        ui.waitUntil(90_000) { app.schedulerUnavailable.value }
        // Don't count a transient global (click-to-dismiss) banner as an explanation on either control.
        val explanation = hasText(label(R.string.scheduler_unavailable)) and !hasClickAction()
        ui.onNodeWithText(COLD).performTouchInput { longClick() }
        ui.onNodeWithText(label(R.string.pin)).assertIsNotEnabled()
        waitFor(explanation); inst.sendKeyDownUpSync(android.view.KeyEvent.KEYCODE_BACK)
        menu(R.string.menu_offline)
        ui.onNodeWithText(label(R.string.offline_download_now)).assertIsNotEnabled()
        waitFor(explanation); back()
        tap(PIN); tap(PHOTO); waitFor(hasContentDescription(PHOTO))
    }

    @Test fun offlineAfterReboot() {
        root(); search(); assertEquals(Long.MAX_VALUE, app.settings.minFreeBytes)
        // No server during this entire phase. Exercise the installed async DB-failure
        // handler, then navigate Offline and play the actual local files without WM.
        app.workManagerConfiguration.initializationExceptionHandler!!.accept(android.database.sqlite.SQLiteFullException())
        click(R.string.scheduler_unavailable) // Dismiss the transient failure. Controls must still explain it.
        menu(R.string.menu_offline); shown(completed())
        ui.onNodeWithText(label(R.string.offline_download_now)).assertIsNotEnabled()
        shown(label(R.string.scheduler_unavailable)); back()
        ui.onNodeWithText(COLD).performTouchInput { longClick() }
        ui.onNodeWithText(label(R.string.pin)).assertIsNotEnabled()
        shown(label(R.string.scheduler_unavailable)); inst.sendKeyDownUpSync(android.view.KeyEvent.KEYCODE_BACK)
        val cold = app.vault.search(COLD, 0u, 1u).single()
        assertThrows(SsyncError.NoSpace::class.java) { app.vault.thumbnail(cold.id) }
        tap(PIN); waitFor(hasContentDescription(label(R.string.thumbnail))); tap(PHOTO); waitFor(hasContentDescription(PHOTO)); back(); play(false)
        back(); menu(R.string.menu_storage)
        ui.onNode(isToggleable() and hasContentDescription(label(R.string.settings_mobile)))
            .performScrollTo().assertIsNotEnabled()
        ui.onNodeWithText(label(R.string.scheduler_unavailable)).performScrollTo().assertIsDisplayed()
        ui.onNodeWithText(formatBytes(DEFAULT_MIN_FREE)).performScrollTo().performClick()
        ui.waitUntil(30_000) { app.settings.minFreeBytes == DEFAULT_MIN_FREE }
        storageBack(); tap(COLD); shown(label(R.string.offline_unavailable))
    }

    @Test fun interruptSync() {
        root(); signal("ownedPid", android.os.Process.myPid().toLong()); pull(); shown(DELTA)
    }
    private fun lock() {
        menu(R.string.menu_lock); shown(label(R.string.unlock_title))
        assertTrue(app.getSharedPreferences("session", 0).all.isEmpty())
        assertFalse(java.security.KeyStore.getInstance("AndroidKeyStore").apply { load(null) }.containsAlias("ssync_session_wrap"))
    }
    @Test fun lockAcrossWindows() {
        root(); tap(COLD); waitFor(hasContentDescription(COLD))
        val other = androidx.test.core.app.ActivityScenario.launch<MainActivity>(android.content.Intent(app, MainActivity::class.java)
            .addFlags(android.content.Intent.FLAG_ACTIVITY_NEW_TASK or android.content.Intent.FLAG_ACTIVITY_MULTIPLE_TASK))
        try {
            shown(PAGES); click(R.string.menu); click(R.string.menu_lock)
            shown(label(R.string.unlock_title))
        } finally { other.close() }
        shown(label(R.string.unlock_title)); assertFalse(exists(hasContentDescription(COLD)))
        password(arg("password")); root()
    }

    @Test fun offlineManyPins() {
        root(); val v = app.vault; val dir = v.search(PAGES, 0u, 1u).single()
        val rows = v.list_children(dir.id, SortKey.Name, false, 0u, 410u)
        try {
            rows.forEach { v.set_pinned(it.id, true) }
            menu(R.string.menu_offline); shown(rows.first().display_name)
            val list = ui.onNode(hasScrollAction())
            list.performScrollToIndex(409)
            // Placeholders at the bottom can fit more rows than the loaded progress cards.
            // Wait for the distant window before scrolling to the exact final card.
            ui.waitUntil(90_000) { (400..409).any { exists(hasText(rows[it].display_name)) } }
            list.performScrollToIndex(409); shown(rows.last().display_name)
            ui.onNode(hasScrollAction()).performScrollToIndex(0); shown(rows.first().display_name)
        } finally { rows.forEach { v.set_pinned(it.id, false) } }
    }
    @Test fun explicitLock() { root(); lock() }

    @Test fun passwordRequiredAfterRestart() {
        shown(label(R.string.unlock_title))
        password(arg("password")); root(); lock(); password(arg("password")); root()
    }

    @Test fun syncNewHeaderAndLock() {
        root(); pull(); shown(DELTA)
        // DELTA could already have arrived on a foreground sync. Wait for the actual
        // refreshed header rather than racing the network and locking a still-busy vault.
        ui.waitUntil(90_000) {
            java.security.MessageDigest.getInstance("SHA-256").digest(app.filesDir.resolve("vault/header").readBytes())
                .joinToString("") { "%02x".format(it) } == arg("headerSha")
        }
        lock()
    }

    @Test fun lockedAfterRestart() {
        fun accepts(pw: String): Boolean {
            password(pw)
            ui.waitUntil(90_000) { exists(hasText(PAGES)) || exists(hasText(label(R.string.err_wrong_password))) }
            return exists(hasText(PAGES))
        }
        val old = accepts(arg("password"))
        if (old) lock() // still test the replacement password, even when the old one incorrectly worked
        val new = accepts(arg("newPassword"))
        assertTrue("After passwd + sync: old accepted=$old, replacement accepted=$new", !old && new)
        root(); shown(DELTA); lock(); password(arg("newPassword")); root()
    }
    private fun checkJobs() {
        val file = app.noBackupFilesDir.resolve("androidx.work.workdb")
        android.database.sqlite.SQLiteDatabase.openDatabase(file.path, null, android.database.sqlite.SQLiteDatabase.OPEN_READONLY).use { db ->
            val classes = setOf(SyncWorker::class.java.name, PinDownloadWorker::class.java.name)
            db.rawQuery("SELECT worker_class_name,input FROM workspec", null).use { c ->
                assertTrue(c.count > 0)
                while (c.moveToNext()) {
                    assertTrue(c.getString(0) in classes)
                    assertTrue(androidx.work.Data.fromByteArray(c.getBlob(1)).keyValueMap.isEmpty())
                }
            }
            for ((table, column, allowed) in listOf(Triple("worktag", "tag", classes), Triple("workname", "name", setOf(Jobs.PINS, Jobs.SYNC)))) {
                db.rawQuery("SELECT DISTINCT $column FROM $table", null).use { c ->
                    while (c.moveToNext()) assertTrue("unexpected work metadata", c.getString(0) in allowed)
                }
            }
        }
    }

    @Test fun shareEndsAtLock() {
        root()
        val received = java.util.concurrent.CompletableFuture<android.net.Uri>()
        val monitor = object : android.app.Instrumentation.ActivityMonitor() {
            override fun onStartActivity(intent: android.content.Intent): android.app.Instrumentation.ActivityResult? {
                if (intent.action != android.content.Intent.ACTION_CHOOSER) return null
                @Suppress("DEPRECATION") val send = intent.getParcelableExtra<android.content.Intent>(android.content.Intent.EXTRA_INTENT)!!
                assertTrue(send.flags and android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION != 0)
                val forbidden = android.content.Intent.FLAG_GRANT_WRITE_URI_PERMISSION or android.content.Intent.FLAG_GRANT_PREFIX_URI_PERMISSION or android.content.Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION
                assertEquals(0, (send.flags or intent.flags) and forbidden)
                assertEquals(1, send.clipData!!.itemCount)
                val ticket = requireNotNull(send.clipData!!.getItemAt(0).uri)
                @Suppress("DEPRECATION") assertEquals(ticket, send.getParcelableExtra<android.net.Uri>(android.content.Intent.EXTRA_STREAM))
                received.complete(ticket)
                return android.app.Instrumentation.ActivityResult(android.app.Activity.RESULT_CANCELED, null)
            }
        }
        inst.addMonitor(monitor)
        try {
            ui.onNodeWithText(COLD).performTouchInput { longClick() }; click(R.string.share)
            // Drive Compose frames while the verified pass runs and the chooser is launched.
            ui.waitUntil(90_000) {
                if (exists(hasText(label(R.string.ok)))) throw AssertionError("App reported a share error")
                received.isDone
            }
            val uri = received.get()
            assertTrue(uri.pathSegments.single().matches(Regex("[a-f0-9-]{36}")))
            val resolver = app.contentResolver
            resolver.query(uri, null, null, null, null)!!.use { c -> assertTrue(c.moveToFirst()); assertEquals(COLD, c.getString(0)) }
            assertEquals(255, resolver.openInputStream(uri)!!.use { it.read() })
            fun recipient(method: String, target: android.net.Uri = uri, offset: Long = 0): Boolean {
                val reply = requireNotNull(resolver.call(android.net.Uri.parse("content://io.acaz.ssync.test.recipient"),
                    method, target.toString(), Bundle().apply { putLong("offset", offset) }))
                assertNotEquals(android.os.Process.myUid(), reply.getInt("uid"))
                return reply.getBoolean("ok")
            }
            assertFalse(recipient("open"))
            app.grantUriPermission("io.acaz.ssync.test", uri, android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION)
            assertTrue(recipient("open")); assertFalse(recipient("write")); assertTrue(recipient("seek", offset = 1024L))
            val other = VaultProvider.uri(app, app.tickets.issue(app.vault.search(PHOTO, 0u, 1u).single()))
            resolver.openInputStream(other)!!.use { assertTrue(it.read() >= 0) }
            assertFalse(recipient("open", other))
            assertTrue(recipient("open")) // hold an untouched descriptor across Lock
            lock(); assertFalse(recipient("seek", offset = 20000L)); assertFalse(recipient("open")); recipient("close")
            assertNull(resolver.getType(uri)); password(arg("newPassword")); root()
            assertNull(resolver.query(uri, null, null, null, null))
            assertThrows(java.io.FileNotFoundException::class.java) { resolver.openFileDescriptor(uri, "r")?.close() }
            // Leave a *live* ticket (no Lock) for the independent cold-process check.
            val live = VaultProvider.uri(app, app.tickets.issue(app.vault.search(COLD, 0u, 1u).single()))
            app.grantUriPermission("io.acaz.ssync.test", live, android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION)
            assertTrue(recipient("open", live)); assertTrue(recipient("seek", live, 512)); assertTrue(recipient("remember", live))
        } finally { inst.removeMonitor(monitor) }
    }

    @Test fun backgroundShareFailure() {
        root()
        val dest = android.net.Uri.parse("content://io.acaz.ssync.test.recipient")
        val uri = VaultProvider.uri(app, app.tickets.issue(app.vault.search(COLD, 0u, 1u).single()))
        app.grantUriPermission("io.acaz.ssync.test", uri, android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION)
        val resolver = app.contentResolver
        assertTrue(resolver.call(dest, "open", uri.toString(), null)!!.getBoolean("ok"))
        // The consumer holds a verified version. Force a miss on its first range read while
        // no owner screen is STARTED, then deliver a later, unrelated scheduler message.
        ui.activityRule.scenario.moveToState(androidx.lifecycle.Lifecycle.State.CREATED)
        val storage = StorageViewModel(app.vault, app.settings, app::freeSpace)
        val previous = app.settings.minFreeBytes
        try {
            kotlinx.coroutines.runBlocking { storage.setMinFree(Long.MAX_VALUE) }; app.vault.clear_cache()
            assertFalse(resolver.call(dest, "seek", uri.toString(), Bundle().apply { putLong("offset", 1024) })!!.getBoolean("ok"))
            Jobs.report(app, TransferIssue(R.string.err_unauthorized))
        } finally {
            resolver.call(dest, "close", uri.toString(), null)
            kotlinx.coroutines.runBlocking { storage.setMinFree(previous) }
        }
    }

    @Test fun unreadShareFailureAfterRestart() {
        root(); click(R.string.err_no_space)
        ui.waitUntil(30_000) { !exists(hasText(label(R.string.err_no_space))) }
    }

    @Test fun deniedPinPromotion() {
        root()
        val config = app.workManagerConfiguration
        @SuppressLint("RestrictedApi")
        val params = androidx.work.WorkerParameters(java.util.UUID.randomUUID(), androidx.work.Data.EMPTY,
            emptyList(), androidx.work.WorkerParameters.RuntimeExtras(), 0, 0, config.executor,
            kotlinx.coroutines.Dispatchers.IO, androidx.work.impl.utils.taskexecutor.WorkManagerTaskExecutor(config.taskExecutor),
            config.workerFactory, { _, _, _ -> error("unexpected progress") },
            { _, _, _ -> throw android.app.ForegroundServiceStartNotAllowedException("system denied start") })
        val pending = app.vault.search("Cedar-leaf-1998", 0u, 1u).single()
        val mobile = app.settings.allowMobileData
        try {
            ui.activityRule.scenario.moveToState(androidx.lifecycle.Lifecycle.State.CREATED)
            app.settings.allowMobileData = true
            app.vault.set_pinned(pending.id, true)
            assertNotEquals(LocalState.Full, app.vault.get_node(pending.id).local)
            kotlinx.coroutines.runBlocking { PinDownloadWorker(app, params).doWork() }
            assertEquals(R.string.pin_deferred, app.transfers.issue.value?.message)
            ui.activityRule.scenario.moveToState(androidx.lifecycle.Lifecycle.State.RESUMED)
            shown(label(R.string.pin_deferred))
            ui.waitUntil(120_000) { app.vault.get_node(pending.id).local == LocalState.Full }
        } finally { app.vault.set_pinned(pending.id, false); app.settings.allowMobileData = mobile }
    }

    @Test fun shareAfterRestart() {
        root()
        val recipient = android.net.Uri.parse("content://io.acaz.ssync.test.recipient")
        val authority = "content://io.acaz.ssync.files"
        val remembered = app.contentResolver.call(recipient, "remembered", authority, null)!!
        val old = android.net.Uri.parse(requireNotNull(remembered.getString("uri")))
        assertEquals("io.acaz.ssync.files", old.authority)
        assertTrue(old.pathSegments.single().matches(Regex("[a-f0-9-]{36}")))
        app.grantUriPermission("io.acaz.ssync.test", old, android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION)
        val reply = app.contentResolver.call(recipient, "reopenAfterRestart", authority, null)!!
        assertNotEquals(android.os.Process.myUid(), reply.getInt("uid"))
        assertTrue("framework denied access before the provider was tested", reply.getBoolean("hadReadPermission"))
        assertTrue("recipient must have remembered a working grant that now fails", reply.getBoolean("ok"))
    }

    @Test fun missingPinDoesNotBlockOthers() {
        root(); menu(R.string.menu_offline); shown(PIN)
        shown(app.getString(R.string.offline_files, 5, 6)); shown(app.getString(R.string.failed_files, 1L))
        val folder = app.vault.search(PIN, 0u, 1u).single()
        val children = app.vault.list_children(folder.id, SortKey.Name, false, 0u, 100u)
        assertEquals(LocalState.Full, children.single { it.name == "Cedar-present-730a.txt" }.local)
        assertEquals(LocalState.None, children.single { it.name == "Cedar-missing-730a.txt" }.local)
    }

    @Test fun changeTokenKeepsPins() {
        root(); shown(label(R.string.err_unauthorized)); val before = app.vault.storage_stats().pinned_bytes
        assertTrue(before > 0u); menu(R.string.menu_storage)
        ui.onNodeWithText(label(R.string.change_server)).performScrollTo().performClick()
        shown(label(R.string.setup_title)); val fields = ui.onAllNodes(hasSetTextAction())
        fields[0].performTextReplacement(arg("url")); fields[1].performTextReplacement(arg("newToken"))
        fields[2].performTextReplacement("Cedar-phone-730a"); click(R.string.setup_connect); click(R.string.ok)
        shown(label(R.string.storage_title)); storageBack(); pull(); shown("Cedar-token-730a.txt")
        assertEquals(before, app.vault.storage_stats().pinned_bytes)
        checkJobs(); menu(R.string.menu_offline); shown(PIN); shown(app.getString(R.string.offline_files, 5, 6))
    }
    @Test fun forgetConfirmationListsOutstandingDownloadNotice() {
        root()
        // A deferred download is a transfer notice, not an entry in the shared-read inbox.
        val warning = R.string.pin_deferred
        Jobs.report(app, TransferIssue(warning))
        val nm = app.getSystemService(android.app.NotificationManager::class.java)
        fun pending() = nm.activeNotifications.any {
            it.id == 3 && it.notification.extras.getCharSequence(android.app.Notification.EXTRA_TEXT)?.toString() == label(warning)
        }
        ui.waitUntil(30_000) { pending() }
        lock(); click(R.string.reset_title); shown(label(R.string.reset_message))
        assertTrue("transfer notice is still active before Forget", pending())
        ui.onNodeWithText(label(warning)).assertExists("Forget would remove this notification but did not list it")
    }

    @Test fun forgetDoesNotEraseANoticePublishedBetweenApprovalAndReset() {
        root(); lock(); click(R.string.reset_title); shown(label(R.string.reset_message))
        val warning = R.string.pin_deferred
        val nm = app.getSystemService(android.app.NotificationManager::class.java)
        fun posted() = nm.activeNotifications.any { it.id == Jobs.ISSUE &&
            it.notification.extras.getCharSequence(android.app.Notification.EXTRA_TEXT) == label(warning) }
        val old = app.installation
        assertFalse(posted())
        assertFalse(exists(hasText(label(warning))))
        var accepted = false
        synchronized(app.gate) {
            // Delay admission to the synchronized gate, not the Compose main thread or the notifier.
            click(R.string.ok)
            ui.waitUntil(30_000) { !exists(hasText(label(R.string.reset_message))) }
            old.publish { Jobs.report(app, TransferIssue(warning)); accepted = true }
            if (accepted) ui.waitUntil(30_000) { posted() }
        }
        ui.waitUntil(30_000) { app.gate.state.value == VaultState.NotConfigured || exists(hasText(label(warning))) }
        assertFalse("Forget erased a live transfer warning absent from the owner's confirmation",
            accepted && app.gate.state.value == VaultState.NotConfigured && !posted())
    }

    @Test fun forgetClearsInstallationNotices() {
        root()
        val issue = ShareIssue.Corrupt
        assertTrue(app.shareInbox.record(issue.message))
        Jobs.notifyIssue(app, TransferIssue(issue.message), issue.message)
        val nm = app.getSystemService(android.app.NotificationManager::class.java)
        ui.waitUntil(30_000) { nm.activeNotifications.any { it.id == issue.message } }
        lock(); click(R.string.reset_title); shown(label(R.string.reset_message)); shown(label(issue.message))
        click(R.string.cancel)
        assertTrue(issue in app.shareInbox.pending.value)
        assertTrue(nm.activeNotifications.any { it.id == issue.message })
        click(R.string.reset_title); click(R.string.ok)
        ui.waitUntil(30_000) { app.gate.state.value == VaultState.NotConfigured }
        shown(label(R.string.setup_title))
        assertTrue("forget retained an unread share error", app.shareInbox.pending.value.isEmpty())
        assertTrue("forget retained a durable share error", ShareInbox(app).pending.value.isEmpty())
        ui.waitUntil(30_000) { nm.activeNotifications.isEmpty() }
    }

    companion object {
        const val PAGES = "Cedar-pages-730a"; const val PIN = "อัลบั้มทะเล-730a"; const val COLD = "Cedar-cold-730a.jpg"
        const val PHOTO = "ภาพทะเล-730a.jpg"; const val MOVIE = "Cedar-motion-730a.mp4"; const val BODY = "HiddenMarzipan730a"
        const val DELTA = "Cedar-interrupt-730a.txt"
    }
}
