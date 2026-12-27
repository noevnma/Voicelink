package com.cryptypus.voicelink.engine

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.ImageFormat
import android.graphics.Matrix
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.media.ImageReader
import android.os.Handler
import android.os.HandlerThread
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.FileOutputStream
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import kotlin.math.min

/**
 * Encrypted camera chunker, 3-slot out-of-order assembler (with 8-slot atomic ring buffer),
 * and zero-dependency Android Camera2 sender. Wire-compatible with desktop `src/camera.rs` (0x18).
 */
class VlkCamera(
    private val context: Context,
    private val onCameraFrame: (Map<String, Any?>) -> Unit,
    private val onCameraState: (Map<String, Any?>) -> Unit,
    private val onBanner: (String, String) -> Unit = { _, _ -> }
) {
    companion object {
        const val CAM_CHUNK_PAYLOAD = 1160
        const val CAM_CHUNK_HEADER_LEN = 16
        const val CAM_MAX_CHUNKS = 720
        const val CAM_CTRL_STOP = 0
        const val CAM_FLAG_MIRRORED = 1 shl 0
    }

    data class EncodedCamFrame(
        val width: Int,
        val height: Int,
        val fpsHint: Int,
        val flags: Int,
        val quality: Int,
        val jpeg: ByteArray
    )

    private class CamSlot {
        var id = 0
        var width = 0
        var height = 0
        var fpsHint = 30
        var count = 0
        var have = 0
        var totalBytes = 0
        var parts: Array<ByteArray?> = emptyArray()

        fun reset(frameId: Int, cnt: Int, w: Int, h: Int, fps: Int) {
            id = frameId; count = cnt; width = w; height = h; fpsHint = fps
            have = 0; totalBytes = 0; parts = arrayOfNulls(cnt)
        }

        fun clear() {
            id = 0; count = 0; have = 0; totalBytes = 0; parts = emptyArray()
        }
    }

    private val slots = Array(3) { CamSlot() }
    private var highestCompleted = 0
    private var rxFileIdx = 0
    private var lastEmitMs = 0L
    private var rxFramesInWin = 0
    private var rxBytesInWin = 0L
    private var rxWinStartMs = System.currentTimeMillis()
    private var rxFps = 0.0
    private var rxKbps = 0.0

    val isBroadcasting = AtomicBoolean(false)
    val peerCameraOn = AtomicBoolean(false)
    @Volatile var facingFront = true
    private val stopNotices = ConcurrentLinkedQueue<ByteArray>()
    private val outgoingFrame = AtomicReference<EncodedCamFrame?>(null)

    private var camThread: HandlerThread? = null
    private var camHandler: Handler? = null
    private var camDevice: CameraDevice? = null
    private var camSession: CameraCaptureSession? = null
    private var imageReader: ImageReader? = null
    private var lastCaptureMs = 0L

    fun resetRx() {
        synchronized(slots) {
            slots.forEach { it.clear() }
            highestCompleted = 0
        }
        if (peerCameraOn.getAndSet(false)) {
            onCameraState(mapOf("peerCameraOn" to false, "selfCameraOn" to isBroadcasting.get(), "facingFront" to facingFront))
        }
    }

    fun takeStopPacket(): ByteArray? = stopNotices.poll()
    fun takeOutgoingFrame(): EncodedCamFrame? = outgoingFrame.getAndSet(null)

    fun splitFrame(frameId: Int, frame: EncodedCamFrame): List<ByteArray> {
        if (frameId == CAM_CTRL_STOP || frame.jpeg.isEmpty()) return emptyList()
        val count = (frame.jpeg.size + CAM_CHUNK_PAYLOAD - 1) / CAM_CHUNK_PAYLOAD
        if (count <= 0 || count > CAM_MAX_CHUNKS) return emptyList()
        val w16 = min(frame.width, 65535)
        val h16 = min(frame.height, 65535)
        val out = ArrayList<ByteArray>(count)
        for (i in 0 until count) {
            val start = i * CAM_CHUNK_PAYLOAD
            val len = min(CAM_CHUNK_PAYLOAD, frame.jpeg.size - start)
            val pkt = ByteArray(CAM_CHUNK_HEADER_LEN + len)
            VlkCrypto.writeLeU32(pkt, 0, frameId)
            VlkCrypto.writeLeU16(pkt, 4, i)
            VlkCrypto.writeLeU16(pkt, 6, count)
            VlkCrypto.writeLeU16(pkt, 8, w16)
            VlkCrypto.writeLeU16(pkt, 10, h16)
            pkt[12] = frame.fpsHint.coerceIn(1, 255).toByte()
            pkt[13] = frame.flags.toByte()
            pkt[14] = frame.quality.coerceIn(1, 100).toByte()
            pkt[15] = 0
            System.arraycopy(frame.jpeg, start, pkt, CAM_CHUNK_HEADER_LEN, len)
            out.add(pkt)
        }
        return out
    }

    fun pushIncomingChunk(payload: ByteArray) {
        if (payload.size < 8) return
        val frameId = VlkCrypto.readLeU32(payload, 0)
        if (frameId == CAM_CTRL_STOP) {
            if (payload[4] == 'C'.code.toByte() && payload[5] == 'S'.code.toByte() &&
                payload[6] == 'T'.code.toByte() && payload[7] == 'P'.code.toByte()
            ) {
                resetRx()
            }
            return
        }
        if (payload.size <= CAM_CHUNK_HEADER_LEN || payload.size > CAM_CHUNK_HEADER_LEN + CAM_CHUNK_PAYLOAD) return

        val index = VlkCrypto.readLeU16(payload, 4)
        val count = VlkCrypto.readLeU16(payload, 6)
        if (count <= 0 || count > CAM_MAX_CHUNKS || index >= count) return
        if (Integer.compareUnsigned(frameId, highestCompleted) <= 0 && highestCompleted != 0) return

        val w = VlkCrypto.readLeU16(payload, 8)
        val h = VlkCrypto.readLeU16(payload, 10)
        val fpsHint = payload[12].toInt() and 0xFF

        var completedJpeg: ByteArray? = null
        var outW = w; var outH = h; var outFps = fpsHint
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
                val slice = payload.copyOfRange(CAM_CHUNK_HEADER_LEN, payload.size)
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
            outW = slot.width; outH = slot.height; outFps = slot.fpsHint
            slot.clear()
            for (s in slots) {
                if (s.id != 0 && Integer.compareUnsigned(s.id, frameId) < 0) s.clear()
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

        // Direct in-memory JPEG -> Bitmap decode (ZERO disk writes, ZERO Fresco cache!).
        if (now - lastEmitMs < 16L) return
        lastEmitMs = now
        try {
            val opts = BitmapFactory.Options().apply { inPreferredConfig = Bitmap.Config.ARGB_8888 }
            val bmp = BitmapFactory.decodeByteArray(jpeg, 0, jpeg.size, opts) ?: return
            if (!peerCameraOn.getAndSet(true)) {
                onCameraState(mapOf("peerCameraOn" to true, "selfCameraOn" to isBroadcasting.get(), "facingFront" to facingFront))
            }
            onCameraFrame(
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

    @SuppressLint("MissingPermission")
    fun startCamera(useFront: Boolean = facingFront): Boolean {
        stopCamera(sendStop = false)
        facingFront = useFront
        return try {
            val mgr = context.getSystemService(Context.CAMERA_SERVICE) as CameraManager
            val targetFacing = if (useFront) CameraCharacteristics.LENS_FACING_FRONT else CameraCharacteristics.LENS_FACING_BACK
            val camId = mgr.cameraIdList.firstOrNull { id ->
                mgr.getCameraCharacteristics(id).get(CameraCharacteristics.LENS_FACING) == targetFacing
            } ?: mgr.cameraIdList.firstOrNull() ?: run {
                onBanner("error", "No camera found on this device.")
                return false
            }
            val chars = mgr.getCameraCharacteristics(camId)
            val sensorOrient = chars.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 0
            val map = chars.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
            val sizes = map?.getOutputSizes(ImageFormat.JPEG) ?: emptyArray()
            // Pick crisp 1280x720 or closest <=1280p size so camera looks sharp without choking UDP
            val chosen = sizes.filter { it.width <= 1280 && it.height <= 960 }
                .maxByOrNull { it.width * it.height }
                ?: sizes.minByOrNull { it.width * it.height }
                ?: run {
                    onBanner("error", "Camera does not expose a JPEG output size.")
                    return false
                }

            val ht = HandlerThread("vlk-cam2").also { it.start() }
            val handler = Handler(ht.looper)
            val reader = ImageReader.newInstance(chosen.width, chosen.height, ImageFormat.JPEG, 2)
            val jpegOut = ByteArrayOutputStream(160 * 1024)

            reader.setOnImageAvailableListener({ ir ->
                val img = try { ir.acquireLatestImage() } catch (_: Exception) { null } ?: return@setOnImageAvailableListener
                try {
                    val now = System.currentTimeMillis()
                    if (now - lastCaptureMs < 55L || !isBroadcasting.get()) return@setOnImageAvailableListener
                    lastCaptureMs = now
                    val buf = img.planes[0].buffer
                    val rawBytes = ByteArray(buf.remaining())
                    buf.get(rawBytes)

                    val src = BitmapFactory.decodeByteArray(rawBytes, 0, rawBytes.size) ?: return@setOnImageAvailableListener
                    val matrix = Matrix().apply {
                        if (sensorOrient != 0) postRotate(sensorOrient.toFloat())
                        if (useFront) postScale(-1f, 1f)
                    }
                    val rotated = try {
                        Bitmap.createBitmap(src, 0, 0, src.width, src.height, matrix, true)
                    } finally {
                        src.recycle()
                    }
                    try {
                        var q = 84
                        val ok: Boolean
                        while (true) {
                            jpegOut.reset()
                            rotated.compress(Bitmap.CompressFormat.JPEG, q, jpegOut)
                            if (jpegOut.size() <= CAM_CHUNK_PAYLOAD * CAM_MAX_CHUNKS || q <= 60) {
                                ok = jpegOut.size() <= CAM_CHUNK_PAYLOAD * CAM_MAX_CHUNKS
                                break
                            }
                            q -= 8
                        }
                        if (ok) {
                            outgoingFrame.set(
                                EncodedCamFrame(
                                    width = rotated.width,
                                    height = rotated.height,
                                    fpsHint = 18,
                                    flags = if (useFront) CAM_FLAG_MIRRORED else 0,
                                    quality = q,
                                    jpeg = jpegOut.toByteArray()
                                )
                            )
                        }
                    } finally {
                        rotated.recycle()
                    }
                } catch (_: Exception) {
                } finally {
                    img.close()
                }
            }, handler)

            camThread = ht
            camHandler = handler
            imageReader = reader
            isBroadcasting.set(true)

            mgr.openCamera(camId, object : CameraDevice.StateCallback() {
                override fun onOpened(camera: CameraDevice) {
                    camDevice = camera
                    try {
                        val req = camera.createCaptureRequest(CameraDevice.TEMPLATE_PREVIEW).apply {
                            addTarget(reader.surface)
                            set(CaptureRequest.CONTROL_AF_MODE, CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO)
                            set(CaptureRequest.JPEG_QUALITY, 86.toByte())
                        }
                        @Suppress("DEPRECATION")
                        camera.createCaptureSession(listOf(reader.surface), object : CameraCaptureSession.StateCallback() {
                            override fun onConfigured(session: CameraCaptureSession) {
                                camSession = session
                                try {
                                    session.setRepeatingRequest(req.build(), null, handler)
                                    onCameraState(mapOf("peerCameraOn" to peerCameraOn.get(), "selfCameraOn" to true, "facingFront" to facingFront))
                                } catch (e: Exception) {
                                    onBanner("error", "Camera stream failed: ${e.message}")
                                    stopCamera(sendStop = true)
                                }
                            }
                            override fun onConfigureFailed(session: CameraCaptureSession) {
                                onBanner("error", "Camera session configuration failed.")
                                stopCamera(sendStop = false)
                            }
                        }, handler)
                    } catch (e: Exception) {
                        onBanner("error", "Camera request failed: ${e.message}")
                        stopCamera(sendStop = false)
                    }
                }

                override fun onDisconnected(camera: CameraDevice) {
                    camera.close()
                    stopCamera(sendStop = true)
                }

                override fun onError(camera: CameraDevice, error: Int) {
                    camera.close()
                    onBanner("error", "Camera error code $error.")
                    stopCamera(sendStop = true)
                }
            }, handler)
            true
        } catch (e: Exception) {
            stopCamera(sendStop = false)
            onBanner("error", "Camera error: ${e.message ?: e.javaClass.simpleName}")
            false
        }
    }

    fun flipCamera(): Boolean {
        val next = !facingFront
        facingFront = next
        return if (isBroadcasting.get()) {
            startCamera(next)
        } else {
            onCameraState(mapOf("peerCameraOn" to peerCameraOn.get(), "selfCameraOn" to false, "facingFront" to facingFront))
            true
        }
    }

    fun stopCamera(sendStop: Boolean = true) {
        val wasOn = isBroadcasting.getAndSet(false)
        outgoingFrame.set(null)
        try { camSession?.close() } catch (_: Exception) {}
        try { camDevice?.close() } catch (_: Exception) {}
        try { imageReader?.close() } catch (_: Exception) {}
        try { camThread?.quitSafely() } catch (_: Exception) {}
        camSession = null; camDevice = null; imageReader = null; camThread = null; camHandler = null
        if (wasOn && sendStop) {
            val pkt = ByteArray(8)
            VlkCrypto.writeLeU32(pkt, 0, CAM_CTRL_STOP)
            pkt[4] = 'C'.code.toByte(); pkt[5] = 'S'.code.toByte(); pkt[6] = 'T'.code.toByte(); pkt[7] = 'P'.code.toByte()
            stopNotices.add(pkt)
        }
        if (wasOn) {
            onCameraState(mapOf("peerCameraOn" to peerCameraOn.get(), "selfCameraOn" to false, "facingFront" to facingFront))
        }
    }
}
