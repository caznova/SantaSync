package io.acaz.ssync

import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** The Transfers label mirrors only the accepted browser lease and never claims admission or completion. */
class TransferFocusPriorityTest {
    private val a = "a".repeat(32)
    private val b = "b".repeat(32)

    private fun job(id: ULong, parent: String, state: TransferJobState = TransferJobState.Queued) =
        TransferJobInfo(id, TransferJobKind.Upload, state, parent, "f$id.bin", 10uL, 0uL, "n$id", null)

    private val jobs = listOf(
        job(1uL, a), job(2uL, a, TransferJobState.Running), job(3uL, b),
        job(4uL, a, TransferJobState.Done), job(5uL, a, TransferJobState.Failed), job(6uL, a, TransferJobState.Cancelled),
        job(7uL, ROOT_ID),
    )

    @Test fun noLeaseShowsNoPriority() {
        assertEquals(emptySet<ULong>(), focusPriorityJobs(null, jobs))
    }

    @Test fun claimedButUnacceptedOrRejectedRevisionShowsNoPriority() {
        assertEquals(emptySet<ULong>(), focusPriorityJobs(BrowserFocus.Selection("o"), jobs))
    }

    @Test fun rootFocusDoesNotSingleOutAnyJob() {
        assertEquals(emptySet<ULong>(), focusPriorityJobs(BrowserFocus.Selection("o", ROOT_ID), jobs))
    }

    @Test fun acceptedFolderLabelsOnlyItsQueuedOrRunningJobs() {
        assertEquals(setOf(1uL, 2uL), focusPriorityJobs(BrowserFocus.Selection("o", a), jobs))
        assertEquals(setOf(3uL), focusPriorityJobs(BrowserFocus.Selection("o", b), jobs))
    }

    @Test fun staleOrReleasedLeaseCannotKeepOrRestoreTheLabel() = runTest {
        val v = fake()
        val folder = v.child(ROOT_ID, "ภาพถ่าย").id
        val other = v.createFolder(ROOT_ID, "priority-other").id
        val queued = listOf(job(1uL, folder), job(2uL, other))
        val focus = BrowserFocus()
        withFocusLease(v, focus) { old ->
            assertTrue(v.replaceFocus(old, 1u, folder, emptyList()))
            focus.accepted(old, folder)
            assertEquals(setOf(1uL), focusPriorityJobs(focus.selection.value, queued))
            withFocusLease(v, focus) { current ->
                // A newer lease without an accepted revision labels nothing, and the superseded owner cannot restore A.
                assertEquals(emptySet<ULong>(), focusPriorityJobs(focus.selection.value, queued))
                assertFalse(v.replaceFocus(old, 2u, folder, emptyList()))
                focus.accepted(old, folder)
                assertEquals(emptySet<ULong>(), focusPriorityJobs(focus.selection.value, queued))
                assertTrue(v.replaceFocus(current, 1u, other, emptyList()))
                focus.accepted(current, other)
                assertEquals(setOf(2uL), focusPriorityJobs(focus.selection.value, queued))
                focus.clear(old)
                assertEquals(setOf(2uL), focusPriorityJobs(focus.selection.value, queued))
                // A rejected later revision clears the folder rather than keeping the previous label.
                focus.accepted(current, null)
                assertEquals(emptySet<ULong>(), focusPriorityJobs(focus.selection.value, queued))
            }
            assertNull(focus.selection.value)
            assertEquals(emptySet<ULong>(), focusPriorityJobs(focus.selection.value, queued))
        }
    }

    @Test fun rowShowsPriorityOnlyForActiveDurableUploads() {
        val set = setOf(1uL)
        val row = TransferItem("j1", TransferKind.Upload, "x", status = TransferStatus.Pending, jobId = 1uL)
        assertTrue(row.showsFocusPriority(set))
        assertTrue(row.copy(status = TransferStatus.Running).showsFocusPriority(set))
        for (s in listOf(TransferStatus.Paused, TransferStatus.Completed, TransferStatus.Failed, TransferStatus.Cancelled))
            assertFalse(s.name, row.copy(status = s).showsFocusPriority(set))
        assertFalse(row.copy(jobId = 2uL).showsFocusPriority(set))
        assertFalse(row.copy(jobId = null).showsFocusPriority(set))
        assertFalse(row.copy(kind = TransferKind.Export).showsFocusPriority(set))
    }

    private fun strings(dir: String): Map<String, String> {
        val doc = DocumentBuilderFactory.newInstance().newDocumentBuilder().parse(File("src/main/res/$dir/strings.xml"))
        val nodes = doc.getElementsByTagName("string")
        return (0 until nodes.length).associate { i ->
            val n = nodes.item(i)
            n.attributes.getNamedItem("name").nodeValue to n.textContent
        }
    }

    @Test fun priorityCopyIsLocalizedInEnglishAndThaiWithoutCompletionClaims() {
        val en = strings("values-en").getValue("transfer_focus_priority")
        val th = strings("values").getValue("transfer_focus_priority")
        assertEquals("Priority: in the folder you are browsing", en)
        assertEquals("จัดลำดับก่อน: อยู่ในโฟลเดอร์ที่คุณกำลังเปิดดู", th)
        assertNotEquals(en, th)
        assertTrue(th.any { it in '\u0E00'..'\u0E7F' })
        for (word in listOf("upload", "admit", "complete", "done", "finish", "next", "now", "%")) assertFalse(word, en.lowercase().contains(word))
        for (word in listOf("อัปโหลดแล้ว", "เสร็จ", "สำเร็จ", "ทันที", "รับเข้า")) assertFalse(word, th.contains(word))
    }
}
