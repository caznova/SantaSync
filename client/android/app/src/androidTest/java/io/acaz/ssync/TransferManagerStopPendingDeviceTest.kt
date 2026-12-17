package io.acaz.ssync

import android.content.ContentValues
import android.net.Uri
import android.os.Bundle
import android.provider.MediaStore
import androidx.activity.compose.setContent
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.isNotEnabled
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.navigation.compose.rememberNavController
import androidx.test.platform.app.InstrumentationRegistry
import java.util.concurrent.Callable
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.Job
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test

class TransferManagerStopPendingDeviceTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()

    @Test fun stopPendingClosesRealStagedTailAndLetsActiveUploadFinish() {
        val inst = InstrumentationRegistry.getInstrumentation()
        val args = InstrumentationRegistry.getArguments()
        val app = inst.targetContext.applicationContext as VaultApp
        val manager = app.transferManager
        val resolver = app.contentResolver
        val documents = mutableListOf<Uri>()
        val driver = Executors.newSingleThreadExecutor()
        val gate = PinBlobGate(requireNotNull(args.getString("url"))) { request ->
            request.startsWith("POST /v1/blobs/batch ") || request.startsWith("PUT /v1/blobs/")
        }
        val finishedName = "stop-finished.bin"
        val activeName = "stop-active.bin"
        val stagedName = "stop-unadmitted.bin"
        val finishedBytes = ByteArray(4096) { (it * 7).toByte() }
        val activeBytes = ByteArray(8192) { (it * 11).toByte() }
        fun document(name: String, bytes: ByteArray): Uri {
            val uri = checkNotNull(resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, ContentValues().apply {
                put(MediaStore.MediaColumns.DISPLAY_NAME, name)
                put(MediaStore.MediaColumns.MIME_TYPE, "application/octet-stream")
                put(MediaStore.MediaColumns.IS_PENDING, 1)
            }))
            documents += uri
            checkNotNull(resolver.openOutputStream(uri)).use { it.write(bytes) }
            return uri
        }
        fun await(batch: Job) = runBlocking { withTimeout(30_000) { batch.join() } }
        fun coreJobs() = app.transferVault.transferList(0u, 1000u).associateBy { it.name }
        val stopLabel = app.getString(R.string.transfers_stop_pending)
        var stagedBatch: Job? = null
        try {
            app.uploadRetryGate.defer(600_000)
            val password = "test-password"
            app.vault.createVault(gate.readerUrl, requireNotNull(args.getString("token")), "pending-stop", password)
            app.gate.unlock(password, false)
            val window = app.windows.value
            val owner = window.readers.owner
            fun enqueue(uri: Uri) = await(manager.startPlan(manager.planUploads(owner, ROOT_ID, listOf(uri)), emptyMap()))
            fun drain() = driver.submit(Callable { runBlocking { manager.backgroundDrain(owner, isStopped = { false }) } })

            enqueue(document(finishedName, finishedBytes))
            assertEquals(DrainOutcome.Ran, drain().get(30, SECONDS))
            val finished = coreJobs().getValue(finishedName)
            assertEquals(TransferJobState.Done, finished.state)

            enqueue(document(activeName, activeBytes))
            gate.arm()
            val activeDrain = drain()
            gate.awaitBlob()
            val active = coreJobs().getValue(activeName)
            assertEquals(TransferJobState.Running, active.state)
            assertFalse(activeDrain.isDone)

            val stagedUri = document(stagedName, byteArrayOf(42))
            val reads = AtomicInteger()
            val sources = object : AbstractList<Uri>() {
                override val size = 260
                override fun get(index: Int): Uri {
                    check(index in indices)
                    reads.incrementAndGet()
                    return stagedUri
                }
            }
            val plan = manager.planUploads(owner, ROOT_ID, sources)
            assertTrue(plan.staged)
            assertEquals(256, plan.files.size)
            assertEquals(plan.files.size, reads.get())
            val unadmitted = manager.startPlan(plan, emptyMap()).also { stagedBatch = it }
            assertTrue(manager.admitting.value)
            assertFalse(unadmitted.isCompleted)

            ui.runOnUiThread {
                ui.activity.setContent {
                    CompositionLocalProvider(LocalWindow provides window) {
                        MaterialTheme { TransfersScreen(app, rememberNavController(), manager) }
                    }
                }
            }
            ui.waitUntil(15_000) {
                manager.rows.value.associate { it.displayName to it.status } == mapOf(
                    activeName to TransferStatus.Running,
                    finishedName to TransferStatus.Completed,
                )
            }
            ui.onNodeWithText(activeName).assertIsDisplayed()
            ui.onNodeWithText(finishedName).assertIsDisplayed()
            ui.onNodeWithText(stopLabel).assertIsDisplayed().assertIsEnabled().performClick()
            assertFalse(activeDrain.isDone)
            assertEquals(mapOf(activeName to active, finishedName to finished), coreJobs())
            assertEquals(plan.files.size, reads.get())
            inst.sendStatus(2, Bundle().apply {
                putString("stopCheckpoint", "open staged tail; enumerated=${reads.get()}; active=Running; finished=Done; no Pending rows")
            })

            gate.resume()
            assertEquals(DrainOutcome.Ran, activeDrain.get(30, SECONDS))
            await(unadmitted)
            ui.waitUntil(15_000) { !manager.admitting.value }
            ui.waitUntil(15_000) { ui.onAllNodes(hasText(stopLabel) and isNotEnabled()).fetchSemanticsNodes().isNotEmpty() }
            val settled = coreJobs()
            assertEquals(setOf(finishedName, activeName), settled.keys)
            assertEquals(finished, settled.getValue(finishedName))
            assertEquals(active.copy(state = TransferJobState.Done, bytesDone = active.size), settled.getValue(activeName))
            assertEquals("Stop must not enumerate any tail URI", plan.files.size, reads.get())
            assertFalse(unadmitted.isCancelled)
            assertNull(manager.queueIssue.value)
            assertTrue(app.transferVault.lookupExactChildren(ROOT_ID, stagedName).isEmpty())
            for ((name, bytes) in listOf(finishedName to finishedBytes, activeName to activeBytes)) {
                val node = app.transferVault.lookupExactChildren(ROOT_ID, name).single()
                assertEquals(settled.getValue(name).nodeId, node.id)
                assertArrayEquals(bytes, app.transferVault.read_file(node.id, 0u, bytes.size.toUInt()))
            }
            ui.onNodeWithText(activeName).assertIsDisplayed()
            ui.onNodeWithText(finishedName).assertIsDisplayed()
            inst.sendStatus(2, Bundle().apply {
                putString("stopCheckpoint", "settled; enumerated=${reads.get()}; durable rows=2; active=Done; both payloads verified")
            })
        } finally {
            gate.resume()
            driver.shutdown()
            check(driver.awaitTermination(40, SECONDS))
            stagedBatch?.let(::await)
            gate.close()
            ui.runOnUiThread { ui.activity.setContent {} }
            Jobs.cancelTransfers(app)
            app.uploadRetryGate.clear()
            app.gate.lock()
            documents.forEach { resolver.delete(it, null, null) }
        }
    }
}
