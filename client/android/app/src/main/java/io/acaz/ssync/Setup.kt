package io.acaz.ssync

import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update

/** Top-level: which part of the app to show. `null` state means still resolving. */
class AppViewModel(
    private val gate: SessionGate,
    io: CoroutineDispatcher = Dispatchers.IO,
    scope: CoroutineScope? = null,
    private val window: Long = gate.epoch.value,
) : VaultViewModel(io, scope) {
    val state: StateFlow<VaultState?> = gate.state

    val error = gate.error

    suspend fun refresh() = vaultCall { gate.fromWindow(window) { gate.resolve() } }
    fun requestLock() = gate.commands.launch(io) { gate.fromWindow(window) { gate.lock() } }
    suspend fun lock() = requestLock().join()

    /** Called by screens that receive Locked from the vault. */
    fun onVaultError(e: SsyncError) {
        if (e.isLocked()) launch { refresh() }
    }
}

enum class SetupStep { Server, Unlock, OpenError }

data class SetupUi(
    val step: SetupStep = SetupStep.Server,
    val busy: Boolean = false,
    val error: SsyncError? = null,
    val notInitialized: Boolean = false,
    val unlocked: Boolean = false,
    val sessionSaved: Boolean = true,
    val canChangeServer: Boolean = true,
)

/** Server address + token + device name -> probe -> configure -> password or recovery key. */
class SetupViewModel(
    private val vault: SsyncVault,
    private val gate: SessionGate,
    io: CoroutineDispatcher = Dispatchers.IO,
    scope: CoroutineScope? = null,
    private val window: Long = gate.epoch.value,
    private val unlockWithRouting: ((secret: String, recovery: Boolean, autoRoute: Boolean, window: Long) -> Boolean)? = null,
) : VaultViewModel(io, scope) {
    private val _ui = MutableStateFlow(SetupUi())
    val ui: StateFlow<SetupUi> = _ui

    suspend fun start() {
        val s = try { vaultCall { vault.state() } } catch (e: SsyncError) {
            _ui.value = SetupUi(step = SetupStep.OpenError, error = e, canChangeServer = false)
            return
        }
        _ui.value = SetupUi(step = if (s == VaultState.NotConfigured) SetupStep.Server else SetupStep.Unlock,
            canChangeServer = s == VaultState.NotConfigured)
    }

    internal suspend fun confirmedReset(authorize: () -> Boolean = { true }, cleanup: () -> Unit = {}) =
        vaultCall { gate.confirmReset(window, authorize, cleanup) }

    suspend fun connect(url: String, token: String, deviceName: String) {
        _ui.update { it.copy(busy = true, error = null, notInitialized = false) }
        try {
            val info = vaultCall { vault.probe_server(url.trim(), token.trim()) }
            if (!info.vault_initialized) {
                val local = !publishCommandMessage(R.string.setup_not_initialized)
                _ui.update { it.copy(busy = false, notInitialized = local) }
                return
            }
            attached { vault.configure(url.trim(), token.trim(), deviceName) }
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(busy = false, error = error) }
        }
    }

    /** Pair with link: claim the one-time code for this device's own token, then only the password is asked. */
    suspend fun joinWithPairingUri(pairingUri: String, deviceName: String) {
        _ui.update { it.copy(busy = true, error = null, notInitialized = false) }
        try { attached { vault.joinWithPairingUri(pairingUri.trim(), deviceName.trim()) } }
        catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(busy = false, error = error) }
        }
    }

    /** The vault is attached to a server: resolve the session and move on to the password. */
    private suspend fun attached(attach: () -> Unit) {
        vaultCall {
            attach()
            gate.fromWindow(window) { gate.resolve() }
        }
        _ui.update { it.copy(busy = false, step = SetupStep.Unlock) }
    }

    suspend fun unlock(secret: String, recovery: Boolean, autoRoute: Boolean = true) {
        _ui.update { it.copy(busy = true, error = null) }
        try {
            val saved = vaultCall {
                unlockWithRouting?.invoke(secret, recovery, autoRoute, window)
                    ?: gate.unlock(secret, recovery, window)
            }
            _ui.update { it.copy(busy = false, unlocked = true, sessionSaved = saved) }
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(busy = false, error = error) }
        }
    }

    /** Create New Vault: the one-time recovery key is published to [VaultApp.recoveryKey], never persisted. */
    suspend fun create(url: String, token: String, deviceName: String, password: String, onRecovery: (String) -> Unit) {
        _ui.update { it.copy(busy = true, error = null, notInitialized = false) }
        try {
            val info = vaultCall { vault.probe_server(url.trim(), token.trim()) }
            if (info.vault_initialized) throw SsyncError.AlreadyInitialized()
            val key = vaultCall { vault.createVault(url.trim(), token.trim(), deviceName.trim(), password) }
            onRecovery(key)
            vaultCall {
                gate.fromWindow(window) {
                    gate.resolve()
                    try { gate.remember() } catch (_: Exception) { /* password-only session */ }
                }
            }
            _ui.update { it.copy(busy = false, unlocked = true) }
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(busy = false, error = error) }
        }
    }

    /** [key] came from a BiometricPrompt-authorized unwrap; it is erased by the gate. */
    suspend fun unlockBiometric(key: ByteArray) {
        try {
            _ui.update { it.copy(busy = true, error = null) }
            val saved = vaultCall { gate.unlockWithSessionKey(key, window) }
            _ui.update { it.copy(busy = false, unlocked = true, sessionSaved = saved) }
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(busy = false, error = error) }
        } finally { key.fill(0) }
    }

    fun backToServer() = _ui.update { it.copy(step = SetupStep.Server, error = null) }
}
