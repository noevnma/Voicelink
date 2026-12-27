package com.cryptypus.voicelink.engine

import org.bouncycastle.crypto.generators.Argon2BytesGenerator
import org.bouncycastle.crypto.modes.ChaCha20Poly1305
import org.bouncycastle.crypto.params.AEADParameters
import org.bouncycastle.crypto.params.Argon2Parameters
import org.bouncycastle.crypto.params.KeyParameter
import java.io.Closeable
import java.net.InetAddress
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.security.SecureRandom
import java.util.Arrays

/**
 * Exact Kotlin port of VoiceLink's `src/crypto.rs` (VLK1 wire protocol).
 * Interoperates byte-for-byte with `voicelink.exe` v1.1.0.
 */
object VlkCrypto {
    val PROTOCOL_MAGIC = byteArrayOf('V'.code.toByte(), 'L'.code.toByte(), 'K'.code.toByte(), '1'.code.toByte())
    const val AUDIO_HEADER_LEN = 16
    const val CONTROL_HEADER_LEN = 13
    const val AEAD_TAG_LEN = 16

    const val PKT_HELLO: Byte = 0x01
    const val PKT_CHALLENGE: Byte = 0x02
    const val PKT_AUTH_RESPONSE: Byte = 0x03
    const val PKT_AUTH_OK: Byte = 0x04
    const val PKT_AUTH_REJECT: Byte = 0x05
    const val PKT_AUDIO: Byte = 0x10
    const val PKT_PING: Byte = 0x11
    const val PKT_PONG: Byte = 0x12
    const val PKT_DISCONNECT: Byte = 0x13
    const val PKT_P2P_META: Byte = 0x15
    const val PKT_VIDEO: Byte = 0x16
    const val PKT_KEY_RATCHET: Byte = 0x17
    const val PKT_CAMERA: Byte = 0x18

    const val REJECT_WRONG_PASSWORD: Byte = 1
    const val REJECT_RATE_LIMITED: Byte = 2
    const val REJECT_SESSION_BUSY: Byte = 3
    const val REJECT_PROTOCOL_MISMATCH: Byte = 4

    fun rejectMessage(reason: Byte): String = when (reason) {
        REJECT_WRONG_PASSWORD -> "Authentication rejected: incorrect password."
        REJECT_RATE_LIMITED -> "Too many failed attempts â€” temporarily rate-limited by receiver."
        REJECT_SESSION_BUSY -> "Receiver already has an active streaming session."
        else -> "Protocol or audio configuration mismatch."
    }

    private val rng = SecureRandom()

    fun randomBytes(size: Int): ByteArray = ByteArray(size).also { rng.nextBytes(it) }

    fun randomNoncePrefix(): ByteArray {
        val out = randomBytes(4)
        out[0] = (out[0].toInt() and 0x7F).toByte()
        return out
    }

    /**
     * Exact match to `p2p_call.rs::directional_nonce_prefixes`.
     * Returns Pair(hostPrefix, joinerPrefix).
     */
    fun directionalNoncePrefixes(base: ByteArray): Pair<ByteArray, ByteArray> {
        val hostPrefix = base.copyOf(4)
        hostPrefix[0] = (hostPrefix[0].toInt() and 0x3F).toByte()
        hostPrefix[1] = (hostPrefix[1].toInt() and 0x7F).toByte()

        val joinerPrefix = hostPrefix.copyOf(4)
        joinerPrefix[0] = (joinerPrefix[0].toInt() or 0x40).toByte()
        joinerPrefix[1] = (joinerPrefix[1].toInt() or 0x80).toByte()

        return Pair(hostPrefix, joinerPrefix)
    }

    fun hasMagic(pkt: ByteArray, len: Int = pkt.size): Boolean {
        return len >= 5 &&
            pkt[0] == PROTOCOL_MAGIC[0] &&
            pkt[1] == PROTOCOL_MAGIC[1] &&
            pkt[2] == PROTOCOL_MAGIC[2] &&
            pkt[3] == PROTOCOL_MAGIC[3]
    }

    fun aeadEncrypt(key: ByteArray, nonce12: ByteArray, plaintext: ByteArray, aad: ByteArray): ByteArray {
        val cipher = ChaCha20Poly1305()
        cipher.init(true, AEADParameters(KeyParameter(key), 128, nonce12, aad))
        val out = ByteArray(cipher.getOutputSize(plaintext.size))
        var len = cipher.processBytes(plaintext, 0, plaintext.size, out, 0)
        len += cipher.doFinal(out, len)
        return if (len == out.size) out else out.copyOf(len)
    }

    fun aeadDecrypt(key: ByteArray, nonce12: ByteArray, ciphertextAndTag: ByteArray, aad: ByteArray): ByteArray? {
        if (ciphertextAndTag.size < AEAD_TAG_LEN) return null
        return try {
            val cipher = ChaCha20Poly1305()
            cipher.init(false, AEADParameters(KeyParameter(key), 128, nonce12, aad))
            val out = ByteArray(cipher.getOutputSize(ciphertextAndTag.size))
            var len = cipher.processBytes(ciphertextAndTag, 0, ciphertextAndTag.size, out, 0)
            len += cipher.doFinal(out, len)
            if (len == out.size) out else out.copyOf(len)
        } catch (_: Exception) {
            null
        }
    }

    fun writeLeU64(buf: ByteArray, offset: Int, value: Long) {
        var v = value
        for (i in 0 until 8) {
            buf[offset + i] = (v and 0xFFL).toByte()
            v = v ushr 8
        }
    }

    fun readLeU64(buf: ByteArray, offset: Int): Long {
        var v = 0L
        for (i in 7 downTo 0) {
            v = (v shl 8) or (buf[offset + i].toLong() and 0xFFL)
        }
        return v
    }

