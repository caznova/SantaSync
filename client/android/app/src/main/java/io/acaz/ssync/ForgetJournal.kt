package io.acaz.ssync

import java.io.File
import java.io.IOException
import java.nio.file.Files
import java.nio.file.StandardCopyOption
import java.security.MessageDigest

/** A confirmed command, not a guess based on the absence of a database. No vault data,
 * notification labels or tags on disk. An empty plan is still a confirmed Forget. */
internal class ForgetJournal(dir: File) {
    private val plan = dir.resolve("forget-pending").toPath()
    private val staging = dir.resolve("forget-staging")
    fun pending() = !Files.notExists(plan)

    fun record(notices: Set<NoticeKey>) = io {
        staging.outputStream().use { out ->
            for (key in notices) out.write((key.fingerprint() + "\n").toByteArray(Charsets.US_ASCII))
            out.fd.sync()
        }
        Files.move(staging.toPath(), plan, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING)
        Unit
    }

    fun approved(): Set<String> = io { Files.readAllLines(plan, Charsets.US_ASCII).toSet() }
    fun finish() = io { Files.deleteIfExists(plan); Unit }

    private inline fun <T> io(action: () -> T): T = try { action() }
    catch (_: IOException) { throw SsyncError.Io("Could not record or finish Forget") }
}

internal fun NoticeKey.fingerprint(): String {
    // Prefix both fixed-width integers and distinguish null from every tag, including "".
    val bytes = java.nio.ByteBuffer.allocate(13).putInt(id).putLong(posted).put(if (tag == null) 0 else 1).array()
    val digest = MessageDigest.getInstance("SHA-256")
    digest.update(bytes)
    return android.util.Base64.encodeToString(digest.digest(tag.orEmpty().toByteArray(Charsets.UTF_8)), android.util.Base64.NO_WRAP)
}
