package io.acaz.ssync

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.nio.ByteBuffer
import java.nio.channels.FileChannel
import java.nio.file.Files
import java.nio.file.StandardCopyOption
import java.nio.file.StandardOpenOption
import java.security.GeneralSecurityException
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.Mac
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

/**
 * Encrypted durable metadata store for SAF exports.
 * Mirrors [TransferSourceStore]'s installation-bound encryption so neither URIs nor
 * node IDs are written in plaintext on disk, and all records are wiped on Forget.
 * Decrypted file payloads are streamed directly to the SAF destination and are never
 * staged in app-private storage.
 */
internal class DurableExportStore(
    private val dir: File,
) {
    data class NodeRef(
        val id: String,
        val displayName: String,
        val mime: String,
        val isDir: Boolean,
        val size: Long,
    )

    data class PublishedNode(
        val destUri: String,
        val sizeBytes: Long,
        val sha256: ByteArray,
    ) {
        override fun equals(other: Any?): Boolean {
            if (this === other) return true
            if (other !is PublishedNode) return false
            return destUri == other.destUri && sizeBytes == other.sizeBytes && sha256.contentEquals(other.sha256)
        }

        override fun hashCode(): Int {
            var result = destUri.hashCode()
            result = 31 * result + sizeBytes.hashCode()
            result = 31 * result + sha256.contentHashCode()
            return result
        }
    }

    data class ExportRecord(
        val jobId: String,
        val isTree: Boolean,
        val destUri: String,
        val nodes: List<NodeRef>,
        val publishedNodes: Map<String, PublishedNode> = emptyMap(),
        val totalBytes: Long = 0L,
        val grantPersisted: Boolean = true,
        /** URI -> destination tree that created it; never clean it under a relinked destination. */
        val pendingOwnedUris: Map<String, String> = emptyMap(),
        /** Durable pre-creation reservation; a crash can leave provider ownership uncertain. */
        val reservedSafNodes: Map<String, String> = emptyMap(),
        /** A terminal transfer with cleanup still pending must survive restart for cleanup retries. */
        val cleanupOnly: Boolean = false,
    )

    private val random = SecureRandom()
    private val install get() = dir.resolve("generation")
    private val temporary get() = dir.resolve("pending")
    private var key: ByteArray? = null
    private var names: ByteArray? = null
    private val records = LinkedHashMap<String, ExportRecord>()

    val unlocked: Boolean @Synchronized get() = key != null

    /** A locked/empty RAM map is not proof that durable ownership is empty. */
    @Synchronized
    fun hasReceipts(): Boolean = if (!dir.exists()) false else
        dir.listFiles()?.any { it.name != "generation" } ?: throw SsyncError.Io("Could not inspect export queue")

    @Synchronized
    fun unlock(sessionKey: ByteArray, strict: Boolean = false) {
        lock()
        try {
            if (dir.isFile) throw IOException("Export store path is not a directory")
            Files.createDirectories(dir.toPath())
            // Remove any legacy staging directory from prior versions.
            dir.resolve("stage").deleteRecursively()
            val salt = if (install.exists()) install.readBytes().also {
                if (it.size != KEY_BYTES) throw IOException("Invalid export store generation")
            } else ByteArray(KEY_BYTES).also {
                random.nextBytes(it)
                atomicWrite(install, it)
            }
            try {
                key = hkdf(sessionKey, salt, RECORD_INFO)
                names = hkdf(sessionKey, salt, NAME_INFO)
            } finally {
                salt.fill(0)
            }
            // A pending file or an unreadable sealed receipt may be the only durable
            // ownership record for a provider object. Never clear it on ordinary reopen.
            if (temporary.exists()) throw IOException("Uncommitted export receipt")
            for (file in dir.listFiles().orEmpty()) {
                if (!SEALED_NAME.matches(file.name)) {
                    if (file.name != "generation") throw IOException("Unknown export receipt")
                    continue
                }
                val record = try { decode(file, checkNotNull(key)) }
                catch (_: GeneralSecurityException) { null }
                catch (_: java.io.EOFException) { null }
                catch (_: java.io.UTFDataFormatException) { null }
                if (record == null || file.name != fileName(record.jobId)) {
                    throw IOException("Unauthenticated export receipt")
                } else {
                    records[record.jobId] = record
                }
            }
        } catch (_: IOException) {
            lock()
            throw SsyncError.Io("Could not load export queue")
        } catch (_: GeneralSecurityException) {
            lock()
            throw SsyncError.Io("Could not load export queue")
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

    @Synchronized
    fun all(): List<ExportRecord> = records.values.toList()

    @Synchronized
    fun get(jobId: String): ExportRecord? = records[jobId]

    @Synchronized
    fun put(record: ExportRecord) {
        val k = key ?: throw SsyncError.Locked()
        val file = dir.resolve(fileName(record.jobId))
        try {
            validateCounts(record)
            val bytes = encode(record, k)
            val unmaterialized = record.reservedSafNodes.values.count { '\u0000' !in it }
            val reserved = unmaterialized.toLong() * MAX_SAF_ENTRY_BYTES
            if (bytes.size.toLong() + reserved > MAX_RECORD_BYTES) throw IOException("Export receipt limit exceeded")
            atomicWrite(file, bytes)
            records[record.jobId] = record
        } catch (_: IOException) {
            throw SsyncError.Io("Could not record export job")
        } catch (_: GeneralSecurityException) {
            throw SsyncError.Io("Could not record export job")
        }
    }

    /** Reserve worst-case encoded room for a pending URI/publication before SAF creation. */
    @Synchronized
    fun reserveSafCreation(jobId: String, nodeId: String) {
        val current = records[jobId] ?: throw SsyncError.Io("Missing export receipt")
        if (current.reservedSafNodes.containsKey(nodeId)) throw SsyncError.Io("SAF ownership is uncertain")
        val unmaterializedReservations = current.reservedSafNodes.values.count { '\u0000' !in it }
        if (current.publishedNodes.size + current.reservedSafNodes.size >= MAX_NODES ||
            current.pendingOwnedUris.size + unmaterializedReservations >= MAX_NODES) {
            throw SsyncError.Io("Export receipt limit exceeded")
        }
        val encoded = try { encode(current, key ?: throw SsyncError.Locked()).size.toLong() }
        catch (_: Exception) { throw SsyncError.Io("Could not reserve export receipt") }
        val outstanding = (unmaterializedReservations + 1).toLong() * MAX_SAF_ENTRY_BYTES
        if (encoded + outstanding > MAX_RECORD_BYTES) {
            throw SsyncError.Io("Export receipt limit exceeded")
        }
        put(current.copy(reservedSafNodes = current.reservedSafNodes + (nodeId to current.destUri)))
    }

    @Synchronized
    fun recordSafCreated(jobId: String, nodeId: String, uri: String) {
        val existing = records[jobId] ?: throw SsyncError.Io("Missing export receipt")
        if (nodeId !in existing.reservedSafNodes) throw SsyncError.Io("Missing SAF reservation")
        val owner = existing.reservedSafNodes.getValue(nodeId)
        put(existing.copy(
            reservedSafNodes = existing.reservedSafNodes + (nodeId to "\u0000$uri"),
            pendingOwnedUris = existing.pendingOwnedUris + (uri to owner),
        ))
    }

    @Synchronized
    fun markNodePublished(jobId: String, nodeId: String, published: PublishedNode) {
        val existing = records[jobId] ?: return
        val nextPending = existing.pendingOwnedUris - published.destUri
        if (existing.publishedNodes[nodeId] == published && nextPending == existing.pendingOwnedUris && nodeId !in existing.reservedSafNodes) return
        put(
            existing.copy(
                publishedNodes = existing.publishedNodes + (nodeId to published),
                pendingOwnedUris = nextPending,
                reservedSafNodes = existing.reservedSafNodes - nodeId,
            )
        )
    }

    @Synchronized
    fun hasUncertainOwnership(jobId: String): Boolean = records[jobId]?.reservedSafNodes?.isNotEmpty() == true

    /** Explicitly confirmed abandonment of creations whose outcome this installation never learned.
     * Nothing is known about those documents, so nothing is asked about them: only the sealed local
     * reservation goes. Refuses while anything known remains outstanding; those stay fail-closed. */
    @Synchronized
    fun abandonUncertainSafNodes(jobId: String) {
        val existing = records[jobId] ?: return
        val unknown = existing.reservedSafNodes.filterValues { '\u0000' !in it }
        if (unknown.isEmpty()) return
        if (existing.pendingOwnedUris.isNotEmpty() || unknown.size != existing.reservedSafNodes.size) {
            throw SsyncError.Io(EXPORT_CLEANUP_FAILED)
        }
        // Nothing is asked of the provider: only the sealed local reservations go. A receipt
        // whose outstanding ownership was exactly these drops entirely, like a finished job;
        // anything else (proven publications) is kept until the ordinary wipe.
        val remaining = existing.copy(reservedSafNodes = existing.reservedSafNodes.filterValues { '\u0000' in it })
        if (remaining.publishedNodes.isEmpty() && remaining.pendingOwnedUris.isEmpty() && remaining.reservedSafNodes.isEmpty()) {
            removeRecord(jobId)
        } else {
            put(remaining)
        }
    }

    @Synchronized
    fun addPendingOwnedUri(jobId: String, uri: String) {
        val existing = records[jobId] ?: return
        if (uri in existing.pendingOwnedUris) return
        val unmaterializedReservations = existing.reservedSafNodes.values.count { '\u0000' !in it }
        if (existing.pendingOwnedUris.size + existing.reservedSafNodes.size >= MAX_NODES) {
            throw SsyncError.Io("Export receipt limit exceeded")
        }
        put(existing.copy(pendingOwnedUris = existing.pendingOwnedUris + (uri to existing.destUri)))
    }

    /** Remove only after the provider confirms deletion, and only under the tree that created it. */
    @Synchronized
    fun cleanupPendingOwnedUris(jobId: String, activeDestUri: String, delete: (String) -> Boolean) {
        val existing = records[jobId] ?: return
        var pending = existing.pendingOwnedUris
        for ((uri, ownerDestUri) in existing.pendingOwnedUris) {
            if (ownerDestUri != activeDestUri) continue
            val deleted = try { delete(uri) } catch (_: Exception) { false }
            if (deleted) pending = pending - uri
        }
        if (pending != existing.pendingOwnedUris) {
            val deleted = existing.pendingOwnedUris.keys - pending.keys
            val reservations = existing.reservedSafNodes.filterValues { reservation ->
                !reservation.startsWith('\u0000') || reservation.substring(1) !in deleted
            }
            put(existing.copy(pendingOwnedUris = pending, reservedSafNodes = reservations))
        }
        val latest = records[jobId] ?: return
        if (latest.cleanupOnly && latest.pendingOwnedUris.isEmpty() && latest.reservedSafNodes.isEmpty()) removeRecord(jobId)
    }

    @Synchronized
    fun clearNodePublished(jobId: String, nodeId: String) {
        val existing = records[jobId] ?: return
        if (nodeId !in existing.publishedNodes) return
        put(existing.copy(publishedNodes = existing.publishedNodes - nodeId))
    }

    @Synchronized
    fun updateDestUri(jobId: String, newDestUri: String, grantPersisted: Boolean) {
        val existing = records[jobId] ?: return
        put(
            existing.copy(
                destUri = newDestUri,
                grantPersisted = grantPersisted,
                publishedNodes = emptyMap(),
                // Known URIs in another tree remain in pendingOwnedUris for cleanup, but
                // their reservations must not block creating a replacement in this tree.
                // Keep unknown outcomes reserved: no returned URI proved ownership.
                reservedSafNodes = existing.reservedSafNodes.filterValues { reservation ->
                    val owner = if (reservation.startsWith('\u0000')) {
                        existing.pendingOwnedUris[reservation.substring(1)]
                    } else null
                    owner == null || owner == newDestUri
                },
                cleanupOnly = false,
            )
        )
    }

    @Synchronized
    fun remove(jobId: String) {
        if (names == null) throw SsyncError.Locked()
        val existing = records[jobId] ?: return
        if (existing.pendingOwnedUris.isNotEmpty() || existing.reservedSafNodes.isNotEmpty()) {
            put(existing.copy(cleanupOnly = true))
            return
        }
        removeRecord(jobId)
    }

    @Synchronized
    fun finish(jobId: String) = remove(jobId)

    private fun removeRecord(jobId: String) {
        records.remove(jobId)
        runCatching { Files.deleteIfExists(dir.resolve(fileName(jobId)).toPath()) }
    }

    @Synchronized
    fun wipe() {
        lock()
        if (!dir.deleteRecursively() && dir.exists()) throw SsyncError.Io("Could not erase export queue")
    }

    private fun fileName(jobId: String): String {
        val n = checkNotNull(names)
        val mac = Mac.getInstance("HmacSHA256").apply {
            init(SecretKeySpec(n, "HmacSHA256"))
        }.doFinal(jobId.toByteArray(Charsets.UTF_8))
        return mac.take(16).joinToString("") { "%02x".format(it) } + ".exp"
    }

    private fun validateCounts(record: ExportRecord) {
        val unmaterializedReservations = record.reservedSafNodes.values.count { '\u0000' !in it }
        if (record.nodes.size > MAX_NODES || record.publishedNodes.size > MAX_NODES ||
            record.pendingOwnedUris.size > MAX_NODES || record.reservedSafNodes.size > MAX_NODES ||
            record.publishedNodes.size + record.reservedSafNodes.size > MAX_NODES ||
            record.pendingOwnedUris.size + unmaterializedReservations > MAX_NODES) {
            throw IOException("Export receipt count limit exceeded")
        }
    }

    private fun encode(record: ExportRecord, key: ByteArray): ByteArray {
        val plain = object : ByteArrayOutputStream() {
            override fun write(b: Int) {
                if (count + 1 > MAX_RECORD_BYTES - NONCE_BYTES - GCM_TAG_BYTES) throw IOException("Export receipt limit exceeded")
                super.write(b)
            }
            override fun write(b: ByteArray, off: Int, len: Int) {
                if (count.toLong() + len > MAX_RECORD_BYTES - NONCE_BYTES - GCM_TAG_BYTES) throw IOException("Export receipt limit exceeded")
                super.write(b, off, len)
            }
            fun zeroize() { buf.fill(0) }
        }
        var plainBytes: ByteArray? = null
        return try {
            DataOutputStream(plain).use { out ->
                out.writeInt(FORMAT_VERSION)
                out.writeUTF(record.jobId)
                out.writeBoolean(record.isTree)
                out.writeUTF(record.destUri)
                out.writeLong(record.totalBytes)
                out.writeBoolean(record.grantPersisted)
                out.writeInt(record.nodes.size)
                for (n in record.nodes) {
                    out.writeUTF(n.id)
                    out.writeUTF(n.displayName)
                    out.writeUTF(n.mime)
                    out.writeBoolean(n.isDir)
                    out.writeLong(n.size)
                }
                out.writeInt(record.publishedNodes.size)
                for ((nodeId, pub) in record.publishedNodes) {
                    out.writeUTF(nodeId)
                    out.writeUTF(pub.destUri)
                    out.writeLong(pub.sizeBytes)
                    out.writeInt(pub.sha256.size)
                    out.write(pub.sha256)
                }
                out.writeInt(record.pendingOwnedUris.size)
                for ((uri, ownerDestUri) in record.pendingOwnedUris) {
                    out.writeUTF(uri)
                    out.writeUTF(ownerDestUri)
                }
                out.writeInt(record.reservedSafNodes.size)
                for ((nodeId, ownerUri) in record.reservedSafNodes) {
                    out.writeUTF(nodeId)
                    out.writeUTF(ownerUri)
                }
                out.writeBoolean(record.cleanupOnly)
            }
            val bytes = plain.toByteArray().also { plainBytes = it }
            val iv = ByteArray(NONCE_BYTES).also { random.nextBytes(it) }
            val cipher = Cipher.getInstance("AES/GCM/NoPadding").apply {
                init(Cipher.ENCRYPT_MODE, SecretKeySpec(key, "AES"), GCMParameterSpec(128, iv))
            }
            val body = cipher.doFinal(bytes)
            ByteBuffer.allocate(iv.size + body.size).put(iv).put(body).array()
        } finally {
            plain.zeroize()
            plainBytes?.fill(0)
        }
    }

    private fun decode(file: File, key: ByteArray): ExportRecord? {
        if (file.length() !in (NONCE_BYTES + 1).toLong()..MAX_RECORD_BYTES) return null
        val bytes = file.inputStream().use { input ->
            val output = ByteArrayOutputStream()
            val buffer = ByteArray(8192)
            while (true) {
                val count = input.read(buffer)
                if (count < 0) break
                if (output.size().toLong() + count > MAX_RECORD_BYTES) return null
                output.write(buffer, 0, count)
            }
            output.toByteArray()
        }
        if (bytes.size <= NONCE_BYTES) return null
        val iv = bytes.copyOfRange(0, NONCE_BYTES)
        val body = bytes.copyOfRange(NONCE_BYTES, bytes.size)
        val plain = Cipher.getInstance("AES/GCM/NoPadding").apply {
            init(Cipher.DECRYPT_MODE, SecretKeySpec(key, "AES"), GCMParameterSpec(128, iv))
        }.doFinal(body)
        return try {
            DataInputStream(ByteArrayInputStream(plain)).use { inp ->
                val formatVersion = inp.readInt()
                if (formatVersion !in MIN_FORMAT_VERSION..FORMAT_VERSION) return null
                val jobId = inp.readUTF()
                val isTree = inp.readBoolean()
                val destUri = inp.readUTF()
                val totalBytes = inp.readLong()
                val grantPersisted = inp.readBoolean()
                val nodeCount = inp.readInt()
                if (nodeCount !in 0..MAX_NODES) return null
                val nodes = ArrayList<NodeRef>(nodeCount)
                repeat(nodeCount) {
                    nodes.add(
                        NodeRef(
                            id = inp.readUTF(),
                            displayName = inp.readUTF(),
                            mime = inp.readUTF(),
                            isDir = inp.readBoolean(),
                            size = inp.readLong(),
                        )
                    )
                }
                val pubCount = inp.readInt()
                if (pubCount !in 0..MAX_NODES) return null
                val published = LinkedHashMap<String, PublishedNode>(pubCount)
                repeat(pubCount) {
                    val nodeId = inp.readUTF()
                    val pubUri = inp.readUTF()
                    val sizeBytes = inp.readLong()
                    val hashLen = inp.readInt()
                    if (hashLen !in 0..64) return null
                    val sha = ByteArray(hashLen)
                    inp.readFully(sha)
                    published[nodeId] = PublishedNode(pubUri, sizeBytes, sha)
                }
                val pendingCount = inp.readInt()
                if (pendingCount !in 0..MAX_NODES) return null
                val pendingOwnedUris = LinkedHashMap<String, String>(pendingCount)
                repeat(pendingCount) {
                    val uri = inp.readUTF()
                    val ownerDestUri = if (formatVersion >= 4) inp.readUTF() else destUri
                    pendingOwnedUris[uri] = ownerDestUri
                }
                val reservedSafNodes = LinkedHashMap<String, String>()
                if (formatVersion >= 5) {
                    val reservedCount = inp.readInt()
                    if (reservedCount !in 0..MAX_NODES) return null
                    repeat(reservedCount) { reservedSafNodes[inp.readUTF()] = inp.readUTF() }
                }
                val cleanupOnly = formatVersion >= 4 && inp.readBoolean()
                if (inp.available() != 0) return null
                val unmaterializedReservations = reservedSafNodes.values.count { '\u0000' !in it }
                if (nodes.size > MAX_NODES || published.size > MAX_NODES ||
                    pendingOwnedUris.size > MAX_NODES || reservedSafNodes.size > MAX_NODES ||
                    published.size + reservedSafNodes.size > MAX_NODES ||
                    pendingOwnedUris.size + unmaterializedReservations > MAX_NODES) return null
                ExportRecord(jobId, isTree, destUri, nodes, published, totalBytes, grantPersisted, pendingOwnedUris, reservedSafNodes, cleanupOnly)
            }
        } finally {
            plain.fill(0)
        }
    }

    private fun atomicWrite(target: File, bytes: ByteArray) {
        if (temporary.exists()) throw IOException("Uncommitted export receipt")
        FileOutputStream(temporary).use { out ->
            out.write(bytes)
            try { out.fd.sync() } catch (_: java.io.SyncFailedException) { /* virtual/SDP fs */ }
        }
        try {
            Files.move(temporary.toPath(), target.toPath(), StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE)
        } catch (_: java.nio.file.AtomicMoveNotSupportedException) {
            Files.move(temporary.toPath(), target.toPath(), StandardCopyOption.REPLACE_EXISTING)
        }
        runCatching {
            FileChannel.open(dir.toPath(), StandardOpenOption.READ).use { it.force(true) }
        }
    }

    private fun hkdf(ikm: ByteArray, salt: ByteArray, info: ByteArray): ByteArray {
        val prk = Mac.getInstance("HmacSHA256").run {
            init(SecretKeySpec(salt, "HmacSHA256"))
            doFinal(ikm)
        }
        return try {
            Mac.getInstance("HmacSHA256").run {
                init(SecretKeySpec(prk, "HmacSHA256"))
                update(info)
                update(1.toByte())
                doFinal()
            }
        } finally {
            prk.fill(0)
        }
    }

    companion object {
        private const val KEY_BYTES = 32
        private const val NONCE_BYTES = 12
        private const val MIN_FORMAT_VERSION = 3
        private const val FORMAT_VERSION = 5
        internal const val MAX_RECORD_BYTES = 16L * 1024L * 1024L
        internal const val MAX_NODES = 100_000
        // A created SAF object adds a pending URI/owner pair and that URI to its reservation.
        private const val MAX_SAF_ENTRY_BYTES = 3L * 65_537L + 256L
        private const val GCM_TAG_BYTES = 16L
        private val SEALED_NAME = Regex("[0-9a-f]{32}\\.exp")
        private val RECORD_INFO = "ssync-export-record-v1".toByteArray(Charsets.UTF_8)
        private val NAME_INFO = "ssync-export-name-v1".toByteArray(Charsets.UTF_8)
    }
}