    fun writeLeU32(buf: ByteArray, offset: Int, value: Int) {
        buf[offset] = (value and 0xFF).toByte()
        buf[offset + 1] = ((value ushr 8) and 0xFF).toByte()
        buf[offset + 2] = ((value ushr 16) and 0xFF).toByte()
        buf[offset + 3] = ((value ushr 24) and 0xFF).toByte()
    }

    fun readLeU32(buf: ByteArray, offset: Int): Int {
        return (buf[offset].toInt() and 0xFF) or
            ((buf[offset + 1].toInt() and 0xFF) shl 8) or
            ((buf[offset + 2].toInt() and 0xFF) shl 16) or
            ((buf[offset + 3].toInt() and 0xFF) shl 24)
    }

    fun writeLeU16(buf: ByteArray, offset: Int, value: Int) {
        buf[offset] = (value and 0xFF).toByte()
        buf[offset + 1] = ((value ushr 8) and 0xFF).toByte()
    }

    fun readLeU16(buf: ByteArray, offset: Int): Int {
        return (buf[offset].toInt() and 0xFF) or
            ((buf[offset + 1].toInt() and 0xFF) shl 8)
    }

    data class AudioPacketHeader(
        val codecId: Int,
        val channels: Int,
        val flags: Int,
        val seq: Long
    )

    data class HandshakeAudioConfig(
        val sampleRate: Int,
        val channels: Int,
        val frameSize: Int,
        val codecId: Int
    )

    data class ChallengePacket(
        val hostNonce: ByteArray,
        val salt: ByteArray,
        val serverChallenge: ByteArray,
        val noncePrefix: ByteArray
    )

    data class ControlPacket(
        val type: Byte,
        val seq: Long,
        val payload: ByteArray
    )

