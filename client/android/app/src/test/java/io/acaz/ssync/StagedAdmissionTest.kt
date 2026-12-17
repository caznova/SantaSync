package io.acaz.ssync

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * Bounded, cancellable admission over a synthetic folder: eager metadata is demonstrated against
 * the staged walk (large-folder memory measurement), the staged tail is admitted only in its own
 * stage, a cancel drops the tail without admitting it, and every entry is admitted at most once.
 *
 * These drive [StagedAdmission] directly with counting hosts; [PendingOnlyStopTest] composes the
 * same machinery with the fake vault's durable queue.
 */
class StagedAdmissionTest {

    /** One synthetic folder entry; [payload] stands in for the per-entry metadata residency. */
    private data class Synthetic(val path: String, val payload: ByteArray = ByteArray(0))

    private class SyntheticFolder(val count: Int, payloadBytes: Int = 0) {
        var produced = 0
            private set
        private val payloadBytes = payloadBytes

        fun items(): Sequence<Synthetic> = sequence {
            for (i in 0 until count) {
                produced++
                yield(Synthetic("dir%02d/file%06d.bin".format(i / 1000, i), ByteArray(payloadBytes) { (i % 251).toByte() }))
            }
        }
    }

    private fun usedHeap(): Long = Runtime.getRuntime().let { it.totalMemory() - it.freeMemory() }

    /** Two collections back to back approximate a settled retained set. */
    private fun settle() {
        System.gc()
        System.gc()
    }

    private fun candidate(s: Synthetic) = UploadCandidate(relative_path = s.path, size = s.payload.size.toULong(), mtime_ms = 0L)

    private fun conflict(localId: String, kind: String = "same_name", identical: Boolean = false) = UploadConflict(
        local_id = localId,
        relative_path = "x",
        conflict_kind = kind,
        likely_identical = identical,
        existing = Node("", "", "x", "x", NodeKind.File, 0uL, 0L, "", 0u, 0u, 0uL, 0L, false, PinState.None, LocalState.None),
    )

    /**
     * The eager defect at 7e8565b5: planUploadTree materialized every entry of the folder before
     * enqueue. The measurement pins why that is not a bounded ingestion.
     */
    @Test fun eagerMetadataMaterializesTheWholeFolder() {
        val folder = SyntheticFolder(count = 25_000, payloadBytes = 1024)
        settle()
        val before = usedHeap()
        val all = folder.items().toList()
        settle()
        val held = usedHeap() - before
        assertEquals(25_000, all.size)
        assertEquals("eager walk materializes every entry up front", 25_000, folder.produced)
        println("eager 25000 entries x 1KiB: held ${held / 1024} KiB")
        assertTrue("eager metadata must hold the folder, measured ${held / 1024} KiB", held > 8L * 1024 * 1024)
    }

    /**
     * The bounded 100k/500k ingestion result the C4/A1 matrix asks for: metadata residency stays
     * inside the window and measured retained heap stays flat while the whole folder is admitted.
     */
    @Test fun stagedAdmissionBoundsResidencyWhileMeasuringLargeFolders() {
        for (count in listOf(100_000, 500_000)) {
            val folder = SyntheticFolder(count = count, payloadBytes = 1024)
            var peakOutstanding = 0L
            var peakHeld = 0L
            settle()
            val baseline = usedHeap()
            lateinit var admission: StagedAdmission<Synthetic>
            admission = StagedAdmission(
                window = 256,
                items = folder.items(),
                describe = ::candidate,
                check = { emptyList() },
                decide = { ConflictChoice.Skip },
                admit = { _, _ ->
                    val outstanding = folder.produced - (admission.admitted + admission.skipped + admission.dropped)
                    if (outstanding > peakOutstanding) peakOutstanding = outstanding
                    if (admission.admitted % 4096 == 0L) {
                        settle()
                        val held = usedHeap() - baseline
                        if (held > peakHeld) peakHeld = held
                    }
                    true
                },
            )
            while (!admission.stage().finished) { /* bounded stages */ }
            settle()
            val held = usedHeap() - baseline
            if (held > peakHeld) peakHeld = held
            println("staged $count entries x 1KiB: peak retained ${peakHeld / 1024} KiB, peak resident entries $peakOutstanding")
            assertEquals(count.toLong(), admission.admitted)
            assertTrue(admission.isFinished)
            assertFalse(admission.isCancelled)
            assertEquals("tail never stays resident", 0L, admission.resident)
            assertTrue("residency must stay inside the window, peaked at $peakOutstanding", peakOutstanding <= 256L + 1)
            assertTrue("retained heap must stay flat, peaked at ${peakHeld / 1024} KiB", peakHeld < 32L * 1024 * 1024)
        }
    }

    /** The staged tail is not materialized before its stage runs. */
    @Test fun stagedTailIsAdmittedOnlyInItsOwnStage() {
        val folder = SyntheticFolder(count = 1_000)
        val admitted = ArrayList<String>()
        val admission = StagedAdmission(
            window = 100,
            items = folder.items(),
            describe = ::candidate,
            check = { emptyList() },
            decide = { ConflictChoice.Skip },
            admit = { s, _ -> admitted += s.path; true },
        )
        val first = admission.stage()
        assertEquals(100, first.admitted)
        assertFalse(first.finished)
        assertEquals(100, admitted.size)
        assertTrue("only the first stage is materialized, produced ${folder.produced}", folder.produced <= 101)
        while (!admission.stage().finished) { /* drain the stages */ }
        assertEquals(1_000, admitted.size)
        assertEquals(1_000, folder.produced)
    }

