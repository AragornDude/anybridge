package dev.anybridge.app

import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import kotlinx.coroutines.launch

/** "Share → anybridge": pick a device, queue the files, done. */
class ShareActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val uris = sharedUris(intent)
        if (uris.isEmpty()) {
            Toast.makeText(this, "Nothing to send", Toast.LENGTH_SHORT).show()
            finish()
            return
        }
        BridgeService.start(this)
        setContent { AppTheme { ShareDialog(uris, onDone = { finish() }) } }
    }

    @Suppress("DEPRECATION")
    private fun sharedUris(i: Intent): List<Uri> = when (i.action) {
        Intent.ACTION_SEND ->
            listOfNotNull(
                if (Build.VERSION.SDK_INT >= 33) i.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
                else i.getParcelableExtra(Intent.EXTRA_STREAM)
            )
        Intent.ACTION_SEND_MULTIPLE ->
            (if (Build.VERSION.SDK_INT >= 33) i.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java)
            else i.getParcelableArrayListExtra(Intent.EXTRA_STREAM)) ?: emptyList()
        else -> emptyList()
    }
}

@Composable
private fun ShareDialog(uris: List<Uri>, onDone: () -> Unit) {
    val ctx = androidx.compose.ui.platform.LocalContext.current
    val scope = rememberCoroutineScope()
    val peers by BridgeRuntime.peers.collectAsStateWithLifecycle()
    var ready by remember { mutableStateOf(false) }
    var sending by remember { mutableStateOf(false) }
    LaunchedEffect(Unit) {
        ready = BridgeRuntime.awaitStarted()
        BridgeRuntime.refresh()
    }
    val targets = peers.filter { "core.files" in it.features }
    val count = if (uris.size == 1) "1 file" else "${uris.size} files"
    AlertDialog(
        onDismissRequest = onDone,
        title = { Text("Send $count to…") },
        text = {
            Column {
                when {
                    !ready || sending -> CircularProgressIndicator()
                    targets.isEmpty() -> Text("No paired device can receive files. Pair a device in anybridge first.")
                    else -> targets.forEach { p ->
                        Column(
                            Modifier.fillMaxWidth().clickable(enabled = p.connected) {
                                sending = true
                                scope.launch {
                                    FileTransfers.send(p.peerId, uris)
                                        .onSuccess { Toast.makeText(ctx, "Sending $count to ${p.name}", Toast.LENGTH_SHORT).show() }
                                        .onFailure { Toast.makeText(ctx, "Could not send: ${it.message}", Toast.LENGTH_LONG).show() }
                                    onDone()
                                }
                            }.padding(vertical = 12.dp)
                        ) {
                            Text(p.name, style = MaterialTheme.typography.titleMedium)
                            Text(
                                if (p.connected) "Connected via ${p.transport}" else "Offline",
                                style = MaterialTheme.typography.bodySmall,
                            )
                        }
                    }
                }
            }
        },
        confirmButton = {},
        dismissButton = { TextButton(onClick = onDone) { Text("Cancel") } },
    )
}
