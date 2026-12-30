package dev.anybridge.app

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.AtomicFile
import android.util.Log
import uniffi.anybridge_ffi.SecretException
import uniffi.anybridge_ffi.SecretStorage
import java.io.File
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Stores the Rust core's secrets (identity key, beacon key) encrypted with a non-exportable
 * AES-256-GCM key held in the Android Keystore (hardware-backed / StrongBox-capable on Pixel).
 *
 * Threat model: protects against copying the app's files off the device (backups, file-level
 * extraction). It does not protect against code running as this app or a rooted device,
 * because the decrypted key necessarily lives in process memory while the bridge runs.
 *
 * File format: version(1) || iv(12) || ciphertext+tag. The secret's name is bound as AAD so
 * files cannot be swapped for one another.
 */
class KeystoreSecrets(context: Context) : SecretStorage {
    private val dir = File(context.noBackupFilesDir, "secrets").apply { mkdirs() }

    private fun key(): SecretKey {
        val ks = KeyStore.getInstance(KEYSTORE).apply { load(null) }
        (ks.getKey(ALIAS, null) as? SecretKey)?.let { return it }
        val gen = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE)
        gen.init(
            KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .setRandomizedEncryptionRequired(true)
                .build()
        )
        return gen.generateKey()
    }

    private fun file(name: String): File {
        require(name.matches(Regex("[A-Za-z0-9._-]+"))) { "bad secret name" }
        return File(dir, "$name.enc")
    }

    override fun load(name: String): ByteArray? = synchronized(this) {
        val f = file(name)
        if (!f.exists()) return null
        // Any failure here (corrupt file, lost Keystore key) must surface as an error, not
        // a null: null makes the core generate a fresh identity and overwrite the old key,
        // silently unpairing every device. An error aborts startup instead.
        try {
            val blob = AtomicFile(f).readFully()
            check(blob.size > 1 + IV_LEN && blob[0] == VERSION) { "secret $name is corrupt" }
            val iv = blob.copyOfRange(1, 1 + IV_LEN)
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(128, iv))
            cipher.updateAAD(name.toByteArray())
            cipher.doFinal(blob, 1 + IV_LEN, blob.size - 1 - IV_LEN)
        } catch (e: Exception) {
            Log.e(TAG, "loading secret $name failed", e)
            throw SecretException.Failed("cannot decrypt $name: ${e.message}")
        }
    }

    override fun store(name: String, data: ByteArray): Unit = synchronized(this) {
        try {
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.ENCRYPT_MODE, key())
            cipher.updateAAD(name.toByteArray())
            val ct = cipher.doFinal(data)
            val iv = cipher.iv
            check(iv.size == IV_LEN)
            val af = AtomicFile(file(name))
            val out = af.startWrite()
            try {
                out.write(byteArrayOf(VERSION))
                out.write(iv)
                out.write(ct)
                af.finishWrite(out)
            } catch (e: Exception) {
                af.failWrite(out)
                throw e
            }
        } catch (e: Exception) {
            Log.e(TAG, "storing secret $name failed", e)
            throw SecretException.Failed("cannot store $name: ${e.message}")
        }
    }

    companion object {
        private const val TAG = "anybridge"
        private const val KEYSTORE = "AndroidKeyStore"
        private const val ALIAS = "anybridge-secrets-v1"
        private const val TRANSFORMATION = "AES/GCM/NoPadding"
        private const val IV_LEN = 12
        private const val VERSION: Byte = 1
    }
}
