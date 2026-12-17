package io.acaz.ssync

import android.os.Bundle
import androidx.activity.compose.setContent
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.mutableStateOf
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.lifecycle.ViewModelStore
import androidx.lifecycle.ViewModelStoreOwner
import androidx.lifecycle.viewmodel.compose.LocalViewModelStoreOwner
import androidx.navigation.compose.NavHost
import androidx.navigation.compose.composable
import androidx.navigation.compose.rememberNavController
import androidx.test.platform.app.InstrumentationRegistry
import java.io.File
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit.SECONDS
import kotlin.random.Random
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test

/** Requires an empty disposable peer. Drives real browser navigation and bounded native pin steps. */
class PinFocusDeviceTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()

    @Test fun switchingFoldersReprioritizesPartiallyDownloadedPins() {
        val inst = InstrumentationRegistry.getInstrumentation()
        val args = InstrumentationRegistry.getArguments()
        val url = requireNotNull(args.getString("url"))
        val token = requireNotNull(args.getString("token"))
        val app = inst.targetContext.applicationContext as VaultApp
        val temp = kotlin.io.path.createTempDirectory(app.cacheDir.toPath(), "pin-focus-").toFile()
        fun open(name: String) = SsyncVault.open(File(temp, "$name-data").path, File(temp, "$name-cache").path)
        val store = object : ViewModelStoreOwner { override val viewModelStore = ViewModelStore() }
        val writer = open("writer")
        val reader = open("reader")
        val gate = PinBlobGate(url)
        val worker = Executors.newSingleThreadExecutor()
        try {
            writer.createVault(url, token, "focus-writer", "test-password")
            val a = writer.createFolder(ROOT_ID, "Focus A")
            val b = writer.createFolder(ROOT_ID, "Focus B")
            val aBytes = Random(1701).nextBytes(12 * 1024 * 1024)
            val bBytes = Random(1702).nextBytes(8192)
            val aFile = upload(writer, a, aBytes)
            val bFile = upload(writer, b, bBytes)
            reader.configure(gate.readerUrl, token, "focus-reader")
            reader.unlock_with_password("test-password")
            reader.sync_now()
            reader.set_pinned(a.id, true)
            reader.set_pinned(b.id, true)
            fun local(file: Node) = reader.get_node(file.id).local
            fun localBytes(folder: Node) = reader.list_pins(0u, 2u).single { it.node.id == folder.id }.local_bytes
            assertEquals(LocalState.None, local(aFile))
            assertEquals(LocalState.None, local(bFile))

            val window = Window(10_000L, app.Readers(reader))
            val secondWindow = Window(10_001L, app.Readers(reader))
            val showB = mutableStateOf(false)
            val appVm = AppViewModel(app.gate)
            ui.runOnUiThread {
                ui.activity.setContent {
                    CompositionLocalProvider(LocalViewModelStoreOwner provides store, LocalWindow provides window) {
                        MaterialTheme {
                            val nav = rememberNavController()
                            NavHost(nav, startDestination = Routes.browser(ROOT_ID)) {
                                composable(Routes.BROWSER) { entry ->
                                    val folder = checkNotNull(entry.arguments?.getString("id"))
                                    BrowserScreen(app, appVm, nav, folder)
                                }
                            }
                            if (showB.value) Dialog(onDismissRequest = {}) {
                                CompositionLocalProvider(LocalWindow provides secondWindow) {
                                    val secondNav = rememberNavController()
                                    NavHost(secondNav, startDestination = Routes.browser(b.id)) {
                                        composable(Routes.BROWSER) { BrowserScreen(app, appVm, secondNav, b.id) }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            fun label(folder: Node) = app.getString(R.string.foreground_pin_group, folder.display_name)
            fun await(text: String) = ui.waitUntil(30_000) { ui.onAllNodesWithText(text).fetchSemanticsNodes().isNotEmpty() }
            await(a.display_name)
            ui.onNodeWithText(a.display_name).performClick()
            await(label(a))

            // A one-byte budget dispatches one native blob. Leave A strictly in progress.
            val first = reader.pin_download_step(1u)
            assertTrue(first.stored_bytes > 0uL)
            assertEquals(first.stored_bytes, first.downloaded_bytes)
            assertFalse(first.done)
            assertEquals(LocalState.Partial, local(aFile))
            assertEquals(LocalState.None, local(bFile))
            val retained = localBytes(a)
            assertTrue(retained in 1uL until aBytes.size.toULong())

            val oldOwner = checkNotNull(app.browserFocus.selection.value).owner
            gate.arm()
            // Room for one more A blob plus one byte: the SAME call must reselect B next.
            val flight = worker.submit<PinProgress> { reader.pin_download_step(first.downloaded_bytes + 1u) }
            gate.awaitBlob()
            ui.runOnUiThread { showB.value = true }
            await(label(b))
            ui.onNodeWithText(label(a)).assertDoesNotExist()
            val selection = checkNotNull(app.browserFocus.selection.value)
            assertNotEquals(oldOwner, selection.owner)
            assertEquals(b.id, selection.folder)
            assertFalse(reader.replaceFocus(oldOwner, ULong.MAX_VALUE, a.id, emptyList()))
            reader.releaseFocus(oldOwner)
            assertFalse(flight.isDone)
            assertEquals(retained, localBytes(a))
            assertEquals(LocalState.None, local(bFile))
            gate.resume()
            val second = flight.get(30, SECONDS)
            assertTrue(second.stored_bytes > 0uL)
            assertTrue(second.downloaded_bytes >= second.stored_bytes)
            assertFalse(second.done)
            assertEquals(LocalState.Full, local(bFile))
            assertEquals(LocalState.Partial, local(aFile))
            assertEquals(2uL * retained, localBytes(a))

            val rest = reader.pin_download_step(32uL * 1024uL * 1024uL)
            assertTrue(rest.done)
            assertTrue(rest.stored_bytes > 0uL)
            assertTrue(rest.downloaded_bytes >= rest.stored_bytes)
            assertEquals(0uL, rest.failed_files)
            assertEquals(PinProgress(0u, 0u, 0u, 0u, 0u, true), reader.pin_download_step(1u))
            assertEquals(LocalState.Full, local(aFile))
            assertArrayEquals(aBytes, reader.readFileRange(aFile.id, 0u, aBytes.size.toUInt()))
            assertArrayEquals(bBytes, reader.readFileRange(bFile.id, 0u, bBytes.size.toUInt()))
            inst.sendStatus(2, Bundle().apply {
                putString("pinFocusSteps", "wire/stored A=${first.downloaded_bytes}/${first.stored_bytes}, A-in-flight+B=${second.downloaded_bytes}/${second.stored_bytes}, A-resume=${rest.downloaded_bytes}/${rest.stored_bytes}, settled=0/0, A-retained=$retained")
            })
        } finally {
            gate.resume()
            worker.shutdown()
            check(worker.awaitTermination(40, SECONDS))
            gate.close()
            ui.runOnUiThread {
                ui.activity.setContent {}
                store.viewModelStore.clear()
            }
            reader.lock()
            writer.lock()
            temp.deleteRecursively()
        }
    }
}

class PinProgressDeviceTest {
    @Test fun zeroBudgetAndAllMissFramesDoNotCountAsStoredProgress() {
        val inst = InstrumentationRegistry.getInstrumentation()
        val args = InstrumentationRegistry.getArguments()
        val app = inst.targetContext.applicationContext as VaultApp
        val temp = kotlin.io.path.createTempDirectory(app.cacheDir.toPath(), "pin-progress-").toFile()
        val reader = SsyncVault.open(File(temp, "data").path, File(temp, "cache").path)
        try {
            reader.configure(requireNotNull(args.getString("url")), requireNotNull(args.getString("token")), "pin-progress-reader")
            reader.unlock_with_password("binding-test-only")
            reader.sync_now()
            reader.set_pinned(ROOT_ID, true)
            assertEquals(PinProgress(0u, 0u, 11u, 2u, 0u, false), reader.pin_download_step(0u))

            val steps = mutableListOf<PinProgress>()
            val runner = PinDownloadRunner(reader, app.settings, stepBytes = 32 * MIB)
            val outcome = runner.run(isStopped = { steps.size >= 2 }, onProgress = { steps += it })
            assertEquals(PinRunOutcome.Failed(2u), outcome)
            val step = steps.single()
            val missFrameBytes = 37uL
            val notFoundBodyBytes = """{"error":{"code":"not_found","message":"not found"}}""".length.toULong()
            val wireBytes = 2uL * (missFrameBytes + notFoundBodyBytes)
            assertEquals(PinProgress(wireBytes, 0u, 11u, 2u, 2u, false), step)
            assertEquals(0uL, reader.list_pins(0u, 1u).single().local_bytes)
            inst.sendStatus(2, Bundle().apply {
                putString("pinMissProgress", "zero budget=0/0; all miss wire/stored=${step.downloaded_bytes}/${step.stored_bytes}; remaining=${step.remaining_files}; failed=${step.failed_files}; steps=${steps.size}")
            })
        } finally {
            reader.lock()
            temp.deleteRecursively()
        }
    }
}

class MixedFocusDeviceTest {
    @Test fun acceptedFocusDispatchesNewFolderPinWhileOldFolderUploadIsHeld() {
        val inst = InstrumentationRegistry.getInstrumentation()
        val args = InstrumentationRegistry.getArguments()
        val url = requireNotNull(args.getString("url"))
        val token = requireNotNull(args.getString("token"))
        val app = inst.targetContext.applicationContext as VaultApp
        val temp = kotlin.io.path.createTempDirectory(app.cacheDir.toPath(), "mixed-focus-").toFile()
        fun open(name: String) = SsyncVault.open(File(temp, "$name-data").path, File(temp, "$name-cache").path)
        val writer = open("writer")
        val reader = open("reader")
        val gate = PinBlobGate(url) { request ->
            request.startsWith("POST /v1/blobs/batch ") || request.startsWith("PUT /v1/blobs/")
        }
        val worker = Executors.newSingleThreadExecutor()
        val focus = BrowserFocus()
        try {
            writer.createVault(url, token, "mixed-writer", "test-password")
            val a = writer.createFolder(ROOT_ID, "Focus A")
            val b = writer.createFolder(ROOT_ID, "Focus B")
            val aPin = upload(writer, a, Random(1801).nextBytes(8192))
            val bPin = upload(writer, b, Random(1802).nextBytes(8192))
            reader.configure(gate.readerUrl, token, "mixed-reader")
            reader.unlock_with_password("test-password")
            reader.sync_now()
            reader.set_pinned(aPin.id, true)
            reader.set_pinned(bPin.id, true)
            val bytes = Random(1803).nextBytes(8192)
            val job = reader.transferEnqueue(a.id, "held.bin", bytes.size.toULong(), 0)
            fun state() = reader.transferList(0u, 1u).single { it.id == job }.state
            fun localPins() = listOf(aPin, bPin).map { reader.get_node(it.id).local }

            runBlocking {
                withFocusLease(reader, focus) { owner ->
                    val demands = MutableStateFlow(ThumbnailDemand(a.id))
                    val demand = launch { runThumbnailDemand(reader, focus, owner, demands) }
                    suspend fun awaitFocus(folder: String) = withTimeout(10_000) {
                        focus.selection.first { it == BrowserFocus.Selection(owner, folder) }
                    }
                    try {
                        awaitFocus(a.id)
                        gate.arm()
                        val flight = worker.submit<UInt> {
                            reader.transferRunQueue(1u, open_source = { id ->
                                assertEquals(job, id)
                                source(bytes)
                            })
                        }
                        gate.awaitBlob()
                        assertEquals(TransferJobState.Running, state())
                        assertEquals(listOf(LocalState.None, LocalState.None), localPins())
                        demands.value = ThumbnailDemand(b.id)
                        awaitFocus(b.id)

                        val step = reader.pin_download_step(1u)
                        assertTrue(step.downloaded_bytes > 0uL)
                        assertFalse(flight.isDone)
                        assertEquals(TransferJobState.Running, state())
                        assertEquals("The one-blob step must dispatch B, not A, while the A upload is held",
                            listOf(LocalState.None, LocalState.Full), localPins())
                        inst.sendStatus(2, Bundle().apply {
                            putString("mixedFocusCheckpoint", "focus=A->B accepted; upload A=Running; pin A=None; pin B=Full; pin wire bytes=${step.downloaded_bytes}")
                        })

                        gate.resume()
                        assertEquals(1u, flight.get(30, SECONDS))
                        assertEquals(TransferJobState.Done, state())
                    } finally {
                        gate.resume()
                        demand.cancelAndJoin()
                    }
                }
            }
        } finally {
            gate.resume()
            worker.shutdown()
            check(worker.awaitTermination(40, SECONDS))
            gate.close()
            reader.lock()
            writer.lock()
            temp.deleteRecursively()
        }
    }
}

private fun upload(vault: SsyncVault, folder: Node, bytes: ByteArray): Node =
    vault.uploadStream(folder.id, "payload.bin", bytes.size.toULong(), 0, source = source(bytes)).node

private fun source(bytes: ByteArray) = object : UploadByteSource {
    override fun len() = bytes.size.toULong()
    override fun read(offset: ULong, len: UInt) = bytes.copyOfRange(offset.toInt(), offset.toInt() + len.toInt())
}
