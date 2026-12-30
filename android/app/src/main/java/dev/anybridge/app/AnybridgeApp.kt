package dev.anybridge.app

import android.app.Application

class AnybridgeApp : Application() {
    override fun onCreate() {
        super.onCreate()
        Notifications.ensureChannels(this)
        FileTransfers.init(this)
    }
}
