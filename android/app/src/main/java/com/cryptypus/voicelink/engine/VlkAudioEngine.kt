package com.cryptypus.voicelink.engine

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.AudioTrack
import android.media.MediaRecorder
import android.os.Build
import java.util.concurrent.atomic.AtomicInteger
import kotlin.math.PI
import kotlin.math.exp
import kotlin.math.min
import kotlin.math.sin

/**
 * Audio helpers for VoiceLink Android:
 * - Synthesized call cues (exact frequencies/envelopes from `src/p2p_call.rs`)
 * - Test Ping chime generator (`C5 -> G5` harmonic chime)
 * - Low-latency AudioRecord / AudioTrack builders
 */
object VlkAudioEngine {
    const val CUE_NONE = 0
    const val CUE_PEER_JOINED = 1
    const val CUE_PEER_LEFT = 2
    const val CUE_MUTED = 3
    const val CUE_UNMUTED = 4
    const val CUE_DEAFENED = 5
    const val CUE_UNDEAFENED = 6
    const val CUE_PTT_PRESS = 7
    const val CUE_PTT_RELEASE = 8

    class CueSynth(private val sampleRate: Float = 48_000f) {
        private val pendingCue = AtomicInteger(CUE_NONE)
        private var active = CUE_NONE
        private var sampleIdx = 0

        fun trigger(cue: Int) {
            if (cue != CUE_NONE) {
                pendingCue.set(cue)
            }
        }

        fun hasActiveCue(): Boolean = active != CUE_NONE || pendingCue.get() != CUE_NONE

        fun nextSample(): Float {
            val pending = pendingCue.getAndSet(CUE_NONE)
            if (pending != CUE_NONE) {
                active = pending
                sampleIdx = 0
            }
            val c = active
            if (c == CUE_NONE) return 0f
            val t = sampleIdx / sampleRate
            sampleIdx++

            val (value, totalS) = when (c) {
                CUE_PEER_JOINED -> {
                    val split = 0.095f
                    val s = if (t < split) {
                        val env = min(t / 0.008f, 1f) * exp(-t * 14f)
                        sin(2.0 * PI * 523.25 * t).toFloat() * env * 0.24f
                    } else {
                        val lt = t - split
                        val env = min(lt / 0.008f, 1f) * exp(-lt * 10f)
                        (sin(2.0 * PI * 783.99 * lt).toFloat() + 0.25f * sin(2.0 * PI * 1567.98 * lt).toFloat()) * env * 0.24f
                    }
                    Pair(s, 0.34f)
                }
                CUE_PEER_LEFT -> {
                    val split = 0.095f
                    val s = if (t < split) {
                        val env = min(t / 0.008f, 1f) * exp(-t * 14f)
                        sin(2.0 * PI * 783.99 * t).toFloat() * env * 0.22f
                    } else {
                        val lt = t - split
                        val env = min(lt / 0.008f, 1f) * exp(-lt * 11f)
                        sin(2.0 * PI * 523.25 * lt).toFloat() * env * 0.22f
                    }
                    Pair(s, 0.32f)
                }
                CUE_MUTED -> {
                    val freq = 460f - min(t / 0.11f, 1f) * 130f
                    val env = min(t / 0.006f, 1f) * exp(-t * 24f)
                    Pair(sin(2.0 * PI * freq * t).toFloat() * env * 0.20f, 0.12f)
                }
                CUE_UNMUTED -> {
                    val freq = 440f + min(t / 0.10f, 1f) * 220f
                    val env = min(t / 0.005f, 1f) * exp(-t * 24f)
                    Pair(sin(2.0 * PI * freq * t).toFloat() * env * 0.20f, 0.11f)
                }
                CUE_DEAFENED -> {
                    val split = 0.075f
                    val s = if (t < split) {
                        val env = min(t / 0.006f, 1f) * exp(-t * 18f)
                        sin(2.0 * PI * 392f * t).toFloat() * env * 0.22f
                    } else {
                        val lt = t - split
                        val env = min(lt / 0.006f, 1f) * exp(-lt * 14f)
                        sin(2.0 * PI * 293.66 * lt).toFloat() * env * 0.22f
                    }
                    Pair(s, 0.26f)
                }
                CUE_UNDEAFENED -> {
                    val split = 0.075f
                    val s = if (t < split) {
                        val env = min(t / 0.006f, 1f) * exp(-t * 18f)
                        sin(2.0 * PI * 293.66 * t).toFloat() * env * 0.22f
                    } else {
                        val lt = t - split
                        val env = min(lt / 0.006f, 1f) * exp(-lt * 14f)
                        sin(2.0 * PI * 392f * lt).toFloat() * env * 0.22f
                    }
                    Pair(s, 0.26f)
                }
                CUE_PTT_PRESS -> {
                    val env = min(t / 0.002f, 1f) * exp(-t * 55f)
                    Pair(sin(2.0 * PI * 920f * t).toFloat() * env * 0.12f, 0.045f)
                }
                CUE_PTT_RELEASE -> {
                    val env = min(t / 0.002f, 1f) * exp(-t * 60f)
                    Pair(sin(2.0 * PI * 640f * t).toFloat() * env * 0.10f, 0.040f)
                }
                else -> Pair(0f, 0f)
            }
            if (t >= totalS) active = CUE_NONE
            return value
        }
    }

