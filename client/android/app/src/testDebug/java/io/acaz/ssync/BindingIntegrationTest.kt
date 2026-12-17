package io.acaz.ssync

import java.io.File
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import javax.imageio.ImageIO
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import uniffi.ssync_ffi.ByteSource
import uniffi.ssync_ffi.CancelToken
import uniffi.ssync_ffi.ConflictPolicy
import uniffi.ssync_ffi.PasswordAuth
import uniffi.ssync_ffi.TransferProgress
import uniffi.ssync_ffi.UploadRequest
import uniffi.ssync_ffi.UploadStatus
import uniffi.ssync_ffi.LocalState as NativeLocal
import uniffi.ssync_ffi.NodeKind as NativeKind
import uniffi.ssync_ffi.PinState as NativePin
import uniffi.ssync_ffi.SortKey as NativeSort
import uniffi.ssync_ffi.SsyncException
import uniffi.ssync_ffi.ConflictKind
import uniffi.ssync_ffi.Vault
import uniffi.ssync_ffi.VaultState as NativeState

/** Only run by :app:bindingIntegrationTest, with desktop JNA and the release host cdylib. */
class BindingIntegrationTest {
    @get:Rule val temp = TemporaryFolder()

    @Test fun rateLimitMappingPreservesNullableHintInBothDirections() {
        for (millis in listOf(null, 0L, 1_000L, 3_600_000L)) {
            val native = SsyncException.RateLimited(millis?.let { java.time.Duration.ofMillis(it) })
            val app = native.app() as SsyncError.RateLimited
            assertEquals(millis, app.retryAfterMillis)
            assertEquals("rate_limited", app.message)
            assertSame(native, app.cause)
            assertEquals(native.retryAfter, (app.native() as SsyncException.RateLimited).retryAfter)
            val converter = uniffi.ssync_ffi.FfiConverterTypeSsyncError
            val roundTrip = converter.lift(converter.lower(app.native())) as SsyncException.RateLimited
            assertEquals(native.retryAfter, roundTrip.retryAfter)
            val busy = SsyncException.UploadBusy(native.retryAfter).app() as SsyncError.UploadBusy
            assertEquals(millis, busy.retryAfterMillis)
            assertTrue(busy.native() is SsyncException.UploadBusy)
        }
    }

    /** Actual generated JNA error lift and the production app adapter, not just constructors. */
    @Test(timeout = 30_000) fun rateLimitedConfigureThroughGeneratedBindingAndAppAdapter() {
        java.net.ServerSocket(0, 16, java.net.InetAddress.getLoopbackAddress()).use { server ->
            server.soTimeout = 10_000
            val calls = java.util.concurrent.atomic.AtomicInteger()
            val executor = java.util.concurrent.Executors.newSingleThreadExecutor()
            val peer = executor.submit {
                repeat(2) {
                    server.accept().use { socket ->
                        socket.soTimeout = 5_000
                        val reader = socket.getInputStream().bufferedReader()
                        assertTrue(checkNotNull(reader.readLine()).startsWith("GET /v1/vault "))
                        while (!checkNotNull(reader.readLine()).isEmpty()) { }
                        calls.incrementAndGet()
                        val body = """{"error":{"code":"rate_limited","message":"fixture"}}"""
                        socket.getOutputStream().write(("HTTP/1.1 429 Too Many Requests\r\n" +
                            "Content-Type: application/json\r\nRetry-After: 90\r\nConnection: close\r\n" +
                            "Content-Length: ${body.toByteArray().size}\r\n\r\n$body").toByteArray())
                    }
                }
            }
            try {
                val url = "http://127.0.0.1:${server.localPort}"
                Vault.open(temp.newFolder("rate-native-data").path, temp.newFolder("rate-native-cache").path).use { v ->
                    val error = assertThrows(SsyncException.RateLimited::class.java) { v.configure(url, "ssync-in-process-test-only-token-1", "rate") }
                    assertEquals(java.time.Duration.ofSeconds(90), error.retryAfter)
                }
                val app = SsyncVault.open(temp.newFolder("rate-app-data").path, temp.newFolder("rate-app-cache").path)
                val error = assertThrows(SsyncError.RateLimited::class.java) { app.configure(url, "ssync-in-process-test-only-token-1", "rate") }
                assertEquals(90_000L, error.retryAfterMillis)
                assertTrue(error.cause is SsyncException.RateLimited)
                assertEquals(R.string.err_rate_limited, error.messageId())
                peer.get(10, TimeUnit.SECONDS)
                assertEquals(2, calls.get()) // one request per configure; no inline busy/network retry
            } finally {
                server.close()
                executor.shutdownNow()
            }
        }
    }

