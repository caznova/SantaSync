package io.acaz.ssync

import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.ssync_android.NativeSecret
import uniffi.ssync_ffi.SsyncException

class NativeSecretBindingDeviceTest {
    @Test
    fun scalarWordsRoundTripWithLittleEndianPartialTail() {
        NativeSecret.withCapacity(0u).use { secret ->
            try {
                assertEquals(0u, secret.byteLen())
                assertThrows(SsyncException.InvalidArgument::class.java) { secret.readWord(0u) }

                secret.pushWord(0xFE_DC_BA_98_76_54_00_10uL, 8u)
                secret.pushWord(0xFF_EE_DD_CC_BB_80_00_A5uL, 3u)
                assertEquals(11u, secret.byteLen())
                assertEquals(0xFE_DC_BA_98_76_54_00_10uL, secret.readWord(0u))
                assertEquals(0x00_A5_FE_DC_BA_98_76_54uL, secret.readWord(2u))
                assertEquals(0x80_00_A5uL, secret.readWord(8u))
                assertEquals(0x80uL, secret.readWord(10u))
                assertThrows(SsyncException.InvalidArgument::class.java) { secret.readWord(11u) }
                assertThrows(SsyncException.InvalidArgument::class.java) { secret.readWord(UInt.MAX_VALUE) }
            } finally {
                secret.wipe()
            }
        }
    }

    @Test
    fun nativeWipeLocksHandleAndCloseRetiresBinding() {
        assertThrows(SsyncException.InvalidArgument::class.java) {
            NativeSecret.withCapacity(0x8000_0000u).close()
        }
        val secret = NativeSecret.withCapacity(1u)
        secret.use {
            try {
                secret.pushWord(0x42uL, 1u)
                assertThrows(SsyncException.InvalidArgument::class.java) { secret.pushWord(0uL, 0u) }
                assertThrows(SsyncException.InvalidArgument::class.java) { secret.pushWord(0uL, 9u) }
                assertEquals(1u, secret.byteLen())
                assertEquals(0x42uL, secret.readWord(0u))
            } finally {
                secret.wipe()
            }
            secret.wipe()
            assertThrows(SsyncException.Locked::class.java) { secret.byteLen() }
            assertThrows(SsyncException.Locked::class.java) { secret.readWord(0u) }
            assertThrows(SsyncException.Locked::class.java) { secret.pushWord(0uL, 1u) }
        }
        secret.close()
        assertTrue(secret.uniffiIsDestroyed)
        assertThrows(IllegalStateException::class.java) { secret.byteLen() }
    }
}
