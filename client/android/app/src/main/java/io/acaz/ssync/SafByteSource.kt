package io.acaz.ssync

import android.content.ContentResolver
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.system.Os
import android.system.OsConstants
import java.io.InputStream
import java.nio.ByteBuffer
import java.nio.channels.FileChannel

/**
 * Seekable, bounded byte access to one SAF document (CLIENT_API §3.1 `ByteSource`).
 *
 * - `read(offset, len)` is an absolute positional read: a regular file (every local provider)
 *   is served through a positioned `FileChannel`; a pipe-backed provider keeps one sequential
 *   stream, skips forward and reopens only on a backward seek. Nothing is ever read from byte 0
 *   for every chunk and no whole file is buffered.
 * - Lengths are `Long` end to end; `len` is capped at [MAX_READ] bytes per call, so a source of
 *   several GiB costs one bounded buffer per read and a `UInt`/`ULong` never narrows to `Int`.
 * - Closing releases the descriptor before the next job opens its source.
 */
internal class SafByteSource(
    private val input: PositionedInput,
    private val declaredLength: ULong,
    private val checkSnapshot: () -> Unit = {},
) : UploadByteSource, AutoCloseable {
    override fun len(): ULong {
        checkSnapshot()
        val size = input.size()
        return (if (size >= 0) size else declaredLength.toLong()).toULong()
    }

    override fun read(offset: ULong, len: UInt): ByteArray {
        if (offset > Long.MAX_VALUE.toULong()) return ByteArray(0)
        val pos = offset.toLong()
        val want = minOf(len.toLong(), MAX_READ.toLong(), (Long.MAX_VALUE - pos)).toInt()
        if (want == 0) return ByteArray(0)
        val buf = ByteArray(want)
        var got = 0
        while (got < want) {
            val n = input.readAt(pos + got, buf, got, want - got)
            if (n <= 0) break
            got += n
        }
        return if (got == want) buf else buf.copyOf(got)
    }

    override fun close() = input.close()

    companion object {
        /** One bounded chunk; leave room for the negotiated 16 MiB format. */
        const val MAX_READ = 16 * 1024 * 1024

        fun open(resolver: ContentResolver, uri: Uri, declaredLength: ULong, checkSnapshot: () -> Unit = {}): SafByteSource =
            SafByteSource(PositionedInputs.open(resolver, uri), declaredLength, checkSnapshot)
    }
}

/** One open source; the core consumes it serially. */
internal interface PositionedInput : AutoCloseable {
    fun size(): Long
    fun readAt(pos: Long, buf: ByteArray, off: Int, len: Int): Int
}

internal fun isPosixRegularFileMode(mode: Int): Boolean =
    if (OsConstants.S_IFMT != 0) OsConstants.S_ISREG(mode)
    else (mode and 0xF000) == 0x8000

internal fun statRegularFileSize(mode: Int, size: Long): Long? =
    if (isPosixRegularFileMode(mode) && size >= 0L) size else null

/**
 * Counts an unknown-length stream and immediately verifies that a second open yields a live stream
 * with the same leading bytes, preventing one-shot pipes from uploading as 0-byte or truncated files.
 */
internal fun measureReopenableStream(open: () -> InputStream?): ULong {
    val prefix = ByteArray(64)
    var prefixLen = 0
    var total = 0L
    try {
        val first = try {
            open()
        } catch (e: SsyncError) {
            throw e
        } catch (_: Exception) {
            null
        } ?: throw SsyncError.Io("Upload source does not report its size")
        try {
            first.use { stream ->
                val buf = ByteArray(64 * 1024)
                try {
                    while (true) {
                        val n = stream.read(buf)
                        if (n < 0) break
                        if (prefixLen < prefix.size && n > 0) {
                            val take = minOf(prefix.size - prefixLen, n)
                            System.arraycopy(buf, 0, prefix, prefixLen, take)
                            prefixLen += take
                        }
                        total += n
                    }
                } finally {
                    buf.fill(0)
                }
            }
        } catch (e: SsyncError) {
            throw e
        } catch (_: Exception) {
            throw SsyncError.Io(RELINK_REQUIRED)
        }

        val second = try {
            open()
        } catch (e: SsyncError) {
            throw e
        } catch (_: Exception) {
            null
        } ?: throw SsyncError.Io(RELINK_REQUIRED)
        val probe = ByteArray(prefixLen)
        try {
            second.use { stream ->
                var got = 0
                while (got < prefixLen) {
                    val n = stream.read(probe, got, prefixLen - got)
                    if (n < 0) break
                    got += n
                }
                if (got < prefixLen) throw SsyncError.Io(RELINK_REQUIRED)
                for (i in 0 until prefixLen) {
                    if (probe[i] != prefix[i]) throw SsyncError.Io(SOURCE_CHANGED)
                }
            }
        } catch (e: SsyncError) {
            throw e
        } catch (_: Exception) {
            throw SsyncError.Io(RELINK_REQUIRED)
        } finally {
            probe.fill(0)
        }
        return total.toULong()
    } finally {
        prefix.fill(0)
    }
}

