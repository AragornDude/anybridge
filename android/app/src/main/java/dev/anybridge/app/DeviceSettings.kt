package dev.anybridge.app

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import kotlinx.coroutines.launch
import uniffi.anybridge_ffi.PluginSetting
import java.text.DateFormat
import java.util.Date

private data class FeatureText(val title: String, val detail: (String) -> String)

/** Human-readable names for feature switches; unknown ids fall back to the raw id. */
private val FEATURES = mapOf(
    "core.audio" to FeatureText("Play audio from this device") { name ->
        "This phone appears as a speaker (\"anybridge: …\") on $name. It mixes with your other " +
            "apps' audio rather than pausing them. When off, the speaker disappears from $name."
    },
    "core.ping" to FeatureText("Pings") { name -> "Exchange pings with $name; incoming pings show as notifications." },
    "core.files" to FeatureText("File transfer") { name ->
        "Send files to $name and receive files from it. Received files are saved to your chosen folder (Downloads by default)."
    },
)

/** Full-screen settings for one paired device. Unpairing lives here to avoid accidental taps. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun DeviceSettingsScreen(peerId: String, onClose: () -> Unit, onUnpair: () -> Unit) {
    val scope = rememberCoroutineScope()
    val peers by BridgeRuntime.peers.collectAsStateWithLifecycle()
    val peer = peers.firstOrNull { it.peerId == peerId }
    var settings by remember { mutableStateOf<List<PluginSetting>>(emptyList()) }
    var error by remember { mutableStateOf<String?>(null) }

    LaunchedEffect(peerId) {
        BridgeRuntime.pluginSettings(peerId).onSuccess { settings = it }.onFailure { error = it.message }
    }
    // Opened from an existing device, so if it disappears it was unpaired (here or remotely).
    if (peer == null) {
        LaunchedEffect(Unit) { onClose() }
        return
    }

    Dialog(onDismissRequest = onClose, properties = DialogProperties(usePlatformDefaultWidth = false)) {
        Surface(Modifier.fillMaxSize()) {
            Scaffold(
                topBar = {
                    TopAppBar(
                        title = { Text(peer?.name ?: "Device") },
                        actions = { TextButton(onClick = onClose) { Text("Done") } },
                    )
                },
            ) { pad ->
                Column(
                    Modifier.padding(pad).padding(horizontal = 16.dp).verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    peer?.let { p ->
                        Text(
                            if (p.connected) "Connected via ${p.transport}" else "Offline",
                            style = MaterialTheme.typography.bodyMedium,
                        )
                    }
                    error?.let { Text(it, color = MaterialTheme.colorScheme.error) }

                    Text("Features", style = MaterialTheme.typography.titleMedium)
                    Card(Modifier.fillMaxWidth()) {
                        Column {
                            settings.forEachIndexed { i, s ->
                                if (i > 0) HorizontalDivider()
                                val text = FEATURES[s.id]
                                Row(Modifier.padding(16.dp), verticalAlignment = Alignment.CenterVertically) {
                                    Column(Modifier.weight(1f)) {
                                        Text(text?.title ?: s.id, style = MaterialTheme.typography.titleSmall)
                                        text?.let {
                                            Text(it.detail(peer?.name ?: "that device"), style = MaterialTheme.typography.bodySmall)
                                        }
                                    }
                                    Spacer(Modifier.width(12.dp))
                                    Switch(checked = s.enabled, onCheckedChange = { on ->
                                        scope.launch {
                                            BridgeRuntime.setPluginEnabled(peerId, s.id, on)
                                                .onSuccess { error = null }
                                                .onFailure { error = it.message }
                                            BridgeRuntime.pluginSettings(peerId).onSuccess { settings = it }
                                        }
                                    })
                                }
                            }
                        }
                    }

                    Text("Device", style = MaterialTheme.typography.titleMedium)
                    Card(Modifier.fillMaxWidth()) {
                        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            Text("Device ID", style = MaterialTheme.typography.labelMedium)
                            Text(peerId.chunked(4).take(8).joinToString(" "), fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
                            peer?.let {
                                Text(
                                    "Paired " + DateFormat.getDateInstance().format(Date(it.pairedAt.toLong() * 1000)),
                                    style = MaterialTheme.typography.bodySmall,
                                )
                            }
                        }
                    }

                    Spacer(Modifier.height(8.dp))
                    OutlinedButton(
                        onClick = onUnpair,
                        modifier = Modifier.fillMaxWidth(),
                        colors = ButtonDefaults.outlinedButtonColors(contentColor = MaterialTheme.colorScheme.error),
                    ) { Text("Unpair device") }
                    Spacer(Modifier.height(24.dp))
                }
            }
        }
    }
}