    @Test(timeout = 90_000) fun streamCallbacksAgainstNewVault() {
        val peer = ProcessBuilder(checkNotNull(System.getProperty("ssync.fixture")), "--empty")
            .redirectError(ProcessBuilder.Redirect.INHERIT).start()
        try {
            val lines = peer.inputStream.bufferedReader()
            val url = checkNotNull(lines.readLine())
            val token = checkNotNull(lines.readLine())
            Vault.open(temp.newFolder("new-data").absolutePath, temp.newFolder("new-cache").absolutePath).use { v ->
                val recovery = v.createVault(url, token, "jvm", "initial")
                val payload = byteArrayOf(3, 4, 5)
                val source = object : ByteSource {
                    override fun len() = payload.size.toULong()
                    override fun read(offset: ULong, len: UInt) = payload.copyOfRange(offset.toInt(), offset.toInt() + len.toInt())
                }
                val done = mutableListOf<ULong>()
                val progress = object : TransferProgress {
                    override fun onProgress(bytesDone: ULong, totalBytes: ULong) { done.add(bytesDone) }
                }
                val req = UploadRequest(ROOT_ID, "file", "text/plain", source.len(), 0, 0, 0u, 0u, 0uL, null, ConflictPolicy.SKIP)
                CancelToken().use { cancel ->
                    val result = v.uploadStream(req, source, progress, cancel)
                    assertEquals(UploadStatus.UPLOADED, result.status)
                    assertEquals(listOf(0uL, 3uL), done)
                    assertArrayEquals(payload, v.readFileRange(result.node.id, 0uL, 3u))
                    cancel.cancel()
                    assertThrows(SsyncException.Cancelled::class.java) { v.uploadStream(req, source, progress, cancel) }
                }
                val auth = PasswordAuth.RecoveryKey(recovery)
                assertFalse(auth.toString().contains(recovery))
                v.changePassword(auth, "changed")
                v.lock()
                v.unlockWithPassword("changed")
            }
        } finally {
            peer.outputStream.close()
            if (!peer.waitFor(10, TimeUnit.SECONDS)) peer.destroyForcibly().waitFor()
        }
    }

    /** The app adapter's writer controls round-trip through the native encrypted store and survive lock. */
    @Test(timeout = 30_000) fun writerOptionsPersistAcrossLockThroughAppAdapter() {
        val peer = ProcessBuilder(checkNotNull(System.getProperty("ssync.fixture")), "--empty")
            .redirectError(ProcessBuilder.Redirect.INHERIT).start()
        try {
            val lines = peer.inputStream.bufferedReader()
            val app = SsyncVault.open(temp.newFolder("writer-data").absolutePath, temp.newFolder("writer-cache").absolutePath)
            app.createVault(checkNotNull(lines.readLine()), checkNotNull(lines.readLine()), "writer-jvm", "initial")
            assertEquals(WriterSettings(compression = true, delta = true), app.writerOptions())
            app.setWriterOptions(WriterSettings(compression = false, delta = false))
            assertEquals(WriterSettings(compression = false, delta = false), app.writerOptions())
            app.lock()
            assertThrows(SsyncError.Locked::class.java) { app.writerOptions() }
            assertThrows(SsyncError.Locked::class.java) { app.setWriterOptions(WriterSettings()) }
            app.unlock_with_password("initial")
            assertEquals(WriterSettings(compression = false, delta = false), app.writerOptions())
            app.setWriterOptions(WriterSettings(compression = true, delta = false))
            assertEquals(WriterSettings(compression = true, delta = false), app.writerOptions())
            app.lock()
        } finally {
            peer.outputStream.close()
            if (!peer.waitFor(10, TimeUnit.SECONDS)) peer.destroyForcibly().waitFor()
        }
    }

