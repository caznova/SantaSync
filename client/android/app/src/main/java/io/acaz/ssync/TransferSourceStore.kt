package io.acaz.ssync

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.File
import java.io.IOException
import java.nio.ByteBuffer
import java.nio.file.Files
import java.nio.file.StandardCopyOption
import java.security.GeneralSecurityException
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.Mac
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

/**
 * The host's side of the encrypted queue. A document URI can contain a private name. Only
 * authenticated per-job records reach disk; the install nonce and record filenames disclose
 * neither URIs nor job IDs. The key combines this vault's session key with a nonce in noBackup.
 * Resolution also checks the random node ID allocated for the job, not just the reusable row ID.
 */
internal class TransferSourceStore(private val dir: File) {
    data class Record(
        val jobId: ULong,
        val nodeId: String,
        val uri: String,
        val tree: String?,
        val lastModified: Long? = null,
    )

    private val random = SecureRandom()
    private val install get() = dir.resolve("generation")
    private val temporary get() = dir.resolve("pending")
    private var key: ByteArray? = null
    private var names: ByteArray? = null
    private val records = HashMap<ULong, Record>()
    val unlocked: Boolean @Synchronized get() = key != null

    @Synchronized
    fun unlock(sessionKey: ByteArray) {
        lock()
        try {
            // The pre-delivery prototype used a single vault-key-only file at this path.
            // It was not installation-bound; never adopt it on a new installation.
            if (dir.isFile) Files.delete(dir.toPath())
            Files.createDirectories(dir.toPath())
            val existingSalt = if (install.isFile) runCatching { install.readBytes() }.getOrNull() else null
            val salt = if (existingSalt != null && existingSalt.size == KEY_BYTES) {
                existingSalt
            } else {
                ByteArray(KEY_BYTES).also {
                    random.nextBytes(it)
                    atomicWrite(install, it)
                }
            }
            key = hkdf(sessionKey, salt, RECORD_INFO)
            names = hkdf(sessionKey, salt, NAME_INFO)
            Files.deleteIfExists(temporary.toPath())
            for (file in files()) {
                if (!SEALED_NAME.matches(file.name)) continue
                val record = try { decode(file, checkNotNull(key)) }
                catch (_: GeneralSecurityException) { null }
                catch (_: java.io.EOFException) { null }
                catch (_: java.io.UTFDataFormatException) { null }
                if (record == null || file.name != fileName(record.jobId)) {
                    Files.deleteIfExists(file.toPath())
                } else records[record.jobId] = record
            }
        } catch (_: IOException) {
            lock()
            throw SsyncError.Io("Could not load transfer sources")
        } catch (_: GeneralSecurityException) {
            lock()
            throw SsyncError.Io("Could not load transfer sources")
        }
    }

    @Synchronized
    fun lock() {
        key?.fill(0)
        names?.fill(0)
        key = null
        names = null
        records.clear()
    }

    @Synchronized fun all(): List<Record> = records.values.toList()

    @Synchronized fun resolve(jobId: ULong, nodeId: String): Record? =
        records[jobId]?.takeIf { nodeId.isNotEmpty() && it.nodeId == nodeId }

    /** A nonpersistable picker or share stays usable in this session, with no on-disk URI. */
    @Synchronized
    fun put(record: Record, persist: Boolean = true) {
        val k = key ?: throw SsyncError.Locked()
        val file = dir.resolve(fileName(record.jobId))
        try {
            if (persist) atomicWrite(file, encode(record, k)) else Files.deleteIfExists(file.toPath())
        } catch (_: IOException) {
            throw SsyncError.Io("Could not record transfer source")
        } catch (_: GeneralSecurityException) {
            throw SsyncError.Io("Could not record transfer source")
        }
        records[record.jobId] = record
    }

    @Synchronized
    fun remove(jobId: ULong) {
        if (jobId !in records) return
        try {
            Files.deleteIfExists(dir.resolve(fileName(jobId)).toPath())
        } catch (_: IOException) {
            throw SsyncError.Io("Could not remove transfer source")
        }
        records.remove(jobId)
    }

    @Synchronized
    fun wipe() {
        lock()
        try {
            if (dir.isDirectory) for (file in files()) Files.deleteIfExists(file.toPath())
            Files.deleteIfExists(dir.toPath())
        } catch (_: IOException) {
            throw SsyncError.Io("Could not remove transfer sources")
        }
    }

    private fun files() = dir.listFiles() ?: throw IOException("Cannot list transfer sources")

