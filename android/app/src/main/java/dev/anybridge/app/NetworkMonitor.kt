package dev.anybridge.app

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import uniffi.anybridge_ffi.NetAddr

/**
 * Tracks addresses on every network (Wi-Fi, cellular, and VPNs such as Tailscale) and feeds
 * them to the core, which uses them to pick dial candidates and to notice network changes.
 */
class NetworkMonitor(context: Context) {
    private val cm = context.getSystemService(ConnectivityManager::class.java)
    private val links = HashMap<Network, LinkProperties>()

    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onLinkPropertiesChanged(network: Network, lp: LinkProperties) {
            synchronized(links) { links[network] = lp }
            push()
        }

        override fun onLost(network: Network) {
            synchronized(links) { links.remove(network) }
            push()
        }
    }

    fun start() {
        // The default request excludes VPNs; we explicitly want Tailscale.
        val req = NetworkRequest.Builder()
            .removeCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            .removeCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .build()
        cm.registerNetworkCallback(req, callback)
    }

    fun stop() {
        runCatching { cm.unregisterNetworkCallback(callback) }
    }

    private fun push() {
        val addrs = synchronized(links) {
            links.values.flatMap { lp ->
                lp.linkAddresses.mapNotNull { la ->
                    val host = la.address.hostAddress?.substringBefore('%') ?: return@mapNotNull null
                    NetAddr(host, la.prefixLength.toUByte())
                }
            }
        }
        BridgeRuntime.setLocalAddresses(addrs)
    }
}