    /** 256-bit key wiped on close(). */
    class SessionKey private constructor(
        private val bytes: ByteArray,
        val fingerprint: String
    ) : Closeable {

        fun rawCopy(): ByteArray = bytes.copyOf()

        fun cloneKey(): SessionKey = SessionKey(bytes.copyOf(), fingerprint)

        fun deriveSessionSubkey(
            hostNonce: ByteArray,
            serverChallenge: ByteArray,
            noncePrefix: ByteArray
        ): SessionKey {
            val aad = ByteArray(21 + 16 + 16 + 4)
            val label1 = "VOICELINK-SUBKEY-1-V1".toByteArray(Charsets.US_ASCII)
            System.arraycopy(label1, 0, aad, 0, 21)
            System.arraycopy(hostNonce, 0, aad, 21, 16)
            System.arraycopy(serverChallenge, 0, aad, 37, 16)
            System.arraycopy(noncePrefix, 0, aad, 53, 4)

            val n1 = ByteArray(12)
            n1[0] = 0xC1.toByte()
            System.arraycopy(hostNonce, 0, n1, 1, 11)
            val t1 = aeadEncrypt(bytes, n1, ByteArray(0), aad)

            val label2 = "VOICELINK-SUBKEY-2-V1".toByteArray(Charsets.US_ASCII)
            System.arraycopy(label2, 0, aad, 0, 21)
            val n2 = ByteArray(12)
            n2[0] = 0xC2.toByte()
            System.arraycopy(serverChallenge, 0, n2, 1, 11)
            val t2 = aeadEncrypt(bytes, n2, ByteArray(0), aad)

            val raw = ByteArray(32)
            System.arraycopy(t1, 0, raw, 0, 16)
            System.arraycopy(t2, 0, raw, 16, 16)
            return fromRaw(raw)
        }

        /**
         * Derive forward-secret P2P audio key bound to an ephemeral X25519 exchange.
         * Exact wire-compatible match to Rust `SessionKey::derive_pfs_subkeys`.
         */
        fun derivePfsAudioKey(
            sharedSecret: ByteArray,
            hostEphPub: ByteArray,
            joinerEphPub: ByteArray
        ): SessionKey {
            val aad = ByteArray(21 + 32 + 32 + 32)
            try {
                val label1 = "VOICELINK-PFSAUD-1-V1".toByteArray(Charsets.US_ASCII)
                System.arraycopy(label1, 0, aad, 0, 21)
                System.arraycopy(sharedSecret, 0, aad, 21, 32)
                System.arraycopy(hostEphPub, 0, aad, 53, 32)
                System.arraycopy(joinerEphPub, 0, aad, 85, 32)

                val n1 = ByteArray(12)
                n1[0] = 0xD1.toByte()
                System.arraycopy(hostEphPub, 0, n1, 1, 11)
                val t1 = aeadEncrypt(bytes, n1, ByteArray(0), aad)

                val label2 = "VOICELINK-PFSAUD-2-V1".toByteArray(Charsets.US_ASCII)
                System.arraycopy(label2, 0, aad, 0, 21)
                val n2 = ByteArray(12)
                n2[0] = 0xD2.toByte()
                System.arraycopy(joinerEphPub, 0, n2, 1, 11)
                val t2 = aeadEncrypt(bytes, n2, ByteArray(0), aad)

                val raw = ByteArray(32)
                System.arraycopy(t1, 0, raw, 0, 16)
                System.arraycopy(t2, 0, raw, 16, 16)
                return fromRaw(raw)
            } finally {
                Arrays.fill(aad, 0.toByte())
            }
        }

        /** Derive domain-separated 256-bit subkey dedicated to encrypted video/screen-share chunks. */
        fun deriveVideoSubkey(noncePrefix: ByteArray): SessionKey {
            val aad = ByteArray(21 + 4)
            val label1 = "VOICELINK-VIDKEY-1-V1".toByteArray(Charsets.US_ASCII)
            System.arraycopy(label1, 0, aad, 0, 21)
            System.arraycopy(noncePrefix, 0, aad, 21, 4)

            val n1 = ByteArray(12)
            n1[0] = 0xC3.toByte()
            System.arraycopy(noncePrefix, 0, n1, 1, 4)
            val t1 = aeadEncrypt(bytes, n1, ByteArray(0), aad)

            val label2 = "VOICELINK-VIDKEY-2-V1".toByteArray(Charsets.US_ASCII)
            System.arraycopy(label2, 0, aad, 0, 21)
            val n2 = ByteArray(12)
            n2[0] = 0xC4.toByte()
            System.arraycopy(noncePrefix, 0, n2, 1, 4)
            val t2 = aeadEncrypt(bytes, n2, ByteArray(0), aad)

            val raw = ByteArray(32)
            System.arraycopy(t1, 0, raw, 0, 16)
            System.arraycopy(t2, 0, raw, 16, 16)
            return fromRaw(raw)
        }

        /** Derive forward-secret video/screen-share key bound to an ephemeral X25519 exchange. */
        fun derivePfsVideoKey(
            sharedSecret: ByteArray,
            hostEphPub: ByteArray,
            joinerEphPub: ByteArray
        ): SessionKey {
            val aad = ByteArray(21 + 32 + 32 + 32)
            try {
                val label1 = "VOICELINK-PFSVID-1-V1".toByteArray(Charsets.US_ASCII)
                System.arraycopy(label1, 0, aad, 0, 21)
                System.arraycopy(sharedSecret, 0, aad, 21, 32)
                System.arraycopy(hostEphPub, 0, aad, 53, 32)
                System.arraycopy(joinerEphPub, 0, aad, 85, 32)

                val n1 = ByteArray(12)
                n1[0] = 0xD3.toByte()
                System.arraycopy(hostEphPub, 0, n1, 1, 11)
                val t1 = aeadEncrypt(bytes, n1, ByteArray(0), aad)

                val label2 = "VOICELINK-PFSVID-2-V1".toByteArray(Charsets.US_ASCII)
                System.arraycopy(label2, 0, aad, 0, 21)
                val n2 = ByteArray(12)
                n2[0] = 0xD4.toByte()
                System.arraycopy(joinerEphPub, 0, n2, 1, 11)
                val t2 = aeadEncrypt(bytes, n2, ByteArray(0), aad)

                val raw = ByteArray(32)
                System.arraycopy(t1, 0, raw, 0, 16)
                System.arraycopy(t2, 0, raw, 16, 16)
                return fromRaw(raw)
            } finally {
                Arrays.fill(aad, 0.toByte())
            }
        }

        /** Derive domain-separated 256-bit subkey dedicated to encrypted camera frames. */
        fun deriveCameraSubkey(noncePrefix: ByteArray): SessionKey {
            val aad = ByteArray(21 + 4)
            val label1 = "VOICELINK-CAMKEY-1-V1".toByteArray(Charsets.US_ASCII)
            System.arraycopy(label1, 0, aad, 0, 21)
            System.arraycopy(noncePrefix, 0, aad, 21, 4)

            val n1 = ByteArray(12)
            n1[0] = 0xC5.toByte()
            System.arraycopy(noncePrefix, 0, n1, 1, 4)
            val t1 = aeadEncrypt(bytes, n1, ByteArray(0), aad)

            val label2 = "VOICELINK-CAMKEY-2-V1".toByteArray(Charsets.US_ASCII)
            System.arraycopy(label2, 0, aad, 0, 21)
            val n2 = ByteArray(12)
            n2[0] = 0xC6.toByte()
            System.arraycopy(noncePrefix, 0, n2, 1, 4)
            val t2 = aeadEncrypt(bytes, n2, ByteArray(0), aad)

            val raw = ByteArray(32)
            System.arraycopy(t1, 0, raw, 0, 16)
            System.arraycopy(t2, 0, raw, 16, 16)
            return fromRaw(raw)
        }

        /** Derive forward-secret camera subkey bound to an ephemeral X25519 exchange. */
        fun derivePfsCameraKey(
            sharedSecret: ByteArray,
            hostEphPub: ByteArray,
            joinerEphPub: ByteArray
        ): SessionKey {
            val aad = ByteArray(21 + 32 + 32 + 32)
            try {
                val label1 = "VOICELINK-PFSCAM-1-V1".toByteArray(Charsets.US_ASCII)
                System.arraycopy(label1, 0, aad, 0, 21)
                System.arraycopy(sharedSecret, 0, aad, 21, 32)
                System.arraycopy(hostEphPub, 0, aad, 53, 32)
                System.arraycopy(joinerEphPub, 0, aad, 85, 32)

                val n1 = ByteArray(12)
                n1[0] = 0xD5.toByte()
                System.arraycopy(hostEphPub, 0, n1, 1, 11)
                val t1 = aeadEncrypt(bytes, n1, ByteArray(0), aad)

                val label2 = "VOICELINK-PFSCAM-2-V1".toByteArray(Charsets.US_ASCII)
                System.arraycopy(label2, 0, aad, 0, 21)
                val n2 = ByteArray(12)
                n2[0] = 0xD6.toByte()
                System.arraycopy(joinerEphPub, 0, n2, 1, 11)
                val t2 = aeadEncrypt(bytes, n2, ByteArray(0), aad)

                val raw = ByteArray(32)
                System.arraycopy(t1, 0, raw, 0, 16)
                System.arraycopy(t2, 0, raw, 16, 16)
                return fromRaw(raw)
            } finally {
                Arrays.fill(aad, 0.toByte())
            }
        }

        override fun close() {
            Arrays.fill(bytes, 0.toByte())
        }

        companion object {
            /** Argon2id (v0x13, 19456 KiB, 2 iterations, 1 lane, 32-byte key). */
            fun derive(password: String, salt: ByteArray): SessionKey {
                val params = Argon2Parameters.Builder(Argon2Parameters.ARGON2_id)
                    .withVersion(Argon2Parameters.ARGON2_VERSION_13)
                    .withSalt(salt)
                    .withMemoryAsKB(19_456)
                    .withIterations(2)
                    .withParallelism(1)
                    .build()
                val gen = Argon2BytesGenerator()
                gen.init(params)
                val pwBytes = password.toByteArray(Charsets.UTF_8)
                val raw = ByteArray(32)
                try {
                    gen.generateBytes(pwBytes, raw)
                } finally {
                    Arrays.fill(pwBytes, 0.toByte())
                }
                return fromRaw(raw)
            }

            fun fromRaw(raw: ByteArray): SessionKey {
                val fpNonce = ByteArray(12) { 0xF0.toByte() }
                val fpAad = "VOICELINK-KEY-FINGERPRINT-V1".toByteArray(Charsets.US_ASCII)
                val fpTag = aeadEncrypt(raw, fpNonce, ByteArray(0), fpAad)
                val fp = String.format(
                    "%02X%02X-%02X%02X",
                    fpTag[0].toInt() and 0xFF,
                    fpTag[1].toInt() and 0xFF,
                    fpTag[2].toInt() and 0xFF,
                    fpTag[3].toInt() and 0xFF
                )
                return SessionKey(raw, fp)
            }
        }
    }

