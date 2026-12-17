package io.github.kokorodonguri.riscord

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/** 保存したログインを復号できなくなった（鍵が消えた・無効になった）。保存は消してある */
class SavedLoginUnreadableException : Exception("saved login is unreadable")

class TokenStore(context: Context) {
    private val preferences = context.getSharedPreferences("accounts", Context.MODE_PRIVATE)
    private fun key(): SecretKey {
        val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        (store.getKey("riscord.accounts", null) as? SecretKey)?.let { return it }
        return KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore").apply {
            init(KeyGenParameterSpec.Builder("riscord.accounts", KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM).setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE).build())
        }.generateKey()
    }
    fun load(): String? = preferences.getString("token", null)?.let { encoded ->
        try {
            val parts = encoded.split(":")
            require(parts.size == 2) { "malformed saved login" }
            val cipher = Cipher.getInstance("AES/GCM/NoPadding")
            cipher.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(128, Base64.decode(parts[0], Base64.NO_WRAP)))
            String(cipher.doFinal(Base64.decode(parts[1], Base64.NO_WRAP)), Charsets.UTF_8)
        } catch (e: java.security.GeneralSecurityException) {
            // 鍵が消えた・無効になったなど。何度読んでも直らないので、保存と鍵を消してログインし直してもらう
            if (e !is javax.crypto.AEADBadTagException && e !is java.security.UnrecoverableKeyException
                && e !is android.security.keystore.KeyPermanentlyInvalidatedException) throw e
            discard(); throw SavedLoginUnreadableException()
        } catch (e: IllegalArgumentException) {
            discard(); throw SavedLoginUnreadableException()
        }
    }
    private fun discard() {
        clear()
        runCatching { KeyStore.getInstance("AndroidKeyStore").apply { load(null) }.deleteEntry("riscord.accounts") }
    }
    fun save(token: String) {
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, key())
        val encrypted = cipher.doFinal(token.toByteArray(Charsets.UTF_8))
        preferences.edit().putString("token", Base64.encodeToString(cipher.iv, Base64.NO_WRAP) + ":" + Base64.encodeToString(encrypted, Base64.NO_WRAP)).apply()
    }
    fun clear() { preferences.edit().clear().apply() }
}
