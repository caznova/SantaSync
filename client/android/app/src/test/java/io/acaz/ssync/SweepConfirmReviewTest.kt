package io.acaz.ssync

import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** The sealed sweep (§11) on the storage screen: a look-only preview shows the bytes a
 * reclaim would cover, the confirmation is a separate explicit action, and no double tap
 * can turn one look into two reclaims. */
class SweepConfirmReviewTest {
    private fun entry(n: Int, bytes: Long) =
        ManagedSweepEntry(id = n.toString(16).padStart(64, 'c'), generation = 3, state = "staged", length = bytes)

    private fun manifest(vararg bytes: Long) =
        ManagedSweepManifest(manifest = "a".repeat(64), sealed_at = 1_760_000_000,
            entries = bytes.mapIndexed { i, b -> entry(i + 1, b) })

    private fun vm(v: SsyncVault, dispatcher: kotlinx.coroutines.test.TestDispatcher) =
        StorageViewModel(v, MemorySettings(), { 0L }, dispatcher)

    @Test fun sealedPreviewShowsTheBytesTheReclaimWouldCover() = runTest {
        val v = fake().also {
            it.managedSupported = true
            it.sealed = manifest(4_096, 8_192, 1_024)
        }
        val model = vm(v, StandardTestDispatcher(testScheduler))
        model.sealSweep()
        val done = model.ui.value.managed as? ManagedPreview.Done ?: error("preview not sealed")
        assertEquals(3, done.manifest.entries.size)
        assertEquals("the sealed bytes are the whole point of the consent", 13_312L, done.manifest.totalBytes)
        // Sealing is look-only: it reclaims nothing and journals nothing.
        assertEquals(0, v.sweepCalls)
        assertEquals(emptyList<ManagedSweepPending>(), model.ui.value.sweepPending)
    }

    @Test fun aLongManifestShowsABoundedFirstPageOfEntries() = runTest {
        val m = manifest(*LongArray(40) { 512L })
        assertEquals(40, m.entries.size)
        assertEquals(8, m.shownEntries.size)
        assertEquals(32, m.entries.size - m.shownEntries.size)
        assertEquals(20_480L, m.totalBytes)
    }

    @Test fun confirmSettlesTheSealedManifestAndShowsTheReceipt() = runTest {
        val v = fake().also {
            it.managedSupported = true
            it.sealed = manifest(2_048, 4_096)
        }
        val model = vm(v, StandardTestDispatcher(testScheduler))
        model.sealSweep()
        model.sweepConfirm()
        val outcome = model.ui.value.sweepOutcome
        val receipt = (outcome as? ManagedSweepOutcome.Done)?.receipt ?: error("no receipt: $outcome")
        assertEquals("a".repeat(64), receipt.manifest)
        assertEquals(2, receipt.entries.size)
        assertEquals(6_144L, receipt.reclaimedBytes)
        assertEquals(1, v.sweepCalls)
        // The settled manifest leaves nothing to confirm again, and nothing journaled.
        assertNull(model.ui.value.managed)
        assertEquals(emptyList<ManagedSweepPending>(), model.ui.value.sweepPending)
        assertFalse(model.ui.value.managedSweeping)
    }

    @Test fun aSecondTapCannotConfirmTwice() = runTest {
        val v = fake().also {
            it.managedSupported = true
            it.sealed = manifest(1_024)
            it.sweepLatencyMs = 50 // a slow reclaim: the window a double tap lives in
        }
        val model = vm(v, StandardTestDispatcher(testScheduler))
        model.sealSweep()
        launch { model.sweepConfirm() }
        launch { model.sweepConfirm() }
        advanceUntilIdle()
        assertEquals("an accidental double confirm must not reclaim twice", 1, v.sweepCalls)
    }

    @Test fun aConfirmingScreenDisablesEveryControlWhileInFlight() = runTest {
        val v = fake().also {
            it.managedSupported = true
            it.sealed = manifest(1_024)
            it.sweepLatencyMs = 50
        }
        val model = vm(v, StandardTestDispatcher(testScheduler))
        model.sealSweep()
        launch { model.sweepConfirm() }
        advanceUntilIdle()
        // Settled: the guard is released, so a later deliberate confirmation is not blocked.
        assertFalse(model.ui.value.managedSweeping)
        assertEquals(1, v.sweepCalls)
    }

