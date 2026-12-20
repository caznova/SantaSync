package io.acaz.ssync

import java.nio.ByteBuffer
import java.nio.file.Files
import java.time.LocalDate
import java.time.ZoneId
import java.time.ZonedDateTime
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class LocalStorageAndShareUploadTest {

    @Test fun localFileChildSourceWalksNestedFilesAndFoldersDeterministically() {
        val root = Files.createTempDirectory("ssync-local-picker").toFile()
        try {
            val album = root.resolve("SecureAlbum").apply { mkdirs() }
            val sub = album.resolve("2026").apply { mkdirs() }
            val photo = sub.resolve("IMG_001.HEIC").apply { writeBytes(ByteArray(1234) { 7 }) }
            val doc = album.resolve("note.pdf").apply { writeBytes(ByteArray(456) { 3 }) }
            assertTrue(photo.exists() && doc.exists())

            val walk = SourceTreeWalk(
                source = LocalFileChildSource(album),
                rootDocumentId = ".",
                rootName = album.name,
                describe = { entry, relativePath -> Triple(relativePath, entry.size, entry.mime) },
            )
            val walked = walk.toList()
            assertEquals(
                listOf(
                    Triple("SecureAlbum/2026/IMG_001.HEIC", 1234uL, "image/heic"),
                    Triple("SecureAlbum/note.pdf", 456uL, "application/pdf"),
                ),
                walked,
            )
        } finally {
            root.deleteRecursively()
        }
    }

    @Test fun localFileChildSourceSkipsDotfilesAndSymlinksWithoutAbortingFolderAndLocalPathsWalkRejectsSymlinkRoot() {
        val root = Files.createTempDirectory("ssync-local-symlink").toFile()
        val outside = Files.createTempFile("ssync-outside", ".txt")
        val outsideDir = Files.createTempDirectory("ssync-outside-dir")
        try {
            Files.write(outside, "secret".toByteArray())
            Files.write(outsideDir.resolve("leaked.txt"), "secret-dir".toByteArray())
            val dir = root.resolve("DCIM").apply { mkdirs() }
            dir.resolve("ok.txt").writeText("hello")
            dir.resolve(".trashed-999-photo.jpg").writeText("trashed")
            dir.resolve(".thumbnails").apply {
                mkdirs()
                resolve("thumb1.jpg").writeText("thumb")
            }
            Files.createSymbolicLink(dir.resolve("escape.txt").toPath(), outside)
            Files.createSymbolicLink(dir.resolve("escape_dir").toPath(), outsideDir)

            val walk = SourceTreeWalk(
                source = LocalFileChildSource(dir),
                rootDocumentId = ".",
                rootName = dir.name,
                describe = { _, relativePath -> relativePath },
            )
            assertEquals(listOf("DCIM/ok.txt"), walk.toList())

            val symlinkRoot = root.resolve("root_link")
            Files.createSymbolicLink(symlinkRoot.toPath(), dir.toPath())
            val err = assertThrows(SsyncError.Io::class.java) {
                LocalPathsWalk(listOf(symlinkRoot)).use { it.toList() }
            }
            assertFalse(err.message?.contains(RELINK_REQUIRED) == true)
        } finally {
            Files.deleteIfExists(outside)
            outsideDir.toFile().deleteRecursively()
            root.deleteRecursively()
        }
    }

    @Test fun pendingSharesSurviveBackgroundLockAndSlotRebindUntilSeenUnlocked() {
        val box = PendingShareBox<String>()
        box.enqueue(listOf("content://150@media/external/images/1", "content://150@media/external/images/2"))

        // Auto-lock racing an incoming share or multi-host slot rebind before unlock must preserve the share.
        box.onLock(clearAll = false)
        assertEquals(2, box.items.value.size)

        // Once rendered in an unlocked session, a subsequent lock clears the unconfirmed share.
        box.markSeenUnlocked()
        box.onLock(clearAll = false)
        assertTrue(box.items.value.isEmpty())

        // Forget (clearAll = true) always wipes even unseen pending shares.
        box.enqueue(listOf("content://150@media/external/images/3"))
        box.onLock(clearAll = true)
        assertTrue(box.items.value.isEmpty())
    }

    @Test fun transferSourceStoreSelfHealsCorruptGenerationSaltWithoutThrowingIo() {
        val dir = Files.createTempDirectory("ssync-corrupt-gen").toFile().resolve("transfer-sources.bin")
        try {
            dir.mkdirs()
            // Simulate an interrupted/truncated generation salt that previously bricked initialize() forever.
            dir.resolve("generation").writeBytes(byteArrayOf(1, 2, 3))
            val store = TransferSourceStore(dir)
            val key = ByteArray(32) { (it + 5).toByte() }
            store.unlock(key)
            assertTrue(store.unlocked)
            assertEquals(32L, dir.resolve("generation").length())
            store.put(TransferSourceStore.Record(42uL, "node-42", "content://media/external/images/media/42", null))
            assertEquals("content://media/external/images/media/42", store.resolve(42uL, "node-42")?.uri)
        } finally {
            dir.parentFile?.deleteRecursively()
        }
    }

    @Test fun relinkRequiredIoErrorMapsToSpecificUnreadableSourceMessage() {
        assertEquals(R.string.err_source_unreadable, SsyncError.Io(RELINK_REQUIRED).messageId())
        assertEquals(R.string.err_io, SsyncError.Io("disk failure").messageId())
    }

    @Test fun streamInputFallbackReadsUnknownSizeShareStreamCleanly() {
        val payload = ByteArray(90_000) { (it * 13 + 7).toByte() }
        var opens = 0
        SafByteSource(
            PositionedInputs.StreamInput(payload.inputStream(), -1L) {
                opens++
                payload.inputStream()
            },
            payload.size.toULong(),
        ).use { src ->
            assertEquals(payload.size.toULong(), src.len())
            val a = src.read(0uL, 32_768u)
            val b = src.read(32_768uL, 65_536u)
            assertArrayEquals(payload, a + b)
            assertEquals(0, opens)
        }
        assertFalse(opens > 0)
    }

    @Test fun mimeAndExtensionHelpersHandleModernMediaFormats() {
        assertEquals("image/heic", guessMimeType("photo.HEIC"))
        assertEquals("video/mp4", guessMimeType("clip.mp4"))
        assertEquals("jpg", extensionForMime("image/jpeg"))
        assertEquals("heic", extensionForMime("image/heic; charset=utf-8"))
    }

    @Test fun groupItemsByDayBucketsNewestDaysFirstAndToggleDaySelectsOrDeselectsWholeDay() {
        val bangkok = ZoneId.of("Asia/Bangkok")
        data class Item(val id: String, val ts: Long, val size: Long)
        fun ts(y: Int, m: Int, d: Int, h: Int, min: Int) =
            ZonedDateTime.of(y, m, d, h, min, 0, 0, bangkok).toInstant().toEpochMilli()

        val items = listOf(
            Item("dec17-a.jpg", ts(2026, 12, 17, 9, 15), 100L),
            Item("dec18-b.jpg", ts(2026, 12, 18, 19, 10), 300L),
            Item("dec18-a.jpg", ts(2026, 12, 18, 8, 5), 200L),
            Item("unknown.bin", 0L, 50L),
        )
        val buckets = groupItemsByDay(
            items = items,
            timestampMs = { it.ts },
            sizeBytes = { it.size },
            name = { it.id },
            zone = bangkok,
        )
        assertEquals(3, buckets.size)
        assertEquals(LocalDate.of(2026, 12, 18), buckets[0].date)
        assertEquals(listOf("dec18-b.jpg", "dec18-a.jpg"), buckets[0].items.map { it.id })
        assertEquals(500L, buckets[0].totalBytes)
        assertEquals(LocalDate.of(2026, 12, 17), buckets[1].date)
        assertEquals(null, buckets[2].date)

        val dec18Pairs = buckets[0].items.map { it.id to it }
        val dec17Pairs = buckets[1].items.map { it.id to it }

        // Partial selection in Dec 18 + full selection in Dec 17: tapping Dec 18 selects ALL of Dec 18.
        var selected = mapOf("dec18-a.jpg" to buckets[0].items[1], "dec17-a.jpg" to buckets[1].items[0])
        selected = toggleDaySelection(selected, dec18Pairs)
        assertEquals(setOf("dec18-a.jpg", "dec18-b.jpg", "dec17-a.jpg"), selected.keys)

        // Tapping Dec 18 again deselects ONLY Dec 18 while keeping Dec 17 selected.
        selected = toggleDaySelection(selected, dec18Pairs)
        assertEquals(setOf("dec17-a.jpg"), selected.keys)
        assertEquals(1, dec17Pairs.size)
    }

    @Test fun statRegularFileSizeRejectsPipesAndSocketsAndAcceptsRegularFiles() {
        val regularMode = 0x8000 or 0x1A4 // S_IFREG | 0644
        val fifoMode = 0x1000 or 0x180    // S_IFIFO | 0600
        val sockMode = 0xC000 or 0x1ED    // S_IFSOCK | 0755
        val dirMode = 0x4000 or 0x1ED     // S_IFDIR | 0755

        assertEquals(0L, statRegularFileSize(regularMode, 0L))
        assertEquals(98_765L, statRegularFileSize(regularMode, 98_765L))
        assertNull(statRegularFileSize(fifoMode, 0L))
        assertNull(statRegularFileSize(sockMode, 0L))
        assertNull(statRegularFileSize(dirMode, 4096L))
    }

    @Test fun measureReopenableStreamCountsReopenablePipeAndRejectsConsumedSingleUsePipe() {
        val payload = ByteArray(75_000) { (it * 17 + 3).toByte() }
        var reopenableOpens = 0
        val size = measureReopenableStream {
            reopenableOpens++
            payload.inputStream()
        }
        assertEquals(payload.size.toULong(), size)
        assertEquals(2, reopenableOpens)

        // Single-use pipe returning 0 bytes on second open must fail cleanly instead of uploading 0 bytes.
        var oneShotOpens = 0
        val emptySecondErr = assertThrows(SsyncError.Io::class.java) {
            measureReopenableStream {
                if (oneShotOpens++ == 0) payload.inputStream() else ByteArray(0).inputStream()
            }
        }
        assertEquals(RELINK_REQUIRED, emptySecondErr.message)

        // Single-use pipe returning null on second open also fails cleanly.
        var nullSecondOpens = 0
        val nullSecondErr = assertThrows(SsyncError.Io::class.java) {
            measureReopenableStream {
                if (nullSecondOpens++ == 0) payload.inputStream() else null
            }
        }
        assertEquals(RELINK_REQUIRED, nullSecondErr.message)

        // Stream mutating content between opens is rejected with SOURCE_CHANGED.
        var mutatedOpens = 0
        val mutatedErr = assertThrows(SsyncError.Io::class.java) {
            measureReopenableStream {
                if (mutatedOpens++ == 0) payload.inputStream() else ByteArray(payload.size) { 99 }.inputStream()
            }
        }
        assertEquals(SOURCE_CHANGED, mutatedErr.message)

        // StreamInput tracks observed EOF so premature 0-byte second open updates reported length.
        SafByteSource(
            PositionedInputs.StreamInput(ByteArray(0).inputStream(), -1L) { ByteArray(0).inputStream() },
            50_000uL,
        ).use { src ->
            assertEquals(50_000uL, src.len())
            assertEquals(0, src.read(0uL, 4096u).size)
            assertEquals(0uL, src.len())
        }
    }

    @Test fun resolveSafeExternalLocalFileBlocksSandboxSystemAndSymlinkTraversalExfiltration() {
        val workspace = Files.createTempDirectory("ssync-sandbox-guard").toFile()
        try {
            val externalRoot = workspace.resolve("storage/emulated/0").apply { mkdirs() }
            val appDataDir = workspace.resolve("app-sandbox/data").apply { mkdirs() }
            val appFilesDir = appDataDir.resolve("files").apply { mkdirs() }
            val appCacheDir = appDataDir.resolve("cache").apply { mkdirs() }
            val deDataDir = workspace.resolve("app-sandbox/user_de").apply { mkdirs() }
            val outsideFile = workspace.resolve("outside.txt").apply { writeText("outside") }

            val validPhoto = externalRoot.resolve("DCIM/Camera/IMG_1001.JPG").apply {
                parentFile?.mkdirs()
                writeText("jpeg-bytes")
            }
            val secretKey = appFilesDir.resolve("vault/wrapped.key").apply {
                parentFile?.mkdirs()
                writeText("secret-key")
            }
            val cacheSecret = appCacheDir.resolve("preview.tmp").apply { writeText("cache") }
            val deSecret = deDataDir.resolve("prefs.xml").apply { writeText("de") }
            val extAppPrivate = externalRoot.resolve("Android/data/io.acaz.ssync/files/private.bin").apply {
                parentFile?.mkdirs()
                writeText("ext-private")
            }

            val allowed = listOf(externalRoot)
            val forbidden = listOf(appDataDir, appFilesDir, appCacheDir, deDataDir)

            val resolved = resolveSafeExternalLocalFile(validPhoto.absolutePath, allowed, forbidden)
            assertNotNull(resolved)
            assertEquals(validPhoto.canonicalPath, resolved!!.path)

            // App-private & device-protected sandboxes and static Android system paths are always rejected.
            assertNull(resolveSafeExternalLocalFile(secretKey.absolutePath, allowed, forbidden))
            assertNull(resolveSafeExternalLocalFile(cacheSecret.absolutePath, allowed, forbidden))
            assertNull(resolveSafeExternalLocalFile(deSecret.absolutePath, allowed, forbidden))
            assertNull(resolveSafeExternalLocalFile(extAppPrivate.absolutePath, allowed, forbidden))
            assertNull(resolveSafeExternalLocalFile("/data/data/io.acaz.ssync/files/key", allowed, forbidden))
            assertNull(resolveSafeExternalLocalFile("/data/user/0/io.acaz.ssync/files/key", allowed, forbidden))
            assertNull(resolveSafeExternalLocalFile("/data/user_de/0/io.acaz.ssync/files/key", allowed, forbidden))
            assertNull(resolveSafeExternalLocalFile("/proc/self/maps", allowed, forbidden))
            assertNull(resolveSafeExternalLocalFile("/sys/kernel/notes", allowed, forbidden))
            assertNull(resolveSafeExternalLocalFile("/dev/null", allowed, forbidden))

            // Dot-dot traversal escaping external storage is rejected.
            val dotDotPath = "${externalRoot.absolutePath}/DCIM/../../../../${outsideFile.name}"
            assertNull(resolveSafeExternalLocalFile(dotDotPath, allowed, forbidden))

            // Leaf symlink and parent-directory symlink inside external storage are both rejected.
            val leafLink = externalRoot.resolve("DCIM/leaf_link.txt")
            Files.createSymbolicLink(leafLink.toPath(), secretKey.toPath())
            assertNull(resolveSafeExternalLocalFile(leafLink.absolutePath, allowed, forbidden))

            val dirLinkToSandbox = externalRoot.resolve("Download/sandbox_dir_link").also { it.parentFile?.mkdirs() }
            Files.createSymbolicLink(dirLinkToSandbox.toPath(), appFilesDir.toPath())
            assertNull(resolveSafeExternalLocalFile(dirLinkToSandbox.resolve("vault/wrapped.key").absolutePath, allowed, forbidden))

            val dirLinkInternal = externalRoot.resolve("Download/internal_dir_link")
            Files.createSymbolicLink(dirLinkInternal.toPath(), validPhoto.parentFile!!.toPath())
            assertNull(resolveSafeExternalLocalFile(dirLinkInternal.resolve("IMG_1001.JPG").absolutePath, allowed, forbidden))
        } finally {
            workspace.deleteRecursively()
        }
    }

    @Test fun mediaStoreDurabilityAndTimestampHelpersPreservePersistenceAndTimestamps() {
        // MediaStore URIs have no persistable SAF URI grant, so runtime media permission must mark them durable.
        assertTrue(
            isSourceDurableAcrossRestarts(
                isDirectFile = false,
                isMediaStore = true,
                hasDirectStorage = { false },
                hasReadGrant = { false },
                tryPersistGrant = { false },
                hasMediaPermission = { true },
            ),
        )
        assertFalse(
            isSourceDurableAcrossRestarts(
                isDirectFile = false,
                isMediaStore = true,
                hasDirectStorage = { false },
                hasReadGrant = { false },
                tryPersistGrant = { false },
                hasMediaPermission = { false },
            ),
        )
        assertEquals(1_700_000_123_456L, resolveMediaStoreTimestampMs(1_700_000_123_456L, 1_600_000_000L))
        assertEquals(1_700_000_000_000L, resolveMediaStoreTimestampMs(0L, 1_700_000_000L))
        assertEquals(1_700_000_000_000L, resolveMediaStoreTimestampMs(null, 1_700_000_000L))
        assertNull(resolveMediaStoreTimestampMs(0L, 0L))
    }

    @Test fun partialMediaGrantPanoramicThumbSampleSizeAndDirectBufferZeroingBehaveSafely() {
        assertTrue(
            isPartialMediaVisualGrant(
                sdkInt = 34,
                hasAllFiles = false,
                imagesGranted = false,
                videoGranted = false,
                visualUserSelectedGranted = true,
            ),
        )
        assertFalse(
            isPartialMediaVisualGrant(
                sdkInt = 33,
                hasAllFiles = false,
                imagesGranted = false,
                videoGranted = false,
                visualUserSelectedGranted = true,
            ),
        )
        assertFalse(
            isPartialMediaVisualGrant(
                sdkInt = 35,
                hasAllFiles = false,
                imagesGranted = true,
                videoGranted = true,
                visualUserSelectedGranted = true,
            ),
        )

        assertEquals("datetaken DESC, date_modified DESC", MEDIA_STORE_SORT_ORDER)

        // Panoramic image (16384 x 180) must downsample by max side (128x -> 128px), not min side (1x -> OOM).
        val sample = calculateThumbSampleSize(width = 16_384, height = 180, targetPx = 96)
        assertEquals(128, sample)
        assertTrue(16_384 / sample in 96..191)

        // Direct off-heap ByteBuffer plaintext must be wiped completely to zeros.
        val direct = ByteBuffer.allocateDirect(10_000)
        val secret = ByteArray(10_000) { (it % 251 + 1).toByte() }
        direct.put(secret)
        direct.flip()
        zeroByteBuffer(direct)
        val verify = ByteArray(10_000)
        direct.clear()
        direct.get(verify)
        assertTrue(verify.all { it == 0.toByte() })
    }
}