    /** Active AEAD session cipher for one direction. */
    class SessionCipher(
        private val key: SessionKey,
        prefix: ByteArray
    ) : Closeable {
        private val noncePrefix: ByteArray = prefix.copyOf(4).also {
            it[0] = (it[0].toInt() and 0x7F).toByte()
        }
        private val keyBytes: ByteArray = key.rawCopy()
        val fingerprint: String get() = key.fingerprint

        private fun buildAudioNonce(seq: Long): ByteArray {
            val n = ByteArray(12)
            System.arraycopy(noncePrefix, 0, n, 0, 4)
            writeLeU64(n, 4, seq)
            return n
        }

        private fun buildControlNonce(domain: Byte, seq: Long): ByteArray {
            val n = ByteArray(12)
            n[0] = domain
            n[1] = noncePrefix[1]
            n[2] = noncePrefix[2]
            n[3] = noncePrefix[3]
            writeLeU64(n, 4, seq)
            return n
        }

        fun encryptAudio(
            seq: Long,
            codecId: Int,
            channels: Int,
            flags: Int,
            plaintext: ByteArray,
            plaintextLen: Int = plaintext.size
        ): ByteArray {
            val header = ByteArray(AUDIO_HEADER_LEN)
            System.arraycopy(PROTOCOL_MAGIC, 0, header, 0, 4)
            header[4] = PKT_AUDIO
            header[5] = codecId.toByte()
            header[6] = channels.toByte()
            header[7] = flags.toByte()
            writeLeU64(header, 8, seq)

            val nonce = buildAudioNonce(seq)
            val cipher = ChaCha20Poly1305()
            cipher.init(true, AEADParameters(KeyParameter(keyBytes), 128, nonce, header))
            val out = ByteArray(AUDIO_HEADER_LEN + plaintextLen + AEAD_TAG_LEN)
            System.arraycopy(header, 0, out, 0, AUDIO_HEADER_LEN)
            var off = cipher.processBytes(plaintext, 0, plaintextLen, out, AUDIO_HEADER_LEN)
            cipher.doFinal(out, AUDIO_HEADER_LEN + off)
            return out
        }

        fun decryptAudio(pkt: ByteArray, len: Int = pkt.size): Pair<AudioPacketHeader, ByteArray>? {
            val hdr = peekAudioHeader(pkt, len) ?: return null
            val header = pkt.copyOfRange(0, AUDIO_HEADER_LEN)
            val ctLen = len - AUDIO_HEADER_LEN
            val ct = pkt.copyOfRange(AUDIO_HEADER_LEN, AUDIO_HEADER_LEN + ctLen)
            val pt = aeadDecrypt(keyBytes, buildAudioNonce(hdr.seq), ct, header) ?: return null
            return Pair(hdr, pt)
        }

        fun encryptControl(pktType: Byte, seq: Long, payload: ByteArray): ByteArray {
            val domain = controlDomain(pktType) ?: error("Invalid control packet type")
            val header = ByteArray(CONTROL_HEADER_LEN)
            System.arraycopy(PROTOCOL_MAGIC, 0, header, 0, 4)
            header[4] = pktType
            writeLeU64(header, 5, seq)

            val ct = aeadEncrypt(keyBytes, buildControlNonce(domain, seq), payload, header)
            val out = ByteArray(CONTROL_HEADER_LEN + ct.size)
            System.arraycopy(header, 0, out, 0, CONTROL_HEADER_LEN)
            System.arraycopy(ct, 0, out, CONTROL_HEADER_LEN, ct.size)
            return out
        }

        fun decryptControl(pkt: ByteArray, len: Int = pkt.size): ControlPacket? {
            if (len < CONTROL_HEADER_LEN + AEAD_TAG_LEN || !hasMagic(pkt, len)) return null
            val pktType = pkt[4]
            val domain = controlDomain(pktType) ?: return null
            val seq = readLeU64(pkt, 5)
            val header = pkt.copyOfRange(0, CONTROL_HEADER_LEN)
            val ct = pkt.copyOfRange(CONTROL_HEADER_LEN, len)
            val pt = aeadDecrypt(keyBytes, buildControlNonce(domain, seq), ct, header) ?: return null
            return ControlPacket(pktType, seq, pt)
        }

        override fun close() {
            Arrays.fill(keyBytes, 0.toByte())
            key.close()
        }

        companion object {
            private fun controlDomain(type: Byte): Byte? = when (type) {
                PKT_PING -> 0xB1.toByte()
                PKT_PONG -> 0xB2.toByte()
                PKT_DISCONNECT -> 0xB3.toByte()
                PKT_P2P_META -> 0xB5.toByte()
                PKT_VIDEO -> 0xB6.toByte()
                PKT_KEY_RATCHET -> 0xB7.toByte()
                PKT_CAMERA -> 0xB8.toByte()
                else -> null
            }

            fun peekControlSeq(pkt: ByteArray, len: Int = pkt.size): Long? {
                if (len < CONTROL_HEADER_LEN + AEAD_TAG_LEN || !hasMagic(pkt, len)) return null
                return readLeU64(pkt, 5)
            }

            fun peekAudioHeader(pkt: ByteArray, len: Int = pkt.size): AudioPacketHeader? {
                if (len < AUDIO_HEADER_LEN + AEAD_TAG_LEN) return null
                if (!hasMagic(pkt, len) || pkt[4] != PKT_AUDIO) return null
                return AudioPacketHeader(
                    codecId = pkt[5].toInt() and 0xFF,
                    channels = pkt[6].toInt() and 0xFF,
                    flags = pkt[7].toInt() and 0xFF,
                    seq = readLeU64(pkt, 8)
                )
            }
        }
    }

