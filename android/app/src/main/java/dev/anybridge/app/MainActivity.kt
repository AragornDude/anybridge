package dev.anybridge.app

import android.Manifest
import android.annotation.SuppressLint
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.PowerManager
import android.provider.Settings
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.background
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.journeyapps.barcodescanner.ScanContract
import com.journeyapps.barcodescanner.ScanOptions
import kotlinx.coroutines.launch
import uniffi.anybridge_ffi.Peer

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        BridgeService.start(this)
        setContent { AppTheme { MainScreen() } }
    }

    override fun onResume() {
        super.onResume()
        BridgeRuntime.refresh()
    }
}

@Composable
fun AppTheme(content: @Composable () -> Unit) {
    val dark = isSystemInDarkTheme()
    val ctx = LocalContext.current
    val scheme = when {
        Build.VERSION.SDK_INT >= 31 -> if (dark) dynamicDarkColorScheme(ctx) else dynamicLightColorScheme(ctx)
        dark -> darkColorScheme()
        else -> lightColorScheme()
    }
    MaterialTheme(colorScheme = scheme) { Surface(Modifier.fillMaxSize()) { content() } }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun MainScreen() {
    val ctx = LocalContext.current
    val scope = rememberCoroutineScope()
    val snackbar = remember { SnackbarHostState() }
    val peers by BridgeRuntime.peers.collectAsStateWithLifecycle()
    val local by BridgeRuntime.local.collectAsStateWithLifecycle()
    val status by BridgeRuntime.status.collectAsStateWithLifecycle()
    var pairing by remember { mutableStateOf(false) }
    var showPaste by remember { mutableStateOf(false) }
    var showMenu by remember { mutableStateOf(false) }
    var showQr by remember { mutableStateOf(false) }
    var showNearby by remember { mutableStateOf(false) }
    val sas by BridgeRuntime.sas.collectAsStateWithLifecycle()
    val btStatus by BridgeRuntime.btStatus.collectAsStateWithLifecycle()
    val audioStatus by BridgeRuntime.audioStatus.collectAsStateWithLifecycle()
    val audioMuted by BridgeRuntime.audioMuted.collectAsStateWithLifecycle()
    var pingTarget by remember { mutableStateOf<Peer?>(null) }
    var unpairTarget by remember { mutableStateOf<Peer?>(null) }
    var settingsFor by remember { mutableStateOf<String?>(null) }
    var sendTo by remember { mutableStateOf<Peer?>(null) }
    val filePicker = rememberLauncherForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { uris ->
        val peer = sendTo ?: return@rememberLauncherForActivityResult
        sendTo = null
        if (uris.isEmpty()) return@rememberLauncherForActivityResult
        scope.launch {
            FileTransfers.send(peer.peerId, uris)
                .onSuccess { n -> snackbar.showSnackbar("Sending ${if (n == 1) "1 file" else "$n files"} to ${peer.name}") }
                .onFailure { snackbar.showSnackbar("Could not send: ${it.message}") }
        }
    }

    LaunchedEffect(Unit) { BridgeRuntime.messages.collect { snackbar.showSnackbar(it) } }

    var localNetGranted by remember { mutableStateOf(hasLocalNetwork(ctx)) }
    val permissions = rememberLauncherForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) {
        localNetGranted = hasLocalNetwork(ctx)
        // Sockets opened before the grant were blocked; retry everything now.
        if (localNetGranted) BridgeRuntime.networkChanged()
        BridgeRuntime.startBluetooth()
    }
    LaunchedEffect(Unit) {
        val wanted = buildList {
            if (Build.VERSION.SDK_INT >= 33) add(Manifest.permission.POST_NOTIFICATIONS)
            if (Build.VERSION.SDK_INT >= 37) add(PERMISSION_LOCAL_NETWORK)
            addAll(BluetoothLink.PERMISSIONS)
        }.filter { ContextCompat.checkSelfPermission(ctx, it) != PackageManager.PERMISSION_GRANTED }
        if (wanted.isNotEmpty()) permissions.launch(wanted.toTypedArray())
    }
    androidx.lifecycle.compose.LifecycleResumeEffect(Unit) {
        val now = hasLocalNetwork(ctx)
        if (now && !localNetGranted) BridgeRuntime.networkChanged()
        localNetGranted = now
        onPauseOrDispose {}
    }

    fun join(uri: String) {
        if (!uri.trim().startsWith("anybridge://pair?")) {
            scope.launch { snackbar.showSnackbar("That is not an anybridge pairing code") }
            return
        }
        pairing = true
        scope.launch {
            BridgeRuntime.join(uri.trim())
                .onSuccess { snackbar.showSnackbar("Paired with ${it.name}") }
                .onFailure { snackbar.showSnackbar("Pairing failed: ${it.message}") }
            pairing = false
        }
    }

    val scanner = rememberLauncherForActivityResult(ScanContract()) { result ->
        result.contents?.let { join(it) }
    }

    Scaffold(
        topBar = { TopAppBar(title = { Text("anybridge") }) },
        snackbarHost = { SnackbarHost(snackbar) },
    ) { pad ->
        LazyColumn(
            modifier = Modifier.padding(pad).fillMaxSize().padding(horizontal = 16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            item {
                Card(Modifier.fillMaxWidth()) {
                    Column(Modifier.padding(16.dp)) {
                        Text("This device", style = MaterialTheme.typography.labelMedium)
                        Text(local?.name ?: "Starting…", style = MaterialTheme.typography.titleLarge)
                        local?.let {
                            Text(
                                it.deviceId.chunked(4).take(4).joinToString(" "),
                                fontFamily = FontFamily.Monospace,
                                style = MaterialTheme.typography.bodySmall,
                            )
                        }
                        RadioIndicators()
                        status?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                        // Plain on/off is already shown by the indicators above.
                        if (btStatus != "Bluetooth is off" && btStatus != "Bluetooth on") {
                            Text(btStatus, style = MaterialTheme.typography.bodySmall)
                        }
                        audioStatus?.let { Text(it, style = MaterialTheme.typography.bodySmall) }
                        // Shown while playing, and whenever muted so it can always be undone.
                        if (audioStatus != null || audioMuted) {
                            Row(verticalAlignment = Alignment.CenterVertically) {
                                if (audioMuted) {
                                    Text(
                                        "Audio muted (still connected)",
                                        style = MaterialTheme.typography.bodySmall,
                                        color = MaterialTheme.colorScheme.error,
                                        modifier = Modifier.weight(1f),
                                    )
                                } else {
                                    Spacer(Modifier.weight(1f))
                                }
                                FilledTonalButton(onClick = { BridgeRuntime.toggleAudioMuted() }) {
                                    Text(if (audioMuted) "Unmute" else "Mute")
                                }
                            }
                        }
                        if (btStatus.contains("permission")) {
                            TextButton(onClick = { permissions.launch(BluetoothLink.PERMISSIONS.toTypedArray()) }) {
                                Text("Allow Nearby devices")
                            }
                        }
                    }
                }
            }
            if (!localNetGranted) {
                item {
                    LocalNetworkCard(onRequest = { permissions.launch(arrayOf(PERMISSION_LOCAL_NETWORK)) })
                }
            }
            item { BatteryCard() }
            item {
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
                    Button(enabled = !pairing && local != null, onClick = { showMenu = true }) { Text("Pair new device") }
                    if (pairing) CircularProgressIndicator(Modifier.size(24.dp))
                }
            }
            item { Text("Paired devices", style = MaterialTheme.typography.titleMedium) }
            if (peers.isEmpty()) {
                item {
                    Text(
                        "No devices yet. Tap \"Pair new device\".",
                        style = MaterialTheme.typography.bodyMedium,
                    )
                }
            }
            items(peers, key = { it.peerId }) { peer ->
                PeerRow(
                    peer,
                    onPing = { pingTarget = peer },
                    onSend = {
                        sendTo = peer
                        filePicker.launch(arrayOf("*/*"))
                    },
                    onSettings = { settingsFor = peer.peerId },
                )
            }
            item { TransfersCard() }
            item { ReceivedFilesCard() }
        }
    }

    settingsFor?.let { id ->
        DeviceSettingsScreen(
            peerId = id,
            onClose = { settingsFor = null },
            onUnpair = { unpairTarget = peers.firstOrNull { it.peerId == id } },
        )
    }

    if (showMenu) {
        PairingMenu(
            onPick = { m ->
                showMenu = false
                when (m) {
                    PairingMethod.ScanQr -> scanner.launch(
                        ScanOptions()
                            .setDesiredBarcodeFormats(ScanOptions.QR_CODE)
                            .setPrompt("Scan the anybridge pairing QR code")
                            .setBeepEnabled(false)
                            .setOrientationLocked(false)
                    )
                    PairingMethod.ShowQr -> showQr = true
                    PairingMethod.Nearby -> showNearby = true
                    PairingMethod.PasteLink -> showPaste = true
                }
            },
            onDismiss = { showMenu = false },
        )
    }
    if (showQr) ShowQrDialog(onDone = { showQr = false })
    if (showNearby) NearbyDialog(onDone = { showNearby = false })
    // Shown on top of everything, whichever side started the nearby pairing.
    sas?.let { SasDialog(it) }

    if (showPaste) {
        var text by remember { mutableStateOf("") }
        AlertDialog(
            onDismissRequest = { showPaste = false },
            title = { Text("Paste pairing link") },
            text = { OutlinedTextField(text, { text = it }, placeholder = { Text("anybridge://pair?…") }) },
            confirmButton = { TextButton(onClick = { showPaste = false; join(text) }) { Text("Pair") } },
            dismissButton = { TextButton(onClick = { showPaste = false }) { Text("Cancel") } },
        )
    }

    pingTarget?.let { peer ->
        var text by remember { mutableStateOf("") }
        AlertDialog(
            onDismissRequest = { pingTarget = null },
            title = { Text("Ping ${peer.name}") },
            text = { OutlinedTextField(text, { text = it.take(200) }, placeholder = { Text("Message (optional)") }, singleLine = true) },
            confirmButton = {
                TextButton(onClick = {
                    pingTarget = null
                    scope.launch {
                        BridgeRuntime.ping(peer.peerId, text)
                            .onSuccess { snackbar.showSnackbar("Ping sent") }
                            .onFailure { snackbar.showSnackbar("Ping failed: ${it.message}") }
                    }
                }) { Text("Send") }
            },
            dismissButton = { TextButton(onClick = { pingTarget = null }) { Text("Cancel") } },
        )
    }

    unpairTarget?.let { peer ->
        AlertDialog(
            onDismissRequest = { unpairTarget = null },
            title = { Text("Unpair ${peer.name}?") },
            text = { Text("Both devices will forget each other. You will need to pair again.") },
            confirmButton = {
                TextButton(onClick = {
                    unpairTarget = null
                    scope.launch {
                        BridgeRuntime.unpair(peer.peerId).onFailure { snackbar.showSnackbar("Unpair failed: ${it.message}") }
                    }
                }) { Text("Unpair", color = MaterialTheme.colorScheme.error) }
            },
            dismissButton = { TextButton(onClick = { unpairTarget = null }) { Text("Cancel") } },
        )
    }
}

