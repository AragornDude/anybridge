package dev.anybridge.app

import android.content.ClipData
import android.content.ClipboardManager
import android.graphics.Bitmap
import androidx.compose.foundation.Image
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.google.zxing.BarcodeFormat
import com.journeyapps.barcodescanner.BarcodeEncoder
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

enum class PairingMethod { ScanQr, ShowQr, Nearby, PasteLink }

/** The "Pair new device" menu. QR scanning is listed first and marked as recommended. */
@Composable
fun PairingMenu(onPick: (PairingMethod) -> Unit, onDismiss: () -> Unit) {
    @Composable
    fun Option(title: String, detail: String, method: PairingMethod) {
        Column(
            Modifier.fillMaxWidth().clickable { onPick(method) }.padding(vertical = 12.dp)
        ) {
            Text(title, style = MaterialTheme.typography.titleMedium)
            Text(detail, style = MaterialTheme.typography.bodySmall)
        }
    }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Pair a new device") },
        text = {
            Column {
                Option(
                    "Scan QR code (recommended)",
                    "Most secure: the other device's identity is verified automatically. " +
                        "On a computer, run `anybridge pair`.",
                    PairingMethod.ScanQr,
                )
                HorizontalDivider()
                Option("Show QR code", "Let another phone scan this one, or copy the link.", PairingMethod.ShowQr)
                HorizontalDivider()
                Option(
                    "Nearby device",
                    "Find devices on this Wi-Fi and compare a 6-digit code. " +
                        "On a computer, run `anybridge pair --nearby`.",
                    PairingMethod.Nearby,
                )
                HorizontalDivider()
                Option("Paste link", "Paste an anybridge://pair link.", PairingMethod.PasteLink)
            }
        },
        confirmButton = {},
        dismissButton = { TextButton(onClick = onDismiss) { Text("Cancel") } },
    )
}

/** Shows this device's pairing QR code until it is used or expires. */
@Composable
fun ShowQrDialog(onDone: () -> Unit) {
    val ctx = LocalContext.current
    var generation by remember { mutableIntStateOf(0) }
    var uri by remember { mutableStateOf<String?>(null) }
    var bitmap by remember { mutableStateOf<Bitmap?>(null) }
    var error by remember { mutableStateOf<String?>(null) }
    var remaining by remember { mutableIntStateOf(0) }

    LaunchedEffect(generation) {
        error = null
        BridgeRuntime.startPairing()
            .onSuccess { offer ->
                uri = offer.uri
                bitmap = BarcodeEncoder().encodeBitmap(offer.uri, BarcodeFormat.QR_CODE, 768, 768)
                remaining = offer.expiresInSecs.toInt()
                while (remaining > 0) {
                    delay(1000)
                    remaining--
                }
            }
            .onFailure { error = it.message }
    }
    LaunchedEffect(Unit) { BridgeRuntime.paired.collect { onDone() } }
    DisposableEffect(Unit) { onDispose { BridgeRuntime.cancelPairing() } }

    AlertDialog(
        onDismissRequest = onDone,
        title = { Text("Scan to pair") },
        text = {
            Column(horizontalAlignment = Alignment.CenterHorizontally, modifier = Modifier.fillMaxWidth()) {
                when {
                    error != null -> Text(error!!, color = MaterialTheme.colorScheme.error)
                    remaining <= 0 && uri != null -> {
                        Text("This code expired.")
                        TextButton(onClick = { generation++ }) { Text("New code") }
                    }
                    bitmap != null -> {
                        Image(bitmap!!.asImageBitmap(), contentDescription = "Pairing QR code", modifier = Modifier.size(260.dp))
                        Text("Expires in ${remaining}s", style = MaterialTheme.typography.bodySmall)
                        TextButton(onClick = {
                            val cm = ctx.getSystemService(ClipboardManager::class.java)
                            cm.setPrimaryClip(ClipData.newPlainText("anybridge pairing link", uri))
                        }) { Text("Copy link") }
                        Text(
                            "On a computer without a camera: anybridge join '<link>'",
                            style = MaterialTheme.typography.bodySmall,
                            textAlign = TextAlign.Center,
                        )
                    }
                    else -> CircularProgressIndicator()
                }
            }
        },
        confirmButton = {},
        dismissButton = { TextButton(onClick = onDone) { Text("Close") } },
    )
}

