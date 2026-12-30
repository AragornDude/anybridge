package dev.anybridge.app

import android.app.DownloadManager
import android.content.ActivityNotFoundException
import android.content.Intent
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.Card
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import uniffi.anybridge_ffi.Transfer

/** Where received files go, with a folder picker. */
@Composable
fun ReceivedFilesCard() {
    val ctx = LocalContext.current
    val target by FileTransfers.target.collectAsStateWithLifecycle()
    val picker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        if (uri != null) runCatching { FileTransfers.setTarget(uri) }
    }
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp)) {
            Text("Received files", style = MaterialTheme.typography.titleSmall)
            Text("Saved to: $target", style = MaterialTheme.typography.bodySmall)
            Row {
                TextButton(onClick = { picker.launch(null) }) { Text("Change folder") }
                if (target != "Downloads") {
                    TextButton(onClick = { FileTransfers.setTarget(null) }) { Text("Use Downloads") }
                } else {
                    TextButton(onClick = {
                        try {
                            ctx.startActivity(Intent(DownloadManager.ACTION_VIEW_DOWNLOADS).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                        } catch (_: ActivityNotFoundException) {}
                    }) { Text("Open") }
                }
            }
        }
    }
}

/** Active and recent transfers. Hidden when there are none. */
@Composable
fun TransfersCard() {
    val list by FileTransfers.transfers.collectAsStateWithLifecycle()
    if (list.isEmpty()) return
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(vertical = 8.dp)) {
            Row(Modifier.padding(horizontal = 16.dp), verticalAlignment = Alignment.CenterVertically) {
                Text("Transfers", style = MaterialTheme.typography.titleSmall, modifier = Modifier.weight(1f))
                if (list.any { it.state !in FileTransfers.RUNNING }) {
                    TextButton(onClick = { BridgeRuntime.clearFinishedTransfers() }) { Text("Clear finished") }
                }
            }
            list.take(20).forEachIndexed { i, t ->
                if (i > 0) HorizontalDivider()
                TransferRow(t)
            }
        }
    }
}

@Composable
private fun TransferRow(t: Transfer) {
    val ctx = LocalContext.current
    val running = t.state in FileTransfers.RUNNING
    val who = if (t.incoming) "from ${t.peerName}" else "to ${t.peerName}"
    val status = when (t.state) {
        "queued" -> "$who · queued"
        "waiting" -> "$who · waiting for the device"
        "active" -> "$who · ${human(t.transferred)} of ${human(t.size)} · ${human(t.bytesPerSec)}/s"
        "done" -> "$who · ${human(t.size)}" + if (t.incoming) "" else " · sent"
        "failed" -> "$who · failed: ${t.error ?: "unknown error"}"
        "cancelled" -> "$who · cancelled" + (t.error?.let { " ($it)" } ?: "")
        else -> "$who · ${t.state}"
    }
    Column(Modifier.padding(horizontal = 16.dp, vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Column(Modifier.weight(1f)) {
                Text(
                    (if (t.incoming) "↓ " else "↑ ") + t.fileName,
                    style = MaterialTheme.typography.bodyMedium,
                    maxLines = 1,
                    overflow = TextOverflow.MiddleEllipsis,
                )
                Text(
                    status,
                    style = MaterialTheme.typography.bodySmall,
                    color = if (t.state == "failed") MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 2,
                )
            }
            if (running) {
                TextButton(onClick = { BridgeRuntime.cancelTransfer(t.id) }) { Text("Cancel") }
            } else if (t.incoming && t.state == "done" && t.location != null) {
                TextButton(onClick = {
                    try {
                        ctx.startActivity(FileTransfers.openIntent(t.location!!))
                    } catch (_: ActivityNotFoundException) {}
                }) { Text("Open") }
            }
        }
        if (running) {
            val p = if (t.size == 0uL) 1f else (t.transferred.toDouble() / t.size.toDouble()).toFloat()
            LinearProgressIndicator(progress = { p }, modifier = Modifier.fillMaxWidth())
        }
    }
}
