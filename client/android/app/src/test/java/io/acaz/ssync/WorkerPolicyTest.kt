package io.acaz.ssync

import androidx.work.WorkInfo
import org.junit.Assert.*
import org.junit.Test

class WorkerPolicyTest {
    @Test fun intermittentNetworksRetryButDoNotLoopForever() {
        assertTrue(retryWorker(SsyncError.Network("offline"), 0))
        assertFalse(retryWorker(SsyncError.Network("offline"), 4))
        assertTrue(retryWorker(SsyncError.UploadBusy(1000L), 0))
        assertFalse(retryWorker(SsyncError.UploadBusy(1000L), 4))
        assertFalse(retryWorker(SsyncError.Unauthorized(), 0))
    }
    @Test fun runningWorkNeedsAtMostOneSuccessor() {
        assertTrue(needsReconcile(listOf(WorkInfo.State.RUNNING)))
        assertFalse(needsReconcile(listOf(WorkInfo.State.RUNNING, WorkInfo.State.BLOCKED)))
        assertFalse(needsReconcile(listOf(WorkInfo.State.ENQUEUED)))
        assertTrue(needsReconcile(listOf(WorkInfo.State.FAILED)))
    }
}
