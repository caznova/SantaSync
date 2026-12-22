package io.acaz.ssync

import android.provider.DocumentsContract.Document
import android.provider.DocumentsContract.Root
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.ByteArrayInputStream
import java.io.IOException

class SsyncDocumentsProviderTest {
    private val vault = fake()
    private val session = SafSession(vault, Installation()) { vault.state() == VaultState.Unlocked }

    @Test fun lockedAndUnconfiguredNeverQueryTheVault() {
        val untouched = object : SsyncVault by vault {
            override fun get_node(id: String): Node = error("metadata accessed without a session")
            override fun search(query: String, offset: UInt, limit: UInt): List<Node> = error("search accessed without a session")
        }
        for ((state, summary) in listOf(VaultState.Locked to "Locked — unlock in sSync", VaultState.NotConfigured to "Not configured")) {
            assertEquals(summary, safRootColumn(state, Root.COLUMN_SUMMARY))
            assertEquals("ssync-vault", safRootColumn(state, Root.COLUMN_ROOT_ID))
            assertEquals(ROOT_ID, safRootColumn(state, Root.COLUMN_DOCUMENT_ID))
            assertEquals("sSync", safRootColumn(state, Root.COLUMN_TITLE))
            assertEquals(Root.FLAG_SUPPORTS_CREATE or Root.FLAG_SUPPORTS_IS_CHILD or Root.FLAG_SUPPORTS_SEARCH,
                safRootColumn(state, Root.COLUMN_FLAGS))
            val denied = SafSession(untouched, Installation()) { state == VaultState.Unlocked }
            assertThrows(SsyncError.Locked::class.java) { denied.node("/") }
            assertThrows(SsyncError.Locked::class.java) { denied.children(ROOT_ID) }
            assertThrows(SsyncError.Locked::class.java) { denied.search("secret") }
            assertThrows(SsyncError.Locked::class.java) { denied.isChild(ROOT_ID, "file") }
            assertThrows(SsyncError.Locked::class.java) { denied.openReader("file") }
            assertThrows(SsyncError.Locked::class.java) { denied.openThumbnail("file") }
            assertThrows(SsyncError.Locked::class.java) { denied.create(ROOT_ID, "text/plain", "file") }
        }
        assertNull(safRootColumn(VaultState.Unlocked, Root.COLUMN_SUMMARY))
    }

    @Test fun rootChildrenAndSearchUseLiveNodesAndPopulateColumns() {
        val root = session.node("/")
        assertEquals(session.node(ROOT_ID), root)
        assertEquals(ROOT_ID, root.safColumn(Document.COLUMN_DOCUMENT_ID))
        assertEquals("sSync", root.safColumn(Document.COLUMN_DISPLAY_NAME))
        assertEquals(Document.MIME_TYPE_DIR, root.safColumn(Document.COLUMN_MIME_TYPE))
        assertEquals(Document.FLAG_DIR_SUPPORTS_CREATE, root.safColumn(Document.COLUMN_FLAGS))
        val parent = session.create("/", Document.MIME_TYPE_DIR, "SAF parent")
        val target = session.create(parent.id, "text/plain", "SAF needle.txt")
        assertTrue(session.children("/").any { it.id == parent.id })
        assertEquals(listOf(target), session.children(parent.id))
        assertEquals(listOf(target), session.search("SAF needle"))
        assertTrue(session.search(" ").isEmpty())
        assertEquals(target.display_name, target.safColumn(Document.COLUMN_DISPLAY_NAME))
        assertEquals("text/plain", target.safColumn(Document.COLUMN_MIME_TYPE))
        assertEquals(0L, target.safColumn(Document.COLUMN_SIZE))
        assertEquals(target.mtime_ms, target.safColumn(Document.COLUMN_LAST_MODIFIED))
        val flags = Document.FLAG_SUPPORTS_WRITE or Document.FLAG_SUPPORTS_DELETE or Document.FLAG_SUPPORTS_RENAME or Document.FLAG_SUPPORTS_MOVE
        assertEquals(flags, target.safColumn(Document.COLUMN_FLAGS))
        assertEquals(flags or Document.FLAG_SUPPORTS_THUMBNAIL, target.copy(has_thumb = true).safColumn(Document.COLUMN_FLAGS))
        assertNull(target.safColumn("unknown_column"))
    }

