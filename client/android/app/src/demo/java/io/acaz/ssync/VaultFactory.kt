package io.acaz.ssync

import java.io.File

internal object VaultFactory {
    fun open(data_dir: String, cache_dir: String): SsyncVault =
        FakeVault(File(data_dir), File(cache_dir), latencyMs = 18)
}
