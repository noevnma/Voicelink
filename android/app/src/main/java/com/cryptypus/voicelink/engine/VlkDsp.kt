package com.cryptypus.voicelink.engine

import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import kotlin.math.PI
import kotlin.math.abs
import kotlin.math.cos
import kotlin.math.exp
import kotlin.math.log10
import kotlin.math.max
import kotlin.math.min
import kotlin.math.pow
import kotlin.math.sin
import kotlin.math.sqrt
import kotlin.math.tanh

/**
 * Exact Kotlin port of VoiceLink's `src/dsp.rs` zero-allocation Voice FX chain:
 * HPF (60â€“150 Hz) -> Noise Gate -> 3-Band EQ -> Compressor + GR -> TX Gain -> tanh Soft Limiter.
 */
object VlkDsp {
    const val SCOPE_LEN = 96

    @JvmStatic
    fun linearToDb(linear: Float): Float = if (linear <= 1e-5f) -100f else 20f * log10(linear)

    @JvmStatic
    fun dbToLinear(db: Float): Float = 10f.pow(db / 20f)

    @JvmStatic
    fun softLimitTanh(x: Float): Float {
        val ax = abs(x)
        return when {
            ax <= 0.85f -> x
            else -> tanh(x.toDouble()).toFloat().coerceIn(-1f, 1f)
        }
    }

    class SharedDspState {
        @Volatile var hpfEnabled = true
        @Volatile var hpfCutoffHz = 85f

        @Volatile var gateEnabled = false
        @Volatile var gateThresholdDb = -46f
        @Volatile var gateReleaseMs = 140f

        @Volatile var eqEnabled = false
        @Volatile var eqLowDb = 0f
        @Volatile var eqMidDb = 0f
        @Volatile var eqHighDb = 0f

        @Volatile var compEnabled = false
        @Volatile var compThresholdDb = -18f
        @Volatile var compRatio = 3f
        @Volatile var compMakeupDb = 2f
        @Volatile var limiterEnabled = true

        @Volatile var inputGain = 1f
        @Volatile var txGain = 1f
        @Volatile var outputGain = 1f

        val muted = AtomicBoolean(false)
        val inputMuted = AtomicBoolean(false)
        val outputMuted = AtomicBoolean(false)
        val pttEnabled = AtomicBoolean(false)
        val pttPressed = AtomicBoolean(false)
        val monitorEnabled = AtomicBoolean(false)

        @Volatile var inRms = 0f
        @Volatile var inPeak = 0f
        @Volatile var inClip = false
        @Volatile var txRms = 0f
        @Volatile var txPeak = 0f
        @Volatile var txClip = false
        @Volatile var outRms = 0f
        @Volatile var outPeak = 0f
        @Volatile var outClip = false
        @Volatile var compGrDb = 0f
        @Volatile var gateOpen = true

        private val scopeBins = FloatArray(SCOPE_LEN)
        private val scopeHead = AtomicInteger(0)

        fun isEffectivelyMuted(): Boolean {
            if (muted.get() || inputMuted.get()) return true
            if (pttEnabled.get() && !pttPressed.get()) return true
            return false
        }

        fun pushScopePeak(peak: Float) {
            val idx = ((scopeHead.getAndIncrement() % SCOPE_LEN) + SCOPE_LEN) % SCOPE_LEN
            scopeBins[idx] = peak.coerceIn(0f, 1f)
        }

        fun readScopeOrdered(): List<Double> {
            val head = scopeHead.get()
            val out = ArrayList<Double>(SCOPE_LEN)
            for (i in 0 until SCOPE_LEN) {
                val idx = ((head + i) % SCOPE_LEN + SCOPE_LEN) % SCOPE_LEN
                out.add(scopeBins[idx].toDouble())
            }
            return out
        }

        fun resetMeters() {
            inRms = 0f; inPeak = 0f; inClip = false
            txRms = 0f; txPeak = 0f; txClip = false
            outRms = 0f; outPeak = 0f; outClip = false
            compGrDb = 0f; gateOpen = true
            scopeBins.fill(0f)
        }
    }

