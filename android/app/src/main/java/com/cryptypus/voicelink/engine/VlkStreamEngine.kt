package com.cryptypus.voicelink.engine

import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.Inet4Address
import java.net.Inet6Address
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.SocketTimeoutException
import java.util.Arrays
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import kotlin.concurrent.thread
import kotlin.math.abs
import kotlin.math.max
import kotlin.math.sqrt

/**
 * UDP:48000 Virtual Microphone Streaming Engine (Host/Sender + Client/Receiver).
 * Exact VLK1 wire protocol compatibility with `voicelink.exe` v1.1.0.
 */
class VlkStreamEngine(
    val dspState: VlkDsp.SharedDspState,
    private val onBanner: (String, String) -> Unit,
    private val onSnapshot: (Map<String, Any?>) -> Unit
) {
    private val stopFlag = AtomicBoolean(true)
    private var worker: Thread? = null

    @Volatile private var stateStr = "disconnected"
    @Volatile private var stateDetail: String? = null
    @Volatile private var peerStr: String? = null
    @Volatile private var fingerprintStr: String? = null
    @Volatile private var activePort = 48000
    @Volatile private var activeDualStack = false
    @Volatile private var activeSampleRate = 48000
    @Volatile private var activeFrameSamples = 256
    @Volatile private var activeChannels = 1
    @Volatile private var activeCodec = "pcm16"

    private val packetsSent = AtomicLong(0)
    private val packetsReceived = AtomicLong(0)
    private val packetsLost = AtomicLong(0)
    private val replayRejected = AtomicLong(0)
    private val authFailures = AtomicLong(0)
    private val underruns = AtomicLong(0)
    private val overflowDrops = AtomicLong(0)
    private val rttUs = AtomicLong(0)
    @Volatile private var bitrateKbps = 0f
    @Volatile private var latencyMs = 0f
    @Volatile private var jitterFillPackets = 0f
    private val jitterTargetPackets = AtomicInteger(3)

    private var telemetryThread: Thread? = null

    fun isRunning(): Boolean = !stopFlag.get()

    fun start(
        mode: String,
        targetHost: String,
        port: Int,
        password: String,
        ipPreference: String,
        sampleRate: Int,
        stereo: Boolean,
        frameSamples: Int,
        codec: String,
        jitterTarget: Int,
        monitorEnabled: Boolean
    ): Boolean {
        stop()
        if (password.trim().length < 4) {
            onBanner("error", "Please enter a session passphrase (at least 4 characters).")
            return false
        }
        if (password.trim().length < 10) {
            onBanner("warning", "Short passphrase (<10 chars) is vulnerable to offline guessing. Use 12+ characters for strong security.")
        }

        resetTelemetry(jitterTarget)
        dspState.monitorEnabled.set(monitorEnabled)
        stopFlag.set(false)
        stateStr = "starting"
        stateDetail = "Initializing..."
        activePort = port
        activeSampleRate = sampleRate
        activeFrameSamples = frameSamples
        activeChannels = if (stereo) 2 else 1
        activeCodec = if (codec == "opus") "pcm16" else "pcm16" // PCM16 lossless default for universal Android parity
        emitSnapshot()

        if (codec == "opus") {
            onBanner("warning", "Android native engine uses lossless PCM16 for exact compatibility with voicelink.exe (Opus fallback).")
        }

        telemetryThread = thread(name = "vlk-stream-tel", isDaemon = true) {
            while (!stopFlag.get()) {
                emitSnapshot()
                try { Thread.sleep(66) } catch (_: InterruptedException) { break }
            }
            emitSnapshot()
        }

        worker = thread(name = "vlk-stream-worker", isDaemon = true) {
            try {
                if (mode == "client") {
                    runClient(port, password, ipPreference, jitterTarget)
                } else {
                    runHost(targetHost, port, password, ipPreference, sampleRate, activeChannels, frameSamples, jitterTarget)
                }
            } catch (e: Exception) {
                if (!stopFlag.get()) {
                    onBanner("error", "Stream error: ${e.message ?: e.javaClass.simpleName}")
                }
            } finally {
                stopFlag.set(true)
                stateStr = "disconnected"
                stateDetail = null
                peerStr = null
                dspState.resetMeters()
                emitSnapshot()
            }
        }
        return true
    }

    fun stop() {
        stopFlag.set(true)
        try { worker?.join(1200) } catch (_: InterruptedException) {}
        try { telemetryThread?.interrupt() } catch (_: Exception) {}
        worker = null
        telemetryThread = null
        stateStr = "disconnected"
        stateDetail = null
        peerStr = null
        dspState.resetMeters()
        emitSnapshot()
    }

    private fun resetTelemetry(jitterTarget: Int) {
        packetsSent.set(0); packetsReceived.set(0); packetsLost.set(0)
        replayRejected.set(0); authFailures.set(0); underruns.set(0); overflowDrops.set(0)
        rttUs.set(0); bitrateKbps = 0f; latencyMs = 0f; jitterFillPackets = 0f
        jitterTargetPackets.set(jitterTarget.coerceIn(1, 12))
        dspState.resetMeters()
    }

    private fun emitSnapshot() {
        onSnapshot(
            mapOf(
                "state" to stateStr,
                "detail" to stateDetail,
                "peer" to peerStr,
                "fingerprint" to fingerprintStr,
                "port" to activePort,
                "dualStack" to activeDualStack,
                "sampleRate" to activeSampleRate,
                "frameSamples" to activeFrameSamples,
                "channels" to activeChannels,
                "codec" to activeCodec,
                "packetsSent" to packetsSent.get().toDouble(),
                "packetsReceived" to packetsReceived.get().toDouble(),
                "packetsLost" to packetsLost.get().toDouble(),
                "replayRejected" to replayRejected.get().toDouble(),
                "authFailures" to authFailures.get().toDouble(),
                "underruns" to underruns.get().toDouble(),
                "overflowDrops" to overflowDrops.get().toDouble(),
                "rttMs" to (rttUs.get() / 1000.0),
                "bitrateKbps" to bitrateKbps.toDouble(),
                "latencyMs" to latencyMs.toDouble(),
                "jitterFillPackets" to jitterFillPackets.toDouble(),
                "jitterTargetPackets" to jitterTargetPackets.get(),
                "inRms" to dspState.inRms.toDouble(),
                "inPeak" to dspState.inPeak.toDouble(),
                "inClip" to dspState.inClip,
                "txRms" to dspState.txRms.toDouble(),
                "txPeak" to dspState.txPeak.toDouble(),
                "txClip" to dspState.txClip,
                "outRms" to dspState.outRms.toDouble(),
                "outPeak" to dspState.outPeak.toDouble(),
                "outClip" to dspState.outClip,
                "compGrDb" to dspState.compGrDb.toDouble(),
                "gateOpen" to dspState.gateOpen,
                "scope" to dspState.readScopeOrdered()
            )
        )
    }

    // ==================== HOST (SENDER: Android Mic -> PC voicelink.exe) ====================

    private fun runHost(
        targetHost: String,
        port: Int,
        password: String,
        ipPref: String,
        sampleRate: Int,
        channels: Int,
        requestedFrameSamples: Int,
        jitterTarget: Int
    ) {
        stateStr = "handshaking"
        stateDetail = "Resolving $targetHost..."
        val targets = resolveTargets(targetHost, port, ipPref)
        if (targets.isEmpty()) {
            onBanner("error", "Could not resolve '$targetHost' with the selected IP preference.")
            return
        }

        // Tailscale 1280B WireGuard MTU guard
        val isTailscale = isTailscaleTarget(targetHost, targets)
        var frameSamples = requestedFrameSamples
        if (isTailscale && frameSamples * channels * 2 > 1024) {
            frameSamples = if (channels == 2) 256 else 512
            onBanner("info", "Tailscale MTU guard: capped PCM16 frame to $frameSamples samples.")
        }
        activeFrameSamples = frameSamples

        val socket = DatagramSocket(null).apply {
            reuseAddress = true
            bind(InetSocketAddress(0))
            sendBufferSize = 256 * 1024
            receiveBufferSize = 256 * 1024
            soTimeout = 120
        }

        try {
            val hostNonce = VlkCrypto.randomBytes(16)
            val hello = VlkCrypto.Handshake.buildHello(hostNonce)
            stateDetail = "Handshaking with ${formatPeer(targets[0])}..."

            val startMs = System.currentTimeMillis()
            val deadlineMs = startMs + 6_000L
            var lastSendMs = 0L
            val recvBuf = ByteArray(2048)
            var challenge: VlkCrypto.ChallengePacket? = null
            var activeTarget: InetSocketAddress? = null

            while (!stopFlag.get() && System.currentTimeMillis() < deadlineMs) {
                val now = System.currentTimeMillis()
                if (now - lastSendMs >= 300L) {
                    val count = if (now - startMs < 150L) 1 else minOf(targets.size, 4)
                    for (i in 0 until count) {
                        try { socket.send(DatagramPacket(hello, hello.size, targets[i])) } catch (_: Exception) {}
                    }
                    lastSendMs = now
                }
                try {
                    val dp = DatagramPacket(recvBuf, recvBuf.size)
                    socket.receive(dp)
                    val rej = VlkCrypto.Handshake.parseAuthReject(recvBuf, dp.length)
                    if (rej != null && rej.first.contentEquals(hostNonce)) {
                        onBanner("error", VlkCrypto.rejectMessage(rej.second))
                        return
                    }
                    val ch = VlkCrypto.Handshake.parseChallenge(recvBuf, dp.length)
                    if (ch != null && ch.hostNonce.contentEquals(hostNonce)) {
                        challenge = ch
                        activeTarget = dp.socketAddress as InetSocketAddress
                        break
                    }
                } catch (_: SocketTimeoutException) {}
            }

            if (stopFlag.get()) return
            val ch = challenge
            val target = activeTarget
            if (ch == null || target == null) {
                onBanner("error", "Handshake timed out waiting for ${formatPeer(targets[0])}. Ensure Receiver is listening and UDP $port is open.")
                return
            }

            stateDetail = "Deriving Argon2id session key..."
            val baseKey = VlkCrypto.SessionKey.derive(password, ch.salt)
            try {
                val audioCfg = VlkCrypto.HandshakeAudioConfig(sampleRate, channels, frameSamples, 0)
                val authReq = VlkCrypto.Handshake.buildAuthResponse(baseKey, hostNonce, ch.serverChallenge, audioCfg)
                val authDeadline = System.currentTimeMillis() + 5_000L
                var lastAuthSend = 0L
                var authenticated = false

                while (!stopFlag.get() && System.currentTimeMillis() < authDeadline) {
                    val now = System.currentTimeMillis()
                    if (now - lastAuthSend >= 300L) {
                        try { socket.send(DatagramPacket(authReq, authReq.size, target)) } catch (_: Exception) {}
                        lastAuthSend = now
                    }
                    try {
                        val dp = DatagramPacket(recvBuf, recvBuf.size)
                        socket.receive(dp)
                        val rej = VlkCrypto.Handshake.parseAuthReject(recvBuf, dp.length)
                        if (rej != null && rej.first.contentEquals(hostNonce)) {
                            authFailures.incrementAndGet()
                            onBanner("error", VlkCrypto.rejectMessage(rej.second))
                            return
                        }
                        if (VlkCrypto.Handshake.verifyAuthOk(baseKey, recvBuf, dp.length, hostNonce, ch.serverChallenge, ch.noncePrefix)) {
                            authenticated = true
                            break
                        }
                    } catch (_: SocketTimeoutException) {}
                }

                if (!authenticated) {
                    if (!stopFlag.get()) onBanner("error", "Authentication confirmation timed out.")
                    return
                }

                val streamKey = baseKey.deriveSessionSubkey(hostNonce, ch.serverChallenge, ch.noncePrefix)
                VlkCrypto.SessionCipher(streamKey, ch.noncePrefix).use { cipher ->
                    val recorder = VlkAudioEngine.createRecorder(sampleRate, channels, frameSamples, voiceComm = false)
                    if (recorder == null) {
                        val disc = cipher.encryptControl(VlkCrypto.PKT_DISCONNECT, 1L, "NO_MIC".toByteArray())
                        repeat(2) { try { socket.send(DatagramPacket(disc, disc.size, target)) } catch (_: Exception) {} }
                        onBanner("error", "Microphone unavailable or permission denied.")
                        return
                    }

                    val monitorTrack = if (dspState.monitorEnabled.get()) {
                        VlkAudioEngine.createPlayer(sampleRate, channels, frameSamples, voiceComm = false)?.apply { play() }
                    } else null

                    fingerprintStr = cipher.fingerprint
                    peerStr = formatPeer(target)
                    stateStr = "live"
                    stateDetail = null
                    onBanner("success", "Encrypted stream live to ${peerStr} (${sampleRate} Hz, key ${cipher.fingerprint})")

                    val dsp = VlkDsp.VoiceDspProcessor(sampleRate.toFloat(), channels)
                    val samplesPerPacket = frameSamples * channels
                    val shortBuf = ShortArray(samplesPerPacket)
                    val monShorts = ShortArray(samplesPerPacket)
                    val floatBuf = FloatArray(samplesPerPacket)
                    val pcmBytes = ByteArray(samplesPerPacket * 2)
                    var seq = 1L
                    var ctrlSeq = 1L
                    val sessionStartNs = System.nanoTime()
                    var lastPingMs = 0L
                    var lastPongMs = System.currentTimeMillis()
                    var bytesSinceTick = 0L
                    var lastRateMs = System.currentTimeMillis()
                    val pendingPings = HashMap<Long, Long>()

                    socket.soTimeout = 1
                    val ctrlRecv = ByteArray(2048)
                    recorder.startRecording()

                    try {
                        while (!stopFlag.get()) {
                            // Drain Pong / Disconnect
                            while (true) {
                                try {
                                    val dp = DatagramPacket(ctrlRecv, ctrlRecv.size)
                                    socket.receive(dp)
                                    val cp = cipher.decryptControl(ctrlRecv, dp.length) ?: continue
                                    when (cp.type) {
                                        VlkCrypto.PKT_PONG -> if (cp.payload.size >= 8) {
                                            val sentUs = VlkCrypto.readLeU64(cp.payload, 0)
                                            // Match by single-use echoed timestamp because peer uses its own AEAD tx_ctrl_seq.
                                            if (pendingPings.remove(sentUs) != null) {
                                                val nowUs = (System.nanoTime() - sessionStartNs) / 1000L
                                                val rtt = (nowUs - sentUs).coerceAtLeast(0L)
                                                rttUs.set(rtt)
                                                lastPongMs = System.currentTimeMillis()
                                                val frameMs = (frameSamples.toFloat() / sampleRate) * 1000f
                                                latencyMs = frameMs * (1f + jitterTarget) + (rtt / 2000f)
                                            }
                                        }
                                        VlkCrypto.PKT_DISCONNECT -> {
                                            onBanner("info", "Receiver closed the session cleanly.")
                                            stopFlag.set(true)
                                            break
                                        }
                                    }
                                } catch (_: SocketTimeoutException) {
                                    break
                                } catch (_: Exception) {
                                    break
                                }
                            }
                            if (stopFlag.get()) break

                            val nowMs = System.currentTimeMillis()
                            if (nowMs - lastPingMs >= 1000L) {
                                val nowUs = (System.nanoTime() - sessionStartNs) / 1000L
                                pendingPings.entries.removeIf { nowUs - it.value > 10_000_000L }
                                val payload = ByteArray(8).also { VlkCrypto.writeLeU64(it, 0, nowUs) }
                                val pingPkt = cipher.encryptControl(VlkCrypto.PKT_PING, ctrlSeq, payload)
                                pendingPings[nowUs] = nowUs
                                ctrlSeq++
                                try { socket.send(DatagramPacket(pingPkt, pingPkt.size, target)) } catch (_: Exception) {}
                                lastPingMs = nowMs

                                if (nowMs - lastPongMs > 8000L) {
                                    onBanner("warning", "Connection to receiver timed out (no keepalive response).")
                                    break
                                }
                            }

                            if (nowMs - lastRateMs >= 1000L) {
                                val dt = (nowMs - lastRateMs) / 1000f
                                bitrateKbps = (bytesSinceTick * 8f) / (dt * 1000f)
                                bytesSinceTick = 0L
                                lastRateMs = nowMs
                            }

                            val read = recorder.read(shortBuf, 0, samplesPerPacket)
                            if (read > 0) {
                                VlkAudioEngine.shortsToFloats(shortBuf, read, floatBuf)
                                if (read == samplesPerPacket) {
                                    dsp.processInPlace(floatBuf, dspState)
                                    if (monitorTrack != null && dspState.monitorEnabled.get()) {
                                        VlkAudioEngine.floatsToShorts(floatBuf, read, monShorts, 0.7f)
                                        try { monitorTrack.write(monShorts, 0, read) } catch (_: Exception) {}
                                    }
                                    val byteLen = VlkAudioEngine.floatsToPcm16LeBytes(floatBuf, read, pcmBytes)
                                    val mutedFlag = if (dspState.isEffectivelyMuted()) 1 else 0
                                    val wire = cipher.encryptAudio(seq, 0, channels, mutedFlag, pcmBytes, byteLen)
                                    try {
                                        socket.send(DatagramPacket(wire, wire.size, target))
                                        packetsSent.incrementAndGet()
                                        bytesSinceTick += wire.size
                                    } catch (_: Exception) {}
                                    seq++
                                }
                            } else if (read < 0) {
                                try { Thread.sleep(10) } catch (_: InterruptedException) { break }
                            }
                        }
                    } finally {
                        try {
                            val disc = cipher.encryptControl(VlkCrypto.PKT_DISCONNECT, ctrlSeq, "BYE!".toByteArray())
                            repeat(3) { try { socket.send(DatagramPacket(disc, disc.size, target)) } catch (_: Exception) {} }
                        } catch (_: Exception) {}
                        try { recorder.stop(); recorder.release() } catch (_: Exception) {}
                        try { monitorTrack?.stop(); monitorTrack?.release() } catch (_: Exception) {}
                    }
                }
            } finally {
                baseKey.close()
            }
        } finally {
            socket.close()
        }
    }

    // ==================== CLIENT (RECEIVER: PC voicelink.exe -> Android Speaker) ====================

    private data class PendingChallenge(
        val hostNonce: ByteArray,
        val serverChallenge: ByteArray,
        val noncePrefix: ByteArray,
        val createdMs: Long
    )

    private fun runClient(port: Int, password: String, ipPref: String, jitterTarget: Int) {
        val socket = DatagramSocket(null).apply {
            reuseAddress = true
            val bindAddr = if (ipPref == "ipv4") InetAddress.getByName("0.0.0.0") else InetAddress.getByName("::")
            try {
                bind(InetSocketAddress(bindAddr, port))
                activeDualStack = bindAddr is Inet6Address
            } catch (_: Exception) {
                bind(InetSocketAddress(port))
                activeDualStack = false
            }
            receiveBufferSize = 256 * 1024
            sendBufferSize = 256 * 1024
            soTimeout = 200
        }

        try {
            stateStr = "handshaking"
            stateDetail = "Preparing Argon2id session key..."
            var sessionSalt = VlkCrypto.randomBytes(16)
            var listenKey = VlkCrypto.SessionKey.derive(password, sessionSalt)
            val rateLimiter = VlkCrypto.AuthRateLimiter()
            val pending = ConcurrentHashMap<String, PendingChallenge>()
            val recvBuf = ByteArray(4096)

            stateStr = "listening"
            stateDetail = null
            fingerprintStr = listenKey.fingerprint
            onBanner("info", "Listening on UDP:$port (${if (activeDualStack) "Dual-Stack IPv6/IPv4" else "IPv4"}, key ${listenKey.fingerprint}).")

            while (!stopFlag.get()) {
                val now = System.currentTimeMillis()
                pending.entries.removeIf { now - it.value.createdMs > 10_000L }

                val dp = DatagramPacket(recvBuf, recvBuf.size)
                try {
                    socket.receive(dp)
                } catch (_: SocketTimeoutException) {
                    continue
                }
                if (!VlkCrypto.hasMagic(recvBuf, dp.length)) continue
                val src = dp.socketAddress as InetSocketAddress
                val srcKey = "${src.address.hostAddress}:${src.port}"

                when (recvBuf[4]) {
                    VlkCrypto.PKT_HELLO -> {
                        val hn = VlkCrypto.Handshake.parseHello(recvBuf, dp.length) ?: continue
                        if (!rateLimiter.isAllowed(src.address)) {
                            val rej = VlkCrypto.Handshake.buildAuthReject(hn, VlkCrypto.REJECT_RATE_LIMITED)
                            try { socket.send(DatagramPacket(rej, rej.size, src)) } catch (_: Exception) {}
                            continue
                        }
                        if (!pending.containsKey(srcKey)) {
                            if (pending.size >= 64) {
                                pending.entries.removeIf { now - it.value.createdMs > 10_000L }
                                if (pending.size >= 64) continue
                            }
                            val srcIp = src.address.hostAddress ?: continue
                            val sameIpCount = pending.keys.count { it.startsWith("$srcIp:") }
                            if (sameIpCount >= 4) continue
                        }
                        val pend = PendingChallenge(hn, VlkCrypto.randomBytes(16), VlkCrypto.randomNoncePrefix(), now)
                        pending[srcKey] = pend
                        val chPkt = VlkCrypto.Handshake.buildChallenge(pend.hostNonce, sessionSalt, pend.serverChallenge, pend.noncePrefix)
                        try { socket.send(DatagramPacket(chPkt, chPkt.size, src)) } catch (_: Exception) {}
                    }
                    VlkCrypto.PKT_AUTH_RESPONSE -> {
                        if (!rateLimiter.isAllowed(src.address)) continue
                        val pend = pending[srcKey] ?: continue
                        val cfg = VlkCrypto.Handshake.verifyAuthResponse(listenKey, recvBuf, dp.length, pend.hostNonce, pend.serverChallenge)
                        if (cfg == null) {
                            authFailures.incrementAndGet()
                            rateLimiter.recordFailure(src.address)
                            val rej = VlkCrypto.Handshake.buildAuthReject(pend.hostNonce, VlkCrypto.REJECT_WRONG_PASSWORD)
                            try { socket.send(DatagramPacket(rej, rej.size, src)) } catch (_: Exception) {}
                            continue
                        }
                        rateLimiter.recordSuccess(src.address)
                        pending.remove(srcKey)
                        val okPkt = VlkCrypto.Handshake.buildAuthOk(listenKey, pend.hostNonce, pend.serverChallenge, pend.noncePrefix)
                        repeat(2) { try { socket.send(DatagramPacket(okPkt, okPkt.size, src)) } catch (_: Exception) {} }

                        val streamKey = listenKey.deriveSessionSubkey(pend.hostNonce, pend.serverChallenge, pend.noncePrefix)
                        VlkCrypto.SessionCipher(streamKey, pend.noncePrefix).use { cipher ->
                            runClientActive(socket, src, cfg, cipher, okPkt, jitterTarget)
                        }
                        if (!stopFlag.get()) {
                            listenKey.close()
                            sessionSalt = VlkCrypto.randomBytes(16)
                            listenKey = VlkCrypto.SessionKey.derive(password, sessionSalt)
                            fingerprintStr = listenKey.fingerprint
                            peerStr = null
                            stateStr = "listening"
                            dspState.resetMeters()
                        }
                    }
                }
            }
            listenKey.close()
        } finally {
            socket.close()
        }
    }

    private fun runClientActive(
        socket: DatagramSocket,
        peer: InetSocketAddress,
        audioCfg: VlkCrypto.HandshakeAudioConfig,
        cipher: VlkCrypto.SessionCipher,
        okPkt: ByteArray,
        jitterTarget: Int
    ) {
        val sr = audioCfg.sampleRate.coerceIn(8000, 96000)
        val ch = audioCfg.channels.coerceIn(1, 2)
        val frame = audioCfg.frameSize.coerceIn(64, 2048)
        activeSampleRate = sr; activeChannels = ch; activeFrameSamples = frame
        val player = VlkAudioEngine.createPlayer(sr, ch, frame, voiceComm = false)
        if (player == null) {
            onBanner("error", "Unable to open Android audio output track.")
            return
        }

        peerStr = formatPeer(peer)
        fingerprintStr = cipher.fingerprint
        stateStr = "live"
        onBanner("success", "Receiving encrypted audio from ${peerStr} ($sr Hz, ${ch}ch, key ${cipher.fingerprint})")

        val replay = VlkCrypto.ReplayWindow()
        var expectedSeq: Long? = null
        var warnedCodec = false
        var clearedCodecWarning = false
        var lastActivity = System.currentTimeMillis()
        var bytesSinceTick = 0L
        var lastRateMs = System.currentTimeMillis()
        val sessionStartMs = System.currentTimeMillis()
        val recvBuf = ByteArray(4096)
        val floatBuf = FloatArray(frame * ch * 2)
        val shortBuf = ShortArray(frame * ch * 2)
        val plc = VlkDsp.PacketLossConcealer()
        var lastAudioMs = 0L
        var packetsInWindow = 0
        socket.soTimeout = 100
        try { player.play() } catch (_: Exception) {}

        try {
            while (!stopFlag.get()) {
                val now = System.currentTimeMillis()
                if (now - lastActivity > 8000L) {
                    onBanner("warning", "Host stream timed out (no packets for 8 seconds).")
                    break
                }
                if (now - lastRateMs >= 1000L) {
                    val dtSec = (now - lastRateMs) / 1000f
                    bitrateKbps = (bytesSinceTick * 8f) / (dtSec * 1000f)
                    val expectedPerSec = sr.toFloat() / frame.toFloat()
                    jitterFillPackets = if (expectedPerSec > 0f && packetsInWindow > 0) {
                        ((packetsInWindow / dtSec) / expectedPerSec * jitterTarget).coerceIn(0f, jitterTarget.toFloat())
                    } else 0f
                    bytesSinceTick = 0L
                    packetsInWindow = 0
                    lastRateMs = now
                }

                val dp = DatagramPacket(recvBuf, recvBuf.size)
                try {
                    socket.receive(dp)
                } catch (_: SocketTimeoutException) {
                    if (lastAudioMs > 0L && now - lastAudioMs > 150L) {
                        underruns.incrementAndGet()
                    }
                    continue
                }
                val srcAddr = dp.socketAddress as? InetSocketAddress ?: continue
                if (!VlkP2pEngine.samePeer(srcAddr, peer) || !VlkCrypto.hasMagic(recvBuf, dp.length)) continue

                when (recvBuf[4]) {
                    VlkCrypto.PKT_AUTH_RESPONSE -> {
                        if (now - sessionStartMs < 4000L) {
                            try { socket.send(DatagramPacket(okPkt, okPkt.size, peer)) } catch (_: Exception) {}
                        }
                    }
                    VlkCrypto.PKT_AUDIO -> {
                        val hdr = VlkCrypto.SessionCipher.peekAudioHeader(recvBuf, dp.length) ?: continue
                        if (replay.check(hdr.seq) != VlkCrypto.ReplayWindow.Result.ACCEPT) {
                            replayRejected.incrementAndGet()
                            continue
                        }
                        val dec = cipher.decryptAudio(recvBuf, dp.length) ?: continue
                        replay.accept(hdr.seq)
                        lastActivity = now
                        lastAudioMs = now
                        packetsInWindow++
                        bytesSinceTick += dp.length
                        packetsReceived.incrementAndGet()

                        expectedSeq?.let { exp ->
                            if (hdr.seq > exp) packetsLost.addAndGet(hdr.seq - exp)
                        }
                        expectedSeq = hdr.seq + 1L

                        if (hdr.codecId != 0) {
                            // Opus is not supported: tell the user once how to fix it
                            if (!warnedCodec) {
                                warnedCodec = true
                                onBanner("warning", "The PC is sending Opus, which this phone can't play. On the PC, choose PCM16 and reconnect.")
                            }
                            continue
                        }
                        if (warnedCodec && !clearedCodecWarning) {
                            clearedCodecWarning = true
                            onBanner("success", "PC switched to PCM16 â€” encrypted audio active.")
                        }
                        val count = try {
                            VlkAudioEngine.pcm16LeBytesToFloats(dec.second, dec.second.size, floatBuf)
                        } finally {
                            Arrays.fill(dec.second, 0.toByte())
                        }
                        val outGain = if (dspState.outputMuted.get()) 0f else dspState.outputGain
                        var sumSq = 0f; var peak = 0f; var clip = false
                        for (i in 0 until count) {
                            val s = plc.onSample(i % ch, floatBuf[i] * outGain).coerceIn(-1f, 1f)
                            floatBuf[i] = s
                            val a = abs(s)
                            if (a > peak) peak = a
                            if (a >= 0.995f) clip = true
                            sumSq += s * s
                        }
                        dspState.outRms = sqrt(sumSq / max(count, 1))
                        dspState.outPeak = peak
                        dspState.outClip = clip
                        dspState.pushScopePeak(peak)

                        VlkAudioEngine.floatsToShorts(floatBuf, count, shortBuf, 1f)
                        try { player.write(shortBuf, 0, count) } catch (_: Exception) {}
                    }
                    VlkCrypto.PKT_PING -> {
                        val cp = cipher.decryptControl(recvBuf, dp.length) ?: continue
                        val pong = cipher.encryptControl(VlkCrypto.PKT_PONG, cp.seq, cp.payload)
                        try { socket.send(DatagramPacket(pong, pong.size, peer)) } catch (_: Exception) {}
                        lastActivity = now
                    }
                    VlkCrypto.PKT_DISCONNECT -> {
                        cipher.decryptControl(recvBuf, dp.length) ?: continue
                        onBanner("info", "Host ended the stream.")
                        break
                    }
                }
            }
        } finally {
            try { player.stop(); player.release() } catch (_: Exception) {}
        }
    }

    companion object {
        fun formatPeer(addr: InetSocketAddress): String {
            val host = addr.address.hostAddress?.substringBefore('%') ?: "?"
            return if (addr.address is Inet6Address) "[$host]:${addr.port}" else "$host:${addr.port}"
        }

        fun resolveTargets(rawHost: String, port: Int, ipPref: String): List<InetSocketAddress> {
            val trimmed = rawHost.trim().trim('[', ']')
            if (trimmed.isEmpty()) return emptyList()
            val all = try {
                InetAddress.getAllByName(trimmed)
            } catch (_: Exception) {
                return emptyList()
            }
            val v6 = all.filterIsInstance<Inet6Address>().map { InetSocketAddress(it, port) }
            val v4 = all.filterIsInstance<Inet4Address>().map { InetSocketAddress(it, port) }
            return when (ipPref) {
                "ipv6" -> v6
                "ipv4" -> v4
                else -> v6 + v4 // Happy Eyeballs: IPv6 first, IPv4 fallback
            }
        }

        fun isTailscaleTarget(host: String, addrs: List<InetSocketAddress>): Boolean {
            if (host.contains(".ts.net", ignoreCase = true)) return true
            return addrs.any { addr ->
                val a = addr.address
                if (a is Inet4Address) {
                    val b = a.address
                    val first = b[0].toInt() and 0xFF
                    val second = b[1].toInt() and 0xFF
                    first == 100 && second in 64..127
                } else false
            }
        }
    }
}
