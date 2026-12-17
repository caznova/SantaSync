package io.acaz.ssync

/** Outcome of one drain of the durable upload queue (CLIENT_API §7.1). */
internal sealed class DrainOutcome {
    /** The driver ran every job it admitted to a terminal or yielded state. */
    data object Ran : DrainOutcome()
    /** Nothing ran: the core's policy gate blocks transfers for [reason]. */
    data class Blocked(val reason: PolicyBlockReason) : DrainOutcome()
    /** Interrupted through the caller's token; unfinished jobs stay queued with their journals. */
    data object Cancelled : DrainOutcome()
    /** The call failed (network, server, session); unfinished jobs stay queued with their journals. */
    data class Failed(val error: SsyncError) : DrainOutcome()
}

/** Marker in a failed job's `error` when the host could not reopen its source: relink, then resume. */
internal const val RELINK_REQUIRED = "source unavailable"
internal const val SOURCE_CHANGED = "upload source changed"

/**
 * Drains the core's durable upload queue with sources resolved by job. Jobs, chunk journals and
 * progress live in the encrypted store; this class only decides when to run and supplies the
 * host's sources. A job whose source cannot be reopened fails *alone* with [RELINK_REQUIRED] in
 * its error and keeps its journal: after a relink, `transferResume` continues from the chunks the
 * server still holds.
 */
internal class DurableQueue(
    private val vault: SsyncVault,
    private val resolve: (TransferJobInfo) -> UploadByteSource?,
    /** Reclassifies the network before the policy decision; the core resets to `Unknown` on unlock. */
    private val classify: () -> Unit = {},
    private val maxJobs: UInt = 16u,
) {
    /** Every job, newest first. The core caps a page at 1,000 rows; the list is not truncated at 200. */
    fun jobs(): List<TransferJobInfo> {
        val out = ArrayList<TransferJobInfo>()
        var offset = 0u
        while (true) {
            val page = vault.transferList(offset, PAGE)
            out += page
            if (page.size < PAGE.toInt()) break
            offset += PAGE
        }
        return out
    }

    fun drain(cancel: () -> Boolean, onProgress: (ULong, ULong) -> Unit = { _, _ -> }): DrainOutcome {
        if (cancel()) return DrainOutcome.Cancelled
        val jobs = jobs()
        if (jobs.none { it.state == TransferJobState.Queued || it.state == TransferJobState.Running }) return DrainOutcome.Ran
        classify()
        vault.transferPolicyBlock()?.let { return DrainOutcome.Blocked(it) }
        val byId = jobs.associateBy { it.id }
        // Core consumes each source synchronously before opening the next job. Holding every
        // descriptor until the queue empties exhausts the process FD limit on long batches.
        var opened: AutoCloseable? = null
        try {
            vault.transferRunQueue(
                max_jobs = maxJobs,
                open_source = { id ->
                    if (cancel()) throw SsyncError.Cancelled()
                    runCatching { opened?.close() }
                    opened = null
                    val job = byId[id] ?: throw SsyncError.Io(RELINK_REQUIRED)
                    val source = resolve(job) ?: throw SsyncError.Io(RELINK_REQUIRED)
                    opened = source as? AutoCloseable
                    source
                },
                progress = TransferListener { done, total -> onProgress(done, total) },
                cancel = UploadCancel { cancel() },
            )
            return DrainOutcome.Ran
        } catch (e: SsyncError.Cancelled) {
            return DrainOutcome.Cancelled
        } catch (e: SsyncError.PolicyBlocked) {
            // The policy changed under a running driver (pause, network, window end).
            val reason = vault.transferPolicyBlock()
            return if (reason == null) DrainOutcome.Failed(SsyncError.Network("Transfer policy changed"))
            else DrainOutcome.Blocked(reason)
        } catch (e: SsyncError) {
            return DrainOutcome.Failed(e)
        } finally {
            runCatching { opened?.close() }
        }
    }

    private companion object {
        const val PAGE = 1000u
    }
}

/** `R.string.*` for a durable job's recorded error; null when it has none. */
internal fun TransferJobInfo.issueRes(): Int? {
    val e = error ?: return null
    return when {
        e.contains(RELINK_REQUIRED) -> R.string.transfer_relink_needed
        e.contains(SOURCE_CHANGED) || e.contains("length changed") -> R.string.transfer_source_changed
        e.startsWith("conflict") -> R.string.err_conflict
        e.startsWith("invalid argument") -> R.string.err_invalid
        e.startsWith("I/O") -> R.string.err_io
        else -> R.string.transfer_failed
    }
}

/** True when the failure is about reaching the source, which a relink repairs. */
internal fun TransferJobInfo.needsRelink(): Boolean =
    state == TransferJobState.Failed && (error?.contains(RELINK_REQUIRED) == true || error?.contains("length changed") == true || error?.contains(SOURCE_CHANGED) == true)
