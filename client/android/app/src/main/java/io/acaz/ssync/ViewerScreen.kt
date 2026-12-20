package io.acaz.ssync

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.calculatePan
import androidx.compose.foundation.gestures.calculateZoom
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.OpenInNew
import androidx.compose.material.icons.rounded.ChevronLeft
import androidx.compose.material.icons.rounded.ChevronRight
import androidx.compose.material.icons.rounded.Download
import androidx.compose.material.icons.rounded.History
import androidx.compose.material.icons.rounded.Info
import androidx.compose.material.icons.rounded.MoreVert
import androidx.compose.material.icons.rounded.PushPin
import androidx.compose.material.icons.rounded.Share
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.media3.common.util.UnstableApi
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.ui.PlayerView
import androidx.navigation.NavHostController
import coil3.compose.AsyncImage
import kotlinx.coroutines.launch

private val CinemaBackdrop = Color(0xFF07090E)

@Composable
fun ViewerScreen(
    app: VaultApp,
    nav: NavHostController,
    id: String,
    sort: SortKey,
    desc: Boolean,
    index: Int,
    appVm: AppViewModel? = null,
) {
    val vault = LocalWindow.current.readers.index
    val vm = vm(key = "viewer-$id") { ViewerViewModel(vault, id, sort, desc, viewable = { it.isViewable() }) }
    val admitted = LocalWindow.current.readers.owner
    var details by remember { mutableStateOf<Node?>(null) }
    var versionSubject by remember { mutableStateOf<VersionSubject?>(null) }
    var exporting by remember { mutableStateOf<Node?>(null) }
    var pinOverride by remember { mutableStateOf<Map<String, PinState>>(emptyMap()) }
    var showChrome by remember { mutableStateOf(true) }
    var menuExpanded by remember { mutableStateOf(false) }
    val scope = rememberCoroutineScope()
    val createDoc = androidx.activity.compose.rememberLauncherForActivityResult(
        androidx.activity.result.contract.ActivityResultContracts.CreateDocument("*/*")
    ) { uri ->
        val n = exporting; exporting = null
        if (uri != null && n != null) app.transferManager.enqueueExportFile(n, uri, admitted)
    }
    val ui by vm.ui.collectAsState()
    var selected by remember(id) { mutableStateOf(id) }
    val revision by vault.invalidations.collectAsState()
    LaunchedEffect(id, revision) { vm.load(index, selected) }
    val share = rememberShareAction()

    Box(Modifier.fillMaxSize().background(CinemaBackdrop)) {
        if (ui.loaded && ui.items.isNotEmpty()) {
            // A new window has a different local index for the selected ID. In particular
            // singleton -> neighbours must not keep page zero and switch to another photo.
            val pager = androidx.compose.runtime.key(ui.items.map { it.id }, ui.start) {
                rememberPagerState(initialPage = ui.start) { ui.items.size }
            }
            val current = ui.items.getOrNull(pager.currentPage) ?: return@Box
            // A page is disposable (including singleton -> neighbour-window relocation).
            // Playback owns one versioned reader outside that pager slot, until deselection.
            val playback = if (current.isVideo() || current.isAudio()) {
                androidx.compose.runtime.key(current.id) { rememberPlayback(current, vault) }
            } else null

            LaunchedEffect(pager, pager.settledPage) {
                menuExpanded = false
                ui.items.getOrNull(pager.settledPage)?.let {
                    selected = it.id
                    vm.near(it.id)
                }
            }

            Column(Modifier.fillMaxSize()) {
                // Slim Top HUD Bar with compact expandable `⋮` menu (never overlaps the media stage).
                AnimatedVisibility(
                    visible = showChrome,
                    enter = fadeIn(),
                    exit = fadeOut(),
                ) {
                    Surface(
                        color = Color(0xFF0D111A),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Row(
                            Modifier
                                .fillMaxWidth()
                                .statusBarsPadding()
                                .padding(horizontal = 6.dp, vertical = 6.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            BackButton(onClick = { nav.popBackStack() }, tint = Color.White)
                            Column(Modifier.weight(1f).padding(horizontal = 6.dp)) {
                                Text(
                                    current.display_name,
                                    color = Color.White,
                                    style = MaterialTheme.typography.titleSmall,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                                val posLabel = if (ui.settling) {
                                    stringResource(R.string.finding_neighbors)
                                } else {
                                    stringResource(R.string.viewer_position, pager.currentPage + 1, ui.items.size)
                                }
                                val subtitle = buildList {
                                    if (ui.items.size > 1 || ui.settling) add(posLabel)
                                    val ext = current.fileExtension().uppercase()
                                    if (ext.isNotEmpty()) add(ext)
                                    add(formatBytes(current.size.toLong()))
                                    if (current.width > 0u && current.height > 0u) add("${current.width}×${current.height}")
                                    if (current.duration_ms > 0u) add(formatDuration(current.duration_ms.toLong()))
                                }.joinToString(" · ")
                                Text(
                                    subtitle,
                                    color = Color.White.copy(alpha = 0.72f),
                                    style = MaterialTheme.typography.labelSmall,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }

                            Box {
                                Surface(
                                    shape = CircleShape,
                                    color = Color.White.copy(alpha = 0.10f),
                                ) {
                                    IconButton(
                                        onClick = { menuExpanded = true },
                                        modifier = Modifier.size(36.dp),
                                    ) {
                                        Icon(
                                            Icons.Rounded.MoreVert,
                                            contentDescription = stringResource(R.string.more_actions),
                                            tint = Color.White,
                                            modifier = Modifier.size(20.dp),
                                        )
                                    }
                                }

                                DropdownMenu(
                                    expanded = menuExpanded,
                                    onDismissRequest = { menuExpanded = false },
                                ) {
                                    val pin = pinOverride[current.id] ?: current.pin
                                    if (pin != PinState.Inherited) {
                                        DropdownMenuItem(
                                            text = {
                                                Text(stringResource(if (pin == PinState.Pinned) R.string.unpin else R.string.pin))
                                            },
                                            leadingIcon = {
                                                Icon(
                                                    Icons.Rounded.PushPin,
                                                    contentDescription = null,
                                                    tint = if (pin == PinState.Pinned) Color(0xFFFFB74D) else MaterialTheme.colorScheme.onSurface,
                                                    modifier = Modifier.size(18.dp),
                                                )
                                            },
                                            onClick = {
                                                menuExpanded = false
                                                val next = pin == PinState.None
                                                pinOverride = pinOverride + (current.id to if (next) PinState.Pinned else PinState.None)
                                                app.command(admitted, WindowAction.Pin) {
                                                    kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) {
                                                        vault.set_pinned(current.id, next)
                                                    }
                                                    if (next) admitted.publish { Jobs.enqueuePins(app, app.settings) }
                                                }
                                            },
                                        )
                                    }
                                    DropdownMenuItem(
                                        text = { Text(stringResource(R.string.export)) },
                                        leadingIcon = {
                                            Icon(Icons.Rounded.Download, contentDescription = null, modifier = Modifier.size(18.dp))
                                        },
                                        onClick = {
                                            menuExpanded = false
                                            exporting = current
                                            app.autoLock.launchExternalActivity {
                                                createDoc.launch(current.display_name)
                                            }
                                        },
                                    )
                                    DropdownMenuItem(
                                        text = { Text(stringResource(R.string.details)) },
                                        leadingIcon = {
                                            Icon(Icons.Rounded.Info, contentDescription = null, modifier = Modifier.size(18.dp))
                                        },
                                        onClick = {
                                            menuExpanded = false
                                            details = current
                                        },
                                    )
                                    DropdownMenuItem(
                                        text = { Text(stringResource(R.string.version_history)) },
                                        leadingIcon = {
                                            Icon(Icons.Rounded.History, contentDescription = null, modifier = Modifier.size(18.dp))
                                        },
                                        onClick = {
                                            menuExpanded = false
                                            versionSubject = VersionSubject.fromNode(current)
                                        },
                                    )
                                    HorizontalDivider()
                                    DropdownMenuItem(
                                        text = { Text(stringResource(R.string.share)) },
                                        leadingIcon = {
                                            Icon(Icons.Rounded.Share, contentDescription = null, modifier = Modifier.size(18.dp))
                                        },
                                        onClick = {
                                            menuExpanded = false
                                            share(current, true)
                                        },
                                    )
                                    DropdownMenuItem(
                                        text = { Text(stringResource(R.string.open_with)) },
                                        leadingIcon = {
                                            Icon(Icons.AutoMirrored.Rounded.OpenInNew, contentDescription = null, modifier = Modifier.size(18.dp))
                                        },
                                        onClick = {
                                            menuExpanded = false
                                            share(current, false)
                                        },
                                    )
                                }
                            }
                        }
                    }
                }

                // Dedicated Center Media Stage: preserves aspect ratio (`ContentScale.Fit`) and stays
                // strictly outside top/bottom HUD bars and navigation buttons.
                Box(
                    Modifier
                        .weight(1f)
                        .fillMaxWidth()
                        .padding(
                            horizontal = if (showChrome) 8.dp else 0.dp,
                            vertical = if (showChrome) 6.dp else 0.dp,
                        ),
                ) {
                    HorizontalPager(
                        pager,
                        Modifier.fillMaxSize(),
                        beyondViewportPageCount = 1,
                        key = { ui.items[it].id },
                    ) { page ->
                        val n = ui.items[page]
                        if (page != pager.currentPage) {
                            Thumb(n, Modifier.fillMaxSize(), ContentScale.Fit)
                        } else if (n.isVideo()) {
                            playback?.let { VideoPage(it) }
                        } else if (n.isAudio()) {
                            Box(Modifier.fillMaxSize()) {
                                playback?.let { VideoPage(it) }
                                Box(Modifier.align(Alignment.Center)) { AudioPlaceholder(n) }
                            }
                        } else if (n.isPdf()) {
                            androidx.compose.runtime.key(n.id, revision) { PdfPage(vault, n) }
                        } else if (n.isText()) {
                            androidx.compose.runtime.key(n.id, revision) { TextPage(vault, n) }
                        } else {
                            androidx.compose.runtime.key(n.id, revision) {
                                ZoomableImage(n, onTap = { showChrome = !showChrome })
                            }
                        }
                    }
                }

                // Slim Bottom Navigation Row (only when multiple viewable items exist; never overlaps media).
                AnimatedVisibility(
                    visible = showChrome && ui.items.size > 1,
                    enter = fadeIn(),
                    exit = fadeOut(),
                ) {
                    Surface(
                        color = Color(0xFF0D111A),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Row(
                            Modifier
                                .fillMaxWidth()
                                .navigationBarsPadding()
                                .padding(horizontal = 16.dp, vertical = 6.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            val canPrev = pager.currentPage > 0
                            Surface(
                                shape = CircleShape,
                                color = Color.White.copy(alpha = if (canPrev) 0.12f else 0.04f),
                            ) {
                                IconButton(
                                    onClick = { scope.launch { pager.animateScrollToPage(pager.currentPage - 1) } },
                                    enabled = canPrev,
                                    modifier = Modifier.size(34.dp),
                                ) {
                                    Icon(
                                        Icons.Rounded.ChevronLeft,
                                        contentDescription = null,
                                        tint = Color.White.copy(alpha = if (canPrev) 1f else 0.3f),
                                    )
                                }
                            }

                            Surface(
                                shape = RoundedCornerShape(12.dp),
                                color = Color.White.copy(alpha = 0.08f),
                            ) {
                                Text(
                                    stringResource(R.string.viewer_position, pager.currentPage + 1, ui.items.size),
                                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 4.dp),
                                    color = Color.White.copy(alpha = 0.88f),
                                    style = MaterialTheme.typography.labelMedium,
                                )
                            }

                            val canNext = pager.currentPage < ui.items.size - 1
                            Surface(
                                shape = CircleShape,
                                color = Color.White.copy(alpha = if (canNext) 0.12f else 0.04f),
                            ) {
                                IconButton(
                                    onClick = { scope.launch { pager.animateScrollToPage(pager.currentPage + 1) } },
                                    enabled = canNext,
                                    modifier = Modifier.size(34.dp),
                                ) {
                                    Icon(
                                        Icons.Rounded.ChevronRight,
                                        contentDescription = null,
                                        tint = Color.White.copy(alpha = if (canNext) 1f else 0.3f),
                                    )
                                }
                            }
                        }
                    }
                }
            }
        } else if (!ui.loaded && ui.error == null) {
            CircularProgressIndicator(Modifier.align(Alignment.Center), color = Color.White)
        }
        details?.let { n ->
            DetailsSheet(
                vault,
                n,
                onDismiss = { details = null },
                onVersions = {
                    details = null
                    versionSubject = VersionSubject.fromNode(n)
                },
            )
        }
        versionSubject?.let { subject ->
            VersionHistorySheet(
                app = app,
                vault = vault,
                subject = subject,
                onDismiss = { versionSubject = null },
                appVm = appVm,
            )
        }
        LaunchedEffect(ui.error) { ui.error?.let { appVm?.onVaultError(it) } }
        ui.error?.let { error ->
            Box(Modifier.align(Alignment.Center).padding(16.dp)) {
                ErrorLine(error, onRetry = { vm.launch { vm.load(index, selected) } })
            }
        }
    }
}

@Composable
private fun ZoomableImage(n: Node, onTap: () -> Unit = {}) {
    var ready by remember(n.id) { mutableStateOf(false) }
    var failure by remember(n.id) { mutableStateOf<Int?>(null) }
    var scale by remember(n.id) { mutableFloatStateOf(1f) }
    var ox by remember(n.id) { mutableFloatStateOf(0f) }
    var oy by remember(n.id) { mutableFloatStateOf(0f) }
    var boxSize by remember { mutableStateOf(IntSize.Zero) }

    Box(
        Modifier
            .fillMaxSize()
            .clipToBounds()
            .onSizeChanged { boxSize = it }
            .pointerInput(n.id) {
                detectTapGestures(
                    onTap = { onTap() },
                    onDoubleTap = {
                        if (scale > 1.05f) {
                            scale = 1f; ox = 0f; oy = 0f
                        } else {
                            scale = 2.5f
                        }
                    },
                )
            }
            .pointerInput(n.id) {
                // Only consume while zoomed or with two fingers, so a one-finger swipe at 1x pages smoothly.
                awaitEachGesture {
                    awaitFirstDown(requireUnconsumed = false)
                    do {
                        val event = awaitPointerEvent(PointerEventPass.Main)
                        val zoom = event.calculateZoom()
                        val pan = event.calculatePan()
                        if (event.changes.size > 1 || scale > 1.01f) {
                            scale = (scale * zoom).coerceIn(1f, 8f)
                            if (scale <= 1.01f) {
                                scale = 1f; ox = 0f; oy = 0f
                            } else {
                                val maxX = (boxSize.width * (scale - 1f)) / 2f
                                val maxY = (boxSize.height * (scale - 1f)) / 2f
                                ox = (ox + pan.x).coerceIn(-maxX, maxX)
                                oy = (oy + pan.y).coerceIn(-maxY, maxY)
                            }
                            event.changes.forEach { it.consume() }
                        }
                    } while (event.changes.any { it.pressed })
                }
            },
    ) {
        if (!ready && failure == null) {
            if (n.has_thumb) {
                Thumb(n, Modifier.fillMaxSize(), ContentScale.Fit)
            }
            CircularProgressIndicator(
                Modifier.align(Alignment.Center).size(36.dp),
                color = Color.White.copy(alpha = 0.8f),
                strokeWidth = 2.5.dp,
            )
        }
        AsyncImage(
            WindowImage(LocalWindow.current.readers.index, VaultImage(n.id, full = true)),
            if (ready) n.display_name else null,
            Modifier.fillMaxSize().graphicsLayer {
                scaleX = scale; scaleY = scale; translationX = ox; translationY = oy
            },
            contentScale = ContentScale.Fit,
            onSuccess = { ready = true; failure = null },
            onError = { failure = mediaError(it.result.throwable) },
        )
        failure?.let {
            if (n.has_thumb) Thumb(n, Modifier.fillMaxSize(), ContentScale.Fit)
            Surface(
                modifier = Modifier.align(Alignment.Center).padding(24.dp),
                shape = RoundedCornerShape(14.dp),
                color = Color.Black.copy(alpha = 0.78f),
            ) {
                Text(
                    stringResource(it),
                    Modifier.padding(horizontal = 16.dp, vertical = 12.dp),
                    color = Color.White,
                    style = MaterialTheme.typography.bodyMedium,
                )
            }
        }
    }
}

internal class Playback(val player: ExoPlayer, val failure: Int?)

@androidx.annotation.OptIn(UnstableApi::class)
@Composable
internal fun rememberPlayback(n: Node, vault: ObservedIndex): Playback? {
    val lifecycle = androidx.lifecycle.compose.LocalLifecycleOwner.current.lifecycle
    val state by lifecycle.currentStateFlow.collectAsState()
    if (!state.isAtLeast(androidx.lifecycle.Lifecycle.State.STARTED)) return null
    val context = LocalContext.current
    var failure by remember(n.id) { mutableStateOf<Int?>(null) }
    val player = remember(vault, n.id) {
        // Keep a responsive time-based buffer so encrypted videos stream quickly in memory.
        val buffer = androidx.media3.exoplayer.DefaultLoadControl.Builder()
            .setBufferDurationsMs(2000, 10000, 500, 1000).build()
        ExoPlayer.Builder(context).setUsePlatformDiagnostics(false).setLoadControl(buffer).build().apply {
            playWhenReady = true
            addListener(object : androidx.media3.common.Player.Listener {
                override fun onPlayerError(error: androidx.media3.common.PlaybackException) {
                    failure = mediaError(error)
                }
            })
        }
    }
    val revision by vault.mediaRevision.collectAsState()
    var active by remember(player) { mutableStateOf<VaultDataSource.Factory?>(null) }
    LaunchedEffect(player, revision) {
        val candidate = VaultDataSource.Factory(vault, n.id, n.inferredMimeType())
        try {
            val version = kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) { candidate.version() }
            val previous = active
            if (version == null || previous?.version() != version) {
                player.setMediaSource(candidate.mediaSource(), player.currentPosition)
                active = candidate
                previous?.close()
                failure = null
                player.prepare()
            }
        } catch (e: SsyncError) {
            failure = mediaError(e)
        } finally {
            if (active !== candidate) candidate.close()
        }
    }
    DisposableEffect(player) { onDispose { player.release(); active?.close() } }
    return Playback(player, failure)
}

@androidx.annotation.OptIn(UnstableApi::class)
@Composable
private fun VideoPage(playback: Playback) {
    Box(Modifier.fillMaxSize()) {
        AndroidView(
            factory = { ctx ->
                PlayerView(ctx).apply {
                    setShowBuffering(PlayerView.SHOW_BUFFERING_WHEN_PLAYING)
                }
            },
            update = { it.player = playback.player },
            modifier = Modifier.fillMaxSize(),
        )
        playback.failure?.let {
            Surface(
                modifier = Modifier.align(Alignment.Center).padding(24.dp),
                shape = RoundedCornerShape(14.dp),
                color = Color.Black.copy(alpha = 0.78f),
            ) {
                Text(
                    stringResource(it),
                    Modifier.padding(horizontal = 16.dp, vertical = 12.dp),
                    color = Color.White,
                )
            }
        }
    }
}

internal fun mediaError(error: Throwable): Int =
    generateSequence(error) { it.cause }.firstNotNullOfOrNull { when (it) {
        is SsyncError.Network -> R.string.offline_unavailable
        is SsyncError -> it.messageId()
        is PreviewOnly -> R.string.preview_only
        is MediaReadFailure -> it.messageId
        else -> null
    } } ?: R.string.media_failed
