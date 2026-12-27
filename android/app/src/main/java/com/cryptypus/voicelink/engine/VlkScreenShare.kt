package com.cryptypus.voicelink.engine

import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.PixelFormat
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.ImageReader
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.util.DisplayMetrics
import android.view.WindowManager
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.FileOutputStream
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * Encrypted screen-share chunker, 3-slot out-of-order assembler, and Android MediaProjection
 * screen capturer. Interoperates byte-for-byte with desktop `src/screen.rs` (PacketType 0x16).
 */
class VlkScreenShare(
    private val context: Context,
    private val onScreenFrame: (Map<String, Any?>) -> Unit,
    private val onScreenState: (Map<String, Any?>) -> Unit,
    private val onBanner: (String, String) -> Unit = { _, _ -> }
) {
    companion object {
        const val CHUNK_PAYLOAD = 1160
        const val CHUNK_HEADER_LEN = 16
        const val MAX_CHUNKS = 512
        const val CTRL_FRAME_STOP = 0
        const val CTRL_FRAME_FEEDBACK = -1 // 0xFFFFFFFF u32
    }

    data class EncodedFrame(
        val width: Int,
        val height: Int,
        val fpsHint: Int,
        val flags: Int,
        val quality: Int,
        val jpeg: ByteArray
    )

    private class FrameSlot {
        var id = 0
        var width = 0
        var height = 0
        var fpsHint = 30
        var count = 0
        var have = 0
        var totalBytes = 0
        var parts: Array<ByteArray?> = emptyArray()

        fun reset(frameId: Int, cnt: Int, w: Int, h: Int, fps: Int) {
            id = frameId
            count = cnt
            width = w
            height = h
            fpsHint = fps
            have = 0
            totalBytes = 0
            parts = arrayOfNulls(cnt)
        }

        fun clear() {
            id = 0
            count = 0
            have = 0
            totalBytes = 0
            parts = emptyArray()
        }
    }

    private val slots = Array(3) { FrameSlot() }
    private var highestCompleted = 0
    private var rxFileIdx = 0
    private var lastEmitMs = 0L
    private var rxFramesInWin = 0
    private var rxBytesInWin = 0L
    private var rxWinStartMs = System.currentTimeMillis()
    private var rxFps = 0.0
    private var rxKbps = 0.0

    // Outgoing Android MediaProjection state
    val isSharing = AtomicBoolean(false)
    val peerSharing = AtomicBoolean(false)
    private val stopNotices = ConcurrentLinkedQueue<ByteArray>()
    private val outgoingFrame = AtomicReference<EncodedFrame?>(null)
    private var projection: MediaProjection? = null
    private var virtualDisplay: VirtualDisplay? = null
    private var imageReader: ImageReader? = null
    private var captureThread: HandlerThread? = null
    private var captureHandler: Handler? = null
    private var lastCaptureMs = 0L
    private var txFrameCounter = AtomicInteger(0)

    fun resetRx() {
        synchronized(slots) {
            slots.forEach { it.clear() }
            highestCompleted = 0
        }
        if (peerSharing.getAndSet(false)) {
            onScreenState(mapOf("peerSharing" to false, "selfSharing" to isSharing.get()))
        }
    }

    fun takeStopPacket(): ByteArray? = stopNotices.poll()
    fun takeOutgoingFrame(): EncodedFrame? = outgoingFrame.getAndSet(null)

    fun splitFrame(frameId: Int, frame: EncodedFrame): List<ByteArray> {
        if (frameId == CTRL_FRAME_STOP || frameId == CTRL_FRAME_FEEDBACK || frame.jpeg.isEmpty()) {
            return emptyList()
        }
        val count = (frame.jpeg.size + CHUNK_PAYLOAD - 1) / CHUNK_PAYLOAD
        if (count <= 0 || count > MAX_CHUNKS) return emptyList()
        val w16 = min(frame.width, 65535)
        val h16 = min(frame.height, 65535)
        val out = ArrayList<ByteArray>(count)
        for (i in 0 until count) {
            val start = i * CHUNK_PAYLOAD
            val len = min(CHUNK_PAYLOAD, frame.jpeg.size - start)
            val pkt = ByteArray(CHUNK_HEADER_LEN + len)
            VlkCrypto.writeLeU32(pkt, 0, frameId)
            VlkCrypto.writeLeU16(pkt, 4, i)
            VlkCrypto.writeLeU16(pkt, 6, count)
            VlkCrypto.writeLeU16(pkt, 8, w16)
            VlkCrypto.writeLeU16(pkt, 10, h16)
            pkt[12] = frame.fpsHint.coerceIn(1, 255).toByte()
            pkt[13] = frame.flags.toByte()
            pkt[14] = frame.quality.coerceIn(1, 100).toByte()
            pkt[15] = 0
            System.arraycopy(frame.jpeg, start, pkt, CHUNK_HEADER_LEN, len)
            out.add(pkt)
        }
        return out
    }

    /** Push a decrypted PKT_VIDEO payload into the 3-slot out-of-order assembler. */
    fun pushIncomingChunk(payload: ByteArray) {
        if (payload.size < 8) return
        val frameId = VlkCrypto.readLeU32(payload, 0)
        if (frameId == CTRL_FRAME_STOP) {
            if (payload[4] == 'S'.code.toByte() && payload[5] == 'T'.code.toByte() &&
                payload[6] == 'O'.code.toByte() && payload[7] == 'P'.code.toByte()
            ) {
                resetRx()
            }
            return
        }
        if (frameId == CTRL_FRAME_FEEDBACK) return
        if (payload.size <= CHUNK_HEADER_LEN || payload.size > CHUNK_HEADER_LEN + CHUNK_PAYLOAD) return

        val index = VlkCrypto.readLeU16(payload, 4)
        val count = VlkCrypto.readLeU16(payload, 6)
        if (count <= 0 || count > MAX_CHUNKS || index >= count) return
        // Compare frame IDs as unsigned 32-bit ints
        if (Integer.compareUnsigned(frameId, highestCompleted) <= 0 && highestCompleted != 0) return

        val w = VlkCrypto.readLeU16(payload, 8)
        val h = VlkCrypto.readLeU16(payload, 10)
        val fpsHint = payload[12].toInt() and 0xFF

        var completedJpeg: ByteArray? = null
        var outW = w
        var outH = h
        var outFps = fpsHint

        synchronized(slots) {
            var slot = slots.firstOrNull { it.id == frameId }
            if (slot != null) {
                if (slot.count != count) return
            } else {
                slot = slots.firstOrNull { it.id == 0 }
                if (slot != null) {
                    slot.reset(frameId, count, w, h, fpsHint)
                } else {
                    val oldest = slots.minByOrNull { it.id.toLong() and 0xFFFFFFFFL } ?: return
                    if (Integer.compareUnsigned(frameId, oldest.id) < 0) return
                    oldest.reset(frameId, count, w, h, fpsHint)
                    slot = oldest
                }
            }
            if (slot.parts[index] == null) {
                val slice = payload.copyOfRange(CHUNK_HEADER_LEN, payload.size)
                slot.parts[index] = slice
                slot.have++
                slot.totalBytes += slice.size
            }
            if (slot.have < slot.count) return

            val assembled = ByteArray(slot.totalBytes)
            var offset = 0
            for (part in slot.parts) {
                if (part == null) return
                System.arraycopy(part, 0, assembled, offset, part.size)
                offset += part.size
            }
            outW = slot.width
            outH = slot.height
            outFps = slot.fpsHint
            slot.clear()
            for (s in slots) {
                if (s.id != 0 && Integer.compareUnsigned(s.id, frameId) < 0) {
                    s.clear()
                }
            }
            highestCompleted = frameId
            completedJpeg = assembled
        }

        val jpeg = completedJpeg ?: return
        val now = System.currentTimeMillis()
        rxFramesInWin++
        rxBytesInWin += jpeg.size
        val dt = now - rxWinStartMs
        if (dt >= 500L) {
            rxFps = (rxFramesInWin * 1000.0) / dt
            rxKbps = (rxBytesInWin * 8.0) / dt
            rxFramesInWin = 0
            rxBytesInWin = 0L
            rxWinStartMs = now
        }

        // Direct in-memory JPEG -> Bitmap decode (ZERO disk writes, ZERO Fresco cache, smooth up to 60 FPS!).
        if (now - lastEmitMs < 16L) return
        lastEmitMs = now
        try {
            val opts = BitmapFactory.Options().apply { inPreferredConfig = Bitmap.Config.ARGB_8888 }
            val bmp = BitmapFactory.decodeByteArray(jpeg, 0, jpeg.size, opts) ?: return
            if (!peerSharing.getAndSet(true)) {
                onScreenState(mapOf("peerSharing" to true, "selfSharing" to isSharing.get()))
            }
            onScreenFrame(
                mapOf(
                    "bitmap" to bmp,
                    "width" to outW,
                    "height" to outH,
                    "fpsHint" to outFps,
                    "fps" to rxFps,
                    "kbps" to rxKbps,
                    "frameId" to frameId
                )
            )
        } catch (_: Exception) {}
    }

    /** Start capturing Android's screen via MediaProjection after user consent. */
    fun startCapture(resultCode: Int, data: Intent, maxHeight: Int = 720, targetFps: Int = 20): Boolean {
        stopCapture(sendStop = false)
        return try {
            // Android 14/15/16 requires VlkService to finish entering MEDIA_PROJECTION foreground
            // mode BEFORE getMediaProjection() is called, otherwise SecurityException is thrown.
            VlkService.start(context, "Sharing encrypted screen...", withProjection = true)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                if (!VlkService.awaitProjectionForeground(2000L)) {
                    onBanner("error", "Screen share failed: Android did not activate mediaProjection service.")
                    return false
                }
            }
            val mpm = context.getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
            val mp = mpm.getMediaProjection(resultCode, data) ?: run {
                onBanner("error", "Screen share failed: MediaProjection returned null.")
                return false
            }

            val wm = context.getSystemService(Context.WINDOW_SERVICE) as WindowManager
            val metrics = DisplayMetrics()
            @Suppress("DEPRECATION")
            wm.defaultDisplay.getRealMetrics(metrics)
            val rawW = max(2, metrics.widthPixels)
            val rawH = max(2, metrics.heightPixels)
            val scale = min(1.0, maxHeight.toDouble() / max(rawW, rawH).toDouble())
            val w = (((rawW * scale).roundToInt()) and 1.inv()).coerceIn(2, 1920)
            val h = (((rawH * scale).roundToInt()) and 1.inv()).coerceIn(2, 1920)
            val density = metrics.densityDpi

            val ht = HandlerThread("vlk-screen-cap").also { it.start() }
            val handler = Handler(ht.looper)
            val reader = ImageReader.newInstance(w, h, PixelFormat.RGBA_8888, 2)
            val minIntervalMs = (1000L / targetFps.coerceIn(5, 30)).coerceAtLeast(33L)
            val jpegOut = ByteArrayOutputStream(192 * 1024)
            var reusablePadded: Bitmap? = null

            reader.setOnImageAvailableListener({ ir ->
                val img = try { ir.acquireLatestImage() } catch (_: Exception) { null } ?: return@setOnImageAvailableListener
                try {
                    val now = System.currentTimeMillis()
                    if (now - lastCaptureMs < minIntervalMs || !isSharing.get()) return@setOnImageAvailableListener
                    lastCaptureMs = now

                    val plane = img.planes[0]
                    val buffer = plane.buffer
                    buffer.rewind()
                    val pixelStride = plane.pixelStride
                    val rowStride = plane.rowStride
                    val rowPadding = (rowStride - pixelStride * w).coerceAtLeast(0)
                    val paddedW = w + rowPadding / max(pixelStride, 1)

                    var bmpPadded = reusablePadded
                    if (bmpPadded == null || bmpPadded.isRecycled || bmpPadded.width != paddedW || bmpPadded.height != h) {
                        bmpPadded?.let { if (!it.isRecycled) it.recycle() }
                        bmpPadded = Bitmap.createBitmap(paddedW, h, Bitmap.Config.ARGB_8888)
                        reusablePadded = bmpPadded
                    }
                    bmpPadded.copyPixelsFromBuffer(buffer)
                    val bmp = if (paddedW != w) Bitmap.createBitmap(bmpPadded, 0, 0, w, h) else bmpPadded

                    try {
                        var q = 74
                        val ok: Boolean
                        while (true) {
                            jpegOut.reset()
                            bmp.compress(Bitmap.CompressFormat.JPEG, q, jpegOut)
                            if (jpegOut.size() <= CHUNK_PAYLOAD * MAX_CHUNKS || q <= 34) {
                                ok = jpegOut.size() <= CHUNK_PAYLOAD * MAX_CHUNKS
                                break
                            }
                            q -= 10
                        }
                        if (ok) {
                            outgoingFrame.set(
                                EncodedFrame(
                                    width = w,
                                    height = h,
                                    fpsHint = targetFps,
                                    flags = 0,
                                    quality = q,
                                    jpeg = jpegOut.toByteArray()
                                )
                            )
                            txFrameCounter.incrementAndGet()
                        }
                    } finally {
                        if (bmp !== bmpPadded) bmp.recycle()
                    }
                } catch (_: Exception) {
                } finally {
                    img.close()
                }
            }, handler)

            mp.registerCallback(object : MediaProjection.Callback() {
                override fun onStop() {
                    stopCapture(sendStop = true)
                }
            }, handler)

            val vd = mp.createVirtualDisplay(
                "VoiceLinkScreenShare",
                w, h, density,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                reader.surface,
                null,
                handler
            )

            projection = mp
            virtualDisplay = vd
            imageReader = reader
            captureThread = ht
            captureHandler = handler
            isSharing.set(true)
            onScreenState(mapOf("peerSharing" to peerSharing.get(), "selfSharing" to true))
            true
        } catch (e: Exception) {
            stopCapture(sendStop = false)
            onBanner("error", "Screen share error: ${e.message ?: e.javaClass.simpleName}")
            false
        }
    }

    fun stopCapture(sendStop: Boolean = true) {
        val wasSharing = isSharing.getAndSet(false)
        outgoingFrame.set(null)
        try { virtualDisplay?.release() } catch (_: Exception) {}
        try { imageReader?.close() } catch (_: Exception) {}
        try { projection?.stop() } catch (_: Exception) {}
        try { captureThread?.quitSafely() } catch (_: Exception) {}
        virtualDisplay = null
        imageReader = null
        projection = null
        captureThread = null
        captureHandler = null
        if (wasSharing && sendStop) {
            val pkt = ByteArray(8)
            VlkCrypto.writeLeU32(pkt, 0, CTRL_FRAME_STOP)
            pkt[4] = 'S'.code.toByte()
            pkt[5] = 'T'.code.toByte()
            pkt[6] = 'O'.code.toByte()
            pkt[7] = 'P'.code.toByte()
            stopNotices.add(pkt)
        }
        if (wasSharing) {
            onScreenState(mapOf("peerSharing" to peerSharing.get(), "selfSharing" to false))
        }
    }
}
