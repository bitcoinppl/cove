package org.bitcoinppl.cove.flows.settings

import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.filters.LargeTest
import androidx.test.uiautomator.By
import androidx.test.uiautomator.StaleObjectException
import androidx.test.uiautomator.UiDevice
import androidx.test.uiautomator.Until
import org.bitcoinppl.cove.test.AndroidDeviceStayAwakeRule
import org.bitcoinppl.cove.test.FakeNodeControl
import org.bitcoinppl.cove.test.FullLaunchOnboardingRobot
import org.bitcoinppl.cove.test.FullLaunchStartupRobot
import org.bitcoinppl.cove.test.FullLaunchWalletRobot
import org.bitcoinppl.cove.test.findText
import org.bitcoinppl.cove.test.fullLaunchDevice
import org.bitcoinppl.cove.test.hierarchy
import org.bitcoinppl.cove.test.launchFullApp
import org.bitcoinppl.cove.test.scrollTo
import org.bitcoinppl.cove.test.waitFor
import org.junit.After
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

/**
 * Tor stays out of Settings until it has been on: the node screen links to the Tor screen while
 * Tor is off and shows the mode while it's on, a bad proxy address shows its error under the
 * field, a good one saves, Settings and the sidebar end with a Tor line while it's on, and once
 * Tor has been on Settings keeps its Tor row
 *
 * Nothing listens on 127.0.0.1:9, which doesn't matter here: saving a proxy publishes its status
 * without connecting. Runs in the uiTest flavour against the real app; needs the fake node up and
 * forwarded, which `just android-instrumented-ci` does
 */
@LargeTest
@RunWith(AndroidJUnit4::class)
class TorSettingsFullLaunchTest {
    @get:Rule
    val stayAwake = AndroidDeviceStayAwakeRule()

    private lateinit var device: UiDevice
    private lateinit var wallet: FullLaunchWalletRobot
    private val node = FakeNodeControl()
    private var previousShowImeWithHardKeyboard: String? = null

    @Before
    fun prepareDevice() {
        device = fullLaunchDevice()
        wallet = FullLaunchWalletRobot(device)

        // see UtxoLockFullLaunchTest: the onboarding robot must never see the soft keyboard, and
        // here it would also cover Use Proxy
        previousShowImeWithHardKeyboard = device.executeShellCommand("settings get secure $SHOW_IME_SETTING").trim()
        device.executeShellCommand("settings put secure $SHOW_IME_SETTING 0")
    }

    @After
    fun restoreDevice() {
        when (val previous = previousShowImeWithHardKeyboard) {
            null, "null" -> device.executeShellCommand("settings delete secure $SHOW_IME_SETTING")
            else -> device.executeShellCommand("settings put secure $SHOW_IME_SETTING $previous")
        }
    }

