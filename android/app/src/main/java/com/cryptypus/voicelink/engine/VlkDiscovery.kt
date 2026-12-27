package com.cryptypus.voicelink.engine

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.net.wifi.WifiManager
import java.net.Inet4Address
import java.net.Inet6Address
import java.net.NetworkInterface
import java.util.ArrayDeque
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Android NsdManager LAN auto-discovery for `_voicelink._udp.` services,
 * plus local IPv4/IPv6/Tailscale address inspection.
 */
class VlkDiscovery(
    private val context: Context,
    private val onPeersChanged: (List<Map<String, Any?>>) -> Unit
) {
    private data class PeerEntry(
        val displayName: String,
        val fullname: String,
        val port: Int,
        val ipv4: String? = null,
        val ipv6: String? = null
    ) {
        fun toMap(): Map<String, Any?> = mapOf(
            "displayName" to displayName,
            "fullname" to fullname,
            "port" to port,
            "ipv4" to ipv4,
            "ipv6" to ipv6
        )
    }

    private val serviceType = "_voicelink._udp."
    private val nsd = context.getSystemService(Context.NSD_SERVICE) as? NsdManager
    private var multicastLock: WifiManager.MulticastLock? = null
    private var discoveryListener: NsdManager.DiscoveryListener? = null
    private val peers = ConcurrentHashMap<String, PeerEntry>()
    // Android NsdManager rejects concurrent resolveService() calls with FAILURE_ALREADY_ACTIVE.
    private val resolveQueue = ArrayDeque<NsdServiceInfo>()
    private val resolving = AtomicBoolean(false)

    private fun enqueueResolve(info: NsdServiceInfo) {
        synchronized(resolveQueue) {
            resolveQueue.addLast(info)
        }
        drainResolveQueue()
    }

    private fun drainResolveQueue() {
        if (!resolving.compareAndSet(false, true)) return
        val next = synchronized(resolveQueue) { resolveQueue.pollFirst() }
        if (next == null) {
            resolving.set(false)
            return
        }
        try {
            @Suppress("DEPRECATION")
            nsd?.resolveService(next, object : NsdManager.ResolveListener {
                override fun onResolveFailed(si: NsdServiceInfo, errorCode: Int) {
                    resolving.set(false)
                    drainResolveQueue()
                }

                override fun onServiceResolved(si: NsdServiceInfo) {
                    try {
                        @Suppress("DEPRECATION")
                        val host = si.host
                        if (host != null) {
                            val name = si.serviceName ?: "VoiceLink Receiver"
                            val ip = host.hostAddress?.substringBefore('%')
                            peers.compute(name) { _, prev ->
                                PeerEntry(
                                    displayName = name,
                                    fullname = "$name.$serviceType",
                                    port = si.port,
                                    ipv4 = if (host is Inet4Address) ip else prev?.ipv4,
                                    ipv6 = if (host is Inet6Address) ip else prev?.ipv6
                                )
                            }
                            emit()
                        }
                    } finally {
                        resolving.set(false)
                        drainResolveQueue()
                    }
                }
            }) ?: run {
                resolving.set(false)
            }
        } catch (_: Exception) {
            resolving.set(false)
            drainResolveQueue()
        }
    }

    fun start() {
        stop()
        try {
            val wm = context.applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
            multicastLock = wm?.createMulticastLock("voicelink_mdns")?.apply {
                setReferenceCounted(false)
                acquire()
            }
        } catch (_: Exception) {}

        val listener = object : NsdManager.DiscoveryListener {
            override fun onDiscoveryStarted(regType: String) {}
            override fun onStartDiscoveryFailed(serviceType: String, errorCode: Int) {}
            override fun onStopDiscoveryFailed(serviceType: String, errorCode: Int) {}
            override fun onDiscoveryStopped(serviceType: String) {}

            override fun onServiceFound(serviceInfo: NsdServiceInfo) {
                enqueueResolve(serviceInfo)
            }

            override fun onServiceLost(serviceInfo: NsdServiceInfo) {
                serviceInfo.serviceName?.let { peers.remove(it) }
                emit()
            }
        }
        discoveryListener = listener
        try {
            nsd?.discoverServices(serviceType, NsdManager.PROTOCOL_DNS_SD, listener)
        } catch (_: Exception) {}
    }

    fun stop() {
        synchronized(resolveQueue) { resolveQueue.clear() }
        resolving.set(false)
        discoveryListener?.let {
            try { nsd?.stopServiceDiscovery(it) } catch (_: Exception) {}
        }
        discoveryListener = null
        try { multicastLock?.takeIf { it.isHeld }?.release() } catch (_: Exception) {}
        multicastLock = null
    }

    private fun emit() {
        onPeersChanged(peers.values.map { it.toMap() })
    }

    companion object {
        fun getLocalNetworkInfo(): Map<String, Any?> {
            val lanIpv4 = mutableListOf<String>()
            val otherIpv4 = mutableListOf<String>()
            val ipv6 = mutableListOf<String>()
            var tailscaleIp: String? = null
            try {
                val ifaces = NetworkInterface.getNetworkInterfaces()
                while (ifaces.hasMoreElements()) {
                    val iface = ifaces.nextElement()
                    if (!iface.isUp || iface.isLoopback) continue
                    val name = iface.name?.lowercase() ?: ""
                    val isWifiOrLan = name.startsWith("wlan") || name.startsWith("eth") ||
                        name.startsWith("ap") || name.startsWith("swlan") || name.startsWith("en")
                    val addrs = iface.inetAddresses
                    while (addrs.hasMoreElements()) {
                        val a = addrs.nextElement()
                        if (a.isLoopbackAddress) continue
                        val host = a.hostAddress?.substringBefore('%') ?: continue
                        if (a is Inet4Address) {
                            val b = a.address
                            val first = b[0].toInt() and 0xFF
                            val second = b[1].toInt() and 0xFF
                            if (first == 100 && second in 64..127) {
                                tailscaleIp = host
                            } else if (isWifiOrLan || (first == 192 && second == 168)) {
                                lanIpv4.add(host)
                            } else {
                                otherIpv4.add(host)
                            }
                        } else if (a is Inet6Address && !a.isLinkLocalAddress) {
                            ipv6.add(host)
                        }
                    }
                }
            } catch (_: Exception) {}
            return mapOf(
                "ipv4" to (lanIpv4 + otherIpv4),
                "ipv6" to ipv6,
                "tailscaleIp" to tailscaleIp
            )
        }
    }
}