    /** Exact VLK1 Handshake packet builders and verifiers. */
    object Handshake {
        fun buildHello(hostNonce: ByteArray): ByteArray {
            val out = ByteArray(21)
            System.arraycopy(PROTOCOL_MAGIC, 0, out, 0, 4)
            out[4] = PKT_HELLO
            System.arraycopy(hostNonce, 0, out, 5, 16)
            return out
        }

        fun parseHello(pkt: ByteArray, len: Int = pkt.size): ByteArray? {
            if (len != 21 || !hasMagic(pkt, len) || pkt[4] != PKT_HELLO) return null
            return pkt.copyOfRange(5, 21)
        }

        fun buildChallenge(
            hostNonce: ByteArray,
            salt: ByteArray,
            serverChallenge: ByteArray,
            noncePrefix: ByteArray
        ): ByteArray {
            val out = ByteArray(57)
            System.arraycopy(PROTOCOL_MAGIC, 0, out, 0, 4)
            out[4] = PKT_CHALLENGE
            System.arraycopy(hostNonce, 0, out, 5, 16)
            System.arraycopy(salt, 0, out, 21, 16)
            System.arraycopy(serverChallenge, 0, out, 37, 16)
            System.arraycopy(noncePrefix, 0, out, 53, 4)
            return out
        }

        fun parseChallenge(pkt: ByteArray, len: Int = pkt.size): ChallengePacket? {
            if (len != 57 || !hasMagic(pkt, len) || pkt[4] != PKT_CHALLENGE) return null
            return ChallengePacket(
                hostNonce = pkt.copyOfRange(5, 21),
                salt = pkt.copyOfRange(21, 37),
                serverChallenge = pkt.copyOfRange(37, 53),
                noncePrefix = pkt.copyOfRange(53, 57)
            )
        }

        fun buildAuthResponse(
            key: SessionKey,
            hostNonce: ByteArray,
            serverChallenge: ByteArray,
            audioCfg: HandshakeAudioConfig
        ): ByteArray {
            val pt = ByteArray(24)
            System.arraycopy(serverChallenge, 0, pt, 0, 16)
            writeLeU32(pt, 16, audioCfg.sampleRate)
            pt[20] = audioCfg.channels.toByte()
            writeLeU16(pt, 21, audioCfg.frameSize)
            pt[23] = audioCfg.codecId.toByte()

            val nonce = ByteArray(12)
            nonce[0] = 0xA1.toByte()
            System.arraycopy(hostNonce, 0, nonce, 4, 8)

            val label = "VOICELINK-AUTH-REQ-V1".toByteArray(Charsets.US_ASCII)
            val aad = ByteArray(label.size + 32)
            System.arraycopy(label, 0, aad, 0, label.size)
            System.arraycopy(hostNonce, 0, aad, label.size, 16)
            System.arraycopy(serverChallenge, 0, aad, label.size + 16, 16)

            val keyRaw = key.rawCopy()
            val ct = try {
                aeadEncrypt(keyRaw, nonce, pt, aad)
            } finally {
                Arrays.fill(keyRaw, 0.toByte())
            }
            val out = ByteArray(21 + ct.size)
            System.arraycopy(PROTOCOL_MAGIC, 0, out, 0, 4)
            out[4] = PKT_AUTH_RESPONSE
            System.arraycopy(hostNonce, 0, out, 5, 16)
            System.arraycopy(ct, 0, out, 21, ct.size)
            return out
        }

        fun verifyAuthResponse(
            key: SessionKey,
            pkt: ByteArray,
            len: Int,
            expectedHostNonce: ByteArray,
            expectedServerChallenge: ByteArray
        ): HandshakeAudioConfig? {
            if (len != 21 + 24 + AEAD_TAG_LEN || !hasMagic(pkt, len) || pkt[4] != PKT_AUTH_RESPONSE) return null
            if (!pkt.copyOfRange(5, 21).contentEquals(expectedHostNonce)) return null

            val nonce = ByteArray(12)
            nonce[0] = 0xA1.toByte()
            System.arraycopy(expectedHostNonce, 0, nonce, 4, 8)

            val label = "VOICELINK-AUTH-REQ-V1".toByteArray(Charsets.US_ASCII)
            val aad = ByteArray(label.size + 32)
            System.arraycopy(label, 0, aad, 0, label.size)
            System.arraycopy(expectedHostNonce, 0, aad, label.size, 16)
            System.arraycopy(expectedServerChallenge, 0, aad, label.size + 16, 16)

            val keyRaw = key.rawCopy()
            val pt = try {
                aeadDecrypt(keyRaw, nonce, pkt.copyOfRange(21, len), aad)
            } finally {
                Arrays.fill(keyRaw, 0.toByte())
            } ?: return null

            if (pt.size != 24 || !pt.copyOfRange(0, 16).contentEquals(expectedServerChallenge)) return null
            return HandshakeAudioConfig(
                sampleRate = readLeU32(pt, 16),
                channels = pt[20].toInt() and 0xFF,
                frameSize = readLeU16(pt, 21),
                codecId = pt[23].toInt() and 0xFF
            )
        }

