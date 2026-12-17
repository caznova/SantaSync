package io.acaz.ssync

import java.util.concurrent.atomic.AtomicBoolean
import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * The pending-only stop composed over the fake vault's durable queue, mirroring
 * [TransferManager.cancelPending]: close the admission gate (the staged tail is dropped
 * unenumerated), then cancel exactly the jobs that have not started. Active work finishes and
 * keeps its row, stopped rows stay visible as Cancelled with their journals and sources, and the
 * driver admits nothing the stop already cancelled. A characterization of the missing stop at
 * 7e8565b5 shows why it must not be Cancel All, which aborts the running transfer too.
 */
class PendingOnlyStopTest {

    private data class Row(val name: String, val size: ULong)

    /** Stands in for TransferManager's half of the durable queue: source binding by job node id. */
    private class Drive(val v: FakeVault, val parent: String) {
        val records = HashMap<ULong, String>()
        val admissions = ArrayList<ULong>()
        val opened = ArrayList<ULong>()
        var openWithoutRecord = 0
        var reads = 0
        var onRead: (() -> Unit)? = null

        /** Mirror of enqueueDurable: bind the source to the job's node id before any worker runs. */
        fun admit(row: Row, policy: ConflictPolicy): Boolean {
            val id = v.transferEnqueue(parent, row.name, row.size, 0L, policy)
            val job = v.transferList(0u, 1000u).first { it.id == id }
            val bound = records[id]
            if (bound != null && bound != job.nodeId) throw SsyncError.Conflict("Another source is already queued for this upload")
            records[id] = job.nodeId
            admissions += id
            return true
        }

        /** Mirror of resolveSource: a job without its bound source fails alone and never runs. */
        fun open(id: ULong): UploadByteSource {
            val job = v.transferList(0u, 1000u).firstOrNull { it.id == id } ?: throw SsyncError.Io(RELINK_REQUIRED)
            val record = records[id]
            if (record == null || record != job.nodeId) {
                openWithoutRecord++
                throw SsyncError.Io(RELINK_REQUIRED)
            }
            opened += id
            reads = 0
            return object : UploadByteSource {
                override fun len() = job.size
                override fun read(offset: ULong, len: UInt): ByteArray {
                    reads++
                    if (offset > 0uL) onRead?.invoke()
                    return ByteArray(len.toInt())
                }
            }
        }
    }

    /** Two chunks give the read hook a mid-upload point before the source runs dry. */
    private fun folder(count: Int, name: (Int) -> String = { "file%06d.bin".format(it) }) =
        (0 until count).map { Row(name(it), (FakeVault.CHUNK * 3).toULong()) }

    private fun rows(v: FakeVault) = v.transferList(0u, 1000u)