/** Android 17 runtime permission gating all LAN traffic for apps targeting SDK 37. */
const val PERMISSION_LOCAL_NETWORK = "android.permission.ACCESS_LOCAL_NETWORK"

fun hasLocalNetwork(ctx: android.content.Context): Boolean =
    Build.VERSION.SDK_INT < 37 ||
        ContextCompat.checkSelfPermission(ctx, PERMISSION_LOCAL_NETWORK) == PackageManager.PERMISSION_GRANTED

@Composable
fun LocalNetworkCard(onRequest: () -> Unit) {
    val ctx = LocalContext.current
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp)) {
            Text("Local network access needed", style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.error)
            Text(
                "Android blocks connections to devices on your Wi-Fi until you allow this. " +
                    "Tailscale connections may still work without it.",
                style = MaterialTheme.typography.bodySmall,
            )
            Row {
                TextButton(onClick = onRequest) { Text("Allow") }
                TextButton(onClick = {
                    // If the user denied twice, the dialog no longer appears; send them to settings.
                    ctx.startActivity(
                        Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.parse("package:${ctx.packageName}"))
                    )
                }) { Text("App settings") }
            }
        }
    }
}

@Composable
fun PeerRow(peer: Peer, onPing: () -> Unit, onSend: () -> Unit, onSettings: () -> Unit) {
    Card(Modifier.fillMaxWidth()) {
        Row(Modifier.padding(16.dp), verticalAlignment = Alignment.CenterVertically) {
            Spacer(
                Modifier.size(10.dp).background(
                    if (peer.connected) Color(0xFF2E7D32) else Color(0xFF9E9E9E),
                    CircleShape,
                )
            )
            Spacer(Modifier.width(12.dp))
            Column(Modifier.weight(1f)) {
                Text(peer.name, style = MaterialTheme.typography.titleMedium)
                Text(
                    if (peer.connected) "Connected via ${peer.transport}" else "Offline",
                    style = MaterialTheme.typography.bodySmall,
                )
            }
            TextButton(enabled = peer.connected, onClick = onPing) { Text("Ping") }
            if ("core.files" in peer.features) {
                TextButton(enabled = peer.connected, onClick = onSend) { Text("Send") }
            }
            TextButton(onClick = onSettings) { Text("Settings") }
        }
    }
}

/** Offer the battery-optimization exemption; a foreground service is usually enough. */
@SuppressLint("BatteryLife")
@Composable
fun BatteryCard() {
    val ctx = LocalContext.current
    val pm = ctx.getSystemService(PowerManager::class.java)
    var exempt by remember { mutableStateOf(pm.isIgnoringBatteryOptimizations(ctx.packageName)) }
    val launcher = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) {
        exempt = pm.isIgnoringBatteryOptimizations(ctx.packageName)
    }
    if (exempt) return
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp)) {
            Text("Stay connected in the background", style = MaterialTheme.typography.titleSmall)
            Text(
                "Allow anybridge to ignore battery optimization so Android doesn't cut the connection.",
                style = MaterialTheme.typography.bodySmall,
            )
            TextButton(onClick = {
                launcher.launch(
                    Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:${ctx.packageName}"))
                )
            }) { Text("Allow") }
        }
    }
}
