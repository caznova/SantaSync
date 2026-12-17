package io.acaz.ssync

import android.content.Context
import android.content.SharedPreferences
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import java.security.SecureRandom
import java.util.Base64
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/** Opaque local host-instance slot metadata. No URL, token, or password hash is stored here. */
data class HostInstanceSlot(val id: String, val alias: String) {
    companion object {
        const val DEFAULT_ID = "default"
        const val DEFAULT_ALIAS = "Vault 1"
        const val AUTO_ROUTE_ID = "auto"

        fun isValidSlotId(id: String): Boolean {
            if (id == DEFAULT_ID) return true
            if (!id.startsWith("inst-") || id.length != 21) return false
            return id.substring(5).all { it in '0'..'9' || it in 'a'..'f' }
        }

        fun generateSlotId(): String {
            val bytes = ByteArray(8)
            SecureRandom().nextBytes(bytes)
            return "inst-" + bytes.joinToString("") { "%02x".format(it) }
        }

        fun sanitizeAlias(raw: String?, fallbackIndex: Int = 1): String {
            val trimmed = raw?.trim()?.take(48).orEmpty()
            return trimmed.ifEmpty { "Vault $fallbackIndex" }
        }
    }
}

/** Device-local settings. Nothing secret lives here. */
interface AppSettings {
    /** Minimum free space to keep on the device, in bytes. */
    val reserve: kotlinx.coroutines.flow.StateFlow<Long>
    val minFreeBytes: Long get() = reserve.value
    fun saveReserve(value: Long)
    var allowMobileData: Boolean

    /** A download was refused even after eviction. This is not a free-space measurement. */
    var pausedForSpace: Boolean

    // -- UX / transfer preferences (device-local, non-secret) --
    /** 0 = list, 1 = grid. */
    var browserViewMode: Int
    var sortKey: SortKey
    var sortDescending: Boolean
    /** Off by default; enabling it wraps the session key behind a biometric prompt (scoped to active slot). */
    var biometricEnabled: Boolean
    fun isBiometricEnabled(slotId: String = activeInstanceId): Boolean =
        if (slotId == activeInstanceId) biometricEnabled else false
    fun setBiometricEnabled(enabled: Boolean, slotId: String = activeInstanceId) {
        if (slotId == activeInstanceId) biometricEnabled = enabled
    }
    /** Immediately lock when the app moves to background (matches iOS Lock on Background). */
    var lockOnBackground: Boolean
    /** Hide host selector on the Lock Screen and auto-route solely by the entered password/recovery key. */
    var stealthLockScreen: Boolean
    /** Currently active local vault slot id ("default" preserves original vault/cache paths). */
    var activeInstanceId: String
    val hostInstances: StateFlow<List<HostInstanceSlot>>
    fun activeInstanceAlias(): String =
        hostInstances.value.firstOrNull { it.id == activeInstanceId }?.alias ?: HostInstanceSlot.DEFAULT_ALIAS
    fun createHostInstance(alias: String? = null): HostInstanceSlot
    fun renameHostInstance(id: String, alias: String)
    fun removeHostInstance(id: String)

    /** 0L disables auto-lock. */
    var autoLockSeconds: Long
    val bandwidth: StateFlow<TransferBandwidth>
    val maxDownloadBps: ULong get() = bandwidth.value.downloadBps
    val transferPolicy: StateFlow<TransferPolicyConfig>
    fun saveTransferPolicy(value: TransferPolicyConfig)
    fun saveBandwidth(value: TransferBandwidth)
}

const val MIB = 1024L * 1024L
const val GIB = 1024L * MIB
const val DEFAULT_MIN_FREE = GIB
val MIN_FREE_CHOICES = listOf(256 * MIB, GIB, 2 * GIB, 5 * GIB, 10 * GIB)