    @Test fun pendingOnlyStopLetsActiveFinishDropsTheTailAndKeepsRows() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "up").id
        val drive = Drive(v, parent)
        val batch = folder(10)
        lateinit var admission: StagedAdmission<Row>
        var stopped = false
        // TransferManager.cancelPending in the same order: close the gate, then stop queued jobs.
        drive.onRead = {
            if (!stopped) {
                stopped = true
                admission.cancel()
                cancelPendingJobs(v, rows(v))
            }
        }
        admission = StagedAdmission(
            window = 4,
            items = batch.asSequence(),
            describe = { r -> UploadCandidate(relative_path = r.name, size = r.size, mtime_ms = 0L) },
            check = { v.checkUploadConflicts(parent, it) },
            decide = { stagedChoice(it, null) },
            admit = drive::admit,
        )
        // One admission window: four durable rows, each source bound before a worker can open it.
        assertEquals(4, admission.stage().admitted)
        assertEquals(4, drive.admissions.size)
        assertEquals(0, drive.openWithoutRecord)

        // One driver round admits one job at a time; the stop fires while that job is active.
        assertEquals(1u, v.transferRunQueue(1u, drive::open, null, null))

        // The staged tail is dropped unenumerated: only the admitted prefix exists as rows.
        while (!admission.stage().finished) { /* the gate is closed */ }
        assertEquals(4L, admission.admitted)
        assertEquals(0L, admission.dropped)
        assertEquals(0L, admission.resident)

        // The driver admits nothing the stop already cancelled.
        assertEquals(0u, v.transferRunQueue(1u, drive::open, null, null))
        assertEquals(1, drive.opened.size)

        val listed = rows(v)
        assertEquals(4, listed.size)
        assertEquals("no hidden duplicates", listed.size, listed.map { it.name }.toSet().size)
        assertEquals(1, listed.count { it.state == TransferJobState.Done })
        assertEquals(3, listed.count { it.state == TransferJobState.Cancelled })
        assertEquals(1, v.list_children(parent, SortKey.Name, false, 0u, 100u).size)
        assertEquals(3, drive.reads) // the active job ran its full source despite the stop
    }

    /** The stop invoked while a finished row, a running job, queued rows and an unadmitted staged
     * tail all coexist: the finished row is untouched, the running job completes, only the queued
     * rows are cancelled, and nothing from the tail is enumerated or admitted afterwards. */
    @Test fun stopWithFinishedActiveAndUnadmittedTailCoexisting() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "up").id
        val drive = Drive(v, parent)
        val batch = folder(10)
        var produced = 0
        val enumerated = sequence { for (row in batch) { produced++; yield(row) } }
        lateinit var admission: StagedAdmission<Row>
        var armed = false
        var statesAtStop: List<TransferJobState>? = null
        var gateOpenAtStop = false
        var producedAtStop = -1
        var stoppedIds: List<ULong> = emptyList()
        drive.onRead = {
            if (armed && statesAtStop == null) {
                statesAtStop = rows(v).map { it.state }
                gateOpenAtStop = !admission.isFinished && !admission.isCancelled
                producedAtStop = produced
                admission.cancel()
                stoppedIds = cancelPendingJobs(v, rows(v))
            }
        }
        admission = StagedAdmission(
            window = 4,
            items = enumerated,
            describe = { r -> UploadCandidate(relative_path = r.name, size = r.size, mtime_ms = 0L) },
            check = { v.checkUploadConflicts(parent, it) },
            decide = { stagedChoice(it, null) },
            admit = drive::admit,
        )
        val first = admission.stage()
        assertEquals(4, first.admitted)
        assertTrue("a staged tail is still unadmitted", !first.finished)

        // One job runs to completion before the stop: a finished row exists when it is invoked.
        assertEquals(1u, v.transferRunQueue(1u, drive::open, null, null))
        val finishedId = rows(v).single { it.state == TransferJobState.Done }.id

        // The stop is invoked while the second job is mid-source.
        armed = true
        assertEquals(1u, v.transferRunQueue(1u, drive::open, null, null))
        val atStop = statesAtStop ?: throw AssertionError("the stop never fired")
        assertEquals("one finished row at the stop", 1, atStop.count { it == TransferJobState.Done })
        assertEquals("one active job at the stop", 1, atStop.count { it == TransferJobState.Running })
        assertEquals("two unstarted rows at the stop", 2, atStop.count { it == TransferJobState.Queued })
        assertTrue("the admission gate was open with an unadmitted tail", gateOpenAtStop)
        assertEquals("exactly the unstarted rows were stopped", 2, stoppedIds.size)
        assertEquals("the active job read its whole source", 3, drive.reads)

        // No post-cancel tail additions: neither further stages nor driver rounds add anything.
        repeat(3) {
            val stage = admission.stage()
            assertTrue(stage.finished)
            assertEquals(0, stage.admitted)
        }
        assertEquals(0u, v.transferRunQueue(4u, drive::open, null, null))
        assertEquals("the tail was not enumerated after the stop", producedAtStop, produced)
        assertTrue("the tail stays unenumerated, produced $produced", produced <= 5)
        assertEquals(4, drive.admissions.size)
        assertEquals(4L, admission.admitted)
        assertEquals(0L, admission.resident)
        assertEquals(2, drive.opened.size)

        val listed = rows(v)
        assertEquals(4, listed.size)
        assertEquals(TransferJobState.Done, listed.first { it.id == finishedId }.state)
        assertEquals("the finished row and the completed active job", 2, listed.count { it.state == TransferJobState.Done })
        assertEquals(stoppedIds.toSet(), listed.filter { it.state == TransferJobState.Cancelled }.map { it.id }.toSet())
        assertEquals(2, v.list_children(parent, SortKey.Name, false, 0u, 100u).size)
    }

    /** Characterization of the missing stop: Cancel All is the only queue-wide stop and it aborts
     * the running transfer mid-source and publishes nothing. */
    @Test fun cancelAllAlsoAbortsActiveWorkThatAPendingOnlyStopWouldFinish() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "up").id
        val drive = Drive(v, parent)
        val batch = folder(10)
        val drainStopped = AtomicBoolean()
        drive.onRead = {
            if (!drainStopped.get()) {
                drainStopped.set(true) // cancelAll flips the drain token
                for (job in rows(v)) if (job.state == TransferJobState.Queued || job.state == TransferJobState.Running) {
                    v.transferCancel(job.id)
                }
            }
        }
        val admission = StagedAdmission(
            window = 4,
            items = batch.asSequence(),
            describe = { r -> UploadCandidate(relative_path = r.name, size = r.size, mtime_ms = 0L) },
            check = { v.checkUploadConflicts(parent, it) },
            decide = { stagedChoice(it, null) },
            admit = drive::admit,
        )
        assertEquals(4, admission.stage().admitted)
        assertThrows(SsyncError.Cancelled::class.java) {
            v.transferRunQueue(1u, drive::open, null, UploadCancel(drainStopped::get))
        }
        val listed = rows(v)
        assertEquals(4, listed.size)
        assertTrue("Cancel All leaves no active rows", listed.all { it.state == TransferJobState.Cancelled })
        assertEquals("the aborted upload published nothing", 0, v.list_children(parent, SortKey.Name, false, 0u, 100u).size)
        assertTrue("the active source stopped early", drive.reads < 3)
    }

    /** Ownership and restart: stopped rows keep their journals, sources and node bindings across a
     * lock cycle and a resume runs them to completion unchanged. */
    @Test fun stoppedRowsSurviveRestartAndResumeWithTheirSources() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "up").id
        val drive = Drive(v, parent)
        val batch = folder(4)
        lateinit var admission: StagedAdmission<Row>
        drive.onRead = {
            admission.cancel()
            cancelPendingJobs(v, rows(v))
        }
        admission = StagedAdmission(
            window = 4,
            items = batch.asSequence(),
            describe = { r -> UploadCandidate(relative_path = r.name, size = r.size, mtime_ms = 0L) },
            check = { v.checkUploadConflicts(parent, it) },
            decide = { stagedChoice(it, null) },
            admit = drive::admit,
        )
        assertEquals(4, admission.stage().admitted)
        assertEquals(1u, v.transferRunQueue(1u, drive::open, null, null))
        val stoppedId = rows(v).first { it.state == TransferJobState.Cancelled }.id

        // Restart: the durable rows and their source bindings survive the lock cycle.
        v.lock()
        v.unlock_with_password(FakeVault.PASSWORD)
        assertEquals(4, rows(v).size)
        val stopped = rows(v).first { it.id == stoppedId }
        assertEquals(TransferJobState.Cancelled, stopped.state)

        // A retry keeps the job id and node id binding (the store's binding) and finishes.
        v.transferResume(stoppedId)
        val resumed = rows(v).first { it.id == stoppedId }
        assertEquals(stopped.nodeId, resumed.nodeId)
        assertEquals(1u, v.transferRunQueue(1u, drive::open, null, null))
        val done = rows(v).first { it.id == stoppedId }
        assertEquals(TransferJobState.Done, done.state)
        assertEquals(0, drive.openWithoutRecord)
    }

    /** Re-picking the same folder after a stop skips the published file, re-admits only what is
     * missing and duplicates nothing. */
    @Test fun replanAfterAStopSkipsIdenticalFilesAndKeepsRowsUnique() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "up").id
        val drive = Drive(v, parent)
        val batch = folder(10)
        lateinit var admission: StagedAdmission<Row>
        var stopped = false
        drive.onRead = {
            if (!stopped) {
                stopped = true
                admission.cancel()
                cancelPendingJobs(v, rows(v))
            }
        }
        admission = StagedAdmission(
            window = 4,
            items = batch.asSequence(),
            describe = { r -> UploadCandidate(relative_path = r.name, size = r.size, mtime_ms = 0L) },
            check = { v.checkUploadConflicts(parent, it) },
            decide = { stagedChoice(it, null) },
            admit = drive::admit,
        )
        assertEquals(4, admission.stage().admitted)
        assertEquals(1u, v.transferRunQueue(1u, drive::open, null, null))

        // A fresh plan over the same folder: the published file is identical and skips itself.
        val replan = StagedAdmission(
            window = 4,
            items = batch.asSequence(),
            describe = { r -> UploadCandidate(relative_path = r.name, size = r.size, mtime_ms = 0L) },
            check = { v.checkUploadConflicts(parent, it) },
            decide = { stagedChoice(it, null) },
            admit = drive::admit,
        )
        while (!replan.stage().finished) { /* drain */ }
        assertEquals(9L, replan.admitted)
        assertEquals(1L, replan.skipped)

        val listed = rows(v)
        val active = listed.filter { it.state == TransferJobState.Queued || it.state == TransferJobState.Running }
        assertEquals(9, active.size)
        assertEquals("no duplicates among active rows", active.size, active.map { it.name }.toSet().size)
        assertEquals(1, listed.count { it.state == TransferJobState.Done })
        assertEquals("every admission has exactly one row", drive.admissions.size, drive.admissions.toSet().size)
        // The queue itself deduplicates a repeated enqueue of an active row.
        val repeat = v.transferEnqueue(parent, batch[4].name, batch[4].size, 0L)
        assertEquals(active.first { it.name == batch[4].name }.id, repeat)
    }
}