    @Test(timeout = 30_000) fun appQueuePropagatesCallerCancellation() {
        val peer = ProcessBuilder(checkNotNull(System.getProperty("ssync.fixture")), "--empty")
            .redirectError(ProcessBuilder.Redirect.INHERIT).start()
        try {
            val lines = peer.inputStream.bufferedReader()
            val app = SsyncVault.open(temp.newFolder("queue-data").absolutePath, temp.newFolder("queue-cache").absolutePath)
            app.createVault(checkNotNull(lines.readLine()), checkNotNull(lines.readLine()), "queue-jvm", "initial")
            val payload = byteArrayOf(4, 8, 15)
            val id = app.transferEnqueue(ROOT_ID, "queue.bin", payload.size.toULong(), 0L)
            val stop = AtomicBoolean()
            var opened = 0
            assertThrows(SsyncError.Cancelled::class.java) {
                app.transferRunQueue(1u, { job ->
                    assertEquals(id, job)
                    opened++
                    stop.set(true)
                    throw SsyncError.Cancelled()
                }, cancel = UploadCancel(stop::get))
            }
            assertEquals(1, opened)
            assertEquals(TransferJobState.Queued, app.transferList(0u, 1u).single().state)
            val source = object : UploadByteSource {
                override fun len() = payload.size.toULong()
                override fun read(offset: ULong, len: UInt) = payload.copyOfRange(offset.toInt(), offset.toInt() + len.toInt())
            }
            assertEquals(1u, app.transferRunQueue(1u, { source }))
            val node = app.lookupExactChildren(ROOT_ID, "queue.bin").single()
            assertArrayEquals(payload, app.readFileRange(node.id, 0u, 3u))
            app.lock()
        } finally {
            peer.outputStream.close()
            if (!peer.waitFor(10, TimeUnit.SECONDS)) peer.destroyForcibly().waitFor()
        }
    }