    @Test
    fun torOpensFromTheNodeScreenAndStaysInSettingsOnceUsed() {
        launchPastOnboarding()
        openSettings()

        // a fresh install has never used Tor, so Settings doesn't list it
        device.waitFor(By.text("Node"))
        assertTrue(
            "Settings lists Tor before it was ever turned on\n${device.hierarchy()}",
            !device.hasObject(By.res(SETTINGS_TOR_ROW)),
        )

        device.clickText("Node")
        device.clickSettled(By.res(NODE_TOR_LINK), "the node screen's link to Tor")
        waitForStatus("Off")

        // most people never use a proxy, so it waits under Advanced
        assertTrue(
            "the proxy option shows before Advanced is opened\n${device.hierarchy()}",
            !device.hasObject(By.res(MODE_PROXY)),
        )
        device.clickSettled(By.res(MODE_ADVANCED), "Advanced")

        // picking the proxy only opens its form, so nothing is saved yet, and the screen says what
        // stays in use instead of showing the old mode's status under the proxy's checkmark
        device.clickSettled(By.res(MODE_PROXY), "the Tor proxy option")
        device.scrollTo(By.res(PROXY_NOT_SAVED))
        wallet.waitUntil("expected the screen to say Tor stays off until Use Proxy", timeoutMs = UI_TIMEOUT_MS) {
            device.findText(By.res(PROXY_NOT_SAVED)) == "Tor stays off until you tap Use Proxy."
        }
        assertTrue(
            "Status showed the saved mode's state while the proxy wasn't saved\n${device.hierarchy()}",
            !device.hasObject(By.res(STATUS)),
        )

        enterProxyAddress("not a proxy")
        device.clickSettled(By.res(USE_PROXY), "Use Proxy")
        device.waitFor(By.res(PROXY_ERROR))
        assertTrue(
            "Status showed the saved mode's state after a refused proxy address\n${device.hierarchy()}",
            !device.hasObject(By.res(STATUS)),
        )

        enterProxyAddress("127.0.0.1:9")
        device.clickSettled(By.res(USE_PROXY), "Use Proxy")
        waitForStatus("Using proxy")
        assertTrue(
            "the proxy error stayed after a valid address was saved",
            device.wait(Until.gone(By.res(PROXY_ERROR)), UI_TIMEOUT_MS),
        )
        assertTrue(
            "the screen still says the proxy isn't saved after Use Proxy\n${device.hierarchy()}",
            !device.hasObject(By.res(PROXY_NOT_SAVED)),
        )

        // a new address in the form isn't saved until Use Proxy, so Status, which describes the
        // saved proxy, steps aside until the form matches it again
        enterProxyAddress("127.0.0.1:10")
        device.scrollTo(By.res(PROXY_NOT_SAVED))
        wallet.waitUntil("expected the screen to say the saved proxy stays in use", timeoutMs = UI_TIMEOUT_MS) {
            device.findText(By.res(PROXY_NOT_SAVED)) == "Cove keeps using your saved proxy until you tap Use Proxy."
        }
        assertTrue(
            "Status described the saved proxy next to a different unsaved address\n${device.hierarchy()}",
            !device.hasObject(By.res(STATUS)),
        )

        enterProxyAddress("127.0.0.1:9")
        waitForStatus("Using proxy")
        assertTrue(
            "the screen still says the proxy isn't saved once the form matches it\n${device.hierarchy()}",
            !device.hasObject(By.res(PROXY_NOT_SAVED)),
        )

        // nothing listens on the proxy's port, so the check fails, and it says it couldn't reach
        // the check service rather than showing a Rust crash
        device.scrollTo(By.res(CHECK_CONNECTION))
        device.clickSettled(By.res(CHECK_CONNECTION), "Check Connection")
        device.scrollTo(By.res(CHECK_RESULT))
        wallet.waitUntil("expected Check Connection to say it couldn't reach the check service", timeoutMs = 20_000L) {
            device.findText(By.res(CHECK_RESULT))?.startsWith(CHECK_UNREACHABLE) == true
        }
        val checkResult = device.findText(By.res(CHECK_RESULT)).orEmpty()
        assertTrue("Check Connection crashed in Rust: $checkResult", !checkResult.contains("Panic"))

        // with Tor on, the node screen shows how it connects instead of the link
        device.pressBack()
        val nodeTorRow = device.scrollTo(By.res(NODE_TOR_ROW))
        assertTrue(
            "expected the node screen's Tor row to show Proxy\n${device.hierarchy()}",
            nodeTorRow.hasObject(By.text("Proxy")),
        )
        assertTrue(
            "the node screen still offers to turn Tor on while it's on\n${device.hierarchy()}",
            !device.hasObject(By.res(NODE_TOR_LINK)),
        )

        device.clickSettled(By.res(NODE_TOR_ROW), "the node screen's Tor row")
        waitForStatus("Using proxy")
        device.pressBack()
        device.scrollTo(By.res(NODE_TOR_ROW))

        // Settings and the sidebar end with a line saying how Cove connects while Tor is on
        device.pressBack()
        device.scrollTo(By.res(SETTINGS_TOR_ROW))

        // a proxy's health shows only when a connection runs through it, so its row has no badge
        assertTrue(
            "Settings' Tor row shows a badge for a proxy\n${device.hierarchy()}",
            !device.hasObject(By.res(SETTINGS_TOR_BADGE)),
        )
        device.scrollTo(By.res(SETTINGS_TOR_LINE))
        waitForText(SETTINGS_TOR_LINE, "Using your Tor proxy")

        device.pressBack()
        dismissNodeConnectionFailed()
        device.clickSettled(By.desc("Menu"), "the wallet's menu button")
        device.waitFor(By.res(SIDEBAR_TOR_LINE))
        waitForText(SIDEBAR_TOR_LINE, "Using your Tor proxy")

        // the line opens the Tor screen
        device.clickSettled(By.res(SIDEBAR_TOR_LINE), "the sidebar's Tor line")

        // a saved proxy keeps Advanced open, so its checkmark shows
        val proxyOption = device.waitFor(By.res(MODE_PROXY))
        assertTrue(
            "the saved proxy's option isn't checked\n${device.hierarchy()}",
            proxyOption.hasObject(By.desc("Selected")),
        )
        device.clickSettled(By.res(MODE_OFF), "the Off option")
        waitForStatus("Off")

        // Tor has been on, so Settings keeps its row even with Tor off
        device.pressBack()
        dismissNodeConnectionFailed()
        openSettings()
        val settingsTorRow = device.scrollTo(By.res(SETTINGS_TOR_ROW))
        assertTrue(
            "expected Settings' Tor row to show Off\n${device.hierarchy()}",
            settingsTorRow.hasObject(By.text("Off")),
        )

        device.clickText("Node")
        device.scrollTo(By.res(NODE_TOR_LINK))

        // with Tor off, Settings ends at About with no Tor line
        device.pressBack()
        device.scrollTo(By.text("About"))
        assertTrue(
            "Settings still shows the Tor line with Tor off\n${device.hierarchy()}",
            !device.hasObject(By.res(SETTINGS_TOR_LINE)),
        )
    }

