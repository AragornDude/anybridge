package dev.anybridge.app

import android.content.Context
import android.os.Build
import android.util.Log
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.anybridge_ffi.Bridge
import uniffi.anybridge_ffi.BridgeEvent
import uniffi.anybridge_ffi.BridgeException
import uniffi.anybridge_ffi.AudioHost
import uniffi.anybridge_ffi.BluetoothHost
import uniffi.anybridge_ffi.BridgeListener
import uniffi.anybridge_ffi.LocalDevice
import uniffi.anybridge_ffi.NearbyDevice
import uniffi.anybridge_ffi.NetAddr
import uniffi.anybridge_ffi.PairingOffer
import uniffi.anybridge_ffi.Peer
import uniffi.anybridge_ffi.PluginSetting
import java.io.File

/** A code-comparison prompt from nearby pairing. */
data class SasRequest(val requestId: ULong, val name: String, val code: String)

/** Process-wide owner of the Rust bridge. The foreground service starts and stops it. */
object BridgeRuntime {
    private const val TAG = "anybridge"
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val lock = Any()
    @Volatile private var bridge: Bridge? = null
    private lateinit var appContext: Context

    private val _peers = MutableStateFlow<List<Peer>>(emptyList())
    val peers: StateFlow<List<Peer>> = _peers
    private val _local = MutableStateFlow<LocalDevice?>(null)
    val local: StateFlow<LocalDevice?> = _local
    private val _status = MutableStateFlow<String?>(null)
    /** Non-null when the bridge failed to start. */
    val status: StateFlow<String?> = _status
    private val _messages = MutableSharedFlow<String>(extraBufferCapacity = 16)
    val messages: SharedFlow<String> = _messages
    private val _nearby = MutableStateFlow<List<NearbyDevice>>(emptyList())
    val nearby: StateFlow<List<NearbyDevice>> = _nearby
    private val _nearbyActive = MutableStateFlow(false)
    val nearbyActive: StateFlow<Boolean> = _nearbyActive
    private val _sas = MutableStateFlow<SasRequest?>(null)
    val sas: StateFlow<SasRequest?> = _sas
    private val _audioStatus = MutableStateFlow<String?>(null)
    /** Human-readable playback status (null when not playing). */
    val audioStatus: StateFlow<String?> = _audioStatus
    private var audioPoll: kotlinx.coroutines.Job? = null
    private val _btStatus = MutableStateFlow("Bluetooth: starting…")
    val btStatus: StateFlow<String> = _btStatus
    private var bluetooth: BluetoothLink? = null
    private val _paired = MutableSharedFlow<String>(extraBufferCapacity = 4)
    /** Emits the peer name whenever a pairing completes (either method, either role). */
    val paired: SharedFlow<String> = _paired

    /** Called whenever the connected-device count may have changed. */
    @Volatile var onConnectionsChanged: ((Int) -> Unit)? = null

    fun start(ctx: Context) {
        synchronized(lock) {
            if (bridge != null) return
            appContext = ctx.applicationContext
            try {
                val dataDir = File(appContext.noBackupFilesDir, "bridge").apply { mkdirs() }
                val b = Bridge(dataDir.absolutePath, deviceName(), KeystoreSecrets(appContext), Listener)
                FileTransfers.init(appContext)
                b.setFileHost(FileTransfers)
                b.start()
                bridge = b
                FileTransfers.reload(b.transfers())
                applyMute()
                _local.value = b.localDevice()
                _status.value = null
                refresh()
            } catch (e: Exception) {
                Log.e(TAG, "bridge failed to start", e)
                _status.value = "Could not start: ${e.message}"
            }
        }
    }

    /** Start (or retry, e.g. after permissions were granted) the Bluetooth transport. */
    fun startBluetooth() {
        if (bridge == null) return
        val link = bluetooth ?: BluetoothLink(appContext).also { bluetooth = it }
        link.start()
    }

    fun setAudioHost(host: AudioHost?) {
        bridge?.setAudioHost(host)
    }

    private val _audioMuted = MutableStateFlow(false)
    /** User-chosen mute: silences playback but keeps the stream connected and buffering. */
    val audioMuted: StateFlow<Boolean> = _audioMuted
    @Volatile private var callMuted = false
    /** Called when [audioMuted] changes, so the service can refresh its notification. */
    @Volatile var onAudioMutedChanged: (() -> Unit)? = null

