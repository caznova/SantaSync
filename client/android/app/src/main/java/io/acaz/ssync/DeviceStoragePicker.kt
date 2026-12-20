package io.acaz.ssync

import android.Manifest
import android.app.Activity
import android.content.ContentUris
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.BitmapFactory
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.MediaStore
import android.provider.Settings
import android.util.Size
import android.webkit.MimeTypeMap
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.OpenInNew
import androidx.compose.material.icons.rounded.Description
import androidx.compose.material.icons.rounded.Folder
import androidx.compose.material.icons.rounded.Image
import androidx.compose.material.icons.rounded.Movie
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TriStateCheckbox
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.state.ToggleableState
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import java.io.File
import java.net.URLConnection
import java.nio.file.Files
import java.time.Instant
import java.time.LocalDate
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.util.Locale
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

private val KNOWN_MIME_BY_EXT = mapOf(
    "jpg" to "image/jpeg",
    "jpeg" to "image/jpeg",
    "png" to "image/png",
    "webp" to "image/webp",
    "gif" to "image/gif",
    "bmp" to "image/bmp",
    "heic" to "image/heic",
    "heif" to "image/heif",
    "avif" to "image/avif",
    "dng" to "image/x-adobe-dng",
    "mp4" to "video/mp4",
    "mov" to "video/quicktime",
    "m4v" to "video/x-m4v",
    "mkv" to "video/x-matroska",
    "webm" to "video/webm",
    "3gp" to "video/3gpp",
    "mp3" to "audio/mpeg",
    "m4a" to "audio/mp4",
    "wav" to "audio/wav",
    "flac" to "audio/flac",
    "ogg" to "audio/ogg",
    "opus" to "audio/ogg",
    "pdf" to "application/pdf",
    "txt" to "text/plain",
    "md" to "text/markdown",
    "json" to "application/json",
    "csv" to "text/csv",
    "zip" to "application/zip",
)

private val KNOWN_EXT_BY_MIME = mapOf(
    "image/jpeg" to "jpg",
    "image/png" to "png",
    "image/webp" to "webp",
    "image/gif" to "gif",
    "image/heic" to "heic",
    "image/heif" to "heif",
    "image/avif" to "avif",
    "video/mp4" to "mp4",
    "video/quicktime" to "mov",
    "video/x-matroska" to "mkv",
    "video/webm" to "webm",
    "audio/mpeg" to "mp3",
    "audio/mp4" to "m4a",
    "application/pdf" to "pdf",
    "text/plain" to "txt",
    "application/zip" to "zip",
)

private val PREVIEWABLE_IMAGE_EXTS = setOf("jpg", "jpeg", "png", "webp", "gif", "bmp", "heic", "heif")
private val VIDEO_FILE_EXTS = setOf("mp4", "mov", "m4v", "mkv", "webm", "avi", "3gp")
private val QUICK_FOLDERS = listOf("DCIM", "Pictures", "Download", "Documents", "Movies")

internal data class DayBucket<T>(
    val dayKey: String,
    val date: LocalDate?,
    val items: List<T>,
    val totalBytes: Long,
)

internal fun <T> groupItemsByDay(
    items: List<T>,
    timestampMs: (T) -> Long,
    sizeBytes: (T) -> Long,
    name: (T) -> String,
    zone: ZoneId = ZoneId.systemDefault(),
): List<DayBucket<T>> {
    if (items.isEmpty()) return emptyList()
    val sorted = items.sortedWith(
        compareByDescending<T> { timestampMs(it).coerceAtLeast(0L) }
            .thenBy(String.CASE_INSENSITIVE_ORDER) { name(it) },
    )
    val grouped = LinkedHashMap<LocalDate?, MutableList<T>>()
    for (item in sorted) {
        val ts = timestampMs(item)
        val day = if (ts > 0L) Instant.ofEpochMilli(ts).atZone(zone).toLocalDate() else null
        grouped.getOrPut(day) { ArrayList() }.add(item)
    }
    return grouped.entries.map { (day, bucketItems) ->
        DayBucket(
            dayKey = day?.toString() ?: "unknown",
            date = day,
            items = bucketItems,
            totalBytes = bucketItems.sumOf { sizeBytes(it).coerceAtLeast(0L) },
        )
    }
}

internal fun <K, V> toggleDaySelection(
    current: Map<K, V>,
    dayItems: List<Pair<K, V>>,
): Map<K, V> {
    if (dayItems.isEmpty()) return current
    val allSelected = dayItems.all { (k, _) -> k in current }
    return if (allSelected) {
        current - dayItems.map { it.first }.toSet()
    } else {
        current + dayItems
    }
}

internal fun formatDayDateShort(date: LocalDate, locale: Locale = Locale.getDefault()): String =
    DateTimeFormatter.ofPattern("d MMM yyyy", locale).format(date)

internal fun formatDayDateFull(date: LocalDate, locale: Locale = Locale.getDefault()): String =
    DateTimeFormatter.ofPattern("EEE d MMM yyyy", locale).format(date)

internal fun formatTimeOfDay(timestampMs: Long, zone: ZoneId = ZoneId.systemDefault()): String {
    if (timestampMs <= 0L) return ""
    return DateTimeFormatter.ofPattern("HH:mm", Locale.ROOT)
        .format(Instant.ofEpochMilli(timestampMs).atZone(zone))
}

internal fun guessMimeType(fileName: String): String {
    val ext = fileName.substringAfterLast('.', "").lowercase(Locale.ROOT)
    if (ext.isNotEmpty()) {
        KNOWN_MIME_BY_EXT[ext]?.let { return it }
        runCatching { MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext) }
            .getOrNull()?.takeIf { it.isNotBlank() }?.let { return it }
    }
    return runCatching { URLConnection.guessContentTypeFromName(fileName) }
        .getOrNull()?.takeIf { it.isNotBlank() } ?: "application/octet-stream"
}

internal fun extensionForMime(mime: String): String? {
    val clean = mime.substringBefore(';').trim().lowercase(Locale.ROOT)
    if (clean.isEmpty() || clean == "application/octet-stream" || clean == "*/*") return null
    KNOWN_EXT_BY_MIME[clean]?.let { return it }
    return runCatching { MimeTypeMap.getSingleton().getExtensionFromMimeType(clean) }
        .getOrNull()?.takeIf { it.isNotBlank() }
}

