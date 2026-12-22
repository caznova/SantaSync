package io.acaz.ssync

import java.io.File
import java.text.Normalizer
import java.util.Locale

/**
 * Deterministic in-memory vault used by tests and by the explicit demo build.
 * Mirrors CLIENT_API.md §3: same names, types and errors. Content blobs are cached in 64 KiB chunks so that
 * pinning, caching, eviction and "how much is on the device" behave like the real core.
 */
internal class FakeVault(
    private val dataDir: File,
    @Suppress("unused") private val cacheDir: File,
    private val latencyMs: Long = 0,
    /** Returns an error to throw for the named operation (e.g. "sync_now"), or null. Switchable at any time. */
    @Volatile var failure: (String) -> SsyncError? = { null },
) : SsyncVault {
    companion object {
        const val PASSWORD = "correct horse"
        const val RECOVERY_KEY = "RECOVERY-KEY-0000"
        const val SERVER_TOKEN = "demo-token"
        const val CHUNK = 65536
        const val BIG_FOLDER = "Big folder"
        const val CURRENT_DEVICE_ID = "this-device"
        private const val FAKE_QR_WIDTH = 25
        val SESSION_KEY = ByteArray(32) { (it * 7 + 3).toByte() }
        private const val BASE_TIME = 1_700_000_000_000L
        private const val DAY = 86_400_000L

        private fun resource(name: String): ByteArray =
            FakeVault::class.java.classLoader!!.getResourceAsStream("demo/$name")!!.use { it.readBytes() }
    }

    private class F(
        val id: String, var parent: String, var name: String, var display: String, val dir: Boolean,
        var base: ByteArray = ByteArray(0), var pad: Int = 0, var mime: String = "", var mtime: Long = 0,
        var width: Int = 0, var height: Int = 0, var duration: Long = 0, var taken: Long = 0,
        var thumb: ByteArray? = null,
    ) {
        val size: Long get() = base.size.toLong() + pad
        val children = ArrayList<F>()
    }

    private class FakeVersionEntry(
        val nodeId: String,
        val versionSeq: ULong,
        val sourceSeq: ULong,
        val sourceOp: UInt,
        val name: String,
        val parentId: String,
        val parentPath: String,
        val dir: Boolean,
        val base: ByteArray,
        val pad: Int,
        val mime: String,
        val mtimeMs: Long,
        val createdAtMs: Long,
        val deviceName: String,
        val width: Int,
        val height: Int,
        val duration: Long,
        val taken: Long,
        val thumb: ByteArray?,
    ) {
        val size: Long get() = base.size.toLong() + pad
    }

    private class FakeTrashRecord(
        val f: F,
        val originalParentId: String,
        val originalParentPath: String,
        val trashedSeq: ULong,
        val trashedAtMs: Long,
    )

    private class FakeDeletedRecord(
        val id: String,
        val name: String,
        val dir: Boolean,
        val size: ULong,
        val mtimeMs: Long,
        val deletedSeq: ULong,
        val deletedAtMs: Long,
        val deviceName: String,
        val originalParentId: String,
        val originalParentPath: String,
    )

    private val lock = Any()
    private val nodes = HashMap<String, F>()
    private var counter = 1L
    private var activeRecoveryKey = RECOVERY_KEY
    private var rotatedRecoveryCount = 0
    private var state: VaultState = if (File(dataDir, "fake-configured").exists()) VaultState.Locked else VaultState.NotConfigured
    private val pinned = LinkedHashSet<String>()
    private val chunks = HashMap<String, HashMap<Int, Long>>()
    private val thumbsFetched = HashSet<String>()
    private val devices = LinkedHashMap<String, RegisteredDevice>()
    private val deviceTokens = HashSet<String>()
    private var serverUrl = ""
    private var nextPairing = 1
    private var nextDevice = 1
    private var lastSyncAt: Long? = null
    private var tick = 0L
    private var generation = 0L
    private var syncs = 0L
    private val root = F(ROOT_ID, ROOT_ID, "", "", true)

    init {
        nodes[ROOT_ID] = root
        build()
    }

    private fun nextId() = String.format(Locale.ROOT, "%032x", counter++)

    private fun add(parent: F, name: String, dir: Boolean, base: ByteArray = ByteArray(0), pad: Int = 0, mime: String = "",
                    mtime: Long = BASE_TIME, w: Int = 0, h: Int = 0, dur: Long = 0, taken: Long = 0, thumb: ByteArray? = null,
                    display: String = name): F {
        val f = F(nextId(), parent.id, name, display, dir, base, pad, mime, mtime, w, h, dur, taken, thumb)
        parent.children += f
        nodes[f.id] = f
        return f
    }

    private fun build() {
        val jpegs = listOf(resource("garden.jpg"), resource("sunset.jpg"), resource("water.jpg"))
        val mp4 = resource("motion.mp4")
        fun photos(parent: F, n: Int, prefix: String, seed: Int) {
            for (i in 0 until n) {
                val j = jpegs[(i + seed) % 3]
                add(parent, "%s_%04d.jpg".format(Locale.ROOT, prefix, i + 1), false, j, pad = ((i + seed) % 7) * 997,
                    mime = "image/jpeg", mtime = BASE_TIME + (seed * 1000L + i) * DAY / 4, w = 320, h = 208,
                    taken = BASE_TIME - ((i * 37 + seed) % 5000) * 3_600_000L, thumb = j)
            }
        }
        val pics = add(root, "ภาพถ่าย", true, mtime = BASE_TIME + 5 * DAY)
        val y24 = add(pics, "2024", true, mtime = BASE_TIME + DAY)
        val y25 = add(pics, "2025", true, mtime = BASE_TIME + 2 * DAY)
        photos(add(y24, "เชียงใหม่ ดอยอินทนนท์", true, mtime = BASE_TIME + 3 * DAY), 12, "IMG", 1)
        photos(add(y24, "ทะเล", true, mtime = BASE_TIME + 4 * DAY), 8, "SEA", 2)
        photos(add(y25, "สงกรานต์", true, mtime = BASE_TIME + 6 * DAY), 6, "FEST", 0)
        add(pics, "ชื่อโฟลเดอร์ที่ยาวมากมายเกินกว่าจะแสดงบนหน้าจอโทรศัพท์ได้ทั้งหมดในบรรทัดเดียวอย่างแน่นอนเพราะมันยาวจริงๆ " +
            "this folder name is deliberately very long so that ellipsis behaviour can be checked", true, mtime = BASE_TIME)
        photos(pics, 3, "TOP", 1)
        add(pics, "dup.jpg", false, jpegs[0], mime = "image/jpeg", mtime = BASE_TIME, w = 320, h = 208, taken = BASE_TIME, thumb = jpegs[0])
        add(pics, "dup.jpg", false, jpegs[1], mime = "image/jpeg", mtime = BASE_TIME + 1, w = 320, h = 208, taken = BASE_TIME + 1,
            thumb = jpegs[1], display = "dup (2).jpg")
        val videos = add(root, "วิดีโอ", true, mtime = BASE_TIME + 7 * DAY)
        add(videos, "motion.mp4", false, mp4, mime = "video/mp4", mtime = BASE_TIME, w = 320, h = 240, dur = 2000, taken = BASE_TIME, thumb = jpegs[1])
        add(videos, "ทริปภูเก็ต.mp4", false, mp4, mime = "video/mp4", mtime = BASE_TIME + DAY, w = 320, h = 240, dur = 2000,
            taken = BASE_TIME - DAY, thumb = null)
        val big = add(root, BIG_FOLDER, true, mtime = BASE_TIME + 8 * DAY)
        for (i in 0 until 5000) {
            val j = jpegs[i % 3]
            add(big, "IMG_%04d.jpg".format(Locale.ROOT, i + 1), false, j, pad = (i * 31 % 11) * 1500, mime = "image/jpeg",
                mtime = BASE_TIME + i * 60_000L, w = 320, h = 208, taken = BASE_TIME - (i * 7919L % 5000) * 60_000L, thumb = j)
        }
        val docs = add(root, "เอกสาร", true, mtime = BASE_TIME + 9 * DAY)
        add(docs, "notes.txt", false, "สวัสดี sSync\n".repeat(40).toByteArray(), mime = "text/plain", mtime = BASE_TIME + 3)
        add(docs, "รายงาน ประจำปี.pdf", false, samplePdf("sSync demo PDF", targetBytes = 200_000), mime = "application/pdf", mtime = BASE_TIME + 4)
        add(docs, "บันทึกเสียง.wav", false, sampleWav(), mime = "audio/wav", mtime = BASE_TIME + 6, dur = 1000)
        add(root, "readme.txt", false, "read only\n".toByteArray(), mime = "text/plain", mtime = BASE_TIME)
    }

    // ---- plumbing ----
    private fun enter(op: String, unlocked: Boolean = true) {
        if (latencyMs > 0) Thread.sleep(latencyMs)
        failure(op)?.let { throw it }
        if (unlocked) {
            when (state) {
                VaultState.NotConfigured -> throw SsyncError.NotConfigured()
                VaultState.Locked -> throw SsyncError.Locked()
                VaultState.Unlocked -> {}
            }
        }
    }

    private fun node(id: String): F = nodes[id] ?: throw SsyncError.NotFound()
    private fun nfc(s: String) = Normalizer.normalize(s, Normalizer.Form.NFC)

    private fun effectivePin(f: F): PinState {
        if (f.id in pinned) return PinState.Pinned
        var p = f.parent
        while (true) {
            if (p in pinned) return PinState.Inherited
            if (p == ROOT_ID) return PinState.None
            p = nodes.getValue(p).parent
        }
    }

    private fun chunkCount(f: F) = ((f.size + CHUNK - 1) / CHUNK).toInt()
    private fun chunkBytes(f: F, idx: Int) = minOf(CHUNK.toLong(), f.size - idx.toLong() * CHUNK)

    private fun localBytes(f: F) = chunks[f.id]?.keys?.sumOf { chunkBytes(f, it) } ?: 0L

    private fun toNode(f: F): Node {
        val local = if (f.dir || f.size == 0L) LocalState.None else {
            val have = chunks[f.id]?.size ?: 0
            when { have == 0 -> LocalState.None; have >= chunkCount(f) -> LocalState.Full; else -> LocalState.Partial }
        }
        return Node(
            f.id, f.parent, f.name, f.display, if (f.dir) NodeKind.Dir else NodeKind.File, f.size.toULong(), f.mtime, f.mime,
            f.width.toUInt(), f.height.toUInt(), f.duration.toULong(), f.taken, f.thumb != null, effectivePin(f), local,
        )
    }

    private fun files(f: F, out: MutableList<F> = ArrayList()): MutableList<F> {
        for (c in f.children) if (c.dir) files(c, out) else out += c
        return out
    }

    private fun isPinnedEffective(f: F) = effectivePin(f) != PinState.None

    private fun admit(bytes: Long) {
        val stats = storage_stats()
        val used = stats.cache_bytes + stats.pinned_bytes + stats.thumb_bytes
        if (maxOf(used, 32uL * GIB.toULong()) - used < reserve + bytes.toULong()) throw SsyncError.NoSpace()
    }
    private fun touch(f: F, idx: Int) {
        if (chunks[f.id]?.containsKey(idx) != true) admit(chunkBytes(f, idx))
        chunks.getOrPut(f.id) { HashMap() }[idx] = ++tick
    }

    // ---- state ----
    override fun state(): VaultState = synchronized(lock) { state }

    override fun probe_server(url: String, token: String): ServerInfo {
        enter("probe_server", false)
        if (url.isBlank() || !url.startsWith("http")) throw SsyncError.InvalidArgument("url")
        if (token != SERVER_TOKEN) throw SsyncError.Unauthorized()
        return ServerInfo(1u, "fake-1.0", !url.contains("empty"))
    }

    override fun configure(url: String, token: String, device_name: String) = synchronized(lock) {
        enter("configure", false)
        if (device_name.isBlank()) throw SsyncError.InvalidArgument("device name")
        if (token != SERVER_TOKEN && token !in deviceTokens) throw SsyncError.Unauthorized()
        dataDir.mkdirs()
        File(dataDir, "fake-configured").writeText(url)
        serverUrl = url
        devices.clear()
        devices[CURRENT_DEVICE_ID] = RegisteredDevice(CURRENT_DEVICE_ID, device_name, "rw", is_current = true, revocable = true)
        if (state == VaultState.NotConfigured) state = VaultState.Locked
    }

    override fun unlock_with_password(password: String) = synchronized(lock) {
        enter("unlock_with_password", false)
        if (state == VaultState.NotConfigured) throw SsyncError.NotConfigured()
        if (password != PASSWORD) throw SsyncError.WrongPassword()
        state = VaultState.Unlocked
    }

    override fun unlock_with_recovery_key(recovery_key: String) = synchronized(lock) {
        enter("unlock_with_recovery_key", false)
        if (state == VaultState.NotConfigured) throw SsyncError.NotConfigured()
        if (recovery_key.trim() != activeRecoveryKey) throw SsyncError.WrongPassword()
        state = VaultState.Unlocked
    }

    override fun export_session_key(): ByteArray = synchronized(lock) { enter("export_session_key"); SESSION_KEY.copyOf() }

    override fun unlock_with_session_key(key: ByteArray) = synchronized(lock) {
        enter("unlock_with_session_key", false)
        if (state == VaultState.NotConfigured) throw SsyncError.NotConfigured()
        if (!key.contentEquals(SESSION_KEY)) throw SsyncError.WrongPassword()
        state = VaultState.Unlocked
    }

    override fun lock() = synchronized(lock) { generation++; focusOwner = null; focusRevision = 0uL; fakeThumbnailIds = emptyMap(); thumbnailDebt = 0; fakeBatchConfirmed = false; fakeActiveFolder = null; if (state == VaultState.Unlocked) state = VaultState.Locked }

    override fun reset() = synchronized(lock) {
        enter("reset", false)
        generation++
        File(dataDir, "fake-configured").delete()
        state = VaultState.NotConfigured
        pinned.clear(); chunks.clear(); thumbsFetched.clear()
        fakeWriterOptions = WriterSettings()
        fakeVersionHistoryLimit = DEFAULT_VERSION_HISTORY_LIMIT
        fakeTrash.clear()
        fakeDeleted.clear()
        fakeVersionHistory.clear()
        activeRecoveryKey = RECOVERY_KEY
        rotatedRecoveryCount = 0
        devices.clear()
        deviceTokens.clear()
        lastSyncAt = null
    }

    override fun sync_now(): SyncResult = synchronized(lock) {
        enter("sync_now")
        syncs++
        lastSyncAt = System.currentTimeMillis()
        SyncResult(100u + syncs.toULong(), 0u, 0u, false)
    }

    override fun wait_for_changes(timeout_s: UInt): Boolean { enter("wait_for_changes"); return false }

    // ---- browsing ----
    override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt): List<Node> = synchronized(lock) {
        enter("list_children")
        val p = node(parent_id)
        if (!p.dir) throw SsyncError.InvalidArgument("not a folder")
        val key: Comparator<F> = when (sort) {
            SortKey.Name -> compareBy { it.display }
            SortKey.Mtime -> compareBy { it.mtime }
            SortKey.Size -> compareBy { it.size }
            SortKey.TakenAt -> compareBy { it.taken }
        }
        val byKey = if (descending) key.reversed() else key
        val cmp = compareBy<F> { !it.dir }.then(byKey).thenBy { it.display }.thenBy { it.id }
        p.children.sortedWith(cmp).drop(offset.toInt()).take(limit.toInt()).map(::toNode)
    }

    override fun child_count(parent_id: String): ULong = synchronized(lock) { enter("child_count"); node(parent_id).children.size.toULong() }

    override fun get_node(id: String): Node = synchronized(lock) { enter("get_node"); toNode(node(id)) }

    override fun ancestors(id: String): List<Node> = synchronized(lock) {
        enter("ancestors")
        val out = ArrayList<Node>()
        var p = node(id).parent
        while (p != ROOT_ID) { out += toNode(node(p)); p = node(p).parent }
        out.reversed()
    }

    override fun folder_stats(id: String): FolderStats = synchronized(lock) {
        enter("folder_stats")
        val f = node(id)
        var dirs = 0UL
        fun walk(x: F) { for (c in x.children) if (c.dir) { dirs++; walk(c) } }
        walk(f)
        val fs = if (f.dir) files(f) else listOf(f)
        FolderStats(fs.size.toULong(), dirs, fs.sumOf { it.size }.toULong(), fs.sumOf { localBytes(it) }.toULong())
    }

    override fun search(query: String, offset: UInt, limit: UInt): List<Node> = synchronized(lock) {
        enter("search")
        val terms = nfc(query).lowercase().split(Regex("\\s+")).filter { it.isNotEmpty() }
        if (terms.isEmpty()) return emptyList()
        nodes.values.asSequence().filter { it.id != ROOT_ID }
            .filter { f -> val n = nfc(f.display).lowercase(); terms.all { n.contains(it) } }
            .sortedWith(compareBy<F> { !it.dir }.thenBy { it.display }.thenBy { it.id })
            .drop(offset.toInt()).take(limit.toInt()).map(::toNode).toList()
    }

    // ---- content ----
    override fun thumbnail(id: String): ByteArray? = synchronized(lock) {
        enter("thumbnail")
        val f = node(id)
        f.thumb?.also { if (id !in thumbsFetched) admit(it.size.toLong()); thumbsFetched += id }
    }

    private fun bytesOf(f: F, offset: Long, len: Int): ByteArray {
        val end = minOf(f.size, offset + len)
        if (offset >= end) return ByteArray(0)
        val out = ByteArray((end - offset).toInt())
        for (i in out.indices) {
            val p = (offset + i).toInt()
            out[i] = if (p < f.base.size) f.base[p] else 0
        }
        return out
    }

    override fun read_file(id: String, offset: ULong, len: UInt): ByteArray = synchronized(lock) {
        enter("read_file")
        val f = node(id)
        if (f.dir) throw SsyncError.InvalidArgument("folder")
        if (len > 16u * 1024u * 1024u) throw SsyncError.InvalidArgument("read exceeds 16 MiB")
        val off = offset.coerceAtMost(f.size.toULong()).toLong()
        val out = bytesOf(f, off, len.toInt())
        if (out.isNotEmpty()) for (c in (off / CHUNK).toInt()..((off + out.size - 1) / CHUNK).toInt()) touch(f, c)
        out
    }

    override fun open_file(id: String): FileReader = synchronized(lock) {
        enter("open_file")
        val f = node(id)
        if (f.dir) throw SsyncError.InvalidArgument("folder")
        val opened = generation
        object : FileReader {
            override val version = FileVersion(id, opened.toULong())
            private var offset = 0uL
            private var closed = false
            private fun check() { if (closed || generation != opened) throw SsyncError.Locked() }
            override fun size() = synchronized(lock) { check(); f.size.toULong() }
            // Fake nodes are immutable for the lifetime of a session.
            override fun read(offset: ULong, len: UInt) = synchronized(lock) { check(); read_file(id, offset, len) }
            override fun read_next(len: UInt) = synchronized(lock) { read(offset, len).also { offset += it.size.toULong() } }
            override fun close() = synchronized(lock) { closed = true }
        }
    }

    override fun export_file(id: String, dest_path: String) {
        val f = synchronized(lock) { enter("export_file"); node(id) }
        if (f.dir) throw SsyncError.InvalidArgument("folder")
        File(dest_path).writeBytes(bytesOf(f, 0, f.size.toInt()))
    }

    // ---- pins and storage ----
    override fun set_pinned(id: String, pinned: Boolean) = synchronized(lock) {
        enter("set_pinned")
        node(id)
        if (pinned) this.pinned += id else this.pinned -= id
        Unit
    }

    private var reserve = 0uL
    override fun set_space_reserve(bytes: ULong) = synchronized(lock) { enter("set_space_reserve"); reserve = bytes }
    override fun pin_count() = synchronized(lock) { enter("pin_count"); pinned.size.toULong() }
    override fun list_pins(offset: UInt, limit: UInt): List<PinInfo> = synchronized(lock) {
        enter("list_pins")
        if (limit > 1000u) throw SsyncError.InvalidArgument("pin limit")
        pinned.map { nodes.getValue(it) }.sortedWith(compareBy<F> { it.display }.thenBy { it.id })
            .drop(offset.coerceAtMost(Int.MAX_VALUE.toUInt()).toInt()).take(limit.toInt()).map { f ->
            val fs = if (f.dir) files(f) else listOf(f)
            PinInfo(toNode(f), fs.size.toULong(), fs.sumOf { it.size }.toULong(),
                fs.count { chunks[it.id]?.size == chunkCount(it) }.toULong(), fs.sumOf { localBytes(it) }.toULong())
        }
    }

    private fun pinnedFiles(): List<F> = nodes.values.filter { !it.dir && it.id != ROOT_ID && isPinnedEffective(it) }.sortedBy { it.id }

    override fun pin_download_step(max_bytes: ULong): PinProgress = synchronized(lock) {
        enter("pin_download_step")
        var got = 0L
        val limit = max_bytes.toLong().coerceAtLeast(0)
        var remainingBytes = 0L
        var remainingFiles = 0L
        for (f in pinnedFiles()) {
            var missing = false
            for (c in 0 until chunkCount(f)) {
                if (chunks[f.id]?.containsKey(c) == true) continue
                if (got < limit) { touch(f, c); got += chunkBytes(f, c) } else { remainingBytes += chunkBytes(f, c); missing = true }
            }
            if (missing) remainingFiles++
        }
        PinProgress(got.toULong(), got.toULong(), remainingBytes.toULong(), remainingFiles.toULong(), 0uL, remainingBytes == 0L)
    }

    override fun storage_stats(): StorageStats = synchronized(lock) {
        enter("storage_stats")
        var pinnedB = 0L
        var cacheB = 0L
        for ((id, m) in chunks) {
            val f = nodes[id] ?: continue
            val b = m.keys.sumOf { chunkBytes(f, it) }
            if (isPinnedEffective(f)) pinnedB += b else cacheB += b
        }
        StorageStats(
            pinnedB.toULong(),
            cacheB.toULong(),
            thumbsFetched.sumOf { nodes[it]?.thumb?.size?.toLong() ?: 0L }.toULong(),
            4096u,
        )
    }

    override fun clear_cache(): ULong = synchronized(lock) {
        enter("clear_cache")
        var freed = 0L
        for (id in chunks.keys.toList()) {
            val f = nodes.getValue(id)
            if (!isPinnedEffective(f)) { freed += localBytes(f); chunks.remove(id) }
        }
        freed.toULong()
    }

    override fun evict_cache(bytes_to_free: ULong): ULong = synchronized(lock) {
        enter("evict_cache")
        val want = bytes_to_free.toLong()
        val all = ArrayList<Triple<F, Int, Long>>()
        for ((id, m) in chunks) {
            val f = nodes.getValue(id)
            if (!isPinnedEffective(f)) for ((c, t) in m) all += Triple(f, c, t)
        }
        all.sortBy { it.third }
        var freed = 0L
        for ((f, c, _) in all) {
            if (freed >= want) break
            freed += chunkBytes(f, c)
            chunks.getValue(f.id).remove(c)
        }
        freed.toULong()
    }

    /** Demo servers advertise no storage extensions unless a test turns them on. */
    var storage_features: StorageFeatures? = null

    override fun storageFeatures(): StorageFeatures? = synchronized(lock) {
        enter("storage_features", unlocked = false)
        storage_features
    }

    override fun publishCheckpoint(): PublishOutcome = synchronized(lock) {
        enter("publish_checkpoint")
        if (storage_features?.checkpoint != true) return@synchronized PublishOutcome.Unsupported
        if (nodes.isEmpty()) return@synchronized PublishOutcome.Empty
        PublishOutcome.Published(syncs.toLong(), "\"fake-${syncs}\"")
    }

    override fun gcLivePreview(): GcLivePreview = synchronized(lock) {
        enter("gc_live_preview")
        GcLivePreview(files(root).size.toLong(), 0)
    }

    override fun gcDeclare(): GcInspection = synchronized(lock) {
        enter("gc_declare")
        if (storage_features?.gc == null) return@synchronized GcInspection.Unsupported
        val live = files(root).size.toLong()
        GcInspection.Done(
            GcReport(
                "gc", "sealed", syncs.toLong(), live, 1, "0".repeat(64),
                GcStatus(
                    "gc", "sealed", syncs.toLong(), 1, live,
                    null, null, sweepable = false, reason = "legacy_v1",
                    null, null, null,
                ),
                emptyList(), 0, 0, false,
            ),
        )
    }

    // ---- managed store surface (§11) ----
    /** A synthetic managed server. Off by default, so a plain v1 fake answers like a 404 route. */
    @Volatile var managedSupported: Boolean = false
    /** The manifest an explicit seal returns; null seals an empty eligible set. */
    @Volatile var sealed: ManagedSweepManifest? = null
    /** Overrides the reclaim answer for the typed refusals; null executes and returns a receipt. */
    @Volatile var sweepScripted: ManagedSweepOutcome? = null
    @Volatile var sweepLatencyMs: Long = 0
    var previewCalls = 0
    var sweepCalls = 0
    var sweepCancelCalls = 0
    /** The manifest the fake has already reclaimed, standing in for the server's committed receipt. */
    var executed: String? = null
    private val sweepJournal = LinkedHashMap<String, ManagedSweepPending>()

    /** Seed a journaled identity, as an interrupted reclaim or a restart would leave one. */
    fun journalSweep(manifest: ManagedSweepManifest) {
        sweepJournal[manifest.manifest] = ManagedSweepPending(manifest.manifest, "e".repeat(64), 1_760_000_000)
    }

    override fun managedPreview(): ManagedPreview = synchronized(lock) {
        enter("managed_preview")
        previewCalls++
        if (!managedSupported) return@synchronized ManagedPreview.Unsupported
        ManagedPreview.Done(sealed ?: ManagedSweepManifest("f".repeat(64), 1_760_000_000, emptyList()))
    }

    override fun sweepConfirm(manifest: String): ManagedSweepOutcome {
        if (sweepLatencyMs > 0) Thread.sleep(sweepLatencyMs)
        return synchronized(lock) {
            enter("sweep_confirm")
            sweepCalls++
            if (!managedSupported) return@synchronized ManagedSweepOutcome.Unsupported
            if (manifest.length != 64) throw SsyncError.InvalidArgument("manifest")
            val scripted = sweepScripted
            if (scripted != null) {
                // A refusal that changes nothing keeps the sealed manifest; a retired one is gone.
                if (scripted != ManagedSweepOutcome.GracePending) sweepJournal.remove(manifest)
                return@synchronized scripted
            }
            if (executed == manifest) return@synchronized ManagedSweepOutcome.Executed
            val seal = sealed
            if (seal == null || seal.manifest != manifest) return@synchronized ManagedSweepOutcome.Absent
            val request = sweepJournal.remove(manifest)?.request_id ?: "e".repeat(64)
            executed = manifest
            ManagedSweepOutcome.Done(
                ManagedSweepReceipt(
                    manifest, request, 1_760_000_100,
                    seal.entries.map { ManagedReceiptEntry(it.id, "d".repeat(64), it.length, it.generation + 1) },
                ),
            )
        }
    }

    override fun sweepCancel(manifest: String): ManagedSweepPending = synchronized(lock) {
        enter("sweep_cancel")
        sweepCancelCalls++
        if (!managedSupported) throw SsyncError.NotFound()
        // Local-only: nothing is sent, and an absent row is a typed absence.
        sweepJournal.remove(manifest) ?: throw SsyncError.NotFound()
    }

    override fun listSweepPending(): List<ManagedSweepPending> = synchronized(lock) {
        enter("list_sweep_pending", unlocked = false)
        sweepJournal.values.toList()
    }

    /** Per-session bootstrap consent; the fake keeps it in memory like the real gate. */
    @Volatile var checkpoint_trusted: Boolean = false

    override fun setCheckpointTrust(allow: Boolean) = synchronized(lock) {
        enter("set_checkpoint_trust")
        checkpoint_trusted = allow
    }

    override fun checkpointTrust(): Boolean = synchronized(lock) {
        enter("checkpoint_trust", unlocked = false)
        checkpoint_trusted
    }

    // ---- data layer: create / mutate / transfer ----
    /** Minimal but *valid* one-page PDF assembled in memory, so PdfRenderer can open it. */
    private fun samplePdf(title: String, targetBytes: Int = 0): ByteArray {
        val stream = "BT /F1 24 Tf 72 720 Td ($title) Tj ET\n".toByteArray(Charsets.US_ASCII)
        val objs = listOf(
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>",
            "<< /Length ${stream.size} >>\nstream\n" + stream.decodeToString() + "endstream",
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        )
        fun build(commentLen: Int): String {
            val sb = StringBuilder("%PDF-1.4\n")
            var rem = commentLen
            while (rem >= 80) {
                sb.append('%'); repeat(78) { sb.append('0') }; sb.append('\n')
                rem -= 80
            }
            if (rem >= 2) {
                sb.append('%'); repeat(rem - 2) { sb.append('0') }; sb.append('\n')
            } else if (rem == 1) {
                sb.append('\n')
            }
            val offsets = ArrayList<Int>(objs.size)
            for ((i, body) in objs.withIndex()) {
                offsets += sb.length
                sb.append("${i + 1} 0 obj\n$body\nendobj\n")
            }
            val xref = sb.length
            sb.append("xref\n0 ${objs.size + 1}\n0000000000 65535 f \n")
            for (o in offsets) sb.append("%010d 00000 n \n".format(Locale.ROOT, o))
            sb.append("trailer\n<< /Size ${objs.size + 1} /Root 1 0 R >>\nstartxref\n$xref\n%%EOF\n")
            return sb.toString()
        }
        var pdf = build(0)
        if (targetBytes > pdf.length + 2) {
            var commentLen = targetBytes - pdf.length
            repeat(2) {
                pdf = build(commentLen)
                if (pdf.length != targetBytes && targetBytes > pdf.length - commentLen + 2) {
                    commentLen += targetBytes - pdf.length
                }
            }
        }
        return pdf.toByteArray(Charsets.US_ASCII)
    }

    /** One second of a 440 Hz sine as a mono 8 kHz 16-bit WAV, built entirely in memory. */
    private fun sampleWav(): ByteArray {
        val rate = 8000
        val samples = rate
        val data = ByteArray(samples * 2)
        for (i in 0 until samples) {
            val v = (Short.MAX_VALUE / 4 * kotlin.math.sin(2.0 * Math.PI * 440.0 * i / rate)).toInt().toShort()
            data[i * 2] = (v.toInt() and 0xff).toByte()
            data[i * 2 + 1] = ((v.toInt() shr 8) and 0xff).toByte()
        }
        val h = ByteArray(44)
        fun put(off: Int, v: Int) {
            h[off] = (v and 0xff).toByte(); h[off + 1] = ((v shr 8) and 0xff).toByte()
            h[off + 2] = ((v shr 16) and 0xff).toByte(); h[off + 3] = ((v shr 24) and 0xff).toByte()
        }
        h[0] = 'R'.code.toByte(); h[1] = 'I'.code.toByte(); h[2] = 'F'.code.toByte(); h[3] = 'F'.code.toByte()
        put(4, 36 + data.size)
        h[8] = 'W'.code.toByte(); h[9] = 'A'.code.toByte(); h[10] = 'V'.code.toByte(); h[11] = 'E'.code.toByte()
        h[12] = 'f'.code.toByte(); h[13] = 'm'.code.toByte(); h[14] = 't'.code.toByte(); h[15] = ' '.code.toByte()
        put(16, 16); h[20] = 1; h[22] = 1; put(24, rate); put(28, rate * 2); h[32] = 2; h[34] = 16
        h[36] = 'd'.code.toByte(); h[37] = 'a'.code.toByte(); h[38] = 't'.code.toByte(); h[39] = 'a'.code.toByte()
        put(40, data.size)
        return h + data
    }

    override fun createVault(url: String, token: String, device_name: String, password: String): String = synchronized(lock) {
        enter("create_vault", unlocked = false)
        if (state != VaultState.NotConfigured) throw SsyncError.AlreadyInitialized()
        if (password.isEmpty()) throw SsyncError.InvalidArgument("password required")
        state = VaultState.Unlocked
        generation++
        activeRecoveryKey = RECOVERY_KEY
        rotatedRecoveryCount = 0
        activeRecoveryKey
    }

    @Volatile var server_quota_bytes: ULong? = null
    @Volatile var server_used_bytes: ULong? = null

    override fun serverStats(): ServerStats = synchronized(lock) {
        enter("server_stats", unlocked = false)
        if (state == VaultState.NotConfigured) throw SsyncError.NotConfigured()
        val all = files(root)
        val blobs = all.sumOf { chunkCount(it).toLong() }
        val blobBytes = all.sumOf { it.size }
        ServerStats(
            1u, "demo-1.0.0", state != VaultState.NotConfigured,
            blobs.toULong(), blobBytes.toULong(), syncs.toULong(), (blobBytes / 4).toULong(),
            disk_free_bytes = freeBytes().toULong(), disk_total_bytes = 64uL * GIB.toULong(),
            disk_warning = false, last_scrub_ms = BASE_TIME, scrub_corrupt_count = 0uL,
            quota_bytes = server_quota_bytes, used_bytes = server_used_bytes,
        )
    }

    // ---- devices & pairing: `ssync://pair?u=<server url>&c=<one-time code>` ----
    /** A second device for tests and the demo; `last_sync_at_ms` of the current device tracks [lastSyncAt]. */
    fun addDevice(name: String, role: String = "ro", revocable: Boolean = true, lastSyncAtMs: Long? = null): RegisteredDevice {
        val d = RegisteredDevice("device-${nextDevice++}", name, role, last_sync_at_ms = lastSyncAtMs?.toULong(), revocable = revocable)
        synchronized(lock) { devices[d.device_id] = d }
        return d
    }

    override fun lastSyncAtMs(): Long? = synchronized(lock) { enter("last_sync_at_ms"); lastSyncAt }

    override fun createDevicePairing(nameHint: String?, role: String, ttlSeconds: UInt): QrCodeData = synchronized(lock) {
        enter("create_device_pairing")
        if (role != "rw" && role != "ro") throw SsyncError.InvalidArgument("pairing role must be rw or ro")
        if (ttlSeconds !in 60u..900u) throw SsyncError.InvalidArgument("pairing ttl must be within 60..=900 seconds")
        val code = "FAKE-PAIR-${nextPairing++}"
        QrCodeData(
            "ssync://pair?u=${java.net.URLEncoder.encode(serverUrl, "UTF-8")}&c=$code",
            "pairing-$code", code, System.currentTimeMillis() + ttlSeconds.toLong() * 1000L, role, FAKE_QR_WIDTH.toUInt(),
            // ponytail: finder patterns plus code-derived noise, not a scannable code. The real encoder is native.
            List(FAKE_QR_WIDTH * FAKE_QR_WIDTH) { i ->
                val x = i % FAKE_QR_WIDTH
                val y = i / FAKE_QR_WIDTH
                fun finder(fx: Int, fy: Int) = x in fx..fx + 6 && y in fy..fy + 6 &&
                    (x == fx || x == fx + 6 || y == fy || y == fy + 6 || x in fx + 2..fx + 4 && y in fy + 2..fy + 4)
                finder(0, 0) || finder(FAKE_QR_WIDTH - 7, 0) || finder(0, FAKE_QR_WIDTH - 7) ||
                    (((code.hashCode() * (i + 1)) * 2654435761L) and 4L) == 4L
            },
        )
    }

    override fun joinWithPairingUri(pairingUri: String, deviceName: String): ClaimedDeviceCredentials = synchronized(lock) {
        enter("join_with_pairing_uri", unlocked = false)
        val (url, code) = parsePairingUri(pairingUri) ?: throw SsyncError.InvalidArgument("invalid pairing uri")
        if (deviceName.isBlank() || deviceName.length > 64) throw SsyncError.InvalidArgument("device name must be 1..=64 characters")
        val deviceId = "device-${nextDevice++}"
        val token = "device-token-$deviceId"
        deviceTokens += token
        configure(url, token, deviceName)
        ClaimedDeviceCredentials(url, deviceId, deviceName, "rw", token, System.currentTimeMillis())
    }

    override fun listDevices(): List<RegisteredDevice> = synchronized(lock) {
        enter("list_devices")
        devices.values.map { if (it.is_current) it.copy(last_sync_at_ms = lastSyncAt?.toULong()) else it }
    }

    override fun revokeDevice(deviceId: String) = synchronized(lock) {
        enter("revoke_device")
        if (devices.remove(deviceId) == null) throw SsyncError.NotFound()
        Unit
    }

    private fun freeBytes(): Long {
        var used = 0L
        for ((id, m) in chunks) {
            val f = nodes[id] ?: continue
            for (c in m.keys) used += chunkBytes(f, c)
        }
        return maxOf(0L, 32L * GIB - used)
    }

    override fun changePassword(auth: PasswordChangeAuth, new_password: String) = synchronized(lock) {
        enter("change_password")
        when (auth) {
            is PasswordChangeAuth.CurrentPassword -> if (auth.old != PASSWORD) throw SsyncError.WrongPassword()
            is PasswordChangeAuth.RecoveryKey -> if (auth.key.trim() != activeRecoveryKey) throw SsyncError.WrongPassword()
        }
        if (new_password.isEmpty()) throw SsyncError.InvalidArgument("password required")
        Unit
    }

    override fun rotateRecoveryKey(auth: PasswordChangeAuth): String = synchronized(lock) {
        enter("rotate_recovery_key")
        when (auth) {
            is PasswordChangeAuth.CurrentPassword -> if (auth.old != PASSWORD) throw SsyncError.WrongPassword()
            is PasswordChangeAuth.RecoveryKey -> if (auth.key.trim() != activeRecoveryKey) throw SsyncError.WrongPassword()
        }
        rotatedRecoveryCount++
        activeRecoveryKey = "RECOVERY-KEY-%04d".format(rotatedRecoveryCount)
        activeRecoveryKey
    }

    override fun createFolder(parent_id: String, name: String): Node = synchronized(lock) {
        enter("create_folder")
        val parent = node(parent_id)
        if (!parent.dir) throw SsyncError.InvalidArgument("not a folder")
        if (parent.children.any { nfc(it.name) == nfc(name) }) throw SsyncError.Conflict("already exists")
        val created = add(parent, name, true)
        fakeDeleted.remove(created.id)
        recordFakeVersion(created, op = 1u)
        toNode(created)
    }

    override fun renameNode(id: String, new_name: String): Node = synchronized(lock) {
        enter("rename_node")
        val f = node(id)
        if (f.id == ROOT_ID) throw SsyncError.InvalidArgument("cannot rename root")
        if (f.name == new_name) return@synchronized toNode(f)
        val parent = node(f.parent)
        if (parent.children.any { it.id != f.id && nfc(it.name) == nfc(new_name) }) throw SsyncError.Conflict("already exists")
        ensureFakeBaseline(f)
        f.name = new_name
        f.display = new_name
        recordFakeVersion(f, op = 2u)
        toNode(f)
    }

    private fun removeRecursive(f: F, parentPath: String = folderPathOf(f.parent)): Long {
        ensureFakeBaseline(f, parentPath)
        val childPath = if (parentPath == "/") "/${f.display}" else "$parentPath/${f.display}"
        var n = 0L
        for (c in ArrayList(f.children)) n += removeRecursive(c, childPath)
        f.children.clear()
        nodes.remove(f.id)
        chunks.remove(f.id)
        pinned.remove(f.id)
        thumbsFetched.remove(f.id)
        recordDeletedSnapshot(f, f.parent, parentPath)
        return n + 1
    }

    override fun deleteNodes(ids: List<String>): ULong = synchronized(lock) {
        enter("delete_nodes")
        var deleted = 0L
        for (id in ids) {
            val f = node(id)
            if (f.id == ROOT_ID) throw SsyncError.InvalidArgument("cannot delete root")
            val parentPath = folderPathOf(f.parent)
            node(f.parent).children.remove(f)
            deleted += removeRecursive(f, parentPath)
        }
        generation++
        deleted.toULong()
    }

    override fun moveNodes(ids: List<String>, dest_parent_id: String): List<Node> = synchronized(lock) {
        enter("move_nodes")
        val dest = node(dest_parent_id)
        if (!dest.dir) throw SsyncError.InvalidArgument("destination is not a folder")
        val moved = ArrayList<F>()
        for (id in ids) {
            val f = node(id)
            if (f.id == ROOT_ID) throw SsyncError.InvalidArgument("cannot move root")
            if (f.id == dest.id || isDescendant(f.id, dest.id)) throw SsyncError.InvalidArgument("cannot move a folder into its own descendant")
            if (dest.children.any { it.id != f.id && nfc(it.name) == nfc(f.name) }) throw SsyncError.Conflict("already exists")
            ensureFakeBaseline(f)
            node(f.parent).children.remove(f)
            dest.children += f
            f.parent = dest.id
            recordFakeVersion(f, op = 2u)
            moved += f
        }
        generation++
        moved.map(::toNode)
    }

    override fun lookupExactChildren(parent_id: String, name: String): List<Node> = synchronized(lock) {
        enter("lookup_exact_children")
        val parent = node(parent_id)
        if (!parent.dir) throw SsyncError.InvalidArgument("not a folder")
        val target = nfc(name)
        parent.children.filter { nfc(it.name) == target }.map(::toNode)
    }

    override fun resolveDirPath(remote_dir: String): String? = synchronized(lock) {
        enter("resolve_dir_path")
        if (!remote_dir.startsWith('/')) throw SsyncError.InvalidArgument("expected an absolute directory path")
        var cur = root
        val stripped = remote_dir.trim('/')
        if (stripped.isNotEmpty()) {
            for (seg in stripped.split('/')) {
                val target = nfc(seg)
                val next = cur.children.firstOrNull { nfc(it.name) == target } ?: return@synchronized null
                if (!next.dir) throw SsyncError.InvalidArgument("path segment is a file")
                cur = next
            }
        }
        cur.id
    }

    override fun checkUploadConflicts(parent_id: String, candidates: List<UploadCandidate>): List<UploadConflict> = synchronized(lock) {
        enter("check_upload_conflicts")
        val parent = node(parent_id)
        if (!parent.dir) throw SsyncError.InvalidArgument("not a folder")
        candidates.mapNotNull { c ->
            val segs = c.relative_path.split('/')
            var cur: F? = parent
            var hit: UploadConflict? = null
            for ((idx, seg) in segs.withIndex()) {
                val p = cur ?: break
                val existing = p.children.find { nfc(it.name) == nfc(seg) } ?: break
                val leaf = idx + 1 == segs.size
                if (!leaf && existing.dir) {
                    cur = existing
                    continue
                }
                val sameKind = leaf && (existing.dir == c.is_dir)
                hit = UploadConflict(
                    c.local_id, segs.joinToString("/"), c.size, c.mtime_ms,
                    if (sameKind) "same_name" else "kind_mismatch",
                    sameKind && !existing.dir && existing.size == c.size.toLong() && existing.mtime == c.mtime_ms,
                    toNode(existing),
                )
                break
            }
            hit
        }
    }

    override fun uploadStream(
        parent_id: String, relative_path: String, size: ULong, mtime_ms: Long,
        policy: ConflictPolicy, source: UploadByteSource, thumb_jpeg: ByteArray?,
        cancel: UploadCancel?, progress: TransferListener?,
        mime: String, width: UInt, height: UInt, duration_ms: ULong, taken_at_ms: Long,
    ): UploadOutcome = synchronized(lock) {
        enter("upload_stream")
        val parent = node(parent_id)
        if (!parent.dir) throw SsyncError.InvalidArgument("not a folder")
        val name = relative_path.substringAfterLast('/')
        val buf = ByteArray(size.toInt())
        var done = 0
        progress?.on_progress(0uL, size)
        while (done < buf.size) {
            if (cancel?.is_cancelled() == true) throw SsyncError.Cancelled()
            val part = source.read(done.toULong(), minOf(CHUNK.toUInt(), (buf.size - done).toUInt()))
            if (part.isEmpty()) break
            part.copyInto(buf, done)
            done += part.size
            progress?.on_progress(done.toULong(), size)
        }
        val existing = parent.children.find { nfc(it.name) == nfc(name) }
        if (existing != null) {
            if (existing.dir && policy != ConflictPolicy.Skip) throw SsyncError.Conflict("file and directory names collide")
            when (policy) {
                ConflictPolicy.Skip -> return@synchronized UploadOutcome("skipped", toNode(existing))
                ConflictPolicy.Overwrite -> {
                    ensureFakeBaseline(existing)
                    existing.base = buf.copyOf(done)
                    existing.pad = 0
                    existing.mime = mime.ifEmpty { existing.mime.ifEmpty { "application/octet-stream" } }
                    existing.mtime = mtime_ms
                    existing.width = width.toInt()
                    existing.height = height.toInt()
                    existing.duration = duration_ms.toLong()
                    existing.taken = taken_at_ms
                    existing.thumb = thumb_jpeg
                    if (thumb_jpeg == null) thumbsFetched.remove(existing.id)
                    chunks[existing.id] = HashMap()
                    for (i in 0 until chunkCount(existing)) chunks.getValue(existing.id)[i] = ++tick
                    recordFakeVersion(existing, op = 1u)
                    generation++
                    return@synchronized UploadOutcome("overwritten", toNode(existing))
                }
                ConflictPolicy.KeepBoth -> {}
            }
        }
        val shown = if (existing == null || policy != ConflictPolicy.KeepBoth) name else {
            val dot = name.lastIndexOf('.')
            if (dot < 0) "$name (2)" else "${name.substring(0, dot)} (2)${name.substring(dot)}"
        }
        val f = add(
            parent, shown, false, buf.copyOf(done), mime = mime.ifEmpty { "application/octet-stream" },
            mtime = mtime_ms, w = width.toInt(), h = height.toInt(), dur = duration_ms.toLong(),
            taken = taken_at_ms, thumb = thumb_jpeg, display = shown,
        )
        chunks[f.id] = HashMap()
        for (i in 0 until chunkCount(f)) chunks.getValue(f.id)[i] = ++tick
        fakeDeleted.remove(f.id)
        recordFakeVersion(f, op = 1u)
        generation++
        val status = when {
            existing == null -> "uploaded"
            policy == ConflictPolicy.KeepBoth -> "kept_both"
            else -> "overwritten"
        }
        UploadOutcome(status, toNode(f))
    }

    private var limits = TransferLimits()

    override fun setTransferLimits(max_upload_bps: ULong, max_download_bps: ULong) = synchronized(lock) {
        enter("set_transfer_limits")
        limits = TransferLimits(max_upload_bps, max_download_bps)
        Unit
    }

    override fun isDescendant(ancestor_id: String, candidate_id: String): Boolean = synchronized(lock) {
        enter("is_descendant", unlocked = false)
        node(ancestor_id); node(candidate_id)
        var p: String? = candidate_id
        while (p != null && p != ROOT_ID) {
            if (p == ancestor_id) return@synchronized true
            p = nodes[p]?.parent
        }
        false
    }

    override fun readFileRange(id: String, offset: ULong, len: UInt): ByteArray = synchronized(lock) {
        enter("read_file_range")
        read_file(id, offset, len)
    }

    private var fakeActiveFolder: String? = null
    private var fakePolicy = TransferPolicyConfig()
    private var fakeNetwork = NetworkClassification.Unknown
    private var nextTransferId = 1UL
    private val fakeTransfers = mutableListOf<TransferJobInfo>()

    override fun setActiveFolder(folder: String?) = synchronized(lock) {
        enter("set_active_folder")
        dirOrNull(folder)
        focusOwner = null; focusRevision = 0uL; fakeThumbnailIds = emptyMap()
        fakeActiveFolder = folder
    }

    /** Vault-scoped like the core's SQLCipher row: survives lock, cleared by reset. */
    private var fakeWriterOptions = WriterSettings()

    override fun writerOptions(): WriterSettings = synchronized(lock) {
        enter("writer_options")
        fakeWriterOptions
    }

    override fun setWriterOptions(options: WriterSettings) = synchronized(lock) {
        enter("set_writer_options")
        fakeWriterOptions = options
    }

    override fun activeFolder(): String? = synchronized(lock) {
        enter("active_folder")
        fakeActiveFolder
    }

    override fun setTransferPolicy(policy: TransferPolicyConfig) = synchronized(lock) {
        enter("set_transfer_policy")
        fakePolicy = policy
    }

    override fun setNetworkClass(network: NetworkClassification) = synchronized(lock) {
        enter("set_network_class")
        fakeNetwork = network
    }

    override fun transferPolicyBlock(): PolicyBlockReason? = synchronized(lock) {
        enter("transfer_policy_block")
        when {
            fakePolicy.paused -> PolicyBlockReason.Paused
            fakePolicy.wifiLanOnly && fakeNetwork != NetworkClassification.Wifi && fakeNetwork != NetworkClassification.Lan ->
                PolicyBlockReason.Network
            else -> null
        }
    }

    override fun transferEnqueue(
        parent_id: String,
        relative_path: String,
        size: ULong,
        mtime_ms: Long,
        policy: ConflictPolicy,
        thumb_jpeg: ByteArray?,
        mime: String,
        width: UInt,
        height: UInt,
        duration_ms: ULong,
        taken_at_ms: Long,
    ): ULong = synchronized(lock) {
        enter("transfer_enqueue")
        val existing = fakeTransfers.firstOrNull {
            it.parentId == parent_id && it.name == relative_path &&
                (it.state == TransferJobState.Queued || it.state == TransferJobState.Running)
        }
        if (existing != null) return@synchronized existing.id
        val id = nextTransferId++
        fakeTransfers.add(
            0,
            TransferJobInfo(
                id = id,
                kind = TransferJobKind.Upload,
                state = TransferJobState.Queued,
                parentId = parent_id,
                name = relative_path,
                size = size,
                bytesDone = 0UL,
                // Like the core, the job's node id is allocated at enqueue and is the file's id once published.
                nodeId = String.format(Locale.ROOT, "%032x", java.security.SecureRandom().nextLong()) + String.format(Locale.ROOT, "%016x", java.security.SecureRandom().nextLong()),
                error = null,
            ),
        )
        id
    }

    override fun transferList(offset: UInt, limit: UInt): List<TransferJobInfo> = synchronized(lock) {
        enter("transfer_list")
        val start = offset.toInt().coerceAtLeast(0)
        val end = (start + limit.toInt()).coerceAtMost(fakeTransfers.size)
        if (start >= fakeTransfers.size) emptyList() else fakeTransfers.subList(start, end).toList()
    }

    override fun transferCancel(job_id: ULong) = synchronized(lock) {
        enter("transfer_cancel")
        val idx = fakeTransfers.indexOfFirst { it.id == job_id }
        if (idx >= 0) {
            val j = fakeTransfers[idx]
            if (j.state == TransferJobState.Queued || j.state == TransferJobState.Running) {
                fakeTransfers[idx] = j.copy(state = TransferJobState.Cancelled)
            }
        }
    }

    override fun transferResume(job_id: ULong) = synchronized(lock) {
        enter("transfer_resume")
        val idx = fakeTransfers.indexOfFirst { it.id == job_id }
        if (idx >= 0) {
            val j = fakeTransfers[idx]
            if (j.state == TransferJobState.Failed || j.state == TransferJobState.Cancelled) {
                fakeTransfers[idx] = j.copy(state = TransferJobState.Queued, error = null)
            }
        }
    }

    override fun transferRemove(job_id: ULong) = synchronized(lock) {
        enter("transfer_remove")
        fakeTransfers.removeAll { it.id == job_id }
        Unit
    }

    override fun transferRunQueue(
        max_jobs: UInt,
        open_source: (ULong) -> UploadByteSource,
        progress: TransferListener?,
        cancel: UploadCancel?,
    ): UInt {
        var doneCount = 0u
        val limit = max_jobs.toInt().coerceAtLeast(1)
        val queuedIds = synchronized(lock) {
            enter("transfer_run_queue")
            fakeTransfers.filter { it.state == TransferJobState.Queued }.take(limit).map { it.id }
        }
        for (jobId in queuedIds) {
            if (cancel?.is_cancelled() == true) throw SsyncError.Cancelled()
            // The core admits each job to its driver group as `Running` before opening it; a job
            // cancelled before its turn is never admitted and never runs.
            val admitted = synchronized(lock) {
                val idx = fakeTransfers.indexOfFirst { it.id == jobId }
                if (idx >= 0 && fakeTransfers[idx].state == TransferJobState.Queued) {
                    fakeTransfers[idx] = fakeTransfers[idx].copy(state = TransferJobState.Running)
                    true
                } else {
                    false
                }
            }
            if (!admitted) continue
            val job = synchronized(lock) { fakeTransfers.firstOrNull { it.id == jobId } } ?: continue
            // An error from open_source fails only that job (as the core's driver does); the journal
            // (here: nothing) is kept, so transferResume can run it again.
            val source = try { open_source(jobId) } catch (e: SsyncError.Cancelled) {
                requeueRunning(jobId)
                throw e
            } catch (e: Exception) {
                synchronized(lock) {
                    val idx = fakeTransfers.indexOfFirst { it.id == jobId }
                    if (idx >= 0) fakeTransfers[idx] = fakeTransfers[idx].copy(state = TransferJobState.Failed, error = e.message)
                }
                continue
            }
            val outcome = try {
                uploadStream(
                    parent_id = job.parentId,
                    relative_path = job.name,
                    size = job.size,
                    mtime_ms = 0L,
                    source = source,
                    cancel = cancel,
                    progress = progress,
                )
            } catch (e: Throwable) {
                // A call-level failure leaves unfinished jobs queued with their journals; a row
                // transferCancel already settled keeps its Cancelled state.
                requeueRunning(jobId)
                throw e
            }
            synchronized(lock) {
                val idx = fakeTransfers.indexOfFirst { it.id == jobId }
                if (idx >= 0) {
                    fakeTransfers[idx] = fakeTransfers[idx].copy(
                        state = TransferJobState.Done,
                        bytesDone = job.size,
                        nodeId = outcome.node.id,
                    )
                }
            }
            doneCount++
        }
        return doneCount
    }

    private fun requeueRunning(jobId: ULong): Unit = synchronized(lock) {
        val idx = fakeTransfers.indexOfFirst { it.id == jobId }
        if (idx >= 0 && fakeTransfers[idx].state == TransferJobState.Running) {
            fakeTransfers[idx] = fakeTransfers[idx].copy(state = TransferJobState.Queued)
        }
    }

    // ---- C5 focus lease and durable export queue (CLIENT_API §7.1/§7.2) ----
    private var focusOwner: String? = null
    private var focusRevision = 0uL
    private var fakeThumbnailIds: Map<String, Boolean> = emptyMap()
    private var thumbnailDebt = 0
    /** Mirrors the core: four files until a first window confirms the batch route. */
    private var fakeBatchConfirmed = false
    private var nextExportId = 1uL
    private val fakeExports = mutableListOf<ExportJobInfo>()

    private fun dirOrNull(folder: String?): String? = folder?.also { if (!node(it).dir) throw SsyncError.InvalidArgument("not a folder") }

    override fun beginFocus(): String = synchronized(lock) {
        enter("begin_focus")
        val owner = String.format(Locale.ROOT, "%016x%016x", java.security.SecureRandom().nextLong(), java.security.SecureRandom().nextLong())
        focusOwner = owner; focusRevision = 0uL; fakeActiveFolder = null; fakeThumbnailIds = emptyMap()
        owner
    }

    override fun replaceFocus(owner: String, revision: ULong, folder: String?, thumbnails: List<String>): Boolean = synchronized(lock) {
        enter("replace_focus")
        if (focusOwner != owner || revision <= focusRevision) return@synchronized false
        if (thumbnails.size > 256) throw SsyncError.InvalidArgument("thumbnail window exceeds 256")
        dirOrNull(folder)
        thumbnails.forEach { if (node(it).dir) throw SsyncError.InvalidArgument("not a file") }
        val visible = thumbnails.distinct().associateWith { true }
        val demoted = fakeThumbnailIds.keys.filterNot { it in visible }.takeLast(256 - visible.size)
        fakeThumbnailIds = demoted.associateWith { false } + visible
        focusRevision = revision; fakeActiveFolder = folder
        true
    }

    override fun releaseFocus(owner: String): Boolean = synchronized(lock) {
        enter("release_focus")
        if (focusOwner != owner) return@synchronized false
        focusOwner = null; fakeActiveFolder = null; fakeThumbnailIds = emptyMap()
        true
    }

    override fun thumbnailStep(owner: String): List<FocusedThumbnail> = synchronized(lock) {
        enter("thumbnail_step")
        thumbnailWindow(owner) { 4 }
    }

    override fun thumbnailStepBudgeted(owner: String, maxBytes: ULong): List<FocusedThumbnail> = synchronized(lock) {
        enter("thumbnail_step")
        thumbnailWindow(owner) { ids ->
            if (!fakeBatchConfirmed) return@thumbnailWindow 4
            val unit = ids.maxOfOrNull { nodes.getValue(it).thumb?.size ?: 0 }?.toULong()?.plus(37uL) ?: 1uL
            val budget = minOf(maxBytes, 32uL * 1024uL * 1024uL)
            (budget / unit).coerceIn(1uL, 256uL).toInt()
        }
    }

    private fun thumbnailWindow(owner: String, width: (List<String>) -> Int): List<FocusedThumbnail> {
        if (focusOwner != owner) throw SsyncError.Cancelled()
        val revision = focusRevision
        fakeThumbnailIds = fakeThumbnailIds.filterKeys { it in nodes }
        val folder = fakeActiveFolder
        val (foreground, background) = fakeThumbnailIds.keys.partition { id ->
            fakeThumbnailIds[id] == true && folder != null && (folder == ROOT_ID || isDescendant(folder, id))
        }
        val useForeground = foreground.isNotEmpty() && (thumbnailDebt < 3 || background.isEmpty())
        val tier = if (useForeground) foreground else background
        val ids = tier.take(width(tier))
        if (ids.isNotEmpty()) fakeBatchConfirmed = true
        if (ids.isNotEmpty()) thumbnailDebt = if (useForeground) (thumbnailDebt + 1).coerceAtMost(3) else 0
        fakeThumbnailIds = fakeThumbnailIds - ids.toSet()
        return ids.map { id -> FocusedThumbnail(id, revision, nodes.getValue(id).thumb?.copyOf(), false) }
    }

    private fun countTree(f: F): Pair<Long, Long> =
        if (!f.dir) 1L to f.size else f.children.fold(0L to 0L) { (n, b), c -> countTree(c).let { (n + it.first) to (b + it.second) } }

    private fun enqueueExport(kind: ExportJobKind, id: String, dest: String, name: String?): ULong = synchronized(lock) {
        enter("export_enqueue")
        val f = node(id)
        if ((kind == ExportJobKind.Tree) != f.dir) throw SsyncError.InvalidArgument(if (f.dir) "folder" else "not a folder")
        val dir = File(dest)
        if (!dir.isDirectory) throw SsyncError.Io("destination is not a directory")
        val out = name ?: f.display
        if (out.isEmpty() || out == "." || out == ".." || out.length > 255 || out.contains('/') || out.contains('\u0000')) throw SsyncError.InvalidArgument("name")
        val (files, bytes) = countTree(f)
        val jobId = nextExportId++
        fakeExports.add(0, ExportJobInfo(jobId, kind, TransferJobState.Queued, id, dest, out, false,
            files.toULong(), 0uL, 0uL, bytes.toULong(), 0uL, null))
        jobId
    }

    override fun exportEnqueueFile(node_id: String, dest_dir: String, name: String?): ULong = enqueueExport(ExportJobKind.File, node_id, dest_dir, name)
    override fun exportEnqueueTree(dir_id: String, dest_dir: String, name: String?): ULong = enqueueExport(ExportJobKind.Tree, dir_id, dest_dir, name)

    override fun exportList(offset: UInt, limit: UInt): List<ExportJobInfo> = synchronized(lock) {
        enter("export_list")
        fakeExports.drop(offset.toInt()).take(limit.toInt().coerceAtMost(1000))
    }

    private fun editExport(op: String, id: ULong, change: (ExportJobInfo) -> ExportJobInfo?) = synchronized(lock) {
        enter(op)
        val i = fakeExports.indexOfFirst { it.id == id }
        if (i < 0) throw SsyncError.NotFound()
        val next = change(fakeExports[i])
        if (next == null) fakeExports.removeAt(i) else fakeExports[i] = next
    }

    override fun exportCancel(job_id: ULong) { editExport("export_cancel", job_id) {
        if (it.state == TransferJobState.Queued || it.state == TransferJobState.Running) it.copy(state = TransferJobState.Cancelled) else it
    } }
    override fun exportResume(job_id: ULong) { editExport("export_resume", job_id) {
        if (it.state == TransferJobState.Failed || it.state == TransferJobState.Cancelled) it.copy(state = TransferJobState.Queued, error = null) else it
    } }
    override fun exportRemove(job_id: ULong) { editExport("export_remove", job_id) { null } }

    private fun writeTree(f: F, into: File, name: String) {
        val target = File(into, name)
        if (target.exists()) throw SsyncError.Io("destination exists")
        if (f.dir) {
            if (!target.mkdir()) throw SsyncError.Io("mkdir")
            for (c in synchronized(lock) { f.children.toList() }) writeTree(c, target, c.display)
        } else target.writeBytes(synchronized(lock) { bytesOf(f, 0, f.size.toInt()) })
    }

    override fun exportRunQueue(max_jobs: UInt, progress: TransferListener?, cancel: UploadCancel?): UInt {
        if (max_jobs == 0u || max_jobs > 1000u) throw SsyncError.InvalidArgument("jobs must be 1..=1000")
        val queued = synchronized(lock) {
            enter("export_run_queue")
            fakeExports.filter { it.state == TransferJobState.Queued }.sortedBy { it.id }.take(max_jobs.toInt())
        }
        var done = 0u
        for (job in queued) {
            if (cancel?.is_cancelled() == true) throw SsyncError.Cancelled()
            val f = synchronized(lock) { nodes[job.nodeId] }
            val error = try {
                if (f == null) throw SsyncError.Io("source changed")
                writeTree(f, File(job.destDir), job.name); null
            } catch (e: SsyncError) { e.message ?: "I/O" }
            synchronized(lock) {
                val i = fakeExports.indexOfFirst { it.id == job.id }
                if (i >= 0) fakeExports[i] = if (error == null)
                    job.copy(state = TransferJobState.Done, filesDone = job.filesTotal, bytesDone = job.bytesTotal)
                else job.copy(state = TransferJobState.Failed, error = error)
            }
            progress?.on_progress(job.bytesTotal, job.bytesTotal)
            if (error == null) done++
        }
        return done
    }

    // ---- Trash & Version History (persisted per vault like SQLCipher store.db) ----
    private var fakeVersionHistoryLimit: UInt = DEFAULT_VERSION_HISTORY_LIMIT
    private var fakeHistorySeq: ULong = 100uL
    private val fakeVersionHistory = HashMap<String, ArrayList<FakeVersionEntry>>()
    private val fakeTrash = LinkedHashMap<String, FakeTrashRecord>()
    private val fakeDeleted = LinkedHashMap<String, FakeDeletedRecord>()

    private fun folderPathOf(folderId: String): String {
        if (folderId == ROOT_ID) return "/"
        val names = ArrayList<String>()
        var cur = folderId
        var guard = 0
        while (cur != ROOT_ID && guard++ < 64) {
            val f = nodes[cur] ?: break
            names += f.display
            cur = f.parent
        }
        return if (names.isEmpty()) "/" else "/" + names.asReversed().joinToString("/")
    }

    private fun contentHashHexOf(f: F): String {
        if (f.dir) return ""
        val digest = java.security.MessageDigest.getInstance("SHA-256")
        digest.update(f.base)
        digest.update(f.pad.toString().toByteArray(Charsets.UTF_8))
        return digest.digest().joinToString("") { "%02x".format(it) }
    }

    private fun ensureFakeBaseline(f: F, parentPathOverride: String? = null) {
        if (f.id == ROOT_ID) return
        val list = fakeVersionHistory.getOrPut(f.id) { ArrayList() }
        if (list.isEmpty()) {
            val seq = ++fakeHistorySeq
            val pPath = parentPathOverride ?: folderPathOf(f.parent)
            list += FakeVersionEntry(
                nodeId = f.id,
                versionSeq = seq,
                sourceSeq = seq,
                sourceOp = 1u,
                name = f.display,
                parentId = f.parent,
                parentPath = pPath,
                dir = f.dir,
                base = f.base.copyOf(),
                pad = f.pad,
                mime = f.mime,
                mtimeMs = if (f.mtime > 0L) f.mtime else BASE_TIME,
                createdAtMs = if (f.mtime > 0L) f.mtime else BASE_TIME,
                deviceName = "demo-device",
                width = f.width,
                height = f.height,
                duration = f.duration,
                taken = f.taken,
                thumb = f.thumb?.copyOf(),
            )
        }
    }

    private fun ensureSubtreeBaselines(f: F, parentPath: String) {
        ensureFakeBaseline(f, parentPath)
        val childPath = if (parentPath == "/") "/${f.display}" else "$parentPath/${f.display}"
        for (c in f.children) ensureSubtreeBaselines(c, childPath)
    }

    private fun recordFakeVersion(f: F, op: UInt, parentIdOverride: String = f.parent, parentPathOverride: String? = null): ULong {
        val seq = ++fakeHistorySeq
        val now = BASE_TIME + seq.toLong() * 1000L
        val pPath = parentPathOverride ?: folderPathOf(parentIdOverride)
        val list = fakeVersionHistory.getOrPut(f.id) { ArrayList() }
        list += FakeVersionEntry(
            nodeId = f.id,
            versionSeq = seq,
            sourceSeq = seq,
            sourceOp = op,
            name = f.display,
            parentId = parentIdOverride,
            parentPath = pPath,
            dir = f.dir,
            base = f.base.copyOf(),
            pad = f.pad,
            mime = f.mime,
            mtimeMs = if (f.mtime > 0L) f.mtime else now,
            createdAtMs = now,
            deviceName = "demo-device",
            width = f.width,
            height = f.height,
            duration = f.duration,
            taken = f.taken,
            thumb = f.thumb?.copyOf(),
        )
        return seq
    }

    private fun recordDeletedSnapshot(f: F, originalParentId: String, originalParentPath: String) {
        val seq = ++fakeHistorySeq
        val now = BASE_TIME + seq.toLong() * 1000L
        fakeDeleted.remove(f.id)
        fakeDeleted[f.id] = FakeDeletedRecord(
            id = f.id,
            name = f.display,
            dir = f.dir,
            size = if (f.dir) 0uL else f.size.toULong(),
            mtimeMs = if (f.mtime > 0L) f.mtime else now,
            deletedSeq = seq,
            deletedAtMs = now,
            deviceName = "demo-device",
            originalParentId = originalParentId,
            originalParentPath = originalParentPath,
        )
    }

    private fun detachFromLiveIndex(f: F) {
        for (c in f.children) detachFromLiveIndex(c)
        nodes.remove(f.id)
        chunks.remove(f.id)
        pinned.remove(f.id)
        thumbsFetched.remove(f.id)
    }

    private fun reattachToLiveIndex(f: F) {
        nodes[f.id] = f
        fakeDeleted.remove(f.id)
        if (!f.dir && f.id !in chunks) {
            chunks[f.id] = HashMap()
            for (i in 0 until chunkCount(f)) chunks.getValue(f.id)[i] = ++tick
        }
        for (c in f.children) {
            c.parent = f.id
            reattachToLiveIndex(c)
        }
    }

    private fun purgeDetachedSubtree(f: F, parentId: String, parentPath: String): Long {
        ensureFakeBaseline(f, parentPath)
        val childPath = if (parentPath == "/") "/${f.display}" else "$parentPath/${f.display}"
        var count = 1L
        for (c in ArrayList(f.children)) {
            count += purgeDetachedSubtree(c, f.id, childPath)
        }
        f.children.clear()
        recordDeletedSnapshot(f, parentId, parentPath)
        return count
    }

    private fun findInDetachedSubtree(rootF: F, targetId: String): F? {
        if (rootF.id == targetId) return rootF
        for (c in rootF.children) {
            findInDetachedSubtree(c, targetId)?.let { return it }
        }
        return null
    }

    private fun findTrashedNode(id: String): F? {
        fakeTrash[id]?.let { return it.f }
        for (rec in fakeTrash.values) {
            findInDetachedSubtree(rec.f, id)?.let { return it }
        }
        return null
    }

    private fun disambiguateSiblingName(parent: F, desiredName: String, tag: String, excludeId: String? = null): String {
        val clean = desiredName.trim().ifEmpty { "restored" }
        if (parent.children.none { it.id != excludeId && nfc(it.name) == nfc(clean) }) return clean
        val dot = clean.lastIndexOf('.')
        val stem = if (dot > 0) clean.substring(0, dot) else clean
        val ext = if (dot > 0) clean.substring(dot) else ""
        var attempt = 1
        while (true) {
            val suffix = if (attempt == 1) " ($tag)" else " ($tag $attempt)"
            val candidate = "$stem$suffix$ext"
            if (parent.children.none { it.id != excludeId && nfc(it.name) == nfc(candidate) }) return candidate
            attempt++
        }
    }

    override fun versionHistoryLimit(): UInt = synchronized(lock) {
        enter("version_history_limit")
        fakeVersionHistoryLimit
    }

    override fun setVersionHistoryLimit(limit: UInt) = synchronized(lock) {
        enter("set_version_history_limit")
        if (limit < MIN_VERSION_HISTORY_LIMIT || limit > MAX_VERSION_HISTORY_LIMIT) {
            throw SsyncError.InvalidArgument("version history limit must be $MIN_VERSION_HISTORY_LIMIT..=$MAX_VERSION_HISTORY_LIMIT")
        }
        fakeVersionHistoryLimit = limit
    }

    override fun trashNodes(ids: List<String>): ULong = synchronized(lock) {
        enter("trash_nodes")
        if (ids.isEmpty()) return@synchronized 0uL
        val unique = ids.distinct()
        unique.forEach { id ->
            if (id == ROOT_ID) throw SsyncError.InvalidArgument("cannot trash root")
            node(id)
        }
        val topIds = unique.filter { candidate ->
            unique.none { other -> other != candidate && isDescendant(other, candidate) }
        }
        var moved = 0uL
        for (id in topIds) {
            val f = node(id)
            val origParent = f.parent
            val origPath = folderPathOf(origParent)
            ensureSubtreeBaselines(f, origPath)
            node(origParent).children.remove(f)
            detachFromLiveIndex(f)
            val seq = ++fakeHistorySeq
            val now = BASE_TIME + seq.toLong() * 1000L
            fakeTrash.remove(f.id)
            fakeTrash[f.id] = FakeTrashRecord(f, origParent, origPath, seq, now)
            moved++
        }
        generation++
        moved
    }

    override fun trashCount(): ULong = synchronized(lock) {
        enter("trash_count")
        fakeTrash.size.toULong()
    }

    override fun listTrash(offset: UInt, limit: UInt): List<TrashItem> = synchronized(lock) {
        enter("list_trash")
        fakeTrash.values
            .sortedByDescending { it.trashedSeq }
            .drop(offset.toInt())
            .take(limit.toInt())
            .map { rec ->
                val n = Node(
                    id = rec.f.id,
                    parent_id = rec.originalParentId,
                    name = rec.f.name,
                    display_name = rec.f.display,
                    kind = if (rec.f.dir) NodeKind.Dir else NodeKind.File,
                    size = if (rec.f.dir) 0uL else rec.f.size.toULong(),
                    mtime_ms = rec.f.mtime,
                    mime = rec.f.mime,
                    width = rec.f.width.toUInt(),
                    height = rec.f.height.toUInt(),
                    duration_ms = rec.f.duration.toULong(),
                    taken_at_ms = rec.f.taken,
                    has_thumb = rec.f.thumb != null,
                    pin = PinState.None,
                    local = LocalState.None,
                )
                TrashItem(
                    node = n,
                    originalParentId = rec.originalParentId,
                    originalParentPath = rec.originalParentPath,
                    trashedSeq = rec.trashedSeq,
                    trashedAtMs = rec.trashedAtMs,
                )
            }
    }

    override fun restoreTrashNodes(ids: List<String>): List<Node> = synchronized(lock) {
        enter("restore_trash_nodes")
        val restored = ArrayList<Node>()
        for (id in ids.distinct()) {
            val rec = fakeTrash.remove(id) ?: throw SsyncError.NotFound()
            val dest = nodes[rec.originalParentId]?.takeIf { it.dir } ?: root
            val finalName = disambiguateSiblingName(dest, rec.f.display, "restored", excludeId = rec.f.id)
            rec.f.parent = dest.id
            rec.f.name = finalName
            rec.f.display = finalName
            dest.children += rec.f
            reattachToLiveIndex(rec.f)
            recordFakeVersion(rec.f, op = 2u)
            restored += toNode(rec.f)
        }
        generation++
        restored
    }

    override fun purgeTrashNodes(ids: List<String>): ULong = synchronized(lock) {
        enter("purge_trash_nodes")
        var purged = 0L
        for (id in ids.distinct()) {
            val rec = fakeTrash.remove(id) ?: throw SsyncError.NotFound()
            purged += purgeDetachedSubtree(rec.f, rec.originalParentId, rec.originalParentPath)
        }
        generation++
        purged.toULong()
    }

    override fun emptyTrash(): ULong = synchronized(lock) {
        enter("empty_trash")
        var purged = 0L
        for (rec in fakeTrash.values.toList()) {
            fakeTrash.remove(rec.f.id)
            purged += purgeDetachedSubtree(rec.f, rec.originalParentId, rec.originalParentPath)
        }
        generation++
        purged.toULong()
    }

    private fun lifecycleOf(id: String): NodeLifecycle? = when {
        id != ROOT_ID && id in nodes -> NodeLifecycle.Live
        findTrashedNode(id) != null -> NodeLifecycle.Trashed
        id in fakeDeleted -> NodeLifecycle.Purged
        else -> null
    }

    override fun listNodeVersions(id: String): List<NodeVersion> = synchronized(lock) {
        enter("list_node_versions")
        if (id == ROOT_ID) throw SsyncError.InvalidArgument("root has no versions")
        val lifecycle = lifecycleOf(id) ?: throw SsyncError.NotFound()
        nodes[id]?.let { ensureFakeBaseline(it) }
        findTrashedNode(id)?.let { ensureFakeBaseline(it) }
        val list = fakeVersionHistory[id].orEmpty()
        if (list.isEmpty()) throw SsyncError.NotFound()
        list.asReversed()
            .take(fakeVersionHistoryLimit.toInt())
            .mapIndexed { idx, v ->
                val hash = if (v.dir) "" else {
                    val digest = java.security.MessageDigest.getInstance("SHA-256")
                    digest.update(v.base)
                    digest.update(v.pad.toString().toByteArray(Charsets.UTF_8))
                    digest.digest().joinToString("") { "%02x".format(it) }
                }
                NodeVersion(
                    nodeId = v.nodeId,
                    versionSeq = v.versionSeq,
                    sourceSeq = v.sourceSeq,
                    sourceOp = v.sourceOp,
                    name = v.name,
                    parentId = v.parentId,
                    parentPath = v.parentPath,
                    kind = if (v.dir) NodeKind.Dir else NodeKind.File,
                    size = if (v.dir) 0uL else v.size.toULong(),
                    mtimeMs = v.mtimeMs,
                    createdAtMs = v.createdAtMs,
                    deviceName = v.deviceName,
                    contentHashHex = hash,
                    hasThumb = v.thumb != null,
                    isCurrentHead = lifecycle == NodeLifecycle.Live && idx == 0,
                    lifecycle = lifecycle,
                )
            }
    }

    override fun deletedNodeCount(parent_id: String?): ULong = synchronized(lock) {
        enter("deleted_node_count")
        fakeDeleted.values.count { parent_id == null || it.originalParentId == parent_id }.toULong()
    }

    override fun listDeletedNodes(parent_id: String?, query: String?, offset: UInt, limit: UInt): List<DeletedNode> = synchronized(lock) {
        enter("list_deleted_nodes")
        val terms = query?.let { nfc(it).lowercase().split(Regex("\\s+")).filter { t -> t.isNotEmpty() } }.orEmpty()
        fakeDeleted.values
            .asSequence()
            .filter { parent_id == null || it.originalParentId == parent_id }
            .filter { rec ->
                terms.isEmpty() || terms.all { term ->
                    nfc(rec.name).lowercase().contains(term) || nfc(rec.originalParentPath).lowercase().contains(term)
                }
            }
            .sortedByDescending { it.deletedSeq }
            .drop(offset.toInt())
            .take(limit.toInt())
            .map { rec ->
                val verCount = (fakeVersionHistory[rec.id]?.size ?: 1).coerceAtMost(fakeVersionHistoryLimit.toInt()).toUInt()
                DeletedNode(
                    id = rec.id,
                    name = rec.name,
                    kind = if (rec.dir) NodeKind.Dir else NodeKind.File,
                    size = rec.size,
                    mtimeMs = rec.mtimeMs,
                    deletedSeq = rec.deletedSeq,
                    deletedAtMs = rec.deletedAtMs,
                    deviceName = rec.deviceName,
                    originalParentId = rec.originalParentId,
                    originalParentPath = rec.originalParentPath,
                    versionCount = verCount,
                )
            }
            .toList()
    }

    private fun ensureAncestorDirLive(folderId: String, depth: Int = 0): F {
        if (folderId == ROOT_ID || depth > 16) return root
        nodes[folderId]?.takeIf { it.dir }?.let { return it }
        fakeTrash.remove(folderId)?.let { rec ->
            if (rec.f.dir) {
                val parent = ensureAncestorDirLive(rec.originalParentId, depth + 1)
                val finalName = disambiguateSiblingName(parent, rec.f.display, "restored", excludeId = rec.f.id)
                rec.f.parent = parent.id
                rec.f.name = finalName
                rec.f.display = finalName
                parent.children += rec.f
                reattachToLiveIndex(rec.f)
                recordFakeVersion(rec.f, op = 2u)
                return rec.f
            }
        }
        fakeDeleted.remove(folderId)?.let { del ->
            if (del.dir) {
                val parent = ensureAncestorDirLive(del.originalParentId, depth + 1)
                val finalName = disambiguateSiblingName(parent, del.name, "restored", excludeId = del.id)
                val revived = F(del.id, parent.id, finalName, finalName, true, mtime = del.mtimeMs)
                parent.children += revived
                nodes[revived.id] = revived
                recordFakeVersion(revived, op = 1u)
                return revived
            }
        }
        return root
    }

    private fun revivePurgedChildrenOf(folder: F, depth: Int = 0) {
        if (depth > 16) return
        val childRecords = fakeDeleted.values.filter { it.originalParentId == folder.id }.toList()
        for (child in childRecords) {
            val latest = fakeVersionHistory[child.id]?.lastOrNull() ?: continue
            fakeDeleted.remove(child.id)
            val finalName = disambiguateSiblingName(folder, latest.name, "restored", excludeId = child.id)
            val revived = F(
                id = child.id,
                parent = folder.id,
                name = finalName,
                display = finalName,
                dir = latest.dir,
                base = latest.base.copyOf(),
                pad = latest.pad,
                mime = latest.mime,
                mtime = latest.mtimeMs,
                width = latest.width,
                height = latest.height,
                duration = latest.duration,
                taken = latest.taken,
                thumb = latest.thumb?.copyOf(),
            )
            folder.children += revived
            nodes[revived.id] = revived
            if (!revived.dir) {
                chunks[revived.id] = HashMap()
                for (i in 0 until chunkCount(revived)) chunks.getValue(revived.id)[i] = ++tick
            }
            recordFakeVersion(revived, op = 1u)
            if (revived.dir) revivePurgedChildrenOf(revived, depth + 1)
        }
    }

    override fun restoreNodeVersion(id: String, version_seq: ULong): Node = synchronized(lock) {
        enter("restore_node_version")
        if (id == ROOT_ID) throw SsyncError.InvalidArgument("cannot restore root")
        nodes[id]?.let { ensureFakeBaseline(it) }
        findTrashedNode(id)?.let { ensureFakeBaseline(it) }
        val ver = fakeVersionHistory[id]?.find { it.versionSeq == version_seq } ?: throw SsyncError.NotFound()

        val existingLive = nodes[id]
        val restoredF = if (existingLive != null) {
            // Matching ssync-core: restoring a version of an already Live node preserves (cur_parent, cur_name).
            if (!existingLive.dir) {
                existingLive.base = ver.base.copyOf()
                existingLive.pad = ver.pad
                existingLive.mime = ver.mime
                existingLive.width = ver.width
                existingLive.height = ver.height
                existingLive.duration = ver.duration
                existingLive.taken = ver.taken
                existingLive.thumb = ver.thumb?.copyOf()
                if (ver.thumb == null) thumbsFetched.remove(existingLive.id)
            }
            existingLive.mtime = if (ver.mtimeMs > 0L) ver.mtimeMs else BASE_TIME + (++fakeHistorySeq).toLong() * 1000L
            existingLive
        } else {
            // Detach from Trash (preserving rec.f and its children!) or Purged state.
            var detachedTrashed: F? = fakeTrash.remove(id)?.f
            if (detachedTrashed == null) {
                for (rec in fakeTrash.values) {
                    fun takeChild(parent: F): F? {
                        val idx = parent.children.indexOfFirst { it.id == id }
                        if (idx >= 0) return parent.children.removeAt(idx)
                        for (c in parent.children) takeChild(c)?.let { return it }
                        return null
                    }
                    takeChild(rec.f)?.let {
                        detachedTrashed = it
                        break
                    }
                }
            }
            fakeDeleted.remove(id)

            val destParent = ensureAncestorDirLive(ver.parentId)
            val finalName = disambiguateSiblingName(destParent, ver.name, "restored #$version_seq", excludeId = id)
            val trashedF = detachedTrashed
            if (trashedF != null) {
                trashedF.parent = destParent.id
                trashedF.name = finalName
                trashedF.display = finalName
                if (!trashedF.dir) {
                    trashedF.base = ver.base.copyOf()
                    trashedF.pad = ver.pad
                    trashedF.mime = ver.mime
                    trashedF.width = ver.width
                    trashedF.height = ver.height
                    trashedF.duration = ver.duration
                    trashedF.taken = ver.taken
                    trashedF.thumb = ver.thumb?.copyOf()
                }
                trashedF.mtime = if (ver.mtimeMs > 0L) ver.mtimeMs else BASE_TIME + (++fakeHistorySeq).toLong() * 1000L
                destParent.children += trashedF
                reattachToLiveIndex(trashedF)
                if (trashedF.dir) revivePurgedChildrenOf(trashedF)
                trashedF
            } else {
                val created = F(
                    id = id,
                    parent = destParent.id,
                    name = finalName,
                    display = finalName,
                    dir = ver.dir,
                    base = ver.base.copyOf(),
                    pad = ver.pad,
                    mime = ver.mime,
                    mtime = if (ver.mtimeMs > 0L) ver.mtimeMs else BASE_TIME + (++fakeHistorySeq).toLong() * 1000L,
                    width = ver.width,
                    height = ver.height,
                    duration = ver.duration,
                    taken = ver.taken,
                    thumb = ver.thumb?.copyOf(),
                )
                destParent.children += created
                nodes[created.id] = created
                if (created.dir) revivePurgedChildrenOf(created)
                created
            }
        }
        if (!restoredF.dir) {
            chunks[restoredF.id] = HashMap()
            for (i in 0 until chunkCount(restoredF)) chunks.getValue(restoredF.id)[i] = ++tick
        }
        recordFakeVersion(restoredF, op = 1u)
        generation++
        toNode(restoredF)
    }

    private fun findFakeVersion(id: String, version_seq: ULong): FakeVersionEntry {
        nodes[id]?.let { ensureFakeBaseline(it) }
        findTrashedNode(id)?.let { ensureFakeBaseline(it) }
        return fakeVersionHistory[id]?.find { it.versionSeq == version_seq } ?: throw SsyncError.NotFound()
    }

    private fun bytesOfVersion(v: FakeVersionEntry, offset: Long, len: Int): ByteArray {
        val end = minOf(v.size, offset + len)
        if (offset >= end) return ByteArray(0)
        val out = ByteArray((end - offset).toInt())
        for (i in out.indices) {
            val p = (offset + i).toInt()
            out[i] = if (p < v.base.size) v.base[p] else 0
        }
        return out
    }

    override fun readNodeVersionRange(id: String, version_seq: ULong, offset: ULong, len: UInt): ByteArray = synchronized(lock) {
        enter("read_node_version_range")
        val v = findFakeVersion(id, version_seq)
        if (v.dir) throw SsyncError.InvalidArgument("folder")
        if (len > 16u * 1024u * 1024u) throw SsyncError.InvalidArgument("read exceeds 16 MiB")
        val off = offset.coerceAtMost(v.size.toULong()).toLong()
        bytesOfVersion(v, off, len.toInt())
    }

    override fun openNodeVersion(id: String, version_seq: ULong): FileReader = synchronized(lock) {
        enter("open_node_version")
        val v = findFakeVersion(id, version_seq)
        if (v.dir) throw SsyncError.InvalidArgument("folder")
        val opened = generation
        object : FileReader {
            override val version = FileVersion(id, version_seq)
            private var offset = 0uL
            private var closed = false
            private fun check() { if (closed || generation != opened) throw SsyncError.Locked() }
            override fun size() = synchronized(lock) { check(); v.size.toULong() }
            override fun read(offset: ULong, len: UInt) = synchronized(lock) {
                check()
                val off = offset.coerceAtMost(v.size.toULong()).toLong()
                bytesOfVersion(v, off, len.toInt())
            }
            override fun read_next(len: UInt) = synchronized(lock) {
                read(offset, len).also { offset += it.size.toULong() }
            }
            override fun close() = synchronized(lock) { closed = true }
        }
    }

    override fun nodeVersionThumbnail(id: String, version_seq: ULong): ByteArray? = synchronized(lock) {
        enter("node_version_thumbnail")
        findFakeVersion(id, version_seq).thumb?.copyOf()
    }

    override fun exportNodeVersion(id: String, version_seq: ULong, dest_path: String) {
        val v = synchronized(lock) { enter("export_node_version"); findFakeVersion(id, version_seq) }
        if (v.dir) throw SsyncError.InvalidArgument("folder")
        File(dest_path).writeBytes(bytesOfVersion(v, 0, v.size.toInt()))
    }
}
