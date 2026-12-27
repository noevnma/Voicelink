package com.cryptypus.voicelink

import android.app.Application
import android.util.Log

class VoiceLinkApp : Application() {
    override fun onCreate() {
        super.onCreate()
        instance = this
        val prev = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { t, e ->
            Log.e("VoiceLink", "Uncaught exception on ${t.name}", e)
            prev?.uncaughtException(t, e)
        }
    }

    companion object {
        lateinit var instance: VoiceLinkApp
            private set
    }
}
