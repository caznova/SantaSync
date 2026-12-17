package io.acaz.ssync

/** Non-secret server deadline. Upload admission and request-rate limiting use separate stores;
 * neither changes user policy or durable transfer rows. */
internal class UploadRetryGate(
    private val read: () -> Long,
    private val write: (Long) -> Unit,
    private val remove: () -> Unit,
    private val now: () -> Long = System::currentTimeMillis,
) {
    @Synchronized fun remainingMillis(): Long = (read() - now()).coerceAtLeast(0)

    @Synchronized fun defer(retryAfterMillis: Long?): Long {
        // Missing/zero hints retain the normal initial backoff. Never cap a server hint at
        // WorkManager's maximum backoff; initial-delay wakes can represent longer deadlines.
        val delay = maxOf(30_000L, retryAfterMillis ?: 0L)
        val time = now()
        val deadline = if (delay > Long.MAX_VALUE - time) Long.MAX_VALUE else time + delay
        write(maxOf(read(), deadline))
        return remainingMillis()
    }

    // Absence is the reset state. Writing zero (or committing an empty map) leaves
    // installation state behind and even creates a file on a never-deferred install.
    @Synchronized fun clear() = remove()

    companion object {
        internal fun open(context: android.content.Context, store: String = "upload-admission"): UploadRetryGate {
            // deleteSharedPreferences evicts Android's cached handle. Resolve it on each
            // access: a captured handle would retain the old deadline after deletion and
            // could recreate it on reconfiguration. All app access uses one gate monitor.
            fun prefs() = context.getSharedPreferences(store, android.content.Context.MODE_PRIVATE)
            return UploadRetryGate(
                read = { prefs().getLong("not-before", 0) },
                write = { deadline ->
                    if (!prefs().edit().putLong("not-before", deadline).commit())
                        throw SsyncError.Io("Could not save server retry deadline")
                },
                remove = {
                    if (!context.deleteSharedPreferences(store))
                        throw SsyncError.Io("Could not clear server retry deadline")
                },
            )
        }
    }
}
