package io.acaz.ssync

import android.graphics.Bitmap
import android.graphics.Color
import android.graphics.Gainmap
import android.os.Build
import androidx.test.platform.app.InstrumentationRegistry
import coil3.BitmapImage
import coil3.fetch.ImageFetchResult
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Test
import java.io.ByteArrayOutputStream

class HdrBudgetReviewTest {
    /** Test the documented baseline JPEG estimate with the platform's own JPEG/R encoder. The
     * returned bitmap bytes alone are a lower bound, independent of undocumented codec scratch. */
    @Test fun retainedJpegOutputFitsTheAdmissionEstimate() {
        assumeTrue(Build.VERSION.SDK_INT >= 34)
        val primary = Bitmap.createBitmap(64, 64, Bitmap.Config.ARGB_8888)
        val auxiliary = Bitmap.createBitmap(1600, 1024, Bitmap.Config.ARGB_8888)
        val jpeg = try {
            primary.eraseColor(Color.GRAY)
            auxiliary.eraseColor(Color.rgb(180, 120, 70))
            primary.gainmap = Gainmap(auxiliary).apply { setRatioMax(2f, 2f, 2f) }
            ByteArrayOutputStream().use { out ->
                assertTrue(primary.compress(Bitmap.CompressFormat.JPEG, 90, out))
                out.toByteArray()
            }
        } finally { primary.recycle(); auxiliary.recycle() }

        val app = InstrumentationRegistry.getInstrumentation().targetContext.applicationContext as VaultApp
        val v = object : SsyncVault by app.vault {
            override fun open_file(id: String) = object : FileReader {
                private var offset = 0
                override fun size() = jpeg.size.toULong()
                override fun read_next(len: UInt) = jpeg.copyOfRange(offset, minOf(jpeg.size, offset + len.toInt()))
                    .also { offset += it.size }
                override fun read(offset: ULong, len: UInt): ByteArray = error("expected sequential verification")
                override fun close() = Unit
            }
        }
        val result = try { runBlocking { VaultImageFetcher(v, VaultImage("fixture", true)).fetch() } }
        catch (_: PreviewOnly) { return } // Not admitting this container is also safe.
        val output = ((result as ImageFetchResult).image as BitmapImage).bitmap
        val extra = output.gainmap?.gainmapContents
        try {
            val retained = output.allocationByteCount.toLong() + (extra?.allocationByteCount ?: 0)
            InstrumentationRegistry.getInstrumentation().sendStatus(2, android.os.Bundle().apply {
                putLong("hdrRetainedBytes", retained); putInt("hdrAuxBytes", extra?.allocationByteCount ?: 0)
            })
            val estimate = 4 * MIB + 3L * jpeg.size + 16L * 64 * 64
            assertTrue("encoded=${jpeg.size}, primary=${output.width}x${output.height}, " +
                "auxiliary=${extra?.width}x${extra?.height}, retained=$retained > estimate=$estimate", retained <= estimate)
        } finally { output.recycle(); extra?.recycle() }
    }
}
