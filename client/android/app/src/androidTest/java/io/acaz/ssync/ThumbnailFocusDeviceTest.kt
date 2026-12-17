package io.acaz.ssync

import android.graphics.Bitmap
import android.os.Bundle
import android.os.StatFs
import androidx.activity.compose.setContent
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.lifecycle.ViewModelStore
import androidx.lifecycle.ViewModelStoreOwner
import androidx.lifecycle.viewmodel.compose.LocalViewModelStoreOwner
import androidx.navigation.compose.NavHost
import androidx.navigation.compose.composable
import androidx.navigation.compose.rememberNavController
import androidx.test.platform.app.InstrumentationRegistry
import java.io.ByteArrayOutputStream
import java.io.Closeable
import java.io.DataInputStream
import java.io.File
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.SocketException
import java.net.URI
import java.security.MessageDigest
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import kotlin.random.Random

class ThumbnailFocusDeviceTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()

    @Test fun browserSwitchPrioritizesLargeThumbnailsAndDrainsSmallOnes() {
        val inst = InstrumentationRegistry.getInstrumentation()
        val args = InstrumentationRegistry.getArguments()
        val url = requireNotNull(args.getString("url"))
        val token = requireNotNull(args.getString("token"))
        val app = inst.targetContext.applicationContext as VaultApp
        val temp = kotlin.io.path.createTempDirectory(app.cacheDir.toPath(), "thumb-focus-").toFile()
        fun open(name: String) = SsyncVault.open(File(temp, "$name-data").path, File(temp, "$name-cache").path)
        val writer = open("writer")
        val reader = open("reader")
        val store = object : ViewModelStoreOwner { override val viewModelStore = ViewModelStore() }
        try {
            writer.createVault(url, token, "thumb-writer", "thumb-test-password")
            val a = writer.createFolder(ROOT_ID, "Thumb focus small")
            val b = writer.createFolder(ROOT_ID, "Thumb focus large")
            val small = List(6) { upload(writer, a, it, 24) }
            val large = List(4) { upload(writer, b, it, 512) }
            ThumbnailWireGate(url).use { wire ->
                reader.configure(wire.readerUrl, token, "thumb-reader")
                reader.unlock_with_password("thumb-test-password")
                reader.sync_now()
                val fixtureSizes = (small + large).map { checkNotNull(writer.thumbnail(it.id)).size }
                val acceptedLargeViewport = AtomicBoolean(false)
                val demotedFinished = AtomicBoolean(false)
                val largeIds = large.map { it.id }.toSet()
                val lastSmallIds = small.takeLast(2).map { it.id }.toSet()
                val revisions = CopyOnWriteArrayList<Pair<String?, Int>>()
                val steps = CopyOnWriteArrayList<String>()
                val byStep = CopyOnWriteArrayList<List<Triple<String, ULong, ByteArray>>>()
                val liveRevisions = CopyOnWriteArrayList<Pair<String?, ULong>>()
                val observed = object : SsyncVault by reader {
                    override fun replaceFocus(owner: String, revision: ULong, folder: String?, thumbnails: List<String>): Boolean =
                        reader.replaceFocus(owner, revision, folder, thumbnails).also { accepted ->
                            if (accepted) {
                                revisions += folder to thumbnails.size
                                liveRevisions += folder to revision
                            }
                            if (accepted && folder == b.id && thumbnails.toSet() == largeIds) {
                                acceptedLargeViewport.set(true)
                            }
                        }
                    override fun thumbnailStepBudgeted(owner: String, maxBytes: ULong): List<FocusedThumbnail> = try {
                        reader.thumbnailStepBudgeted(owner, maxBytes).also { results ->
                            steps += results.size.toString()
                            byStep += results.mapNotNull { r -> r.bytes?.let { Triple(r.id, r.revision, it) } }
                            if (results.map { it.id }.containsAll(lastSmallIds)) demotedFinished.set(true)
                        }
                    } catch (e: SsyncError) {
                        steps += e.javaClass.simpleName
                        throw e
                    }
                }
                val window = Window(10_002L, app.Readers(observed))
                val appVm = AppViewModel(app.gate)
                lateinit var nav: androidx.navigation.NavHostController
                ui.runOnUiThread {
                    ui.activity.setContent {
                        CompositionLocalProvider(LocalViewModelStoreOwner provides store, LocalWindow provides window) {
                            MaterialTheme {
                                nav = rememberNavController()
                                val thumbs = rememberBrowserThumbnails(app, nav)
                                NavHost(nav, startDestination = Routes.browser(ROOT_ID)) {
                                    composable(Routes.BROWSER) { entry ->
                                        BrowserScreen(app, appVm, nav, checkNotNull(entry.arguments?.getString("id")), entry, thumbs)
                                    }
                                }
                            }
                        }
                    }
                }
                ui.onNodeWithText(a.display_name).performClick()
                ui.waitUntil("first small batch", 20_000) { wire.hasBatch || wire.failed }
                check(wire.hasBatch) { "revisions=$revisions; steps=$steps; reads=${wire.reads}" }
                val first = checkNotNull(app.browserFocus.selection.value)
                assertEquals(a.id, first.folder)
                ui.runOnUiThread { nav.navigate(Routes.browser(b.id)) }
                ui.waitUntil(20_000) { acceptedLargeViewport.get() && app.browserFocus.selection.value?.folder == b.id }
                assertEquals(first.owner, app.browserFocus.selection.value?.owner)
                val thumb = app.getString(R.string.thumbnail)
                wire.resume()
                ui.waitUntil(20_000) { ui.onAllNodesWithContentDescription(thumb).fetchSemanticsNodes().size == large.size }
                ui.waitUntil("demoted thumbnail window complete", 20_000) { demotedFinished.get() || wire.failed }
                val expected = listOf(4 to false, 4 to true, 2 to false)
                assertEquals(expected, wire.reads.toList())
                (small + large).forEach { file -> reader.thumbnail(file.id)?.fill(0) ?: fail(file.display_name) }
                assertEquals(expected, wire.reads.toList())
                // Results dispatched before the switch retain their older revision; hosts compare
                // owner AND revision before displaying, and stale bytes are zeroed, never shown.
                val windows = byStep.filter { it.isNotEmpty() }
                val firstWindow = windows.first()
                val demoted = windows.first { step -> step.map { it.first }.containsAll(lastSmallIds) }
                val largeWindow = windows.first { step -> step.map { it.first }.containsAll(largeIds) }
                val revFirst = firstWindow.first().second
                val revLive = largeWindow.first().second
                assertTrue("stale results retain their dispatch revision",
                    revFirst < revLive && firstWindow.all { it.second == revFirst })
                assertTrue("the demoted drain runs at the live revision",
                    largeWindow.all { it.second == revLive } && demoted.all { it.second == revLive })
                ui.waitUntil("stale results zeroed", 20_000) {
                    (firstWindow + demoted).all { t -> t.third.all { it == 0.toByte() } }
                }
                inst.sendStatus(2, Bundle().apply {
                    putString("thumbnailWire", wire.verifyBodies(listOf(4, 4, 2), fixtureSizes))
                    putString("thumbnailStale",
                        "retained:${firstWindow.size}@rev$revFirst demoted-dropped:${demoted.size}@rev${demoted.first().second} " +
                            "zeroed:${firstWindow.size + demoted.size} windows:" +
                            windows.joinToString(",") { w -> "${w.size}@rev${w.first().second}" } + " steps:$steps")
                })
            }
        } finally {
            ui.runOnUiThread {
                ui.activity.setContent {}
                store.viewModelStore.clear()
            }
            reader.lock()
            writer.lock()
            temp.deleteRecursively()
        }
    }

    @Test fun budgetedGridDrainsInOneOrTwoBatches() {
        val inst = InstrumentationRegistry.getInstrumentation()
        val args = InstrumentationRegistry.getArguments()
        val url = requireNotNull(args.getString("url"))
        val token = requireNotNull(args.getString("token"))
        val app = inst.targetContext.applicationContext as VaultApp
        val temp = kotlin.io.path.createTempDirectory(app.cacheDir.toPath(), "thumb-budget-").toFile()
        fun open(name: String) = SsyncVault.open(File(temp, "$name-data").path, File(temp, "$name-cache").path)
        val writer = open("writer")
        val reader = open("reader")
        try {
            writer.createVault(url, token, "thumb-budget-writer", "thumb-test-password")
            val grid = writer.createFolder(ROOT_ID, "Budgeted grid")
            val switched = writer.createFolder(ROOT_ID, "Budgeted switch")
            val cold = writer.createFolder(ROOT_ID, "Budgeted cold")
            val uploaded = List(96) { uploadThumb(writer, grid, it, 24) }
            val fixtureSizes = uploaded.map { checkNotNull(writer.thumbnail(it.first.id)).size }
            val expected = uploaded.associate { (node, digest) -> node.id to digest }
            ThumbnailWireGate(url, blockFirstBatch = false).use { wire ->
                reader.configure(wire.readerUrl, token, "thumb-budget-reader")
                reader.unlock_with_password("thumb-test-password")
                reader.sync_now()
                val owner = reader.beginFocus()
                val delivered = CopyOnWriteArrayList<ByteArray>()
                val hashes = CopyOnWriteArrayList<Pair<String, String>>()
                val revisions = CopyOnWriteArrayList<ULong>()
                val steps = CopyOnWriteArrayList<Int>()
                val observed = object : SsyncVault by reader {
                    override fun thumbnailStepBudgeted(owner: String, maxBytes: ULong): List<FocusedThumbnail> =
                        reader.thumbnailStepBudgeted(owner, maxBytes).also { results ->
                            steps += results.size
                            results.forEach { r ->
                                revisions += r.revision
                                assertFalse("failed result for ${r.id}", r.failed)
                                val bytes = checkNotNull(r.bytes) { "no thumbnail bytes for ${r.id}" }
                                hashes += r.id to sha256(bytes)
                                delivered += bytes
                            }
                        }
                }
                try {
                    FocusedThumbnailStore.beginLease(observed, owner)
                    val ids = uploaded.map { it.first.id }
                    FocusedThumbnailStore.beginRevision(observed, owner, 1uL, ids)
                    check(observed.replaceFocus(owner, 1uL, grid.id, ids)) { "grid focus refused" }
                    var largest = 0L
                    while (true) {
                        val room = FocusedThumbnailStore.room(observed)
                        val results = observed.thumbnailStepBudgeted(owner, room.toULong())
                        assertTrue("window of ${results.size} exceeds budget $room at largest $largest",
                            results.size.toLong() <= if (largest == 0L) 4L else maxOf(1L, room / (largest + 37)))
                        assertTrue("window of ${results.size} exceeds one fetch-batch request", results.size <= 256)
                        results.forEach { FocusedThumbnailStore.offer(observed, owner, it) }
                        if (results.isEmpty()) break
                        results.forEach { r -> largest = maxOf(largest, checkNotNull(r.bytes).size.toLong()) }
                    }
                    val storedBytes = delivered.sumOf { it.size.toLong() }
                    assertTrue("thumbnails fit the store reserve", storedBytes <= 16L * 1024 * 1024)
                    assertEquals("the store kept every dispatched reply for room",
                        16L * 1024 * 1024 - storedBytes, FocusedThumbnailStore.room(observed))
                    val nativeHeap = android.os.Debug.getNativeHeapAllocatedSize()
                    val jvmUsed = Runtime.getRuntime().let { it.totalMemory() - it.freeMemory() }
                    assertTrue("native heap bounded at $nativeHeap", nativeHeap < 256L * 1024 * 1024)
                    assertTrue("jvm heap bounded at $jvmUsed", jvmUsed < 256L * 1024 * 1024)
                    // Focus switch: the superseded window is stale; its bytes are zeroed, not shown
                    FocusedThumbnailStore.beginRevision(observed, owner, 2uL, emptyList())
                    check(observed.replaceFocus(owner, 2uL, switched.id, emptyList())) { "switch refused" }
                    assertEquals("focus switched", switched.id, reader.activeFolder())
                    assertEquals("the new revision resets the reserve",
                        16L * 1024 * 1024, FocusedThumbnailStore.room(observed))
                    assertTrue("stale results retain their dispatch revision", revisions.all { it == 1uL })
                    assertTrue("stale results are zeroed", delivered.all { bytes -> bytes.all { it == 0.toByte() } })
                    // The cache reserve refuses thumbnail claims instead of spending reserved bytes
                    val coldFile = uploadThumb(writer, cold, 0, 24)
                    reader.sync_now()
                    kotlinx.coroutines.runBlocking {
                        StorageViewModel(reader, app.settings, app::freeSpace).setMinFree(Long.MAX_VALUE)
                    }
                    FocusedThumbnailStore.beginRevision(observed, owner, 3uL, listOf(coldFile.first.id))
                    check(observed.replaceFocus(owner, 3uL, cold.id, listOf(coldFile.first.id))) { "cold focus refused" }
                    val refused = assertThrows(SsyncError.NoSpace::class.java) {
                        observed.thumbnailStepBudgeted(owner, FocusedThumbnailStore.room(observed).toULong())
                    }
                    assertEquals("50-100 thumbnails in 1-2 fetch batches where sizes permit",
                        listOf(4, 92), wire.batchPosts)
                    assertTrue("1-2 batches", wire.batchPosts.size in 1..2)
                    assertEquals("no per-item GET", 0, wire.perItemGets.get())
                    assertEquals("every return byte matches the stored thumbnail", expected, hashes.toMap())
                    assertEquals(listOf(4, 92, 0), steps.toList())
                    inst.sendStatus(2, Bundle().apply {
                        putString("thumbnailWire", wire.verifyBodies(listOf(4, 92), fixtureSizes))
                        putString("budgetedGrid",
                            "thumbs:${hashes.size} batches:${wire.batchPosts.size}(${wire.batchPosts.joinToString(",")}) " +
                                "perItemGets:${wire.perItemGets.get()} bytes:sha256:${hashes.size}/96 " +
                                "reserve:${refused.javaClass.simpleName} stale:zeroed focus:switched " +
                                "nativeHeap:$nativeHeap jvm:$jvmUsed")
                    })
                } finally {
                    FocusedThumbnailStore.clear(observed, owner)
                    reader.releaseFocus(owner)
                }
            }
        } finally {
            reader.lock()
            writer.lock()
            temp.deleteRecursively()
        }
    }

    @Test fun oversizedAndMixedThumbnailFallback() {
        val inst = InstrumentationRegistry.getInstrumentation()
        val args = InstrumentationRegistry.getArguments()
        val url = requireNotNull(args.getString("url"))
        val token = requireNotNull(args.getString("token"))
        val app = inst.targetContext.applicationContext as VaultApp
        val temp = kotlin.io.path.createTempDirectory(app.cacheDir.toPath(), "thumb-fallback-").toFile()
        val readerCacheDir = File(temp, "reader-cache")
        fun open(name: String) = SsyncVault.open(File(temp, "$name-data").path, File(temp, "$name-cache").path)
        val writer = open("writer")
        val reader = open("reader")
        try {
            writer.createVault(url, token, "thumb-fb-writer", "thumb-test-password")
            val fSeed1 = writer.createFolder(ROOT_ID, "FB seed1")
            val fMixed = writer.createFolder(ROOT_ID, "FB mixed")
            val fPostMixed = writer.createFolder(ROOT_ID, "FB post-mixed")
            val fSeed2 = writer.createFolder(ROOT_ID, "FB seed2")
            val fNoSpace = writer.createFolder(ROOT_ID, "FB nospace")
            val fOversize = writer.createFolder(ROOT_ID, "FB oversize")
            val fOverCap = writer.createFolder(ROOT_ID, "FB overcap")
            val fNextNormal = writer.createFolder(ROOT_ID, "FB next-normal")

            // Upload fixtures: small (24x24, ~1.1 KiB) and large (512x512, ~213 KiB)
            val seed1 = List(4) { uploadThumb(writer, fSeed1, it, 24) }
            val mixed = listOf(
                uploadThumb(writer, fMixed, 10, 24),
                uploadThumb(writer, fMixed, 11, 512),
                uploadThumb(writer, fMixed, 12, 24),
                uploadThumb(writer, fMixed, 13, 512),
                uploadThumb(writer, fMixed, 14, 512),
                uploadThumb(writer, fMixed, 15, 24),
            )
            val postMixed = List(2) { uploadThumb(writer, fPostMixed, 20 + it, 24) }
            val seed2 = List(4) { uploadThumb(writer, fSeed2, 30 + it, 24) }
            val noSpaceItems = listOf(
                uploadThumb(writer, fNoSpace, 40, 24),
                uploadThumb(writer, fNoSpace, 41, 512),
                uploadThumb(writer, fNoSpace, 42, 512),
            )
            val oversizeItems = listOf(
                uploadThumb(writer, fOversize, 50, 24),
                uploadThumb(writer, fOversize, 51, 512),
                uploadThumb(writer, fOversize, 52, 24),
                uploadThumb(writer, fOversize, 53, 512),
            )
            val overCapItems = List(2) { uploadThumb(writer, fOverCap, 60 + it, 24) }
            val nextNormal = List(2) { uploadThumb(writer, fNextNormal, 70 + it, 24) }

            val thumbStoredHardCap = 1_048_576 + 41 // MAX_THUMB_BYTES + ENVELOPE_OVERHEAD
            val batchRespHardCap = 32 * 1024 * 1024 // MAX_BATCH_FETCH_RESPONSE_BYTES
            val estimatedDispatchBudget = 16 * 1024L // 16 KiB soft dispatch estimate

            fun storedSizes(items: List<Pair<Node, String>>) =
                items.map { checkNotNull(writer.thumbnail(it.first.id)).size }
            fun expectedMap(items: List<Pair<Node, String>>) =
                items.associate { (node, digest) -> node.id to digest }
            fun cachedBlobIds(): Set<String> =
                File(readerCacheDir, "blobs").walkTopDown().filter { it.isFile }.map { it.name }.toSet()

            val seed1Sizes = storedSizes(seed1)
            val mixedSizes = storedSizes(mixed)
            val postMixedSizes = storedSizes(postMixed)
            val seed2Sizes = storedSizes(seed2)
            val noSpaceSizes = storedSizes(noSpaceItems)
            val oversizeSizes = storedSizes(oversizeItems)
            val nextNormalSizes = storedSizes(nextNormal)

            ThumbnailWireGate(url, blockFirstBatch = false, allowMixed = true).use { wire ->
                reader.configure(wire.readerUrl, token, "thumb-fb-reader")
                reader.unlock_with_password("thumb-test-password")
                reader.sync_now()

                // --- Phase 1: Estimated dispatch budget vs hard limits (mixed small + large) ---
                var owner = reader.beginFocus()
                try {
                    FocusedThumbnailStore.beginLease(reader, owner)

                    // 1a. Prime session with 4 small thumbnails -> fetch_batch=true, thumb_seen=~1.1 KiB
                    val seed1Ids = seed1.map { it.first.id }
                    FocusedThumbnailStore.beginRevision(reader, owner, 1uL, seed1Ids)
                    check(reader.replaceFocus(owner, 1uL, fSeed1.id, seed1Ids))
                    val rSeed1 = reader.thumbnailStepBudgeted(owner, FocusedThumbnailStore.room(reader).toULong())
                    assertEquals(4, rSeed1.size)
                    assertEquals(expectedMap(seed1), rSeed1.associate { it.id to sha256(checkNotNull(it.bytes)) })
                    assertEquals(1, wire.batchAttempts.size)
                    assertEquals(0, wire.getAttempts.size)
                    assertEquals(9 + 67 * 4, wire.batchAttempts[0].requestBytes)
                    assertEquals(seed1Sizes.sum() + 4 * (41 + 37), wire.batchAttempts[0].responseBytes)

                    // 1b. Mixed small+large with tight 16 KiB *estimated* dispatch budget:
                    // Because thumb_seen is ~1.1 KiB, window() estimates all 6 fit in 16 KiB and sends 1 batch POST.
                    // Actual response (~643 KiB) exceeds the 16 KiB estimated dispatch budget, yet stays within
                    // hard limits (<= 32 MiB batch reply, <= 1,048,617 per-thumbnail ciphertext).
                    val mixedIds = mixed.map { it.first.id }
                    FocusedThumbnailStore.beginRevision(reader, owner, 2uL, mixedIds)
                    check(reader.replaceFocus(owner, 2uL, fMixed.id, mixedIds))
                    val rMixed = reader.thumbnailStepBudgeted(owner, estimatedDispatchBudget.toULong())
                    assertEquals(6, rMixed.size)
                    assertTrue(rMixed.all { !it.failed && it.bytes != null })
                    assertEquals(expectedMap(mixed), rMixed.associate { it.id to sha256(checkNotNull(it.bytes)) })
                    assertEquals(2, wire.batchAttempts.size)
                    assertEquals(0, wire.getAttempts.size)
                    val mixedBatch = wire.batchAttempts[1]
                    assertEquals(6, mixedBatch.idCount)
                    assertEquals(9 + 67 * 6, mixedBatch.requestBytes)
                    assertEquals(mixedSizes.sum() + 6 * (41 + 37), mixedBatch.responseBytes)
                    assertTrue(
                        "actual mixed batch response (${mixedBatch.responseBytes}) must exceed estimated dispatch budget ($estimatedDispatchBudget)",
                        mixedBatch.responseBytes > estimatedDispatchBudget,
                    )
                    assertTrue(
                        "actual mixed batch response (${mixedBatch.responseBytes}) must stay within 32 MiB hard cap",
                        mixedBatch.responseBytes <= batchRespHardCap,
                    )

                    // 1c. Window contracts after observing ~213 KiB large thumbnail:
                    // With the same 16 KiB estimated budget (< thumb_seen + 37), window() shrinks to 1 ->
                    // prefetch_parts skips batch POST (wanted.len() < 2) and falls back to 1 GET per step.
                    val postIds = postMixed.map { it.first.id }
                    FocusedThumbnailStore.beginRevision(reader, owner, 3uL, postIds)
                    check(reader.replaceFocus(owner, 3uL, fPostMixed.id, postIds))
                    val postOut = mutableListOf<FocusedThumbnail>()
                    while (true) {
                        val step = reader.thumbnailStepBudgeted(owner, estimatedDispatchBudget.toULong())
                        if (step.isEmpty()) break
                        assertEquals("contracted window dispatches 1 file per step", 1, step.size)
                        postOut += step
                    }
                    assertEquals(2, postOut.size)
                    assertEquals(expectedMap(postMixed), postOut.associate { it.id to sha256(checkNotNull(it.bytes)) })
                    assertEquals("no batch POST during 1-file contracted fallback", 2, wire.batchAttempts.size)
                    assertEquals("2 per-item GETs for contracted 1-file fallback", 2, wire.getAttempts.size)
                    assertEquals(postMixedSizes.map { it + 41 }, wire.getAttempts.map { it.responseBytes })
                } finally {
                    FocusedThumbnailStore.clear(reader, owner)
                    reader.releaseFocus(owner)
                }

                // --- Phase 2: Hard NoSpace cap on claim.resize (mixed batch actual > headroom) ---
                // Re-unlock to reset session-only thumb_seen=0 & fetch_batch=None, then prime with small thumbs.
                reader.lock()
                reader.unlock_with_password("thumb-test-password")
                owner = reader.beginFocus()
                var noSpaceBatchReq = 0
                var noSpaceBatchResp = 0
                var oversizeBatchReq = 0
                var oversizeBatchResp = 0
                var oversizeGetResp = 0
                var overCapBatchReq = 0
                var overCapDeclaredResp = 0
                var overCapErrName = ""
                var nextBatchReq = 0
                var nextBatchResp = 0
                try {
                    FocusedThumbnailStore.beginLease(reader, owner)
                    val seed2Ids = seed2.map { it.first.id }
                    FocusedThumbnailStore.beginRevision(reader, owner, 1uL, seed2Ids)
                    check(reader.replaceFocus(owner, 1uL, fSeed2.id, seed2Ids))
                    val rSeed2 = reader.thumbnailStepBudgeted(owner, FocusedThumbnailStore.room(reader).toULong())
                    assertEquals(4, rSeed2.size)
                    assertEquals(expectedMap(seed2), rSeed2.associate { it.id to sha256(checkNotNull(it.bytes)) })
                    assertEquals(3, wire.batchAttempts.size)
                    assertEquals(seed2Sizes.sum() + 4 * (41 + 37), wire.batchAttempts[2].responseBytes)

                    val beforeNoSpaceBlobs = cachedBlobIds()
                    val freeNow = StatFs(readerCacheDir.absolutePath).availableBytes
                    val headroomTarget = 100_000L // > 3 * ~1.1 KiB estimated claim, < ~427 KiB actual mixed reply
                    check(freeNow > headroomTarget) { "insufficient free space on emulator: $freeNow" }
                    reader.set_space_reserve((freeNow - headroomTarget).toULong())

                    val noSpaceIds = noSpaceItems.map { it.first.id }
                    FocusedThumbnailStore.beginRevision(reader, owner, 2uL, noSpaceIds)
                    check(reader.replaceFocus(owner, 2uL, fNoSpace.id, noSpaceIds))
                    val batchBeforeNoSpace = wire.batchAttempts.size
                    val getsBeforeNoSpace = wire.getAttempts.size
                    assertThrows(SsyncError.NoSpace::class.java) {
                        reader.thumbnailStepBudgeted(owner, FocusedThumbnailStore.room(reader).toULong())
                    }
                    assertEquals("exact 1 POST attempt before claim.resize NoSpace", batchBeforeNoSpace + 1, wire.batchAttempts.size)
                    assertEquals("0 fallback GETs after NoSpace refusal", getsBeforeNoSpace, wire.getAttempts.size)
                    val nsBatch = wire.batchAttempts.last()
                    noSpaceBatchReq = nsBatch.requestBytes
                    noSpaceBatchResp = nsBatch.responseBytes
                    assertEquals(9 + 67 * 3, noSpaceBatchReq)
                    assertEquals(noSpaceSizes.sum() + 3 * (41 + 37), noSpaceBatchResp)
                    assertTrue("actual mixed reply ($noSpaceBatchResp) exceeded headroom ($headroomTarget)", noSpaceBatchResp > headroomTarget)
                    assertEquals("no partial/stale cache publication after NoSpace", beforeNoSpaceBlobs, cachedBlobIds())
                    assertEquals("FocusedThumbnailStore untouched after NoSpace", 16L * 1024 * 1024, FocusedThumbnailStore.room(reader))

                    // Restore space reserve for subsequent phases.
                    reader.set_space_reserve(0uL)

                    // --- Phase 3A: Mixed batch with missing frame -> fallback GET serves oversized (> THUMB_STORED) ---
                    val beforeOversizeBlobs = cachedBlobIds()
                    val oversizeIds = oversizeItems.map { it.first.id }
                    val oversizeLen = thumbStoredHardCap + 1 // 1,048,618 bytes > hard THUMB_STORED (1,048,617)
                    wire.armOmitAndOversizeGet(indexInBatch = 1, oversizeBytes = oversizeLen)
                    FocusedThumbnailStore.beginRevision(reader, owner, 3uL, oversizeIds)
                    check(reader.replaceFocus(owner, 3uL, fOversize.id, oversizeIds))
                    val batchBeforeOversize = wire.batchAttempts.size
                    val getsBeforeOversize = wire.getAttempts.size
                    val rOversize = reader.thumbnailStepBudgeted(owner, FocusedThumbnailStore.room(reader).toULong())
                    assertEquals(4, rOversize.size)
                    assertEquals("exact 1 POST attempt for mixed oversize window", batchBeforeOversize + 1, wire.batchAttempts.size)
                    assertEquals("exact 1 fallback GET attempt (0 retries on HashMismatch)", getsBeforeOversize + 1, wire.getAttempts.size)
                    val osBatch = wire.batchAttempts.last()
                    val osGet = wire.getAttempts.last()
                    oversizeBatchReq = osBatch.requestBytes
                    oversizeBatchResp = osBatch.responseBytes
                    oversizeGetResp = osGet.responseBytes
                    assertEquals(9 + 67 * 4, oversizeBatchReq)
                    val expected3GoodResp = (oversizeSizes[0] + oversizeSizes[2] + oversizeSizes[3]) + 3 * (41 + 37) + 37
                    assertEquals(expected3GoodResp, oversizeBatchResp)
                    assertEquals(oversizeLen, oversizeGetResp)

                    // Good items succeed with exact SHA-256; oversized bad1 fails cleanly without poisoning siblings.
                    val phase3Delivered = mutableListOf<ByteArray>()
                    rOversize.forEachIndexed { idx, res ->
                        if (idx == 1) {
                            assertTrue("oversized item must be marked failed", res.failed)
                            assertNull("oversized item must not return bytes", res.bytes)
                        } else {
                            assertFalse("sibling item $idx must succeed", res.failed)
                            val b = checkNotNull(res.bytes)
                            assertEquals(oversizeItems[idx].second, sha256(b))
                            phase3Delivered += b
                        }
                        FocusedThumbnailStore.offer(reader, owner, res)
                    }
                    val addedInOversize = cachedBlobIds() - beforeOversizeBlobs
                    assertEquals("only the 3 valid thumbnails published to cache", 3, addedInOversize.size)
                    assertFalse("oversized/corrupt blob must NOT be published to cache", osGet.blobId in addedInOversize)

                    // --- Phase 3B: Hard batch response upper cap (> 32 MiB MAX_BATCH_FETCH_RESPONSE_BYTES) ---
                    val beforeOverCapBlobs = cachedBlobIds()
                    val overCapIds = overCapItems.map { it.first.id }
                    val declaredOverCap = batchRespHardCap + 1 // 33,554,433 bytes
                    wire.armOverCapBatch(declaredOverCap)
                    FocusedThumbnailStore.beginRevision(reader, owner, 4uL, overCapIds)
                    check(reader.replaceFocus(owner, 4uL, fOverCap.id, overCapIds))
                    // Previous revision's delivered byte arrays must be zeroed on revision switch.
                    assertTrue("stale phase3 bytes zeroed on revision switch", phase3Delivered.all { b -> b.all { it == 0.toByte() } })
                    val batchBeforeOverCap = wire.batchAttempts.size
                    val getsBeforeOverCap = wire.getAttempts.size
                    val overCapErr = assertThrows(SsyncError::class.java) {
                        reader.thumbnailStepBudgeted(owner, FocusedThumbnailStore.room(reader).toULong())
                    }
                    overCapErrName = overCapErr.javaClass.simpleName
                    assertEquals("exact 1 POST attempt (0 retries on protocol cap violation)", batchBeforeOverCap + 1, wire.batchAttempts.size)
                    assertEquals("0 fallback GETs on >32 MiB protocol cap violation", getsBeforeOverCap, wire.getAttempts.size)
                    val ocBatch = wire.batchAttempts.last()
                    overCapBatchReq = ocBatch.requestBytes
                    overCapDeclaredResp = ocBatch.responseBytes
                    assertEquals(9 + 67 * 2, overCapBatchReq)
                    assertEquals(declaredOverCap, overCapDeclaredResp)
                    assertEquals("no cache publication after >32 MiB cap refusal", beforeOverCapBlobs, cachedBlobIds())
                    assertEquals("FocusedThumbnailStore untouched after >32 MiB refusal", 16L * 1024 * 1024, FocusedThumbnailStore.room(reader))

                    // --- Phase 4: Successful next normal preview after all fallbacks & refusals ---
                    val beforeNextBlobs = cachedBlobIds()
                    val nextIds = nextNormal.map { it.first.id }
                    FocusedThumbnailStore.beginRevision(reader, owner, 5uL, nextIds)
                    check(reader.replaceFocus(owner, 5uL, fNextNormal.id, nextIds))
                    val batchBeforeNext = wire.batchAttempts.size
                    val getsBeforeNext = wire.getAttempts.size
                    val rNext = reader.thumbnailStepBudgeted(owner, FocusedThumbnailStore.room(reader).toULong())
                    assertEquals(2, rNext.size)
                    assertTrue(rNext.all { !it.failed && it.bytes != null })
                    assertEquals(expectedMap(nextNormal), rNext.associate { it.id to sha256(checkNotNull(it.bytes)) })
                    rNext.forEach { FocusedThumbnailStore.offer(reader, owner, it) }
                    assertEquals("next normal preview uses 1 batch POST", batchBeforeNext + 1, wire.batchAttempts.size)
                    assertEquals("next normal preview uses 0 GETs", getsBeforeNext, wire.getAttempts.size)
                    val nxtBatch = wire.batchAttempts.last()
                    nextBatchReq = nxtBatch.requestBytes
                    nextBatchResp = nxtBatch.responseBytes
                    assertEquals(9 + 67 * 2, nextBatchReq)
                    assertEquals(nextNormalSizes.sum() + 2 * (41 + 37), nextBatchResp)
                    val addedInNext = cachedBlobIds() - beforeNextBlobs
                    assertEquals("both next normal previews published to cache", 2, addedInNext.size)
                    val nextPlainBytes = rNext.sumOf { checkNotNull(it.bytes).size.toLong() }
                    assertEquals(16L * 1024 * 1024 - nextPlainBytes, FocusedThumbnailStore.room(reader))

                    val mixedBatch = wire.batchAttempts[1]
                    inst.sendStatus(2, Bundle().apply {
                        putString(
                            "thumbnailFallback",
                            "estimatedBudget:$estimatedDispatchBudget mixedReqResp:${mixedBatch.requestBytes}/${mixedBatch.responseBytes} " +
                                "contractedGets:2 noSpaceReqResp:$noSpaceBatchReq/$noSpaceBatchResp noSpacePublished:0 " +
                                "oversizeReqResp:$oversizeBatchReq/$oversizeBatchResp oversizeGet:$oversizeGetResp/$thumbStoredHardCap " +
                                "oversizeGood:3 oversizeBadFailed:1 oversizeBadCached:0 " +
                                "overCapReqDeclared:$overCapBatchReq/$overCapDeclaredResp overCapCap:$batchRespHardCap overCapErr:$overCapErrName overCapPublished:0 " +
                                "nextNormalReqResp:$nextBatchReq/$nextBatchResp nextNormalSha256:2/2 " +
                                "totalBatchPosts:${wire.batchAttempts.size} totalBlobGets:${wire.getAttempts.size}",
                        )
                    })
                } finally {
                    reader.set_space_reserve(0uL)
                    FocusedThumbnailStore.clear(reader, owner)
                    reader.releaseFocus(owner)
                }
            }
        } finally {
            reader.lock()
            writer.lock()
            temp.deleteRecursively()
        }
    }

    private fun uploadThumb(vault: SsyncVault, folder: Node, index: Int, edge: Int): Pair<Node, String> {
        val random = Random(edge * 31 + index)
        val bitmap = Bitmap.createBitmap(IntArray(edge * edge) { random.nextInt() or (0xff shl 24) }, edge, edge,
            Bitmap.Config.ARGB_8888)
        val jpeg = ByteArrayOutputStream().also { check(bitmap.compress(Bitmap.CompressFormat.JPEG, 92, it)) }.toByteArray()
        bitmap.recycle()
        return try {
            val node = vault.uploadStream(folder.id, "thumb-$index.jpg", 1uL, 0L, thumb_jpeg = jpeg,
                source = object : UploadByteSource {
                    override fun len() = 1uL
                    override fun read(offset: ULong, len: UInt) = byteArrayOf(index.toByte())
                }).node
            assertTrue(node.has_thumb)
            // The core normalizes a supplied preview (decode, cap 512, re-encode), so the
            // ground truth is the stored thumbnail, not the buffer handed to uploadStream.
            val stored = checkNotNull(vault.thumbnail(node.id)) { "no stored thumbnail for ${node.id}" }
            assertTrue("stored thumbnail is a jpeg", stored.size > 2 && stored[0] == 0xff.toByte() && stored[1] == 0xd8.toByte())
            node to sha256(stored)
        } finally { jpeg.fill(0) }
    }

    private fun sha256(bytes: ByteArray): String =
        MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it) }

    private fun upload(vault: SsyncVault, folder: Node, index: Int, edge: Int): Node {
        val random = Random(edge * 31 + index)
        val bitmap = Bitmap.createBitmap(IntArray(edge * edge) { random.nextInt() or (0xff shl 24) }, edge, edge,
            Bitmap.Config.ARGB_8888)
        val jpeg = ByteArrayOutputStream().also { check(bitmap.compress(Bitmap.CompressFormat.JPEG, 92, it)) }.toByteArray()
        bitmap.recycle()
        return try {
            vault.uploadStream(folder.id, "thumb-$index.jpg", 1uL, 0L, thumb_jpeg = jpeg,
                source = object : UploadByteSource {
                    override fun len() = 1uL
                    override fun read(offset: ULong, len: UInt) = byteArrayOf(index.toByte())
                }).node.also { assertTrue(it.has_thumb) }
        } finally { jpeg.fill(0) }
    }
}

