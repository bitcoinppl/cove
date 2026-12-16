package org.bitcoinppl.cove

import android.content.Context
import android.content.res.Resources
import androidx.annotation.StringRes
import androidx.compose.runtime.Composable
import androidx.compose.ui.platform.LocalResources

sealed interface UiText {
    data class Resource(
        @param:StringRes val id: Int,
        val args: List<Any> = emptyList(),
    ) : UiText

    data class Raw(val value: String) : UiText

    fun resolve(context: Context): String = resolve(context.resources)

    @Composable
    fun asString(): String = resolve(LocalResources.current)

    private fun resolve(resources: Resources): String =
        when (this) {
            is Raw -> value
            is Resource -> {
                if (args.isEmpty()) {
                    resources.getString(id)
                } else {
                    resources.getString(
                        id,
                        *Array(args.size) { index ->
                            when (val arg = args[index]) {
                                is UiText -> arg.resolve(resources)
                                else -> arg
                            }
                        },
                    )
                }
            }
        }

    companion object {
        fun resource(
            @StringRes id: Int,
            vararg args: Any,
        ): UiText = Resource(id, args.toList())

        fun raw(value: String): UiText = Raw(value)
    }
}
