package io.acaz.ssync

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities

/**
 * Tracks the device's default network for the whole process and reports only real changes of
 * its [NetworkClassification]. A cold worker process starts with the core's class at `Unknown`;
 * a Wi-Fi/LAN-only policy must be re-decided when the network actually changes, not when an
 * Activity next happens to sample it.
 */
internal class NetworkClassMonitor(
    context: Context,
    private val sample: () -> NetworkClassification,
    private val onChange: (NetworkClassification) -> Unit,
) {
    private val cm = context.getSystemService(ConnectivityManager::class.java)
    @Volatile private var last: NetworkClassification? = null
    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) { changed() }
        override fun onCapabilitiesChanged(network: Network, networkCapabilities: NetworkCapabilities) { changed() }
        override fun onLost(network: Network) { changed() }
    }

    fun start() {
        runCatching { cm?.registerDefaultNetworkCallback(callback) }
        last = sample()
    }

    /** The current class, published as a change when it differs from the last one. */
    fun changed(): NetworkClassification {
        val now = sample()
        val before = last
        last = now
        if (before != now) onChange(now)
        return now
    }
}
