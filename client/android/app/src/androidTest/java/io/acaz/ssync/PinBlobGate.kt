package io.acaz.ssync

import java.io.Closeable
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.URI
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicBoolean

/** One-shot response barrier for the reader of the loopback --empty fixture (fixed-length HTTP). */
internal class PinBlobGate(
    url: String,
    private val isBlobRequest: (String) -> Boolean = Regex("GET /v1/blobs/[0-9a-f]{64} HTTP/1\\.[01]")::matches,
) : Closeable {
    private val peer = URI(url).also { require(it.scheme == "http" && it.host == "127.0.0.1") }
    private val listener = ServerSocket(0, 16, InetAddress.getByName("127.0.0.1"))
    val readerUrl = "http://127.0.0.1:${listener.localPort}"
    private val pool = Executors.newCachedThreadPool()
    private val armed = AtomicBoolean(false)
    private val arrived = CountDownLatch(1)
    private val release = CountDownLatch(1)

    init {
        pool.execute {
            try {
                while (!listener.isClosed) {
                    val client = listener.accept()
                    pool.execute { client.use { forward(it) } }
                }
            } catch (e: java.net.SocketException) { if (!listener.isClosed) throw e }
        }
    }

    fun arm() { armed.set(true) }
    fun awaitBlob() = check(arrived.await(20, SECONDS)) { "No successful blob request reached the gate" }
    fun resume() = release.countDown()

    private fun forward(client: Socket) = Socket(peer.host, peer.port).use { server ->
        client.soTimeout = 30_000
        server.soTimeout = 30_000
        val input = client.getInputStream().buffered()
        fun line() = buildString {
            while (true) {
                val c = input.read()
                check(c >= 0 && length < 16384)
                if (c == 10) break
                if (c != 13) append(c.toChar())
            }
        }
        val request = line()
        val headers = generateSequence { line().ifEmpty { null } }.toList()
        val send = server.getOutputStream()
        val filtered = headers.filterNot { it.startsWith("Connection:", true) }
        send.write((listOf(request).plus(filtered).plus("Connection: close\r\n\r\n").joinToString("\r\n")).toByteArray(Charsets.ISO_8859_1))
        val size = headers.firstOrNull { it.startsWith("Content-Length:", true) }?.substringAfter(':')?.trim()?.toInt() ?: 0
        check(size in 0..(16 * 1024 * 1024))
        if (size > 0) {
            val body = ByteArray(size)
            java.io.DataInputStream(input).readFully(body)
            send.write(body)
        }
        val response = server.getInputStream().buffered()
        val out = client.getOutputStream()
        if (isBlobRequest(request) && armed.compareAndSet(true, false)) {
            // Hold after the upstream response starts, before the client can consume it.
            val prefix = ByteArray(12)
            java.io.DataInputStream(response).readFully(prefix)
            check(String(prefix, Charsets.US_ASCII).matches(Regex("HTTP/1\\.[01] 2[0-9]{2}")))
            arrived.countDown()
            check(release.await(30, SECONDS))
            out.write(prefix)
        }
        response.copyTo(out)
        Unit
    }

    override fun close() {
        resume()
        listener.close()
        pool.shutdown()
        check(pool.awaitTermination(35, SECONDS))
    }
}