    @Test fun ancestryAndMoveRejectSpoofedParentsAndCycles() {
        val parent = session.create(ROOT_ID, Document.MIME_TYPE_DIR, "SAF parent")
        val child = session.create(parent.id, Document.MIME_TYPE_DIR, "nested")
        val other = session.create(ROOT_ID, Document.MIME_TYPE_DIR, "SAF other")
        val file = session.create(child.id, "text/plain", "target")
        assertEquals(listOf(ROOT_ID, parent.id, child.id, file.id), session.path(file.id))
        assertTrue(session.isChild("/", file.id))
        assertTrue(session.isChild(parent.id, file.id))
        assertFalse(session.isChild(other.id, file.id))
        assertFalse(session.isChild(child.id, child.id))
        assertFalse(session.isChild("/", ROOT_ID))
        assertFalse(session.isChild("/", "missing"))
        assertThrows(SsyncError.NotFound::class.java) { session.move(file.id, parent.id, other.id) }
        assertThrows(SsyncError.NotFound::class.java) { session.move(parent.id, "/", child.id) }
        assertEquals(file.id, session.move(file.id, child.id, other.id).id)
        assertTrue(session.isChild(other.id, file.id))
        assertFalse(session.isChild(child.id, file.id))
    }

    @Test fun reservedTrashAndItsDescendantsAreInaccessibleAndDeleteIsRecoverable() {
        val reserved = vault.createFolder(ROOT_ID, ".ssync-trash")
        val hidden = vault.createFolder(reserved.id, "SAF hidden")
        assertFalse(session.children("/").any { it.id == reserved.id })
        assertTrue(session.search("SAF hidden").isEmpty())
        assertThrows(SsyncError.NotFound::class.java) { session.node(reserved.id) }
        assertThrows(SsyncError.NotFound::class.java) { session.children(hidden.id) }
        assertFalse(session.isChild("/", hidden.id))
        val folder = session.create("/", Document.MIME_TYPE_DIR, "SAF live")
        val file = session.create(folder.id, "text/plain", "SAF deleted.txt")
        assertEquals(folder.id, session.trash(file.id))
        assertTrue(session.children(folder.id).isEmpty())
        assertTrue(session.search("SAF deleted").isEmpty())
        assertThrows(SsyncError.NotFound::class.java) { session.openReader(file.id) }
        assertEquals(file.id, vault.listTrash().single().node.id)
        vault.restoreTrashNodes(listOf(file.id))
        assertEquals(file.id, session.node(file.id).id)
    }

    @Test fun createsUniqueNamesAndRenamesWithoutChangingIdsOrOverwriting() {
        val parent = session.create("/", Document.MIME_TYPE_DIR, "SAF files")
        assertEquals("SAF files (2)", session.create("/", Document.MIME_TYPE_DIR, "SAF files").name)
        val first = session.create(parent.id, "text/plain", "draft.txt")
        val second = session.create(parent.id, "text/plain", "draft.txt")
        assertNotEquals(first.id, second.id)
        assertEquals("draft (2).txt", second.name)
        assertEquals("draft (3).txt", session.create(parent.id, "text/plain", "draft.txt").name)
        assertEquals("résumé.txt", session.rename(first.id, " re\u0301sume\u0301.txt ").name)
        assertEquals(first.id, session.search("résumé").single().id)
        assertThrows(SsyncError.InvalidArgument::class.java) { session.create("/", "text/plain", "../escape") }
        assertThrows(SsyncError.InvalidArgument::class.java) { session.create("/", Document.MIME_TYPE_DIR, ".ssync-trash") }
        assertThrows(SsyncError.NotFound::class.java) { session.trash("/") }
    }

    @Test fun pipeBytesBecomeSeekableUploadAndProxyReadsOnlyRequestedRanges() {
        val file = session.create("/", "application/octet-stream", "SAF upload.bin")
        val bytes = ByteArray(650_003) { (it xor (it ushr 8)).toByte() }
        val dir = tmp()
        try {
            SafUploadSource(dir).use { source ->
                source.receive(ByteArrayInputStream(bytes), {}, { true })
                assertTrue(dir.list()!!.isEmpty())
                assertEquals(bytes.size.toULong(), source.len())
                assertArrayEquals(bytes.copyOfRange(261_100, 266_000), source.read(261_100u, 4_900u))
                assertArrayEquals(bytes.copyOfRange(20, 42), source.read(20u, 22u))
                session.upload(file, source, UploadCancel { false })
            }
        } finally {
            dir.delete()
        }
        assertEquals(bytes.size.toULong(), session.node(file.id).size)
        session.openReader(file.id).use { reader ->
            val data = ByteArray(31)
            assertEquals(31, readSafRange(reader, 919L, 31, data, session::active))
            assertArrayEquals(bytes.copyOfRange(919, 950), data)
            assertEquals(3, readSafRange(reader, bytes.size - 3L, data.size, data, session::active))
            assertArrayEquals(bytes.takeLast(3).toByteArray(), data.copyOf(3))
        }
    }

