package io.acaz.ssync

import org.junit.Assert.*
import org.junit.Test

class UploadRetryGateTest {
    @Test fun serverDeadlineSurvivesNewOwnerAndEarlyWakes() {
        var persisted = 0L
        var clock = 1_000L
        fun owner() = UploadRetryGate({ persisted }, { persisted = it }, { persisted = 0 }, { clock })
        assertEquals(90_000L, owner().defer(90_000))
        clock += 30_000
        assertEquals(60_000L, owner().remainingMillis())
        assertEquals(60_000L, owner().defer(1_000))
        clock += 60_000
        assertEquals(0L, owner().remainingMillis())
    }
    @Test fun clearRemovesRatherThanWritingEvenWhenAbsent() {
        var removes = 0
        val gate = UploadRetryGate({ 0 }, { error("clear must not write") }, { removes++ })
        repeat(2) { gate.clear(); assertEquals(0L, gate.remainingMillis()) }
        assertEquals(2, removes)
    }
    @Test fun noHintHasDefaultFloorButLongHintsAreNotClamped() {
        var persisted = 0L
        val gate = UploadRetryGate({ persisted }, { persisted = it }, { persisted = 0 }, { 1_000L })
        assertEquals(30_000L, gate.defer(null))
        assertEquals(86_400_000L, gate.defer(86_400_000))
        assertEquals(Long.MAX_VALUE - 1_000, gate.defer(Long.MAX_VALUE))
        gate.clear()
        assertEquals(0L, gate.remainingMillis())
    }
}
