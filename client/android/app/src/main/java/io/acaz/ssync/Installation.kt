package io.acaz.ssync

import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock

/** One barrier per core. Network calls run concurrently, outside its short admission lock. */
internal class CallFence {
    private val lock = ReentrantLock()
    private val drained = lock.newCondition()
    private var retiredCalls = 0

    fun awaitDrain() = lock.withLock { while (retiredCalls != 0) drained.awaitUninterruptibly() }

    fun retire(owner: Installation) = lock.withLock {
        if (owner.current) {
            owner.current = false
            retiredCalls += owner.activeCalls
            drained.signalAll()
        }
    }

    fun <T> call(owner: Installation, block: () -> T): T {
        lock.withLock {
            while (owner.current && retiredCalls != 0) drained.awaitUninterruptibly()
            if (!owner.current) throw SsyncError.Cancelled()
            owner.activeCalls++
        }
        try { return block() } finally {
            lock.withLock {
                owner.activeCalls--
                if (!owner.current && --retiredCalls == 0) drained.signalAll()
            }
        }
    }
}

/** Captured by native callers *and* publishers. Retirement doesn't wait for network I/O;
 * reuse (unlock, reset and any call through the replacement facade) does. */
internal class Installation(private val fence: CallFence = CallFence()) {
    @Volatile internal var current = true
    val commandNotices = kotlinx.coroutines.flow.MutableStateFlow(emptySet<CommandNotice>())
    internal var noticeRevision = 0L // under the publication monitor
    internal var activeCalls = 0 // under the fence
    fun <T> call(block: () -> T): T = fence.call(this, block)
    @Synchronized fun publish(block: () -> Unit) { if (current) block() }
    @Synchronized fun retire() = fence.retire(this)
}
