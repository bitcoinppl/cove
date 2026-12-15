package org.bitcoinppl.cove.flows.settings

import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.filters.LargeTest
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.uiautomator.By
import androidx.test.uiautomator.StaleObjectException
import androidx.test.uiautomator.UiDevice
import androidx.test.uiautomator.Until
import org.bitcoinppl.cove.test.AndroidDeviceStayAwakeRule
import org.bitcoinppl.cove.test.FAKE_NODE_ESPLORA_URL
import org.bitcoinppl.cove.test.FakeNodeControl
import org.bitcoinppl.cove.test.FullLaunchLayoutChecks
import org.bitcoinppl.cove.test.FullLaunchOnboardingRobot
import org.bitcoinppl.cove.test.FullLaunchStartupRobot
import org.bitcoinppl.cove.test.FullLaunchWalletRobot
import org.bitcoinppl.cove.test.SystemFontScale
import org.bitcoinppl.cove.test.fullLaunchDevice
import org.bitcoinppl.cove.test.launchFullApp
import org.bitcoinppl.cove.test.scrollTo
import org.bitcoinppl.cove.test.waitFor
import org.bitcoinppl.cove_core.ApiType
import org.bitcoinppl.cove_core.Database
import org.bitcoinppl.cove_core.TlsTrust
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import java.security.MessageDigest
import java.util.Locale

/** Drives every trust decision through the real node screen, then reads back the saved node */
@LargeTest
@RunWith(AndroidJUnit4::class)
class NodeCertificateFullLaunchTest {
    @get:Rule
    val stayAwake = AndroidDeviceStayAwakeRule()

    private val node = FakeNodeControl()
    private lateinit var device: UiDevice
    private lateinit var wallet: FullLaunchWalletRobot
    private lateinit var previousIme: String

    @Before
    fun prepareDevice() {
        device = fullLaunchDevice()
        wallet = FullLaunchWalletRobot(device)

        // the soft keyboard would cover onboarding and the node form's Save button
        previousIme = device.executeShellCommand("settings get secure $SHOW_IME").trim()
        device.executeShellCommand("settings put secure $SHOW_IME 0")
        node.reset()
    }

    @After
    fun restoreDevice() {
        if (::previousIme.isInitialized) {
            val command = if (previousIme == "null") "delete secure $SHOW_IME" else "put secure $SHOW_IME $previousIme"
            device.executeShellCommand("settings $command")
        }

        node.reset()
    }

    @Test
    fun trustPinsOnlyTheCertificateShown() {
        openElectrumForm()
        val original = selectedNode()
        assertEquals(FAKE_NODE_ESPLORA_URL, original.url.trimEnd('/'))
        enterUrl()

        // adb reverse forwards this port, but no server is listening on the host yet
        save()
        device.waitFor(By.text("Connection Failed"), timeoutMs = 45_000L)
        device.waitFor(By.text("Failed to connect to node. Please check the URL and try again."))
        assertNoTrustOffer()
        device.clickText("OK")
        assertEquals(original, selectedNode())

        val fingerprint = rotateCertificate()
        saveAndCheckOffer(fingerprint)
        device.clickText("Cancel")
        assertTrue(device.wait(Until.gone(By.text(TRUST)), 5_000L))
        assertEquals(original, selectedNode())

        saveAndCheckOffer(fingerprint)
        device.clickText(TRUST)
        waitForPinnedNode(fingerprint)

        device.pressBack()
        device.clickText("Node")
        device.waitFor(By.clazz("android.widget.EditText").text(ENDPOINT))
        save()
        waitForPinnedNode(fingerprint)

        assertNotEquals(fingerprint, rotateCertificate())
        save()
        device.waitFor(By.text("Certificate Changed"), timeoutMs = 45_000L)
        device.waitFor(By.textContains("different certificate than the one you trusted"))
        assertNoTrustOffer()
        assertEquals(TlsTrust.PinnedCertificate(fingerprint), selectedNode().tls)
    }

    @Test
    fun checkingCertificateLocksNodeSelection() {
        openElectrumForm()
        enterUrl()
        val fingerprint = rotateCertificate()
        node.holdElectrumHandshakes(true)
        save()
        wallet.waitUntil("the held node check must disable Save") { !controlEnabled("Save Custom Node") }
        device.swipe(device.displayWidth / 2, device.displayHeight / 3, device.displayWidth / 2, device.displayHeight * 2 / 3, 20)
        assertFalse("The node type can change during an Electrum check", controlEnabled("Custom Esplora"))

        node.holdElectrumHandshakes(false)
        device.waitFor(By.text(fingerprint))
        device.clickText("Cancel")
        assertTrue(controlEnabled("Custom Esplora"))
    }

