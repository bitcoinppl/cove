package org.bitcoinppl.cove.flows.SettingsFlow

import android.view.View
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.hasSetTextAction
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performTextReplacement
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.test.platform.app.InstrumentationRegistry
import org.bitcoinppl.cove.AppManager
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.test.bootstrapRustRuntimeForUiTest
import org.bitcoinppl.cove.test.coveComposeRule
import org.bitcoinppl.cove.ui.theme.CoveTheme
import org.bitcoinppl.cove_core.AppAction
import org.bitcoinppl.cove_core.types.Network
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Before
import org.junit.Rule
import org.junit.Test

class NodeSettingsCustomEsploraErrorTest {
    @get:Rule
    val compose = coveComposeRule()

    private lateinit var app: AppManager
    private lateinit var initialNetwork: Network
    private lateinit var hostView: View

    @Before
    fun hostScreenOnSignet() {
        bootstrapRustRuntimeForUiTest()

        app = AppManager.getInstance()
        initialNetwork = app.selectedNetwork
        changeNetwork(Network.SIGNET)

        compose.setContent {
            hostView = LocalView.current
            CoveTheme {
                NodeSettingsScreen(app = app)
            }
        }
    }

    @After
    fun restoreNetwork() {
        changeNetwork(initialNetwork)
    }

    @Test
    fun unreachableCustomEsploraKeepsTheUrlInTheFormOnly() {
        val context = InstrumentationRegistry.getInstrumentation().targetContext
        val urlField = compose.onNode(hasSetTextAction() and hasText(context.getString(R.string.node_url_label)))
        val failureTitle = context.getString(R.string.node_error_connection_failed)

        compose.onNodeWithText(context.getString(R.string.node_custom_esplora)).performClick()

        // the parser removes the default HTTPS port, so unchanged input cannot pass
        urlField.performTextReplacement("https://127.0.0.1:443/api")

        // the keyboard can cover Save on the CI emulator
        compose.waitUntil(timeoutMillis = 10_000) { isKeyboardShown() }
        compose.onNodeWithText(context.getString(R.string.node_save_button)).performScrollTo().performClick()

        // the alert must not repeat a node URL, which can contain credentials
        compose.waitUntil(timeoutMillis = 30_000) {
            compose.onAllNodes(hasText(failureTitle)).fetchSemanticsNodes().isNotEmpty()
        }

        compose.onNodeWithText(context.getString(R.string.node_error_connection_message)).assertIsDisplayed()
        compose.onNodeWithText(context.getString(R.string.btn_ok)).performClick()

        // the form shows the parsed URL, so this also catches an Electrum scheme or default port
        assertEquals(PARSED_ESPLORA_URL, urlField.fetchSemanticsNode().config[SemanticsProperties.EditableText].text)
    }

    private fun isKeyboardShown(): Boolean =
        compose.runOnUiThread {
            ViewCompat.getRootWindowInsets(hostView)?.isVisible(WindowInsetsCompat.Type.ime()) == true
        }

    private fun changeNetwork(network: Network) {
        compose.runOnUiThread { app.dispatch(AppAction.ChangeNetwork(network)) }
        compose.waitUntil(timeoutMillis = 5_000) { app.selectedNetwork == network }
    }

    private companion object {
        const val PARSED_ESPLORA_URL = "https://127.0.0.1/api"
    }
}
