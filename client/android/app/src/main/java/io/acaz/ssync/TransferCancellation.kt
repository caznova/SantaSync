package io.acaz.ssync

import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit

private val stopProbe = Executors.newSingleThreadScheduledExecutor { task ->
    Thread(task, "ssync-transfer-stop").apply { isDaemon = true }
}

/** Join the watcher before its native cancel token is disposed, even on a failed drain. */
internal fun <T> withCancellationProbe(cancel: UploadCancel?, interrupt: () -> Unit, run: () -> T): T {
    if (cancel == null) return run()
    if (cancel.is_cancelled()) throw SsyncError.Cancelled()
    val monitor = Any()
    var active = true
    val watch = stopProbe.scheduleWithFixedDelay({
        synchronized(monitor) {
            if (active && cancel.is_cancelled()) {
                active = false
                interrupt()
            }
        }
    }, 0, 50, TimeUnit.MILLISECONDS)
    try {
        return run()
    } finally {
        synchronized(monitor) { active = false }
        watch.cancel(false)
    }
}
