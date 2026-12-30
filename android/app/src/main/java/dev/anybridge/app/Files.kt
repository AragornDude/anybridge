package dev.anybridge.app

import android.app.NotificationManager
import android.app.PendingIntent
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Environment
import android.os.ParcelFileDescriptor
import android.os.StatFs
import android.provider.DocumentsContract
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.system.Os
import android.system.OsConstants
import android.util.Log
import android.webkit.MimeTypeMap
import androidx.core.app.NotificationCompat
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.withContext
import uniffi.anybridge_ffi.FileException
import uniffi.anybridge_ffi.FileHost
import uniffi.anybridge_ffi.IncomingFile
import uniffi.anybridge_ffi.Transfer
import java.io.File

/**
 * Where received files go, how outgoing files are opened, and transfer notifications.
 *
 * Default target: the public Downloads folder via MediaStore. Files stay "pending" (invisible
 * to other apps) until the transfer is verified. Alternatively the user picks any folder with
 * the Storage Access Framework; then partial files are hidden `.anybridge-*.part` documents
 * that get renamed when complete.
 */
object FileTransfers : FileHost {
    private const val TAG = "anybridge"
    private const val PREFS = "files"
    private const val KEY_TREE = "tree"
    private const val MS = "ms:"
    private const val SAF = "saf:"

    private lateinit var ctx: Context
    private val _transfers = MutableStateFlow<List<Transfer>>(emptyList())
    val transfers: StateFlow<List<Transfer>> = _transfers
    private val _target = MutableStateFlow("Downloads")
    /** Human-readable name of the folder received files go to. */
    val target: StateFlow<String> = _target

    /** Called when transfers start/stop running (wake + Wi-Fi locks in the service). */
    @Volatile var onBusyChanged: ((Boolean) -> Unit)? = null
    private var busy = false
    private val lastNotified = HashMap<ULong, Long>()

    fun init(context: Context) {
        ctx = context.applicationContext
        _target.value = describeTarget()
    }

    // ------------------------------------------------------------------ target folder

    private fun tree(): Uri? = ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getString(KEY_TREE, null)?.let(Uri::parse)

    /** Use a folder picked with ACTION_OPEN_DOCUMENT_TREE, or `null` for Downloads. */
    fun setTarget(uri: Uri?) {
        val resolver = ctx.contentResolver
        tree()?.let { old ->
            if (old != uri) runCatching {
                resolver.releasePersistableUriPermission(old, Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION)
            }
        }
        if (uri != null) {
            resolver.takePersistableUriPermission(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION)
        }
        ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit().putString(KEY_TREE, uri?.toString()).apply()
        _target.value = describeTarget()
    }

    private fun describeTarget(): String {
        val t = tree() ?: return "Downloads"
        // "primary:Documents/Phone" -> "Documents/Phone"
        val id = runCatching { DocumentsContract.getTreeDocumentId(t) }.getOrNull() ?: return "Selected folder"
        return id.substringAfter(':').ifEmpty { "Internal storage" }
    }

    // ------------------------------------------------------------------ FileHost (called from Rust threads)

