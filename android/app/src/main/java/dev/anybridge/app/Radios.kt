package dev.anybridge.app

import android.Manifest
import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothManager
import android.content.ActivityNotFoundException
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.net.wifi.WifiManager
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.LifecycleResumeEffect

/** null = this phone has no such radio. */
private data class RadioState(val wifi: Boolean?, val bluetooth: Boolean?, val btTurningOn: Boolean)

private fun readRadios(ctx: Context): RadioState {
    val pm = ctx.packageManager
    val wifi = if (pm.hasSystemFeature(PackageManager.FEATURE_WIFI)) {
        ctx.getSystemService(WifiManager::class.java)?.isWifiEnabled
    } else null
    val adapter = ctx.getSystemService(BluetoothManager::class.java)?.adapter
    // getState()/isEnabled need no runtime permission.
    val btState = adapter?.state
    return RadioState(
        wifi = wifi,
        bluetooth = adapter?.let { btState == BluetoothAdapter.STATE_ON },
        btTurningOn = btState == BluetoothAdapter.STATE_TURNING_ON,
    )
}

/**
 * Wi-Fi and Bluetooth indicators. When a radio is off its indicator becomes a "Turn on"
 * button; there is deliberately no way to switch a radio off from the app.
 */
@Composable
fun RadioIndicators() {
    val ctx = LocalContext.current
    var state by remember { mutableStateOf(readRadios(ctx)) }

    DisposableEffect(Unit) {
        val receiver = object : BroadcastReceiver() {
            override fun onReceive(c: Context, i: Intent) {
                state = readRadios(c)
            }
        }
        val filter = IntentFilter().apply {
            addAction(WifiManager.WIFI_STATE_CHANGED_ACTION)
            addAction(BluetoothAdapter.ACTION_STATE_CHANGED)
        }
        ContextCompat.registerReceiver(ctx, receiver, filter, ContextCompat.RECEIVER_NOT_EXPORTED)
        onDispose { ctx.unregisterReceiver(receiver) }
    }
    LifecycleResumeEffect(Unit) {
        state = readRadios(ctx)
        onPauseOrDispose {}
    }

    // Android shows its own "allow anybridge to turn on Bluetooth?" prompt.
    val enableBt = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) {
        state = readRadios(ctx)
    }
    fun requestBluetooth() {
        try {
            enableBt.launch(Intent(BluetoothAdapter.ACTION_REQUEST_ENABLE))
        } catch (_: SecurityException) {
        } catch (_: ActivityNotFoundException) {
            ctx.startActivity(Intent(Settings.ACTION_BLUETOOTH_SETTINGS))
        }
    }
    val btPermission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        if (granted) {
            BridgeRuntime.startBluetooth()
            requestBluetooth()
        }
    }

    val wifi = state.wifi
    val bt = state.bluetooth
    if (wifi == null && bt == null) return
    Row(horizontalArrangement = Arrangement.spacedBy(8.dp), modifier = Modifier.padding(top = 8.dp)) {
        if (wifi != null) {
            RadioChip(
                icon = R.drawable.ic_wifi,
                text = if (wifi) "Wi-Fi on" else "Wi-Fi off · Turn on",
                on = wifi,
                // Since Android 10 apps can't switch Wi-Fi themselves: open the system panel.
                onClick = if (wifi) null else {
                    {
                        try {
                            ctx.startActivity(Intent(Settings.Panel.ACTION_WIFI))
                        } catch (_: ActivityNotFoundException) {
                            ctx.startActivity(Intent(Settings.ACTION_WIFI_SETTINGS))
                        }
                    }
                },
            )
        }
        if (bt != null) {
            RadioChip(
                icon = R.drawable.ic_bluetooth,
                text = when {
                    bt -> "Bluetooth on"
                    state.btTurningOn -> "Bluetooth turning on…"
                    else -> "Bluetooth off · Turn on"
                },
                on = bt,
                onClick = if (bt || state.btTurningOn) null else {
                    {
                        val granted = ContextCompat.checkSelfPermission(ctx, Manifest.permission.BLUETOOTH_CONNECT) ==
                            PackageManager.PERMISSION_GRANTED
                        if (granted) requestBluetooth() else btPermission.launch(Manifest.permission.BLUETOOTH_CONNECT)
                    }
                },
            )
        }
    }
}

/** An indicator; with [onClick] it is styled as a button (only used to switch a radio on). */
@Composable
private fun RadioChip(icon: Int, text: String, on: Boolean, onClick: (() -> Unit)?) {
    val green = if (isSystemInDarkTheme()) Color(0xFF81C784) else Color(0xFF2E7D32)
    val fg = when {
        on -> green
        onClick != null -> MaterialTheme.colorScheme.onErrorContainer
        else -> MaterialTheme.colorScheme.error
    }
    var m = Modifier.clip(CircleShape)
    if (onClick != null) m = m.background(MaterialTheme.colorScheme.errorContainer).clickable(onClick = onClick)
    Row(
        m.padding(horizontal = if (onClick != null) 12.dp else 4.dp, vertical = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(painterResource(icon), contentDescription = null, tint = fg, modifier = Modifier.size(18.dp))
        Spacer(Modifier.width(6.dp))
        Text(text, color = fg, style = MaterialTheme.typography.labelLarge)
    }
}