internal fun hasDirectStoragePermission(context: Context?): Boolean =
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
        runCatching { Environment.isExternalStorageManager() }.getOrDefault(false)
    } else {
        context != null && ContextCompat.checkSelfPermission(
            context,
            Manifest.permission.READ_EXTERNAL_STORAGE,
        ) == PackageManager.PERMISSION_GRANTED
    }

internal fun hasMediaReadPermission(context: Context?): Boolean {
    if (context == null) return false
    if (hasDirectStoragePermission(context)) return true
    return when {
        Build.VERSION.SDK_INT >= 34 ->
            ContextCompat.checkSelfPermission(context, Manifest.permission.READ_MEDIA_IMAGES) == PackageManager.PERMISSION_GRANTED ||
                ContextCompat.checkSelfPermission(context, Manifest.permission.READ_MEDIA_VIDEO) == PackageManager.PERMISSION_GRANTED ||
                ContextCompat.checkSelfPermission(context, Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED) == PackageManager.PERMISSION_GRANTED
        Build.VERSION.SDK_INT >= 33 ->
            ContextCompat.checkSelfPermission(context, Manifest.permission.READ_MEDIA_IMAGES) == PackageManager.PERMISSION_GRANTED ||
                ContextCompat.checkSelfPermission(context, Manifest.permission.READ_MEDIA_VIDEO) == PackageManager.PERMISSION_GRANTED
        else ->
            ContextCompat.checkSelfPermission(context, Manifest.permission.READ_EXTERNAL_STORAGE) == PackageManager.PERMISSION_GRANTED
    }
}

internal fun isPartialMediaVisualGrant(
    sdkInt: Int,
    hasAllFiles: Boolean,
    imagesGranted: Boolean,
    videoGranted: Boolean,
    visualUserSelectedGranted: Boolean,
): Boolean = sdkInt >= 34 && !hasAllFiles && !imagesGranted && !videoGranted && visualUserSelectedGranted

internal fun hasPartialMediaReadPermission(context: Context?): Boolean {
    if (context == null || Build.VERSION.SDK_INT < 34) return false
    return isPartialMediaVisualGrant(
        sdkInt = Build.VERSION.SDK_INT,
        hasAllFiles = hasDirectStoragePermission(context),
        imagesGranted = ContextCompat.checkSelfPermission(context, Manifest.permission.READ_MEDIA_IMAGES) == PackageManager.PERMISSION_GRANTED,
        videoGranted = ContextCompat.checkSelfPermission(context, Manifest.permission.READ_MEDIA_VIDEO) == PackageManager.PERMISSION_GRANTED,
        visualUserSelectedGranted = ContextCompat.checkSelfPermission(context, Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED) == PackageManager.PERMISSION_GRANTED,
    )
}

internal fun mediaRuntimePermissions(): Array<String> = when {
    Build.VERSION.SDK_INT >= 34 -> arrayOf(
        Manifest.permission.READ_MEDIA_IMAGES,
        Manifest.permission.READ_MEDIA_VIDEO,
        Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED,
    )
    Build.VERSION.SDK_INT >= 33 -> arrayOf(
        Manifest.permission.READ_MEDIA_IMAGES,
        Manifest.permission.READ_MEDIA_VIDEO,
    )
    else -> arrayOf(Manifest.permission.READ_EXTERNAL_STORAGE)
}

internal fun allFilesAccessIntents(packageName: String): List<Intent> =
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
        listOf(
            Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION, Uri.parse("package:$packageName")),
            Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION),
        )
    } else {
        listOf(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.parse("package:$packageName")))
    }

/**
 * Explicit app chooser over [Intent.ACTION_GET_CONTENT] (distinct from `ACTION_OPEN_DOCUMENT`),
 * allowing selection through profile-local apps such as Samsung Gallery or Samsung My Files inside
 * Secure Folder without going through Android's `DocumentsUI`.
 */
internal fun appContentChooserIntent(title: String): Intent {
    val base = Intent(Intent.ACTION_GET_CONTENT).apply {
        type = "*/*"
        addCategory(Intent.CATEGORY_OPENABLE)
        putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
        addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
    }
    return Intent.createChooser(base, title)
}

internal fun extractPickedUris(data: Intent?): List<Uri> {
    if (data == null) return emptyList()
    val out = ArrayList<Uri>()
    data.data?.let(out::add)
    val clip = data.clipData
    if (clip != null) {
        for (i in 0 until clip.itemCount) {
            clip.getItemAt(i)?.uri?.let(out::add)
        }
    }
    return out.distinct()
}

internal fun describeLocalRegularFile(file: File, relativePath: String): TransferManager.UploadFile {
    if (!isLocalRegularFile(file)) {
        throw SsyncError.Io(RELINK_REQUIRED)
    }
    return TransferManager.UploadFile(
        uri = Uri.fromFile(file),
        relativePath = relativePath,
        size = file.length().coerceAtLeast(0L).toULong(),
        mime = guessMimeType(file.name),
        lastModified = file.lastModified().takeIf { it > 0L },
    )
}

/**
 * [ChildSource] adapter over a local directory for [SourceTreeWalk]. Skips hidden dotfiles
 * (`.thumbnails`, `.trashed-*`), symlinks, and non-regular entries so directory traversal stays
 * strictly within the selected profile storage tree without aborting valid siblings.
 */
internal class LocalFileChildSource(private val root: File) : ChildSource {
    override fun listChildren(parentDocumentId: String): ChildListing? {
        val dir = if (parentDocumentId == ".") root else File(root, parentDocumentId)
        if (!isLocalDirectory(dir)) return null
        val children = dir.listFiles() ?: return null
        val filtered = children.filter { child ->
            !child.name.startsWith(".") &&
                !Files.isSymbolicLink(child.toPath()) &&
                (isLocalDirectory(child) || isLocalRegularFile(child))
        }
        val sorted = filtered.sortedWith(
            compareBy<File> { !it.isDirectory }.thenBy(String.CASE_INSENSITIVE_ORDER) { it.name },
        )
        return object : ChildListing {
            private var index = 0
            override fun next(): ChildRow? {
                while (index < sorted.size) {
                    val child = sorted[index++]
                    if (child.name.startsWith(".") || Files.isSymbolicLink(child.toPath())) continue
                    val isDir = isLocalDirectory(child)
                    if (!isDir && !isLocalRegularFile(child)) continue
                    val relId = if (parentDocumentId == ".") child.name else "$parentDocumentId/${child.name}"
                    return ChildRow(
                        documentId = relId,
                        displayName = child.name,
                        mime = if (isDir) SOURCE_MIME_TYPE_DIR else guessMimeType(child.name),
                        size = if (isDir) null else child.length().coerceAtLeast(0L).toULong(),
                        lastModified = child.lastModified().takeIf { it > 0L },
                    )
                }
                return null
            }
            override fun close() = Unit
        }
    }
}