    @Test(timeout = 180_000) fun readOnlyClientAgainstLoopbackPeer() {
        val peer = ProcessBuilder(checkNotNull(System.getProperty("ssync.fixture")))
            .redirectError(ProcessBuilder.Redirect.INHERIT).start()
        try {
            val reader = peer.inputStream.bufferedReader()
            val url = checkNotNull(reader.readLine()) { "fixture exited before startup" }
            val token = checkNotNull(reader.readLine())
            val password = checkNotNull(reader.readLine())
            val tree = File(checkNotNull(reader.readLine()))
            val data = temp.newFolder("data").absolutePath
            val cache = temp.newFolder("cache").absolutePath
            Vault.open(data, cache).use { v ->
                assertEquals(NativeState.NOT_CONFIGURED, v.state())
                val info = v.probeServer(url, token)
                assertEquals(1u, info.protocol)
                assertTrue(info.vaultInitialized)
                assertEquals(NativeState.NOT_CONFIGURED, v.state())
                v.configure(url, token, "host-jvm")
                assertEquals(NativeState.LOCKED, v.state())
                assertThrows(SsyncException.WrongPassword::class.java) { v.unlockWithPassword("wrong") }
                v.unlockWithPassword(password)
                assertTrue(v.waitForChanges(0u))
                val update = v.syncNow()
                assertTrue(update.changed && update.appliedRecords > 0uL)
                assertEquals(update.headSeq, update.appliedRecords)
                assertEquals(0uL, update.rejectedRecords)
                assertFalse(v.waitForChanges(0u))

                val (album, outside) = v.listChildren(ROOT_ID, NativeSort.NAME, false, 0u, 10u)
                assertEquals(NativeKind.DIR, album.kind)
                assertEquals("ภาพถ่าย", album.displayName)
                assertEquals("cache-only.txt", outside.name)
                val year = v.listChildren(album.id, NativeSort.NAME, false, 0u, 1u).single()
                val photo = v.search("ทะเล", 0u, 1u).single()
                assertEquals("ทะเล.jpg", photo.name)
                assertEquals(listOf(album.id, year.id), v.ancestors(photo.id).map { it.id })
                val big = v.search("CHUNKS", 0u, 1u).single()
                val files = listOf(photo, big)
                assertEquals(2uL, v.childCount(year.id))
                for (key in NativeSort.entries) {
                    val expected = when (key) {
                        NativeSort.NAME -> files.sortedBy { it.name }
                        NativeSort.SIZE -> files.sortedBy { it.size }
                        NativeSort.MTIME -> files.sortedWith(compareBy({ it.mtimeMs }, { it.displayName }))
                        NativeSort.TAKEN_AT -> files.sortedWith(compareBy({ it.takenAtMs }, { it.displayName }))
                    }
                    assertEquals(expected, v.listChildren(year.id, key, false, 0u, 10u))
                }
                assertEquals(big.id, v.listChildren(year.id, NativeSort.SIZE, true, 0u, 1u).single().id)
                assertTrue(photo.hasThumb)
                val thumb = checkNotNull(v.thumbnail(photo.id))
                assertEquals(0xff, thumb.first().toInt() and 255)
                assertEquals(0xd8, thumb[1].toInt() and 255)
                val decoded = checkNotNull(ImageIO.read(thumb.inputStream()))
                assertTrue(decoded.width in 1..512 && decoded.height in 1..512)
                assertNull(v.thumbnail(big.id))
                val source = tree.resolve("ภาพถ่าย/2025/many-chunks.bin")
                val bytes = source.readBytes()
                assertEquals(bytes.size.toULong(), big.size)
                val offset = 4 * 1024 * 1024 - 19
                assertArrayEquals(bytes.copyOfRange(offset, offset + 71), v.readFile(big.id, offset.toULong(), 71u))
                assertEquals(NativeLocal.PARTIAL, v.getNode(big.id).local)
                val export = temp.root.resolve("export.bin")
                v.exportFile(big.id, export.absolutePath)
                assertArrayEquals(bytes, export.readBytes())
                val key = v.exportSessionKey()
                try {
                    assertEquals(32, key.size)
                    v.lock()
                    assertThrows(SsyncException.Locked::class.java) { v.readFile(big.id, 0uL, 1u) }
                    v.unlockWithSessionKey(key)
                } finally { key.fill(0) }

                // Drop the export's cached chunks so multiple steps really fetch data.
                assertTrue(v.clearCache() > big.size)
                v.setPinned(album.id, true)
                assertEquals(NativePin.INHERITED, v.getNode(big.id).pin)
                var steps = 0
                do {
                    val progress = v.pinDownloadStep(65_536uL)
                    assertTrue(++steps <= 10)
                    assertTrue(progress.storedBytes > 0uL)
                    assertTrue(progress.downloadedBytes >= progress.storedBytes)
                    if (progress.done) {
                        assertEquals(0uL, progress.remainingBytes)
                        assertEquals(0uL, progress.remainingFiles)
                    }
                } while (!progress.done)
                assertTrue(steps > 1)
                val pin = v.listPins(0u, 1000u).single()
                assertEquals(album.id, pin.node.id)
                assertEquals(2uL, pin.localFileCount)
                assertEquals(pin.totalBytes, pin.localBytes)
                assertEquals(pin.totalBytes, v.folderStats(album.id).localBytes)
                val unpinned = tree.resolve(outside.name).readBytes()
                assertArrayEquals(unpinned, v.readFile(outside.id, 0uL, 100u))
                val before = v.storageStats()
                assertTrue(before.pinnedBytes >= pin.totalBytes && before.thumbBytes > 0uL && before.indexBytes > 0uL)
                assertTrue(before.cacheBytes >= unpinned.size.toULong())
                assertEquals(before.cacheBytes, v.evictCache(ULong.MAX_VALUE))
                assertEquals(before.pinnedBytes, v.storageStats().pinnedBytes)
                assertEquals(NativeLocal.FULL, v.getNode(big.id).local)
                assertEquals(0uL, v.storageStats().cacheBytes)
                assertArrayEquals(unpinned, v.readFile(outside.id, 0uL, 100u))
                assertEquals(before.cacheBytes, v.clearCache())
                assertEquals(0uL, v.clearCache())
            }

            // Same persisted state through the actual installable build's factory/app adapter.
            val app = SsyncVault.open(data, cache)
            assertEquals(VaultState.Locked, app.state())
            assertThrows(SsyncError.Locked::class.java) { app.list_pins(0u, 1000u) }
            app.unlock_with_password(password)
            val pin = app.list_pins(0u, 1000u).single()
            assertEquals(PinState.Pinned, pin.node.pin)
            assertEquals(LocalState.Full, app.search("ทะเล", 0u, 1u).single().local)
            assertEquals("ภาพถ่าย", app.list_children(ROOT_ID, SortKey.TakenAt, true, 0u, 1u).single().display_name)
            assertThrows(SsyncError.InvalidArgument::class.java) { app.get_node("not a node id") }
            for (invalid in listOf(ROOT_ID, "F".repeat(32))) {
                assertThrows(SsyncError.InvalidArgument::class.java) { app.open_file(invalid) }
            }
            val selected = app.search("CHUNKS", 0u, 1u).single()
            app.open_file(selected.id).use { original ->
                assertEquals(selected.id, original.version?.id)
                val head = app.sync_now().head_seq
                app.open_file(selected.id).use { again -> assertEquals(original.version, again.version) }
                app.open_file(app.search("ทะเล", 0u, 1u).single().id).use { other ->
                    assertNotEquals(original.version, other.version)
                }
                // Obstruct a shard, not the cache root or the encrypted index. The
                // pin inventory must fail without making the index sync unusable.
                val blockedShard = (0..255).asSequence().map { File(cache, "blobs/%02x".format(it)) }
                    .first { !it.exists() }
                assertTrue(blockedShard.createNewFile())
                try {
                    assertThrows(SsyncError.Io::class.java) { app.pin_download_step(0u) }
                    val synced = app.sync_now()
                    assertEquals(head, synced.head_seq)
                    assertFalse(synced.changed)
                } finally {
                    assertTrue(blockedShard.delete())
                }
                assertTrue(app.pin_download_step(0u).done)
                app.lock()
                assertThrows(SsyncError.Locked::class.java) { original.size() }
            }
        } finally {
            peer.outputStream.close()
            if (!peer.waitFor(10, TimeUnit.SECONDS)) peer.destroyForcibly().waitFor()
        }
    }