private val STATIC_FORBIDDEN_PREFIXES = listOf(
    "/data/data",
    "/data/user",
    "/data/user_de",
    "/data/misc",
    "/data/system",
    "/proc",
    "/sys",
    "/dev",
)

private val EXTERNAL_APP_SANDBOX_SEGMENTS = listOf(
    "/Android/data",
    "/Android/obb",
    "/Android/sandbox",
)

@Volatile
private var registeredAppSandboxDirs: List<java.io.File> = emptyList()

internal fun collectAppSandboxDirs(context: android.content.Context?): List<java.io.File> {
    if (context == null) return emptyList()
    return buildList {
        runCatching { context.applicationInfo?.dataDir?.let { add(java.io.File(it)) } }
        runCatching { context.dataDir?.let(::add) }
        runCatching { context.filesDir?.let(::add) }
        runCatching { context.cacheDir?.let(::add) }
        runCatching { context.codeCacheDir?.let(::add) }
        runCatching { context.noBackupFilesDir?.let(::add) }
        runCatching {
            val de = context.createDeviceProtectedStorageContext()
            de?.dataDir?.let(::add)
            de?.filesDir?.let(::add)
            de?.cacheDir?.let(::add)
        }
        runCatching { context.getExternalFilesDir(null)?.parentFile?.let(::add) }
        runCatching { context.externalCacheDir?.parentFile?.let(::add) }
        runCatching { context.obbDir?.let(::add) }
    }.distinct()
}

internal fun registerAppSandboxContext(context: android.content.Context?) {
    val dirs = collectAppSandboxDirs(context)
    if (dirs.isNotEmpty()) {
        registeredAppSandboxDirs = (registeredAppSandboxDirs + dirs).distinct()
    }
}

internal fun defaultExternalStorageRoots(): List<java.io.File> = buildList {
    runCatching { android.os.Environment.getExternalStorageDirectory()?.let(::add) }
    add(java.io.File("/storage"))
    add(java.io.File("/mnt/media_rw"))
}.distinct()

private fun pathMatchesPrefix(path: String, prefix: String): Boolean {
    val clean = prefix.trimEnd('/')
    if (clean.isEmpty()) return false
    return path == clean || path.startsWith("$clean/")
}

private fun hasExternalAppSandboxSegment(path: String): Boolean =
    EXTERNAL_APP_SANDBOX_SEGMENTS.any { seg ->
        path.endsWith(seg, ignoreCase = true) || path.contains("$seg/", ignoreCase = true)
    }

/**
 * Validates that [rawPath] points to a regular non-symlink file strictly under one of [allowedRoots],
 * has no symlinks along the path below that root, and is outside all private app/system sandboxes.
 */
