package com.cryptypus.voicelink.engine

import java.net.Inet4Address
import java.net.Inet6Address
import java.net.NetworkInterface

data class LocalNetInfo(
    val tailscaleIp: String?,
    val ipv4: List<String>,
    val ipv6: List<String>
) {
    fun bestHost(): String = tailscaleIp ?: ipv4.firstOrNull() ?: ipv6.firstOrNull() ?: "127.0.0.1"
}

object VlkLocalNet {
    fun isTailscaleIpv4(ip: String): Boolean {
        val parts = ip.split(".")
        if (parts.size != 4) return false
        val a = parts[0].toIntOrNull() ?: return false
        val b = parts[1].toIntOrNull() ?: return false
        return a == 100 && b in 64..127
    }

    fun inspect(): LocalNetInfo {
        var tailscale: String? = null
        val wifiV4 = mutableListOf<String>()
        val otherV4 = mutableListOf<String>()
        val v6List = mutableListOf<String>()

        try {
            val ifaces = NetworkInterface.getNetworkInterfaces()
            while (ifaces != null && ifaces.hasMoreElements()) {
                val iface = ifaces.nextElement()
                if (!iface.isUp || iface.isLoopback) continue
                val name = iface.name.lowercase()
                val isWifi = name.startsWith("wlan") || name.startsWith("eth") || name.startsWith("en")
                val addrs = iface.inetAddresses
                while (addrs.hasMoreElements()) {
                    val addr = addrs.nextElement()
                    if (addr.isLoopbackAddress || addr.isLinkLocalAddress) continue
                    when (addr) {
                        is Inet4Address -> {
                            val ip = addr.hostAddress ?: continue
                            when {
                                isTailscaleIpv4(ip) -> if (tailscale == null) tailscale = ip
                                isWifi -> wifiV4.add(ip)
                                else -> otherV4.add(ip)
                            }
                        }
                        is Inet6Address -> {
                            val ip = (addr.hostAddress ?: continue).substringBefore('%')
                            if (!ip.startsWith("fe80", ignoreCase = true) && !v6List.contains(ip)) {
                                v6List.add(ip)
                            }
                        }
                    }
                }
            }
        } catch (_: Exception) {}

        val mergedV4 = (wifiV4 + otherV4).distinct()
        return LocalNetInfo(tailscaleIp = tailscale, ipv4 = mergedV4, ipv6 = v6List.distinct())
    }

    fun buildInviteLink(host: String, port: Int): String {
        val h = if (host.contains(":") && !host.startsWith("[")) "[$host]" else host
        return "voicelink://$h:$port"
    }

    data class ParsedInvite(val host: String, val port: Int?)

    /** Extracts a voicelink:// link or bare IP/hostname(:port) from arbitrary pasted text. */
    fun parseInvite(raw: String): ParsedInvite? {
        val trimmed = raw.trim()
        if (trimmed.isEmpty()) return null
        val match = Regex("voicelink://([^\\s]+)", RegexOption.IGNORE_CASE).find(trimmed)
        val body = (match?.groupValues?.getOrNull(1) ?: trimmed).trimEnd('/', '.', ',', ';')
        if (body.isEmpty()) return null

        // [IPv6]:port
        if (body.startsWith("[")) {
            val end = body.indexOf(']')
            if (end <= 1) return null
            val host = body.substring(1, end)
            val port = if (end + 1 < body.length && body[end + 1] == ':') {
                body.substring(end + 2).toIntOrNull()?.takeIf { it in 1..65535 }
            } else null
            return ParsedInvite(host, port)
        }

        // IPv4 or hostname with optional :port (ignore bare multi-colon IPv6)
        val colons = body.count { it == ':' }
        if (colons == 1) {
            val idx = body.indexOf(':')
            val host = body.substring(0, idx).trim()
            val port = body.substring(idx + 1).toIntOrNull()?.takeIf { it in 1..65535 }
            if (host.isEmpty()) return null
            return ParsedInvite(host, port)
        }
        return ParsedInvite(body, null)
    }
}