        fun buildAuthOk(
            key: SessionKey,
            hostNonce: ByteArray,
            serverChallenge: ByteArray,
            noncePrefix: ByteArray
        ): ByteArray {
            val nonce = ByteArray(12)
            nonce[0] = 0xA2.toByte()
            System.arraycopy(serverChallenge, 0, nonce, 4, 8)

            val label = "VOICELINK-AUTH-OK-V1".toByteArray(Charsets.US_ASCII)
            val aad = ByteArray(label.size + 16 + 16 + 4)
            System.arraycopy(label, 0, aad, 0, label.size)
            System.arraycopy(hostNonce, 0, aad, label.size, 16)
            System.arraycopy(serverChallenge, 0, aad, label.size + 16, 16)
            System.arraycopy(noncePrefix, 0, aad, label.size + 32, 4)

            val keyRaw = key.rawCopy()
            val ct = try {
                aeadEncrypt(keyRaw, nonce, hostNonce, aad)
            } finally {
                Arrays.fill(keyRaw, 0.toByte())
            }
            val out = ByteArray(5 + ct.size)
            System.arraycopy(PROTOCOL_MAGIC, 0, out, 0, 4)
            out[4] = PKT_AUTH_OK
            System.arraycopy(ct, 0, out, 5, ct.size)
            return out
        }

        fun verifyAuthOk(
            key: SessionKey,
            pkt: ByteArray,
            len: Int,
            expectedHostNonce: ByteArray,
            expectedServerChallenge: ByteArray,
            expectedNoncePrefix: ByteArray
        ): Boolean {
            if (len != 5 + 16 + AEAD_TAG_LEN || !hasMagic(pkt, len) || pkt[4] != PKT_AUTH_OK) return false
            val nonce = ByteArray(12)
            nonce[0] = 0xA2.toByte()
            System.arraycopy(expectedServerChallenge, 0, nonce, 4, 8)

            val label = "VOICELINK-AUTH-OK-V1".toByteArray(Charsets.US_ASCII)
            val aad = ByteArray(label.size + 16 + 16 + 4)
            System.arraycopy(label, 0, aad, 0, label.size)
            System.arraycopy(expectedHostNonce, 0, aad, label.size, 16)
            System.arraycopy(expectedServerChallenge, 0, aad, label.size + 16, 16)
            System.arraycopy(expectedNoncePrefix, 0, aad, label.size + 32, 4)

            val keyRaw = key.rawCopy()
            val pt = try {
                aeadDecrypt(keyRaw, nonce, pkt.copyOfRange(5, len), aad)
            } finally {
                Arrays.fill(keyRaw, 0.toByte())
            } ?: return false
            return pt.contentEquals(expectedHostNonce)
        }

        fun buildAuthReject(hostNonce: ByteArray, reason: Byte): ByteArray {
            val out = ByteArray(22)
            System.arraycopy(PROTOCOL_MAGIC, 0, out, 0, 4)
            out[4] = PKT_AUTH_REJECT
            System.arraycopy(hostNonce, 0, out, 5, 16)
            out[21] = reason
            return out
        }

        fun parseAuthReject(pkt: ByteArray, len: Int = pkt.size): Pair<ByteArray, Byte>? {
            if (len != 22 || !hasMagic(pkt, len) || pkt[4] != PKT_AUTH_REJECT) return null
            return Pair(pkt.copyOfRange(5, 21), pkt[21])
        }
    }

    /** 128-packet sliding anti-replay window (RFC 6479). */
    class ReplayWindow {
        private var initialized = false
        private var highestSeq = 0L
        private var bitmapLo = 0L
        private var bitmapHi = 0L

        enum class Result { ACCEPT, DUPLICATE, TOO_OLD }

        private fun getBit(idx: Int): Boolean {
            return if (idx < 64) {
                ((bitmapLo ushr idx) and 1L) != 0L
            } else {
                ((bitmapHi ushr (idx - 64)) and 1L) != 0L
            }
        }

        private fun setBit(idx: Int) {
            if (idx < 64) {
                bitmapLo = bitmapLo or (1L shl idx)
            } else {
                bitmapHi = bitmapHi or (1L shl (idx - 64))
            }
        }

        private fun shiftLeft(bits: Int) {
            if (bits >= 128) {
                bitmapLo = 0L
                bitmapHi = 0L
            } else if (bits >= 64) {
                bitmapHi = bitmapLo shl (bits - 64)
                bitmapLo = 0L
            } else if (bits > 0) {
                bitmapHi = (bitmapHi shl bits) or (bitmapLo ushr (64 - bits))
                bitmapLo = bitmapLo shl bits
            }
        }

        fun check(seq: Long): Result {
            if (!initialized) return Result.ACCEPT
            if (java.lang.Long.compareUnsigned(seq, highestSeq) > 0) return Result.ACCEPT
            val diff = highestSeq - seq
            if (java.lang.Long.compareUnsigned(diff, 128L) >= 0) return Result.TOO_OLD
            return if (getBit(diff.toInt())) Result.DUPLICATE else Result.ACCEPT
        }

        fun accept(seq: Long) {
            if (!initialized) {
                initialized = true
                highestSeq = seq
                bitmapLo = 1L
                bitmapHi = 0L
                return
            }
            if (java.lang.Long.compareUnsigned(seq, highestSeq) > 0) {
                val delta = seq - highestSeq
                val shift = if (java.lang.Long.compareUnsigned(delta, 128L) >= 0) 128 else delta.toInt()
                shiftLeft(shift)
                bitmapLo = bitmapLo or 1L
                highestSeq = seq
            } else {
                val diff = highestSeq - seq
                if (java.lang.Long.compareUnsigned(diff, 128L) < 0) {
                    setBit(diff.toInt())
                }
            }
        }
    }

