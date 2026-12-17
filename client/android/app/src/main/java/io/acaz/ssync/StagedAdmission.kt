package io.acaz.ssync

import java.util.concurrent.atomic.AtomicInteger

/**
 * Bounded, cancellable admission of a lazily enumerated batch into the durable upload queue.
 *
 * Metadata for at most [window] entries is resident at once: entries are pulled from [items] only
 * when their stage is admitted, so the staged tail of a large folder is never materialized before
 * its turn and [cancel] drops it unenumerated. Each stage conflict-checks exactly its own
 * candidates against the vault and hands every decided entry to [admit].
 *
 * Linearization point: each entry is *claimed* by one atomic transition of the gate
 * (open -> claimed) immediately before [admit] runs, and [cancel] is one atomic transition to
 * closed. A cancel ordered before an entry's claim drops that entry, however late it lands
 * (during the vault check, the review decision, or between them and the enqueue); an entry
 * claimed before the cancel completes its enqueue. So after [cancel] returns at most the one
 * already-claimed entry is still enqueued, and nothing else ever is. [cancel] never waits for an
 * enqueue in flight, so it is safe from any thread, including from inside [admit].
 *
 * Pure Kotlin: the host supplies metadata ([describe]), the vault check ([check]), the review
 * decision ([decide]) and the durable enqueue ([admit], which must associate the row's source
 * before a worker can open it and returns whether a durable row now exists). An [admit] that
 * returns false is counted in [failed], never in [admitted]; one that throws aborts the stage,
 * releases its remaining entries as dropped, closes the gate and rethrows. TransferManager drives
 * this over SAF metadata; tests drive it over synthetic folders.
 */
