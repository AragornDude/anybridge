package dev.anybridge.app

import android.Manifest
import android.annotation.SuppressLint
import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothManager
import android.bluetooth.BluetoothServerSocket
import android.bluetooth.BluetoothSocket
import android.bluetooth.le.AdvertiseData
import android.bluetooth.le.AdvertisingSet
import android.bluetooth.le.AdvertisingSetCallback
import android.bluetooth.le.AdvertisingSetParameters
import android.bluetooth.le.ScanCallback
import android.bluetooth.le.ScanFilter
import android.bluetooth.le.ScanResult
import android.bluetooth.le.ScanSettings
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.os.ParcelUuid
import android.os.SystemClock
import android.system.Os
import android.system.OsConstants
import android.util.Log
import androidx.core.content.ContextCompat
import uniffi.anybridge_ffi.BluetoothHost
import uniffi.anybridge_ffi.BtException
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.InputStream
import java.io.OutputStream
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap
import kotlin.concurrent.thread

/**
 * Android side of anybridge's Bluetooth transport:
 *  - BLE advertising of whatever the Rust core asks for (rotating presence hint, or a pairing
 *    offer + device name while the pairing menu is open);
 *  - filtered BLE scanning, forwarding our service data to the core;
 *  - an insecure L2CAP CoC server and client. "Insecure" means no Bluetooth-level pairing:
 *    the Noise session on top authenticates and encrypts everything.
 *
 * Each L2CAP socket is bridged to a Unix socket pair; the Rust core owns the other end, so it
 * sees an ordinary byte stream and runs exactly the same protocol code as over TCP.
 */
@SuppressLint("MissingPermission") // every entry point checks hasPermissions() first
class BluetoothLink(private val ctx: Context) : BluetoothHost {
    private val main = Handler(Looper.getMainLooper())
    private val manager = ctx.getSystemService(BluetoothManager::class.java)
    private val adapter: BluetoothAdapter? get() = manager?.adapter
    private val devices = ConcurrentHashMap<String, BluetoothDevice>()

    @Volatile private var running = false
    private var server: BluetoothServerSocket? = null
    private var advertisingSet: AdvertisingSet? = null
    private var advertCallback: AdvertisingSetCallback? = null
    private var lastAdvert: Pair<ByteArray?, Boolean>? = null
    private var scanning = false
    private var scanStartedAt = 0L
    private var fastScan = false

    /**
     * Android silently downgrades scans running longer than 30 minutes to "opportunistic"
     * (results only arrive when some other app scans), after which we'd stop noticing paired
     * devices in range. Restart well before that. Checked on every advert rotation (every 5
     * minutes, driven by the core) and by a timer as a fallback.
     */
    private val rescan = Runnable { restartScanIfOld(force = true) }

    private fun restartScanIfOld(force: Boolean = false) {
        if (!running || !scanning) return
        if (force || SystemClock.elapsedRealtime() - scanStartedAt > SCAN_REFRESH_MS) {
            stopScan()
            startScan()
        }
    }

    private val stateReceiver = object : BroadcastReceiver() {
        override fun onReceive(c: Context, i: Intent) {
            when (i.getIntExtra(BluetoothAdapter.EXTRA_STATE, -1)) {
                BluetoothAdapter.STATE_ON -> main.post { start() }
                BluetoothAdapter.STATE_TURNING_OFF, BluetoothAdapter.STATE_OFF -> main.post { stop() }
            }
        }
    }
    private var receiverRegistered = false

    fun hasPermissions(): Boolean =
        Build.VERSION.SDK_INT >= 31 && PERMISSIONS.all {
            ContextCompat.checkSelfPermission(ctx, it) == PackageManager.PERMISSION_GRANTED
        }

    /** Idempotent. Returns (and publishes) a human-readable status for the UI. */
    fun start(): String = doStart().also { BridgeRuntime.setBluetoothStatus(it) }

    private fun doStart(): String {
        if (!receiverRegistered) {
            ContextCompat.registerReceiver(
                ctx, stateReceiver, IntentFilter(BluetoothAdapter.ACTION_STATE_CHANGED),
                ContextCompat.RECEIVER_NOT_EXPORTED,
            )
            receiverRegistered = true
        }
        if (Build.VERSION.SDK_INT < 31) return "Bluetooth needs Android 12+"
        if (!hasPermissions()) return "Bluetooth: permission needed"
        val a = adapter ?: return "Bluetooth unavailable"
        if (!a.isEnabled) return "Bluetooth is off"
        if (running) return "Bluetooth on"
        running = true
        try {
            val s = a.listenUsingInsecureL2capChannel()
            server = s
            BridgeRuntime.setBluetoothPsm(s.psm)
            thread(name = "anybridge-l2cap-accept", isDaemon = true) { acceptLoop(s) }
        } catch (e: Exception) {
            Log.w(TAG, "cannot open L2CAP server; Bluetooth discovery only", e)
            BridgeRuntime.setBluetoothPsm(null)
        }
        BridgeRuntime.setBluetoothHost(this)
        startScan()
        Log.i(TAG, "Bluetooth started (psm=${server?.psm})")
        return "Bluetooth on"
    }

