package io.acaz.ssync

import java.util.UUID

/** Process-local capabilities. Only a verified reader, not an id for reopening a file, is kept. */
internal class ShareTickets(
    private val vault: SsyncVault, private val clock: () -> Long, private val report: (Int) -> Unit,
    private val revoke: (String) -> Unit,
) {
    constructor(vault: SsyncVault, clock: () -> Long, revoke: (String) -> Unit) : this(vault, clock, {}, revoke)
    companion object { const val TTL = 24L * 60 * 60 * 1000; const val MAX_OPENS = 16 }
    private var opens = 0
    @Synchronized fun acquire(id: String): AutoCloseable? {
        if (opens >= MAX_OPENS || lookup(id) == null) return null
        opens++
        var released = false
        return AutoCloseable { synchronized(this) { if (!released) { released = true; opens-- } } }
    }
    fun read(id: String, offset: Long, size: Int, data: ByteArray): Int {
        val ticket = lookup(id) ?: throw java.io.IOException("Share unavailable")
        try { return ticket.read(offset, size, data) } catch (e: Exception) {
            synchronized(this) {
                if (lookup(id) === ticket && (e !is SsyncError || !e.isLocked()))
                    report((e as? SsyncError)?.messageId() ?: R.string.err_io)
            }
            throw java.io.IOException("Share read failed") // no native message/cause crosses the grant
        }
    }
    private val active = mutableMapOf<String, Ticket>()
    private var generation = 0L

    internal class Ticket(val name: String, val mime: String, val size: Long, val expires: Long,
                          private val reader: FileReader, private val clock: () -> Long) : AutoCloseable {
        @Volatile private var closed = false
        private fun checkActive() { if (closed || clock() >= expires) throw SsyncError.Locked() }
        fun read(offset: Long, requested: Int, dest: ByteArray): Int {
            checkActive()
            require(offset >= 0 && requested in 0..dest.size)
            val n = minOf((size - offset).coerceAtLeast(0), requested.toLong(), 256L * 1024).toInt()
            if (n == 0) return 0
            val bytes = reader.read(offset.toULong(), n.toUInt())
            try {
                synchronized(this) {
                    if (bytes.size != n) throw SsyncError.Corrupt("Incomplete shared file")
                    checkActive()
                    bytes.copyInto(dest)
                }
                return n
            } finally { bytes.fill(0) }
        }
        override fun close() {
            synchronized(this) {
                if (closed) return
                closed = true
            }
            reader.close()
        }
    }

    fun issue(node: Node, checkActive: () -> Unit = {}): String {
        val epoch = synchronized(this) { generation }
        val reader = vault.open_file(node.id)
        try {
            val size = reader.size().toLong()
            if (size < 0) throw SsyncError.InvalidArgument("File too large")
            VerifiedInput(reader, checkActive).finish()
            checkActive()
            return synchronized(this) {
                if (generation != epoch) throw SsyncError.Locked()
                val id = UUID.randomUUID().toString()
                active[id] = Ticket(node.display_name, VaultProvider.mimeOf(node), size, clock() + TTL, reader, clock)
                id
            }
        } catch (e: Throwable) { reader.close(); throw e }
    }

    @Synchronized fun lookup(id: String): Ticket? {
        val t = active[id] ?: return null
        if (clock() < t.expires) return t
        remove(id); return null
    }
    @Synchronized fun remove(id: String) {
        active.remove(id)?.let { try { it.close() } finally { revoke(id) } }
    }
    @Synchronized fun clear() { generation++; active.keys.toList().forEach(::remove) }
}