/**
 * Lazy, bounded walk over a mixed selection of regular files and directories picked from the
 * in-app storage browser. Closing releases any open [SourceTreeWalk] immediately.
 */
internal class LocalPathsWalk(
    paths: List<File>,
    private val cancelled: () -> Boolean = { false },
) : Sequence<TransferManager.UploadFile>, Iterator<TransferManager.UploadFile>, AutoCloseable {
    private val roots = ArrayDeque(paths)
    private var activeWalk: SourceTreeWalk<TransferManager.UploadFile>? = null
    private var nextItem: TransferManager.UploadFile? = null
    private var closed = false

    override fun iterator(): Iterator<TransferManager.UploadFile> = this

    override fun hasNext(): Boolean {
        check(!closed) { "local paths walk is closed" }
        if (nextItem != null) return true
        nextItem = advance()
        return nextItem != null
    }

    override fun next(): TransferManager.UploadFile {
        if (!hasNext()) throw NoSuchElementException("local paths walk is exhausted")
        return nextItem.also { nextItem = null }!!
    }

    override fun close() {
        if (closed) return
        closed = true
        nextItem = null
        roots.clear()
        runCatching { activeWalk?.close() }
        activeWalk = null
    }

    private fun advance(): TransferManager.UploadFile? {
        while (true) {
            if (cancelled()) throw SsyncError.Cancelled()
            val currentWalk = activeWalk
            if (currentWalk != null) {
                if (currentWalk.hasNext()) return currentWalk.next()
                currentWalk.close()
                activeWalk = null
                continue
            }
            val root = roots.removeFirstOrNull() ?: return null
            if (Files.isSymbolicLink(root.toPath())) {
                throw SsyncError.Io("Selected path is a symbolic link")
            }
            when {
                isLocalRegularFile(root) -> return describeLocalRegularFile(root, root.name)
                isLocalDirectory(root) -> {
                    if (root.name.isBlank() || root.name.contains('/')) throw SsyncError.Io("Source folder name is malformed")
                    activeWalk = SourceTreeWalk(
                        source = LocalFileChildSource(root),
                        rootDocumentId = ".",
                        rootName = root.name,
                        cancelled = cancelled,
                        describe = { entry, relativePath ->
                            val file = File(root, entry.documentId)
                            describeLocalRegularFile(file, relativePath)
                        },
                    )
                }
                else -> throw SsyncError.Io("Selected item is not a regular file or folder")
            }
        }
    }
}

private enum class DevicePickerTab { Media, Folders }

private data class LocalBrowserEntry(
    val file: File,
    val name: String,
    val isDirectory: Boolean,
    val size: Long,
    val lastModified: Long,
    val ext: String,
)

private data class ProfileMediaEntry(
    val uri: Uri,
    val name: String,
    val size: Long,
    val timestampMs: Long,
    val isVideo: Boolean,
)

internal const val MEDIA_STORE_SORT_ORDER =
    "${MediaStore.MediaColumns.DATE_TAKEN} DESC, ${MediaStore.MediaColumns.DATE_MODIFIED} DESC"
private const val MEDIA_BATCH_STEP = 2000

private data class ProfileMediaPage(
    val entries: List<ProfileMediaEntry>,
    val hasMore: Boolean,
)

private fun queryProfileMediaEntries(
    context: Context,
    sortByDay: Boolean,
    limitPerCollection: Int = MEDIA_BATCH_STEP,
): ProfileMediaPage {
    val resolver = context.contentResolver
    val results = ArrayList<ProfileMediaEntry>(512)
    var hasMore = false
    val collections = listOf(
        MediaStore.Images.Media.EXTERNAL_CONTENT_URI to false,
        MediaStore.Video.Media.EXTERNAL_CONTENT_URI to true,
    )
    val projection = arrayOf(
        MediaStore.MediaColumns._ID,
        MediaStore.MediaColumns.DISPLAY_NAME,
        MediaStore.MediaColumns.SIZE,
        MediaStore.MediaColumns.DATE_MODIFIED,
        MediaStore.MediaColumns.DATE_TAKEN,
    )
    for ((collection, isVideo) in collections) {
        runCatching {
            val cursor = runCatching {
                resolver.query(collection, projection, null, null, MEDIA_STORE_SORT_ORDER)
            }.getOrNull() ?: resolver.query(
                collection,
                projection,
                null,
                null,
                "${MediaStore.MediaColumns.DATE_MODIFIED} DESC",
            )
            cursor?.use { c ->
                val idCol = c.getColumnIndexOrThrow(MediaStore.MediaColumns._ID)
                val nameCol = c.getColumnIndexOrThrow(MediaStore.MediaColumns.DISPLAY_NAME)
                val sizeCol = c.getColumnIndexOrThrow(MediaStore.MediaColumns.SIZE)
                val modCol = c.getColumnIndexOrThrow(MediaStore.MediaColumns.DATE_MODIFIED)
                val takenCol = c.getColumnIndex(MediaStore.MediaColumns.DATE_TAKEN)
                var count = 0
                while (c.moveToNext()) {
                    if (count >= limitPerCollection) {
                        hasMore = true
                        break
                    }
                    count++
                    val id = c.getLong(idCol)
                    val rawName = if (!c.isNull(nameCol)) c.getString(nameCol) else null
                    val name = rawName?.substringAfterLast('/')?.trim()?.takeIf { it.isNotEmpty() }
                        ?: if (isVideo) "video-$id.mp4" else "image-$id.jpg"
                    val size = if (!c.isNull(sizeCol)) c.getLong(sizeCol).coerceAtLeast(0L) else 0L
                    val modMs = if (!c.isNull(modCol)) c.getLong(modCol).coerceAtLeast(0L) * 1000L else 0L
                    val takenMs = if (takenCol >= 0 && !c.isNull(takenCol)) c.getLong(takenCol).coerceAtLeast(0L) else 0L
                    val tsMs = if (takenMs > 0L) takenMs else modMs
                    results += ProfileMediaEntry(
                        uri = ContentUris.withAppendedId(collection, id),
                        name = name,
                        size = size,
                        timestampMs = tsMs,
                        isVideo = isVideo,
                    )
                }
            }
        }
    }
    val sorted = if (sortByDay) {
        results.sortedWith(
            compareByDescending<ProfileMediaEntry> { it.timestampMs }
                .thenBy(String.CASE_INSENSITIVE_ORDER) { it.name },
        )
    } else {
        results.sortedWith(compareBy(String.CASE_INSENSITIVE_ORDER) { it.name })
    }
    return ProfileMediaPage(sorted, hasMore)
}