    private class Biquad {
        var b0 = 1f; var b1 = 0f; var b2 = 0f
        var a1 = 0f; var a2 = 0f
        var z1 = 0f; var z2 = 0f

        fun reset() { z1 = 0f; z2 = 0f }

        fun configureHighpass(sr: Float, freqHz: Float) {
            val w0 = (2.0 * PI * freqHz.coerceIn(20f, sr * 0.45f) / sr).toFloat()
            val cosW0 = cos(w0)
            val sinW0 = sin(w0)
            val alpha = sinW0 / sqrt(2f)
            val a0 = 1f + alpha
            b0 = ((1f + cosW0) * 0.5f) / a0
            b1 = (-(1f + cosW0)) / a0
            b2 = ((1f + cosW0) * 0.5f) / a0
            a1 = (-2f * cosW0) / a0
            a2 = (1f - alpha) / a0
        }

        fun configureLowShelf(sr: Float, freqHz: Float, gainDb: Float) {
            val a = 10f.pow(gainDb / 40f)
            val w0 = (2.0 * PI * freqHz.coerceIn(20f, sr * 0.45f) / sr).toFloat()
            val cosW0 = cos(w0); val sinW0 = sin(w0)
            val alpha = sinW0 / sqrt(2f)
            val twoSqrtAAlpha = 2f * sqrt(a) * alpha
            val a0 = (a + 1f) + (a - 1f) * cosW0 + twoSqrtAAlpha
            b0 = (a * ((a + 1f) - (a - 1f) * cosW0 + twoSqrtAAlpha)) / a0
            b1 = (2f * a * ((a - 1f) - (a + 1f) * cosW0)) / a0
            b2 = (a * ((a + 1f) - (a - 1f) * cosW0 - twoSqrtAAlpha)) / a0
            a1 = (-2f * ((a - 1f) + (a + 1f) * cosW0)) / a0
            a2 = ((a + 1f) + (a - 1f) * cosW0 - twoSqrtAAlpha) / a0
        }

        fun configurePeaking(sr: Float, freqHz: Float, q: Float, gainDb: Float) {
            val a = 10f.pow(gainDb / 40f)
            val w0 = (2.0 * PI * freqHz.coerceIn(20f, sr * 0.45f) / sr).toFloat()
            val cosW0 = cos(w0); val sinW0 = sin(w0)
            val alpha = sinW0 / (2f * max(q, 0.2f))
            val a0 = 1f + alpha / a
            b0 = (1f + alpha * a) / a0
            b1 = (-2f * cosW0) / a0
            b2 = (1f - alpha * a) / a0
            a1 = (-2f * cosW0) / a0
            a2 = (1f - alpha / a) / a0
        }

        fun configureHighShelf(sr: Float, freqHz: Float, gainDb: Float) {
            val a = 10f.pow(gainDb / 40f)
            val w0 = (2.0 * PI * freqHz.coerceIn(20f, sr * 0.45f) / sr).toFloat()
            val cosW0 = cos(w0); val sinW0 = sin(w0)
            val alpha = sinW0 / sqrt(2f)
            val twoSqrtAAlpha = 2f * sqrt(a) * alpha
            val a0 = (a + 1f) - (a - 1f) * cosW0 + twoSqrtAAlpha
            b0 = (a * ((a + 1f) + (a - 1f) * cosW0 + twoSqrtAAlpha)) / a0
            b1 = (-2f * a * ((a - 1f) + (a + 1f) * cosW0)) / a0
            b2 = (a * ((a + 1f) + (a - 1f) * cosW0 - twoSqrtAAlpha)) / a0
            a1 = (2f * ((a - 1f) - (a + 1f) * cosW0)) / a0
            a2 = ((a + 1f) - (a - 1f) * cosW0 - twoSqrtAAlpha) / a0
        }

        fun process(x: Float): Float {
            val y = b0 * x + z1
            var nz1 = b1 * x - a1 * y + z2
            var nz2 = b2 * x - a2 * y
            if (abs(nz1) < 1e-20f) nz1 = 0f
            if (abs(nz2) < 1e-20f) nz2 = 0f
            z1 = nz1; z2 = nz2
            return y
        }
    }

