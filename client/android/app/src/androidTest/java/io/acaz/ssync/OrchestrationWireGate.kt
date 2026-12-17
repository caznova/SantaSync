package io.acaz.ssync

import android.os.SystemClock
import org.json.JSONArray
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.io.BufferedInputStream
import java.io.BufferedOutputStream
import java.io.Closeable
import java.io.DataInputStream
import java.io.EOFException
import java.io.IOException
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.SocketTimeoutException
import java.net.URI
import java.nio.ByteBuffer
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference

/**
 * Loopback wire tap in front of the real app. Lanes are attributed by blob id: before arming, a
 * separate vault drives each lane's core entry point once through the tap, which teaches the tap
 * which ids belong to which lane. While armed, a lane's blob response is read from the peer in
 * full and then withheld from the client until [release]; the lane stays live while at least one
 * of its responses is withheld and that client connection is still open.
 *
 * Only methods, routes, blob ids and byte counts are retained, never headers or bodies.
 */
internal class OrchestrationWireGate(url: String) : Closeable {
    enum class Lane(val label: String) { PIN("pin"), EXPORT("export"), THUMBNAIL("thumbnail"), UPLOAD("upload") }

    private class LaneStats {
        val requests = AtomicInteger()
        val reqBytes = AtomicLong()
        val respBytes = AtomicLong()
        val payloadBytes = AtomicLong()
        val parked = AtomicInteger()
        val aborted = AtomicInteger()
        val live = AtomicInteger()
        val firstLiveMs = AtomicReference<Long?>(null)
        val learnedPayload = AtomicLong()
        fun json(learned: Int) = JSONObject()
            .put("requests", requests.get()).put("reqBytes", reqBytes.get()).put("respBytes", respBytes.get())
            .put("payloadBytes", payloadBytes.get()).put("parked", parked.get()).put("aborted", aborted.get())
            .put("live", live.get()).put("firstLiveMs", firstLiveMs.get() ?: JSONObject.NULL)
            .put("learnedIds", learned).put("learnedPayloadBytes", learnedPayload.get())
    }

    private enum class Kind { UPLOAD_BLOB, READ_BATCH, READ_BLOB, OTHER }

    /** The client closed or reset its side; a cancelled lane, not a tap fault. */
    private class ClientLeft(e: IOException) : IOException(e)

    private val peer = URI(url).also { require(it.scheme == "http" && it.host == "127.0.0.1") }
    private val listener = ServerSocket(0, 64, InetAddress.getByName("127.0.0.1"))
    val readerUrl = "http://127.0.0.1:${listener.localPort}"
    private val workers = Executors.newCachedThreadPool()
    private val laneOf = ConcurrentHashMap<String, Lane>()
    private val stats = Lane.entries.associateWith { LaneStats() }
    private val routes = ConcurrentHashMap<String, AtomicInteger>()
    private val unattributed = AtomicInteger()
    private val mixed = AtomicInteger()
    private val timeline = CopyOnWriteArrayList<String>()
    private val liveSince = ConcurrentLinkedQueue<Long>()
    private val learner = AtomicReference<Lane?>(null)
    private val armed = AtomicBoolean(false)
    private val recording = AtomicBoolean(false)
    private val released = AtomicBoolean(false)
    private val release = CountDownLatch(1)
    private val armedAt = AtomicLong(0L)
    private val failure = AtomicReference<Throwable?>(null)
    private val t0 = SystemClock.elapsedRealtime()

    init {
        workers.execute {
            try {
                while (!listener.isClosed) {
                    val client = listener.accept()
                    workers.execute { client.use { runCatching { relay(it) }.onFailure { record(it) } } }
                }
            } catch (e: java.net.SocketException) { if (!listener.isClosed) record(e) }
        }
    }

    private fun record(e: Throwable) {
        if (e !is ClientLeft) failure.compareAndSet(null, e)
    }

    private fun note(text: String) {
        if (timeline.size < TIMELINE_LIMIT) timeline += "${SystemClock.elapsedRealtime() - t0}ms $text"
    }

    /** Attributes every blob read issued inside [block] to [lane]; requests are answered normally. */
    fun <T> learn(lane: Lane, block: () -> T): T {
        check(learner.getAndSet(lane) == null && !armed.get()) { "tap is not ready to learn" }
        try { return block() } finally { learner.set(null) }
    }

