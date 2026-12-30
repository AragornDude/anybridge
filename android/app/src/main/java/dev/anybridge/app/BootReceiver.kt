package dev.anybridge.app

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log

class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action == Intent.ACTION_BOOT_COMPLETED || intent.action == Intent.ACTION_MY_PACKAGE_REPLACED) {
            try {
                BridgeService.start(context)
            } catch (e: Exception) {
                Log.w("anybridge", "could not start service from ${intent.action}", e)
            }
        }
    }
}
