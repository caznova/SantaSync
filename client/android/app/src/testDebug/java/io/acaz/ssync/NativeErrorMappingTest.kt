package io.acaz.ssync

import org.junit.Assert.*
import org.junit.Test
import uniffi.ssync_ffi.SsyncException

class NativeErrorMappingTest {
    @Test fun bothGeneratedInternalExceptionsMapToAnAppError() {
        val panics = listOf<Exception>(
            uniffi.ssync_ffi.InternalException("fixture core panic"),
            uniffi.ssync_android.InternalException("fixture android panic"),
        )
        for (panic in panics) {
            val err = assertThrows(SsyncError.Io::class.java) { mapNativeErrors<Unit> { throw panic } }
            assertEquals("Native vault call failed", err.message)
            assertSame(panic, err.cause)
        }
    }

    @Test fun typedErrorsStillMapAndValuesPassThrough() {
        assertThrows(SsyncError.NotConfigured::class.java) { mapNativeErrors<Unit> { throw SsyncException.NotConfigured() } }
        assertEquals(7, mapNativeErrors { 7 })
        assertThrows(java.nio.charset.MalformedInputException::class.java) {
            mapNativeErrors<Unit> { throw java.nio.charset.MalformedInputException(1) }
        }
    }
}