    /** After a pending-only stop no tail entry is admitted, even mid-stage. */
    @Test fun noTailAdmissionAfterCancel() {
        val folder = SyntheticFolder(count = 100)
        val admitted = ArrayList<String>()
        lateinit var admission: StagedAdmission<Synthetic>
        admission = StagedAdmission(
            window = 10,
            items = folder.items(),
            describe = ::candidate,
            check = { emptyList() },
            decide = { ConflictChoice.Skip },
            admit = { s, _ ->
                admitted += s.path
                if (admitted.size == 25) admission.cancel() // mid-stage stop
                true
            },
        )
        repeat(2) { assertFalse(admission.stage().finished) }
        assertEquals(20, admitted.size)
        val third = admission.stage()
        // The gate closes inside the stage: entries 26..30 are dropped unadmitted.
        assertEquals(25, admitted.size)
        assertEquals(5, third.dropped)
        assertTrue(third.finished)
        val after = admission.stage()
        assertTrue(after.finished)
        assertEquals(0, after.admitted)
        assertEquals("admitted count freezes after cancel", 25, admitted.size)
        assertEquals(25L, admission.admitted)
        assertEquals(5L, admission.dropped)
        assertEquals("nothing stays resident", 0L, admission.resident)
        assertTrue("the unadmitted tail is dropped unenumerated", folder.produced <= 31)
    }

    /** Skips never reach the queue and every entry is admitted at most once. */
    @Test fun everyEntryIsAdmittedAtMostOnceAndSkipsStayOut() {
        val folder = SyntheticFolder(count = 60)
        val admitted = ArrayList<String>()
        val admission = StagedAdmission(
            window = 8,
            items = folder.items(),
            describe = ::candidate,
            // every third entry collides: identical (skip), kind mismatch (skip), other name (keep both)
            check = { candidates -> candidates.filter { it.local_id.toInt() % 3 != 2 }.map { c ->
                val i = c.local_id.toInt()
                conflict(c.local_id, kind = if (i % 3 == 1) "kind_mismatch" else "same_name", identical = true)
            } },
            decide = { stagedChoice(it, null) },
            admit = { s, policy ->
                assertEquals(ConflictPolicy.Overwrite, policy) // the unconflicted third
                admitted += s.path
                true
            },
        )
        while (!admission.stage().finished) { /* drain */ }
        assertEquals(20L, admission.admitted)
        assertEquals(40L, admission.skipped)
        assertEquals(20, admitted.size)
        assertEquals("no hidden duplicates", admitted.size, admitted.toSet().size)
        assertEquals(folder.produced.toLong(), admission.admitted + admission.skipped)
    }

    /** The review decisions and their defaults land as the right admission policy. */
    @Test fun reviewDecisionsAndFallbacksResolvePerEntry() {
        val choices = mapOf("0" to ConflictChoice.Overwrite)
        val folder = SyntheticFolder(count = 4)
        val admitted = ArrayList<Pair<String, ConflictPolicy>>()
        val admission = StagedAdmission(
            window = 4,
            items = folder.items(),
            describe = ::candidate,
            check = { candidates -> candidates.map { c ->
                when (c.local_id.toInt()) {
                    0 -> conflict(c.local_id, identical = true) // reviewed: Overwrite wins
                    1 -> conflict(c.local_id) // reviewed: KeepBoth wins
                    2 -> conflict(c.local_id, kind = "kind_mismatch") // locked to Skip
                    else -> conflict(c.local_id, identical = true) // unreviewed tail default: Skip
                }
            } },
            decide = { c -> choices[c.local_id] ?: stagedChoice(c, null) },
            admit = { s, policy -> admitted += s.path to policy; true },
        )
        while (!admission.stage().finished) { /* drain */ }
        assertEquals(2L, admission.admitted)
        assertEquals(2L, admission.skipped)
        assertEquals(listOf(ConflictPolicy.Overwrite, ConflictPolicy.KeepBoth), admitted.map { it.second })
    }

    /** The batch-wide fallback reaches unreviewed entries but never unmasks a kind mismatch. */
    @Test fun fallbackDecidesUnreviewedEntriesOnly() {
        assertEquals(ConflictChoice.Skip, stagedChoice(conflict("0", kind = "kind_mismatch"), ConflictChoice.KeepBoth))
        assertEquals(ConflictChoice.Skip, stagedChoice(conflict("0", identical = true), null))
        assertEquals(ConflictChoice.KeepBoth, stagedChoice(conflict("0"), null))
        assertEquals(ConflictChoice.Overwrite, stagedChoice(conflict("0"), ConflictChoice.Overwrite))
        val choices = mapOf("0" to ConflictChoice.KeepBoth)
        val folder = SyntheticFolder(count = 2)
        val admitted = ArrayList<ConflictPolicy>()
        val admission = StagedAdmission(
            window = 2,
            items = folder.items(),
            describe = ::candidate,
            check = { candidates -> candidates.map { conflict(it.local_id) } },
            decide = { c -> choices[c.local_id] ?: stagedChoice(c, ConflictChoice.Overwrite) },
            admit = { _, policy -> admitted += policy; true },
        )
        while (!admission.stage().finished) { /* drain */ }
        assertEquals(listOf(ConflictPolicy.KeepBoth, ConflictPolicy.Overwrite), admitted)
    }
}