class PrefsSettings(context: Context) : AppSettings {
    private val prefs: SharedPreferences = context.getSharedPreferences("settings", Context.MODE_PRIVATE)
    override val reserve = kotlinx.coroutines.flow.MutableStateFlow(prefs.getLong("min_free", DEFAULT_MIN_FREE))
    override fun saveReserve(value: Long) {
        prefs.edit().putLong("min_free", value).apply()
        reserve.value = value
    }
    override var allowMobileData: Boolean
        get() = prefs.getBoolean("mobile", false)
        set(v) = prefs.edit().putBoolean("mobile", v).apply()
    override var pausedForSpace: Boolean
        get() = prefs.getBoolean("paused_space", false)
        set(v) = prefs.edit().putBoolean("paused_space", v).apply()
    override var browserViewMode: Int
        get() = prefs.getInt("browser_view_mode", 0)
        set(v) = prefs.edit().putInt("browser_view_mode", v).apply()
    override var sortKey: SortKey
        get() = runCatching { SortKey.valueOf(prefs.getString("sort_key", "Name")!!) }.getOrDefault(SortKey.Name)
        set(v) = prefs.edit().putString("sort_key", v.name).apply()
    override var sortDescending: Boolean
        get() = prefs.getBoolean("sort_descending", false)
        set(v) = prefs.edit().putBoolean("sort_descending", v).apply()
    private fun biometricKeyFor(slotId: String): String =
        if (slotId == HostInstanceSlot.DEFAULT_ID) "biometric_enabled" else "biometric_enabled_$slotId"
    override fun isBiometricEnabled(slotId: String): Boolean =
        prefs.getBoolean(biometricKeyFor(slotId), false)
    override fun setBiometricEnabled(enabled: Boolean, slotId: String) {
        prefs.edit().putBoolean(biometricKeyFor(slotId), enabled).apply()
    }
    override var biometricEnabled: Boolean
        get() = isBiometricEnabled(activeInstanceId)
        set(v) = setBiometricEnabled(v, activeInstanceId)
    override var lockOnBackground: Boolean
        get() = prefs.getBoolean("lock_on_background", true)
        set(v) = prefs.edit().putBoolean("lock_on_background", v).apply()
    override var stealthLockScreen: Boolean
        get() = prefs.getBoolean("stealth_lock_screen", true)
        set(v) = prefs.edit().putBoolean("stealth_lock_screen", v).apply()
    private val savedHostInstances = MutableStateFlow(loadHostInstances())
    override val hostInstances: StateFlow<List<HostInstanceSlot>> = savedHostInstances.asStateFlow()
    override var activeInstanceId: String
        get() {
            val raw = prefs.getString("active_instance_id", HostInstanceSlot.DEFAULT_ID) ?: HostInstanceSlot.DEFAULT_ID
            val valid = if (HostInstanceSlot.isValidSlotId(raw)) raw else HostInstanceSlot.DEFAULT_ID
            val list = savedHostInstances.value
            return if (list.any { it.id == valid }) valid else list.first().id
        }
        set(v) {
            if (!HostInstanceSlot.isValidSlotId(v)) return
            if (savedHostInstances.value.none { it.id == v }) return
            prefs.edit().putString("active_instance_id", v).apply()
        }
    private fun loadHostInstances(): List<HostInstanceSlot> {
        val raw = prefs.getString("host_instances", null).orEmpty()
        val parsed = raw.lines().mapNotNull { line ->
            val sep = line.indexOf('|')
            if (sep <= 0) return@mapNotNull null
            val id = line.substring(0, sep)
            if (!HostInstanceSlot.isValidSlotId(id)) return@mapNotNull null
            val alias = runCatching {
                String(Base64.getUrlDecoder().decode(line.substring(sep + 1)), Charsets.UTF_8)
            }.getOrNull() ?: return@mapNotNull null
            HostInstanceSlot(id, HostInstanceSlot.sanitizeAlias(alias))
        }.distinctBy { it.id }
        return parsed.ifEmpty {
            listOf(HostInstanceSlot(HostInstanceSlot.DEFAULT_ID, HostInstanceSlot.DEFAULT_ALIAS))
        }
    }
    private fun persistHostInstances(list: List<HostInstanceSlot>) {
        val safe = list.distinctBy { it.id }.ifEmpty {
            listOf(HostInstanceSlot(HostInstanceSlot.DEFAULT_ID, HostInstanceSlot.DEFAULT_ALIAS))
        }
        val encoded = safe.joinToString("\n") { slot ->
            val b64 = Base64.getUrlEncoder().withoutPadding().encodeToString(slot.alias.toByteArray(Charsets.UTF_8))
            "${slot.id}|$b64"
        }
        prefs.edit().putString("host_instances", encoded).apply()
        savedHostInstances.value = safe
    }
    override fun createHostInstance(alias: String?): HostInstanceSlot = synchronized(this) {
        val current = savedHostInstances.value
        var candidate = HostInstanceSlot.generateSlotId()
        while (current.any { it.id == candidate }) candidate = HostInstanceSlot.generateSlotId()
        val slot = HostInstanceSlot(candidate, HostInstanceSlot.sanitizeAlias(alias, current.size + 1))
        persistHostInstances(current + slot)
        slot
    }
    override fun renameHostInstance(id: String, alias: String): Unit = synchronized(this) {
        val current = savedHostInstances.value
        val idx = current.indexOfFirst { it.id == id }
        if (idx < 0) return
        val clean = HostInstanceSlot.sanitizeAlias(alias, idx + 1)
        persistHostInstances(current.mapIndexed { i, s -> if (i == idx) s.copy(alias = clean) else s })
    }
    override fun removeHostInstance(id: String) = synchronized(this) {
        prefs.edit().remove(biometricKeyFor(id)).apply()
        val remaining = savedHostInstances.value.filterNot { it.id == id }
        val next = remaining.ifEmpty {
            listOf(HostInstanceSlot(HostInstanceSlot.DEFAULT_ID, HostInstanceSlot.DEFAULT_ALIAS))
        }
        persistHostInstances(next)
        if (next.none { it.id == activeInstanceId }) {
            prefs.edit().putString("active_instance_id", next.first().id).apply()
        }
    }
    override var autoLockSeconds: Long
        get() = prefs.getLong("auto_lock_seconds", 0L)
        set(v) = prefs.edit().putLong("auto_lock_seconds", v).apply()
    private val savedBandwidth = MutableStateFlow(TransferBandwidth(
        uploadBps = prefs.getLong("max_upload_bps", 0L).toULong(),
        downloadBps = prefs.getLong("max_download_bps", 0L).toULong(),
    ))
    override val bandwidth = savedBandwidth.asStateFlow()
    private val savedPolicy = MutableStateFlow(loadPolicy())
    override val transferPolicy = savedPolicy.asStateFlow()
    override fun saveTransferPolicy(value: TransferPolicyConfig) {
        val encodedWindows = value.windows.joinToString(",") { "${it.startMinute}-${it.endMinute}" }
        val committed = prefs.edit()
            .putBoolean("transfer_paused", value.paused)
            .putBoolean("transfer_wifi_lan_only", value.wifiLanOnly)
            .putString("transfer_schedule_windows", encodedWindows)
            .commit()
        if (!committed) throw SsyncError.Io("Could not save transfer policy")
        savedPolicy.value = value
    }
    private fun loadPolicy(): TransferPolicyConfig {
        val paused = prefs.getBoolean("transfer_paused", false)
        val wifiLanOnly = prefs.getBoolean("transfer_wifi_lan_only", false)
        val raw = prefs.getString("transfer_schedule_windows", "") ?: ""
        val windows = raw.split(',').mapNotNull { part ->
            val pieces = part.split('-')
            if (pieces.size != 2) return@mapNotNull null
            val s = pieces[0].toUShortOrNull() ?: return@mapNotNull null
            val e = pieces[1].toUShortOrNull() ?: return@mapNotNull null
            TimeWindowConfig(s, e)
        }
        return TransferPolicyConfig(paused = paused, wifiLanOnly = wifiLanOnly, windows = windows)
    }
    override fun saveBandwidth(value: TransferBandwidth) {
        prefs.edit().putLong("max_upload_bps", value.uploadBps.toLong())
            .putLong("max_download_bps", value.downloadBps.toLong()).apply()
        savedBandwidth.value = value
    }
}

