package io.acaz.ssync

internal object VaultFactory {
    fun open(data_dir: String, cache_dir: String): SsyncVault = RealVault(data_dir, cache_dir)
}