internal fun resolveSafeExternalLocalFile(
    rawPath: String,
    allowedRoots: List<java.io.File> = defaultExternalStorageRoots(),
    extraForbiddenDirs: List<java.io.File> = registeredAppSandboxDirs,
): java.io.File? {
    if (rawPath.isBlank() || !rawPath.startsWith('/')) return null
    val rawFile = java.io.File(rawPath)
    val rawNio = try {
        rawFile.toPath()
    } catch (_: Exception) {
        return null
    }
    if (java.nio.file.Files.isSymbolicLink(rawNio)) return null
    val rawNorm = rawNio.toAbsolutePath().normalize().toString()
    if (STATIC_FORBIDDEN_PREFIXES.any { pathMatchesPrefix(rawNorm, it) }) return null
    if (hasExternalAppSandboxSegment(rawNorm)) return null

    val canonFile = try {
        rawFile.canonicalFile
    } catch (_: Exception) {
        return null
    }
    val canonPath = canonFile.path
    if (STATIC_FORBIDDEN_PREFIXES.any { pathMatchesPrefix(canonPath, it) }) return null
    if (hasExternalAppSandboxSegment(canonPath)) return null

    for (forbidden in extraForbiddenDirs) {
        val rawForbidden = runCatching { forbidden.toPath().toAbsolutePath().normalize().toString() }.getOrNull()
        if (rawForbidden != null && (pathMatchesPrefix(rawNorm, rawForbidden) || pathMatchesPrefix(canonPath, rawForbidden))) {
            return null
        }
        val canonForbidden = runCatching { forbidden.canonicalPath }.getOrNull()
        if (canonForbidden != null && (pathMatchesPrefix(rawNorm, canonForbidden) || pathMatchesPrefix(canonPath, canonForbidden))) {
            return null
        }
    }

    var matchedAllowedRoot = false
    for (allowedRoot in allowedRoots) {
        val canonRoot = try {
            allowedRoot.canonicalFile
        } catch (_: Exception) {
            continue
        }
        val canonRootPath = canonRoot.path.trimEnd('/')
        if (canonRootPath.isEmpty()) continue
        if (!canonPath.startsWith("$canonRootPath/")) continue

        if (canonRootPath == "/storage" || canonRootPath == "/mnt/media_rw") {
            val rel = canonPath.removePrefix("$canonRootPath/")
            val parts = rel.split('/').filter { it.isNotEmpty() }
            val validVolumeDepth = when {
                parts.isEmpty() -> false
                parts[0] == "self" -> false
                parts[0] == "emulated" -> parts.size >= 3
                else -> parts.size >= 2
            }
            if (!validVolumeDepth) continue
        }

        val rootNorm = runCatching { allowedRoot.toPath().toAbsolutePath().normalize() }.getOrNull()
        var cur: java.nio.file.Path? = rawNio.toAbsolutePath().normalize()
        var validChain = false
        while (cur != null) {
            val isSymlink = java.nio.file.Files.isSymbolicLink(cur)
            if (rootNorm != null && cur == rootNorm && !isSymlink) {
                validChain = true
                break
            }
            val curCanon = try {
                cur.toFile().canonicalFile
            } catch (_: Exception) {
                validChain = false
                break
            }
            val nestedUnderCanonRoot = cur.toString().startsWith("$canonRootPath/")
            if (curCanon == canonRoot && !nestedUnderCanonRoot) {
                // Top-level OS storage alias (e.g. /sdcard -> /storage/emulated/0).
                validChain = true
                break
            }
            if (isSymlink) {
                validChain = false
                break
            }
            if (curCanon == canonRoot) {
                validChain = true
                break
            }
            cur = cur.parent
        }
        if (validChain) {
            matchedAllowedRoot = true
            break
        }
    }
    if (!matchedAllowedRoot) return null
    if (!isLocalRegularFile(canonFile)) return null
    return canonFile
}

internal fun isAllowedExternalFileUri(
    uri: Uri,
    context: android.content.Context? = null,
    allowedRoots: List<java.io.File> = defaultExternalStorageRoots(),
): Boolean {
    registerAppSandboxContext(context)
    if (uri.scheme != ContentResolver.SCHEME_FILE) return false
    val auth = uri.authority
    if (!auth.isNullOrEmpty() && !auth.equals("localhost", ignoreCase = true)) return false
    val path = uri.path ?: return false
    val forbidden = (registeredAppSandboxDirs + collectAppSandboxDirs(context)).distinct()
    return resolveSafeExternalLocalFile(path, allowedRoots, forbidden) != null
}

internal fun isLocalRegularFile(file: java.io.File): Boolean {
    val nio = file.toPath()
    if (java.nio.file.Files.isSymbolicLink(nio)) return false
    return java.nio.file.Files.isRegularFile(nio) || (file.isFile && !file.isDirectory)
}

internal fun isLocalDirectory(file: java.io.File): Boolean {
    val nio = file.toPath()
    if (java.nio.file.Files.isSymbolicLink(nio)) return false
    return java.nio.file.Files.isDirectory(nio) || (file.isDirectory && !file.isFile)
}

internal fun localRegularFile(uri: Uri, context: android.content.Context? = null): java.io.File {
    registerAppSandboxContext(context)
    val auth = uri.authority
    if (!auth.isNullOrEmpty() && !auth.equals("localhost", ignoreCase = true)) {
        throw SsyncError.Io(RELINK_REQUIRED)
    }
    val path = uri.path ?: throw SsyncError.Io(RELINK_REQUIRED)
    val forbidden = (registeredAppSandboxDirs + collectAppSandboxDirs(context)).distinct()
    return resolveSafeExternalLocalFile(path, defaultExternalStorageRoots(), forbidden)
        ?: throw SsyncError.Io(RELINK_REQUIRED)
}