    fun setAudioMuted(muted: Boolean) {
        _audioMuted.value = muted
        applyMute()
        onAudioMutedChanged?.invoke()
    }

    fun toggleAudioMuted() = setAudioMuted(!_audioMuted.value)

    /** Automatic mute during phone/VoIP calls; independent of the user's choice. */
    fun setCallMuted(muted: Boolean) {
        callMuted = muted
        applyMute()
    }

    private fun applyMute() {
        bridge?.setAudioMuted(_audioMuted.value || callMuted)
    }

    /** Poll playback stats for the UI while audio is playing. */
    fun audioPlaybackChanged(playing: Boolean) {
        audioPoll?.cancel()
        if (!playing) {
            _audioStatus.value = null
            return
        }
        audioPoll = scope.launch {
            while (true) {
                bridge?.audioStats()?.let { s ->
                    val total = s.bufferedMs + s.outputLatencyMs
                    _audioStatus.value = "Playing from ${s.fromName ?: "?"} · ~${total.toInt()} ms buffered " +
                        "(${s.bufferedMs.toInt()} net + ${s.outputLatencyMs.toInt()} out) · ${s.underruns} underruns"
                }
                kotlinx.coroutines.delay(1000)
            }
        }
    }

    fun setBluetoothStatus(status: String) {
        _btStatus.value = status
    }

    fun setBluetoothHost(host: BluetoothHost?) {
        bridge?.setBluetoothHost(host)
    }

    fun setBluetoothPsm(psm: Int?) {
        bridge?.setBluetoothPsm(psm?.toUShort())
    }

    fun bluetoothAdvertSeen(address: String, data: ByteArray, name: String?) {
        bridge?.bluetoothAdvertSeen(address, data, name)
    }

    fun bluetoothIncoming(fd: Int, address: String) {
        val b = bridge
        if (b == null) {
            // Nobody will own the fd; close it.
            runCatching { android.os.ParcelFileDescriptor.adoptFd(fd).close() }
            return
        }
        b.bluetoothIncoming(fd, address)
    }

    fun stop() {
        bluetooth?.shutdown()
        bluetooth = null
        synchronized(lock) {
            bridge?.let {
                it.setFileHost(null)
                it.stop()
                it.close()
            }
            bridge = null
        }
    }

    fun setLocalAddresses(addrs: List<NetAddr>) {
        bridge?.setLocalAddresses(addrs)
    }

    /** Redial now, e.g. after a permission that affects networking was granted. */
    fun networkChanged() {
        bridge?.networkChanged()
    }

    fun refresh() {
        val b = bridge ?: return
        val list = b.peers()
        _peers.value = list
        onConnectionsChanged?.invoke(list.count { it.connected })
    }

    private fun deviceName(): String =
        (android.provider.Settings.Global.getString(appContext.contentResolver, "device_name") ?: Build.MODEL)
            .take(64)

    private fun requireBridge(): Bridge = bridge ?: throw IllegalStateException("anybridge is not running")

    private fun describe(e: Throwable): String = when (e) {
        is BridgeException.Failed -> e.msg
        else -> e.message ?: e.toString()
    }

    suspend fun join(uri: String): Result<Peer> = withContext(Dispatchers.IO) {
        runCatching { requireBridge().joinPairing(uri) }.onFailure { Log.w(TAG, "pairing failed", it) }
            .recoverCatching { throw Exception(describe(it)) }
            .also { refresh() }
    }

    /** Queue a file; takes ownership of `fd` (closed here if the bridge isn't running). */
    fun sendFile(peerId: String, name: String, fd: Int): Result<ULong> {
        val b = bridge
        if (b == null) {
            runCatching { android.os.ParcelFileDescriptor.adoptFd(fd).close() }
            return Result.failure(Exception("anybridge is not running"))
        }
        return runCatching { b.sendFile(peerId, name, fd) }.recoverCatching { throw Exception(describe(it)) }
    }

    fun cancelTransfer(id: ULong) {
        bridge?.cancelTransfer(id)
    }

    fun clearFinishedTransfers() {
        val b = bridge ?: return
        b.clearFinishedTransfers()
        FileTransfers.reload(b.transfers())
    }

    /** Wait (briefly) for the service to bring the bridge up, e.g. when opened from a share. */
    suspend fun awaitStarted(timeoutMs: Long = 5000): Boolean {
        val deadline = System.currentTimeMillis() + timeoutMs
        while (bridge == null && System.currentTimeMillis() < deadline) kotlinx.coroutines.delay(100)
        return bridge != null
    }