    private fun mime(name: String): String {
        val ext = name.substringAfterLast('.', "").lowercase()
        return MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext) ?: "application/octet-stream"
    }

    private fun fail(msg: String): Nothing = throw FileException.Failed(msg)

    override fun createIncoming(name: String, size: ULong): IncomingFile {
        try {
            val resolver = ctx.contentResolver
            val t = tree()
            val token: String
            val uri: Uri
            if (t == null) {
                val values = ContentValues().apply {
                    put(MediaStore.MediaColumns.DISPLAY_NAME, name)
                    put(MediaStore.MediaColumns.MIME_TYPE, mime(name))
                    put(MediaStore.MediaColumns.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS + "/")
                    put(MediaStore.MediaColumns.IS_PENDING, 1)
                }
                uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values) ?: fail("cannot create a file in Downloads")
                token = MS + uri
            } else {
                val dir = DocumentsContract.buildDocumentUriUsingTree(t, DocumentsContract.getTreeDocumentId(t))
                val tmp = ".anybridge-%016x.part".format(java.util.Random().nextLong())
                uri = DocumentsContract.createDocument(resolver, dir, "application/octet-stream", tmp)
                    ?: fail("cannot create a file in the selected folder")
                token = SAF + uri
            }
            val pfd = resolver.openFileDescriptor(uri, "rw") ?: fail("cannot open the new file")
            return IncomingFile(token, pfd.detachFd())
        } catch (e: FileException) {
            throw e
        } catch (e: Exception) {
            Log.w(TAG, "createIncoming failed", e)
            fail(e.message ?: e.toString())
        }
    }

    private fun uriOf(token: String): Uri = Uri.parse(token.removePrefix(MS).removePrefix(SAF))

    override fun reopenIncoming(token: String): Int {
        try {
            val pfd = ctx.contentResolver.openFileDescriptor(uriOf(token), "rw") ?: fail("partial file is gone")
            return pfd.detachFd()
        } catch (e: FileException) {
            throw e
        } catch (e: Exception) {
            fail(e.message ?: e.toString())
        }
    }

    override fun finishIncoming(token: String, name: String): String {
        try {
            val resolver = ctx.contentResolver
            val uri = uriOf(token)
            if (token.startsWith(MS)) {
                val values = ContentValues().apply { put(MediaStore.MediaColumns.IS_PENDING, 0) }
                resolver.update(uri, values, null, null)
                return uri.toString()
            }
            // SAF providers pick a unique name if `name` already exists.
            val renamed = DocumentsContract.renameDocument(resolver, uri, name) ?: uri
            return renamed.toString()
        } catch (e: Exception) {
            fail(e.message ?: e.toString())
        }
    }

    override fun discardIncoming(token: String) {
        runCatching {
            val uri = uriOf(token)
            if (token.startsWith(MS)) ctx.contentResolver.delete(uri, null, null)
            else DocumentsContract.deleteDocument(ctx.contentResolver, uri)
        }.onFailure { Log.w(TAG, "discard failed", it) }
    }

    override fun freeSpace(): ULong? =
        runCatching { StatFs(Environment.getExternalStorageDirectory().path).availableBytes.toULong() }.getOrNull()

    override fun onTransfer(transfer: Transfer) {
        try {
            val list = _transfers.value.toMutableList()
            val i = list.indexOfFirst { it.id == transfer.id }
            if (i >= 0) list[i] = transfer else list.add(0, transfer)
            _transfers.value = list
            notify(transfer)
            val nowBusy = list.any { it.state in RUNNING }
            if (nowBusy != busy) {
                busy = nowBusy
                onBusyChanged?.invoke(nowBusy)
            }
        } catch (e: Exception) {
            Log.e(TAG, "transfer update failed", e)
        }
    }

    // ------------------------------------------------------------------ list management

    val RUNNING = setOf("queued", "waiting", "active")

    fun reload(list: List<Transfer>) {
        _transfers.value = list
    }

    // ------------------------------------------------------------------ sending

    /** Open each URI and queue it; returns how many were queued. Runs off the main thread. */
    suspend fun send(peerId: String, uris: List<Uri>): Result<Int> = withContext(Dispatchers.IO) {
        runCatching {
            var n = 0
            for (uri in uris) {
                val name = displayName(uri) ?: "file"
                val fd = openForSending(uri, name)
                BridgeRuntime.sendFile(peerId, name, fd).getOrThrow()
                n++
            }
            n
        }
    }

    private fun displayName(uri: Uri): String? =
        runCatching {
            ctx.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
                if (c.moveToFirst()) c.getString(0) else null
            }
        }.getOrNull() ?: uri.lastPathSegment?.substringAfterLast('/')

    /**
     * A detached, seekable, regular-file fd for `uri`. Some providers hand out pipes; those are
     * copied to a private cache file first (unlinked right away: the fd keeps it alive and the
     * space is freed as soon as the transfer ends).
     */
    private fun openForSending(uri: Uri, name: String): Int {
        val pfd = ctx.contentResolver.openFileDescriptor(uri, "r") ?: throw IllegalStateException("cannot open $name")
        val regular = runCatching { OsConstants.S_ISREG(Os.fstat(pfd.fileDescriptor).st_mode) }.getOrDefault(false)
        if (regular) return pfd.detachFd()
        val dir = File(ctx.cacheDir, "outgoing").apply { mkdirs() }
        val tmp = File.createTempFile("send", ".tmp", dir)
        try {
            ParcelFileDescriptor.AutoCloseInputStream(pfd).use { input -> tmp.outputStream().use { input.copyTo(it, 1 shl 20) } }
            return ParcelFileDescriptor.open(tmp, ParcelFileDescriptor.MODE_READ_ONLY).detachFd()
        } finally {
            tmp.delete()
        }
    }

    // ------------------------------------------------------------------ notifications

    private fun notifId(t: Transfer): Int = 10_000 + (t.id % 50_000uL).toInt()

    /** Intent that opens a received file. */
    fun openIntent(location: String): Intent =
        Intent(Intent.ACTION_VIEW).apply {
            val uri = Uri.parse(location)
            setDataAndType(uri, ctx.contentResolver.getType(uri) ?: "*/*")
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
        }

    private fun notify(t: Transfer) {
        val nm = ctx.getSystemService(NotificationManager::class.java)
        if (!nm.areNotificationsEnabled()) return
        val id = notifId(t)
        val who = if (t.incoming) "from ${t.peerName}" else "to ${t.peerName}"
        when (t.state) {
            "queued", "waiting", "active" -> {
                // Android drops updates posted faster than ~5/s per app; once a second is plenty.
                val now = System.currentTimeMillis()
                if (now - (lastNotified[t.id] ?: 0) < 1000 && t.state == "active") return
                lastNotified[t.id] = now
                val pct = if (t.size == 0uL) 100 else (t.transferred.toDouble() / t.size.toDouble() * 100).toInt()
                val text = when (t.state) {
                    "waiting" -> "Waiting for ${t.peerName} to reconnect"
                    "queued" -> "Queued"
                    else -> "${human(t.transferred)} of ${human(t.size)} · ${human(t.bytesPerSec)}/s"
                }
                val n = NotificationCompat.Builder(ctx, Notifications.CHANNEL_TRANSFERS)
                    .setSmallIcon(R.drawable.ic_notification)
                    .setContentTitle((if (t.incoming) "Receiving " else "Sending ") + t.fileName)
                    .setContentText(text)
                    .setSubText(who)
                    .setProgress(100, pct, t.state == "queued")
                    .setOngoing(true)
                    .setOnlyAlertOnce(true)
                    .setSilent(true)
                    .setContentIntent(Notifications.openAppIntent(ctx))
                    .build()
                nm.notify(id, n)
            }
            else -> {
                lastNotified.remove(t.id)
                nm.cancel(id)
                if (t.state == "cancelled") return
                if (!t.incoming && t.state == "done") return // the sender doesn't need a popup
                val b = NotificationCompat.Builder(ctx, Notifications.CHANNEL_EVENTS)
                    .setSmallIcon(R.drawable.ic_notification)
                    .setAutoCancel(true)
                if (t.state == "done") {
                    b.setContentTitle("Received from ${t.peerName}").setContentText(t.fileName)
                    t.location?.let { loc ->
                        b.setContentIntent(
                            PendingIntent.getActivity(ctx, id, openIntent(loc), PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
                        )
                    }
                } else {
                    b.setContentTitle(if (t.incoming) "Receiving from ${t.peerName} failed" else "Sending to ${t.peerName} failed")
                        .setContentText("${t.fileName}: ${t.error ?: "unknown error"}")
                        .setContentIntent(Notifications.openAppIntent(ctx))
                }
                nm.notify(id, b.build())
            }
        }
    }
}

fun human(n: ULong): String {
    val units = arrayOf("B", "KB", "MB", "GB", "TB")
    var v = n.toDouble()
    var u = 0
    while (v >= 1000 && u < units.size - 1) {
        v /= 1000
        u++
    }
    return if (u == 0) "$n B" else "%.1f %s".format(v, units[u])
}
