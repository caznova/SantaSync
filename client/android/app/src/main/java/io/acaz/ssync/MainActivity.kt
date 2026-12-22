package io.acaz.ssync

import android.os.Bundle
import android.view.View
import android.view.WindowManager.LayoutParams.FLAG_SECURE
import androidx.fragment.app.FragmentActivity
import androidx.compose.ui.platform.ComposeView
import androidx.lifecycle.lifecycleScope
import kotlinx.coroutines.launch
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.update
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.ui.unit.dp
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.lifecycle.repeatOnLifecycle
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewmodel.compose.viewModel
import androidx.lifecycle.viewmodel.initializer
import androidx.lifecycle.viewmodel.viewModelFactory
import androidx.navigation.NavHostController
import androidx.navigation.compose.NavHost
import androidx.navigation.compose.composable
import androidx.navigation.compose.rememberNavController

// Captured once with the window root, never looked up anew by a returning coroutine.
// The UI holds per-window capabilities, not VaultApp's inner implementation. This also
// keeps Compose stability metadata independent of how that implementation was compiled.
internal interface WindowReaders {
    val owner: Installation
    val index: ObservedIndex
    val tickets: ShareTickets
    fun browser(folder: String): BrowserViewModel
    fun refresh(browser: BrowserViewModel): kotlinx.coroutines.Job
}

internal data class Window(val epoch: Long, val readers: WindowReaders)
internal val LocalWindow = androidx.compose.runtime.staticCompositionLocalOf<Window> { error("No window installation") }

class MainActivity : FragmentActivity() {
    override fun onUserInteraction() {
        super.onUserInteraction()
        (application as VaultApp).autoLock.recordActivity()
    }

    override fun onNewIntent(intent: android.content.Intent) {
        super.onNewIntent(intent)
        acceptShare(intent)
        acceptPairing(intent)
    }

    /** A scanned `ssync://pair` link waits in RAM for an unconfigured Setup screen; claiming it needs the user. */
    private fun acceptPairing(intent: android.content.Intent?) {
        val data = intent?.takeIf { it.action == android.content.Intent.ACTION_VIEW }?.data ?: return
        if (data.scheme == "ssync" && data.host == "pair") (application as VaultApp).enqueuePairingUri(data.toString())
    }

    /** Shared content URIs wait in RAM until an unlocked window picks a destination. Nothing is copied. */
    private fun acceptShare(intent: android.content.Intent?) {
        val uris = sharedUris(intent ?: return, allowFileUris = hasDirectStoragePermission(this), context = this)
        if (uris.isEmpty()) return
        // Only this activity's grant lets the queue read them later; keep the grants with the activity.
        (application as VaultApp).enqueueSharedUris(uris)
    }

