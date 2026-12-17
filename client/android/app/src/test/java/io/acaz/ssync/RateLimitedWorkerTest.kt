package io.acaz.ssync

import androidx.work.ListenableWorker
import kotlinx.coroutines.runBlocking
import org.junit.Assert.*
import org.junit.Test

class RateLimitedWorkerTest {
    @Test fun durableRequestDeadlineFencesRestoreAndWorkWithoutPoisoningUploadAdmission() = runBlocking {
        var clock = 1_000L
        var rateDeadline = 0L
        var uploadDeadline = 0L
        fun rate() = UploadRetryGate({ rateDeadline }, { rateDeadline = it }, { rateDeadline = 0 }, { clock })
        val upload = UploadRetryGate({ uploadDeadline }, { uploadDeadline = it }, { uploadDeadline = 0 }, { clock })
        var requests = 0
        suspend fun wake() = rateLimitedWork(rate()) { requests++; ListenableWorker.Result.success() }
        recordWorkerRefusal(SsyncError.RateLimited(90_000), rate(), upload)
        assertEquals(0L, uploadDeadline)
        repeat(3) {
            assertEquals(ListenableWorker.Result.retry(), wake()) // replacement/reopened owner
            clock += 30_000
        }
        assertEquals(0, requests)
        assertEquals(ListenableWorker.Result.success(), wake())
        assertEquals(1, requests)
        recordWorkerRefusal(SsyncError.UploadBusy(120_000), rate(), upload)
        assertEquals(0L, rate().remainingMillis()) // upload_busy must not block reads
        assertEquals(120_000L, upload.remainingMillis())
    }

    @Test fun retiredWorkerCannotRecreateForgottenDeadline() {
        var deadline = 0L
        val gate = UploadRetryGate({ deadline }, { deadline = it }, { deadline = 0 }, { 1_000 })
        val upload = UploadRetryGate({ 0 }, { error("unexpected upload refusal") }, {})
        val owner = Installation()
        owner.publish { recordWorkerRefusal(SsyncError.RateLimited(90_000), gate, upload) }
        assertEquals(90_000L, gate.remainingMillis())
        owner.retire()
        gate.clear()
        owner.publish { recordWorkerRefusal(SsyncError.RateLimited(90_000), gate, upload) }
        assertEquals(0L, deadline)
        Installation().publish { recordWorkerRefusal(SsyncError.RateLimited(90_000), gate, upload) }
        assertEquals(90_000L, gate.remainingMillis())
    }

    @Test fun nullableHintsAndFinalAttemptKeepDeadlineButPermanentErrorsDoNot() {
        var deadline = 0L
        val gate = UploadRetryGate({ deadline }, { deadline = it }, { deadline = 0 }, { 1_000 })
        val upload = UploadRetryGate({ 0 }, { error("rate limit is not upload admission") }, {})
        for (hint in listOf(null, 0L, 90_000L)) {
            val error = SsyncError.RateLimited(hint)
            assertEquals(hint, error.retryAfterMillis)
            assertEquals("rate_limited", error.message)
            assertEquals(R.string.err_rate_limited, error.messageId())
            assertTrue(retryWorker(error, 0))
            assertFalse(retryWorker(error, 4))
            recordWorkerRefusal(error, gate, upload) // persists even after retry budget exhaustion
            assertEquals(maxOf(30_000L, hint ?: 0), gate.remainingMillis())
            gate.clear()
        }
        for (error in listOf(SsyncError.Protocol("invalid Retry-After"), SsyncError.Unauthorized())) {
            assertFalse(retryWorker(error, 0))
            recordWorkerRefusal(error, gate, upload)
            assertEquals(0L, deadline)
        }
    }
}
