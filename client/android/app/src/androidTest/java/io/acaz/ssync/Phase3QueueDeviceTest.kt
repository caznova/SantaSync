package io.acaz.ssync

import android.os.Bundle
import androidx.test.platform.app.InstrumentationRegistry
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Test
import uniffi.ssync_ffi.ByteSource
import uniffi.ssync_ffi.CancelToken
import uniffi.ssync_ffi.ConflictPolicy
import uniffi.ssync_ffi.SsyncException
import uniffi.ssync_ffi.TransferProgress
import uniffi.ssync_ffi.TransferSources
import uniffi.ssync_ffi.TransferState
import uniffi.ssync_ffi.UploadRequest
import uniffi.ssync_ffi.Vault
import uniffi.ssync_ffi.VaultState

/** Exercises the shipped native API on Android. The test owns its source mapping; this is not a SAF/UI test. */
class Phase3QueueDeviceTest {
    private val inst = InstrumentationRegistry.getInstrumentation()
    private val ctx = inst.targetContext
    private val args = InstrumentationRegistry.getArguments()
    private val names = listOf("phase3-first.bin", "phase3-second.bin", "phase3-admission.bin")
    private val quiet = object : TransferProgress {
        override fun onProgress(bytesDone: ULong, totalBytes: ULong) = Unit
    }

    private fun vault(): Vault = Vault.open(
        File(ctx.filesDir, "phase3-queue").apply { mkdirs() }.path,
        File(ctx.cacheDir, "phase3-queue").apply { mkdirs() }.path,
    ).also {
        if (it.state() == VaultState.NOT_CONFIGURED) {
            it.configure(requireNotNull(args.getString("url")), requireNotNull(args.getString("token")), "phase3-test-device")
        }
        it.unlockWithPassword(requireNotNull(args.getString("password")))
        it.syncNow()
    }

    private fun enqueue(vault: Vault, name: String) = vault.transferEnqueue(
        UploadRequest("0".repeat(32), name, "application/octet-stream", SIZE.toULong(),
            0L, 0L, 0u, 0u, 0uL, null, ConflictPolicy.SKIP),
    )

    private fun source(name: String) = object : ByteSource {
        private val salt = names.indexOf(name).also { require(it >= 0) } + 1
        override fun len() = SIZE.toULong()
        override fun read(offset: ULong, len: UInt): ByteArray {
            require(offset <= SIZE.toULong() && len.toULong() <= SIZE.toULong() - offset)
            return ByteArray(len.toInt()) { i -> ((offset.toInt() + i) * salt xor 0x5a).toByte() }
        }
    }

    private fun drain(vault: Vault, sources: Map<ULong, String>, progress: TransferProgress = quiet): UInt {
        val callbacks = object : TransferSources {
            override fun open(job: ULong): ByteSource = source(sources.getValue(job))
        }
        return CancelToken().use { vault.transferRunQueue(2u, callbacks, progress, it) }
    }

    private fun assertPublished(vault: Vault, name: String) {
        val job = vault.transferList(0u, 10u).single { it.name == name }
        assertEquals(TransferState.DONE, job.state)
        assertEquals(SIZE.toULong(), job.bytesDone)
        val node = vault.search(name, 0u, 2u).single()
        assertEquals(job.nodeId, node.id)
        vault.openFile(node.id).use { assertArrayEquals(source(name).read(0uL, SIZE.toUInt()), it.read(0uL, SIZE.toUInt())) }
    }

    @Test fun queueStopAfterAcknowledgement() {
        vault().use { vault ->
            val jobs = names.take(2).associateBy { enqueue(vault, it) }
            drain(vault, jobs, object : TransferProgress {
                override fun onProgress(bytesDone: ULong, totalBytes: ULong) {
                    if (bytesDone != totalBytes) return
                    check(bytesDone == (2 * SIZE).toULong())
                    // The driver has persisted both acknowledgements and has not entered log publication.
                    inst.sendStatus(2, Bundle().apply {
                        putString("queueAckBytes", bytesDone.toString())
                        putString("ownedPid", android.os.Process.myPid().toString())
                    })
                    CountDownLatch(1).await(90, TimeUnit.SECONDS)
                    error("Host did not stop the owned process at the queue acknowledgement barrier")
                }
            })
        }
        fail("Queue never acknowledged both jobs")
    }

    @Test fun queueResumeWithoutResending() {
        vault().use { vault ->
            val jobs = vault.transferList(0u, 10u)
            assertEquals(names.take(2).toSet(), jobs.map { it.name }.toSet())
            assertTrue(jobs.all {
                it.bytesDone == SIZE.toULong() && it.state in setOf(TransferState.QUEUED, TransferState.RUNNING)
            })
            assertEquals(2u, drain(vault, jobs.associate { it.id to it.name }))
            names.take(2).forEach { assertPublished(vault, it) }
            vault.lock()
        }
    }

    @Test fun queueReportsUploadAdmissionRefusal() {
        vault().use { vault ->
            val name = names.last()
            val id = enqueue(vault, name)
            val refusal = assertThrows(SsyncException.UploadBusy::class.java) { drain(vault, mapOf(id to name)) }
            assertTrue("Expected positive Retry-After hint: $refusal", (refusal.retryAfter?.toMillis() ?: 0L) > 0L)
            val job = vault.transferList(0u, 10u).single { it.id == id }
            assertEquals(TransferState.QUEUED, job.state)
            assertEquals(0uL, job.bytesDone)
        }
    }

    @Test fun queueRecoversAfterAdmissionBackoff() {
        vault().use { vault ->
            val name = names.last()
            val job = vault.transferList(0u, 10u).single { it.name == name }
            assertEquals(1u, drain(vault, mapOf(job.id to name)))
            assertPublished(vault, name)
        }
    }

    private companion object { const val SIZE = 8192 }
}
