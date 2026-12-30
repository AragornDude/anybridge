package dev.anybridge.app

import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.media.AudioManager
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.IBinder
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import uniffi.anybridge_ffi.AudioHost

/**
 * Foreground service (type connectedDevice) that keeps the bridge alive in the background.
 * It only holds the bridge, a network monitor and a Wi-Fi multicast lock.
 */
class BridgeService : Service(), AudioHost {
    private var monitor: NetworkMonitor? = null
    private var multicastLock: WifiManager.MulticastLock? = null
    private val main = Handler(Looper.getMainLooper())
    private var connectedCount = 0
    private var playingFrom: String? = null
    private var wifiLocks: List<WifiManager.WifiLock> = emptyList()
    private var modeListener: AudioManager.OnModeChangedListener? = null
    private var transferLocks: List<Any> = emptyList()

    override fun onCreate() {
        super.onCreate()
        Notifications.ensureChannels(this)
        ServiceCompat.startForeground(
            this,
            Notifications.SERVICE_ID,
            Notifications.serviceNotification(this, 0),
            ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE,
        )
        BridgeRuntime.onConnectionsChanged = { n ->
            main.post {
                connectedCount = n
                refreshNotification()
            }
        }
        BridgeRuntime.onAudioMutedChanged = { main.post { refreshNotification() } }
        FileTransfers.onBusyChanged = { busy -> main.post { setTransferLocks(busy) } }
        BridgeRuntime.start(applicationContext)
        BridgeRuntime.setAudioHost(this)
        watchCalls()
        BridgeRuntime.startBluetooth()
        multicastLock = (applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager)
            .createMulticastLock("anybridge").apply {
                setReferenceCounted(false)
                acquire()
            }
        monitor = NetworkMonitor(this).also { it.start() }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_TOGGLE_MUTE) BridgeRuntime.toggleAudioMuted()
        return START_STICKY
    }

    private fun refreshNotification() {
        getSystemService(NotificationManager::class.java)
            .notify(Notifications.SERVICE_ID, Notifications.serviceNotification(this, connectedCount, playingFrom))
    }

    // ------------------------------------------------------------------ audio (AudioHost)

    /** Called from a Rust thread when the desktop starts streaming to us. */
    override fun playbackStarted(fromName: String) {
        main.post {
            playingFrom = fromName
            // Media playback type keeps background playback legitimate on Android 14+.
            ServiceCompat.startForeground(
                this,
                Notifications.SERVICE_ID,
                Notifications.serviceNotification(this, connectedCount, fromName),
                ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE or ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK,
            )
            // Wi-Fi power saving can hold incoming packets for 100 ms+; disable it while playing.
            val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
            @Suppress("DEPRECATION")
            wifiLocks = listOf(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, WifiManager.WIFI_MODE_FULL_HIGH_PERF).mapNotNull { mode ->
                runCatching { wm.createWifiLock(mode, "anybridge-audio").apply { setReferenceCounted(false); acquire() } }.getOrNull()
            }
            BridgeRuntime.audioPlaybackChanged(true)
        }
    }

    override fun playbackStopped() {
        main.post {
            playingFrom = null
            wifiLocks.forEach { runCatching { it.release() } }
            wifiLocks = emptyList()
            ServiceCompat.startForeground(
                this,
                Notifications.SERVICE_ID,
                Notifications.serviceNotification(this, connectedCount),
                ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE,
            )
            BridgeRuntime.audioPlaybackChanged(false)
        }
    }

    /**
     * While files are moving: keep the CPU awake (screen-off transfers would otherwise stall)
     * and Wi-Fi out of power-save. Released as soon as the last transfer ends.
     */
    private fun setTransferLocks(busy: Boolean) {
        transferLocks.forEach {
            runCatching {
                when (it) {
                    is android.os.PowerManager.WakeLock -> it.release()
                    is WifiManager.WifiLock -> it.release()
                }
            }
        }
        transferLocks = emptyList()
        if (!busy) return
        val pm = getSystemService(android.os.PowerManager::class.java)
        val wake = pm.newWakeLock(android.os.PowerManager.PARTIAL_WAKE_LOCK, "anybridge:transfer").apply {
            setReferenceCounted(false)
            acquire(6 * 60 * 60 * 1000L) // safety cap
        }
        val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
        @Suppress("DEPRECATION")
        val wifi = runCatching {
            wm.createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "anybridge-transfer").apply { setReferenceCounted(false); acquire() }
        }.getOrNull()
        transferLocks = listOfNotNull(wake, wifi)
    }

    /** Silence desktop audio during phone/VoIP calls. */
    private fun watchCalls() {
        if (Build.VERSION.SDK_INT < 31) return
        val am = getSystemService(AudioManager::class.java)
        val l = AudioManager.OnModeChangedListener { mode ->
            BridgeRuntime.setCallMuted(mode == AudioManager.MODE_IN_CALL || mode == AudioManager.MODE_IN_COMMUNICATION)
        }
        am.addOnModeChangedListener(mainExecutor, l)
        modeListener = l
    }

    override fun onDestroy() {
        if (Build.VERSION.SDK_INT >= 31) modeListener?.let { getSystemService(AudioManager::class.java).removeOnModeChangedListener(it) }
        wifiLocks.forEach { runCatching { it.release() } }
        FileTransfers.onBusyChanged = null
        setTransferLocks(false)
        BridgeRuntime.setAudioHost(null)
        monitor?.stop()
        multicastLock?.release()
        BridgeRuntime.onConnectionsChanged = null
        BridgeRuntime.onAudioMutedChanged = null
        BridgeRuntime.stop()
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    companion object {
        const val ACTION_TOGGLE_MUTE = "dev.anybridge.app.TOGGLE_MUTE"

        fun start(ctx: Context) {
            ContextCompat.startForegroundService(ctx, Intent(ctx, BridgeService::class.java))
        }
    }
}