    private fun fileName(id: ULong): String {
        val mac = Mac.getInstance("HmacSHA256")
        mac.init(SecretKeySpec(names ?: throw SsyncError.Locked(), "HmacSHA256"))
        val bytes = mac.doFinal(ByteBuffer.allocate(Long.SIZE_BYTES).putLong(id.toLong()).array())
        return bytes.joinToString("") { "%02x".format(it.toInt() and 0xff) } + ".sealed"
    }

    private fun encode(r: Record, k: ByteArray): ByteArray {
        val buf = ByteArrayOutputStream()
        DataOutputStream(buf).use { out ->
            out.writeLong(r.jobId.toLong())
            out.writeUTF(r.nodeId)
            out.writeUTF(r.uri)
            out.writeBoolean(r.tree != null)
            r.tree?.let(out::writeUTF)
            out.writeLong(r.lastModified ?: -1L)
        }
        val plain = buf.toByteArray()
        try {
            val nonce = ByteArray(NONCE_BYTES).also(random::nextBytes)
            val cipher = Cipher.getInstance(TRANSFORM)
            cipher.init(Cipher.ENCRYPT_MODE, SecretKeySpec(k, "AES"), GCMParameterSpec(TAG_BITS, nonce))
            cipher.updateAAD(MAGIC)
            return MAGIC + nonce + cipher.doFinal(plain)
        } finally { plain.fill(0) }
    }

    private fun decode(file: File, k: ByteArray): Record? {
        if (file.length() !in MIN_RECORD_BYTES.toLong()..MAX_RECORD_BYTES.toLong()) return null
        val sealed = file.readBytes()
        val end = MAGIC.size + NONCE_BYTES
        if (!sealed.copyOfRange(0, MAGIC.size).contentEquals(MAGIC)) return null
        val cipher = Cipher.getInstance(TRANSFORM)
        cipher.init(Cipher.DECRYPT_MODE, SecretKeySpec(k, "AES"), GCMParameterSpec(TAG_BITS, sealed.copyOfRange(MAGIC.size, end)))
        cipher.updateAAD(MAGIC)
        val plain = cipher.doFinal(sealed, end, sealed.size - end)
        try {
            return DataInputStream(ByteArrayInputStream(plain)).use { inp ->
                val job = inp.readLong().toULong()
                val node = inp.readUTF()
                val uri = inp.readUTF()
                val tree = if (inp.readBoolean()) inp.readUTF() else null
                val modified = inp.readLong().takeIf { it >= 0 }
                if (inp.available() != 0) null else Record(job, node, uri, tree, modified)
            }
        } finally { plain.fill(0) }
    }

    private fun atomicWrite(target: File, bytes: ByteArray) {
        temporary.outputStream().use { out ->
            out.write(bytes)
            try { out.fd.sync() } catch (_: java.io.SyncFailedException) { /* virtual/SDP fs */ }
        }
        try {
            Files.move(temporary.toPath(), target.toPath(), StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING)
        } catch (_: java.nio.file.AtomicMoveNotSupportedException) {
            Files.move(temporary.toPath(), target.toPath(), StandardCopyOption.REPLACE_EXISTING)
        }
    }

    companion object {
        private val MAGIC = "SSTR2".toByteArray(Charsets.US_ASCII)
        private const val KEY_BYTES = 32
        private const val NONCE_BYTES = 12
        private const val TAG_BITS = 128
        private val MIN_RECORD_BYTES = MAGIC.size + NONCE_BYTES + TAG_BITS / 8
        private const val MAX_RECORD_BYTES = 200_000 // three writeUTF strings plus fixed fields
        private const val TRANSFORM = "AES/GCM/NoPadding"
        private val SEALED_NAME = Regex("[0-9a-f]{64}\\.sealed")
        private val RECORD_INFO = "io.acaz.ssync transfer source records v2".toByteArray(Charsets.US_ASCII)
        private val NAME_INFO = "io.acaz.ssync transfer source names v2".toByteArray(Charsets.US_ASCII)

        /** HKDF-SHA256, one output block (L = 32). */
        internal fun hkdf(ikm: ByteArray, salt: ByteArray, info: ByteArray): ByteArray {
            val mac = Mac.getInstance("HmacSHA256")
            mac.init(SecretKeySpec(salt, "HmacSHA256"))
            val prk = mac.doFinal(ikm)
            try {
                mac.init(SecretKeySpec(prk, "HmacSHA256"))
                mac.update(info)
                mac.update(1.toByte())
                return mac.doFinal()
            } finally { prk.fill(0) }
        }
    }
}