    private fun openVault(path: java.io.File): Vault =
        Vault.open(path.resolve("data").absolutePath, path.resolve("cache").absolutePath)

    private fun byteSource(bytes: ByteArray) = object : ByteSource {
        override fun len() = bytes.size.toULong()
        override fun read(offset: ULong, len: UInt) =
            bytes.copyOfRange(offset.toInt(), minOf(bytes.size, offset.toInt() + len.toInt()))
    }

    private val noop = object : TransferProgress {
        override fun onProgress(bytesDone: ULong, totalBytes: ULong) {}
    }

    private fun startPeer(): Triple<Process, String, String> {
        val p = ProcessBuilder(checkNotNull(System.getProperty("ssync.fixture")), "--empty")
            .redirectError(ProcessBuilder.Redirect.INHERIT).start()
        val br = p.inputStream.bufferedReader()
        val url = checkNotNull(br.readLine()) { "fixture exited before startup" }
        val token = checkNotNull(br.readLine())
        return Triple(p, url, token)
    }

    /** Fresh fixture peer + a vault created against it with the "initial" password. */
    private fun withVault(block: (Vault) -> Unit) = withVaultDir { v, _ -> block(v) }

    /** The same, with the vault's `data` directory, which the managed helper reads from. */
    private fun withVaultDir(block: (Vault, File) -> Unit) {
        val (peer, url, token) = startPeer()
        try {
            val root = temp.newFolder()
            val v = openVault(root)
            v.createVault(url, token, "jvm", "initial")
            block(v, root.resolve("data"))
        } finally {
            peer.outputStream.close()
            if (!peer.waitFor(10, TimeUnit.SECONDS)) peer.destroyForcibly().waitFor()
        }
    }

