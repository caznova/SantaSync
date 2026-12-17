package io.acaz.ssync

import java.io.File
import java.nio.file.Files
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

/** The host's encrypted, installation-bound job -> SAF source association (CLIENT_API §7.1). */
class TransferSourceStoreTest {
    private val dir: File get() = Files.createTempDirectory("sources-test").toFile()
    private val keyA = ByteArray(32) { it.toByte() }

    private fun sealed(dir: File) = dir.listFiles()!!.single { it.extension == "sealed" }

    private fun record(job: ULong, node: String = "node-$job", uri: String = "content://documents/document/primary%3ADownload%2FCedar-$job.bin", tree: String? = null) =
        TransferSourceStore.Record(job, node, uri, tree)

    @Test fun recordsRoundTripThroughLockAndUnlockOfTheSameVault() {
        val file = dir.resolve("transfer-sources")
        val store = TransferSourceStore(file)
        store.unlock(keyA)
        store.put(record(1uL, "n1", tree = "content://tree/primary%3ADownload"))
        store.put(record(2uL, "n2"))
        assertEquals(record(1uL, "n1", tree = "content://tree/primary%3ADownload"), store.resolve(1uL, "n1"))
        store.lock()
        assertFalse(store.unlocked)
        assertNull(store.resolve(1uL, "n1"))
        assertThrows(SsyncError.Locked::class.java) { store.put(record(3uL)) }
        store.unlock(keyA.copyOf())
        assertEquals(2, store.all().size)
        assertEquals(record(2uL, "n2"), store.resolve(2uL, "n2"))
        store.remove(1uL)
        assertEquals(1, store.all().size)
        store.lock()
        store.unlock(keyA.copyOf())
        assertNull(store.resolve(1uL, "n1"))
        assertNotNull(store.resolve(2uL, "n2"))
        // No temporary file is left beside the sealed store.
        assertEquals(setOf("generation", sealed(file).name), file.list()!!.toSet())
    }

    @Test fun aRecordResolvesOnlyTheJobItWasBoundTo() {
        val store = TransferSourceStore(dir.resolve("transfer-sources"))
        store.unlock(keyA)
        store.put(record(7uL, "node-of-job-7"))
        assertEquals(record(7uL, "node-of-job-7"), store.resolve(7uL, "node-of-job-7"))
        // A re-created store reuses job ids: its job 7 has another node id and must not resolve the stale source.
        assertNull(store.resolve(7uL, "node-of-a-new-job-7"))
        assertNull(store.resolve(7uL, ""))
        assertNull(store.resolve(8uL, "node-of-job-7"))
    }

    @Test fun anotherInstallationOfTheSameVaultCannotOpenCopiedRecords() {
        val old = dir.resolve("transfer-sources")
        val fresh = dir.resolve("transfer-sources")
        TransferSourceStore(old).apply { unlock(keyA); put(record(1uL, "n1")) }
        val store = TransferSourceStore(fresh)
        store.unlock(keyA)
        sealed(old).copyTo(fresh.resolve(sealed(old).name))
        store.unlock(keyA.copyOf())
        assertTrue(store.all().isEmpty())
        assertFalse(fresh.resolve(sealed(old).name).exists())
        store.put(record(1uL, "new"))
        assertEquals(record(1uL, "new"), store.resolve(1uL, "new"))
        assertFalse(sealed(old).name == sealed(fresh).name)
    }

    @Test fun corruptionDoesNotPoisonHealthyRecords() {
        val file = dir.resolve("transfer-sources")
        val store = TransferSourceStore(file)
        store.unlock(keyA)
        store.put(record(1uL))
        val damaged = sealed(file)
        damaged.writeBytes(damaged.readBytes().copyOf(17))
        store.put(record(2uL).copy(lastModified = 789L))
        store.unlock(keyA)
        assertNull(store.resolve(1uL, "node-1"))
        assertFalse(damaged.exists())
        assertEquals(789L, store.resolve(2uL, "node-2")!!.lastModified)
    }

    @Test fun transientSourceIsUsableButDoesNotSurviveLock() {
        val file = dir.resolve("transfer-sources")
        val store = TransferSourceStore(file)
        val r = record(1uL)
        store.unlock(keyA)
        store.put(r)
        store.put(r.copy(uri = "content://share/replacement"), persist = false)
        assertEquals("content://share/replacement", store.resolve(r.jobId, r.nodeId)?.uri)
        assertEquals(listOf("generation"), file.list()!!.toList())
        store.unlock(keyA)
        assertNull(store.resolve(r.jobId, r.nodeId))
    }

    @Test fun nothingPlaintextReachesDisk() {
        val file = dir.resolve("transfer-sources")
        val store = TransferSourceStore(file)
        store.unlock(keyA)
        val uri = "content://com.android.externalstorage.documents/document/primary%3ADownload%2FCedar-leaf-0001.txt"
        store.put(record(1uL, "0123456789abcdef0123456789abcdef", uri))
        val bytes = sealed(file).readBytes()
        for (needle in listOf("Cedar-leaf-0001", "content://", "externalstorage", "0123456789abcdef", "Download")) {
            assertFalse(needle, String(bytes, Charsets.ISO_8859_1).contains(needle))
        }
        // The key never appears in the file either (raw, hex or base64).
        val text = String(bytes, Charsets.ISO_8859_1)
        assertFalse(text.contains(String(keyA, Charsets.ISO_8859_1)))
        // Two saves of the same record seal differently (fresh nonce) but read back the same.
        val first = bytes.copyOf()
        store.put(record(1uL, "0123456789abcdef0123456789abcdef", uri))
        assertFalse(first.contentEquals(sealed(file).readBytes()))
        assertEquals(uri, store.resolve(1uL, "0123456789abcdef0123456789abcdef")!!.uri)
    }

    @Test fun wipeRemovesTheFileAndForgetsEverything() {
        val file = dir.resolve("transfer-sources")
        val store = TransferSourceStore(file)
        store.unlock(keyA)
        store.put(record(1uL))
        assertTrue(file.exists())
        store.wipe()
        assertFalse(file.exists())
        assertFalse(store.unlocked)
        store.wipe() // idempotent
        assertThrows(SsyncError.Locked::class.java) { store.put(record(2uL)) }
    }

    @Test fun hkdfMatchesRfc5869() {
        // RFC 5869 A.1: HKDF-SHA256, L = 32.
        val ikm = ByteArray(22) { 0x0b.toByte() }
        val salt = ByteArray(13) { it.toByte() }
        val info = ByteArray(10) { (0xf0 + it).toByte() }
        val okm = TransferSourceStore.hkdf(ikm, salt, info)
        assertEquals("3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf", okm.joinToString("") { "%02x".format(it.toInt() and 0xff) })
    }
}