/**
 * Opens the in-app device storage sheet without invoking system `DocumentsUI`.
 * Supports three independent paths that work inside isolated profiles such as Samsung Secure Folder
 * (One UI 8 / Android 16):
 * 1. Profile-local `MediaStore` photos & videos (`READ_MEDIA_IMAGES` / `READ_MEDIA_VIDEO`), grouped by day.
 * 2. Profile-local app chooser (`Intent.ACTION_GET_CONTENT` -> Samsung Gallery / My Files).
 * 3. Direct folder & file browser (`MANAGE_EXTERNAL_STORAGE` / `Environment.getExternalStorageDirectory()`), grouped by day.
 */
@Composable
internal fun rememberDeviceStoragePicker(
    app: VaultApp,
    onPickedFiles: (List<File>) -> Unit,
    onPickedUris: (List<Uri>) -> Unit,
    onPickedMixed: ((List<Uri>, List<File>) -> Unit)? = null,
): () -> Unit {
    val context = LocalContext.current
    var showBrowserSheet by remember { mutableStateOf(false) }
    var permissionRefreshTick by remember { mutableIntStateOf(0) }

    val requestMediaPermissions = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions(),
    ) {
        permissionRefreshTick++
    }
    val openAllFilesSettings = rememberLauncherForActivityResult(
        ActivityResultContracts.StartActivityForResult(),
    ) {
        permissionRefreshTick++
    }
    val requestReadLegacy = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) {
        permissionRefreshTick++
    }
    val pickViaProfileApp = rememberLauncherForActivityResult(
        ActivityResultContracts.StartActivityForResult(),
    ) { result ->
        if (result.resultCode == Activity.RESULT_OK) {
            val uris = extractPickedUris(result.data)
            if (uris.isNotEmpty()) {
                showBrowserSheet = false
                onPickedUris(uris)
            }
        }
    }

    val chooserTitle = stringResource(R.string.device_picker_open_app_chooser)

    if (showBrowserSheet) {
        DeviceStoragePickerSheet(
            permissionTick = permissionRefreshTick,
            onDismiss = { showBrowserSheet = false },
            onRequestMediaPermission = {
                app.autoLock.allowExternalActivity()
                if (runCatching { requestMediaPermissions.launch(mediaRuntimePermissions()) }.isFailure) {
                    app.autoLock.cancelExternalActivityAllowance()
                }
            },
            onRequestAllFilesPermission = {
                app.autoLock.allowExternalActivity()
                var launched = false
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    for (candidate in allFilesAccessIntents(context.packageName)) {
                        if (runCatching { openAllFilesSettings.launch(candidate); true }.getOrDefault(false)) {
                            launched = true
                            break
                        }
                    }
                } else {
                    launched = runCatching {
                        requestReadLegacy.launch(Manifest.permission.READ_EXTERNAL_STORAGE)
                        true
                    }.getOrDefault(false)
                }
                if (!launched) {
                    app.autoLock.cancelExternalActivityAllowance()
                }
            },
            onOpenAppChooser = {
                app.autoLock.allowExternalActivity()
                if (runCatching { pickViaProfileApp.launch(appContentChooserIntent(chooserTitle)) }.isFailure) {
                    app.autoLock.cancelExternalActivityAllowance()
                }
            },
            onPickSelection = { uris, files ->
                showBrowserSheet = false
                when {
                    uris.isNotEmpty() && files.isNotEmpty() -> {
                        if (onPickedMixed != null) onPickedMixed(uris, files)
                        else {
                            onPickedUris(uris)
                            onPickedFiles(files)
                        }
                    }
                    uris.isNotEmpty() -> onPickedUris(uris)
                    files.isNotEmpty() -> onPickedFiles(files)
                }
            },
        )
    }

    return { showBrowserSheet = true }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun DeviceStoragePickerSheet(
    permissionTick: Int,
    rootDir: File = Environment.getExternalStorageDirectory(),
    onDismiss: () -> Unit,
    onRequestMediaPermission: () -> Unit,
    onRequestAllFilesPermission: () -> Unit,
    onOpenAppChooser: () -> Unit,
    onPickSelection: (List<Uri>, List<File>) -> Unit,
) {
    val context = LocalContext.current
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    val hasAllFiles = remember(permissionTick) { hasDirectStoragePermission(context) }
    val hasMedia = remember(permissionTick) { hasMediaReadPermission(context) }
    val hasPartialMedia = remember(permissionTick) { hasPartialMediaReadPermission(context) }
    val zone = remember { ZoneId.systemDefault() }
    val today = remember(zone) { LocalDate.now(zone) }

    var activeTab by remember {
        mutableStateOf(if (hasAllFiles) DevicePickerTab.Folders else DevicePickerTab.Media)
    }
    var currentDir by remember(rootDir) { mutableStateOf(rootDir) }
    var groupByDay by remember { mutableStateOf(true) }

    var folderEntries by remember { mutableStateOf<List<LocalBrowserEntry>>(emptyList()) }
    var mediaEntries by remember { mutableStateOf<List<ProfileMediaEntry>>(emptyList()) }
    var mediaLimit by remember { mutableIntStateOf(MEDIA_BATCH_STEP) }
    var hasMoreMedia by remember { mutableStateOf(false) }
    var loading by remember { mutableStateOf(false) }

    var selectedFiles by remember { mutableStateOf<Map<String, File>>(emptyMap()) }
    var selectedMedia by remember { mutableStateOf<Map<String, Uri>>(emptyMap()) }
    val mediaListState = rememberLazyListState()

    val quickFolders = remember(rootDir, hasAllFiles) {
        if (!hasAllFiles) emptyList()
        else QUICK_FOLDERS.map { File(rootDir, it) }.filter { isLocalDirectory(it) }
    }

    val breadcrumbs = remember(rootDir, currentDir) {
        val rootPath = rootDir.absolutePath
        val curPath = currentDir.absolutePath
        if (!curPath.startsWith(rootPath)) listOf(rootDir)
        else {
            val rel = curPath.removePrefix(rootPath).trim('/')
            if (rel.isEmpty()) listOf(rootDir)
            else buildList {
                var acc = rootDir
                add(acc)
                for (part in rel.split('/')) {
                    acc = File(acc, part)
                    add(acc)
                }
            }
        }
    }

    LaunchedEffect(activeTab, currentDir, groupByDay, hasAllFiles, hasMedia, permissionTick, mediaLimit) {
        when (activeTab) {
            DevicePickerTab.Media -> {
                if (!hasMedia) {
                    mediaEntries = emptyList()
                    hasMoreMedia = false
                    loading = false
                } else {
                    if (mediaEntries.isEmpty()) loading = true
                    val page = withContext(Dispatchers.IO) {
                        queryProfileMediaEntries(context, groupByDay, mediaLimit)
                    }
                    mediaEntries = page.entries
                    hasMoreMedia = page.hasMore
                    loading = false
                }
            }
            DevicePickerTab.Folders -> {
                if (!hasAllFiles) {
                    folderEntries = emptyList()
                    loading = false
                } else {
                    loading = true
                    folderEntries = withContext(Dispatchers.IO) {
                        val listed = currentDir.listFiles().orEmpty()
                            .filter { f ->
                                !f.name.startsWith(".") &&
                                    runCatching { isLocalDirectory(f) || isLocalRegularFile(f) }.getOrDefault(false)
                            }
                            .map { f ->
                                val dir = isLocalDirectory(f)
                                LocalBrowserEntry(
                                    file = f,
                                    name = f.name,
                                    isDirectory = dir,
                                    size = if (dir) 0L else f.length().coerceAtLeast(0L),
                                    lastModified = f.lastModified(),
                                    ext = f.name.substringAfterLast('.', "").lowercase(Locale.ROOT),
                                )
                            }
                        if (groupByDay) {
                            listed.sortedWith(
                                compareBy<LocalBrowserEntry> { !it.isDirectory }
                                    .thenByDescending { if (it.isDirectory) 0L else it.lastModified }
                                    .thenBy(String.CASE_INSENSITIVE_ORDER) { it.name },
                            )
                        } else {
                            listed.sortedWith(
                                compareBy<LocalBrowserEntry> { !it.isDirectory }
                                    .thenBy(String.CASE_INSENSITIVE_ORDER) { it.name },
                            )
                        }
                    }
                    loading = false
                }
            }
        }
    }

    fun toggleFile(file: File) {
        val key = file.absolutePath
        selectedFiles = if (key in selectedFiles) selectedFiles - key else selectedFiles + (key to file)
    }

    fun toggleMedia(uri: Uri) {
        val key = uri.toString()
        selectedMedia = if (key in selectedMedia) selectedMedia - key else selectedMedia + (key to uri)
    }

    val dirsInCurrent = remember(folderEntries) { folderEntries.filter { it.isDirectory } }
    val filesInCurrent = remember(folderEntries) { folderEntries.filter { !it.isDirectory } }

    val mediaDayBuckets = remember(mediaEntries, groupByDay, zone) {
        if (!groupByDay) emptyList()
        else groupItemsByDay(
            items = mediaEntries,
            timestampMs = { it.timestampMs },
            sizeBytes = { it.size },
            name = { it.name },
            zone = zone,
        )
    }
    val fileDayBuckets = remember(filesInCurrent, groupByDay, zone) {
        if (!groupByDay) emptyList()
        else groupItemsByDay(
            items = filesInCurrent,
            timestampMs = { it.lastModified },
            sizeBytes = { it.size },
            name = { it.name },
            zone = zone,
        )
    }

    val allCurrentFilesSelected = remember(filesInCurrent, selectedFiles) {
        filesInCurrent.isNotEmpty() && filesInCurrent.all { it.file.absolutePath in selectedFiles }
    }
    val allMediaSelected = remember(mediaEntries, selectedMedia) {
        mediaEntries.isNotEmpty() && mediaEntries.all { it.uri.toString() in selectedMedia }
    }
    val totalSelectionCount = selectedMedia.size + selectedFiles.size
    fun submitSelection() {
        if (totalSelectionCount <= 0) return
        onPickSelection(selectedMedia.values.toList(), selectedFiles.values.toList())
    }

    val mediaNearBottom by remember {
        derivedStateOf {
            val info = mediaListState.layoutInfo
            val lastVisible = info.visibleItemsInfo.lastOrNull()?.index ?: 0
            info.totalItemsCount > 0 && lastVisible >= info.totalItemsCount - 5
        }
    }
    LaunchedEffect(mediaNearBottom, hasMoreMedia, loading, activeTab) {
        if (activeTab == DevicePickerTab.Media && mediaNearBottom && hasMoreMedia && !loading) {
            mediaLimit += MEDIA_BATCH_STEP
        }
    }

    ModalBottomSheet(onDismissRequest = onDismiss, sheetState = sheetState) {
        Column(
            Modifier
                .fillMaxWidth()
                .fillMaxHeight(0.90f)
                .navigationBarsPadding()
                .padding(horizontal = 16.dp),
            verticalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            Row(
                Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    stringResource(R.string.device_picker_title),
                    style = MaterialTheme.typography.titleLarge,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f),
                )
                Button(
                    onClick = ::submitSelection,
                    enabled = totalSelectionCount > 0,
                ) {
                    Text(stringResource(R.string.device_picker_upload_selected, totalSelectionCount))
                }
            }

            Row(
                Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    val mediaTabLabel = if (selectedMedia.isNotEmpty()) {
                        "${stringResource(R.string.device_picker_tab_media)} (${selectedMedia.size})"
                    } else {
                        stringResource(R.string.device_picker_tab_media)
                    }
                    val foldersTabLabel = if (selectedFiles.isNotEmpty()) {
                        "${stringResource(R.string.device_picker_tab_folders)} (${selectedFiles.size})"
                    } else {
                        stringResource(R.string.device_picker_tab_folders)
                    }
                    FilterChip(
                        selected = activeTab == DevicePickerTab.Media,
                        onClick = { activeTab = DevicePickerTab.Media },
                        label = { Text(mediaTabLabel) },
                    )
                    FilterChip(
                        selected = activeTab == DevicePickerTab.Folders,
                        onClick = { activeTab = DevicePickerTab.Folders },
                        label = { Text(foldersTabLabel) },
                    )
                }
                OutlinedButton(
                    onClick = onOpenAppChooser,
                    contentPadding = PaddingValues(horizontal = 10.dp, vertical = 6.dp),
                ) {
                    Icon(Icons.AutoMirrored.Rounded.OpenInNew, contentDescription = null, modifier = Modifier.size(15.dp))
                    Text(
                        stringResource(R.string.device_picker_open_app_chooser),
                        modifier = Modifier.padding(start = 4.dp),
                        style = MaterialTheme.typography.labelSmall,
                        maxLines = 1,
                    )
                }
            }

            if (activeTab == DevicePickerTab.Folders && hasAllFiles) {
                if (quickFolders.isNotEmpty()) {
                    LazyRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        item {
                            FilterChip(
                                selected = currentDir.absolutePath == rootDir.absolutePath,
                                onClick = { currentDir = rootDir },
                                label = { Text(stringResource(R.string.device_picker_root)) },
                            )
                        }
                        items(quickFolders, key = { it.absolutePath }) { dir ->
                            FilterChip(
                                selected = currentDir.absolutePath == dir.absolutePath,
                                onClick = { currentDir = dir },
                                label = { Text(dir.name) },
                            )
                        }
                    }
                }

                LazyRow(verticalAlignment = Alignment.CenterVertically) {
                    items(breadcrumbs.size) { index ->
                        val crumb = breadcrumbs[index]
                        Row(verticalAlignment = Alignment.CenterVertically) {
                            if (index > 0) Text("›")
                            TextButton(
                                onClick = { currentDir = crumb },
                                contentPadding = PaddingValues(horizontal = 6.dp, vertical = 2.dp),
                            ) {
                                Text(
                                    if (index == 0) stringResource(R.string.device_picker_root) else crumb.name,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                    }
                }
            }

            if ((activeTab == DevicePickerTab.Media && hasMedia) || (activeTab == DevicePickerTab.Folders && hasAllFiles)) {
                Row(
                    Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        FilterChip(
                            selected = groupByDay,
                            onClick = { groupByDay = true },
                            label = { Text(stringResource(R.string.device_picker_sort_newest)) },
                        )
                        FilterChip(
                            selected = !groupByDay,
                            onClick = { groupByDay = false },
                            label = { Text(stringResource(R.string.device_picker_sort_name)) },
                        )
                    }
                    if (activeTab == DevicePickerTab.Folders && filesInCurrent.isNotEmpty()) {
                        TextButton(onClick = {
                            selectedFiles = if (allCurrentFilesSelected) {
                                selectedFiles - filesInCurrent.map { it.file.absolutePath }.toSet()
                            } else {
                                selectedFiles + filesInCurrent.associate { it.file.absolutePath to it.file }
                            }
                        }) {
                            Text(stringResource(R.string.device_picker_select_all_files))
                        }
                    } else if (activeTab == DevicePickerTab.Media && mediaEntries.isNotEmpty()) {
                        TextButton(onClick = {
                            selectedMedia = if (allMediaSelected) {
                                emptyMap()
                            } else {
                                mediaEntries.associate { it.uri.toString() to it.uri }
                            }
                        }) {
                            Text(stringResource(R.string.device_picker_select_all_files))
                        }
                    }
                }
            }

            if (activeTab == DevicePickerTab.Media && hasPartialMedia) {
                Row(
                    Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.End,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    OutlinedButton(
                        onClick = onRequestMediaPermission,
                        contentPadding = PaddingValues(horizontal = 12.dp, vertical = 4.dp),
                    ) {
                        Text(
                            stringResource(R.string.device_picker_select_more_media),
                            style = MaterialTheme.typography.labelMedium,
                        )
                    }
                }
            }

            HorizontalDivider()

            Box(Modifier.fillMaxWidth().weight(1f)) {
                when {
                    activeTab == DevicePickerTab.Media && !hasMedia -> {
                        PermissionPromptCard(
                            message = stringResource(R.string.device_picker_media_permission_message),
                            actionLabel = stringResource(R.string.device_picker_media_permission_grant),
                            onGrant = onRequestMediaPermission,
                        )
                    }
                    activeTab == DevicePickerTab.Folders && !hasAllFiles -> {
                        PermissionPromptCard(
                            message = stringResource(R.string.device_picker_permission_message),
                            actionLabel = stringResource(R.string.device_picker_permission_grant),
                            onGrant = onRequestAllFilesPermission,
                        )
                    }
                    loading -> {
                        Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                            CircularProgressIndicator()
                        }
                    }
                    activeTab == DevicePickerTab.Media -> {
                        LazyColumn(Modifier.fillMaxSize(), state = mediaListState) {
                            if (mediaEntries.isEmpty()) {
                                item {
                                    Text(
                                        stringResource(R.string.device_picker_media_empty),
                                        Modifier.padding(16.dp),
                                        style = MaterialTheme.typography.bodyMedium,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    )
                                }
                            } else if (groupByDay) {
                                for (bucket in mediaDayBuckets) {
                                    val dayPairs = bucket.items.map { it.uri.toString() to it.uri }
                                    val selectedInBucket = bucket.items.count { it.uri.toString() in selectedMedia }
                                    item(key = "media-day-${bucket.dayKey}") {
                                        DayGroupHeader(
                                            date = bucket.date,
                                            today = today,
                                            totalCount = bucket.items.size,
                                            selectedCount = selectedInBucket,
                                            totalBytes = bucket.totalBytes,
                                            onToggleDay = {
                                                selectedMedia = toggleDaySelection(selectedMedia, dayPairs)
                                            },
                                        )
                                    }
                                    items(bucket.items, key = { it.uri.toString() }) { item ->
                                        MediaPickerRow(
                                            item = item,
                                            isChecked = item.uri.toString() in selectedMedia,
                                            zone = zone,
                                            onToggle = { toggleMedia(item.uri) },
                                        )
                                    }
                                }
                            } else {
                                items(mediaEntries, key = { it.uri.toString() }) { item ->
                                    MediaPickerRow(
                                        item = item,
                                        isChecked = item.uri.toString() in selectedMedia,
                                        zone = zone,
                                        onToggle = { toggleMedia(item.uri) },
                                    )
                                }
                            }
                            if (hasMoreMedia) {
                                item(key = "media-load-more") {
                                    Box(Modifier.fillMaxWidth().padding(vertical = 8.dp), contentAlignment = Alignment.Center) {
                                        TextButton(onClick = { mediaLimit += MEDIA_BATCH_STEP }) {
                                            Text(stringResource(R.string.load_more))
                                        }
                                    }
                                }
                            }
                        }
                    }
                    else -> {
                        LazyColumn(Modifier.fillMaxSize()) {
                            if (folderEntries.isEmpty()) {
                                item {
                                    Text(
                                        stringResource(R.string.empty_folder),
                                        Modifier.padding(16.dp),
                                        style = MaterialTheme.typography.bodyMedium,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    )
                                }
                            } else if (groupByDay) {
                                items(dirsInCurrent, key = { "dir-${it.file.absolutePath}" }) { entry ->
                                    LocalPickerRow(
                                        entry = entry,
                                        isChecked = entry.file.absolutePath in selectedFiles,
                                        zone = zone,
                                        onOpenDir = { currentDir = entry.file },
                                        onToggle = { toggleFile(entry.file) },
                                    )
                                }
                                for (bucket in fileDayBuckets) {
                                    val dayPairs = bucket.items.map { it.file.absolutePath to it.file }
                                    val selectedInBucket = bucket.items.count { it.file.absolutePath in selectedFiles }
                                    item(key = "file-day-${bucket.dayKey}") {
                                        DayGroupHeader(
                                            date = bucket.date,
                                            today = today,
                                            totalCount = bucket.items.size,
                                            selectedCount = selectedInBucket,
                                            totalBytes = bucket.totalBytes,
                                            onToggleDay = {
                                                selectedFiles = toggleDaySelection(selectedFiles, dayPairs)
                                            },
                                        )
                                    }
                                    items(bucket.items, key = { it.file.absolutePath }) { entry ->
                                        LocalPickerRow(
                                            entry = entry,
                                            isChecked = entry.file.absolutePath in selectedFiles,
                                            zone = zone,
                                            onOpenDir = { currentDir = entry.file },
                                            onToggle = { toggleFile(entry.file) },
                                        )
                                    }
                                }
                            } else {
                                items(folderEntries, key = { it.file.absolutePath }) { entry ->
                                    LocalPickerRow(
                                        entry = entry,
                                        isChecked = entry.file.absolutePath in selectedFiles,
                                        zone = zone,
                                        onOpenDir = { currentDir = entry.file },
                                        onToggle = { toggleFile(entry.file) },
                                    )
                                }
                            }
                        }
                    }
                }
            }

            HorizontalDivider()
            Row(
                Modifier.fillMaxWidth().padding(vertical = 8.dp),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                if (totalSelectionCount > 0) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text(
                            stringResource(R.string.selected_count, totalSelectionCount),
                            style = MaterialTheme.typography.bodyMedium,
                            fontWeight = FontWeight.Medium,
                        )
                        TextButton(onClick = {
                            selectedMedia = emptyMap()
                            selectedFiles = emptyMap()
                        }) {
                            Text(stringResource(R.string.clear))
                        }
                    }
                } else {
                    Box(Modifier)
                }
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    TextButton(onClick = onDismiss) {
                        Text(stringResource(R.string.cancel))
                    }
                    Button(
                        onClick = ::submitSelection,
                        enabled = totalSelectionCount > 0,
                    ) {
                        Text(stringResource(R.string.device_picker_upload_selected, totalSelectionCount))
                    }
                }
            }
        }
    }
}