    private fun uploadTo(v: Vault, parent: String, name: String, bytes: ByteArray, policy: ConflictPolicy) =
        v.uploadStream(
            UploadRequest(parent, name, "application/octet-stream", bytes.size.toULong(), 1_700_000_000_000, 0, 0u, 0u, 0u, null, policy),
            byteSource(bytes), noop, CancelToken(),
        ).status

    @Test(timeout = 90_000) fun createVaultAndServerStats() {
        val (peer, url, token) = startPeer()
        try {
            val v = openVault(temp.newFolder())
            assertEquals(NativeState.NOT_CONFIGURED, v.state())
            val recovery = v.createVault(url, token, "jvm", "initial")
            assertTrue("recovery key returned", recovery.isNotBlank())
            assertEquals(NativeState.UNLOCKED, v.state())
            val stats = v.serverStats()
            assertEquals(1u, stats.protocol)
            assertTrue(stats.vaultInitialized)
            val again = runCatching { v.createVault(url, token, "jvm", "second") }.exceptionOrNull()
            assertTrue("expected AlreadyInitialized, got $again", again is SsyncException.AlreadyInitialized)
        } finally {
            peer.outputStream.close()
            if (!peer.waitFor(10, TimeUnit.SECONDS)) peer.destroyForcibly().waitFor()
        }
    }

    @Test(timeout = 90_000) fun folderCrudMoveAndDelete() {
        withVault { v ->
            val a = v.createFolder(ROOT_ID, "alpha")
            val b = v.createFolder(a.id, "beta")
            val renamed = v.renameNode(a.id, "alpha2")
            assertEquals("alpha2", renamed.name)
            assertEquals(a.id, renamed.id)

            val gamma = v.createFolder(ROOT_ID, "gamma")
            val renameClash = runCatching { v.renameNode(renamed.id, "gamma") }.exceptionOrNull()
            assertTrue("expected Conflict, got $renameClash", renameClash is SsyncException.Conflict)

            // Valid move: beta goes under gamma.
            val moved = v.moveNodes(listOf(b.id), gamma.id)
            assertEquals(gamma.id, moved.single().parentId)

            // Cycle: moving gamma into its own descendant beta must be rejected.
            val cycle = runCatching { v.moveNodes(listOf(gamma.id), b.id) }.exceptionOrNull()
            assertTrue("expected cycle error, got $cycle", cycle is SsyncException.Conflict)

            // Sibling conflict: alpha2 already has a child named beta.
            v.createFolder(renamed.id, "beta")
            val clash = runCatching { v.moveNodes(listOf(b.id), renamed.id) }.exceptionOrNull()
            assertTrue("expected Conflict, got $clash", clash is SsyncException.Conflict)

            // Recursive delete: gamma's subtree goes away with it.
            val deleted = v.deleteNodes(listOf(gamma.id))
            assertTrue("deleted $deleted nodes", deleted >= 1uL)
            val gone = runCatching { v.getNode(b.id) }.exceptionOrNull()
            assertTrue("expected NotFound, got $gone", gone is SsyncException.NotFound)
        }
    }

