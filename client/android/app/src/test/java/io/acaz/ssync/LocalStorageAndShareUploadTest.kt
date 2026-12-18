package io.acaz.ssync

import java.nio.file.Files
import java.time.LocalDate
import java.time.ZoneId
import java.time.ZonedDateTime
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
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

    @Test fun localFileChildSourceRefusesSymlinksFailClosed() {
        val root = Files.createTempDirectory("ssync-local-symlink").toFile()
        val outside = Files.createTempFile("ssync-outside", ".txt")
        try {
            Files.write(outside, "secret".toByteArray())
            val dir = root.resolve("Picked").apply { mkdirs() }
            dir.resolve("ok.txt").writeText("hello")
            Files.createSymbolicLink(dir.resolve("escape.txt").toPath(), outside)

            val walk = SourceTreeWalk(
                source = LocalFileChildSource(dir),
                rootDocumentId = ".",
                rootName = dir.name,
                describe = { _, relativePath -> relativePath },
            )
            val err = assertThrows(SsyncError.Io::class.java) {
                walk.toList()
            }
            assertTrue(err.message?.contains(RELINK_REQUIRED) == true)
        } finally {
            Files.deleteIfExists(outside)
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
}
