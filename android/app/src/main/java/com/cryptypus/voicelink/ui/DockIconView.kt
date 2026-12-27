package com.cryptypus.voicelink.ui

import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.Path
import android.graphics.RectF
import android.graphics.Typeface
import android.view.Gravity
import android.view.View
import android.widget.LinearLayout
import android.widget.TextView

enum class DockGlyph {
    MIC, MIC_OFF, HEADPHONES, HEADPHONES_OFF, SPEAKER, CAM, CAM_OFF, FLIP, SHARE, STOP_SHARE, END_CALL
}

/** Crisp anti-aliased vector glyph drawn natively inside a circular dock button. */
class DockGlyphView(context: Context) : View(context) {
    private val stroke = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        strokeCap = Paint.Cap.ROUND
        strokeJoin = Paint.Join.ROUND
    }
    private val fill = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.FILL
    }
    private val path = Path()
    private val rect = RectF()

    var glyph: DockGlyph = DockGlyph.MIC
        set(value) { field = value; invalidate() }
    var tint: Int = 0xFFFFFFFF.toInt()
        set(value) { field = value; invalidate() }

    override fun onDraw(canvas: Canvas) {
        val w = width.toFloat()
        val h = height.toFloat()
        val s = minOf(w, h)
        val cx = w * 0.5f
        val cy = h * 0.5f
        val u = s / 24f

        stroke.color = tint
        stroke.strokeWidth = 2.0f * u
        fill.color = tint

        when (glyph) {
            DockGlyph.MIC, DockGlyph.MIC_OFF -> {
                rect.set(cx - 3.2f * u, cy - 8f * u, cx + 3.2f * u, cy + 1f * u)
                canvas.drawRoundRect(rect, 3.2f * u, 3.2f * u, stroke)
                rect.set(cx - 6f * u, cy - 4f * u, cx + 6f * u, cy + 4.5f * u)
                canvas.drawArc(rect, 0f, 180f, false, stroke)
                canvas.drawLine(cx, cy + 4.5f * u, cx, cy + 8f * u, stroke)
                canvas.drawLine(cx - 3.5f * u, cy + 8f * u, cx + 3.5f * u, cy + 8f * u, stroke)
                if (glyph == DockGlyph.MIC_OFF) {
                    canvas.drawLine(cx - 7.5f * u, cy - 7.5f * u, cx + 7.5f * u, cy + 7.5f * u, stroke)
                }
            }
            DockGlyph.HEADPHONES, DockGlyph.HEADPHONES_OFF -> {
                rect.set(cx - 7f * u, cy - 7f * u, cx + 7f * u, cy + 7f * u)
                canvas.drawArc(rect, 180f, 180f, false, stroke)
                rect.set(cx - 8f * u, cy, cx - 4.2f * u, cy + 6.5f * u)
                canvas.drawRoundRect(rect, 1.8f * u, 1.8f * u, stroke)
                rect.set(cx + 4.2f * u, cy, cx + 8f * u, cy + 6.5f * u)
                canvas.drawRoundRect(rect, 1.8f * u, 1.8f * u, stroke)
                if (glyph == DockGlyph.HEADPHONES_OFF) {
                    canvas.drawLine(cx - 7.5f * u, cy - 7.5f * u, cx + 7.5f * u, cy + 7.5f * u, stroke)
                }
            }
            DockGlyph.SPEAKER -> {
                path.reset()
                path.moveTo(cx - 7.5f * u, cy - 2.6f * u)
                path.lineTo(cx - 4f * u, cy - 2.6f * u)
                path.lineTo(cx + 0.5f * u, cy - 6.5f * u)
                path.lineTo(cx + 0.5f * u, cy + 6.5f * u)
                path.lineTo(cx - 4f * u, cy + 2.6f * u)
                path.lineTo(cx - 7.5f * u, cy + 2.6f * u)
                path.close()
                canvas.drawPath(path, stroke)
                rect.set(cx + 0.5f * u, cy - 3.5f * u, cx + 4.5f * u, cy + 3.5f * u)
                canvas.drawArc(rect, -55f, 110f, false, stroke)
                rect.set(cx + 0.5f * u, cy - 6.5f * u, cx + 7.5f * u, cy + 6.5f * u)
                canvas.drawArc(rect, -55f, 110f, false, stroke)
            }
            DockGlyph.CAM, DockGlyph.CAM_OFF -> {
                rect.set(cx - 8f * u, cy - 4.8f * u, cx + 3f * u, cy + 4.8f * u)
                canvas.drawRoundRect(rect, 2f * u, 2f * u, stroke)
                path.reset()
                path.moveTo(cx + 3f * u, cy - 1.8f * u)
                path.lineTo(cx + 8f * u, cy - 4.5f * u)
                path.lineTo(cx + 8f * u, cy + 4.5f * u)
                path.lineTo(cx + 3f * u, cy + 1.8f * u)
                path.close()
                canvas.drawPath(path, stroke)
                if (glyph == DockGlyph.CAM_OFF) {
                    canvas.drawLine(cx - 8f * u, cy - 7f * u, cx + 8f * u, cy + 7f * u, stroke)
                }
            }
            DockGlyph.FLIP -> {
                rect.set(cx - 6.5f * u, cy - 6.5f * u, cx + 6.5f * u, cy + 6.5f * u)
                canvas.drawArc(rect, -140f, 120f, false, stroke)
                canvas.drawArc(rect, 40f, 120f, false, stroke)
                // Arrowheads
                canvas.drawLine(cx + 5.2f * u, cy - 5.2f * u, cx + 6.5f * u, cy - 1.5f * u, stroke)
                canvas.drawLine(cx + 2.8f * u, cy - 2.3f * u, cx + 6.5f * u, cy - 1.5f * u, stroke)
                canvas.drawLine(cx - 5.2f * u, cy + 5.2f * u, cx - 6.5f * u, cy + 1.5f * u, stroke)
                canvas.drawLine(cx - 2.8f * u, cy + 2.3f * u, cx - 6.5f * u, cy + 1.5f * u, stroke)
            }
            DockGlyph.SHARE, DockGlyph.STOP_SHARE -> {
                rect.set(cx - 8f * u, cy - 6f * u, cx + 8f * u, cy + 4f * u)
                canvas.drawRoundRect(rect, 2f * u, 2f * u, stroke)
                canvas.drawLine(cx - 4f * u, cy + 7.2f * u, cx + 4f * u, cy + 7.2f * u, stroke)
                canvas.drawLine(cx, cy + 4f * u, cx, cy + 7.2f * u, stroke)
                if (glyph == DockGlyph.SHARE) {
                    canvas.drawLine(cx, cy + 1.5f * u, cx, cy - 3.2f * u, stroke)
                    canvas.drawLine(cx - 2.5f * u, cy - 0.8f * u, cx, cy - 3.2f * u, stroke)
                    canvas.drawLine(cx + 2.5f * u, cy - 0.8f * u, cx, cy - 3.2f * u, stroke)
                } else {
                    rect.set(cx - 2.6f * u, cy - 3.6f * u, cx + 2.6f * u, cy + 1.6f * u)
                    canvas.drawRoundRect(rect, 0.8f * u, 0.8f * u, fill)
                }
            }
            DockGlyph.END_CALL -> {
                // Sleek hangup phone arc
                rect.set(cx - 8.5f * u, cy - 2.5f * u, cx + 8.5f * u, cy + 9f * u)
                canvas.drawArc(rect, 200f, 140f, false, stroke)
                canvas.drawCircle(cx - 7.5f * u, cy + 1.5f * u, 1.5f * u, fill)
                canvas.drawCircle(cx + 7.5f * u, cy + 1.5f * u, 1.5f * u, fill)
            }
        }
    }
}

