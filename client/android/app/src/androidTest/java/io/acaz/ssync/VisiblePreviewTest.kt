package io.acaz.ssync

import android.graphics.Bitmap
import android.graphics.Color
import androidx.compose.ui.test.hasContentDescription
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.junit4.v2.createEmptyComposeRule
import androidx.test.core.app.ActivityScenario
import androidx.test.platform.app.InstrumentationRegistry
import coil3.ImageLoader
import coil3.SingletonImageLoader
import coil3.decode.DataSource
import coil3.decode.ImageSource
import coil3.fetch.Fetcher
import coil3.fetch.SourceFetchResult
import coil3.request.Options
import java.io.ByteArrayOutputStream
import java.util.concurrent.atomic.AtomicBoolean
import okio.Buffer
import okio.FileSystem
import org.junit.Rule
import org.junit.Test

class VisiblePreviewTest {
    @get:Rule val ui = createEmptyComposeRule()

    @OptIn(coil3.annotation.DelicateCoilApi::class)
    @Test fun visibleThumbnailFollowsReplacement() {
        val app = InstrumentationRegistry.getInstrumentation().targetContext.applicationContext as VaultApp
        check(app.gate.resolve() == VaultState.Unlocked)
        val index = app.readers.index
        val id = index.search(DeviceTest.COLD, 0u, 1u).single().id
        fun jpeg(color: Int) = ByteArrayOutputStream().use { output ->
            Bitmap.createBitmap(32, 32, Bitmap.Config.ARGB_8888).apply {
                eraseColor(color); check(compress(Bitmap.CompressFormat.JPEG, 90, output)); recycle()
            }
            output.toByteArray()
        }
        val first = jpeg(Color.RED); val second = jpeg(Color.BLUE)
        val changed = AtomicBoolean(); val fetchedNew = AtomicBoolean()
        val original = SingletonImageLoader.get(app)
        // Control only the JPEG payload for this one id; ordinary browser, Coil painter and sync.
        val loader = ImageLoader.Builder(app).memoryCache(null).diskCache(null).components {
            add(object : Fetcher.Factory<WindowImage> {
                override fun create(data: WindowImage, options: Options, imageLoader: ImageLoader): Fetcher? =
                    if (data.image.id != id || data.image.full) null else Fetcher {
                        val bytes = if (changed.get()) second.also { fetchedNew.set(true) } else first
                        SourceFetchResult(ImageSource(Buffer().write(bytes), FileSystem.SYSTEM), "image/jpeg", DataSource.DISK)
                    }
            })
            add(VaultImageFetcher.Factory())
        }.build()
        SingletonImageLoader.setUnsafe(loader)
        try {
            ActivityScenario.launch(MainActivity::class.java).use {
                val row = hasText(DeviceTest.COLD) and hasContentDescription(app.getString(R.string.thumbnail))
                ui.waitUntil(90_000) { ui.onAllNodes(row).fetchSemanticsNodes().isNotEmpty() }
                changed.set(true)
                index.sync_now()
                ui.waitUntil("visible row never requested its replacement JPEG", 30_000) { fetchedNew.get() }
            }
        } finally { SingletonImageLoader.setUnsafe(original); loader.shutdown() }
    }
}
