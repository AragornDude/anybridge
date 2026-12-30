package dev.anybridge.app

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.ContextCompat
import java.util.concurrent.atomic.AtomicInteger

object Notifications {
    const val CHANNEL_SERVICE = "service"
    const val CHANNEL_PINGS = "pings"
    const val CHANNEL_EVENTS = "events"
    const val CHANNEL_TRANSFERS = "transfers"
    const val SERVICE_ID = 1
    private val nextId = AtomicInteger(100)

    fun ensureChannels(ctx: Context) {
        val nm = ctx.getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_SERVICE, "Background connection", NotificationManager.IMPORTANCE_MIN).apply {
                description = "Keeps anybridge connected to your devices"
                setShowBadge(false)
            }
        )
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_PINGS, "Pings", NotificationManager.IMPORTANCE_HIGH).apply {
                description = "Pings sent from your other devices"
            }
        )
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_EVENTS, "Pairing, devices and received files", NotificationManager.IMPORTANCE_DEFAULT)
        )
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_TRANSFERS, "File transfer progress", NotificationManager.IMPORTANCE_LOW).apply {
                setShowBadge(false)
            }
        )
    }

    fun openAppIntent(ctx: Context): PendingIntent = openApp(ctx)

    private fun openApp(ctx: Context): PendingIntent = PendingIntent.getActivity(
        ctx, 0,
        Intent(ctx, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )

    private fun toggleMute(ctx: Context): PendingIntent = PendingIntent.getService(
        ctx, 1,
        Intent(ctx, BridgeService::class.java).setAction(BridgeService.ACTION_TOGGLE_MUTE),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )

    fun serviceNotification(ctx: Context, connected: Int, playingFrom: String? = null): Notification {
        val muted = BridgeRuntime.audioMuted.value
        val b = NotificationCompat.Builder(ctx, CHANNEL_SERVICE)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(
                when {
                    playingFrom == null -> "anybridge"
                    muted -> "Muted · audio from $playingFrom"
                    else -> "Playing audio from $playingFrom"
                }
            )
            .setContentText(if (connected == 1) "1 device connected" else "$connected devices connected")
            .setOngoing(true)
            .setSilent(true)
            .setPriority(NotificationCompat.PRIORITY_MIN)
            .setContentIntent(openApp(ctx))
        if (playingFrom != null || muted) b.addAction(0, if (muted) "Unmute" else "Mute", toggleMute(ctx))
        return b.build()
    }

    fun show(ctx: Context, channel: String, title: String, text: String) {
        if (ContextCompat.checkSelfPermission(ctx, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
            return
        }
        val n = NotificationCompat.Builder(ctx, channel)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(title)
            .setContentText(text)
            .setAutoCancel(true)
            .setPriority(if (channel == CHANNEL_PINGS) NotificationCompat.PRIORITY_HIGH else NotificationCompat.PRIORITY_DEFAULT)
            .setContentIntent(openApp(ctx))
            .build()
        NotificationManagerCompat.from(ctx).notify(nextId.getAndIncrement(), n)
    }
}