internal object PositionedInputs {
    fun open(resolver: ContentResolver, uri: Uri): PositionedInput {
        if (uri.scheme == ContentResolver.SCHEME_FILE) {
            val file = localRegularFile(uri)
            val pfd = try {
                ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY)
            } catch (e: java.io.FileNotFoundException) {
                throw e
            } catch (_: Exception) {
                throw SsyncError.Io(RELINK_REQUIRED)
            }
            return try {
                ChannelInput(ParcelFileDescriptor.AutoCloseInputStream(pfd).channel, 0L, file.length())
            } catch (e: Exception) {
                runCatching { pfd.close() }
                throw e
            }
        }
        val fd = try {
            resolver.openAssetFileDescriptor(uri, "r")
        } catch (e: SecurityException) {
            throw e
        } catch (_: Exception) {
            null
        }
        if (fd == null) {
            val fallbackStream = resolver.openInputStream(uri) ?: throw SsyncError.Io(RELINK_REQUIRED)
            return StreamInput(fallbackStream, -1L) {
                resolver.openInputStream(uri) ?: throw SsyncError.Io(RELINK_REQUIRED)
            }
        }
        try {
            val pfd = fd.parcelFileDescriptor
            val regular = try {
                val mode = Os.fstat(pfd.fileDescriptor).st_mode
                OsConstants.S_ISREG(mode) || OsConstants.S_ISBLK(mode)
            } catch (_: Exception) { false }
            val length = fd.declaredLength
            if (regular) {
                val channel = ParcelFileDescriptor.AutoCloseInputStream(pfd).channel
                return ChannelInput(channel, fd.startOffset, length)
            }
            return StreamInput(fd.createInputStream(), length) {
                val next = runCatching { resolver.openAssetFileDescriptor(uri, "r") }.getOrNull()
                if (next != null) {
                    try { next.createInputStream() }
                    catch (e: Exception) { runCatching { next.close() }; throw e }
                } else {
                    resolver.openInputStream(uri) ?: throw SsyncError.Io(RELINK_REQUIRED)
                }
            }
        } catch (e: Exception) {
            runCatching { fd.close() }
            throw e
        }
    }

    /** Positioned reads within the provider's declared slice, not the backing file as a whole. */
    internal class ChannelInput(
        private val channel: FileChannel,
        private val start: Long = 0L,
        private val length: Long = -1L,
    ) : PositionedInput {
        override fun size(): Long {
            val available = (channel.size() - start).coerceAtLeast(0L)
            return if (length < 0) available else minOf(length, available)
        }

        override fun readAt(pos: Long, buf: ByteArray, off: Int, len: Int): Int {
            val remaining = size() - pos
            if (len == 0) return 0
            if (remaining <= 0) return -1
            return channel.read(ByteBuffer.wrap(buf, off, minOf(len.toLong(), remaining).toInt()), start + pos)
        }
        override fun close() = channel.close()
    }

    /**
     * Forward-only stream for pipe-backed providers. Offsets at or after the current position
     * skip ahead on the same stream; a backward offset reopens. The driver reads chunks in
     * increasing order, so a normal run opens exactly one stream.
     */
    internal class StreamInput(initial: InputStream, private val knownSize: Long, private val reopen: () -> InputStream) : PositionedInput {
        private var stream = initial
        private var closed = false
        private var position = 0L
        private var observedEof = -1L
        override fun size(): Long = if (knownSize >= 0L) knownSize else observedEof
        override fun readAt(pos: Long, buf: ByteArray, off: Int, len: Int): Int {
            check(!closed)
            if (pos < position) {
                stream.close()
                stream = reopen()
                position = 0
                observedEof = -1L
            }
            val s = stream
            while (position < pos) {
                val skipped = s.skip(pos - position)
                if (skipped <= 0) {
                    val one = s.read()
                    if (one < 0) {
                        observedEof = position
                        return -1
                    }
                    position++
                } else position += skipped
            }
            var got = 0
            while (got < len) {
                val n = s.read(buf, off + got, len - got)
                if (n < 0) {
                    observedEof = position
                    break
                }
                got += n
                position += n
            }
            return if (got == 0 && len > 0) -1 else got
        }
        override fun close() {
            if (!closed) {
                closed = true
                stream.close()
            }
        }
    }
}