    /** 1024-packet sliding anti-replay window for high-FPS encrypted video chunk streams. */
    class WideReplayWindow {
        private var initialized = false
        private var highestSeq = 0L
        private val words = LongArray(16)

        private fun shiftLeft(bits: Int) {
            if (bits >= 1024) {
                words.fill(0L)
                return
            }
            val wordShift = bits / 64
            val bitShift = bits % 64
            for (i in 15 downTo 0) {
                val src = i - wordShift
                var v = if (src >= 0) words[src] shl bitShift else 0L
                if (bitShift != 0 && src - 1 >= 0) {
                    v = v or (words[src - 1] ushr (64 - bitShift))
                }
                words[i] = v
            }
        }

        fun check(seq: Long): ReplayWindow.Result {
            if (!initialized) return ReplayWindow.Result.ACCEPT
            if (java.lang.Long.compareUnsigned(seq, highestSeq) > 0) return ReplayWindow.Result.ACCEPT
            val diff = highestSeq - seq
            if (java.lang.Long.compareUnsigned(diff, 1024L) >= 0) return ReplayWindow.Result.TOO_OLD
            val idx = diff.toInt()
            val w = idx / 64
            val b = idx % 64
            return if (((words[w] ushr b) and 1L) != 0L) ReplayWindow.Result.DUPLICATE else ReplayWindow.Result.ACCEPT
        }

        fun accept(seq: Long) {
            if (!initialized) {
                initialized = true
                highestSeq = seq
                words.fill(0L)
                words[0] = 1L
                return
            }
            if (java.lang.Long.compareUnsigned(seq, highestSeq) > 0) {
                val delta = seq - highestSeq
                val shift = if (java.lang.Long.compareUnsigned(delta, 1024L) >= 0) 1024 else delta.toInt()
                shiftLeft(shift)
                words[0] = words[0] or 1L
                highestSeq = seq
            } else {
                val diff = highestSeq - seq
                if (java.lang.Long.compareUnsigned(diff, 1024L) < 0) {
                    val idx = diff.toInt()
                    words[idx / 64] = words[idx / 64] or (1L shl (idx % 64))
                }
            }
        }
    }

    /**
     * Pure-Kotlin constant-time RFC 7748 X25519 ephemeral key agreement.
     * Exact match to Rust `src/crypto.rs::x25519` for cross-platform P2P Perfect Forward Secrecy.
     */
    object X25519 {
        class EphemeralSecret private constructor(private val sk: ByteArray) : Closeable {
            val publicKey: ByteArray = basepointMult(sk)

            /** Compute shared secret and reject low-order / all-zero points per RFC 7748 Â§6.1. */
            fun diffieHellman(peerPublic: ByteArray): ByteArray? {
                if (peerPublic.size != 32) return null
                val out = scalarMult(sk, peerPublic)
                var acc = 0
                for (b in out) acc = acc or (b.toInt() and 0xFF)
                if (acc == 0) {
                    Arrays.fill(out, 0.toByte())
                    return null
                }
                return out
            }

            override fun close() {
                Arrays.fill(sk, 0.toByte())
            }

            companion object {
                fun generate(): EphemeralSecret = EphemeralSecret(randomBytes(32))
            }
        }

        private fun basepointMult(scalar: ByteArray): ByteArray {
            val base = ByteArray(32)
            base[0] = 9
            return scalarMult(scalar, base)
        }

        private fun scalarMult(scalar: ByteArray, point: ByteArray): ByteArray {
            val k = scalar.copyOf(32)
            try {
                k[0] = (k[0].toInt() and 248).toByte()
                k[31] = ((k[31].toInt() and 127) or 64).toByte()

                val x1 = unpack25519(point)
                var x2 = LongArray(16).also { it[0] = 1L }
                var z2 = LongArray(16)
                var x3 = x1.copyOf()
                var z3 = LongArray(16).also { it[0] = 1L }
                val a24 = LongArray(16).also {
                    it[0] = 0xdb41L
                    it[1] = 1L
                }

                var swap = 0L
                for (t in 254 downTo 0) {
                    val kt = ((k[t ushr 3].toInt() ushr (t and 7)) and 1).toLong()
                    swap = swap xor kt
                    cswap(x2, x3, swap)
                    cswap(z2, z3, swap)
                    swap = kt

                    val a = feAdd(x2, z2)
                    val aa = feMul(a, a)
                    val b = feSub(x2, z2)
                    val bb = feMul(b, b)
                    val e = feSub(aa, bb)
                    val c = feAdd(x3, z3)
                    val d = feSub(x3, z3)
                    val da = feMul(d, a)
                    val cb = feMul(c, b)

                    val sum = feAdd(da, cb)
                    val diff = feSub(da, cb)
                    x3 = feMul(sum, sum)
                    val diffSq = feMul(diff, diff)
                    z3 = feMul(x1, diffSq)

                    x2 = feMul(aa, bb)
                    val a24e = feMul(a24, e)
                    val inner = feAdd(aa, a24e)
                    z2 = feMul(e, inner)
                }
                cswap(x2, x3, swap)
                cswap(z2, z3, swap)

                val invZ = feInv(z2)
                return pack25519(feMul(x2, invZ))
            } finally {
                Arrays.fill(k, 0.toByte())
            }
        }

        private fun cswap(p: LongArray, q: LongArray, b: Long) {
            val mask = (b - 1L).inv()
            for (i in 0 until 16) {
                val t = mask and (p[i] xor q[i])
                p[i] = p[i] xor t
                q[i] = q[i] xor t
            }
        }

        private fun car25519(o: LongArray) {
            for (i in 0 until 16) {
                o[i] += 1L shl 16
                val c = o[i] shr 16
                if (i < 15) {
                    o[i + 1] += c - 1L
                } else {
                    o[0] += 38L * (c - 1L)
                }
                o[i] -= c shl 16
            }
        }

        private fun feAdd(a: LongArray, b: LongArray): LongArray =
            LongArray(16) { a[it] + b[it] }

