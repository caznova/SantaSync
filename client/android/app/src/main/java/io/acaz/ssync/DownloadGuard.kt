package io.acaz.ssync

/** StatFs(path) throws when statvfs cannot inspect the volume. Zero, unlike null, is a measurement. */
internal fun sampleFreeBytes(sample: (() -> Long)?): Long? = try {
    sample?.invoke()
} catch (_: IllegalArgumentException) { null } catch (_: SecurityException) { null }

/** The core admits actual cache misses, across ALL callers. Never consult today's listing for a
 * read through a versioned handle. Hits need neither free space nor eviction. */
internal class DownloadGuard(private val core: SsyncVault, private val settings: AppSettings,
                             private val admitted: Installation = Installation(),
                             private val availableBytes: (() -> Long)? = null,
                             private val networkClass: () -> NetworkClassification = { NetworkClassification.Unknown }) : SsyncVault by core {
    private inline fun <T> download(call: () -> T): T {
        if (!admitted.current) throw SsyncError.Cancelled()
        val result = try { call() } catch (_: SsyncError.NoSpace) {
            if (!admitted.current) throw SsyncError.Cancelled()
            try {
                // Only now did a real miss fail admission. Include any existing reserve deficit.
                val available = sampleFreeBytes(availableBytes)
                val deficit = available?.let { (settings.minFreeBytes - it).coerceAtLeast(0) } ?: 0L
                core.evict_cache(deficit.toULong() + (16 * MIB).toULong())
                call()
            } catch (e: SsyncError.NoSpace) {
                admitted.publish { settings.pausedForSpace = true }
                throw e
            }
        }
        admitted.publish { if (settings.pausedForSpace) settings.pausedForSpace = false }
        return result
    }

    private inline fun unlock(call: () -> Unit) {
        call()
        try {
            settings.applyReserve(core)
            // Workers can restore a session before any Activity starts, so the device's caps,
            // the saved policy and the *current* network class are all applied here: the core
            // resets the class to `Unknown` on every unlock and a Wi-Fi/LAN-only policy must
            // not be decided on a stale or missing sample.
            settings.applyBandwidth(admitted, setLimits = core::setTransferLimits)
            settings.applyTransferPolicy(admitted, setPolicy = core::setTransferPolicy)
            core.setNetworkClass(networkClass())
        } catch (e: Exception) { core.lock(); throw e }
    }
    override fun unlock_with_password(password: String) = unlock { core.unlock_with_password(password) }
    override fun unlock_with_recovery_key(recovery_key: String) = unlock { core.unlock_with_recovery_key(recovery_key) }
    override fun unlock_with_session_key(key: ByteArray) = unlock { core.unlock_with_session_key(key) }
    override fun thumbnail(id: String) = download { core.thumbnail(id) }
    override fun thumbnailStep(owner: String) = download { core.thumbnailStep(owner) }
    override fun thumbnailStepBudgeted(owner: String, maxBytes: ULong) = download { core.thumbnailStepBudgeted(owner, maxBytes) }
    override fun read_file(id: String, offset: ULong, len: UInt) = download { core.read_file(id, offset, len) }
    override fun readFileRange(id: String, offset: ULong, len: UInt) = download { core.readFileRange(id, offset, len) }
    override fun pin_download_step(max_bytes: ULong): PinProgress {
        if (!admitted.current) throw SsyncError.Cancelled()
        // A zero-budget inventory neither evicts nor proves a download fits the reserve.
        return if (max_bytes == 0uL) core.pin_download_step(0u) else download { core.pin_download_step(max_bytes) }
    }
    override fun open_file(id: String): FileReader {
        if (!admitted.current) throw SsyncError.Cancelled()
        val r = core.open_file(id)
        return object : FileReader by r {
            override fun read(offset: ULong, len: UInt) = download { r.read(offset, len) }
            override fun read_next(len: UInt) = download { r.read_next(len) }
        }
    }
    override fun readNodeVersionRange(id: String, version_seq: ULong, offset: ULong, len: UInt) =
        download { core.readNodeVersionRange(id, version_seq, offset, len) }
    override fun nodeVersionThumbnail(id: String, version_seq: ULong) =
        download { core.nodeVersionThumbnail(id, version_seq) }
    override fun openNodeVersion(id: String, version_seq: ULong): FileReader {
        if (!admitted.current) throw SsyncError.Cancelled()
        val r = core.openNodeVersion(id, version_seq)
        return object : FileReader by r {
            override fun read(offset: ULong, len: UInt) = download { r.read(offset, len) }
            override fun read_next(len: UInt) = download { r.read_next(len) }
        }
    }
}
