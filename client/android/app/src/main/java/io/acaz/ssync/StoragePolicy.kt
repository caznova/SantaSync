package io.acaz.ssync

sealed class PinRunOutcome {
    object Done : PinRunOutcome()
    object Paused : PinRunOutcome()
    object Stalled : PinRunOutcome()
    data class Failed(val count: ULong) : PinRunOutcome()
    object Stopped : PinRunOutcome()
}

/** Each step is resumable. A guarded vault handles cache pressure at the actual missing blob. */
internal class PinDownloadRunner(
    private val vault: SsyncVault,
    private val settings: AppSettings,
    private val stepBytes: Long = 8 * MIB,
    private val installation: Installation = Installation(),
) {
    fun run(isStopped: () -> Boolean = { false }, onProgress: (PinProgress) -> Unit = {}): PinRunOutcome {
        while (installation.current && !isStopped()) {
            val p = try { vault.pin_download_step(stepBytes.toULong()) } catch (_: SsyncError.NoSpace) {
                installation.publish { settings.pausedForSpace = true }
                return PinRunOutcome.Paused
            }
            installation.publish {
                settings.pausedForSpace = false
                onProgress(p)
            }
            if (p.failed_files > 0u && (p.downloaded_bytes == 0uL || p.remaining_files <= p.failed_files)) return PinRunOutcome.Failed(p.failed_files)
            if (p.done) return PinRunOutcome.Done
            if (p.downloaded_bytes == 0uL) return PinRunOutcome.Stalled
        }
        return PinRunOutcome.Stopped
    }
}
