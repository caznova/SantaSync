package io.acaz.ssync

import org.junit.Assert.*
import org.junit.Test

/**
 * The dataSync time limit of API 35+ as the app records it, against what ActiveServices does for
 * one app and type: after a timeout no dataSync promotion is accepted until the app is next on
 * top or a day has passed. The clock and the store are the test's.
 */
class DataSyncLimitTest {
    private class Rig {
        var elapsed = 10_000L
        var wall = 1_700_000_000_000L
        var stored = 0L
        var saves = 0
        var clears = 0
        fun limit() = DataSyncLimit({ elapsed }, { wall }, { stored }, { stored = it; saves++ }, { stored = 0; clears++ })
        fun hour() { elapsed += 3_600_000; wall += 3_600_000 }
    }

    private val day = 24 * 3_600_000L
    private val settle = 2_000L

    @Test fun timeoutRefusesEveryPromotionUntilTheAppIsNextOnTop() {
        val r = Rig()
        val limit = r.limit()
        assertEquals(DataSyncLimit.ServiceStart.Promoting, limit.serviceStart())
        assertTrue(limit.promotionAllowed())

        limit.onTimeout()
        repeat(5) {
            r.hour()
            assertTrue(limit.spent())
            assertEquals(DataSyncLimit.ServiceStart.None, limit.serviceStart())
            assertFalse(limit.promotionAllowed())
        }
        assertEquals("one record for one timeout", 1, r.saves)

        limit.onAppForeground()
        assertEquals("the system has not raised the app to the top yet", DataSyncLimit.ServiceStart.None, limit.serviceStart())
        r.elapsed += settle - 1
        assertTrue(limit.spent())
        r.elapsed += 1
        assertFalse(limit.spent())
        assertEquals("the export service may test the lifted limit", DataSyncLimit.ServiceStart.Plain, limit.serviceStart())
        assertTrue("the visit on top reset the system's ledger for workers at once", limit.promotionAllowed())
        assertEquals("the record is gone", 0L, r.stored)
        assertEquals(1, r.clears)

        limit.onPromoted()
        assertEquals(DataSyncLimit.ServiceStart.Promoting, limit.serviceStart())
        assertTrue(limit.promotionAllowed())
    }

    @Test fun leavingTheTopAfterASettledVisitIsTheProofItself() {
        val r = Rig()
        val limit = r.limit()
        limit.onTimeout()
        limit.onAppForeground()
        r.elapsed += settle - 1
        limit.onAppBackground()
        assertEquals("a visit too short to reach the top lifts nothing", DataSyncLimit.ServiceStart.None, limit.serviceStart())
        assertEquals(1, r.saves)

        limit.onAppForeground()
        r.elapsed += settle
        assertEquals(DataSyncLimit.ServiceStart.Plain, limit.serviceStart())
        assertTrue(limit.promotionAllowed())
        limit.onAppBackground()
        assertEquals(DataSyncLimit.ServiceStart.Promoting, limit.serviceStart())
        assertTrue(limit.promotionAllowed())
        assertEquals(0L, r.stored)
    }

    /**
     * ActiveServices resets its ledger whenever the app is TOP: the visit that lifts the limit
     * makes workers eligible again, for as long as it lasts. Holding them back until the app had
     * left the top left every pin asked for during the visit without a download.
     */
    @Test fun workersAreEligibleAgainForTheWholeVisitThatLiftsTheLimit() {
        val r = Rig()
        val limit = r.limit()
        limit.onTimeout()
        r.hour()
        limit.onAppForeground()
        r.elapsed += settle - 1
        assertFalse("the system has not raised the app to the top yet", limit.promotionAllowed())
        r.elapsed += 1
        assertTrue(limit.promotionAllowed())
        repeat(6) {
            r.hour()
            assertTrue("still on top: a pin asked for now downloads", limit.promotionAllowed())
            assertEquals("the export service alone waits for its proof", DataSyncLimit.ServiceStart.Plain, limit.serviceStart())
        }
    }

    /** The app was opened while the system's callback was still on its way. */
    @Test fun timeoutThatArrivesWhileTheAppIsOnTopCountsFromTheTimeout() {
        val r = Rig()
        val limit = r.limit()
        limit.onAppForeground()
        r.elapsed += 60_000
        limit.onTimeout()
        r.elapsed += settle - 1
        assertEquals(DataSyncLimit.ServiceStart.None, limit.serviceStart())
        r.elapsed += 1
        assertEquals(DataSyncLimit.ServiceStart.Plain, limit.serviceStart())
        assertEquals(DataSyncLimit.ServiceStart.Plain, limit.serviceStart()) // idempotent
    }

