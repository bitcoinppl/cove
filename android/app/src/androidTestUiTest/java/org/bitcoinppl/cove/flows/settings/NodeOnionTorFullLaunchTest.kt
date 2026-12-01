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
 * Settings → Node turns on Tor for a .onion node: with Tor off, a .onion URL changes the save
 * button to connect through Tor and says so, a clearnet URL keeps the plain save, and tapping it
 * starts Tor instead of failing with a pointer to the Tor screen. Someone who runs their own Tor
 * proxy can pick it instead, and comes back to the form they were filling in
 *
 * The built-in test stops once Tor is starting, since finishing needs built-in Tor to reach the
 * real Tor network. Runs in the uiTest flavour against the real app; needs the fake node up and forwarded,
 * which `just android-instrumented-ci` does
 */
@LargeTest
@RunWith(AndroidJUnit4::class)
class NodeOnionTorFullLaunchTest {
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
        // here it would also cover the save button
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
    fun anOnionUrlWithTorOffSavesByTurningOnTor() {
        launchPastOnboarding()
        openSettings()
        device.clickText("Node")
        device.clickText("Custom Electrum")

        enterUrl(ONION_URL)
        assertShows(By.text(CONNECT_THROUGH_TOR), "a .onion URL with Tor off didn't offer to connect through Tor")
        assertShows(By.textContains(TOR_NOTE), "the form didn't say saving turns on Tor")

        enterUrl(CLEARNET_URL)
        assertShows(By.text(SAVE_CUSTOM_NODE), "a clearnet URL lost the plain save")
        assertTrue(
            "a clearnet URL still says saving turns on Tor\n${device.hierarchy()}",
            device.wait(Until.gone(By.textContains(TOR_NOTE)), UI_TIMEOUT_MS),
        )

        enterUrl(ONION_URL)
        device.clickSettled(By.text(CONNECT_THROUGH_TOR), "Connect through Tor")
        assertShows(By.textContains(TURNING_ON_TOR), "saving a .onion node didn't start Tor")
    }

    @Test
    fun anOnionUrlCanUseAProxyInsteadOfBuiltInTor() {
        launchPastOnboarding()
        openSettings()
        device.clickText("Node")
        device.clickText("Custom Electrum")

        enterUrl(ONION_URL)
        device.scrollTo(By.res(PROXY_LINK))
        device.clickSettled(By.res(PROXY_LINK), "the link to use a proxy instead")
        waitForTorStatus("Off")

        // the proxy waits under Advanced, and its form starts with Orbot's address, so Use Proxy
        // saves it as is
        device.clickSettled(By.res(MODE_ADVANCED), "Advanced")
        device.clickSettled(By.res(MODE_PROXY), "the Tor proxy option")
        device.clickSettled(By.res(USE_PROXY), "Use Proxy")
        waitForTorStatus("Using proxy")

        device.pressBack()
        assertShows(By.text(SAVE_CUSTOM_NODE), "with a proxy on, the .onion URL still turns on built-in Tor")
        assertTrue(
            "the form lost the .onion URL while the Tor screen was open\n${device.hierarchy()}",
            device.hasObject(By.text(ONION_URL)),
        )
        assertTrue(
            "with a proxy on, the form still says it turns on built-in Tor\n${device.hierarchy()}",
            !device.hasObject(By.textContains(TOR_NOTE)),
        )
    }

    private fun waitForTorStatus(expected: String) {
        device.scrollTo(By.res(TOR_STATUS))
        wallet.waitUntil("expected the Tor status to read \"$expected\"", timeoutMs = UI_TIMEOUT_MS) {
            device.findText(By.res(TOR_STATUS)) == expected
        }
    }

    private fun assertShows(
        selector: androidx.test.uiautomator.BySelector,
        message: String,
    ) {
        device.scrollTo(selector)
        assertTrue("$message\n${device.hierarchy()}", device.wait(Until.hasObject(selector), UI_TIMEOUT_MS))
    }

    // the URL field is the form's first text field; a recomposition can replace it between
    // finding and typing into it, so this keeps setting the text until the field holds it
    private fun enterUrl(text: String) {
        val field = By.clazz("android.widget.EditText")
        device.waitFor(field)
        wallet.waitUntil("expected the URL field to hold \"$text\"", timeoutMs = UI_TIMEOUT_MS) {
            try {
                val url = device.findObject(field) ?: return@waitUntil false
                if (url.text != text) url.text = text
                device.findObject(field)?.text == text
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
        const val ONION_URL = "tcp://fakenodeaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.onion:50001"
        const val CLEARNET_URL = "ssl://electrum.example.com:50002"
        const val CONNECT_THROUGH_TOR = "Connect through Tor"
        const val SAVE_CUSTOM_NODE = "Save Custom Node"
        const val TOR_NOTE = "Cove will turn on built-in Tor"
        const val TURNING_ON_TOR = "Turning on Tor"
        const val PROXY_LINK = "node.tor.proxyLink"
        const val MODE_ADVANCED = "tor.mode.advanced"
        const val MODE_PROXY = "tor.mode.proxy"
        const val USE_PROXY = "tor.proxy.use"
        const val TOR_STATUS = "tor.status"
        const val UI_TIMEOUT_MS = 10_000L
        const val SHOW_IME_SETTING = "show_ime_with_hard_keyboard"
    }
}