    suspend fun pluginSettings(peerId: String): Result<List<PluginSetting>> = withContext(Dispatchers.IO) {
        runCatching { requireBridge().pluginSettings(peerId) }.recoverCatching { throw Exception(describe(it)) }
    }

    suspend fun setPluginEnabled(peerId: String, pluginId: String, enabled: Boolean): Result<Unit> = withContext(Dispatchers.IO) {
        runCatching { requireBridge().setPluginEnabled(peerId, pluginId, enabled) }
            .recoverCatching { throw Exception(describe(it)) }
            .also { refresh() }
    }

    fun startPairing(): Result<PairingOffer> =
        runCatching { requireBridge().startPairing() }.recoverCatching { throw Exception(describe(it)) }

    fun cancelPairing() {
        bridge?.cancelPairing()
    }

    fun startNearby(): Result<ULong> =
        runCatching { requireBridge().startNearby() }
            .recoverCatching { throw Exception(describe(it)) }
            .onSuccess {
                _nearby.value = emptyList()
                _nearbyActive.value = true
            }

    fun stopNearby() {
        bridge?.stopNearby()
        _nearbyActive.value = false
        _nearby.value = emptyList()
    }

    suspend fun pairNearby(id: String): Result<Peer> = withContext(Dispatchers.IO) {
        runCatching { requireBridge().pairNearby(id) }
            .recoverCatching { throw Exception(describe(it)) }
            .also { refresh() }
    }

    fun confirmSas(requestId: ULong, accept: Boolean) {
        _sas.value = null
        runCatching { bridge?.confirmSas(requestId, accept) }
            .onFailure { _messages.tryEmit(describe(it)) }
    }

    suspend fun ping(peerId: String, message: String?): Result<Unit> = withContext(Dispatchers.IO) {
        runCatching { requireBridge().sendPing(peerId, message?.takeIf { it.isNotBlank() }) }
            .recoverCatching { throw Exception(describe(it)) }
    }

    suspend fun unpair(peerId: String): Result<Unit> = withContext(Dispatchers.IO) {
        runCatching { requireBridge().unpair(peerId) }
            .recoverCatching { throw Exception(describe(it)) }
            .also { refresh() }
    }

    private object Listener : BridgeListener {
        override fun onEvent(event: BridgeEvent) {
            // Called on a Rust thread: keep it short and never throw back into Rust.
            try {
                handle(event)
            } catch (e: Exception) {
                Log.e(TAG, "event handler failed", e)
            }
        }

        private fun handle(event: BridgeEvent) {
            val ctx = appContext
            when (event) {
                is BridgeEvent.PingReceived ->
                    Notifications.show(ctx, Notifications.CHANNEL_PINGS, event.name, event.message ?: "Ping!")
                is BridgeEvent.PairingSucceeded -> {
                    Notifications.show(ctx, Notifications.CHANNEL_EVENTS, "Paired", "Paired with ${event.name}")
                    _paired.tryEmit(event.name)
                    _messages.tryEmit("Paired with ${event.name}")
                }
                is BridgeEvent.PairingFailed -> _messages.tryEmit("Pairing failed: ${event.reason}")
                is BridgeEvent.Unpaired -> if (event.byRemote) {
                    Notifications.show(ctx, Notifications.CHANNEL_EVENTS, "Unpaired", "${event.name} unpaired this device")
                }
                is BridgeEvent.PluginFaulted ->
                    _messages.tryEmit("Feature ${event.pluginId} disabled: ${event.reason}")
                is BridgeEvent.NearbyChanged -> _nearby.value = bridge?.nearbyDevices() ?: emptyList()
                is BridgeEvent.NearbyEnded -> {
                    _nearbyActive.value = false
                    _nearby.value = emptyList()
                }
                is BridgeEvent.SasConfirmRequest -> _sas.value = SasRequest(event.requestId, event.name, event.code)
                is BridgeEvent.SasDismissed -> if (_sas.value?.requestId == event.requestId) _sas.value = null
                is BridgeEvent.PeerConnected, is BridgeEvent.PeerDisconnected, is BridgeEvent.PeerUpdated,
                BridgeEvent.PairingExpired -> {}
            }
            scope.launch { refresh() }
        }
    }
}
