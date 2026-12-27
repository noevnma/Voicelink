package com.cryptypus.voicelink.ui

import android.graphics.Color

data class VlkPalette(
    val isDark: Boolean,
    val canvasBg: Int,
    val cardBg: Int,
    val surfaceBg: Int,
    val inputBg: Int,
    val border: Int,
    val textPrimary: Int,
    val textMuted: Int,
    val accent: Int,
    val accentSoft: Int,
    val emerald: Int,
    val emeraldSoft: Int,
    val amber: Int,
    val amberSoft: Int,
    val rose: Int,
    val roseSoft: Int
)

object VlkThemes {
    val OLED_DARK = VlkPalette(
        isDark = true,
        canvasBg = Color.parseColor("#09090B"),
        cardBg = Color.parseColor("#111114"),
        surfaceBg = Color.parseColor("#1A1A20"),
        inputBg = Color.parseColor("#141419"),
        border = Color.parseColor("#27272E"),
        textPrimary = Color.parseColor("#F4F4F6"),
        textMuted = Color.parseColor("#9A9AA6"),
        accent = Color.parseColor("#3B82F6"),
        accentSoft = Color.parseColor("#132544"),
        emerald = Color.parseColor("#10B981"),
        emeraldSoft = Color.parseColor("#0B2A20"),
        amber = Color.parseColor("#F59E0B"),
        amberSoft = Color.parseColor("#2E2009"),
        rose = Color.parseColor("#F43F5E"),
        roseSoft = Color.parseColor("#31121A")
    )

    val LIGHT = VlkPalette(
        isDark = false,
        canvasBg = Color.parseColor("#F4F6FA"),
        cardBg = Color.parseColor("#FFFFFF"),
        surfaceBg = Color.parseColor("#EBEEF5"),
        inputBg = Color.parseColor("#F8FAFC"),
        border = Color.parseColor("#D4D9E4"),
        textPrimary = Color.parseColor("#0F172A"),
        textMuted = Color.parseColor("#64748B"),
        accent = Color.parseColor("#2563EB"),
        accentSoft = Color.parseColor("#DBEAFE"),
        emerald = Color.parseColor("#059669"),
        emeraldSoft = Color.parseColor("#D1FAE5"),
        amber = Color.parseColor("#D97706"),
        amberSoft = Color.parseColor("#FEF3C7"),
        rose = Color.parseColor("#E11D48"),
        roseSoft = Color.parseColor("#FFE4E6")
    )
}
