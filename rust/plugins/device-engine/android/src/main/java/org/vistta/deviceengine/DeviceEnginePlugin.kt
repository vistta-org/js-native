// The Android keystore of the device engine. Rust (keys.rs) calls these commands to wrap and unwrap
// the key of each partition; they are not in the capabilities, so the webview cannot call them.
// One AES-256-GCM key in the Android Keystore wraps every partition key, with the partition ID as
// associated data. The commands refuse while the device has no secure lock screen.

package org.vistta.deviceengine

import android.app.Activity
import android.app.KeyguardManager
import android.content.Context
import android.os.Build
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.security.NetworkSecurityPolicy
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSArray
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.security.KeyStore
import java.util.Arrays
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec
import javax.net.ssl.TrustManagerFactory
import javax.net.ssl.X509TrustManager

@InvokeArg
class KeyArgs {
    lateinit var data: String
    lateinit var entropy: String
}

@InvokeArg
class TrustArgs {
    lateinit var host: String
}

@TauriPlugin
class DeviceEnginePlugin(private val activity: Activity) : Plugin(activity) {

    // The roots and the cleartext rule of the app's network security configuration, for the Rust HTTP client.
    @Command
    fun trust(invoke: Invoke) {
        try {
            val host = invoke.parseArgs(TrustArgs::class.java).host
            val factory = TrustManagerFactory.getInstance(TrustManagerFactory.getDefaultAlgorithm())
            factory.init(null as KeyStore?)
            val certificates = JSArray()
            factory.trustManagers.filterIsInstance<X509TrustManager>().first().acceptedIssuers
                .forEach { certificates.put(hex(it.encoded)) }
            val result = JSObject()
            result.put("cleartext", NetworkSecurityPolicy.getInstance().isCleartextTrafficPermitted(host))
            result.put("certificates", certificates)
            invoke.resolve(result)
        } catch (error: Exception) {
            invoke.reject(error.message ?: error.javaClass.simpleName)
        }
    }

    @Command
    fun available(invoke: Invoke) {
        val result = JSObject()
        result.put("available", isDeviceSecure())
        invoke.resolve(result)
    }

    @Command
    fun wrap(invoke: Invoke) = seal(invoke) { data, entropy ->
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.ENCRYPT_MODE, key(true))
        cipher.updateAAD(entropy)
        cipher.iv + cipher.doFinal(data)
    }

    @Command
    fun unwrap(invoke: Invoke) = seal(invoke) { data, entropy ->
        if (data.size <= IV_SIZE + TAG_SIZE) throw IllegalArgumentException("The wrapped key is too short")
        val cipher = Cipher.getInstance(TRANSFORMATION)
        val key = key(false) ?: throw IllegalStateException("The device engine key is missing")
        cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(TAG_SIZE * 8, data, 0, IV_SIZE))
        cipher.updateAAD(entropy)
        cipher.doFinal(data, IV_SIZE, data.size - IV_SIZE)
    }

    private fun seal(invoke: Invoke, action: (ByteArray, ByteArray) -> ByteArray) {
        var data: ByteArray? = null
        var output: ByteArray? = null
        try {
            if (!isDeviceSecure()) throw IllegalStateException("The device has no secure lock screen")
            val args = invoke.parseArgs(KeyArgs::class.java)
            data = unhex(args.data)
            output = action(data, unhex(args.entropy))
            val result = JSObject()
            result.put("data", hex(output))
            invoke.resolve(result)
        } catch (error: Exception) {
            invoke.reject(error.message ?: error.javaClass.simpleName)
        } finally {
            data?.let { Arrays.fill(it, 0) }
            output?.let { Arrays.fill(it, 0) }
        }
    }

    private fun isDeviceSecure(): Boolean =
        (activity.getSystemService(Context.KEYGUARD_SERVICE) as KeyguardManager).isDeviceSecure

    private fun key(create: Boolean): SecretKey? {
        val store = KeyStore.getInstance(PROVIDER).apply { load(null) }
        (store.getKey(ALIAS, null) as? SecretKey)?.let { return it }
        if (!create) return null
        val spec = KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256)
        // The key works only while the device is unlocked.
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) spec.setUnlockedDeviceRequired(true)
        return KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, PROVIDER)
            .apply { init(spec.build()) }
            .generateKey()
    }

    private companion object {
        const val PROVIDER = "AndroidKeyStore"
        const val ALIAS = "vistta.device-engine.v1"
        const val TRANSFORMATION = "AES/GCM/NoPadding"
        const val IV_SIZE = 12
        const val TAG_SIZE = 16

        fun hex(bytes: ByteArray): String {
            val digits = "0123456789abcdef"
            val text = StringBuilder(bytes.size * 2)
            for (byte in bytes) {
                val value = byte.toInt() and 0xff
                text.append(digits[value shr 4]).append(digits[value and 15])
            }
            return text.toString()
        }

        fun unhex(text: String): ByteArray {
            if (text.length % 2 != 0) throw IllegalArgumentException("Hex text has an odd length")
            return ByteArray(text.length / 2) { index ->
                val high = Character.digit(text[index * 2], 16)
                val low = Character.digit(text[index * 2 + 1], 16)
                if (high < 0 || low < 0) throw IllegalArgumentException("Hex text has an invalid digit")
                ((high shl 4) or low).toByte()
            }
        }
    }
}
