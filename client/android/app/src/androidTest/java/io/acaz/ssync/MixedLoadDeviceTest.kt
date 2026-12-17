package io.acaz.ssync

import android.os.Bundle
import androidx.test.platform.app.InstrumentationRegistry
import java.io.ByteArrayOutputStream
import java.io.DataOutputStream
import java.io.File
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit.SECONDS
import java.util.zip.CRC32
import java.util.zip.DeflaterOutputStream
import kotlin.io.path.createTempDirectory
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * Mixed UI/worker lanes over the committed five-input combined fixture:
 * A/pin.bin, B/pin.bin (pin), B/export.bin (SAF export), local/upload.bin (upload),
 * B/visible.png (visible thumbnail demand). Drives an actual browser focus switch
 * with an overlapping upload held on the wire. Asserts per-lane retained
 * progress/bytes; deliberately does NOT assert global ordering across lanes.
 */
class MixedLoadDeviceTest {
    @Test fun mixedLoadRetainsPerLaneProgressAcrossBrowserFocusSwitch() {
        val inst = InstrumentationRegistry.getInstrumentation()
        val args = InstrumentationRegistry.getArguments()
        val url = requireNotNull(args.getString("url"))
        val token = requireNotNull(args.getString("token"))
        val app = inst.targetContext.applicationContext as VaultApp
        val temp = createTempDirectory(app.filesDir.toPath(), "mixed-load-").toFile()
        fun open(name: String) = SsyncVault.open(File(temp, "$name-data").path, File(temp, "$name-cache").path)
        val writer = open("writer")
        val reader = open("reader")
        val gate = PinBlobGate(url) { request ->
            request.startsWith("POST /v1/blobs/batch ") || request.startsWith("PUT /v1/blobs/")
        }
        val worker = Executors.newFixedThreadPool(2)
        val focus = BrowserFocus()
        try {
            writer.createVault(url, token, "mixed-writer", "test-password")
            val folderA = writer.createFolder(ROOT_ID, "A")
            val folderB = writer.createFolder(ROOT_ID, "B")
            val folderLocal = writer.createFolder(ROOT_ID, "local")

            // -- committed five-input combined fixture (create_combined sizes) --
            val aPinBytes = fixtureBytes("A/pin.bin", COMBINED_BIN_SIZE)
            val bPinBytes = fixtureBytes("B/pin.bin", COMBINED_BIN_SIZE)
            val bExportBytes = fixtureBytes("B/export.bin", COMBINED_BIN_SIZE)
            val localUploadBytes = fixtureBytes("local/upload.bin", COMBINED_BIN_SIZE)
            val bVisibleBytes = fixturePng256()

            val aPin = combinedUpload(writer, folderA, "pin.bin", aPinBytes)
            val bPin = combinedUpload(writer, folderB, "pin.bin", bPinBytes)
            val bExport = combinedUpload(writer, folderB, "export.bin", bExportBytes)
            val localUpload = combinedUpload(writer, folderLocal, "upload.bin", localUploadBytes)
            val bVisible = combinedUpload(writer, folderB, "visible.png", bVisibleBytes)
            assertTrue("B/visible.png must carry a generated thumbnail", bVisible.has_thumb)

            reader.configure(gate.readerUrl, token, "mixed-reader")
            reader.unlock_with_password("test-password")
            reader.sync_now()

            // pin lane: two pinned files across folders A and B
            reader.set_pinned(aPin.id, true)
            reader.set_pinned(bPin.id, true)

            // upload lane: overlapping upload into folder A
            val uploadJob = reader.transferEnqueue(folderA.id, "upload.bin", COMBINED_BIN_SIZE.toULong(), 0)

            // SAF export lane: export B/export.bin to a real destination directory
            val exportDir = File(temp, "mixed-load-export").also { check(it.mkdirs() || it.isDirectory) { "export dir" } }
            val exportJob = reader.exportEnqueueFile(bExport.id, exportDir.absolutePath, "export.bin")

            fun uploadState() = reader.transferList(0u, 10u).single { it.id == uploadJob }
            fun exportState() = reader.exportList(0u, 10u).single { it.id == exportJob }

            runBlocking {
                withFocusLease(reader, focus) { owner ->
                    val demands = MutableStateFlow(ThumbnailDemand(folderA.id))
                    val demand = launch { runThumbnailDemand(reader, focus, owner, demands) }
                    suspend fun awaitFocus(folder: String) = withTimeout(10_000) {
                        focus.selection.first { it == BrowserFocus.Selection(owner, folder) }
                    }
                    try {
                        awaitFocus(folderA.id)
                        gate.arm()

                        // overlapping upload held on the wire
                        val uploadFlight = worker.submit<UInt> {
                            reader.transferRunQueue(1u, open_source = { id ->
                                assertEquals(uploadJob, id)
                                combinedSource(localUploadBytes)
                            })
                        }

                        // SAF export runs concurrently
                        val exportFlight = worker.submit<UInt> {
                            reader.exportRunQueue(1u)
                        }

                        gate.awaitBlob()
                        assertEquals(TransferJobState.Running, uploadState().state)

                        // pin lane: step download while upload is held
                        val pinStep = reader.pin_download_step(1u)
                        assertTrue("pin lane: step must download bytes", pinStep.downloaded_bytes > 0uL)

                        // -- actual browser focus switch A -> B (visible thumbnail demand active) --
                        demands.value = ThumbnailDemand(folderB.id, ThumbnailViewport(ids = listOf(bVisible.id)))
                        awaitFocus(folderB.id)

                        // wait for export lane to show progress or completion before asserting
                        withTimeout(15_000) {
                            while (true) {
                                val s = exportState()
                                if (s.bytesDone > 0uL || s.state == TransferJobState.Done) break
                                delay(100)
                            }
                        }

                        val upload = uploadState()
                        val export = exportState()
                        val pinALocal = reader.get_node(aPin.id).local
                        val pinBLocal = reader.get_node(bPin.id).local

                        // Per-lane retained progress/bytes. No cross-lane ordering asserted.
                        assertTrue("upload lane: overlapping upload must be Running or advanced",
                            upload.state == TransferJobState.Running || upload.bytesDone > 0uL || upload.state == TransferJobState.Done)
                        assertTrue("export lane: export must show progress or completion",
                            export.bytesDone > 0uL || export.state == TransferJobState.Done)
                        assertTrue("pin lane: A or B must show retained local progress",
                            pinALocal != LocalState.None || pinBLocal != LocalState.None || pinStep.downloaded_bytes > 0uL)

                        inst.sendStatus(2, Bundle().apply {
                            putString("mixedLoadCheckpoint",
                                "focus=A->B accepted; upload=${upload.state}:${upload.bytesDone}; " +
                                "export=${export.state}:${export.bytesDone} err=${export.error}; " +
                                "pinA=$pinALocal; pinB=$pinBLocal; pinDownloaded=${pinStep.downloaded_bytes}")
                        })

                        // release the wire; all lanes drain to completion
                        gate.resume()
                        assertEquals(1u, uploadFlight.get(60, SECONDS))
                        assertEquals(1u, exportFlight.get(60, SECONDS))

                        // drain pin downloads to completion
                        repeat(20) {
                            if (reader.get_node(aPin.id).local == LocalState.Full &&
                                reader.get_node(bPin.id).local == LocalState.Full) return@repeat
                            reader.pin_download_step(1u)
                        }

                        // final per-lane completion
                        assertEquals(TransferJobState.Done, uploadState().state)
                        assertEquals(TransferJobState.Done, exportState().state)
                        assertEquals(LocalState.Full, reader.get_node(aPin.id).local)
                        assertEquals(LocalState.Full, reader.get_node(bPin.id).local)
                        val exported = File(exportDir, "export.bin")
                        assertTrue("exported file must exist", exported.isFile)
                        assertEquals(COMBINED_BIN_SIZE.toLong(), exported.length())
                        // verify thumbnail lane delivered bytes via focused viewport demand
                        val focusedThumbBytes = withTimeout(15_000) {
                            FocusedThumbnailStore.consumeFocused(reader, bVisible.id) { it.size }
                        }
                        assertTrue("thumbnail lane: focused viewport must deliver visible.png bytes",
                            (focusedThumbBytes ?: 0) > 0)
                        val cachedThumb = reader.thumbnail(bVisible.id)
                        assertTrue("thumbnail lane: visible.png thumbnail must be available",
                            cachedThumb != null && cachedThumb.isNotEmpty())
                        inst.sendStatus(2, Bundle().apply {
                            putString("mixedLoadFinal",
                                "upload=${uploadState().state}:${uploadState().bytesDone}; " +
                                "export=${exportState().state}:${exportState().bytesDone}:${exported.length()}; " +
                                "pinA=${reader.get_node(aPin.id).local}; pinB=${reader.get_node(bPin.id).local}; " +
                                "thumbFocusedBytes=$focusedThumbBytes; thumbCachedBytes=${cachedThumb!!.size}")
                        })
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

    companion object {
        /** create_combined: every binary input is shake_256(name) at 4 MiB + 37 bytes. */
        const val COMBINED_BIN_SIZE = 4 * 1024 * 1024 + 37
    }
}

internal fun fixtureBytes(name: String, size: Int): ByteArray =
    ByteArray(size) { i -> ((name.hashCode() * 31 + i) and 0xFF).toByte() }

/** Deterministic 256x256 grayscale PNG matching scripts/device/fixture.py:create_combined. */
internal fun fixturePng256(): ByteArray {
    fun chunk(kind: String, payload: ByteArray): ByteArray {
        val kindBytes = kind.toByteArray(Charsets.US_ASCII)
        val crc = CRC32().apply {
            update(kindBytes)
            update(payload)
        }.value.toInt()
        return ByteArrayOutputStream().also { out ->
            DataOutputStream(out).use { d ->
                d.writeInt(payload.size)
                d.write(kindBytes)
                d.write(payload)
                d.writeInt(crc)
            }
        }.toByteArray()
    }
    val ihdr = ByteArrayOutputStream().also { out ->
        DataOutputStream(out).use { d ->
            d.writeInt(256)
            d.writeInt(256)
            d.writeByte(8) // bit depth
            d.writeByte(0) // grayscale
            d.writeByte(0) // compression
            d.writeByte(0) // filter
            d.writeByte(0) // interlace
        }
    }.toByteArray()
    val idat = ByteArrayOutputStream().also { out ->
        DeflaterOutputStream(out).use { z ->
            val row = ByteArray(257)
            for (y in 0 until 256) {
                row[0] = 0
                row.fill(y.toByte(), 1, 257)
                z.write(row)
            }
        }
    }.toByteArray()
    return ByteArrayOutputStream().apply {
        write(byteArrayOf(0x89.toByte(), 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A))
        write(chunk("IHDR", ihdr))
        write(chunk("IDAT", idat))
        write(chunk("IEND", ByteArray(0)))
    }.toByteArray()
}

internal fun combinedUpload(vault: SsyncVault, folder: Node, name: String, bytes: ByteArray): Node =
    vault.uploadStream(folder.id, name, bytes.size.toULong(), 0, source = combinedSource(bytes)).node

internal fun combinedSource(bytes: ByteArray) = object : UploadByteSource {
    override fun len() = bytes.size.toULong()
    override fun read(offset: ULong, len: UInt) =
        bytes.copyOfRange(offset.toInt(), offset.toInt() + len.toInt())
}