    @Test(timeout = 90_000) fun checkUploadConflictsFourKinds() {
        withVault { v ->
            val folder = v.createFolder(ROOT_ID, "up")
            assertEquals(UploadStatus.UPLOADED, uploadTo(v, folder.id, "doc.txt", "abcd".toByteArray(), ConflictPolicy.OVERWRITE))
            fun cand(path: String, size: ULong, mtime: Long, dir: Boolean = false) =
                uniffi.ssync_ffi.UploadCandidate(path, if (dir) NativeKind.DIR else NativeKind.FILE, size, mtime, null)
            val rows = v.checkUploadConflicts(folder.id, listOf(
                cand("doc.txt", 4uL, 1_700_000_000_000),   // same size + mtime -> likely_identical
                cand("doc.txt", 5uL, 1_700_000_000_001),   // same_name only
                cand("doc.txt", 0uL, 0L, dir = true),      // kind_mismatch
                cand("fresh.txt", 1uL, 1L),                // no conflict at all
            ))
            assertEquals(3, rows.size)
            val byIndex = rows.associateBy { it.index.toInt() }
            assertEquals(ConflictKind.SAME_NAME, byIndex[0]!!.conflictKind)
            assertTrue(byIndex[0]!!.likelyIdentical)
            assertEquals(ConflictKind.SAME_NAME, byIndex[1]!!.conflictKind)
            assertFalse(byIndex[1]!!.likelyIdentical)
            assertEquals(ConflictKind.KIND_MISMATCH, byIndex[2]!!.conflictKind)
            assertNull(byIndex[3])
            assertTrue(rows.all { it.existingNode.name == "doc.txt" })
        }
    }

    @Test(timeout = 90_000) fun uploadStreamPolicyStates() {
        withVault { v ->
            val folder = v.createFolder(ROOT_ID, "pol")
            assertEquals(UploadStatus.UPLOADED, uploadTo(v, folder.id, "f.txt", "one!".toByteArray(), ConflictPolicy.OVERWRITE))
            assertEquals(UploadStatus.SKIPPED, uploadTo(v, folder.id, "f.txt", "two!".toByteArray(), ConflictPolicy.SKIP))

            val overwritten = v.uploadStream(
                UploadRequest(folder.id, "f.txt", "text/plain", 4uL, 1_700_000_000_000, 0, 0u, 0u, 0u, null, ConflictPolicy.OVERWRITE),
                byteSource("two!".toByteArray()), noop, CancelToken())
            assertEquals(UploadStatus.OVERWRITTEN, overwritten.status)
            assertArrayEquals("two!".toByteArray(), v.readFileRange(overwritten.node.id, 0uL, 4u))

            val kept = v.uploadStream(
                UploadRequest(folder.id, "f.txt", "text/plain", 4uL, 1_700_000_000_000, 0, 0u, 0u, 0u, null, ConflictPolicy.KEEP_BOTH),
                byteSource("two!".toByteArray()), noop, CancelToken())
            assertEquals(UploadStatus.KEPT_BOTH, kept.status)
            assertEquals(2, v.listChildren(folder.id, NativeSort.NAME, false, 0u, 10u).size)
        }
    }

    @Test(timeout = 90_000) fun uploadStreamCancelMidStream() {
        withVault { v ->
            val folder = v.createFolder(ROOT_ID, "cxl")
            val size = 4 * 1024 * 1024
            val bytes = ByteArray(size) { (it % 251).toByte() }
            val token = CancelToken()
            val listener = object : TransferProgress {
                override fun onProgress(bytesDone: ULong, totalBytes: ULong) {
                    if (bytesDone > 0uL) token.cancel()
                }
            }
            try {
                v.uploadStream(
                    UploadRequest(folder.id, "big.bin", "application/octet-stream", size.toULong(), 1_700_000_000_000, 0, 0u, 0u, 0u, null, ConflictPolicy.OVERWRITE),
                    byteSource(bytes), listener, token)
                fail("expected cancellation")
            } catch (e: SsyncException.Cancelled) { /* expected */ }
            assertTrue("cancelled upload must not appear", v.listChildren(folder.id, NativeSort.NAME, false, 0u, 10u).isEmpty())
        }
    }