    // A saved activity hierarchy (including Compose text-field state) can outlive the process.
    // Restore the session from the wrapped key, never from a system snapshot of vault UI.
    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.clear()
    }

    private val askNotifications = registerForActivityResult(ActivityResultContracts.RequestPermission()) {}

    override fun onCreate(savedInstanceState: Bundle?) {
        window.addFlags(FLAG_SECURE)
        super.onCreate(savedInstanceState)
        window.decorView.importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO_EXCLUDE_DESCENDANTS
        if (android.os.Build.VERSION.SDK_INT >= 30) {
            window.decorView.importantForContentCapture = View.IMPORTANT_FOR_CONTENT_CAPTURE_NO_EXCLUDE_DESCENDANTS
        }
        val app = application as VaultApp
        registerAppSandboxContext(this)
        app.autoLock.start() // idempotent; worker-only processes never arm the watchdog
        val safUnlock = intent?.action == SsyncDocumentsProvider.UNLOCK_ACTION &&
            callingPackage?.let {
                packageManager.checkPermission(android.Manifest.permission.MANAGE_DOCUMENTS, it) !=
                    android.content.pm.PackageManager.PERMISSION_GRANTED
            } != true
        val onSafUnlocked: (() -> Unit)? = if (safUnlock) {
            {
                app.autoLock.allowExternalActivity()
                setResult(RESULT_OK)
                finish()
            }
        } else null
        val incomingShare = intent?.action == android.content.Intent.ACTION_SEND ||
            intent?.action == android.content.Intent.ACTION_SEND_MULTIPLE
        if (android.os.Build.VERSION.SDK_INT >= 33 && !incomingShare && !safUnlock &&
            androidx.core.content.ContextCompat.checkSelfPermission(
                this,
                android.Manifest.permission.POST_NOTIFICATIONS,
            ) != android.content.pm.PackageManager.PERMISSION_GRANTED
        ) {
            app.autoLock.launchExternalActivity {
                askNotifications.launch(android.Manifest.permission.POST_NOTIFICATIONS)
            }
        }
        if (savedInstanceState == null) { acceptShare(intent); acceptPairing(intent) }
        // Even a stopped Activity must release its painters and back stack. Its recomposer
        // may be paused, so do not rely on recomposition to observe the locked state.
        lifecycleScope.launch {
            var view: ComposeView? = null
            combine(app.windows, app.autoLock.locking) { session, locking -> session to locking }.collect { (session, locking) ->
                if (locking || app.autoLock.locking.value || !session.readers.owner.current) {
                    findViewById<View>(android.R.id.content)?.visibility = View.INVISIBLE
                    view?.disposeComposition()
                    view = null
                    return@collect
                }
                view?.disposeComposition()
                // The store can belong to a previous Activity even on this collector's first emission.
                viewModelStore.clear()
                view = ComposeView(this@MainActivity).apply {
                    setContent { androidx.compose.runtime.CompositionLocalProvider(LocalWindow provides session) {
                        PrivateInput {
                            SsyncTheme {
                                androidx.compose.material3.Surface(
                                    modifier = Modifier.fillMaxSize(),
                                    color = MaterialTheme.colorScheme.background,
                                ) {
                                    Root(app, onSafUnlocked)
                                }
                            }
                        }
                    } }
                }
                setContentView(view)
                findViewById<View>(android.R.id.content)?.visibility = View.VISIBLE
            }
        }
    }
}

@Composable
inline fun <reified T : ViewModel> vm(key: String? = null, crossinline make: () -> T): T =
    viewModel(key = key, factory = viewModelFactory { initializer { make() } })

object Routes {
    const val BROWSER = "browser/{id}"
    const val SEARCH = "search"
    const val OFFLINE = "offline"
    const val STORAGE = "storage"
    const val TRASH = "trash"
    const val VIEWER = "viewer/{id}/{sort}/{desc}/{index}"
    const val TRANSFERS = "transfers"
    const val CHANGE_PASSWORD = "change_password"
    const val ROTATE_RECOVERY_KEY = "rotate_recovery_key"
    const val VAULT_SECURITY = "vault_security"
    fun browser(id: String) = "browser/$id"
    fun viewer(id: String, sort: SortKey, desc: Boolean, index: Int) = "viewer/$id/${sort.name}/$desc/$index"
}

@Composable
fun Root(app: VaultApp, onSafUnlocked: (() -> Unit)? = null) {
    val session = LocalWindow.current
    val admitted = session.readers.owner
    val appVm = vm { AppViewModel(app.gate, window = session.epoch) }
    val state by appVm.state.collectAsState()
    LaunchedEffect(Unit) { appVm.refresh() }
    if (onSafUnlocked != null) {
        val recovery by app.recoveryKey.collectAsState()
        LaunchedEffect(state, admitted, recovery) {
            if (state != VaultState.Unlocked || recovery != null) return@LaunchedEffect
            val ready = kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) {
                app.gate.canReturnToDocuments(admitted)
            }
            if (ready && admitted.current && !app.autoLock.locking.value) onSafUnlocked()
        }
    }
    androidx.compose.foundation.layout.Column {
        val notices by admitted.commandNotices.collectAsState()
        if (notices.isNotEmpty()) androidx.compose.foundation.layout.Column(Modifier.heightIn(max = 144.dp).verticalScroll(rememberScrollState())) {
            notices.groupBy { it.message }.forEach { (id, shown) ->
                androidx.compose.material3.TextButton(onClick = { admitted.commandNotices.update { it - shown.toSet() } }) {
                    androidx.compose.material3.Text(androidx.compose.ui.res.stringResource(id))
                }
            }
        }
        SessionPage(app, appVm, state, admitted)
    }
}