        private fun feSub(a: LongArray, b: LongArray): LongArray =
            LongArray(16) { a[it] - b[it] }

        private fun feMul(a: LongArray, b: LongArray): LongArray {
            val t = LongArray(31)
            for (i in 0 until 16) {
                for (j in 0 until 16) {
                    t[i + j] += a[i] * b[j]
                }
            }
            for (i in 0 until 15) {
                t[i] += 38L * t[i + 16]
            }
            val o = t.copyOf(16)
            car25519(o)
            car25519(o)
            return o
        }

        private fun feInv(i: LongArray): LongArray {
            var c = i.copyOf()
            for (a in 253 downTo 0) {
                c = feMul(c, c)
                if (a != 2 && a != 4) {
                    c = feMul(c, i)
                }
            }
            return c
        }

        private fun unpack25519(n: ByteArray): LongArray {
            val o = LongArray(16)
            for (i in 0 until 16) {
                o[i] = (n[2 * i].toLong() and 0xFFL) + ((n[2 * i + 1].toLong() and 0xFFL) shl 8)
            }
            o[15] = o[15] and 0x7FFFL
            return o
        }

        private fun pack25519(n: LongArray): ByteArray {
            var t = n.copyOf()
            car25519(t)
            car25519(t)
            car25519(t)
            val m = LongArray(16)
            repeat(2) {
                m[0] = t[0] - 0xffedL
                for (i in 1 until 15) {
                    m[i] = t[i] - 0xffffL - ((m[i - 1] shr 16) and 1L)
                    m[i - 1] = m[i - 1] and 0xffffL
                }
                m[15] = t[15] - 0x7fffL - ((m[14] shr 16) and 1L)
                val b = (m[15] shr 16) and 1L
                m[14] = m[14] and 0xffffL
                cswap(t, m, 1L - b)
            }
            val o = ByteArray(32)
            for (i in 0 until 16) {
                o[2 * i] = (t[i] and 0xffL).toByte()
                o[2 * i + 1] = ((t[i] shr 8) and 0xffL).toByte()
            }
            return o
        }
    }

    /**
     * Bounded per-IP auth rate limiter matching Rust's DoS protection.
     * Strictly preserves active lockouts under spoofed-IP floods and fails closed when saturated.
     */
    class AuthRateLimiter(
        private val maxFailures: Int = 5,
        private val windowMs: Long = 60_000L,
        private val lockoutMs: Long = 30_000L,
        private val maxEntries: Int = 256
    ) {
        private data class Entry(
            var failures: Int = 0,
            var firstFailureMs: Long = 0L,
            var blockedUntilMs: Long = 0L
        )

        private val map = HashMap<String, Entry>()

        private fun pruneExpired(now: Long) {
            val it = map.entries.iterator()
            while (it.hasNext()) {
                val e = it.next().value
                val locked = e.blockedUntilMs > now
                val inWindow = now - e.firstFailureMs <= windowMs
                if (!locked && !inWindow) it.remove()
            }
        }

        @Synchronized
        fun isAllowed(ip: InetAddress): Boolean {
            val key = ip.hostAddress ?: return false
            val now = System.currentTimeMillis()
            val entry = map[key]
            if (entry != null) {
                if (entry.blockedUntilMs > 0L) {
                    if (now < entry.blockedUntilMs) return false
                    entry.blockedUntilMs = 0L
                    entry.failures = 0
                    entry.firstFailureMs = now
                } else if (now - entry.firstFailureMs > windowMs) {
                    entry.failures = 0
                    entry.firstFailureMs = now
                }
                return true
            }
            if (map.size >= maxEntries) {
                pruneExpired(now)
                if (map.size >= maxEntries && map.values.all { it.blockedUntilMs > now }) {
                    return false
                }
            }
            return true
        }

        @Synchronized
        fun recordFailure(ip: InetAddress) {
            val key = ip.hostAddress ?: return
            val now = System.currentTimeMillis()
            if (map.size >= maxEntries && !map.containsKey(key)) {
                pruneExpired(now)
                if (map.size >= maxEntries) {
                    val oldestUnlocked = map.entries
                        .filter { it.value.blockedUntilMs <= now }
                        .minByOrNull { it.value.firstFailureMs }
                        ?.key
                    if (oldestUnlocked != null) {
                        map.remove(oldestUnlocked)
                    } else {
                        return
                    }
                }
            }
            val entry = map.getOrPut(key) { Entry(0, now, 0L) }
            if (now - entry.firstFailureMs > windowMs) {
                entry.failures = 0
                entry.firstFailureMs = now
            }
            entry.failures++
            if (entry.failures >= maxFailures) {
                entry.blockedUntilMs = now + lockoutMs
            }
        }

        @Synchronized
        fun recordSuccess(ip: InetAddress) {
            ip.hostAddress?.let { map.remove(it) }
        }
    }

    fun encodeP2pMeta(flags: Int, displayName: String): ByteArray {
        var nameBytes = displayName.toByteArray(Charsets.UTF_8)
        if (nameBytes.size > 64) {
            var end = 64
            while (end > 0 && (nameBytes[end].toInt() and 0xC0) == 0x80) end--
            nameBytes = nameBytes.copyOf(end)
        }
        val out = ByteArray(2 + nameBytes.size)
        out[0] = flags.toByte()
        out[1] = nameBytes.size.toByte()
        System.arraycopy(nameBytes, 0, out, 2, nameBytes.size)
        return out
    }

    fun decodeP2pMeta(pt: ByteArray): Pair<Int, String>? {
        if (pt.size < 2) return null
        val flags = pt[0].toInt() and 0xFF
        val len = (pt[1].toInt() and 0xFF).coerceAtMost((pt.size - 2).coerceAtLeast(0)).coerceAtMost(64)
        val name = String(pt, 2, len, Charsets.UTF_8).trim()
        return Pair(flags, name)
    }
}