    class VoiceDspProcessor(
        private val sampleRate: Float,
        private val channels: Int
    ) {
        private val ch = channels.coerceIn(1, 2)
        private val hpf = Array(2) { Biquad().apply { configureHighpass(sampleRate, 85f) } }
        private var cachedHpfHz = 85f
        private var prevHpfOn = false

        private val eqLow = Array(2) { Biquad() }
        private val eqMid = Array(2) { Biquad() }
        private val eqHigh = Array(2) { Biquad() }
        private var cachedEqLow = 0f
        private var cachedEqMid = 0f
        private var cachedEqHigh = 0f
        private var prevEqOn = false

        private var envLevel = 0f
        private var gateGain = 1f
        private var gateOpen = true
        private var holdCounter = 0
        private val holdSamples = (sampleRate * 0.065f).toInt()
        private val envAttack = exp(-1f / (sampleRate * 0.002f))
        private val envRelease = exp(-1f / (sampleRate * 0.055f))
        private val gateAttackStep = 1f / max(sampleRate * 0.003f, 1f)
        private var gateReleaseStep = 1f / max(sampleRate * 0.140f, 1f)
        private var cachedGateReleaseMs = 140f

        private var compEnvDb = -90f
        private val compAttackCoeff = exp(-1f / (sampleRate * 0.005f))
        private val compReleaseCoeff = exp(-1f / (sampleRate * 0.090f))

        private var muteGain = 1f
        private val muteRampStep = 1f / max(sampleRate * 0.005f, 1f)

        fun processInPlace(samples: FloatArray, state: SharedDspState) {
            val hpfOn = state.hpfEnabled
            if (hpfOn && !prevHpfOn) hpf.forEach { it.reset() }
            prevHpfOn = hpfOn
            val hpfHz = state.hpfCutoffHz.coerceIn(60f, 150f)
            if (hpfOn && abs(hpfHz - cachedHpfHz) > 0.25f) {
                hpf.forEach { it.configureHighpass(sampleRate, hpfHz) }
                cachedHpfHz = hpfHz
            }

            val eqOn = state.eqEnabled
            if (eqOn && !prevEqOn) {
                eqLow.forEach { it.reset() }
                eqMid.forEach { it.reset() }
                eqHigh.forEach { it.reset() }
            }
            prevEqOn = eqOn
            if (eqOn) {
                val lo = state.eqLowDb.coerceIn(-12f, 12f)
                if (abs(lo - cachedEqLow) > 0.05f) {
                    eqLow.forEach { it.configureLowShelf(sampleRate, 100f, lo) }
                    cachedEqLow = lo
                }
                val mid = state.eqMidDb.coerceIn(-12f, 12f)
                if (abs(mid - cachedEqMid) > 0.05f) {
                    eqMid.forEach { it.configurePeaking(sampleRate, 1200f, 1f, mid) }
                    cachedEqMid = mid
                }
                val hi = state.eqHighDb.coerceIn(-12f, 12f)
                if (abs(hi - cachedEqHigh) > 0.05f) {
                    eqHigh.forEach { it.configureHighShelf(sampleRate, 6000f, hi) }
                    cachedEqHigh = hi
                }
            }

            val gateOn = state.gateEnabled
            val gateThreshDb = state.gateThresholdDb.coerceIn(-65f, -10f)
            val openThresh = dbToLinear(gateThreshDb)
            val closeThresh = dbToLinear(gateThreshDb - 3f)
            val gateRelMs = state.gateReleaseMs.coerceIn(20f, 500f)
            if (abs(gateRelMs - cachedGateReleaseMs) > 1f) {
                gateReleaseStep = 1f / max(sampleRate * gateRelMs * 0.001f, 1f)
                cachedGateReleaseMs = gateRelMs
            }

            val compOn = state.compEnabled
            val compThresh = state.compThresholdDb.coerceIn(-40f, 0f)
            val compRatio = state.compRatio.coerceIn(1.2f, 12f)
            val compMakeup = dbToLinear(state.compMakeupDb.coerceIn(0f, 18f))

            val limiterOn = state.limiterEnabled
            val inGain = state.inputGain.coerceIn(0f, 4f)
            val txGain = state.txGain.coerceIn(0f, 4f)
            val muted = state.isEffectivelyMuted()

            val frames = samples.size / ch
            var inSumSq = 0f; var inPeak = 0f; var inClip = false
            var txSumSq = 0f; var txPeak = 0f; var txClip = false
            var maxGrDb = 0f

            for (f in 0 until frames) {
                val base = f * ch
                var frameAbs = 0f
                for (c in 0 until ch) {
                    var s = samples[base + c] * inGain
                    val a = abs(s)
                    if (a > inPeak) inPeak = a
                    if (a > frameAbs) frameAbs = a
                    if (a >= 0.995f) inClip = true
                    inSumSq += s * s
                    if (hpfOn) s = hpf[c].process(s)
                    samples[base + c] = s
                }

                // Noise Gate
                if (gateOn) {
                    val coeff = if (frameAbs > envLevel) envAttack else envRelease
                    envLevel = coeff * envLevel + (1f - coeff) * frameAbs
                    if (envLevel >= openThresh) {
                        gateOpen = true
                        holdCounter = holdSamples
                    } else if (envLevel < closeThresh) {
                        if (holdCounter > 0) holdCounter-- else gateOpen = false
                    }
                    gateGain = if (gateOpen) min(1f, gateGain + gateAttackStep) else max(0f, gateGain - gateReleaseStep)
                } else {
                    gateOpen = true
                    gateGain = 1f
                }

                // 3-Band EQ
                var postEqAbs = 0f
                for (c in 0 until ch) {
                    var s = samples[base + c] * gateGain
                    if (eqOn) {
                        s = eqLow[c].process(s)
                        s = eqMid[c].process(s)
                        s = eqHigh[c].process(s)
                    }
                    samples[base + c] = s
                    val a = abs(s)
                    if (a > postEqAbs) postEqAbs = a
                }

                // Compressor
                var compGain = 1f
                if (compOn) {
                    val lvlDb = linearToDb(postEqAbs)
                    val coeff = if (lvlDb > compEnvDb) compAttackCoeff else compReleaseCoeff
                    compEnvDb = coeff * compEnvDb + (1f - coeff) * lvlDb
                    val overDb = compEnvDb - compThresh
                    val grDb = if (overDb > 0f) overDb * (1f - 1f / compRatio) else 0f
                    if (grDb > maxGrDb) maxGrDb = grDb
                    compGain = dbToLinear(-grDb) * compMakeup
                }

                // Mute / PTT ramp
                muteGain = if (muted) max(0f, muteGain - muteRampStep) else min(1f, muteGain + muteRampStep)

                for (c in 0 until ch) {
                    var s = samples[base + c] * compGain * txGain * muteGain
                    if (limiterOn) s = softLimitTanh(s)
                    s = s.coerceIn(-1f, 1f)
                    samples[base + c] = s
                    val a = abs(s)
                    if (a > txPeak) txPeak = a
                    if (a >= 0.995f) txClip = true
                    txSumSq += s * s
                }
            }

            val total = max(frames * ch, 1)
            state.inRms = sqrt(inSumSq / total)
            state.inPeak = inPeak
            state.inClip = inClip
            state.txRms = sqrt(txSumSq / total)
            state.txPeak = txPeak
            state.txClip = txClip
            state.compGrDb = maxGrDb
            state.gateOpen = gateOpen
            state.pushScopePeak(txPeak)
        }
    }

    /** Gentle exponential-decay PLC for dropped packets. */
    class PacketLossConcealer {
        private var lastLeft = 0f
        private var lastRight = 0f

        fun onSample(ch: Int, s: Float): Float {
            if (ch == 0) lastLeft = s else lastRight = s
            return s
        }

        fun onUnderrun(ch: Int): Float {
            return if (ch == 0) {
                lastLeft *= 0.985f
                lastLeft
            } else {
                lastRight *= 0.985f
                lastRight
            }
        }
    }
}
