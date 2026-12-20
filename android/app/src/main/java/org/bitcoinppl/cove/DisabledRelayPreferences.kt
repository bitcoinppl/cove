package org.bitcoinppl.cove

import android.content.Context

/** Device-only Payjoin relay choices that are not part of the Rust database or its backups */
internal class DisabledRelayPreferences(context: Context) {
    private val preferences = context.getSharedPreferences("ohttp_relay_settings", Context.MODE_PRIVATE)

    var urls: List<String>
        get() = preferences.getString(KEY, null)?.lines()?.filter { it.isNotEmpty() }.orEmpty()
        set(value) {
            if (value.isEmpty()) {
                clear()
            } else {
                preferences.edit().putString(KEY, value.joinToString("\n")).apply()
            }
        }

    fun clear() {
        preferences.edit().remove(KEY).apply()
    }

    private companion object {
        const val KEY = "backed_up_custom_relays"
    }
}
