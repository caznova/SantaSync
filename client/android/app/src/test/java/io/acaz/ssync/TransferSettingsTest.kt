package io.acaz.ssync

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Test

class TransferSettingsTest {
    @Test fun presetsUseBinaryByteRatesAndDefaultToUnlimited() {
        assertEquals(TransferBandwidth(), MemorySettings().bandwidth.value)
        val expected = listOf(0uL, 5_242_880uL, 10_485_760uL, 26_214_400uL, 52_428_800uL)
            .map { TransferBandwidth(it, it) }
        assertEquals(expected, BandwidthPreset.entries.map { it.bandwidth })
    }

    @Test fun acceptedChangePublishesBothRatesAfterCallingCore() {
        val settings = MemorySettings()
        val change = BandwidthPreset.MiB10.bandwidth
        settings.applyBandwidth(Installation(), change) { up, down ->
            assertEquals(change, TransferBandwidth(up, down))
            assertEquals(TransferBandwidth(), settings.bandwidth.value)
        }
        assertEquals(change, settings.bandwidth.value)
        assertEquals(change.downloadBps, settings.maxDownloadBps)
    }

    @Test fun failedChangeKeepsSavedRatesAndStartupReappliesAnAsymmetricPair() {
        val saved = TransferBandwidth(100uL, 200uL)
        val settings = MemorySettings(bandwidth = saved)
        val owner = Installation()
        assertThrows(SsyncError.Locked::class.java) {
            settings.applyBandwidth(owner, BandwidthPreset.MiB5.bandwidth) { _, _ -> throw SsyncError.Locked() }
        }
        assertEquals(saved, settings.bandwidth.value)
        val reapplied = mutableListOf<TransferBandwidth>()
        settings.applyBandwidth(owner) { up, down -> reapplied += TransferBandwidth(up, down) }
        assertEquals(listOf(saved), reapplied)
        assertEquals(saved, settings.bandwidth.value)
    }

    @Test fun retirementBlocksCallsAndLatePreferenceWrites() {
        val settings = MemorySettings()
        val owner = Installation()
        val change = BandwidthPreset.MiB25.bandwidth
        settings.applyBandwidth(owner, change) { _, _ -> owner.retire() }
        assertThrows(SsyncError.Cancelled::class.java) {
            settings.applyBandwidth(owner, change) { _, _ -> error("Retired owner ran the setter") }
        }
        assertEquals(TransferBandwidth(), settings.bandwidth.value)
    }

    @Test fun coldWorkerAdmissionReappliesBothCapsOnceWithoutAnActivity() {
        val saved = TransferBandwidth(100uL, 200uL)
        val base = fake()
        val keys = MemorySessionKeyStore().apply { stored = base.export_session_key() }
        base.lock()
        val calls = mutableListOf<TransferBandwidth>()
        val core = object : SsyncVault by base {
            override fun setTransferLimits(max_upload_bps: ULong, max_download_bps: ULong) {
                assertEquals(VaultState.Unlocked, base.state())
                calls += TransferBandwidth(max_upload_bps, max_download_bps)
            }
        }
        val gate = SessionGate(DownloadGuard(core, MemorySettings(bandwidth = saved)), keys)
        val worker = Installation()
        assertEquals(true, gate.admitWorker(worker))
        assertEquals(listOf(saved), calls)
        assertEquals(true, gate.admitWorker(worker))
        assertEquals(listOf(saved), calls)
    }

    @Test fun failedCapApplyClosesTheRestoredSessionBeforeWorkerAdmission() {
        val base = fake()
        val keys = MemorySessionKeyStore().apply { stored = base.export_session_key() }
        base.lock()
        val core = object : SsyncVault by base {
            override fun setTransferLimits(max_upload_bps: ULong, max_download_bps: ULong) {
                throw SsyncError.Io("fixture")
            }
        }
        val gate = SessionGate(DownloadGuard(core, MemorySettings()), keys)
        assertThrows(SsyncError.Io::class.java) { gate.admitWorker(Installation()) }
        assertEquals(VaultState.Locked, base.state())
        assertEquals(VaultState.Locked, gate.state.value)
    }

    @Test fun onlyAnExactSavedPairSelectsAPreset() {
        for (preset in BandwidthPreset.entries) assertEquals(preset, BandwidthPreset.matching(preset.bandwidth))
        val mib10 = BandwidthPreset.MiB10.bandwidth.downloadBps
        // Asymmetric pairs (either side matching a preset) and non-preset symmetric pairs are custom.
        assertNull(BandwidthPreset.matching(TransferBandwidth(BandwidthPreset.MiB5.bandwidth.uploadBps, mib10)))
        assertNull(BandwidthPreset.matching(TransferBandwidth(mib10, 0uL)))
        assertNull(BandwidthPreset.matching(TransferBandwidth(0uL, mib10)))
        assertNull(BandwidthPreset.matching(TransferBandwidth(100uL, 100uL)))
    }
}