@Composable
private fun SessionPage(app: VaultApp, appVm: AppViewModel, state: VaultState?, admitted: Installation) {
    when (state) {
        null -> Box(Modifier.fillMaxSize(), Alignment.Center) { CircularProgressIndicator() }
        VaultState.Unlocked -> androidx.compose.foundation.layout.Column {
            val unread by app.shareInbox.pending.collectAsState()
            unread.firstOrNull()?.let { first ->
                androidx.compose.material3.Text(androidx.compose.ui.res.stringResource(R.string.shared_read_failed))
                androidx.compose.material3.TextButton(onClick = { app.command(admitted, WindowAction.Acknowledge) {
                    kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) {
                        admitted.publish {
                            app.shareInbox.acknowledge(first)
                            app.getSystemService(android.app.NotificationManager::class.java).cancel(first.message)
                        }
                    }
                } }) { androidx.compose.material3.Text(androidx.compose.ui.res.stringResource(first.message)) }
            }
            val issue by app.transfers.issue.collectAsState()
            issue?.let { i ->
                androidx.compose.material3.TextButton(onClick = { admitted.publish { app.transfers.issue.compareAndSet(i, null) } }) {
                    androidx.compose.material3.Text(i.count?.let { androidx.compose.ui.res.stringResource(i.message, it) }
                        ?: androidx.compose.ui.res.stringResource(i.message))
                }
            }
            val recovery by app.recoveryKey.collectAsState()
            if (recovery != null) RecoveryKeyScreen(app) else {
                ShareDestination(app)
                MainNav(app, appVm)
            }
        }
        else -> SetupScreen(app, appError = appVm.error.collectAsState().value)
    }
}

@Composable
fun MainNav(app: VaultApp, appVm: AppViewModel) {
    // Cold boot can require verifying the entire scheduler/Room graph. Don't do this in a
    // ContentProvider on the main thread, before Android can even finish starting the process.
    val owner = androidx.lifecycle.compose.LocalLifecycleOwner.current
    val readers = LocalWindow.current.readers
    val admitted = readers.owner
    LaunchedEffect(app, owner) {
        owner.repeatOnLifecycle(androidx.lifecycle.Lifecycle.State.STARTED) {
            app.gate.commands.launch {
                admitted.publish { Jobs.periodicSync(app, app.settings) }
                // Re-apply the device-local bandwidth caps to this unlocked session.
                try {
                    app.settings.applyBandwidth(admitted, setLimits = readers.index::setTransferLimits)
                    app.settings.applyTransferPolicy(admitted, setPolicy = readers.index::setTransferPolicy)
                    readers.index.setNetworkClass(currentNetworkClass(app))
                    app.transferManager.refreshDurableQueue(admitted)
                }
                catch (_: SsyncError) { /* the caps are re-applied on the next start */ }
                try {
                    app.syncOnStart(admitted)
                } catch (e: SsyncError) {
                    admitted.publish { if (!e.isLocked()) app.transfers.issue.value = TransferIssue(e.messageId()) }
                }
                // Queued uploads continue as soon as the user is back (CLIENT_API §7.1).
                runCatching { if (admitted.current) app.transferManager.requestDrain(admitted) }
            }.join()
        }
    }
    val nav: NavHostController = rememberNavController()
    val thumbnails = rememberBrowserThumbnails(app, nav)
    NavHost(nav, startDestination = Routes.browser(ROOT_ID)) {
        composable(Routes.BROWSER) { entry ->
            val id = entry.arguments?.getString("id") ?: ROOT_ID
            BrowserScreen(app, appVm, nav, id, entry, thumbnails)
        }
        composable(Routes.SEARCH) { SearchScreen(app, appVm, nav) }
        composable(Routes.OFFLINE) { OfflineScreen(app, nav) }
        composable(Routes.TRASH) { TrashScreen(app, appVm, nav) }
        composable("connection") { entry -> SetupScreen(app, editing = true) {
            if (nav.currentBackStackEntry === entry) nav.popBackStack()
        } }
        composable(Routes.STORAGE) { StorageScreen(app, nav) }
        composable(Routes.TRANSFERS) { TransfersScreen(app, nav) }
        composable(Routes.VAULT_SECURITY) { VaultSecurityScreen(app, nav) }
        composable(Routes.CHANGE_PASSWORD) { ChangePasswordScreen(app, nav) }
        composable(Routes.ROTATE_RECOVERY_KEY) { RotateRecoveryKeyScreen(app, nav) }
        composable(Routes.VIEWER) { entry ->
            val id = entry.arguments?.getString("id") ?: ROOT_ID
            val sort = runCatching { SortKey.valueOf(entry.arguments?.getString("sort") ?: "") }.getOrDefault(SortKey.Name)
            val desc = entry.arguments?.getString("desc") == "true"
            ViewerScreen(app, nav, id, sort, desc, entry.arguments?.getString("index")?.toIntOrNull() ?: 0, appVm = appVm)
        }
    }
}

