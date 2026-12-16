package org.bitcoinppl.cove.flows.FeeBumpFlow

import android.system.Os
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.filters.LargeTest
import androidx.test.uiautomator.By
import androidx.test.uiautomator.Until
import org.bitcoinppl.cove.test.AndroidDeviceStayAwakeRule
import org.bitcoinppl.cove.test.FAKE_NODE_ESPLORA_URL
import org.bitcoinppl.cove.test.FakeNodeControl
import org.bitcoinppl.cove.test.FullLaunchOnboardingRobot
import org.bitcoinppl.cove.test.FullLaunchStartupRobot
import org.bitcoinppl.cove.test.FullLaunchWalletRobot
import org.bitcoinppl.cove.test.TEST_MNEMONIC
import org.bitcoinppl.cove.test.fullLaunchDevice
import org.bitcoinppl.cove.test.launchFullApp
import org.bitcoinppl.cove.test.scrollTo
import org.bitcoinppl.cove.test.waitFor
import org.bitcoinppl.cove.test.waitForText
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

/** A small receipt must not hide the extra input or dilute the fee warning */
@LargeTest
@RunWith(AndroidJUnit4::class)
class CpfpFullLaunchTest {
    @get:Rule
    val stayAwake = AndroidDeviceStayAwakeRule()

    @After
    fun restoreFeeSource() {
        Os.unsetenv("COVE_FEE_URL")
    }

    @Test
    fun confirmShowsConfirmedFundsAndWarnsBeforeSigning() {
        val device = fullLaunchDevice()
        val node = FakeNodeControl()
        node.reset()
        val confirmed = node.fundWallet(TEST_MNEMONIC, listOf(0 to 50_000L)).single()
        val receipt = node.fundWallet(TEST_MNEMONIC, listOf(1 to 500L), confirm = false, feeSats = 90L).single()
        Os.setenv("COVE_FEE_URL", "$FAKE_NODE_ESPLORA_URL/api/v1/fees/recommended", true)
        val original = device.executeShellCommand("settings get secure show_ime_with_hard_keyboard").trim()
        device.executeShellCommand("settings put secure show_ime_with_hard_keyboard 0")

        try {
            launchFullApp()
            FullLaunchStartupRobot(device).assertBootstrappedIntoOnboarding()
            val wallet = FullLaunchWalletRobot(device)
            wallet.selectSignetFakeNode()
            FullLaunchOnboardingRobot(device)
                .tapGetStarted()
                .chooseExistingUser()
                .useAnotherWallet()
                .chooseSoftwareWallet()
                .importKnownEmptyMainnetWalletWords()
                .skipCloudBackupAfterImport()
                .acceptTermsAfterImport()
            wallet.waitForBalance(confirmed.sats)
        } finally {
            if (original == "null") {
                device.executeShellCommand("settings delete secure show_ime_with_hard_keyboard")
            } else {
                device.executeShellCommand("settings put secure show_ime_with_hard_keyboard $original")
            }
        }

        device.waitFor(By.res("transactionRow.${receipt.outpoint.txid}"), timeoutMs = 60_000L).longClick()
        device.waitFor(By.res("transactionMenu.speedUp")).click()
        device.scrollTo(By.res("speedUp.package"), timeoutMs = 30_000L)
        device.scrollTo(By.res("speedUp.continue"))
        device.waitFor(By.res("speedUp.continue")).click()
        val accept = device.waitFor(By.text("Speed Up Anyway"), timeoutMs = 30_000L)
        assertTrue(node.broadcasts().isEmpty())
        accept.click()
        val extra = By.res("sendFlowConfirm.confirmedFunds")
        device.scrollTo(extra, timeoutMs = 30_000L)
        assertTrue(device.waitForText(extra).orEmpty().contains("50,000"))
        device.waitFor(extra).click()
        device.waitFor(By.text("Advanced Details"))
        device.waitFor(By.text("UTXOs Used"), timeoutMs = 15_000L)
        device.scrollTo(By.text("Sent To Self"))
        assertTrue(node.broadcasts().isEmpty())
        device.waitFor(By.desc("Close")).click()
        assertTrue(device.wait(Until.gone(By.text("Advanced Details")), 5_000L))
        device.scrollTo(By.res("sendFlowConfirm.swipeToSend"))
        val track = device.waitFor(By.res("sendFlowConfirm.swipeToSend")).visibleBounds
        device.swipe(track.left + 40, track.centerY(), track.right - 4, track.centerY(), 40)
        device.waitFor(By.res("spedUp.title"), timeoutMs = 60_000L)
        val child = node.broadcasts().single()
        assertEquals(setOf(confirmed.outpoint, receipt.outpoint), child.inputs.toSet())
        assertTrue(child.outputs.single().sats < confirmed.sats)
        assertEquals(child.txid, node.spendingTxid(receipt.outpoint))
    }
}