    private fun controlEnabled(text: String): Boolean {
        // Compose exposes the label and the control that owns its enabled state separately
        val label = device.waitForSettled(By.text(text), text)
        return generateSequence(label) { it.parent }.all { it.isEnabled }
    }

    @Test
    fun largeTextCanReachCertificateFingerprint() {
        val scale = SystemFontScale(device, wallet)
        scale.save()
        val size = device.executeShellCommand("wm size")
        val previous = size.lineSequence().firstOrNull { it.startsWith("Override size:") }
            ?.substringAfter(": ")?.trim() ?: "reset"
        require(previous == "reset" || previous.matches(Regex("[0-9]+x[0-9]+")))
        val density = InstrumentationRegistry.getInstrumentation().targetContext.resources.displayMetrics.density
        val width = (320 * density).toInt()
        val height = (600 * density).toInt()

        try {
            openElectrumForm()
            device.waitFor(By.clazz("android.widget.EditText"))
            device.executeShellCommand("wm size ${width}x$height")
            wallet.waitUntil("compact screen size") { device.displayWidth == width && device.displayHeight == height }
            scale.setLargestFontScaleAndWaitForRecreation()
            device.scrollTo(By.clazz("android.widget.EditText"))
            enterUrl()
            val fingerprint = rotateCertificate()
            save()
            device.waitFor(By.text(TRUST), timeoutMs = 45_000L)

            // accessibility exposes the full string even when the last lines are clipped
            val title = device.waitForSettled(By.text("Unrecognized Certificate"), "certificate title")
            val layout = FullLaunchLayoutChecks(device, wallet)
            layout.assertWindowTextsDrawWhole("Certificate", title.visibleBounds)
            layout.assertWindowTextsShowWhole("Certificate", title.visibleBounds)
            assertEquals(fingerprint, device.scrollTo(By.text(fingerprint)).text)
            device.clickText("Cancel")
            assertEquals(FAKE_NODE_ESPLORA_URL, selectedNode().url.trimEnd('/'))
        } finally {
            try {
                device.executeShellCommand("wm size $previous")
            } finally {
                scale.restore()
            }
        }
    }

    private fun openElectrumForm() {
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
        device.clickSettled(By.desc("Menu"), "the wallet menu")
        device.clickText("Settings")
        device.clickText("Node")
        device.clickText("Custom Electrum")
    }

    private fun enterUrl() {
        val field = By.clazz("android.widget.EditText")
        device.waitFor(field)
        wallet.waitUntil("expected the Electrum URL in the first field") {
            try {
                val url = device.findObject(field) ?: return@waitUntil false
                if (url.text != ENDPOINT) url.text = ENDPOINT
                device.findObject(field)?.text == ENDPOINT
            } catch (_: StaleObjectException) {
                false
            }
        }
    }

    private fun save() {
        device.scrollTo(By.text("Save Custom Node"))
        device.clickText("Save Custom Node")
    }

    private fun saveAndCheckOffer(fingerprint: String) {
        save()
        device.waitFor(By.text("Unrecognized Certificate"), timeoutMs = 45_000L)
        device.waitFor(By.textContains("certificate of $ENDPOINT"))
        device.waitFor(By.text(fingerprint))
        device.waitFor(By.text(TRUST))
    }

    private fun assertNoTrustOffer() {
        assertFalse(device.hasObject(By.text("Unrecognized Certificate")))
        assertFalse(device.hasObject(By.text(TRUST)))
    }

    private fun waitForPinnedNode(fingerprint: String) {
        val success = By.text("Connected to node successfully")
        device.waitFor(success, timeoutMs = 45_000L)
        assertNoTrustOffer()
        val saved = selectedNode()
        assertEquals(ApiType.ELECTRUM, saved.apiType)
        assertEquals(ENDPOINT, saved.url)
        assertEquals(TlsTrust.PinnedCertificate(fingerprint), saved.tls)

        // the next save must show a new success, not the first snackbar
        assertTrue(device.wait(Until.gone(success), 15_000L))
    }

    private fun selectedNode() = Database().globalConfig().use { it.selectedNode() }

    private fun rotateCertificate(): String =
        MessageDigest.getInstance("SHA-256").digest(node.rotateElectrumCertificate())
            .joinToString(":") { "%02X".format(Locale.ROOT, it) }

    private companion object {
        const val ENDPOINT = "ssl://127.0.0.1:39003"
        const val SHOW_IME = "show_ime_with_hard_keyboard"
        const val TRUST = "Trust Certificate"
    }
}
