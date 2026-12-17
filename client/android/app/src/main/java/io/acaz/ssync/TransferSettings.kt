package io.acaz.ssync

import androidx.annotation.StringRes

/** Device-local byte rates, independent of vault identity. Zero means unlimited. */
data class TransferBandwidth(val uploadBps: ULong = 0uL, val downloadBps: ULong = 0uL)

internal enum class BandwidthPreset(val mibPerSecond: Int) {
    Unlimited(0), MiB5(5), MiB10(10), MiB25(25), MiB50(50);

    val bandwidth: TransferBandwidth
        get() = (mibPerSecond * MIB).toULong().let { TransferBandwidth(it, it) }

    companion object {
        /** The preset whose saved pair equals [saved], or null for a custom (e.g. asymmetric) pair. */
        fun matching(saved: TransferBandwidth): BandwidthPreset? = entries.firstOrNull { it.bandwidth == saved }
    }
}

/**
 * The core's vault-persisted writer controls (`writer_options` / `set_writer_options`). They are
 * stored in the encrypted vault store, not in Android preferences, and only affect uploads that
 * start (compression: are queued) after the change.
 */
internal enum class WriterToggle(@StringRes val title: Int, @StringRes val explanation: Int, val tag: String) {
    Compression(R.string.transfer_compression, R.string.transfer_compression_note, "writer-compression"),
    Delta(R.string.transfer_delta, R.string.transfer_delta_note, "writer-delta");

    fun get(options: WriterSettings): Boolean = when (this) {
        Compression -> options.compression
        Delta -> options.delta
    }

    fun with(options: WriterSettings, enabled: Boolean): WriterSettings = when (this) {
        Compression -> options.copy(compression = enabled)
        Delta -> options.copy(delta = enabled)
    }
}

/** The two clock fields of one window being added, as typed. */
internal data class WindowDraft(val start: String = "00:00", val end: String = "06:00") {
    /** The window, or null when either field is not a valid UTC clock or the pair is empty/invalid. */
    fun window(): TimeWindowConfig? {
        val s = parseUtcClock(start) ?: return null
        val e = parseUtcClock(end) ?: return null
        if (windowProblem(s, e)) return null
        return TimeWindowConfig(s, e)
    }
}