    fun createRecorder(sampleRate: Int, channels: Int, frameSamples: Int, voiceComm: Boolean = false): AudioRecord? {
        val chMask = if (channels == 2) AudioFormat.CHANNEL_IN_STEREO else AudioFormat.CHANNEL_IN_MONO
        val minBuf = AudioRecord.getMinBufferSize(sampleRate, chMask, AudioFormat.ENCODING_PCM_16BIT)
        if (minBuf <= 0) return null
        val desiredBuf = maxOf(minBuf, frameSamples * channels * 2 * 4)
        val sources = if (voiceComm) {
            intArrayOf(MediaRecorder.AudioSource.VOICE_COMMUNICATION, MediaRecorder.AudioSource.MIC)
        } else {
            intArrayOf(MediaRecorder.AudioSource.MIC)
        }
        for (source in sources) {
            try {
                val rec = AudioRecord(source, sampleRate, chMask, AudioFormat.ENCODING_PCM_16BIT, desiredBuf)
                if (rec.state == AudioRecord.STATE_INITIALIZED) return rec
                rec.release()
            } catch (_: SecurityException) {
                return null
            } catch (_: Exception) {
                // Try fallback source
            }
        }
        return null
    }

    fun createPlayer(sampleRate: Int, channels: Int, frameSamples: Int, voiceComm: Boolean = false): AudioTrack? {
        val chMask = if (channels == 2) AudioFormat.CHANNEL_OUT_STEREO else AudioFormat.CHANNEL_OUT_MONO
        val minBuf = AudioTrack.getMinBufferSize(sampleRate, chMask, AudioFormat.ENCODING_PCM_16BIT)
        if (minBuf <= 0) return null
        val desiredBuf = maxOf(minBuf, frameSamples * channels * 2 * 6)
        val usage = if (voiceComm) {
            AudioAttributes.USAGE_VOICE_COMMUNICATION
        } else {
            AudioAttributes.USAGE_MEDIA
        }
        val contentType = if (voiceComm) {
            AudioAttributes.CONTENT_TYPE_SPEECH
        } else {
            AudioAttributes.CONTENT_TYPE_MUSIC
        }
        return try {
            val builder = AudioTrack.Builder()
                .setAudioAttributes(
                    AudioAttributes.Builder()
                        .setUsage(usage)
                        .setContentType(contentType)
                        .build()
                )
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setSampleRate(sampleRate)
                        .setChannelMask(chMask)
                        .build()
                )
                .setBufferSizeInBytes(desiredBuf)
                .setTransferMode(AudioTrack.MODE_STREAM)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                builder.setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
            }
            builder.build()
        } catch (_: Exception) {
            null
        }
    }

    /** Plays a pleasant C5 -> G5 test ping chime to verify Android audio output routing. */
    fun playTestPingBlocking(sampleRate: Int = 48_000): Boolean {
        val totalSamples = (sampleRate * 0.42f).toInt()
        val track = createPlayer(sampleRate, 1, 480, voiceComm = false) ?: return false
        if (track.state != AudioTrack.STATE_INITIALIZED) {
            try { track.release() } catch (_: Exception) {}
            return false
        }
        val pcm = ShortArray(totalSamples)
        for (i in 0 until totalSamples) {
            val t = i.toFloat() / sampleRate
            val s = if (t < 0.14f) {
                val env = min(t / 0.008f, 1f) * exp(-t * 10f)
                sin(2.0 * PI * 523.25 * t).toFloat() * env * 0.45f
            } else {
                val lt = t - 0.14f
                val env = min(lt / 0.008f, 1f) * exp(-lt * 8f)
                sin(2.0 * PI * 783.99 * lt).toFloat() * env * 0.45f
            }
            pcm[i] = (s.coerceIn(-1f, 1f) * 32767f).toInt().toShort()
        }
        return try {
            track.play()
            track.write(pcm, 0, pcm.size)
            Thread.sleep(460)
            true
        } catch (_: Exception) {
            false
        } finally {
            try {
                track.stop()
                track.release()
            } catch (_: Exception) {
            }
        }
    }

    fun pcm16LeBytesToFloats(bytes: ByteArray, byteLen: Int, out: FloatArray): Int {
        val samples = min(byteLen / 2, out.size)
        for (i in 0 until samples) {
            val lo = bytes[i * 2].toInt() and 0xFF
            val hi = bytes[i * 2 + 1].toInt()
            val s = ((hi shl 8) or lo).toShort()
            out[i] = s / 32768f
        }
        return samples
    }

    fun floatsToPcm16LeBytes(samples: FloatArray, sampleCount: Int, out: ByteArray): Int {
        val count = min(sampleCount, out.size / 2)
        for (i in 0 until count) {
            val q = (samples[i].coerceIn(-1f, 1f) * 32767f).toInt().toShort()
            out[i * 2] = (q.toInt() and 0xFF).toByte()
            out[i * 2 + 1] = ((q.toInt() ushr 8) and 0xFF).toByte()
        }
        return count * 2
    }

    fun floatsToShorts(samples: FloatArray, sampleCount: Int, out: ShortArray, gain: Float = 1f) {
        val count = min(sampleCount, out.size)
        for (i in 0 until count) {
            out[i] = ((samples[i] * gain).coerceIn(-1f, 1f) * 32767f).toInt().toShort()
        }
    }

    fun shortsToFloats(shorts: ShortArray, sampleCount: Int, out: FloatArray) {
        val count = min(sampleCount, out.size)
        for (i in 0 until count) {
            out[i] = shorts[i] / 32768f
        }
    }
}