@Composable
private fun DayGroupHeader(
    date: LocalDate?,
    today: LocalDate,
    totalCount: Int,
    selectedCount: Int,
    totalBytes: Long,
    onToggleDay: () -> Unit,
) {
    val toggleState = when {
        selectedCount <= 0 -> ToggleableState.Off
        selectedCount >= totalCount -> ToggleableState.On
        else -> ToggleableState.Indeterminate
    }
    val title = when (date) {
        null -> stringResource(R.string.device_picker_day_unknown)
        today -> stringResource(R.string.device_picker_day_today, formatDayDateShort(date))
        today.minusDays(1) -> stringResource(R.string.device_picker_day_yesterday, formatDayDateShort(date))
        else -> formatDayDateFull(date)
    }
    val summary = if (selectedCount > 0) {
        stringResource(R.string.device_picker_day_selected_summary, selectedCount, totalCount, formatBytes(totalBytes))
    } else {
        stringResource(R.string.device_picker_day_count_summary, totalCount, formatBytes(totalBytes))
    }
    Surface(
        shape = RoundedCornerShape(10.dp),
        color = if (selectedCount > 0) {
            MaterialTheme.colorScheme.secondaryContainer
        } else {
            MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.7f)
        },
        modifier = Modifier
            .fillMaxWidth()
            .padding(top = 8.dp, bottom = 4.dp)
            .clip(RoundedCornerShape(10.dp))
            .clickable { onToggleDay() },
    ) {
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 8.dp, vertical = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            TriStateCheckbox(
                state = toggleState,
                onClick = onToggleDay,
            )
            Text(
                title,
                style = MaterialTheme.typography.titleSmall,
                fontWeight = FontWeight.SemiBold,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f),
            )
            Text(
                summary,
                style = MaterialTheme.typography.labelMedium,
                color = if (selectedCount > 0) {
                    MaterialTheme.colorScheme.primary
                } else {
                    MaterialTheme.colorScheme.onSurfaceVariant
                },
                modifier = Modifier.padding(end = 6.dp),
            )
        }
    }
}