internal class StagedAdmission<T>(
    private val window: Int,
    items: Sequence<T>,
    private val describe: (T) -> UploadCandidate,
    private val check: (List<UploadCandidate>) -> List<UploadConflict>,
    private val decide: (UploadConflict) -> ConflictChoice,
    private val admit: (T, ConflictPolicy) -> Boolean,
    firstIndex: Int = 0,
) {
    init {
        require(window > 0) { "admission window must be positive" }
    }

    /** Outcome of one stage. [finished] means the enumeration is exhausted or the gate closed. */
    data class Stage(val admitted: Int, val skipped: Int, val dropped: Int, val finished: Boolean, val failed: Int = 0)

    private val gate = AtomicInteger(OPEN)
    private var entries: Iterator<T>? = items.iterator()
    private var index = firstIndex
    private var finished = false

    /** Entries pulled out of the enumeration so far. */
    var pulled = 0L
        private set
    /** Entries whose [admit] succeeded (durable rows). */
    var admitted = 0L
        private set
    /** Entries resolved to Skip (conflict policy or kind mismatch) and never enqueued. */
    var skipped = 0L
        private set
    /** Entries dropped unadmitted by [cancel] or by an aborted stage. */
    var dropped = 0L
        private set
    /** Entries whose [admit] reported or threw a failure; no durable row was kept. */
    var failed = 0L
        private set

    val isCancelled: Boolean get() = gate.get() == CLOSED
    val isFinished: Boolean get() = finished
    /** Entries currently resident between pull and release; never exceeds the window. */
    val resident: Long get() = pulled - admitted - skipped - dropped - failed

    /**
     * Closes the admission gate. The staged tail is left unenumerated and dropped; entries
     * already pulled but not yet claimed are dropped unadmitted. Idempotent, non-blocking and
     * safe from any thread: everything claimed before the call keeps its durable row.
     */
    fun cancel() {
        gate.set(CLOSED)
    }

    /** The linearization point: claims the gate for one enqueue, or fails once it is closed. */
    private fun claim(): Boolean = gate.compareAndSet(OPEN, CLAIMED)

    /** Releases a claim; a cancel that landed while the enqueue ran keeps the gate closed. */
    private fun release() {
        gate.compareAndSet(CLAIMED, OPEN)
    }

    /**
     * Admits up to one window of entries. Stops pulling at once when [cancel] closes the gate,
     * so no entry is enqueued after a cancel unless it was already claimed.
     */
    fun stage(): Stage {
        if (finished) return Stage(0, 0, 0, true)
        if (isCancelled) {
            finish()
            return Stage(0, 0, 0, true)
        }
        val batch = ArrayList<T>(window)
        val candidates = ArrayList<UploadCandidate>(window)
        val entries = this.entries ?: run { finish(); return Stage(0, 0, 0, true) }
        while (batch.size < window && !isCancelled && entries.hasNext()) {
            val item = entries.next()
            pulled++
            batch.add(item)
            candidates.add(describe(item).copy(local_id = (index++).toString()))
        }
        var admittedNow = 0
        var skippedNow = 0
        var droppedNow = 0
        var failedNow = 0
        var next = 0
        try {
            val conflicts = if (isCancelled || batch.isEmpty()) emptyMap() else {
                check(candidates).associateBy { it.local_id }
            }
            while (next < batch.size) {
                val i = next
                if (isCancelled) break
                val conflict = conflicts[candidates[i].local_id]
                val policy = when {
                    conflict == null -> ConflictPolicy.Overwrite
                    conflict.conflict_kind == "kind_mismatch" -> null
                    else -> when (decide(conflict)) {
                        ConflictChoice.Skip, ConflictChoice.Cancel -> null
                        ConflictChoice.Overwrite -> ConflictPolicy.Overwrite
                        ConflictChoice.KeepBoth -> ConflictPolicy.KeepBoth
                    }
                }
                if (policy == null) {
                    next++
                    skipped++
                    skippedNow++
                    continue
                }
                if (!claim()) break
                next++
                val ok = try {
                    admit(batch[i], policy)
                } catch (e: Throwable) {
                    failed++
                    failedNow++
                    throw e
                } finally {
                    release()
                }
                if (ok) {
                    admitted++
                    admittedNow++
                } else {
                    failed++
                    failedNow++
                }
            }
        } catch (e: Throwable) {
            dropped += batch.size - next
            cancel()
            finish()
            throw e
        }
        val rest = batch.size - next
        dropped += rest
        droppedNow += rest
        if (isCancelled || !entries.hasNext()) finish()
        return Stage(admittedNow, skippedNow, droppedNow, finished, failedNow)
    }

    /** Releases the enumeration so the unadmitted tail is dropped, not kept reachable. */
    private fun finish() {
        finished = true
        entries = null
    }

    private companion object {
        const val OPEN = 0
        const val CLAIMED = 1
        const val CLOSED = 2
    }
}

/**
 * How a staged tail entry resolves when the pre-upload review never showed it: kind mismatches
 * always skip, otherwise the review's batch-wide [fallback] wins, and with no fallback the
 * dialog's pre-filled default applies (identical files skip, others keep both).
 */
internal fun stagedChoice(conflict: UploadConflict, fallback: ConflictChoice?): ConflictChoice = when {
    conflict.conflict_kind == "kind_mismatch" -> ConflictChoice.Skip
    else -> fallback ?: when {
        conflict.likely_identical -> ConflictChoice.Skip
        else -> ConflictChoice.KeepBoth
    }
}

/**
 * Pending-only stop of the durable queue: cancels exactly the jobs that have not started and
 * returns their ids. Rows are retained as [TransferJobState.Cancelled] and keep their journals,
 * sources and grants, so a later `transferResume` restarts them without re-sending journaled
 * chunks. Jobs the driver already admitted ([TransferJobState.Running]) and finished jobs are
 * untouched; they run out and keep their rows.
 */
internal fun cancelPendingJobs(vault: SsyncVault, jobs: List<TransferJobInfo>): List<ULong> {
    val stopped = ArrayList<ULong>()
    for (job in jobs) if (job.state == TransferJobState.Queued) {
        vault.transferCancel(job.id)
        stopped.add(job.id)
    }
    return stopped
}