class MemorySettings(
    minFreeBytes: Long = DEFAULT_MIN_FREE,
    override var allowMobileData: Boolean = false,
    override var pausedForSpace: Boolean = false,
    override var browserViewMode: Int = 0,
    override var sortKey: SortKey = SortKey.Name,
    override var sortDescending: Boolean = false,
    biometricEnabled: Boolean = false,
    override var lockOnBackground: Boolean = false,
    override var stealthLockScreen: Boolean = true,
    activeInstanceId: String = HostInstanceSlot.DEFAULT_ID,
    override var autoLockSeconds: Long = 0L,
    bandwidth: TransferBandwidth = TransferBandwidth(),
    policy: TransferPolicyConfig = TransferPolicyConfig(),
) : AppSettings {
    private val biometricBySlot = mutableMapOf(activeInstanceId to biometricEnabled)
    private val savedHostInstances = MutableStateFlow(
        listOf(HostInstanceSlot(HostInstanceSlot.DEFAULT_ID, HostInstanceSlot.DEFAULT_ALIAS)),
    )
    override val hostInstances: StateFlow<List<HostInstanceSlot>> = savedHostInstances.asStateFlow()
    private var currentActiveId: String = activeInstanceId
    override var activeInstanceId: String
        get() = currentActiveId
        set(v) {
            if (HostInstanceSlot.isValidSlotId(v) && savedHostInstances.value.any { it.id == v }) currentActiveId = v
        }
    override fun isBiometricEnabled(slotId: String): Boolean = biometricBySlot[slotId] == true
    override fun setBiometricEnabled(enabled: Boolean, slotId: String) { biometricBySlot[slotId] = enabled }
    override var biometricEnabled: Boolean
        get() = isBiometricEnabled(activeInstanceId)
        set(v) = setBiometricEnabled(v, activeInstanceId)
    override fun createHostInstance(alias: String?): HostInstanceSlot {
        val current = savedHostInstances.value
        val slot = HostInstanceSlot(
            HostInstanceSlot.generateSlotId(),
            HostInstanceSlot.sanitizeAlias(alias, current.size + 1),
        )
        savedHostInstances.value = current + slot
        return slot
    }
    override fun renameHostInstance(id: String, alias: String) {
        savedHostInstances.value = savedHostInstances.value.mapIndexed { i, s ->
            if (s.id == id) s.copy(alias = HostInstanceSlot.sanitizeAlias(alias, i + 1)) else s
        }
    }
    override fun removeHostInstance(id: String) {
        biometricBySlot.remove(id)
        val next = savedHostInstances.value.filterNot { it.id == id }.ifEmpty {
            listOf(HostInstanceSlot(HostInstanceSlot.DEFAULT_ID, HostInstanceSlot.DEFAULT_ALIAS))
        }
        savedHostInstances.value = next
        if (next.none { it.id == currentActiveId }) currentActiveId = next.first().id
    }
    private val savedBandwidth = MutableStateFlow(bandwidth)
    override val bandwidth = savedBandwidth.asStateFlow()
    override fun saveBandwidth(value: TransferBandwidth) { savedBandwidth.value = value }
    private val savedPolicy = MutableStateFlow(policy)
    override val transferPolicy = savedPolicy.asStateFlow()
    override fun saveTransferPolicy(value: TransferPolicyConfig) { savedPolicy.value = value }
    override val reserve = kotlinx.coroutines.flow.MutableStateFlow(minFreeBytes)
    override fun saveReserve(value: Long) { reserve.value = value }
}