@Composable
private fun MediaPickerRow(
    item: ProfileMediaEntry,
    isChecked: Boolean,
    zone: ZoneId,
    onToggle: () -> Unit,
) {
    val timeLabel = remember(item.timestampMs, zone) { formatTimeOfDay(item.timestampMs, zone) }
    Row(
        Modifier
            .fillMaxWidth()
            .clickable { onToggle() }
            .padding(vertical = 8.dp, horizontal = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        MediaStoreLeadingPreview(item)
        Column(Modifier.weight(1f)) {
            Text(
                item.name,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                style = MaterialTheme.typography.bodyLarge,
            )
            Text(
                if (timeLabel.isNotEmpty()) "$timeLabel · ${formatBytes(item.size)}" else formatBytes(item.size),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Checkbox(
            checked = isChecked,
            onCheckedChange = { onToggle() },
        )
    }
    HorizontalDivider()
}

@Composable
private fun LocalPickerRow(
    entry: LocalBrowserEntry,
    isChecked: Boolean,
    zone: ZoneId,
    onOpenDir: () -> Unit,
    onToggle: () -> Unit,
) {
    val timeLabel = remember(entry.lastModified, entry.isDirectory, zone) {
        if (entry.isDirectory) "" else formatTimeOfDay(entry.lastModified, zone)
    }
    Row(
        Modifier
            .fillMaxWidth()
            .clickable {
                if (entry.isDirectory) onOpenDir()
                else onToggle()
            }
            .padding(vertical = 8.dp, horizontal = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        LocalEntryLeadingPreview(entry)
        Column(Modifier.weight(1f)) {
            Text(
                entry.name,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                style = MaterialTheme.typography.bodyLarge,
            )
            Text(
                when {
                    entry.isDirectory -> stringResource(R.string.kind_folder)
                    timeLabel.isNotEmpty() -> "$timeLabel · ${formatBytes(entry.size)}"
                    else -> formatBytes(entry.size)
                },
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Checkbox(
            checked = isChecked,
            onCheckedChange = { onToggle() },
        )
    }
    HorizontalDivider()
}

@Composable
private fun PermissionPromptCard(
    message: String,
    actionLabel: String,
    onGrant: () -> Unit,
) {
    Surface(
        shape = RoundedCornerShape(12.dp),
        color = MaterialTheme.colorScheme.surfaceVariant,
        modifier = Modifier.fillMaxWidth().padding(vertical = 12.dp),
    ) {
        Column(
            Modifier.fillMaxWidth().padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(message, style = MaterialTheme.typography.bodyMedium)
            Button(onClick = onGrant) {
                Text(actionLabel)
            }
        }
    }
}

@Composable
private fun MediaStoreLeadingPreview(item: ProfileMediaEntry) {
    val context = LocalContext.current
    val thumb by produceState<ImageBitmap?>(initialValue = null, item.uri) {
        value = withContext(Dispatchers.IO) {
            runCatching {
                context.contentResolver.loadThumbnail(item.uri, Size(96, 96), null).asImageBitmap()
            }.getOrNull()
        }
    }
    val bitmap = thumb
    if (bitmap != null) {
        Image(
            bitmap = bitmap,
            contentDescription = null,
            contentScale = ContentScale.Crop,
            modifier = Modifier
                .size(44.dp)
                .clip(RoundedCornerShape(8.dp))
                .background(MaterialTheme.colorScheme.surfaceVariant),
        )
        return
    }
    Box(
        Modifier
            .size(44.dp)
            .clip(RoundedCornerShape(8.dp))
            .background(MaterialTheme.colorScheme.surfaceVariant),
        contentAlignment = Alignment.Center,
    ) {
        Icon(
            if (item.isVideo) Icons.Rounded.Movie else Icons.Rounded.Image,
            contentDescription = null,
            tint = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

@Composable
private fun LocalEntryLeadingPreview(entry: LocalBrowserEntry) {
    if (entry.isDirectory) {
        Icon(
            Icons.Rounded.Folder,
            contentDescription = null,
            tint = MaterialTheme.colorScheme.primary,
            modifier = Modifier.size(44.dp),
        )
        return
    }
    if (entry.ext in PREVIEWABLE_IMAGE_EXTS && entry.size in 1..(32L * 1024 * 1024)) {
        val thumb by produceState<ImageBitmap?>(initialValue = null, entry.file.absolutePath, entry.lastModified) {
            value = withContext(Dispatchers.IO) { decodeLocalSquareThumb(entry.file, 96) }
        }
        val bitmap = thumb
        if (bitmap != null) {
            Image(
                bitmap = bitmap,
                contentDescription = null,
                contentScale = ContentScale.Crop,
                modifier = Modifier
                    .size(44.dp)
                    .clip(RoundedCornerShape(8.dp))
                    .background(MaterialTheme.colorScheme.surfaceVariant),
            )
            return
        }
    }
    val icon = when {
        entry.ext in PREVIEWABLE_IMAGE_EXTS -> Icons.Rounded.Image
        entry.ext in VIDEO_FILE_EXTS -> Icons.Rounded.Movie
        else -> Icons.Rounded.Description
    }
    Box(
        Modifier
            .size(44.dp)
            .clip(RoundedCornerShape(8.dp))
            .background(MaterialTheme.colorScheme.surfaceVariant),
        contentAlignment = Alignment.Center,
    ) {
        Icon(icon, contentDescription = null, tint = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

internal fun calculateThumbSampleSize(width: Int, height: Int, targetPx: Int): Int {
    if (width <= 0 || height <= 0 || targetPx <= 0) return 1
    var sample = 1
    val maxSide = maxOf(width, height)
    while (maxSide / (sample * 2) >= targetPx) sample *= 2
    return sample
}

private fun decodeLocalSquareThumb(file: File, targetPx: Int): ImageBitmap? = runCatching {
    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    file.inputStream().use { BitmapFactory.decodeStream(it, null, bounds) }
    if (bounds.outWidth <= 0 || bounds.outHeight <= 0) return null
    val sample = calculateThumbSampleSize(bounds.outWidth, bounds.outHeight, targetPx)
    val opts = BitmapFactory.Options().apply { inSampleSize = sample }
    val bmp = file.inputStream().use { BitmapFactory.decodeStream(it, null, opts) } ?: return null
    bmp.asImageBitmap()
}.getOrNull()