/** Discord-style circular icon button + crisp single-line caption (never wraps!). */
class DockActionView(context: Context, label: String, onClick: () -> Unit) : LinearLayout(context) {
    val circle: LinearLayout
    val glyphView: DockGlyphView
    val caption: TextView

    init {
        orientation = VERTICAL
        gravity = Gravity.CENTER_HORIZONTAL
        isClickable = true
        isFocusable = true
        setOnClickListener { onClick() }

        circle = LinearLayout(context).apply {
            gravity = Gravity.CENTER
        }
        glyphView = DockGlyphView(context)
        circle.addView(glyphView, LayoutParams(context.dp(20), context.dp(20)))
        addView(circle, LayoutParams(context.dp(40), context.dp(40)))

        caption = TextView(context).apply {
            text = label
            textSize = 9.5f
            maxLines = 1
            isSingleLine = true
            typeface = Typeface.DEFAULT_BOLD
            gravity = Gravity.CENTER
        }
        val capLp = LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT).apply {
            topMargin = context.dp(4)
        }
        addView(caption, capLp)
    }

    fun applyStyle(
        glyph: DockGlyph,
        label: String,
        circleFill: Int,
        circleStroke: Int,
        iconTint: Int,
        captionColor: Int
    ) {
        glyphView.glyph = glyph
        glyphView.tint = iconTint
        circle.background = context.roundedBg(circleFill, 20, circleStroke, if (circleStroke != 0) 1 else 0)
        caption.text = label
        caption.setTextColor(captionColor)
    }
}
