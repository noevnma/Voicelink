package com.cryptypus.voicelink.ui

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.RectF
import android.view.MotionEvent
import android.view.View
import kotlin.math.min

/**
 * Direct-in-memory Bitmap renderer for encrypted VoiceLink Screen Share & Camera streams.
 * Zero disk writes, zero Fresco URI cache, zero double-buffer flicker, smooth pinch/drag zoom!
 */
class VideoStageView(context: Context) : View(context) {
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG or Paint.FILTER_BITMAP_FLAG)
    private val dst = RectF()
    private val lock = Any()

    @Volatile private var currentBitmap: Bitmap? = null
    @Volatile var zoom: Float = 1f
        set(value) {
            field = value.coerceIn(1f, 4f)
            if (field <= 1.01f) {
                panX = 0f; panY = 0f
            }
            postInvalidateOnAnimation()
        }
    private var panX = 0f
    private var panY = 0f
    private var lastTouchX = 0f
    private var lastTouchY = 0f

    var onBitmapRecycledHint: ((Bitmap) -> Unit)? = null

    fun setBitmapFrame(bmp: Bitmap?) {
        synchronized(lock) {
            currentBitmap = bmp
        }
        postInvalidateOnAnimation()
    }

    fun clearFrame() {
        synchronized(lock) {
            currentBitmap = null
        }
        panX = 0f; panY = 0f
        postInvalidateOnAnimation()
    }

    override fun onDraw(canvas: Canvas) {
        canvas.drawColor(Color.BLACK)
        val bmp = synchronized(lock) { currentBitmap } ?: return
        if (bmp.isRecycled || bmp.width <= 0 || bmp.height <= 0 || width <= 0 || height <= 0) return

        val vw = width.toFloat()
        val vh = height.toFloat()
        val scale = min(vw / bmp.width.toFloat(), vh / bmp.height.toFloat()) * zoom
        val dw = bmp.width * scale
        val dh = bmp.height * scale

        val maxPanX = ((dw - vw) * 0.5f).coerceAtLeast(0f)
        val maxPanY = ((dh - vh) * 0.5f).coerceAtLeast(0f)
        panX = panX.coerceIn(-maxPanX, maxPanX)
        panY = panY.coerceIn(-maxPanY, maxPanY)

        val left = (vw - dw) * 0.5f + panX
        val top = (vh - dh) * 0.5f + panY
        dst.set(left, top, left + dw, top + dh)
        canvas.drawBitmap(bmp, null, dst, paint)
    }

    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(event: MotionEvent): Boolean {
        if (zoom <= 1.01f) return false
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                parent?.requestDisallowInterceptTouchEvent(true)
                lastTouchX = event.x
                lastTouchY = event.y
                return true
            }
            MotionEvent.ACTION_MOVE -> {
                val dx = event.x - lastTouchX
                val dy = event.y - lastTouchY
                lastTouchX = event.x
                lastTouchY = event.y
                panX += dx
                panY += dy
                invalidate()
                return true
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                parent?.requestDisallowInterceptTouchEvent(false)
            }
        }
        return super.onTouchEvent(event)
    }
}
