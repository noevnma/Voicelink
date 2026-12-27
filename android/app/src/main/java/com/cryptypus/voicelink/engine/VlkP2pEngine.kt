package com.cryptypus.voicelink.engine

import android.content.Context
import android.net.wifi.WifiManager
import android.os.Build
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.Inet6Address
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.SocketTimeoutException
import java.util.ArrayDeque
import java.util.Arrays
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import kotlin.concurrent.thread
import kotlin.math.abs
import kotlin.math.max
import kotlin.math.min
import kotlin.math.sqrt

/**
 * UDP:48001 Full-Duplex Encrypted P2P Voice & Screen-Share Call Engine.
 * Exact VLK1 protocol compatibility with `voicelink.exe`'s `src/p2p_call.rs` & `src/screen.rs`.
 */
class VlkP2pEngine(
    private val context: Context?,
    private val screenShare: VlkScreenShare?,
    private val camera: VlkCamera? = null,
    private val onBanner: (String, String) -> Unit,
    private val onSnapshot: (Map<String, Any?>) -> Unit
) {
    companion object {
        const val SAMPLE_RATE = 48_000
        const val FRAME_SAMPLES = 480 // 10 ms mono, fits cleanly under 1280B Tailscale MTU
        const val FLAG_MUTED = 1 shl 0
        const val FLAG_DEAFENED = 1 shl 1
        const val FLAG_PTT_MODE = 1 shl 2
        const val FLAG_SPEAKING = 1 shl 3
        private const val MAX_PENDING_HANDSHAKES = 64
        private const val MAX_PENDING_PER_IP = 4

        private fun normalizeIpBytes(addr: InetAddress): ByteArray {
            val raw = addr.address
            if (raw.size == 16) {
                var isMapped = true
                for (i in 0 until 10) if (raw[i] != 0.toByte()) { isMapped = false; break }
                if (isMapped && raw[10] == 0xFF.toByte() && raw[11] == 0xFF.toByte()) {
                    return raw.copyOfRange(12, 16)
                }
            }
            return raw
        }

        fun samePeer(a: InetSocketAddress, b: InetSocketAddress): Boolean {
            if (a.port != b.port) return false
            val ia = a.address ?: return false
            val ib = b.address ?: return false
            return normalizeIpBytes(ia).contentEquals(normalizeIpBytes(ib))
        }

        private fun normalizedIpString(addr: InetAddress): String {
            val bytes = normalizeIpBytes(addr)
            return try {
                InetAddress.getByAddress(bytes).hostAddress ?: bytes.joinToString(".") { (it.toInt() and 0xFF).toString() }
            } catch (_: Exception) {
                addr.hostAddress?.substringBefore('%') ?: ""
            }
        }
    }

    private var wifiLock: WifiManager.WifiLock? = null

    private fun acquireWifiLock() {
        val ctx = context ?: return
        try {
            val wm = ctx.applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager ?: return
            val mode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                WifiManager.WIFI_MODE_FULL_LOW_LATENCY
            } else {
                @Suppress("DEPRECATION")
                WifiManager.WIFI_MODE_FULL_HIGH_PERF
            }
            if (wifiLock == null) {
                wifiLock = wm.createWifiLock(mode, "voicelink_p2p_udp").apply { setReferenceCounted(false) }
            }
            wifiLock?.takeIf { !it.isHeld }?.acquire()
        } catch (_: Exception) {}
    }

    private fun releaseWifiLock() {
        try { wifiLock?.takeIf { it.isHeld }?.release() } catch (_: Exception) {}
    }

    fun isRunning(): Boolean = !stopFlag.get()

    private val stopFlag = AtomicBoolean(true)
    private var worker: Thread? = null
    private var telThread: Thread? = null

    @Volatile private var stateStr = "idle"
    @Volatile private var stateDetail: String? = null
    @Volatile private var peerAddrStr: String? = null
    @Volatile private var fingerprintStr: String? = null
    @Volatile private var pfsActive = false
    @Volatile private var peerName = "Peer"
    @Volatile private var peerMuted = false
    @Volatile private var peerDeafened = false
    @Volatile private var peerPttMode = false
    @Volatile private var peerSpeaking = false
    @Volatile private var localSpeaking = false
    @Volatile private var localVu = 0f
    @Volatile private var peerVu = 0f
    @Volatile private var connectedStartMs = 0L

    private val rttUs = AtomicLong(0)
    private val packetsSent = AtomicLong(0)
    private val packetsReceived = AtomicLong(0)
    private val packetsLost = AtomicLong(0)
    private val underruns = AtomicLong(0)

    // Live controllable state
    @Volatile var muted = false
    @Volatile var deafened = false
    @Volatile var pttMode = false
    @Volatile var pttPressed = false
    @Volatile var pttReleaseMs = 150
    @Volatile var vadAuto = true
    @Volatile var vadThresholdDb = -40f
    @Volatile var hpfEnabled = true
    @Volatile var gateEnabled = true
    @Volatile var agcLimiterEnabled = true
    @Volatile var callSoundsEnabled = true
    @Volatile var peerVolume = 1.0f

    private val cueSynth = VlkAudioEngine.CueSynth(SAMPLE_RATE.toFloat())
    private val micTestStop = AtomicBoolean(true)
    private var micTestThread: Thread? = null
    @Volatile private var micTestLoopback = false

    fun playCue(cue: Int) {
        if (callSoundsEnabled) cueSynth.trigger(cue)
    }

    fun start(
        role: String,
        displayName: String,
        targetHost: String,
        port: Int,
        passphrase: String,
        ipPref: String
    ): Boolean {
        stop()
        stopMicTest()
        if (passphrase.trim().length < 4) {
            onBanner("error", "Enter a shared Room Secret Code (at least 4 characters).")
            return false
        }
        if (passphrase.trim().length < 10) {
            onBanner("warning", "Short room code (<10 chars) is vulnerable to offline guessing. Use Gen for a stronger code.")
        }

        packetsSent.set(0); packetsReceived.set(0); packetsLost.set(0); underruns.set(0); rttUs.set(0)
        connectedStartMs = 0L; peerName = "Peer"; peerMuted = false; peerDeafened = false
        peerSpeaking = false; localSpeaking = false; localVu = 0f; peerVu = 0f; pfsActive = false
        screenShare?.resetRx()
        camera?.resetRx()
        acquireWifiLock()
        stopFlag.set(false)
        stateStr = if (role == "host") "listening" else "connecting"
        stateDetail = if (role == "host") "Waiting for friend on UDP:$port..." else "Resolving $targetHost..."
        emitSnapshot()

        telThread = thread(name = "vlk-p2p-tel", isDaemon = true) {
            while (!stopFlag.get()) {
                emitSnapshot()
                try { Thread.sleep(66) } catch (_: InterruptedException) { break }
            }
            emitSnapshot()
        }

        worker = thread(name = "vlk-p2p-worker", isDaemon = true) {
            try {
                if (role == "host") {
                    runHost(displayName, port, passphrase, ipPref)
                } else {
                    runJoin(displayName, targetHost, port, passphrase, ipPref)
                }
            } catch (e: Exception) {
                if (!stopFlag.get()) onBanner("error", "P2P call error: ${e.message ?: e.javaClass.simpleName}")
            } finally {
                stopFlag.set(true)
                screenShare?.stopCapture(sendStop = false)
                screenShare?.resetRx()
                camera?.stopCamera(sendStop = false)
                camera?.resetRx()
                releaseWifiLock()
                stateStr = "idle"; stateDetail = null; peerAddrStr = null
                localSpeaking = false; peerSpeaking = false; localVu = 0f; peerVu = 0f
                connectedStartMs = 0L
                emitSnapshot()
            }
        }
        return true
    }

    fun stop() {
        stopFlag.set(true)
        try { worker?.join(1200) } catch (_: InterruptedException) {}
        try { telThread?.interrupt() } catch (_: Exception) {}
        worker = null; telThread = null
        stateStr = "idle"; stateDetail = null; peerAddrStr = null
        connectedStartMs = 0L
        emitSnapshot()
    }

    fun startMicTest(loopback: Boolean): Boolean {
        stopMicTest()
        micTestLoopback = loopback
        micTestStop.set(false)
        micTestThread = thread(name = "vlk-mic-test", isDaemon = true) {
            val rec = VlkAudioEngine.createRecorder(SAMPLE_RATE, 1, FRAME_SAMPLES, voiceComm = true) ?: run {
                onBanner("error", "Microphone unavailable for Mic Test.")
                return@thread
            }
            val player = VlkAudioEngine.createPlayer(SAMPLE_RATE, 1, FRAME_SAMPLES, voiceComm = true)?.apply { play() }
            val shorts = ShortArray(FRAME_SAMPLES)
            rec.startRecording()
            var lastEmitMs = 0L
            try {
                while (!micTestStop.get() && stopFlag.get()) {
                    val read = rec.read(shorts, 0, FRAME_SAMPLES)
                    if (read > 0) {
                        var sumSq = 0f; var peak = 0f
                        for (i in 0 until read) {
                            val s = shorts[i] / 32768f
                            val a = abs(s)
                            if (a > peak) peak = a
                            sumSq += s * s
                        }
                        val rms = sqrt(sumSq / read)
                        localVu = ((VlkDsp.linearToDb(max(rms, peak * 0.5f)) + 60f) / 60f).coerceIn(0f, 1f)
                        localSpeaking = peak > 0.015f
                        val now = System.currentTimeMillis()
                        if (now - lastEmitMs >= 66L) {
                            emitSnapshot()
                            lastEmitMs = now
                        }
                        if (micTestLoopback && player != null) {
                            try { player.write(shorts, 0, read) } catch (_: Exception) {}
                        }
                    } else if (read < 0) {
                        try { Thread.sleep(10) } catch (_: InterruptedException) { break }
                    }
                }
            } finally {
                localVu = 0f; localSpeaking = false
                try { rec.stop(); rec.release() } catch (_: Exception) {}
                try { player?.stop(); player?.release() } catch (_: Exception) {}
                emitSnapshot()
            }
        }
        return true
    }

    fun stopMicTest() {
        micTestStop.set(true)
        try { micTestThread?.join(500) } catch (_: InterruptedException) {}
        micTestThread = null
    }

    fun setMicTestLoopback(enabled: Boolean) {
        micTestLoopback = enabled
    }

    private fun emitSnapshot() {
        val elapsed = if (connectedStartMs > 0L) (System.currentTimeMillis() - connectedStartMs) / 1000.0 else 0.0
        onSnapshot(
            mapOf(
                "state" to stateStr,
                "detail" to stateDetail,
                "peerAddr" to peerAddrStr,
                "fingerprint" to fingerprintStr,
                "pfsActive" to pfsActive,
                "codec" to "pcm16",
                "peerName" to peerName,
                "peerMuted" to peerMuted,
                "peerDeafened" to peerDeafened,
                "peerPttMode" to peerPttMode,
                "peerSpeaking" to peerSpeaking,
                "localSpeaking" to localSpeaking,
                "localVu" to localVu.toDouble(),
                "peerVu" to peerVu.toDouble(),
                "rttMs" to (rttUs.get() / 1000.0),
                "packetsSent" to packetsSent.get().toDouble(),
                "packetsReceived" to packetsReceived.get().toDouble(),
                "packetsLost" to packetsLost.get().toDouble(),
                "underruns" to underruns.get().toDouble(),
                "connectedSeconds" to elapsed
            )
        )
    }

    private data class Pend(val hn: ByteArray, val sc: ByteArray, val prefix: ByteArray, val ts: Long)

    private fun runHost(displayName: String, port: Int, passphrase: String, ipPref: String) {
        val socket = DatagramSocket(null).apply {
            reuseAddress = true
            try { sendBufferSize = 512 * 1024 } catch (_: Exception) {}
            try { receiveBufferSize = 512 * 1024 } catch (_: Exception) {}
            val bindAddr = if (ipPref == "ipv4") InetAddress.getByName("0.0.0.0") else InetAddress.getByName("::")
            try { bind(InetSocketAddress(bindAddr, port)) } catch (_: Exception) { bind(InetSocketAddress(port)) }
            soTimeout = 200
        }
        try {
            var salt = VlkCrypto.randomBytes(16)
            var key = VlkCrypto.SessionKey.derive(passphrase, salt)
            fingerprintStr = key.fingerprint
            val pending = ConcurrentHashMap<String, Pend>()
            val rateLimiter = VlkCrypto.AuthRateLimiter()
            val recvBuf = ByteArray(2048)
            stateStr = "listening"
            onBanner("info", "Call lobby open on UDP:$port (key ${key.fingerprint}). Share your invite link!")

            while (!stopFlag.get()) {
                val now = System.currentTimeMillis()
                pending.entries.removeIf { now - it.value.ts > 15_000L }

                val dp = DatagramPacket(recvBuf, recvBuf.size)
                try { socket.receive(dp) } catch (_: SocketTimeoutException) { continue }
                if (!VlkCrypto.hasMagic(recvBuf, dp.length)) continue
                val src = dp.socketAddress as InetSocketAddress
                val srcIp = normalizedIpString(src.address)
                val sk = "$srcIp:${src.port}"
                when (recvBuf[4]) {
                    VlkCrypto.PKT_HELLO -> {
                        val hn = VlkCrypto.Handshake.parseHello(recvBuf, dp.length) ?: continue
                        if (!rateLimiter.isAllowed(src.address)) {
                            val rej = VlkCrypto.Handshake.buildAuthReject(hn, VlkCrypto.REJECT_RATE_LIMITED)
                            try { socket.send(DatagramPacket(rej, rej.size, src)) } catch (_: Exception) {}
                            continue
                        }
                        val existing = pending[sk]
                        if (existing == null) {
                            if (pending.size >= MAX_PENDING_HANDSHAKES) continue
                            val sameIpCount = pending.keys.count { it.startsWith("$srcIp:") }
                            if (sameIpCount >= MAX_PENDING_PER_IP) continue
                        }
                        // CRITICAL: Reuse server_challenge & nonce_prefix on retried Hello packets with the
                        // same host_nonce so desktop's in-flight Argon2id AuthResponse is never invalidated!
                        val p = if (existing != null && existing.hn.contentEquals(hn)) {
                            existing
                        } else {
                            Pend(hn, VlkCrypto.randomBytes(16), VlkCrypto.randomNoncePrefix(), now).also {
                                pending[sk] = it
                            }
                        }
                        val ch = VlkCrypto.Handshake.buildChallenge(p.hn, salt, p.sc, p.prefix)
                        try { socket.send(DatagramPacket(ch, ch.size, src)) } catch (_: Exception) {}
                    }
                    VlkCrypto.PKT_AUTH_RESPONSE -> {
                        if (!rateLimiter.isAllowed(src.address)) continue
                        val p = pending[sk] ?: continue
                        val cfg = VlkCrypto.Handshake.verifyAuthResponse(key, recvBuf, dp.length, p.hn, p.sc)
                        if (cfg == null) {
                            rateLimiter.recordFailure(src.address)
                            val rej = VlkCrypto.Handshake.buildAuthReject(p.hn, VlkCrypto.REJECT_WRONG_PASSWORD)
                            try { socket.send(DatagramPacket(rej, rej.size, src)) } catch (_: Exception) {}
                            continue
                        }
                        rateLimiter.recordSuccess(src.address)
                        pending.remove(sk)
                        val ok = VlkCrypto.Handshake.buildAuthOk(key, p.hn, p.sc, p.prefix)
                        repeat(3) { try { socket.send(DatagramPacket(ok, ok.size, src)) } catch (_: Exception) {} }
                        val streamKey = key.deriveSessionSubkey(p.hn, p.sc, p.prefix)
                        val (hostPrefix, joinerPrefix) = VlkCrypto.directionalNoncePrefixes(p.prefix)
                        runFullDuplex(socket, src, displayName, isHost = true, baseStreamKey = streamKey, baseNoncePrefix = p.prefix, myPrefix = hostPrefix, peerPrefix = joinerPrefix, authOkResend = ok)
                        if (!stopFlag.get()) {
                            key.close()
                            salt = VlkCrypto.randomBytes(16)
                            key = VlkCrypto.SessionKey.derive(passphrase, salt)
                            fingerprintStr = key.fingerprint
                            peerAddrStr = null
                            peerName = "Peer"
                            peerMuted = false; peerDeafened = false; peerSpeaking = false; peerVu = 0f
                            connectedStartMs = 0L
                            stateStr = "listening"
                            stateDetail = "Waiting for friend on UDP:$port..."
                            socket.soTimeout = 200
                            emitSnapshot()
                        }
                    }
                }
            }
            key.close()
        } finally {
            socket.close()
        }
    }

    private fun runJoin(displayName: String, targetHost: String, port: Int, passphrase: String, ipPref: String) {
        val targets = VlkStreamEngine.resolveTargets(targetHost, port, ipPref)
        if (targets.isEmpty()) {
            onBanner("error", "Could not resolve '$targetHost'.")
            return
        }
        val socket = DatagramSocket(null).apply {
            reuseAddress = true
            try { sendBufferSize = 512 * 1024 } catch (_: Exception) {}
            try { receiveBufferSize = 512 * 1024 } catch (_: Exception) {}
            bind(InetSocketAddress(0))
            soTimeout = 120
        }
        try {
            val hn = VlkCrypto.randomBytes(16)
            val hello = VlkCrypto.Handshake.buildHello(hn)
            stateDetail = "Calling ${VlkStreamEngine.formatPeer(targets[0])}..."
            val recvBuf = ByteArray(2048)
            var ch: VlkCrypto.ChallengePacket? = null
            var target: InetSocketAddress? = null
            val startMs = System.currentTimeMillis()
            var lastSend = 0L

            while (!stopFlag.get() && System.currentTimeMillis() - startMs < 6_000L) {
                val now = System.currentTimeMillis()
                if (now - lastSend >= 300L) {
                    val count = if (now - startMs < 150L) 1 else minOf(targets.size, 4)
                    for (i in 0 until count) {
                        try { socket.send(DatagramPacket(hello, hello.size, targets[i])) } catch (_: Exception) {}
                    }
                    lastSend = now
                }
                try {
                    val dp = DatagramPacket(recvBuf, recvBuf.size)
                    socket.receive(dp)
                    val rej = VlkCrypto.Handshake.parseAuthReject(recvBuf, dp.length)
                    if (rej != null && rej.first.contentEquals(hn)) {
                        onBanner("error", VlkCrypto.rejectMessage(rej.second))
                        return
                    }
                    val parsed = VlkCrypto.Handshake.parseChallenge(recvBuf, dp.length)
                    if (parsed != null && parsed.hostNonce.contentEquals(hn)) {
                        ch = parsed; target = dp.socketAddress as InetSocketAddress; break
                    }
                } catch (_: SocketTimeoutException) {}
            }
            if (ch == null || target == null) {
                onBanner("error", "Peer unreachable at ${VlkStreamEngine.formatPeer(targets[0])}.")
                return
            }

            stateDetail = "Deriving Argon2id key..."
            val key = VlkCrypto.SessionKey.derive(passphrase, ch.salt)
            try {
                val cfg = VlkCrypto.HandshakeAudioConfig(SAMPLE_RATE, 1, FRAME_SAMPLES, 0)
                val req = VlkCrypto.Handshake.buildAuthResponse(key, hn, ch.serverChallenge, cfg)
                var ok = false
                val authStart = System.currentTimeMillis()
                var lastAuth = 0L
                while (!stopFlag.get() && System.currentTimeMillis() - authStart < 5_000L) {
                    val now = System.currentTimeMillis()
                    if (now - lastAuth >= 300L) {
                        try { socket.send(DatagramPacket(req, req.size, target)) } catch (_: Exception) {}
                        lastAuth = now
                    }
                    try {
                        val dp = DatagramPacket(recvBuf, recvBuf.size)
                        socket.receive(dp)
                        val rej = VlkCrypto.Handshake.parseAuthReject(recvBuf, dp.length)
                        if (rej != null && rej.first.contentEquals(hn)) {
                            onBanner("error", VlkCrypto.rejectMessage(rej.second))
                            return
                        }
                        if (VlkCrypto.Handshake.verifyAuthOk(key, recvBuf, dp.length, hn, ch.serverChallenge, ch.noncePrefix)) {
                            ok = true; break
                        }
                    } catch (_: SocketTimeoutException) {}
                }
                if (!ok) {
                    if (!stopFlag.get()) onBanner("error", "Wrong passphrase or handshake timed out.")
                    return
                }
                val streamKey = key.deriveSessionSubkey(hn, ch.serverChallenge, ch.noncePrefix)
                val (hostPrefix, joinerPrefix) = VlkCrypto.directionalNoncePrefixes(ch.noncePrefix)
                runFullDuplex(socket, target, displayName, isHost = false, baseStreamKey = streamKey, baseNoncePrefix = ch.noncePrefix, myPrefix = joinerPrefix, peerPrefix = hostPrefix, authOkResend = null)
            } finally {
                key.close()
            }
        } finally {
            socket.close()
        }
    }

    private fun currentFlags(): Int {
        var f = 0
        if (muted || deafened) f = f or FLAG_MUTED
        if (deafened) f = f or FLAG_DEAFENED
        if (pttMode) f = f or FLAG_PTT_MODE
        if (localSpeaking) f = f or FLAG_SPEAKING
        return f
    }

    private fun runFullDuplex(
        socket: DatagramSocket,
        peer: InetSocketAddress,
        displayName: String,
        isHost: Boolean,
        baseStreamKey: VlkCrypto.SessionKey,
        baseNoncePrefix: ByteArray,
        myPrefix: ByteArray,
        peerPrefix: ByteArray,
        authOkResend: ByteArray?
    ) {
        val rec = VlkAudioEngine.createRecorder(SAMPLE_RATE, 1, FRAME_SAMPLES, voiceComm = true)
        val player = VlkAudioEngine.createPlayer(SAMPLE_RATE, 1, FRAME_SAMPLES, voiceComm = true)

        var txCipher = VlkCrypto.SessionCipher(baseStreamKey.cloneKey(), myPrefix)
        var rxCipher = VlkCrypto.SessionCipher(baseStreamKey.cloneKey(), peerPrefix)
        val baseVideoKey = baseStreamKey.deriveVideoSubkey(baseNoncePrefix)
        var txVideoCipher = VlkCrypto.SessionCipher(baseVideoKey.cloneKey(), myPrefix)
        var rxVideoCipher = VlkCrypto.SessionCipher(baseVideoKey, peerPrefix)
        val baseCamKey = baseStreamKey.deriveCameraSubkey(baseNoncePrefix)
        var txCameraCipher = VlkCrypto.SessionCipher(baseCamKey.cloneKey(), myPrefix)
        var rxCameraCipher = VlkCrypto.SessionCipher(baseCamKey, peerPrefix)

        // Post-handshake ephemeral X25519 PFS ratchet state (wire-compatible with desktop 0x17)
        var ephSecretOpt: VlkCrypto.X25519.EphemeralSecret? = VlkCrypto.X25519.EphemeralSecret.generate()
        val myEphPub = ephSecretOpt!!.publicKey.copyOf()
        var baseKeyOpt: VlkCrypto.SessionKey? = baseStreamKey
        var initRatchetTxOpt: VlkCrypto.SessionCipher? = VlkCrypto.SessionCipher(baseStreamKey.cloneKey(), myPrefix)
        var initRatchetRxOpt: VlkCrypto.SessionCipher? = VlkCrypto.SessionCipher(baseStreamKey.cloneKey(), peerPrefix)
        var initRatchetTxSeq = 10_000_000L
        var lastRatchetRxSeq = 0L
        var pendingPfsTx: Triple<VlkCrypto.SessionCipher, VlkCrypto.SessionCipher, VlkCrypto.SessionCipher>? = null
        var pendingPfsRx: Triple<VlkCrypto.SessionCipher, VlkCrypto.SessionCipher, VlkCrypto.SessionCipher>? = null
        val txPfsPromoted = AtomicBoolean(false)
        val rxPfsPromoted = AtomicBoolean(false)
        val ratchetLock = Any()

        val txSeq = AtomicLong(1)
        val ctrlSeq = AtomicLong(1)
        val txVideoSeq = AtomicLong(1)
        val txCamSeq = AtomicLong(1)
        val pfsAudioReplay = VlkCrypto.ReplayWindow()
        val pfsVideoReplay = VlkCrypto.WideReplayWindow()
        val pfsCamReplay = VlkCrypto.WideReplayWindow()

        peerAddrStr = VlkStreamEngine.formatPeer(peer)
        fingerprintStr = txCipher.fingerprint
        pfsActive = false
        stateStr = "in_call"
        stateDetail = null
        connectedStartMs = System.currentTimeMillis()
        playCue(VlkAudioEngine.CUE_PEER_JOINED)
        onBanner("success", "P2P call connected to ${peerAddrStr} (key ${txCipher.fingerprint}).")

        val sessionStartNs = System.nanoTime()
        val sessionStartMs = System.currentTimeMillis()
        val pendingPings = ConcurrentHashMap<Long, Long>()
        val callEnded = AtomicBoolean(false)

        fun promoteTxLocked() {
            val triple = pendingPfsTx ?: return
            if (txPfsPromoted.get()) return
            pendingPfsTx = null
            initRatchetTxOpt?.let { initTx ->
                val ack = ByteArray(33).also {
                    it[0] = 1
                    System.arraycopy(myEphPub, 0, it, 1, 32)
                }
                repeat(2) {
                    val wire = initTx.encryptControl(VlkCrypto.PKT_KEY_RATCHET, initRatchetTxSeq++, ack)
                    try { socket.send(DatagramPacket(wire, wire.size, peer)) } catch (_: Exception) {}
                }
            }
            val oldAud = txCipher
            val oldVid = txVideoCipher
            val oldCam = txCameraCipher
            txCipher = triple.first
            txVideoCipher = triple.second
            txCameraCipher = triple.third
            txSeq.set(1)
            ctrlSeq.set(1)
            txVideoSeq.set(1)
            txCamSeq.set(1)
            txPfsPromoted.set(true)
            pfsActive = true
            fingerprintStr = triple.first.fingerprint
            try { oldAud.close() } catch (_: Exception) {}
            try { oldVid.close() } catch (_: Exception) {}
            try { oldCam.close() } catch (_: Exception) {}
            emitSnapshot()
        }

        val rxThread = thread(name = "vlk-p2p-rx", isDaemon = true) {
            val buf = ByteArray(2048)
            val floats = FloatArray(FRAME_SAMPLES * 2)
            val shorts = ShortArray(FRAME_SAMPLES * 2)
            val cueBuf = ShortArray(FRAME_SAMPLES)
            var replay = VlkCrypto.ReplayWindow()
            var videoReplay = VlkCrypto.WideReplayWindow()
            var camReplay = VlkCrypto.WideReplayWindow()
            var expectedSeq: Long? = null
            var lastMetaSeq = 0L
            var warnedCodec = false
            var clearedCodecWarning = false
            var lastActivity = System.currentTimeMillis()
            val startMs = System.currentTimeMillis()
            socket.soTimeout = 20
            try { player?.play() } catch (_: Exception) {}

            while (!stopFlag.get() && !callEnded.get()) {
                val now = System.currentTimeMillis()
                if (now - lastActivity > 10_000L) {
                    onBanner("warning", "Peer stopped responding â€” call ended.")
                    callEnded.set(true)
                    break
                }
                val dp = DatagramPacket(buf, buf.size)
                try {
                    socket.receive(dp)
                } catch (_: SocketTimeoutException) {
                    if (player != null && cueSynth.hasActiveCue()) {
                        for (i in 0 until FRAME_SAMPLES) {
                            cueBuf[i] = (VlkDsp.softLimitTanh(cueSynth.nextSample()).coerceIn(-1f, 1f) * 32767f).toInt().toShort()
                        }
                        try { player.write(cueBuf, 0, FRAME_SAMPLES) } catch (_: Exception) {}
                    }
                    continue
                }
                val srcAddr = dp.socketAddress as? InetSocketAddress ?: continue
                if (!samePeer(srcAddr, peer) || !VlkCrypto.hasMagic(buf, dp.length)) continue

                when (buf[4]) {
                    VlkCrypto.PKT_AUTH_RESPONSE -> {
                        if (authOkResend != null && now - startMs < 4000L) {
                            try { socket.send(DatagramPacket(authOkResend, authOkResend.size, peer)) } catch (_: Exception) {}
                        }
                    }
                    VlkCrypto.PKT_KEY_RATCHET -> {
                        synchronized(ratchetLock) {
                            val cp = initRatchetRxOpt?.decryptControl(buf, dp.length)
                                ?: rxCipher.decryptControl(buf, dp.length)
                                ?: return@synchronized
                            if (cp.seq <= lastRatchetRxSeq || cp.payload.size != 33) return@synchronized
                            lastRatchetRxSeq = cp.seq
                            lastActivity = now
                            val peerStage = cp.payload[0].toInt() and 0xFF
                            val peerEphPub = cp.payload.copyOfRange(1, 33)

                            val eph = ephSecretOpt
                            val bsk = baseKeyOpt
                            if (eph != null && bsk != null) {
                                ephSecretOpt = null
                                baseKeyOpt = null
                                val shared = try { eph.diffieHellman(peerEphPub) } finally { eph.close() }
                                try {
                                    if (shared != null) {
                                        val hPub = if (isHost) myEphPub else peerEphPub
                                        val jPub = if (isHost) peerEphPub else myEphPub
                                        val pfsAud = bsk.derivePfsAudioKey(shared, hPub, jPub)
                                        val pfsVid = bsk.derivePfsVideoKey(shared, hPub, jPub)
                                        val pfsCam = bsk.derivePfsCameraKey(shared, hPub, jPub)
                                        pendingPfsTx = Triple(
                                            VlkCrypto.SessionCipher(pfsAud.cloneKey(), myPrefix),
                                            VlkCrypto.SessionCipher(pfsVid.cloneKey(), myPrefix),
                                            VlkCrypto.SessionCipher(pfsCam.cloneKey(), myPrefix)
                                        )
                                        pendingPfsRx = Triple(
                                            VlkCrypto.SessionCipher(pfsAud, peerPrefix),
                                            VlkCrypto.SessionCipher(pfsVid, peerPrefix),
                                            VlkCrypto.SessionCipher(pfsCam, peerPrefix)
                                        )
                                    }
                                } finally {
                                    shared?.let { Arrays.fill(it, 0.toByte()) }
                                    bsk.close()
                                }
                            }

                            if ((pendingPfsRx != null || rxPfsPromoted.get()) && peerStage == 0) {
                                initRatchetTxOpt?.let { initTx ->
                                    val ack = ByteArray(33).also {
                                        it[0] = 1
                                        System.arraycopy(myEphPub, 0, it, 1, 32)
                                    }
                                    repeat(2) {
                                        val wire = initTx.encryptControl(VlkCrypto.PKT_KEY_RATCHET, initRatchetTxSeq++, ack)
                                        try { socket.send(DatagramPacket(wire, wire.size, peer)) } catch (_: Exception) {}
                                    }
                                }
                            }

                            if (peerStage >= 1 && !txPfsPromoted.get()) {
                                promoteTxLocked()
                            }
                        }
                    }
                    VlkCrypto.PKT_VIDEO -> {
                        val vseq = VlkCrypto.SessionCipher.peekControlSeq(buf, dp.length) ?: continue
                        var vdec: VlkCrypto.ControlPacket? = null
                        if (videoReplay.check(vseq) == VlkCrypto.ReplayWindow.Result.ACCEPT) {
                            vdec = rxVideoCipher.decryptControl(buf, dp.length)
                            if (vdec != null) videoReplay.accept(vseq)
                        }
                        if (vdec == null) {
                            synchronized(ratchetLock) {
                                val triple = pendingPfsRx
                                if (triple != null && pfsVideoReplay.check(vseq) == VlkCrypto.ReplayWindow.Result.ACCEPT) {
                                    val pfsDec = triple.second.decryptControl(buf, dp.length)
                                    if (pfsDec != null) {
                                        pfsVideoReplay.accept(vseq)
                                        vdec = pfsDec
                                        pendingPfsRx = null
                                        val oldRx = rxCipher
                                        val oldVidRx = rxVideoCipher
                                        val oldCamRx = rxCameraCipher
                                        rxCipher = triple.first
                                        rxVideoCipher = triple.second
                                        rxCameraCipher = triple.third
                                        replay = pfsAudioReplay
                                        videoReplay = pfsVideoReplay
                                        camReplay = pfsCamReplay
                                        expectedSeq = null
                                        lastMetaSeq = 0L
                                        rxPfsPromoted.set(true)
                                        try { oldRx.close() } catch (_: Exception) {}
                                        try { oldVidRx.close() } catch (_: Exception) {}
                                        try { oldCamRx.close() } catch (_: Exception) {}
                                        if (!txPfsPromoted.get()) promoteTxLocked()
                                    }
                                }
                            }
                        }
                        val validVid = vdec ?: continue
                        lastActivity = now
                        screenShare?.pushIncomingChunk(validVid.payload)
                    }
                    VlkCrypto.PKT_CAMERA -> {
                        val cseq = VlkCrypto.SessionCipher.peekControlSeq(buf, dp.length) ?: continue
                        var cdec: VlkCrypto.ControlPacket? = null
                        if (camReplay.check(cseq) == VlkCrypto.ReplayWindow.Result.ACCEPT) {
                            cdec = rxCameraCipher.decryptControl(buf, dp.length)
                            if (cdec != null) camReplay.accept(cseq)
                        }
                        if (cdec == null) {
                            synchronized(ratchetLock) {
                                val triple = pendingPfsRx
                                if (triple != null && pfsCamReplay.check(cseq) == VlkCrypto.ReplayWindow.Result.ACCEPT) {
                                    val pfsDec = triple.third.decryptControl(buf, dp.length)
                                    if (pfsDec != null) {
                                        pfsCamReplay.accept(cseq)
                                        cdec = pfsDec
                                        pendingPfsRx = null
                                        val oldRx = rxCipher
                                        val oldVidRx = rxVideoCipher
                                        val oldCamRx = rxCameraCipher
                                        rxCipher = triple.first
                                        rxVideoCipher = triple.second
                                        rxCameraCipher = triple.third
                                        replay = pfsAudioReplay
                                        videoReplay = pfsVideoReplay
                                        camReplay = pfsCamReplay
                                        expectedSeq = null
                                        lastMetaSeq = 0L
                                        rxPfsPromoted.set(true)
                                        try { oldRx.close() } catch (_: Exception) {}
                                        try { oldVidRx.close() } catch (_: Exception) {}
                                        try { oldCamRx.close() } catch (_: Exception) {}
                                        if (!txPfsPromoted.get()) promoteTxLocked()
                                    }
                                }
                            }
                        }
                        val validCam = cdec ?: continue
                        lastActivity = now
                        camera?.pushIncomingChunk(validCam.payload)
                    }
                    VlkCrypto.PKT_AUDIO -> {
                        val hdr = VlkCrypto.SessionCipher.peekAudioHeader(buf, dp.length) ?: continue
                        var dec: Pair<VlkCrypto.AudioPacketHeader, ByteArray>? = null
                        if (replay.check(hdr.seq) == VlkCrypto.ReplayWindow.Result.ACCEPT) {
                            dec = rxCipher.decryptAudio(buf, dp.length)
                            if (dec != null) replay.accept(hdr.seq)
                        }
                        if (dec == null) {
                            synchronized(ratchetLock) {
                                val triple = pendingPfsRx
                                if (triple != null && pfsAudioReplay.check(hdr.seq) == VlkCrypto.ReplayWindow.Result.ACCEPT) {
                                    val pfsDec = triple.first.decryptAudio(buf, dp.length)
                                    if (pfsDec != null) {
                                        pfsAudioReplay.accept(hdr.seq)
                                        dec = pfsDec
                                        pendingPfsRx = null
                                        val oldRx = rxCipher
                                        val oldVidRx = rxVideoCipher
                                        val oldCamRx = rxCameraCipher
                                        rxCipher = triple.first
                                        rxVideoCipher = triple.second
                                        rxCameraCipher = triple.third
                                        replay = pfsAudioReplay
                                        videoReplay = pfsVideoReplay
                                        camReplay = pfsCamReplay
                                        expectedSeq = null
                                        lastMetaSeq = 0L
                                        rxPfsPromoted.set(true)
                                        try { oldRx.close() } catch (_: Exception) {}
                                        try { oldVidRx.close() } catch (_: Exception) {}
                                        try { oldCamRx.close() } catch (_: Exception) {}
                                        if (!txPfsPromoted.get()) {
                                            promoteTxLocked()
                                        }
                                    }
                                }
                            }
                        }
                        val valid = dec ?: continue
                        lastActivity = now
                        packetsReceived.incrementAndGet()
                        expectedSeq?.let { if (hdr.seq > it) packetsLost.addAndGet(hdr.seq - it) }
                        expectedSeq = hdr.seq + 1L
                        peerMuted = (hdr.flags and FLAG_MUTED) != 0
                        peerDeafened = (hdr.flags and FLAG_DEAFENED) != 0
                        peerPttMode = (hdr.flags and FLAG_PTT_MODE) != 0
                        peerSpeaking = !deafened && !peerMuted && (hdr.flags and FLAG_SPEAKING) != 0

                        if (hdr.codecId != 0 && !warnedCodec) {
                            warnedCodec = true
                            onBanner("warning", "The PC is sending Opus, which this phone can't play. On the PC, set the call codec to PCM and rejoin.")
                        }
                        if (hdr.codecId == 0 && warnedCodec && !clearedCodecWarning) {
                            clearedCodecWarning = true
                            onBanner("success", "PC switched to PCM16 â€” encrypted audio active.")
                        }
                        if (hdr.codecId == 0 && player != null) {
                            val count = try {
                                VlkAudioEngine.pcm16LeBytesToFloats(valid.second, valid.second.size, floats)
                            } finally {
                                Arrays.fill(valid.second, 0.toByte())
                            }
                            val vol = if (deafened) 0f else peerVolume.coerceIn(0f, 2f)
                            var sumSq = 0f; var peak = 0f
                            for (i in 0 until count) {
                                val p = floats[i] * vol
                                val a = abs(p)
                                if (a > peak) peak = a
                                sumSq += p * p
                                val cue = cueSynth.nextSample()
                                shorts[i] = (VlkDsp.softLimitTanh(p + cue).coerceIn(-1f, 1f) * 32767f).toInt().toShort()
                            }
                            val rms = sqrt(sumSq / max(count, 1))
                            peerVu = if (deafened) 0f else ((VlkDsp.linearToDb(max(rms, peak * 0.5f)) + 60f) / 60f).coerceIn(0f, 1f)
                            try { player.write(shorts, 0, count) } catch (_: Exception) {}
                        } else if (player != null && cueSynth.hasActiveCue()) {
                            for (i in 0 until FRAME_SAMPLES) {
                                cueBuf[i] = (VlkDsp.softLimitTanh(cueSynth.nextSample()).coerceIn(-1f, 1f) * 32767f).toInt().toShort()
                            }
                            try { player.write(cueBuf, 0, FRAME_SAMPLES) } catch (_: Exception) {}
                        }
                    }
                    VlkCrypto.PKT_P2P_META -> {
                        val cp = rxCipher.decryptControl(buf, dp.length) ?: continue
                        if (cp.seq <= lastMetaSeq) continue
                        lastMetaSeq = cp.seq
                        lastActivity = now
                        VlkCrypto.decodeP2pMeta(cp.payload)?.let { (flags, name) ->
                            if (name.isNotEmpty()) peerName = name
                            peerMuted = (flags and FLAG_MUTED) != 0
                            peerDeafened = (flags and FLAG_DEAFENED) != 0
                            peerPttMode = (flags and FLAG_PTT_MODE) != 0
                            peerSpeaking = !deafened && !peerMuted && (flags and FLAG_SPEAKING) != 0
                        }
                    }
                    VlkCrypto.PKT_PING -> {
                        val cp = rxCipher.decryptControl(buf, dp.length) ?: continue
                        val pong = synchronized(ratchetLock) {
                            txCipher.encryptControl(VlkCrypto.PKT_PONG, cp.seq, cp.payload)
                        }
                        try { socket.send(DatagramPacket(pong, pong.size, peer)) } catch (_: Exception) {}
                        lastActivity = now
                    }
                    VlkCrypto.PKT_PONG -> {
                        val cp = rxCipher.decryptControl(buf, dp.length) ?: continue
                        if (cp.payload.size >= 8) {
                            val sentUs = VlkCrypto.readLeU64(cp.payload, 0)
                            // Match by single-use echoed timestamp because peer uses its own AEAD tx_ctrl_seq.
                            if (pendingPings.remove(sentUs) != null) {
                                val nowUs = (System.nanoTime() - sessionStartNs) / 1000L
                                rttUs.set((nowUs - sentUs).coerceAtLeast(0L))
                                lastActivity = now
                            }
                        }
                    }
                    VlkCrypto.PKT_DISCONNECT -> {
                        rxCipher.decryptControl(buf, dp.length) ?: continue
                        onBanner("info", "Peer left the call.")
                        callEnded.set(true)
                        break
                    }
                    else -> {
                        // Safely ignore video/camera extension packets
                    }
                }
            }
        }

        // TX loop on current thread
        val dspState = VlkDsp.SharedDspState()
        val dsp = VlkDsp.VoiceDspProcessor(SAMPLE_RATE.toFloat(), 1)
        val shorts = ShortArray(FRAME_SAMPLES)
        val floats = FloatArray(FRAME_SAMPLES)
        val pcmBytes = ByteArray(FRAME_SAMPLES * 2)
        var lastPingMs = 0L
        var lastMetaMs = 0L
        var lastRatchetOfferMs = 0L
        var lastFlags = -1
        var pttHoldMs = 0L
        var lastFrameMs = System.currentTimeMillis()
        val videoQueue = ArrayDeque<ByteArray>()
        var txVideoFrameId = 0
        var txVideoStartedMs = 0L
        val camQueue = ArrayDeque<ByteArray>()
        var txCamFrameId = 0
        var txCamStartedMs = 0L
        try { rec?.startRecording() } catch (_: Exception) {}

        try {
            while (!stopFlag.get() && !callEnded.get()) {
                val now = System.currentTimeMillis()

                // Transmit any pending encrypted camera STOP notices or Camera2 chunks
                camera?.let { cm ->
                    while (true) {
                        val stopPkt = cm.takeStopPacket() ?: break
                        camQueue.clear()
                        val wire = synchronized(ratchetLock) {
                            txCameraCipher.encryptControl(VlkCrypto.PKT_CAMERA, txCamSeq.getAndIncrement(), stopPkt)
                        }
                        try { socket.send(DatagramPacket(wire, wire.size, peer)) } catch (_: Exception) {}
                    }
                    if (cm.isBroadcasting.get()) {
                        // Finish transmitting the current frame before pulling the next (avoids 1 FPS half-frame drops!)
                        if (camQueue.isEmpty() || now - txCamStartedMs > 260L) {
                            cm.takeOutgoingFrame()?.let { frame ->
                                camQueue.clear()
                                txCamFrameId++
                                if (txCamFrameId == 0) txCamFrameId = 1
                                camQueue.addAll(cm.splitFrame(txCamFrameId, frame))
                                txCamStartedMs = now
                            }
                        }
                    } else {
                        camQueue.clear()
                    }
                    val cBurst = when {
                        camQueue.size > 48 -> 40
                        camQueue.size > 16 -> 28
                        else -> 16
                    }
                    for (i in 0 until cBurst) {
                        val chunk = camQueue.pollFirst() ?: break
                        val wire = synchronized(ratchetLock) {
                            txCameraCipher.encryptControl(VlkCrypto.PKT_CAMERA, txCamSeq.getAndIncrement(), chunk)
                        }
                        try { socket.send(DatagramPacket(wire, wire.size, peer)) } catch (_: Exception) {}
                    }
                }

                // Transmit any pending encrypted screen-share STOP notices or MediaProjection chunks
                screenShare?.let { ss ->
                    while (true) {
                        val stopPkt = ss.takeStopPacket() ?: break
                        videoQueue.clear()
                        val wire = synchronized(ratchetLock) {
                            txVideoCipher.encryptControl(VlkCrypto.PKT_VIDEO, txVideoSeq.getAndIncrement(), stopPkt)
                        }
                        try { socket.send(DatagramPacket(wire, wire.size, peer)) } catch (_: Exception) {}
                    }
                    if (ss.isSharing.get()) {
                        // Finish transmitting the current frame before pulling the next (avoids 1 FPS half-frame drops!)
                        if (videoQueue.isEmpty() || now - txVideoStartedMs > 260L) {
                            ss.takeOutgoingFrame()?.let { frame ->
                                videoQueue.clear()
                                txVideoFrameId++
                                if (txVideoFrameId == 0 || txVideoFrameId == -1) txVideoFrameId = 1
                                videoQueue.addAll(ss.splitFrame(txVideoFrameId, frame))
                                txVideoStartedMs = now
                            }
                        }
                    } else {
                        videoQueue.clear()
                    }
                    val burst = when {
                        videoQueue.size > 48 -> 48
                        videoQueue.size > 16 -> 32
                        else -> 16
                    }
                    for (i in 0 until burst) {
                        val chunk = videoQueue.pollFirst() ?: break
                        val wire = synchronized(ratchetLock) {
                            txVideoCipher.encryptControl(VlkCrypto.PKT_VIDEO, txVideoSeq.getAndIncrement(), chunk)
                        }
                        try { socket.send(DatagramPacket(wire, wire.size, peer)) } catch (_: Exception) {}
                    }
                }

                // Drive ephemeral X25519 PFS key exchange during first 4 seconds
                if (!txPfsPromoted.get()) {
                    if (now - sessionStartMs <= 4_000L) {
                        if (now - lastRatchetOfferMs >= 240L) {
                            synchronized(ratchetLock) {
                                initRatchetTxOpt?.let { initTx ->
                                    val offer = ByteArray(33).also {
                                        it[0] = if (pendingPfsRx != null || rxPfsPromoted.get()) 1 else 0
                                        System.arraycopy(myEphPub, 0, it, 1, 32)
                                    }
                                    val wire = initTx.encryptControl(VlkCrypto.PKT_KEY_RATCHET, initRatchetTxSeq++, offer)
                                    try { socket.send(DatagramPacket(wire, wire.size, peer)) } catch (_: Exception) {}
                                }
                            }
                            lastRatchetOfferMs = now
                        }
                    } else {
                        synchronized(ratchetLock) {
                            ephSecretOpt?.close(); ephSecretOpt = null
                            baseKeyOpt?.close(); baseKeyOpt = null
                            initRatchetTxOpt?.close(); initRatchetTxOpt = null
                            initRatchetRxOpt?.close(); initRatchetRxOpt = null
                            pendingPfsTx?.first?.close(); pendingPfsTx?.second?.close(); pendingPfsTx?.third?.close(); pendingPfsTx = null
                            pendingPfsRx?.first?.close(); pendingPfsRx?.second?.close(); pendingPfsRx?.third?.close(); pendingPfsRx = null
                        }
                    }
                } else if (rxPfsPromoted.get()) {
                    synchronized(ratchetLock) {
                        initRatchetTxOpt?.close(); initRatchetTxOpt = null
                        initRatchetRxOpt?.close(); initRatchetRxOpt = null
                    }
                }

                dspState.hpfEnabled = hpfEnabled
                dspState.hpfCutoffHz = 80f
                dspState.gateEnabled = gateEnabled
                dspState.compEnabled = agcLimiterEnabled
                dspState.limiterEnabled = agcLimiterEnabled

                if (now - lastPingMs >= 1000L) {
                    val nowUs = (System.nanoTime() - sessionStartNs) / 1000L
                    pendingPings.entries.removeIf { nowUs - it.value > 10_000_000L }
                    val cseq = ctrlSeq.getAndIncrement()
                    val payload = ByteArray(8).also { VlkCrypto.writeLeU64(it, 0, nowUs) }
                    pendingPings[nowUs] = nowUs
                    val ping = synchronized(ratchetLock) {
                        txCipher.encryptControl(VlkCrypto.PKT_PING, cseq, payload)
                    }
                    try { socket.send(DatagramPacket(ping, ping.size, peer)) } catch (_: Exception) {}
                    lastPingMs = now
                }

                val flags = currentFlags()
                if (flags != lastFlags || now - lastMetaMs >= 1000L) {
                    val meta = synchronized(ratchetLock) {
                        txCipher.encryptControl(VlkCrypto.PKT_P2P_META, ctrlSeq.getAndIncrement(), VlkCrypto.encodeP2pMeta(flags, displayName))
                    }
                    try { socket.send(DatagramPacket(meta, meta.size, peer)) } catch (_: Exception) {}
                    lastFlags = flags; lastMetaMs = now
                }

                if (rec != null) {
                    val read = rec.read(shorts, 0, FRAME_SAMPLES)
                    val afterReadMs = System.currentTimeMillis()
                    val dtMs = (afterReadMs - lastFrameMs).coerceIn(0L, 100L)
                    lastFrameMs = afterReadMs
                    if (read == FRAME_SAMPLES) {
                        VlkAudioEngine.shortsToFloats(shorts, read, floats)
                        dsp.processInPlace(floats, dspState)
                        val levelDb = VlkDsp.linearToDb(max(dspState.txRms, dspState.txPeak * 0.5f))
                        val open = when {
                            muted || deafened -> false
                            pttMode -> {
                                if (pttPressed) { pttHoldMs = pttReleaseMs.toLong(); true }
                                else if (pttHoldMs > 0) { pttHoldMs -= dtMs; true }
                                else false
                            }
                            vadAuto -> levelDb >= -42f
                            else -> levelDb >= vadThresholdDb
                        }
                        if (!open) floats.fill(0f)
                        localSpeaking = open && (dspState.txPeak > 0.012f || dspState.txRms > 0.005f)
                        localVu = if (open) ((levelDb + 60f) / 60f).coerceIn(0f, 1f) else 0f

                        val byteLen = VlkAudioEngine.floatsToPcm16LeBytes(floats, read, pcmBytes)
                        val wire = synchronized(ratchetLock) {
                            txCipher.encryptAudio(txSeq.getAndIncrement(), 0, 1, currentFlags(), pcmBytes, byteLen)
                        }
                        try {
                            socket.send(DatagramPacket(wire, wire.size, peer))
                            packetsSent.incrementAndGet()
                        } catch (_: Exception) {}
                    } else if (read < 0) {
                        try { Thread.sleep(10) } catch (_: InterruptedException) { break }
                    }
                } else {
                    Thread.sleep(10)
                }
            }
        } finally {
            callEnded.set(true)
            pfsActive = false
            try {
                val disc = synchronized(ratchetLock) {
                    txCipher.encryptControl(VlkCrypto.PKT_DISCONNECT, ctrlSeq.getAndIncrement(), "BYE!".toByteArray())
                }
                repeat(3) { try { socket.send(DatagramPacket(disc, disc.size, peer)) } catch (_: Exception) {} }
            } catch (_: Exception) {}
            playCue(VlkAudioEngine.CUE_PEER_LEFT)
            try { rxThread.join(600) } catch (_: InterruptedException) {}
            synchronized(ratchetLock) {
                ephSecretOpt?.close(); ephSecretOpt = null
                baseKeyOpt?.close(); baseKeyOpt = null
                initRatchetTxOpt?.close(); initRatchetTxOpt = null
                initRatchetRxOpt?.close(); initRatchetRxOpt = null
                pendingPfsTx?.first?.close(); pendingPfsTx?.second?.close(); pendingPfsTx?.third?.close(); pendingPfsTx = null
                pendingPfsRx?.first?.close(); pendingPfsRx?.second?.close(); pendingPfsRx?.third?.close(); pendingPfsRx = null
                txCipher.close()
                rxCipher.close()
                txVideoCipher.close()
                rxVideoCipher.close()
                txCameraCipher.close()
                rxCameraCipher.close()
            }
            try { rec?.stop(); rec?.release() } catch (_: Exception) {}
            try { player?.stop(); player?.release() } catch (_: Exception) {}
        }
    }
}
