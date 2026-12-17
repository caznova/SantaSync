package io.acaz.ssync

import java.io.File
import java.io.FileInputStream
import java.nio.file.Files
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/** The host's `ByteSource` over a real file channel: positional, bounded, never whole-file. */
class SafByteSourceTest {
    private val payload: ByteArray = ByteArray(20 * 1024 * 1024 + 777) { (it * 31 + it / 251).toByte() }
    private val file: File = Files.createTempDirectory("saf-source").toFile().resolve("large.bin").apply { writeBytes(payload) }

    private fun open(declared: ULong = payload.size.toULong()): SafByteSource =
        SafByteSource(PositionedInputs.ChannelInput(FileInputStream(file).channel), declared)

    @Test fun readsArbitraryOffsetsInAnyOrderWithLongArithmetic() {
        open().use { src ->
            assertEquals(payload.size.toULong(), src.len())
            assertArrayEquals(payload.copyOfRange(0, 1_000_000), src.read(0uL, 1_000_000u))
            assertArrayEquals(payload.copyOfRange(payload.size - 123_456, payload.size), src.read((payload.size - 123_456).toULong(), 500_000u))
            assertArrayEquals(payload.copyOfRange(5_000_000, 5_000_000 + 4096), src.read(5_000_000uL, 4096u))
            // Backward and forward seeks, interleaved: each read lands on its own offset.
            assertArrayEquals(payload.copyOfRange(2_000_000, 2_000_000 + 10), src.read(2_000_000uL, 10u))
            assertArrayEquals(payload.copyOfRange(1_000_000, 1_000_000 + 10), src.read(1_000_000uL, 10u))
            // Beyond the end is an empty read, not an exception and not a wrap-around.
            assertEquals(0, src.read(payload.size.toULong() + 5uL, 16u).size)
            assertEquals(0, src.read(ULong.MAX_VALUE, 16u).size)
            assertEquals(0, src.read(0uL, 0u).size)
        }
    }

    @Test fun aHugeLengthIsCappedToOneBoundedBufferNotAllocated() {
        open().use { src ->
            val got = src.read(1_000_000uL, UInt.MAX_VALUE)
            assertEquals(SafByteSource.MAX_READ, got.size)
            assertArrayEquals(payload.copyOfRange(1_000_000, 1_000_000 + SafByteSource.MAX_READ), got)
        }
    }

    @Test fun aMultiGiBSizedSourceIsReadByOffsetWithoutNarrowing() {
        // A sparse file far beyond Int range: offsets are Long end to end.
        val big = Files.createTempDirectory("saf-big").toFile().resolve("sparse.bin")
        val marker = "Cedar-sparse-730a".toByteArray()
        val length = 6L shl 30
        val at = length - marker.size - 1_000_003L
        java.io.RandomAccessFile(big, "rw").use { raf ->
            raf.setLength(length)
            raf.seek(at)
            raf.write(marker)
        }
        try {
            SafByteSource(PositionedInputs.ChannelInput(FileInputStream(big).channel), length.toULong()).use { src ->
                assertEquals(length.toULong(), src.len())
                assertArrayEquals(marker, src.read(at.toULong(), marker.size.toUInt()))
                // Each requested range is bounded and the offset remains correct above Int.MAX_VALUE.
                val chunk = src.read((length - 4096).toULong(), 4096u)
                assertEquals(4096, chunk.size)
                assertTrue(chunk.all { it == 0.toByte() })
            }
        } finally {
            big.delete()
        }
    }

    @Test fun chunkedSequentialReadsReassembleTheWholeFile() {
        open().use { src ->
            val out = java.io.ByteArrayOutputStream()
            var offset = 0uL
            while (true) {
                val chunk = src.read(offset, 4u shl 20)
                if (chunk.isEmpty()) break
                out.write(chunk)
                offset += chunk.size.toULong()
            }
            assertArrayEquals(payload, out.toByteArray())
        }
    }

    @Test fun assetReadsNeverEscapeTheDeclaredSlice() {
        SafByteSource(PositionedInputs.ChannelInput(FileInputStream(file).channel, start = 123L, length = 307L), 307uL).use { src ->
            assertEquals(307uL, src.len())
            assertArrayEquals(payload.copyOfRange(123, 430), src.read(0uL, 1000u))
            assertArrayEquals(payload.copyOfRange(420, 430), src.read(297uL, 500u))
            assertEquals(0, src.read(307uL, 1u).size)
        }
    }

    @Test fun pipeKeepsAForwardStreamAndReopensForBackwardOffsets() {
        var reopens = 0
        SafByteSource(PositionedInputs.StreamInput(payload.inputStream(), -1L) {
            reopens++
            payload.inputStream()
        }, payload.size.toULong()).use { src ->
            assertArrayEquals(payload.copyOfRange(100, 300), src.read(100uL, 200u))
            assertArrayEquals(payload.copyOfRange(2000, 2400), src.read(2000uL, 400u))
            assertEquals(0, reopens)
            assertArrayEquals(payload.copyOfRange(200, 700), src.read(200uL, 500u))
            assertEquals(1, reopens)
        }
    }

    @Test fun declaredLengthIsUsedOnlyWhenTheChannelReportsNone() {
        val src = SafByteSource(object : PositionedInput {
            override fun size() = -1L
            override fun readAt(pos: Long, buf: ByteArray, off: Int, len: Int): Int { buf[off] = 1; return if (pos == 0L) 1 else -1 }
            override fun close() = Unit
        }, 42uL)
        assertEquals(42uL, src.len())
        assertEquals(1, src.read(0uL, 100u).size)
        assertEquals(0, src.read(1uL, 100u).size)
        src.close()
        assertTrue(true)
    }
}