    fun stop() {
        if (!running) return
        running = false
        BridgeRuntime.setBluetoothHost(null)
        runCatching { server?.close() }
        server = null
        stopAdvertising()
        stopScan()
        lastAdvert = null
        BridgeRuntime.setBluetoothStatus(if (adapter?.isEnabled == true) "Bluetooth stopped" else "Bluetooth is off")
        Log.i(TAG, "Bluetooth stopped")
    }

    fun shutdown() {
        stop()
        if (receiverRegistered) {
            runCatching { ctx.unregisterReceiver(stateReceiver) }
            receiverRegistered = false
        }
    }

    // ------------------------------------------------------------------ L2CAP

    private fun acceptLoop(s: BluetoothServerSocket) {
        while (running) {
            val sock = try {
                s.accept()
            } catch (e: Exception) {
                if (running) Log.w(TAG, "L2CAP accept failed", e)
                return
            }
            val address = sock.remoteDevice.address
            try {
                BridgeRuntime.bluetoothIncoming(bridgeSocket(sock), address)
            } catch (e: Exception) {
                Log.w(TAG, "could not hand L2CAP connection to core", e)
                runCatching { sock.close() }
            }
        }
    }

    /** Called by Rust on a blocking-pool thread. */
    override fun connect(address: String, psm: UShort): Int {
        if (!running || !hasPermissions()) throw BtException.Failed("Bluetooth is not available")
        val a = adapter ?: throw BtException.Failed("no Bluetooth adapter")
        val device = devices[address] ?: a.getRemoteDevice(address)
        val sock = try {
            device.createInsecureL2capChannel(psm.toInt()).also { it.connect() }
        } catch (e: Exception) {
            throw BtException.Failed("L2CAP connect to $address failed: ${e.message}")
        }
        return bridgeSocket(sock)
    }

    /**
     * Pump bytes between [sock] and one end of a Unix socket pair; return the other end's fd
     * (ownership passes to the caller). Either side closing tears down both.
     */
    private fun bridgeSocket(sock: BluetoothSocket): Int {
        val pair = ParcelFileDescriptor.createSocketPair()
        val local = pair[0]
        val remote = pair[1]
        val done = java.util.concurrent.atomic.AtomicBoolean(false)
        fun teardown() {
            if (!done.compareAndSet(false, true)) return
            runCatching { sock.close() }
            // shutdown() wakes a thread blocked in read(); close() alone may not.
            runCatching { Os.shutdown(local.fileDescriptor, OsConstants.SHUT_RDWR) }
            runCatching { local.close() }
        }
        thread(name = "anybridge-bt-rx", isDaemon = true) {
            try {
                pump(sock.inputStream, FileOutputStream(local.fileDescriptor))
            } catch (_: Exception) {
            } finally {
                teardown()
            }
        }
        thread(name = "anybridge-bt-tx", isDaemon = true) {
            try {
                pump(FileInputStream(local.fileDescriptor), sock.outputStream)
            } catch (_: Exception) {
            } finally {
                teardown()
            }
        }
        return remote.detachFd()
    }

    private fun pump(input: InputStream, output: OutputStream) {
        val buf = ByteArray(16 * 1024)
        while (true) {
            val n = input.read(buf)
            if (n < 0) return
            output.write(buf, 0, n)
            output.flush()
        }
    }

    // ------------------------------------------------------------------ advertising

    override fun setAdvertisement(serviceData: ByteArray?, includeName: Boolean) {
        main.post { applyAdvertisement(serviceData, includeName) }
    }