    @Test fun limitLiftsAfterADayWithoutTheApp() {
        val r = Rig()
        val limit = r.limit()
        limit.onTimeout()
        repeat(23) { r.hour(); assertEquals(DataSyncLimit.ServiceStart.None, limit.serviceStart()) }
        r.elapsed += 3_600_000 - 1
        assertEquals(DataSyncLimit.ServiceStart.None, limit.serviceStart())
        r.elapsed += 1
        assertEquals("no proof is needed a day later", DataSyncLimit.ServiceStart.Promoting, limit.serviceStart())
        assertFalse(limit.spent())
        assertEquals(0L, r.stored)
    }

    @Test fun recordSurvivesTheProcessUntilTheAppIsNextOnTop() {
        val r = Rig()
        r.limit().onTimeout()
        val later = r.limit()
        assertTrue(later.spent())
        assertEquals(DataSyncLimit.ServiceStart.None, later.serviceStart())
        assertFalse(later.promotionAllowed())

        later.onAppForeground()
        r.elapsed += settle
        later.onAppBackground()
        assertEquals(DataSyncLimit.ServiceStart.Promoting, later.serviceStart())
        assertEquals(0L, r.stored)
        assertEquals("nothing is left for the next process to honor", DataSyncLimit.ServiceStart.Promoting, r.limit().serviceStart())
    }

    @Test fun recordIsDroppedOnceADayHasPassedEvenWithoutTheApp() {
        val r = Rig()
        r.limit().onTimeout()
        r.wall += day - 1
        assertEquals(DataSyncLimit.ServiceStart.None, r.limit().serviceStart())
        r.wall += 1
        assertEquals(DataSyncLimit.ServiceStart.Promoting, r.limit().serviceStart())
        assertEquals("a day-old record is not kept", 0L, r.stored)
    }

    /** A clock set back must not keep the app from its foreground service for longer than a day. */
    @Test fun inProcessDayBoundsARecordTheWallClockWouldKeep() {
        val r = Rig()
        val limit = r.limit()
        limit.onTimeout()
        r.wall -= 100 * day
        repeat(23) { r.hour(); assertEquals(DataSyncLimit.ServiceStart.None, limit.serviceStart()) }
        r.hour()
        assertEquals(DataSyncLimit.ServiceStart.Promoting, limit.serviceStart())
    }

    @Test fun laterTimeoutDoesNotMoveTheFirstRecord() {
        val r = Rig()
        val limit = r.limit()
        limit.onTimeout()
        r.hour()
        limit.onTimeout()
        assertEquals(1, r.saves)
        r.elapsed += day - 3_600_000
        assertEquals(DataSyncLimit.ServiceStart.Promoting, limit.serviceStart())
    }

    @Test fun refusedConfirmationIsTheLimitAgain() {
        val r = Rig()
        val limit = r.limit()
        limit.onTimeout()
        limit.onAppForeground()
        r.elapsed += settle
        assertEquals(DataSyncLimit.ServiceStart.Plain, limit.serviceStart())
        limit.onTimeout() // the service's startForeground() threw
        assertEquals(DataSyncLimit.ServiceStart.None, limit.serviceStart())
        assertEquals("recorded for a later process", r.wall, r.stored)
        limit.onPromoted()
        assertEquals(DataSyncLimit.ServiceStart.None, limit.serviceStart())
        r.elapsed += settle
        assertEquals(DataSyncLimit.ServiceStart.Plain, limit.serviceStart())
    }

    /**
     * Service.onTimeout: the record is written before the stop, because the process may die with
     * the service, and nothing waits for a transfer. The stop is not bound to a start id.
     */
    @Test fun timeoutStopRecordsFirstAndStopsAtOnce() {
        val r = Rig()
        val limit = r.limit()
        val calls = mutableListOf<String>()
        fun record() { calls += "record ${r.stored}" }
        limit.stopOnTimeout { record(); calls += "stop" }
        limit.stopOnTimeout { record(); calls += "stop for a newer start" }
        assertEquals(listOf("record ${r.wall}", "stop", "record ${r.wall}", "stop for a newer start"), calls)
        assertEquals("one timeout, one record", 1, r.saves)
        assertEquals("the clock never moved", 10_000L, r.elapsed)
        assertEquals(DataSyncLimit.ServiceStart.None, limit.serviceStart())
    }
}