    /** From here on each lane's blob responses are withheld from the client until [release]. */
    fun arm() {
        check(!armed.getAndSet(true) && learner.get() == null) { "tap is already armed" }
        armedAt.set(SystemClock.elapsedRealtime())
        recording.set(true)
        note("armed")
    }

    fun release() {
        if (!released.getAndSet(true)) { release.countDown(); note("released") }
    }

    /** Stops counting; lanes already released keep flowing. */
    fun finishRecording() { recording.set(false) }

    val allLive get() = Lane.entries.all { stats.getValue(it).live.get() > 0 }
    val failed get() = failure.get() != null
    fun served(lane: Lane) = stats.getValue(lane).respBytes.get()
    fun oldestLiveParkMs() = liveSince.minOrNull()?.let { SystemClock.elapsedRealtime() - it } ?: 0L

    fun snapshot(): JSONObject {
        val lanes = JSONObject()
        for (lane in Lane.entries) {
            lanes.put(lane.label, stats.getValue(lane).json(laneOf.values.count { it == lane }))
        }
        return JSONObject()
            .put("sinceArmMs", if (armedAt.get() == 0L) JSONObject.NULL else SystemClock.elapsedRealtime() - armedAt.get())
            .put("allLive", allLive).put("oldestLiveParkMs", oldestLiveParkMs()).put("lanes", lanes)
            .put("routes", JSONObject(routes.entries.associate { it.key to it.value.get() }.toMap()))
            .put("unattributedReads", unattributed.get()).put("mixedBatches", mixed.get())
    }

    fun timeline() = JSONArray(timeline.toList())

    private fun List<String>.value(name: String) =
        firstOrNull { it.startsWith("$name:", ignoreCase = true) }?.substringAfter(':')?.trim()

    private fun hopByHop(header: String) = HOP_BY_HOP.any { header.startsWith("$it:", ignoreCase = true) }

    private fun DataInputStream.line(): String = buildString {
        while (true) {
            val byte = try { readUnsignedByte() } catch (e: EOFException) { throw ClientLeft(e) }
            if (byte == 10) break
            check(length < 16384) { "oversized header line" }
            if (byte != 13) append(byte.toChar())
        }
    }

    private fun readChunked(input: DataInputStream): ByteArray {
        val out = ByteArrayOutputStream()
        while (true) {
            val size = input.line().substringBefore(';').trim().toInt(16)
            check(out.size() + size <= MAX_BODY) { "oversized chunked body" }
            if (size == 0) break
            out.write(ByteArray(size).also { input.readFully(it) })
            input.line()
        }
        while (input.line().isNotEmpty()) Unit // trailers
        return out.toByteArray()
    }

    private fun route(method: String, path: String) = "$method ${path.substringBefore('?').replace(ID) { "{id}" }}"

    private fun batchPayload(data: ByteArray): Long {
        val buffer = ByteBuffer.wrap(data)
        var total = 0L
        while (buffer.remaining() >= 37) {
            buffer.position(buffer.position() + 33)
            val size = buffer.int
            check(size >= 0 && size <= buffer.remaining()) { "truncated batch frame" }
            buffer.position(buffer.position() + size)
            total += size
        }
        return total
    }

    /** Each batch-upload frame is a 32-byte id, a u32 length and its payload. */
    private fun uploadFrames(data: ByteArray): Int {
        var offset = 0
        var frames = 0
        while (offset < data.size) {
            check(offset + 36 <= data.size) { "truncated upload frame" }
            val size = ByteBuffer.wrap(data, offset + 32, 4).int
            offset += 36 + size
            frames++
        }
        return frames
    }

    private fun clientAlive(input: DataInputStream, client: Socket): Boolean = try {
        client.soTimeout = POLL_MS
        input.read() != -1
    } catch (_: SocketTimeoutException) { true } catch (_: IOException) { false }
    finally { client.soTimeout = IO_MS }