/** Advertises this device and lists others in pairing mode on the same network. */
@Composable
fun NearbyDialog(onDone: () -> Unit) {
    val scope = rememberCoroutineScope()
    val devices by BridgeRuntime.nearby.collectAsStateWithLifecycle()
    val active by BridgeRuntime.nearbyActive.collectAsStateWithLifecycle()
    val local by BridgeRuntime.local.collectAsStateWithLifecycle()
    var generation by remember { mutableIntStateOf(0) }
    var connecting by remember { mutableStateOf<String?>(null) }
    var error by remember { mutableStateOf<String?>(null) }

    LaunchedEffect(generation) {
        BridgeRuntime.startNearby().onFailure { error = it.message }
    }
    LaunchedEffect(Unit) { BridgeRuntime.paired.collect { onDone() } }
    DisposableEffect(Unit) { onDispose { BridgeRuntime.stopNearby() } }

    AlertDialog(
        onDismissRequest = onDone,
        title = { Text("Nearby devices") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(
                    "Visible as \"${local?.name ?: "this phone"}\". Open the pairing menu on the other device too.",
                    style = MaterialTheme.typography.bodySmall,
                )
                error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                when {
                    !active && connecting == null -> {
                        Text("Pairing mode ended.")
                        TextButton(onClick = { error = null; generation++ }) { Text("Search again") }
                    }
                    devices.isEmpty() -> Row(verticalAlignment = Alignment.CenterVertically) {
                        CircularProgressIndicator(Modifier.size(20.dp))
                        Text("  Looking for devices…")
                    }
                    else -> devices.forEach { d ->
                        Row(
                            Modifier.fillMaxWidth()
                                .clickable(enabled = connecting == null) {
                                    connecting = d.name
                                    error = null
                                    scope.launch {
                                        BridgeRuntime.pairNearby(d.id).onFailure { error = it.message }
                                        connecting = null
                                    }
                                }
                                .padding(vertical = 10.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Column(Modifier.weight(1f)) {
                                Text(d.name, style = MaterialTheme.typography.titleMedium)
                                Text(d.address, style = MaterialTheme.typography.bodySmall)
                            }
                            if (connecting == d.name) CircularProgressIndicator(Modifier.size(20.dp))
                        }
                    }
                }
            }
        },
        confirmButton = {},
        dismissButton = { TextButton(onClick = onDone) { Text("Close") } },
    )
}

/** Code comparison prompt. Accepting a code that does not match could pair an attacker. */
@Composable
fun SasDialog(req: SasRequest) {
    AlertDialog(
        onDismissRequest = {}, // must answer explicitly
        title = { Text("Pair with ${req.name}?") },
        text = {
            Column(horizontalAlignment = Alignment.CenterHorizontally, modifier = Modifier.fillMaxWidth()) {
                Text(
                    req.code,
                    fontFamily = FontFamily.Monospace,
                    fontWeight = FontWeight.Bold,
                    fontSize = 40.sp,
                    modifier = Modifier.padding(vertical = 16.dp),
                )
                Text(
                    "Only continue if the other device shows exactly this code. " +
                        "If it differs, someone may be intercepting the connection.",
                    style = MaterialTheme.typography.bodyMedium,
                    textAlign = TextAlign.Center,
                )
            }
        },
        confirmButton = {
            TextButton(onClick = { BridgeRuntime.confirmSas(req.requestId, true) }) { Text("Codes match") }
        },
        dismissButton = {
            TextButton(onClick = { BridgeRuntime.confirmSas(req.requestId, false) }) {
                Text("Don't match", color = MaterialTheme.colorScheme.error)
            }
        },
    )
}