    @Test fun truncatedOrCancelledWriteDoesNotCommitAndMovedTargetIsRejected() {
        val file = session.create("/", "text/plain", "SAF write.txt")
        val dir = tmp()
        try {
            SafUploadSource(dir).use { source ->
                assertThrows(IOException::class.java) {
                    source.receive(object : ByteArrayInputStream(byteArrayOf(1)) {
                        override fun read(b: ByteArray, off: Int, len: Int): Int = throw IOException("pipe closed with error")
                    }, {}, { true })
                }
            }
            SafUploadSource(dir).use { source ->
                assertThrows(SsyncError.Cancelled::class.java) {
                    source.receive(ByteArrayInputStream(byteArrayOf(1)), { throw SsyncError.Cancelled() }, { true })
                }
            }
            SafUploadSource(dir).use { source ->
                source.receive(ByteArrayInputStream(byteArrayOf(7)), {}, { true })
                session.rename(file.id, "renamed.txt")
                session.create("/", "text/plain", file.name)
                assertThrows(SsyncError.Conflict::class.java) { session.upload(file, source, UploadCancel { false }) }
            }
            assertEquals(0uL, session.node(file.id).size)
            assertEquals(0uL, session.search(file.name).single().size)
        } finally {
            dir.delete()
        }
    }

    @Test fun retiralsCloseOpenLeasesAndDropBytesReturnedDuringLock() {
        val owner = Installation()
        val streams = SafStreams()
        val transitions = mutableListOf<VaultState?>()
        val gate = SessionGate(vault, MemorySessionKeyStore(), retire = { owner.retire(); streams.revokeAll() },
            onStateChanged = { transitions.add(vault.state()) })
        gate.resolve()
        val current = SafSession(ScopedVault(vault, owner), owner) { gate.state.value == VaultState.Unlocked }
        var releases = 0
        val reader = current.openReader(current.create("/", "text/plain", "leased.txt").id)
        val lease = streams.track(current) { releases++; reader.close() }
        val result = byteArrayOf(1, 2, 3)
        val inFlight = object : FileReader by reader {
            override fun read(offset: ULong, len: UInt): ByteArray {
                gate.lock()
                return result
            }
        }
        val data = ByteArray(3)
        assertThrows(SsyncError.Locked::class.java) { readSafRange(inFlight, 0, 3, data, lease::active) }
        assertArrayEquals(ByteArray(3), data)
        assertArrayEquals(ByteArray(3), result)
        assertEquals(1, releases)
        streams.revokeAll()
        lease.revoke()
        assertEquals(1, releases)
        gate.unlock(FakeVault.PASSWORD, false)
        assertFalse(lease.active())
        assertThrows(SsyncError.Locked::class.java) { current.children(ROOT_ID) }
        gate.reset()
        assertEquals(VaultState.NotConfigured, transitions.last())
        assertEquals(listOf(VaultState.Unlocked, VaultState.Locked, VaultState.Unlocked, VaultState.Locked, VaultState.NotConfigured), transitions)
    }

    @Test fun thumbnailBytesAreReadableAndClosingDoesNotEraseVaultPreview() {
        val thumb = byteArrayOf(5, 6, 7)
        val file = vault.uploadStream(ROOT_ID, "preview.jpg", 0u, 0, source = object : UploadByteSource {
            override fun len() = 0uL
            override fun read(offset: ULong, len: UInt) = ByteArray(0)
        }, thumb_jpeg = thumb, mime = "image/jpeg").node
        session.openThumbnail(file.id).use { reader ->
            val out = ByteArray(2)
            assertEquals(2, readSafRange(reader, 1, 2, out, session::active))
            assertArrayEquals(byteArrayOf(6, 7), out)
        }
        assertArrayEquals(byteArrayOf(5, 6, 7), vault.thumbnail(file.id))
    }
}