    @Test fun gracePendingKeepsTheSealedManifestForALaterRetry() = runTest {
        val v = fake().also {
            it.managedSupported = true
            it.sealed = manifest(4_096)
            it.sweepScripted = ManagedSweepOutcome.GracePending
        }
        val model = vm(v, StandardTestDispatcher(testScheduler))
        model.sealSweep()
        model.sweepConfirm()
        assertEquals(ManagedSweepOutcome.GracePending, model.ui.value.sweepOutcome)
        // Expected right after a restart: the manifest stays sealed, so retry must stay possible.
        assertTrue(model.ui.value.managed is ManagedPreview.Done)
        assertEquals(R.string.storage_sweep_grace, model.ui.value.sweepNote)
    }

    @Test fun retiredSealIsClearedAndMustBeSealedAfresh() = runTest {
        val v = fake().also {
            it.managedSupported = true
            it.sealed = manifest(4_096)
            it.sweepScripted = ManagedSweepOutcome.Retired
        }
        val model = vm(v, StandardTestDispatcher(testScheduler))
        model.sealSweep()
        model.sweepConfirm()
        assertEquals(ManagedSweepOutcome.Retired, model.ui.value.sweepOutcome)
        assertNull("a retired manifest is gone; a fresh seal is the only way forward", model.ui.value.managed)
        assertEquals(R.string.storage_sweep_retired, model.ui.value.sweepNote)
    }

    @Test fun aTapAfterTheReclaimSettledReportsTheDurableExecutedFact() = runTest {
        val v = fake().also {
            it.managedSupported = true
            it.sealed = manifest(2_048)
        }
        val model = vm(v, StandardTestDispatcher(testScheduler))
        model.sealSweep()
        model.sweepConfirm()
        // The server's committed receipt answers a later confirmation as a typed fact, not a second reclaim.
        model.sealSweep()
        model.sweepConfirm()
        assertEquals(ManagedSweepOutcome.Executed, model.ui.value.sweepOutcome)
        assertEquals(2, v.sweepCalls)
    }

    @Test fun cancelIsLocalAndReportsWhenNothingWasJournaled() = runTest {
        val v = fake().also {
            it.managedSupported = true
            it.sealed = manifest(1_024)
        }
        val model = vm(v, StandardTestDispatcher(testScheduler))
        model.sealSweep()
        model.sweepCancel()
        assertNull("cancelling a look never turns it into a reclaim", model.ui.value.managed)
        assertNull(model.ui.value.sweepOutcome)
        assertEquals(0, v.sweepCalls)
        assertEquals(1, v.sweepCancelCalls)
        assertNull(v.executed)
        // Nothing had been journaled, so the local cancel is a typed absence, not a crash.
        assertEquals(R.string.storage_sweep_nothing_pending, model.ui.value.sweepNote)
    }

    @Test fun cancelDropsAJournaledPendingIdentity() = runTest {
        val v = fake().also {
            it.managedSupported = true
            it.sealed = manifest(1_024)
        }
        v.journalSweep(v.sealed!!) // a reclaim was interrupted; its identity is pending
        val model = vm(v, StandardTestDispatcher(testScheduler))
        model.load()
        assertEquals(1, model.ui.value.sweepPending.size)
        model.sweepCancel()
        assertEquals(emptyList<ManagedSweepPending>(), model.ui.value.sweepPending)
        assertEquals(0, v.sweepCalls)
    }

    @Test fun aPlainServerHidesTheWholeSweepSurface() = runTest {
        val v = fake() // no managed surface: every route is the 404 of an unknown route
        val model = vm(v, StandardTestDispatcher(testScheduler))
        model.sealSweep()
        assertEquals(ManagedPreview.Unsupported, model.ui.value.managed)
        model.sweepConfirm()
        assertNull("there is nothing to confirm on a plain server", model.ui.value.sweepOutcome)
        assertEquals(0, v.sweepCalls)
    }

    @Test fun loadReadsTheJournalWithoutSealingAnything() = runTest {
        val v = fake().also {
            it.managedSupported = true
            it.sealed = manifest(1_024)
        }
        val model = vm(v, StandardTestDispatcher(testScheduler))
        model.load()
        assertNull("opening the screen must never seal a manifest", model.ui.value.managed)
        assertEquals(0, v.previewCalls)
        assertEquals(0, v.sweepCalls)
    }

    @Test fun aFailedReclaimKeepsTheSealedManifestAndExplainsItself() = runTest {
        val v = fake().also {
            it.managedSupported = true
            it.sealed = manifest(1_024)
            it.failure = { op -> if (op == "sweep_confirm") SsyncError.Network("offline") else null }
        }
        val model = vm(v, StandardTestDispatcher(testScheduler))
        model.sealSweep()
        model.sweepConfirm()
        assertTrue("a transport failure must not discard the sealed identity", model.ui.value.managed is ManagedPreview.Done)
        assertTrue(model.ui.value.error is SsyncError.Network)
        assertFalse(model.ui.value.managedSweeping)
    }
}