    // nothing listens on the test proxy, so the wallet's scan through it fails and the wallet
    // screen asks whether to change node once it shows
    private fun dismissNodeConnectionFailed() {
        if (device.wait(Until.hasObject(By.text(NODE_FAILED_TITLE)), NODE_FAILED_WAIT_MS) == true) {
            device.clickSettled(By.text("Cancel"), "Cancel on the node connection alert")
            assertTrue(
                "the node connection alert stayed after Cancel\n${device.hierarchy()}",
                device.wait(Until.gone(By.text(NODE_FAILED_TITLE)), UI_TIMEOUT_MS),
            )
        }
    }

    private fun waitForText(
        tag: String,
        expected: String,
    ) {
        wallet.waitUntil("expected $tag to read \"$expected\"", timeoutMs = UI_TIMEOUT_MS) {
            device.findText(By.res(tag)) == expected
        }
    }

    private fun waitForStatus(expected: String) {
        device.scrollTo(By.res(STATUS))
        wallet.waitUntil("expected the Tor status to read \"$expected\"", timeoutMs = UI_TIMEOUT_MS) {
            device.findText(By.res(STATUS)) == expected
        }
    }

    // a recomposition can replace the field between finding and typing into it, so this keeps
    // setting the text on whichever node is current until the field holds it
    private fun enterProxyAddress(text: String) {
        device.waitFor(By.res(PROXY_FIELD))
        wallet.waitUntil("expected the proxy address field to hold \"$text\"", timeoutMs = UI_TIMEOUT_MS) {
            try {
                val field = device.findObject(By.res(PROXY_FIELD)) ?: return@waitUntil false
                if (field.text != text) field.text = text
                device.findText(By.res(PROXY_FIELD)) == text
            } catch (_: StaleObjectException) {
                false
            }
        }
    }

    private fun openSettings() {
        device.clickSettled(By.desc("Menu"), "the wallet's menu button")

        // the sidebar slides in, so the row is tapped only once it has stopped moving
        device.clickText("Settings")
    }

    private fun launchPastOnboarding() {
        node.reset()

        launchFullApp()
        FullLaunchStartupRobot(device).assertBootstrappedIntoOnboarding()
        wallet.selectSignetFakeNode()
        FullLaunchOnboardingRobot(device)
            .tapGetStarted()
            .chooseExistingUser()
            .useAnotherWallet()
            .chooseSoftwareWallet()
            .importKnownEmptyMainnetWalletWords()
            .skipCloudBackupAfterImport()
            .acceptTermsAfterImport()

        device.waitFor(By.res("selectedWallet.balance"), timeoutMs = 30_000L)
    }

    private companion object {
        const val SETTINGS_TOR_ROW = "settings.tor"
        const val SETTINGS_TOR_LINE = "settings.torStatus"
        const val SETTINGS_TOR_BADGE = "settings.tor.badge"
        const val SIDEBAR_TOR_LINE = "sidebar.torStatus"
        const val NODE_TOR_LINK = "node.tor.link"
        const val NODE_TOR_ROW = "node.tor"
        const val MODE_OFF = "tor.mode.off"
        const val MODE_ADVANCED = "tor.mode.advanced"
        const val MODE_PROXY = "tor.mode.proxy"
        const val PROXY_FIELD = "tor.proxy.address"
        const val PROXY_ERROR = "tor.proxy.error"
        const val USE_PROXY = "tor.proxy.use"
        const val PROXY_NOT_SAVED = "tor.proxy.notSaved"
        const val STATUS = "tor.status"
        const val CHECK_CONNECTION = "tor.checkConnection"
        const val CHECK_RESULT = "tor.checkConnection.result"
        const val CHECK_UNREACHABLE = "could not reach the Tor check service"
        const val UI_TIMEOUT_MS = 10_000L
        const val NODE_FAILED_TITLE = "Node Connection Failed"
        const val NODE_FAILED_WAIT_MS = 5_000L
        const val SHOW_IME_SETTING = "show_ime_with_hard_keyboard"
    }
}
