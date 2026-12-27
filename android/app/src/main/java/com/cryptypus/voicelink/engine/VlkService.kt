package com.cryptypus.voicelink.engine

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Foreground Service (`microphone|mediaProjection` types) so VoiceLink calls,
 * streams, and screen sharing continue uninterrupted on Android 10â€“16.
 */
class VlkService : Service() {
    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val label = intent?.getStringExtra("label") ?: "VoiceLink encrypted audio active"
        val withProjection = intent?.getBooleanExtra("projection", false) ?: false
        val channelId = "voicelink_active"
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            if (nm.getNotificationChannel(channelId) == null) {
                nm.createNotificationChannel(
                    NotificationChannel(channelId, "VoiceLink Active Audio", NotificationManager.IMPORTANCE_LOW)
                )
            }
        }
        val builder = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            Notification.Builder(this, channelId)
        } else {
            @Suppress("DEPRECATION")
            Notification.Builder(this)
        }
        val smallIcon = resources.getIdentifier("ic_stat_voicelink", "drawable", packageName)
            .takeIf { it != 0 } ?: android.R.drawable.ic_btn_speak_now
        val notification = builder
            .setContentTitle("VoiceLink Encrypted")
            .setContentText(label)
            .setSmallIcon(smallIcon)
            .setColor(0xFF3B82F6.toInt())
            .setOngoing(true)
            .build()

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            val fgType = if (withProjection) {
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE or ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
            } else {
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
            }
            try {
                startForeground(48000, notification, fgType)
                if (withProjection) {
                    projectionFgActive.set(true)
                    projectionLatch?.countDown()
                }
            } catch (_: Exception) {
                try {
                    startForeground(48000, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE)
                } catch (_: Exception) {}
                if (withProjection) {
                    projectionFgActive.set(false)
                    projectionLatch?.countDown()
                }
            }
        } else {
            startForeground(48000, notification)
            if (withProjection) {
                projectionFgActive.set(true)
                projectionLatch?.countDown()
            }
        }
        return START_STICKY
    }

    override fun onDestroy() {
        projectionFgActive.set(false)
        super.onDestroy()
    }

    companion object {
        private val projectionFgActive = AtomicBoolean(false)
        @Volatile private var projectionLatch: CountDownLatch? = null

        fun start(context: Context, label: String, withProjection: Boolean = false) {
            if (withProjection && !projectionFgActive.get()) {
                projectionLatch = CountDownLatch(1)
            }
            val intent = Intent(context, VlkService::class.java)
                .putExtra("label", label)
                .putExtra("projection", withProjection)
            try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    context.startForegroundService(intent)
                } else {
                    context.startService(intent)
                }
            } catch (_: Exception) {
                if (withProjection) projectionLatch?.countDown()
            }
        }

        fun awaitProjectionForeground(timeoutMs: Long = 1500L): Boolean {
            if (projectionFgActive.get()) return true
            val latch = projectionLatch ?: return false
            return try {
                latch.await(timeoutMs, TimeUnit.MILLISECONDS) && projectionFgActive.get()
            } catch (_: InterruptedException) {
                false
            }
        }

        fun stop(context: Context) {
            projectionFgActive.set(false)
            try { context.stopService(Intent(context, VlkService::class.java)) } catch (_: Exception) {}
        }
    }
}
