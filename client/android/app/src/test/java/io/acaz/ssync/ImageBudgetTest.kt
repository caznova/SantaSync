package io.acaz.ssync

import org.junit.Assert.*
import org.junit.Test
import java.io.ByteArrayOutputStream

class ImageBudgetTest {
    private fun jpeg(profile: Int, w: Int, h: Int, metadata: Int = 0) = ByteArrayOutputStream().apply {
        write(byteArrayOf(-1, -40))
        repeat(metadata) { write(byteArrayOf(-1,-31,-1,-1)); write(ByteArray(65533)) }
        write(byteArrayOf(-1,profile.toByte(),0,17,8,(h shr 8).toByte(),h.toByte(),(w shr 8).toByte(),w.toByte(),3,1,17,0,2,17,1,3,17,1))
    }.toByteArray()

    @Test fun budgetUsesRealFrameDimensionsAndJpegProfile() {
        assertNotNull(ImageBudget.plan(jpeg(0xc0, 1600, 1200, 5)))
        assertNull(ImageBudget.plan(jpeg(0xc2, 12000, 9000)))
        assertNull(ImageBudget.plan(jpeg(0xc0, 65000, 65000)))
        assertNull(ImageBudget.plan(jpeg(0xc3, 32, 32)))
    }
    @Test fun animatedAndUncostedContainersFallBackWithoutAPlatformProbe() {
        for (header in listOf("GIF89a", "....ftypheic", "RIFF....WEBPVP8X....\u0002")) {
            assertNull(ImageBudget.plan(header.toByteArray() + ByteArray(100)))
        }
    }
}