    private fun applyAdvertisement(data: ByteArray?, includeName: Boolean) {
        if (!running) return
        val prev = lastAdvert
        if (prev != null && prev.second == includeName && prev.first.contentEqualsNullable(data)) return
        lastAdvert = data to includeName
        restartScanIfOld()
        // Restart (rather than update) so Android gives the new advert a fresh random address:
        // rotating the hint while keeping the old address would let an observer link them.
        stopAdvertising()
        if (data == null) return
        val advertiser = adapter?.bluetoothLeAdvertiser ?: return
        val params = AdvertisingSetParameters.Builder()
            .setLegacyMode(true)
            .setConnectable(true)
            .setScannable(true)
            .setInterval(if (includeName) AdvertisingSetParameters.INTERVAL_LOW else AdvertisingSetParameters.INTERVAL_MEDIUM)
            .setTxPowerLevel(AdvertisingSetParameters.TX_POWER_MEDIUM)
            .build()
        val adv = AdvertiseData.Builder()
            .addServiceData(SERVICE_UUID, data)
            .setIncludeDeviceName(false)
            .setIncludeTxPowerLevel(false)
            .build()
        // The name is only ever included while the pairing menu is open.
        val scanResponse = if (includeName) AdvertiseData.Builder().setIncludeDeviceName(true).build() else null
        val cb = object : AdvertisingSetCallback() {
            override fun onAdvertisingSetStarted(set: AdvertisingSet?, txPower: Int, status: Int) {
                if (status == ADVERTISE_SUCCESS) advertisingSet = set
                else Log.w(TAG, "BLE advertising failed to start: status $status")
            }
        }
        advertCallback = cb
        try {
            advertiser.startAdvertisingSet(params, adv, scanResponse, null, null, cb)
        } catch (e: Exception) {
            Log.w(TAG, "BLE advertising failed", e)
        }
    }

    private fun stopAdvertising() {
        val cb = advertCallback ?: return
        runCatching { adapter?.bluetoothLeAdvertiser?.stopAdvertisingSet(cb) }
        advertCallback = null
        advertisingSet = null
    }

    // ------------------------------------------------------------------ scanning

    override fun setFastScan(fast: Boolean) {
        main.post {
            if (fast == fastScan) return@post
            fastScan = fast
            if (running) {
                stopScan()
                startScan()
            }
        }
    }

    private val scanCallback = object : ScanCallback() {
        override fun onScanResult(callbackType: Int, result: ScanResult) = handle(result)
        override fun onBatchScanResults(results: MutableList<ScanResult>) = results.forEach(::handle)
        override fun onScanFailed(errorCode: Int) {
            Log.w(TAG, "BLE scan failed: $errorCode")
            scanning = false
        }

        private fun handle(r: ScanResult) {
            val data = r.scanRecord?.getServiceData(SERVICE_UUID) ?: return
            val address = r.device.address
            devices[address] = r.device
            try {
                BridgeRuntime.bluetoothAdvertSeen(address, data, r.scanRecord?.deviceName)
            } catch (e: Exception) {
                Log.w(TAG, "advert handling failed", e)
            }
        }
    }

    private fun startScan() {
        if (scanning || !running) return
        val scanner = adapter?.bluetoothLeScanner ?: return
        // A filter is required for results to keep arriving while the screen is off.
        val filter = ScanFilter.Builder().setServiceData(SERVICE_UUID, ByteArray(0), ByteArray(0)).build()
        val settings = ScanSettings.Builder()
            .setScanMode(if (fastScan) ScanSettings.SCAN_MODE_LOW_LATENCY else ScanSettings.SCAN_MODE_LOW_POWER)
            .setCallbackType(ScanSettings.CALLBACK_TYPE_ALL_MATCHES)
            .build()
        try {
            scanner.startScan(listOf(filter), settings, scanCallback)
            scanning = true
            scanStartedAt = SystemClock.elapsedRealtime()
            main.removeCallbacks(rescan)
            main.postDelayed(rescan, SCAN_REFRESH_MS)
        } catch (e: Exception) {
            Log.w(TAG, "cannot start BLE scan", e)
        }
    }

    private fun stopScan() {
        main.removeCallbacks(rescan)
        if (!scanning) return
        runCatching { adapter?.bluetoothLeScanner?.stopScan(scanCallback) }
        scanning = false
    }

    companion object {
        private const val TAG = "anybridge"
        private const val SCAN_REFRESH_MS = 20L * 60 * 1000
        /** Must match anybridge_core::ble::SERVICE_UUID. */
        val SERVICE_UUID: ParcelUuid = ParcelUuid(UUID.fromString("56f5c3e1-1e91-4ad7-aa2e-b5091626a598"))
        val PERMISSIONS = if (Build.VERSION.SDK_INT >= 31) listOf(
            Manifest.permission.BLUETOOTH_SCAN,
            Manifest.permission.BLUETOOTH_ADVERTISE,
            Manifest.permission.BLUETOOTH_CONNECT,
        ) else emptyList()
    }
}

private fun ByteArray?.contentEqualsNullable(other: ByteArray?): Boolean =
    if (this == null || other == null) this === other else this.contentEquals(other)