    /** Holds one response back. Returns whether the client is still there to receive it. */
    private fun withhold(lane: Lane, client: Socket, input: DataInputStream, what: String, bytes: Int): Boolean {
        val laneStats = stats.getValue(lane)
        val at = SystemClock.elapsedRealtime()
        laneStats.parked.incrementAndGet()
        laneStats.live.incrementAndGet()
        liveSince += at
        laneStats.firstLiveMs.compareAndSet(null, at - armedAt.get())
        note("withhold ${lane.label} $what resp=${bytes}B")
        try {
            while (!release.await(POLL_MS.toLong(), TimeUnit.MILLISECONDS)) {
                if (SystemClock.elapsedRealtime() - at > HOLD_LIMIT_MS) { note("hold-limit ${lane.label} $what"); return true }
                if (!clientAlive(input, client)) {
                    laneStats.aborted.incrementAndGet()
                    note("client-left ${lane.label} $what")
                    return false
                }
            }
        } finally {
            laneStats.live.decrementAndGet()
            liveSince -= at
        }
        note("deliver ${lane.label} $what")
        return true
    }

    private fun relay(client: Socket) {
        client.soTimeout = IO_MS
        Socket(peer.host, peer.port).use { server ->
            server.soTimeout = IO_MS
            val input = DataInputStream(BufferedInputStream(client.getInputStream(), BUFFER))
            val out = BufferedOutputStream(client.getOutputStream(), BUFFER)
            val request = input.line()
            val method = request.substringBefore(' ')
            val path = request.substringAfter(' ').substringBefore(' ')
            val headers = generateSequence { input.line().ifEmpty { null } }.toList()
            val declared = headers.value("Content-Length")?.toInt()
            val chunked = headers.value("Transfer-Encoding")?.contains("chunked", ignoreCase = true) == true
            if (headers.value("Expect")?.contains("100-continue", ignoreCase = true) == true) {
                out.write("HTTP/1.1 100 Continue\r\n\r\n".toByteArray(Charsets.ISO_8859_1)); out.flush()
            }
            val body: ByteArray? = when {
                declared != null && declared > MAX_BODY -> null // streamed, never withheld
                chunked -> readChunked(input)
                declared != null -> ByteArray(declared).also { input.readFully(it) }
                else -> ByteArray(0)
            }
            val send = server.getOutputStream()
            val head = buildString {
                append(request).append("\r\n")
                headers.filterNot(::hopByHop).forEach { append(it).append("\r\n") }
                if (chunked) append("Content-Length: ").append(body!!.size).append("\r\n")
                append("Connection: close\r\n\r\n")
            }
            send.write(head.toByteArray(Charsets.ISO_8859_1))
            if (body != null) send.write(body) else {
                // Only reached for a request body above the withholding cap: copy exactly its declared length.
                val buffer = ByteArray(BUFFER)
                var remaining = declared!!.toLong()
                while (remaining > 0) {
                    val n = input.read(buffer, 0, minOf(buffer.size.toLong(), remaining).toInt())
                    if (n < 0) throw ClientLeft(EOFException())
                    send.write(buffer, 0, n)
                    remaining -= n
                }
            }
            send.flush()

            val response = DataInputStream(BufferedInputStream(server.getInputStream(), BUFFER))
            var status: String
            var responseHeaders: List<String>
            do {
                status = response.line()
                responseHeaders = generateSequence { response.line().ifEmpty { null } }.toList()
            } while (status.substringAfter(' ').substringBefore(' ').toIntOrNull()?.let { it in 100..199 } == true)
            val code = status.substringAfter(' ').substringBefore(' ').toIntOrNull() ?: 0
            val length = responseHeaders.value("Content-Length")?.toInt()
            val responseChunked = responseHeaders.value("Transfer-Encoding")?.contains("chunked", ignoreCase = true) == true
            val bodyless = method == "HEAD" || code == 204 || code == 304
            val held: ByteArray? = when {
                bodyless -> ByteArray(0)
                !responseChunked && length != null && length <= MAX_BODY -> ByteArray(length).also { response.readFully(it) }
                else -> null // streamed, never withheld
            }

            val id = path.removePrefix("/v1/blobs/")
            val kind = when {
                (method == "PUT" && path.startsWith("/v1/blobs/")) || (method == "POST" && path == "/v1/blobs/batch") -> Kind.UPLOAD_BLOB
                method == "POST" && path == "/v1/blobs/fetch-batch" -> Kind.READ_BATCH
                (method == "GET" || method == "HEAD") && path.startsWith("/v1/blobs/") && ID.matches(id) -> Kind.READ_BLOB
                else -> Kind.OTHER
            }
            val ids = when (kind) {
                Kind.READ_BATCH -> runCatching {
                    val array = JSONObject(String(body ?: ByteArray(0), Charsets.UTF_8)).getJSONArray("ids")
                    (0 until array.length()).map { array.getString(it) }
                }.getOrDefault(emptyList())
                Kind.READ_BLOB -> listOf(id)
                else -> emptyList()
            }
            val payload = when (kind) {
                Kind.READ_BATCH -> held?.let(::batchPayload) ?: 0L
                Kind.READ_BLOB -> if (method == "GET") (length ?: 0).toLong() else 0L
                Kind.UPLOAD_BLOB -> if (path == "/v1/blobs/batch") (body?.size ?: 0).toLong() - 36L * (body?.let(::uploadFrames) ?: 0) else (body?.size ?: 0).toLong()
                Kind.OTHER -> 0L
            }
            val learning = learner.get()
            val lanes = if (kind == Kind.READ_BATCH) ids.map { laneOf[it] }.distinct() else emptyList()
            val lane: Lane? = when {
                kind == Kind.UPLOAD_BLOB -> {
                    if (learning == Lane.UPLOAD && method == "PUT" && ID.matches(id) && code in 200..299) {
                        laneOf[id] = Lane.UPLOAD
                    }
                    Lane.UPLOAD
                }
                learning != null && kind != Kind.OTHER -> { ids.forEach { laneOf[it] = learning }; learning }
                kind == Kind.READ_BLOB -> laneOf[id]
                kind == Kind.READ_BATCH -> lanes.singleOrNull()
                else -> null
            }
            if (recording.get()) {
                routes.computeIfAbsent(route(method, path)) { AtomicInteger() }.incrementAndGet()
                if (kind == Kind.READ_BATCH && lanes.filterNotNull().size > 1) mixed.incrementAndGet()
                if (lane != null) stats.getValue(lane).apply {
                    requests.incrementAndGet(); reqBytes.addAndGet((body?.size ?: declared ?: 0).toLong()); payloadBytes.addAndGet(payload)
                } else if (kind == Kind.READ_BATCH || kind == Kind.READ_BLOB) {
                    unattributed.incrementAndGet()
                    note("unattributed ${route(method, path)}${if (kind == Kind.READ_BATCH) " ids=${ids.size}" else " ${id.take(8)}"}")
                }
            } else if (learning != null && lane != null) {
                stats.getValue(lane).learnedPayload.addAndGet(payload)
            }

            val headBytes = (listOf(status) + responseHeaders + "\r\n").joinToString("\r\n").toByteArray(Charsets.ISO_8859_1)
            // An empty 2xx body (a blob PUT) is still a response worth holding back; HEAD is not.
            if (lane != null && kind != Kind.OTHER && !bodyless && held != null && armed.get() && !released.get() && code in 200..299 &&
                !withhold(lane, client, input, route(method, path) + " ids=${ids.size}", held.size)) return
            var served = 0L
            try {
                out.write(headBytes)
                if (held != null) { out.write(held); served = held.size.toLong() } else {
                    val buffer = ByteArray(BUFFER)
                    while (true) {
                        val n = response.read(buffer)
                        if (n < 0) break
                        out.write(buffer, 0, n)
                        served += n
                    }
                }
                out.flush()
            } catch (e: IOException) { throw ClientLeft(e) }
            if (recording.get() && lane != null) stats.getValue(lane).respBytes.addAndGet(served)
        }
        Unit
    }

    override fun close() {
        release()
        listener.close()
        workers.shutdown()
        check(workers.awaitTermination(45, TimeUnit.SECONDS)) { "tap connections did not drain" }
        failure.get()?.let { throw AssertionError("Wire tap forwarding failed", it) }
    }

    private companion object {
        const val BUFFER = 256 * 1024
        const val IO_MS = 40_000
        const val POLL_MS = 200
        const val MAX_BODY = 24 * 1024 * 1024
        const val TIMELINE_LIMIT = 600
        /** Below the client's 75 s response-header timeout; the test releases sooner. */
        const val HOLD_LIMIT_MS = 100_000L
        val ID = Regex("[0-9a-f]{64}")
        val HOP_BY_HOP = listOf("connection", "proxy-connection", "keep-alive", "te", "trailer", "transfer-encoding", "upgrade", "expect")
    }
}