@Suppress("DEPRECATION")
internal fun sharedUris(
    intent: android.content.Intent,
    allowFileUris: Boolean = hasDirectStoragePermission(null),
    context: android.content.Context? = null,
): List<android.net.Uri> {
    registerAppSandboxContext(context)
    if (intent.action != android.content.Intent.ACTION_SEND &&
        intent.action != android.content.Intent.ACTION_SEND_MULTIPLE
    ) {
        return emptyList()
    }
    val fromExtras = when (intent.action) {
        android.content.Intent.ACTION_SEND -> listOfNotNull(
            if (android.os.Build.VERSION.SDK_INT >= 33) intent.getParcelableExtra(android.content.Intent.EXTRA_STREAM, android.net.Uri::class.java)
            else intent.getParcelableExtra(android.content.Intent.EXTRA_STREAM),
        )
        android.content.Intent.ACTION_SEND_MULTIPLE -> (
            if (android.os.Build.VERSION.SDK_INT >= 33) intent.getParcelableArrayListExtra(android.content.Intent.EXTRA_STREAM, android.net.Uri::class.java)
            else intent.getParcelableArrayListExtra(android.content.Intent.EXTRA_STREAM)
        ).orEmpty()
        else -> emptyList()
    }
    val fromClip = buildList {
        val clip = intent.clipData
        if (clip != null) {
            for (i in 0 until clip.itemCount) {
                clip.getItemAt(i)?.uri?.let(::add)
            }
        }
    }
    return (fromExtras + fromClip)
        .filter {
            it.scheme == android.content.ContentResolver.SCHEME_CONTENT ||
                (allowFileUris && isAllowedExternalFileUri(it, context))
        }
        .distinct()
}

/** Share destination: pick a vault folder, then the regular duplicate check + RAM queue. */
@Composable
private fun ShareDestination(app: VaultApp) {
    val pending by app.pendingShares.collectAsState()
    val upload = rememberUploadFlow(app)
    if (pending.isEmpty()) return
    LaunchedEffect(pending) { app.markPendingSharesSeenUnlocked() }
    FolderPickerSheet(
        LocalWindow.current.readers.index,
        title = androidx.compose.ui.res.stringResource(R.string.share_destination_title, pending.size),
        cta = androidx.compose.ui.res.stringResource(R.string.upload_here),
        onDismiss = { app.clearPendingShares() },
    ) { folder ->
        val uris = pending
        app.clearPendingShares()
        upload.files(folder, uris)
    }
}
