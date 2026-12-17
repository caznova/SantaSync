package io.acaz.ssync

import java.io.File
import java.nio.file.Files

internal class MemorySessionKeyStore : SessionKeyStore {
    var stored: ByteArray? = null
    override fun save(key: ByteArray) { stored = key.copyOf() }
    override fun load(): ByteArray? = stored?.copyOf()
    override fun clear() { stored = null }
}

internal fun tmp(): File = Files.createTempDirectory("ssync-test").toFile()

internal fun fake(failure: (String) -> SsyncError? = { null }): FakeVault {
    val v = FakeVault(tmp(), tmp(), 0, failure)
    v.unlock_with_password(FakeVault.PASSWORD.also { v.configure("http://x", FakeVault.SERVER_TOKEN, "t") })
    return v
}

internal fun FakeVault.child(parent: String, name: String): Node =
    list_children(parent, SortKey.Name, false, 0u, 10000u).first { it.display_name == name }
