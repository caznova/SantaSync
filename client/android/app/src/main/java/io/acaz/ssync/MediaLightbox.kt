package io.acaz.ssync

import android.graphics.Bitmap
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext

/** Bounded text preview: the first 1 MiB only, decoded leniently as UTF-8. */
const val TEXT_PREVIEW_BYTES = 1024 * 1024

internal fun decodePreview(bytes: ByteArray, truncated: Boolean): String {
    val decoder = Charsets.UTF_8.newDecoder()
        .onMalformedInput(java.nio.charset.CodingErrorAction.REPLACE)
        .onUnmappableCharacter(java.nio.charset.CodingErrorAction.REPLACE)
    return decoder.decode(java.nio.ByteBuffer.wrap(bytes)).toString() + if (truncated) "\n…" else ""
}

/** Monospace text viewer over a bounded in-memory read; nothing is written to disk. */
@Composable
fun TextPage(vault: SsyncVault, n: Node) {
    var text by remember(n.id) { mutableStateOf<String?>(null) }
    var failure by remember(n.id) { mutableStateOf<Int?>(null) }
    LaunchedEffect(n.id) {
        try {
            text = withContext(Dispatchers.IO) {
                val len = minOf(n.size.toLong(), TEXT_PREVIEW_BYTES.toLong()).toInt()
                val bytes = if (len == 0) ByteArray(0) else vault.read_file(n.id, 0u, len.toUInt())
                try { decodePreview(bytes, n.size.toLong() > len) } finally { bytes.fill(0) }
            }
        } catch (e: SsyncError) { failure = mediaError(e) }
    }
    Box(Modifier.fillMaxSize().background(MaterialTheme.colorScheme.surface).padding(top = 56.dp, bottom = 56.dp)) {
        when {
            failure != null -> Text(stringResource(failure!!), Modifier.align(Alignment.Center))
            text == null -> CircularProgressIndicator(Modifier.align(Alignment.Center))
            else -> Text(text!!, Modifier.fillMaxSize().verticalScroll(rememberScrollState()).horizontalScroll(rememberScrollState()).padding(12.dp),
                fontFamily = FontFamily.Monospace, fontSize = 13.sp, softWrap = false)
        }
    }
}

/** PDF pages rendered from an in-memory proxy descriptor ([PdfDocumentHolder]); zero temp files. */
@Composable
fun PdfPage(vault: SsyncVault, n: Node) {
    val context = LocalContext.current
    var holder by remember(n.id) { mutableStateOf<PdfDocumentHolder?>(null) }
    var failure by remember(n.id) { mutableStateOf<Int?>(null) }
    val renderLock = remember(n.id) { Mutex() }
    LaunchedEffect(n.id) {
        try {
            holder = withContext(Dispatchers.IO) {
                val reader = vault.open_file(n.id)
                try { PdfDocumentHolder(context.applicationContext, reader) } catch (e: Exception) { runCatching { reader.close() }; throw e }
            }
        } catch (e: SsyncError) { failure = mediaError(e) }
        catch (_: Exception) { failure = R.string.media_failed }
    }
    DisposableEffect(n.id) { onDispose { holder?.close(); holder = null } }
    Box(Modifier.fillMaxSize().background(Color.DarkGray)) {
        val doc = holder
        when {
            failure != null -> Text(stringResource(failure!!), Modifier.align(Alignment.Center), color = Color.White)
            doc == null -> CircularProgressIndicator(Modifier.align(Alignment.Center))
            else -> LazyColumn(Modifier.fillMaxSize().padding(top = 56.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                items(doc.pageCount) { index -> PdfPageImage(doc, index, renderLock) }
            }
        }
    }
}

@Composable
private fun PdfPageImage(doc: PdfDocumentHolder, index: Int, lock: Mutex) {
    var bitmap by remember(doc, index) { mutableStateOf<Bitmap?>(null) }
    var ratio by remember(doc, index) { mutableStateOf(0.707f) }
    LaunchedEffect(doc, index) {
        bitmap = try {
            withContext(Dispatchers.IO) {
                // PdfRenderer allows one open page at a time.
                lock.withLock {
                    doc.openPage(index).use { page ->
                        ratio = page.width.toFloat() / page.height.coerceAtLeast(1)
                        // Keep each page within ~8 MiB of ARGB pixels.
                        val scale = minOf(2f, kotlin.math.sqrt(2_000_000f / (page.width * page.height).coerceAtLeast(1)))
                        val bmp = Bitmap.createBitmap((page.width * scale).toInt().coerceAtLeast(1), (page.height * scale).toInt().coerceAtLeast(1), Bitmap.Config.ARGB_8888)
                        bmp.eraseColor(android.graphics.Color.WHITE)
                        page.render(bmp, null, null, android.graphics.pdf.PdfRenderer.Page.RENDER_MODE_FOR_DISPLAY)
                        bmp
                    }
                }
            }
        } catch (_: Exception) { null }
    }
    DisposableEffect(doc, index) { onDispose { bitmap?.recycle(); bitmap = null } }
    Box(Modifier.fillMaxWidth().aspectRatio(ratio).background(Color.White), contentAlignment = Alignment.Center) {
        bitmap?.let { Image(it.asImageBitmap(), null, Modifier.fillMaxSize(), contentScale = ContentScale.Fit) }
            ?: CircularProgressIndicator()
    }
}

/** Audio: the shared Media3 player with an artwork-free placeholder. */
@Composable
fun AudioPlaceholder(n: Node) {
    Column(Modifier.fillMaxWidth().padding(24.dp), horizontalAlignment = Alignment.CenterHorizontally) {
        Text("♪", color = Color.White, style = MaterialTheme.typography.displayLarge)
        Text(n.display_name, color = Color.White, style = MaterialTheme.typography.titleMedium)
        if (n.duration_ms > 0u) Text(formatDuration(n.duration_ms.toLong()), color = Color.White)
    }
}