/** Startup and edits share a lock separate from space reserve updates. */
internal fun AppSettings.applyBandwidth(
    owner: Installation,
    change: TransferBandwidth? = null,
    setLimits: (ULong, ULong) -> Unit,
) = synchronized(bandwidth) {
    owner.call {
        val value = change ?: bandwidth.value
        setLimits(value.uploadBps, value.downloadBps)
        if (change != null) owner.publish { saveBandwidth(value) }
    }
}

internal fun AppSettings.applyTransferPolicy(
    owner: Installation,
    change: TransferPolicyConfig? = null,
    setPolicy: (TransferPolicyConfig) -> Unit,
) = synchronized(transferPolicy) {
    owner.call {
        val previous = transferPolicy.value
        val value = change ?: previous
        if (change != null) PolicyEditTrace.event("core-enter")
        setPolicy(value)
        if (change != null) try {
            PolicyEditTrace.event("core-return")
            owner.publish {
                saveTransferPolicy(value)
                PolicyEditTrace.event("persisted-published")
            }
        } catch (e: SsyncError.Io) {
            if (owner.current) runCatching { setPolicy(previous) }
            throw e
        }
    }
}

internal fun AppSettings.editTransferPolicy(
    owner: Installation,
    setPolicy: (TransferPolicyConfig) -> Unit,
    change: (TransferPolicyConfig) -> TransferPolicyConfig,
) = synchronized(transferPolicy) {
    applyTransferPolicy(owner, change(transferPolicy.value), setPolicy)
}

internal fun currentNetworkClass(context: Context): NetworkClassification {
    val cm = context.getSystemService(ConnectivityManager::class.java) ?: return NetworkClassification.Unknown
    val active = cm.activeNetwork ?: return NetworkClassification.Offline
    val caps = cm.getNetworkCapabilities(active) ?: return NetworkClassification.Unknown
    return when {
        caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> NetworkClassification.Lan
        caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> NetworkClassification.Wifi
        caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> NetworkClassification.Cellular
        else -> NetworkClassification.Unknown
    }
}

/** Both unlock initialization and Storage edits use the one process-owned settings lock. */
internal fun AppSettings.applyReserve(vault: SsyncVault, change: Long? = null) = synchronized(this) {
    val value = change ?: minFreeBytes
    vault.set_space_reserve(value.toULong())
    if (change != null) { saveReserve(value); pausedForSpace = false }
}