    @Test(timeout = 90_000) fun readFileRangeBoundaries() {
        withVault { v ->
            val folder = v.createFolder(ROOT_ID, "rd")
            val bytes = ByteArray(300) { it.toByte() }
            val res = v.uploadStream(
                UploadRequest(folder.id, "r.bin", "application/octet-stream", bytes.size.toULong(), 1_700_000_000_000, 0, 0u, 0u, 0u, null, ConflictPolicy.OVERWRITE),
                byteSource(bytes), noop, CancelToken())
            assertArrayEquals(bytes.copyOfRange(0, 100), v.readFileRange(res.node.id, 0uL, 100u))
            assertArrayEquals(bytes.copyOfRange(100, 250), v.readFileRange(res.node.id, 100uL, 150u))
            val tail = v.readFileRange(res.node.id, 250uL, 100u)
            assertTrue("tail read crosses EOF: ${tail.size}", tail.size <= 50)
            assertArrayEquals(bytes.copyOfRange(250, 250 + tail.size), tail)
        }
    }

    @Test(timeout = 90_000) fun setTransferLimitsIsIdempotent() {
        withVault { v ->
            v.setTransferLimits(128uL * 1024uL, 256uL * 1024uL)
            v.setTransferLimits(0uL, 0uL)
        }
    }

    /**
     * The managed surface opens from an unlocked vault alone: the endpoint and bearer token come
     * from the encrypted store inside the native helper, so the app never receives the token.
     */
    @Test(timeout = 90_000) fun managedSurfaceOpensFromTheUnlockedVault() {
        withVaultDir { v, data ->
            val journal = temp.newFolder("managed").absolutePath
            val m = uniffi.ssync_android.openManaged(v, data.absolutePath, journal)
            // Opening is local: the journal starts empty and nothing was sent.
            assertEquals(emptyList<Any>(), m.listSweepPending())
            m.close()
            // A locked vault has no session key: it is refused rather than guessed at.
            v.lock()
            val locked = runCatching { uniffi.ssync_android.openManaged(v, data.absolutePath, journal) }
                .exceptionOrNull()
            assertTrue("expected a typed refusal, got $locked", locked is SsyncException.Locked)
            assertTrue("the journal is on disk", File(journal, "pending.db").exists())
        }
    }

    @Test(timeout = 90_000) fun changePasswordWithCurrentPasswordThenUnlock() {
        withVault { v ->
            val wrong = runCatching { v.changePassword(PasswordAuth.CurrentPassword("nope"), "x") }.exceptionOrNull()
            assertTrue("expected WrongPassword, got $wrong", wrong is SsyncException.WrongPassword)
            v.changePassword(PasswordAuth.CurrentPassword("initial"), "second")
            v.lock()
            assertEquals(NativeState.LOCKED, v.state())
            v.unlockWithPassword("second")
            assertEquals(NativeState.UNLOCKED, v.state())
        }
    }

    @Test(timeout = 90_000) fun changePasswordWithRecoveryKeyThenUnlock() {
        val (peer, url, token) = startPeer()
        try {
            val v = openVault(temp.newFolder())
            val recovery = v.createVault(url, token, "jvm", "initial")
            v.changePassword(PasswordAuth.RecoveryKey(recovery), "recovered")
            v.lock()
            assertEquals(NativeState.LOCKED, v.state())
            v.unlockWithPassword("recovered")
            assertEquals(NativeState.UNLOCKED, v.state())
        } finally {
            peer.outputStream.close()
            if (!peer.waitFor(10, TimeUnit.SECONDS)) peer.destroyForcibly().waitFor()
        }
    }
}
