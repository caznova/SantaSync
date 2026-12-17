package io.acaz.ssync

/** Binds the scalar-word transport contract to the generated `NativeSecret` FFI object. */
internal class FfiSecretHandle private constructor(
    val native: uniffi.ssync_android.NativeSecret,
) : ReleasingSecretHandle() {
    companion object {
        fun withCapacity(capacity: Int): FfiSecretHandle =
            FfiSecretHandle(uniffi.ssync_android.NativeSecret.withCapacity(capacity.toUInt()))

        fun of(native: uniffi.ssync_android.NativeSecret): FfiSecretHandle = FfiSecretHandle(native)
    }

    override fun pushWord(word: ULong, byteCount: UByte) = native.pushWord(word, byteCount)
    override fun byteLen(): UInt = native.byteLen()
    override fun readWord(offset: UInt): ULong = native.readWord(offset)
    override fun wipeNative() = native.wipe()
    override fun release() = native.close()
}
