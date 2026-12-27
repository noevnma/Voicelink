package com.cryptypus.voicelink.ui

import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.RectF
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.SeekBar
import android.widget.Switch
import android.widget.TextView

fun Context.dp(value: Int): Int = (value * resources.displayMetrics.density).toInt()
fun Context.dpF(value: Float): Float = value * resources.displayMetrics.density

fun Context.roundedBg(fill: Int, radiusDp: Int, strokeColor: Int = 0, strokeDp: Int = 0): GradientDrawable =
    GradientDrawable().apply {
        shape = GradientDrawable.RECTANGLE
        cornerRadius = dpF(radiusDp.toFloat())
        setColor(fill)
        if (strokeDp > 0 && strokeColor != 0) {
            setStroke(dp(strokeDp), strokeColor)
        }
    }

fun Context.makeCard(p: VlkPalette, padDp: Int = 14, radiusDp: Int = 14): LinearLayout =
    LinearLayout(this).apply {
        orientation = LinearLayout.VERTICAL
        background = roundedBg(p.cardBg, radiusDp, p.border, 1)
        val pad = dp(padDp)
        setPadding(pad, pad, pad, pad)
    }

fun Context.makeRow(gravity: Int = Gravity.CENTER_VERTICAL): LinearLayout =
    LinearLayout(this).apply {
        orientation = LinearLayout.HORIZONTAL
        this.gravity = gravity
    }

fun Context.makeText(
    text: String,
    color: Int,
    sizeSp: Float = 13f,
    bold: Boolean = false,
    mono: Boolean = false
): TextView = TextView(this).apply {
    this.text = text
    setTextColor(color)
    textSize = sizeSp
    typeface = when {
        mono && bold -> Typeface.create(Typeface.MONOSPACE, Typeface.BOLD)
        mono -> Typeface.MONOSPACE
        bold -> Typeface.DEFAULT_BOLD
        else -> Typeface.DEFAULT
    }
}

fun Context.makeButton(
    text: String,
    fill: Int,
    textColor: Int,
    strokeColor: Int = 0,
    radiusDp: Int = 10,
    padHDp: Int = 14,
    padVDp: Int = 11,
    sizeSp: Float = 13.5f,
    onClick: () -> Unit
): TextView = TextView(this).apply {
    this.text = text
    setTextColor(textColor)
    textSize = sizeSp
    typeface = Typeface.DEFAULT_BOLD
    gravity = Gravity.CENTER
    background = roundedBg(fill, radiusDp, strokeColor, if (strokeColor != 0) 1 else 0)
    setPadding(dp(padHDp), dp(padVDp), dp(padHDp), dp(padVDp))
    isClickable = true
    isFocusable = true
    setOnClickListener { onClick() }
}

fun Context.makeInput(
    p: VlkPalette,
    hint: String,
    initial: String = "",
    password: Boolean = false,
    numeric: Boolean = false
): EditText = EditText(this).apply {
    this.hint = hint
    setText(initial)
    setTextColor(p.textPrimary)
    setHintTextColor(p.textMuted)
    textSize = 14f
    isSingleLine = true
    background = roundedBg(p.inputBg, 10, p.border, 1)
    setPadding(dp(12), dp(11), dp(12), dp(11))
    inputType = when {
        password -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
        numeric -> InputType.TYPE_CLASS_NUMBER
        else -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
    }
}

fun Context.makeToggleRow(
    p: VlkPalette,
    title: String,
    subtitle: String? = null,
    checked: Boolean,
    onChanged: (Boolean) -> Unit
): Pair<LinearLayout, Switch> {
    val row = makeRow()
    val textCol = LinearLayout(this).apply {
        orientation = LinearLayout.VERTICAL
        addView(makeText(title, p.textPrimary, 13.5f, bold = true))
        if (!subtitle.isNullOrEmpty()) {
            addView(makeText(subtitle, p.textMuted, 11.5f))
        }
    }
    row.addView(textCol, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
    val sw = Switch(this).apply {
        isChecked = checked
        setOnCheckedChangeListener { _, isChecked -> onChanged(isChecked) }
    }
    row.addView(sw)
    return row to sw
}

fun Context.makeSliderRow(
    p: VlkPalette,
    label: String,
    max: Int,
    progress: Int,
    valueFormatter: (Int) -> String,
    onChanged: (Int) -> Unit
): Pair<LinearLayout, TextView> {
    val col = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
    val hdr = makeRow()
    hdr.addView(makeText(label, p.textPrimary, 12.5f, bold = true), LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
    val valTv = makeText(valueFormatter(progress), p.emerald, 12f, bold = true, mono = true)
    hdr.addView(valTv)
    col.addView(hdr)
    val seek = SeekBar(this).apply {
        this.max = max
        this.progress = progress.coerceIn(0, max)
        setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
            override fun onProgressChanged(sb: SeekBar?, prog: Int, fromUser: Boolean) {
                valTv.text = valueFormatter(prog)
                if (fromUser) onChanged(prog)
            }
            override fun onStartTrackingTouch(sb: SeekBar?) {}
            override fun onStopTrackingTouch(sb: SeekBar?) {}
        })
    }
    col.addView(seek, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT))
    return col to valTv
}

fun LinearLayout.addGap(dpHeight: Int) {
    addView(View(context), LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, context.dp(dpHeight)))
}

fun LinearLayout.addHGap(dpWidth: Int) {
    addView(View(context), LinearLayout.LayoutParams(context.dp(dpWidth), 1))
}

class MeterBarView(context: Context, private val palette: VlkPalette) : View(context) {
    private val bgPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = palette.surfaceBg }
    private val fgPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = palette.emerald }
    private val rect = RectF()
    @Volatile var level: Float = 0f
        set(value) {
            field = value.coerceIn(0f, 1f)
            postInvalidateOnAnimation()
        }

    override fun onDraw(canvas: Canvas) {
        val h = height.toFloat()
        val w = width.toFloat()
        val r = h * 0.5f
        rect.set(0f, 0f, w, h)
        canvas.drawRoundRect(rect, r, r, bgPaint)
        if (level > 0.01f) {
            fgPaint.color = when {
                level > 0.88f -> palette.rose
                level > 0.68f -> palette.amber
                else -> palette.emerald
            }
            rect.set(0f, 0f, w * level, h)
            canvas.drawRoundRect(rect, r, r, fgPaint)
        }
    }
}