private data class BatchWireAttempt(val idCount: Int, val requestBytes: Int, val responseBytes: Int)
private data class GetWireAttempt(val blobId: String, val responseBytes: Int)

private class ThumbnailWireGate(
    url: String,
    private val blockFirstBatch: Boolean = true,
    private val allowMixed: Boolean = false,
) : Closeable {
    private val peer = URI(url).also { require(it.scheme == "http" && it.host == "127.0.0.1") }
    private val listener = ServerSocket(0, 16, InetAddress.getByName("127.0.0.1"))
    val readerUrl = "http://127.0.0.1:${listener.localPort}"
    val reads = CopyOnWriteArrayList<Pair<Int, Boolean>>()
    val batchPosts = CopyOnWriteArrayList<Int>()
    val batchAttempts = CopyOnWriteArrayList<BatchWireAttempt>()
    val getAttempts = CopyOnWriteArrayList<GetWireAttempt>()
    private val bodies = CopyOnWriteArrayList<Pair<Int, Int>>()
    private val encryptedSizes = CopyOnWriteArrayList<Int>()
    private val omitBatchIndex = AtomicReference<Pair<Int, Int>?>(null)
    private val oversizeGetById = java.util.concurrent.ConcurrentHashMap<String, Int>()
    private val overCapBatchBytes = AtomicReference<Int?>(null)

    fun armOmitAndOversizeGet(indexInBatch: Int, oversizeBytes: Int) {
        omitBatchIndex.set(indexInBatch to oversizeBytes)
    }

    fun armOverCapBatch(declaredResponseBytes: Int) {
        overCapBatchBytes.set(declaredResponseBytes)
    }
    fun verifyBodies(counts: List<Int>, jpegSizes: List<Int>): String {
        assertEquals(counts, batchPosts.toList())
        assertEquals(counts.map { 9 + 67 * it }, bodies.map { it.first })
        assertEquals(jpegSizes.map { it + 41 }.sorted(), encryptedSizes.sorted())
        val replyTotal = jpegSizes.sum() + jpegSizes.size * (41 + 37)
        assertEquals(replyTotal, bodies.sumOf { it.second })
        return "POST request/response body bytes:$bodies totals:${bodies.sumOf { it.first }}/$replyTotal " +
            "frames:$counts jpegBytes:${jpegSizes.sum()} observedBlobGets:${perItemGets.get()}"
    }
    val perItemGets = AtomicInteger(0)
    private val workers = Executors.newCachedThreadPool()
    private val first = AtomicBoolean(true)
    private val failure = AtomicReference<Throwable?>(null)
    private val arrived = CountDownLatch(1)
    private val release = CountDownLatch(1)

    init {
        workers.execute {
            try {
                while (!listener.isClosed) {
                    val client = listener.accept()
                    workers.execute { client.use { runCatching { forward(it) }.onFailure { failure.compareAndSet(null, it) } } }
                }
            } catch (e: SocketException) { if (!listener.isClosed) throw e }
        }
    }

    val hasBatch get() = arrived.count == 0L
    val failed get() = failure.get() != null
    fun resume() = release.countDown()

    private fun DataInputStream.line(): String = buildString {
        while (true) {
            val byte = readUnsignedByte()
            if (byte == 10) break
            check(length < 16384)
            if (byte != 13) append(byte.toChar())
        }
    }

    private fun List<String>.contentLength(): Int? = firstOrNull { it.startsWith("Content-Length:", true) }
        ?.substringAfter(':')?.trim()?.toInt()

    private fun forward(client: Socket) = Socket(peer.host, peer.port).use { server ->
        client.soTimeout = 40_000
        server.soTimeout = 40_000
        val input = DataInputStream(client.getInputStream().buffered())
        val request = input.line()
        val headers = generateSequence { input.line().ifEmpty { null } }.toList()
        val send = server.getOutputStream()
        val filtered = headers.filterNot { it.startsWith("Connection:", true) }
        send.write((listOf(request) + filtered + "Connection: close\r\n\r\n").joinToString("\r\n").toByteArray(Charsets.ISO_8859_1))
        val body = ByteArray(headers.contentLength() ?: 0).also { input.readFully(it) }
        send.write(body)
        val response = DataInputStream(server.getInputStream().buffered())
        val out = client.getOutputStream()
        when {
            request.startsWith("POST /v1/blobs/fetch-batch ") -> {
                val idArray = JSONObject(body.toString(Charsets.UTF_8)).getJSONArray("ids")
                val ids = idArray.length()
                val overCap = overCapBatchBytes.getAndSet(null)
                if (overCap != null) {
                    batchAttempts += BatchWireAttempt(ids, body.size, overCap)
                    batchPosts += ids
                    val synth = listOf(
                        "HTTP/1.1 200 OK",
                        "Content-Type: application/vnd.ssync.blob-batch",
                        "x-ssync-batch-returned: $ids",
                        "Content-Length: $overCap",
                        "Connection: close",
                        "",
                        "",
                    ).joinToString("\r\n").toByteArray(Charsets.ISO_8859_1)
                    out.write(synth)
                    out.flush()
                    return@use
                }
                val status = response.line()
                check(status.startsWith("HTTP/1.1 200 ")) { status }
                val returned = generateSequence { response.line().ifEmpty { null } }.toList()
                val len = checkNotNull(returned.contentLength())
                check(len in 1..(5 * 1024 * 1024))
                val rawData = ByteArray(len).also { response.readFully(it) }
                val frames = java.nio.ByteBuffer.wrap(rawData)
                val parsedFrames = List(ids) {
                    val flag = frames.get()
                    check(flag == 0.toByte())
                    val idBytes = ByteArray(32).also { frames.get(it) }
                    val size = frames.int
                    val payload = ByteArray(size).also { frames.get(it) }
                    Triple(flag, idBytes, payload)
                }
                check(!frames.hasRemaining())
                val omitSpec = omitBatchIndex.getAndSet(null)
                val data: ByteArray
                val headersOut: List<String>
                if (omitSpec != null) {
                    val (omitIdx, oversizeLen) = omitSpec
                    val badIdHex = idArray.getString(omitIdx)
                    oversizeGetById[badIdHex] = oversizeLen
                    val rebuilt = ByteArrayOutputStream()
                    parsedFrames.forEachIndexed { idx, (_, idBytes, payload) ->
                        if (idx == omitIdx) {
                            rebuilt.write(1) // missing flag
                            rebuilt.write(idBytes)
                            rebuilt.write(byteArrayOf(0, 0, 0, 0))
                        } else {
                            rebuilt.write(0)
                            rebuilt.write(idBytes)
                            val sz = payload.size
                            rebuilt.write((sz ushr 24) and 0xff)
                            rebuilt.write((sz ushr 16) and 0xff)
                            rebuilt.write((sz ushr 8) and 0xff)
                            rebuilt.write(sz and 0xff)
                            rebuilt.write(payload)
                        }
                    }
                    data = rebuilt.toByteArray()
                    headersOut = returned.map { h ->
                        if (h.startsWith("Content-Length:", true)) "Content-Length: ${data.size}" else h
                    }
                } else {
                    data = rawData
                    headersOut = returned
                    val sizes = parsedFrames.map { it.third.size }
                    val large = sizes.all { it > 64 * 1024 }
                    if (!allowMixed) check(large || sizes.all { it < 64 * 1024 })
                    encryptedSizes.addAll(sizes)
                    reads += ids to large
                }
                bodies += body.size to data.size
                batchAttempts += BatchWireAttempt(ids, body.size, data.size)
                batchPosts += ids
                if (blockFirstBatch && first.compareAndSet(true, false)) {
                    arrived.countDown()
                    check(release.await(30, SECONDS))
                }
                out.write((listOf(status) + headersOut + "\r\n").joinToString("\r\n").toByteArray(Charsets.ISO_8859_1))
                out.write(data)
            }
            request.startsWith("GET /v1/blobs/") -> {
                val blobId = request.removePrefix("GET /v1/blobs/").substringBefore(' ')
                val oversizeLen = oversizeGetById.remove(blobId)
                reads += 1 to false
                perItemGets.incrementAndGet()
                if (oversizeLen != null) {
                    getAttempts += GetWireAttempt(blobId, oversizeLen)
                    val synthHeaders = listOf(
                        "HTTP/1.1 200 OK",
                        "Content-Type: application/octet-stream",
                        "Content-Length: $oversizeLen",
                        "ETag: \"$blobId\"",
                        "Accept-Ranges: bytes",
                        "Connection: close",
                        "",
                        "",
                    ).joinToString("\r\n").toByteArray(Charsets.ISO_8859_1)
                    out.write(synthHeaders)
                    val chunk = ByteArray(65536) { 0x5a }
                    var remaining = oversizeLen
                    while (remaining > 0) {
                        val n = minOf(remaining, chunk.size)
                        out.write(chunk, 0, n)
                        remaining -= n
                    }
                    out.flush()
                } else {
                    val status = response.line()
                    val returned = generateSequence { response.line().ifEmpty { null } }.toList()
                    val len = checkNotNull(returned.contentLength())
                    val data = ByteArray(len).also { response.readFully(it) }
                    getAttempts += GetWireAttempt(blobId, data.size)
                    out.write((listOf(status) + returned + "\r\n").joinToString("\r\n").toByteArray(Charsets.ISO_8859_1))
                    out.write(data)
                }
            }
            else -> response.copyTo(out)
        }
        Unit
    }

    override fun close() {
        resume()
        listener.close()
        workers.shutdown()
        check(workers.awaitTermination(45, SECONDS))
        failure.get()?.let { throw AssertionError("Thumbnail fixture forwarding failed", it) }
    }
}
