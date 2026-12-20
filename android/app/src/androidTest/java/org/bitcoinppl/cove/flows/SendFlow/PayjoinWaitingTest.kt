@file:Suppress("PackageNaming")

package org.bitcoinppl.cove.flows.SendFlow

import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.LifecycleRegistry
import androidx.lifecycle.compose.LocalLifecycleOwner
import org.bitcoinppl.cove.PaymentFailure
import androidx.compose.runtime.DisposableEffect
import org.bitcoinppl.cove.flows.SendFlow.ConfirmScreen.isActiveConfirmation
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveableStateHolder
import androidx.compose.runtime.setValue
import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.assertIsDisplayed
import org.bitcoinppl.cove.flows.SendFlow.Common.PayjoinPendingBanner
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.assertTextEquals
import androidx.compose.ui.test.junit4.StateRestorationTester
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.onRoot
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performTouchInput
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.uiautomator.By
import androidx.test.uiautomator.UiDevice
import androidx.test.uiautomator.Until
import org.bitcoinppl.cove.Auth
import org.bitcoinppl.cove.test.enterPinAndAwaitUnlock
import org.bitcoinppl.cove.views.LockView
import org.bitcoinppl.cove.views.lockaware.AppLockScope
import org.bitcoinppl.cove_core.AppLockReason
import org.bitcoinppl.cove_core.AuthManagerAction
import org.bitcoinppl.cove_core.AuthType
import org.bitcoinppl.cove.AppManager
import org.bitcoinppl.cove.PaymentAttempts
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.WalletManager
import org.bitcoinppl.cove.flows.SelectedWalletFlow.SelectedWalletScreen
import org.bitcoinppl.cove.flows.SendFlow.Common.PAYJOIN_COUNTDOWN_TAG
import org.bitcoinppl.cove.flows.SendFlow.Common.PAYJOIN_PENDING_BANNER_TAG
import org.bitcoinppl.cove.flows.SendFlow.Common.PAYJOIN_SEND_WITHOUT_TAG
import org.bitcoinppl.cove.flows.SendFlow.Common.PAYJOIN_WAITING_CARD_TAG
import org.bitcoinppl.cove.flows.SendFlow.ConfirmScreen.SendFlowConfirmRoute
import org.bitcoinppl.cove.flows.SendFlow.ConfirmScreen.SendFlowConfirmScreen
import org.bitcoinppl.cove.test.bootstrapRustRuntimeForUiTest
import org.bitcoinppl.cove.test.coveComposeRule
import org.bitcoinppl.cove.test.saveNodeScreenshotToLayoutAudit
import org.bitcoinppl.cove.ui.theme.CoveTheme
import org.bitcoinppl.cove_core.PayjoinIntent
import org.bitcoinppl.cove_core.PayjoinStatus
import org.bitcoinppl.cove_core.PayjoinTransactionKind
import org.bitcoinppl.cove_core.Route
import org.bitcoinppl.cove_core.SendConfirmationInput
import org.bitcoinppl.cove_core.SendFlowErrorAlert
import org.bitcoinppl.cove_core.SendRoute
import org.bitcoinppl.cove_core.SendRouteConfirmArgs
import org.bitcoinppl.cove_core.Transaction
import org.bitcoinppl.cove_core.UnsignedPaymentMode
import org.bitcoinppl.cove_core.WalletManagerAction
import org.bitcoinppl.cove_core.WalletManagerReconcileMessage
import org.bitcoinppl.cove_core.transactionsPreviewNew
import org.bitcoinppl.cove_core.types.TxId
import org.bitcoinppl.cove_core.types.confirmDetailsPreviewNew
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import java.util.UUID

private const val SESSION_ID = "payjoin-session-a"
private const val OTHER_SESSION_ID = "payjoin-session-b"
private const val FIVE_MINUTES_SECS = 300L

// the countdown starts at 5:00 and may tick once before the assertion reads it
private val FIVE_MINUTE_COUNTDOWN = Regex("""(5:00|4:5\d) left""")

class PayjoinWaitingTest {
    private fun confirmationRoute(manager: WalletManager, mode: UnsignedPaymentMode): Route.Send {
        val args =
            SendRouteConfirmArgs(manager.id, confirmDetailsPreviewNew(), SendConfirmationInput.Unsigned(mode), null)
        return Route.Send(SendRoute.Confirm(args))
    }

    @get:Rule
    val compose = coveComposeRule()

    private val context get() = InstrumentationRegistry.getInstrumentation().targetContext
    private val broadcastError get() = context.getString(R.string.wallet_send_sign_and_broadcast_failed_message)

    private val walletManagers = mutableListOf<WalletManager>()
    private val sendFlowManagers = mutableListOf<SendFlowManager>()

    @Before
    fun bootstrap() {
        bootstrapRustRuntimeForUiTest()
    }

    @After
    fun closeManagers() {
        sendFlowManagers.forEach { it.close() }
        sendFlowManagers.clear()
        walletManagers.forEach { it.close() }
        walletManagers.clear()
    }

    @Test
    fun onlyTheCurrentConfirmationCanSubmit() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        val active = confirmationRoute(manager, UnsignedPaymentMode.Standard)
        val expected = active.v1 as SendRoute.Confirm
        assertTrue(active.isActiveConfirmation(expected))
        assertTrue(!Route.SelectedWallet(manager.id).isActiveConfirmation(expected))
        assertTrue(!Route.Send(SendRoute.SetAmount(manager.id, null)).isActiveConfirmation(expected))
    }

    @Test
    fun paymentWarningWaitsForTheResumedDestination() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        val payments = manager.paymentAttempts
        val origin = UUID.randomUUID()
        val mode = UnsignedPaymentMode.Standard
        val host = PaymentAttempts.Host(confirmationRoute(manager, mode), 1)
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, mode), host))
        val current = context.getString(R.string.send_blocked_payjoin_recorded)
        val earlier = context.getString(R.string.send_earlier_recorded)

        class Entry : LifecycleOwner {
            override val lifecycle = LifecycleRegistry(this)
        }

        val (confirm, amount) = compose.runOnIdle {
            Entry().apply { lifecycle.currentState = Lifecycle.State.RESUMED } to
                Entry().apply { lifecycle.currentState = Lifecycle.State.STARTED }
        }

        compose.setContent {
            CompositionLocalProvider(LocalLifecycleOwner provides confirm) {
                PendingSendErrorDialog(manager, origin)
            }

            CompositionLocalProvider(LocalLifecycleOwner provides amount) {
                PendingSendErrorDialog(manager)
            }
        }

        compose.runOnIdle {
            confirm.lifecycle.currentState = Lifecycle.State.STARTED
            payments.rejected(start, PaymentFailure.RECORDED)
        }

        compose.onNodeWithText(current).assertDoesNotExist()
        compose.onNodeWithText(earlier).assertDoesNotExist()
        compose.runOnIdle {
            assertTrue(payments.state is PaymentAttempts.Failed)
            amount.lifecycle.currentState = Lifecycle.State.RESUMED
        }

        compose.onNodeWithText(current).assertDoesNotExist()
        compose.onNodeWithText(earlier).assertIsDisplayed()
        compose.onNodeWithText(context.getString(R.string.wallet_send_ok)).performClick()
        compose.runOnIdle {
            assertEquals(null, payments.state)
            amount.lifecycle.currentState = Lifecycle.State.DESTROYED
            confirm.lifecycle.currentState = Lifecycle.State.DESTROYED
        }

        compose.onNodeWithText(earlier).assertDoesNotExist()
    }

    @Test
    fun walletWarningsAdvanceOnlyAfterMatchingAcknowledgement() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        val device = UiDevice.getInstance(InstrumentationRegistry.getInstrumentation())
        val unresolved = By.text(context.getString(R.string.send_payjoin_unresolved))
        val spent =
            By.text(
                "Another confirmed transaction spent funds needed for a payment. Check your transaction history.",
            )
        val ok = By.text(context.getString(R.string.wallet_send_ok))

        compose.setContent { PayjoinConfirmRoute(manager, mode = UnsignedPaymentMode.Standard, dispatchWalletAction = {}) }
        manager.reconcileOnUi(WalletManagerReconcileMessage.SendFlowException(SendFlowErrorAlert.PAYJOIN_UNRESOLVED))
        assertTrue(device.wait(Until.hasObject(unresolved), 5_000))
        val first = requireNotNull(manager.sendFlowErrorAlert)

        manager.reconcileOnUi(WalletManagerReconcileMessage.SendFlowException(SendFlowErrorAlert.PAYJOIN_INPUTS_SPENT))
        assertEquals(first.id, manager.sendFlowErrorAlert?.id)
        assertEquals(1, device.findObjects(unresolved).size)
        assertTrue(!device.hasObject(spent))
        requireNotNull(device.findObject(ok)).click()
        compose.waitForIdle()
        compose.runOnIdle { assertEquals(SendFlowErrorAlert.PAYJOIN_INPUTS_SPENT, manager.sendFlowErrorAlert?.item) }
        assertTrue(device.wait(Until.hasObject(spent), 5_000))

        compose.runOnIdle {
            manager.acknowledgeSendError(first)
            assertEquals(SendFlowErrorAlert.PAYJOIN_INPUTS_SPENT, manager.sendFlowErrorAlert?.item)
        }

        assertEquals(1, device.findObjects(spent).size)
        requireNotNull(device.findObject(ok)).click()
        compose.waitForIdle()
        assertTrue(device.wait(Until.gone(ok), 5_000))
        compose.runOnIdle { assertEquals(null, manager.sendFlowErrorAlert) }
    }

    @Test
    fun confirmScreenWaitsForItsReceiverThenFinishesWithTheFallback() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        val dispatched = mutableListOf<WalletManagerAction>()

        compose.setContent { PayjoinConfirmRoute(manager, dispatchWalletAction = { dispatched += it }) }

        compose.onNodeWithTag(PAYJOIN_WAITING_CARD_TAG).assertDoesNotExist()

        // another payment's session never shows on this screen
        manager.reconcileOnUi(PayjoinStatus.Negotiating(OTHER_SESSION_ID, expiresInFiveMinutes()))
        compose.onNodeWithTag(PAYJOIN_WAITING_CARD_TAG).assertDoesNotExist()

        manager.reconcileOnUi(PayjoinStatus.Negotiating(SESSION_ID, expiresInFiveMinutes()))
        compose.onNodeWithTag(PAYJOIN_WAITING_CARD_TAG).performScrollTo().assertIsDisplayed()
        compose.onNodeWithText("Waiting for the receiver").assertIsDisplayed()
        assertCountdownShowsFiveMinutes()
        saveScreenshotIfRequested("payjoin-waiting-confirm.png")

        compose.onNodeWithTag(PAYJOIN_SEND_WITHOUT_TAG).performClick()
        compose.waitForIdle()
        assertEquals(listOf(WalletManagerAction.CancelPayjoin(SESSION_ID)), dispatched)
        compose.onNodeWithTag(PAYJOIN_SEND_WITHOUT_TAG).assertIsNotEnabled()
        // the receiver may have joined before the cancel, so only the broadcast names a fallback
        compose.onNodeWithTag(PAYJOIN_COUNTDOWN_TAG).assertTextEquals("Sending payment…")

        manager.reconcileOnUi(PayjoinStatus.Broadcasting(SESSION_ID, previewTxId(), PayjoinTransactionKind.FALLBACK))
        compose.onNodeWithTag(PAYJOIN_WAITING_CARD_TAG).assertDoesNotExist()

        manager.reconcileOnUi(PayjoinStatus.Completed(SESSION_ID, previewTxId(), PayjoinTransactionKind.FALLBACK, feePaid = null))
        compose.onNodeWithText("Transaction sent successfully, without Payjoin.").assertIsDisplayed()
    }

    @Test
    fun detachedCompletionDisablesTheSamePaymentOnANewVisit() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        val mode = UnsignedPaymentMode.Payjoin(PayjoinIntent(SESSION_ID, "https://example.invalid/receiver", feeContribution = null))
        val payments = manager.paymentAttempts
        val host = PaymentAttempts.Host(confirmationRoute(manager, mode), 1)
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(UUID.randomUUID(), mode), host))
        payments.accepted(start)
        payments.taskFinished(host.taskId)

        compose.setContent { PayjoinConfirmRoute(manager, mode = mode, dispatchWalletAction = {}) }
        manager.reconcileOnUi(PayjoinStatus.Completed(SESSION_ID, previewTxId(), PayjoinTransactionKind.FALLBACK, feePaid = null))
        compose.onNodeWithTag("sendFlowConfirm.swipeToSend").performScrollTo().assertIsNotEnabled()
        compose.onNodeWithText(context.getString(R.string.wallet_send_check_history)).assertIsDisplayed()
        compose.onNodeWithText(context.getString(R.string.payjoin_sent_without)).assertDoesNotExist()
        compose.onNodeWithText(context.getString(R.string.action_swipe_to_send)).assertDoesNotExist()
    }

    @Test
    fun restoredMatchingSessionStillReportsCompletion() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        manager.reconcileOnUi(PayjoinStatus.Completed(SESSION_ID, previewTxId(), PayjoinTransactionKind.FALLBACK, feePaid = null))
        compose.setContent { PayjoinConfirmRoute(manager, dispatchWalletAction = {}) }
        compose.onNodeWithText(context.getString(R.string.payjoin_sent_without)).assertIsDisplayed()
    }

    @Test
    fun confirmScreenShowsCancellationWarning() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        compose.setContent { PayjoinConfirmRoute(manager, dispatchWalletAction = {}) }

        manager.reconcileOnUi(PayjoinStatus.Negotiating(SESSION_ID, expiresInFiveMinutes()))
        compose.onNodeWithTag(PAYJOIN_SEND_WITHOUT_TAG).performScrollTo().performClick()
        assertCancellationWarning(manager)
    }

    @Test
    fun unrelatedRecoveryWarningDoesNotReleaseAPayjoinAttempt() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        val mode = UnsignedPaymentMode.Payjoin(PayjoinIntent(SESSION_ID, "https://example.invalid/receiver", feeContribution = null))
        val device = UiDevice.getInstance(InstrumentationRegistry.getInstrumentation())
        val warning = context.getString(R.string.send_recovery_not_saved)
        val payments = manager.paymentAttempts
        val origin = UUID.randomUUID()
        val host = PaymentAttempts.Host(confirmationRoute(manager, mode), 1)
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, mode), host))

        compose.setContent { PayjoinConfirmRoute(manager, mode = mode, dispatchWalletAction = {}) }

        fun acknowledgeUnrelatedWarning() {
            val pending = payments.state
            manager.reconcileOnUi(
                WalletManagerReconcileMessage.SendFlowException(SendFlowErrorAlert.RECOVERY_STATE_NOT_SAVED),
            )

            assertTrue(device.wait(Until.hasObject(By.text(warning)), 5_000))
            requireNotNull(device.findObject(By.text(context.getString(R.string.wallet_send_ok)))).click()
            compose.waitForIdle()
            compose.onNodeWithText(warning).assertDoesNotExist()
            compose.runOnIdle {
                assertEquals(null, manager.sendFlowErrorAlert)
                assertTrue(payments.state === pending)
                assertEquals(null, payments.begin(PaymentAttempts.Initiating(origin, mode), host))
            }
        }

        acknowledgeUnrelatedWarning()
        compose.runOnIdle { payments.accepted(start) }
        acknowledgeUnrelatedWarning()
        manager.reconcileOnUi(PayjoinStatus.Negotiating(SESSION_ID, expiresInFiveMinutes()))
        compose.onNodeWithTag(PAYJOIN_WAITING_CARD_TAG).assertExists()
        acknowledgeUnrelatedWarning()
    }

    @Test
    fun newConfirmationWaitsForEarlierPaymentWithoutClaimingIt() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        val payments = manager.paymentAttempts
        val previous = UUID.randomUUID()
        val host = PaymentAttempts.Host(confirmationRoute(manager, UnsignedPaymentMode.Standard), 1)
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(previous, UnsignedPaymentMode.Standard), host))
        payments.taskFinished(host.taskId)

        compose.setContent {
            PayjoinConfirmRoute(manager, mode = UnsignedPaymentMode.Standard, dispatchWalletAction = {})
        }

        val swipe = compose.onNodeWithTag("sendFlowConfirm.swipeToSend")
        swipe.performScrollTo().assertIsDisplayed().assertIsNotEnabled()
        compose.onNodeWithText(context.getString(R.string.wallet_send_earlier_payment_pending)).assertIsDisplayed()
        compose.onNodeWithText(context.getString(R.string.wallet_send_sending_status)).assertDoesNotExist()
        compose.runOnIdle { payments.accepted(start) }
        compose.onNodeWithText(context.getString(R.string.wallet_send_success)).assertDoesNotExist()
        compose.onNodeWithText(context.getString(R.string.action_swipe_to_send)).assertIsDisplayed()
        swipe.assertIsEnabled()
        compose.runOnIdle { assertEquals(null, payments.state) }
    }

    @Test
    fun standardConfirmationRetainsEarlierPaymentWarningUntilDismissed() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        val restoration = StateRestorationTester(compose)
        val warning = context.getString(R.string.send_payjoin_unresolved)
        val device = UiDevice.getInstance(InstrumentationRegistry.getInstrumentation())

        restoration.setContent {
            PayjoinConfirmRoute(manager, mode = UnsignedPaymentMode.Standard, dispatchWalletAction = {})
        }

        manager.reconcileOnUi(
            WalletManagerReconcileMessage.SendFlowException(SendFlowErrorAlert.PAYJOIN_UNRESOLVED),
        )
        assertTrue(device.wait(Until.hasObject(By.text(warning)), 5_000))
        restoration.emulateSavedInstanceStateRestore()
        assertTrue(device.wait(Until.hasObject(By.text(warning)), 5_000))
        assertEquals(1, device.findObjects(By.text(warning)).size)
        requireNotNull(device.findObject(By.text(context.getString(R.string.wallet_send_ok)))).click()
        compose.waitForIdle()
        compose.runOnIdle { assertEquals(null, manager.sendFlowErrorAlert) }
        restoration.emulateSavedInstanceStateRestore()
        compose.onNodeWithText(warning).assertDoesNotExist()
        compose.onNodeWithTag("sendFlowConfirm.swipeToSend").performScrollTo().assertIsDisplayed()
    }

    @Test
    fun resumedWarningAppearsBeforeNewSwipe() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        val device = UiDevice.getInstance(InstrumentationRegistry.getInstrumentation())
        val warning = context.getString(R.string.send_payjoin_cancellation_not_saved)

        compose.setContent { PayjoinConfirmRoute(manager, dispatchWalletAction = {}) }
        manager.reconcileOnUi(PayjoinStatus.Negotiating(OTHER_SESSION_ID, expiresInFiveMinutes()))
        val swipe = compose.onNodeWithTag("sendFlowConfirm.swipeToSend")
        swipe.performScrollTo().assertIsDisplayed()
        compose.onNodeWithTag(PAYJOIN_WAITING_CARD_TAG).assertDoesNotExist()

        manager.reconcileOnUi(
            WalletManagerReconcileMessage.SendFlowException(SendFlowErrorAlert.PAYJOIN_CANCELLATION_NOT_SAVED),
        )
        manager.reconcileOnUi(PayjoinStatus.NoPendingRecord)
        assertTrue("previous warning missing before next swipe", device.wait(Until.hasObject(By.text(warning)), 5_000))
        assertEquals(1, device.findObjects(By.text(warning)).size)
        requireNotNull(device.findObject(By.text(context.getString(R.string.wallet_send_ok)))).click()
        compose.waitForIdle()
        compose.onNodeWithText(warning).assertDoesNotExist()
        compose.runOnIdle { assertEquals(null, manager.sendFlowErrorAlert) }
        swipe.assertIsDisplayed()
    }

    @Test
    fun negotiatingConfirmAllowsCancelAfterDisplayedDeadline() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        val actions = mutableListOf<WalletManagerAction>()
        compose.setContent { PayjoinConfirmRoute(manager, dispatchWalletAction = { actions += it }) }
        manager.reconcileOnUi(PayjoinStatus.Negotiating(SESSION_ID, 1uL))
        compose.onNodeWithTag(PAYJOIN_WAITING_CARD_TAG).performScrollTo().assertIsDisplayed()
        checkExpiredNegotiation(manager, actions)
    }

    @Test
    fun negotiatingBannerAllowsCancelAfterDisplayedDeadline() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        val actions = mutableListOf<WalletManagerAction>()
        compose.setContent {
            CoveTheme {
                PayjoinPendingBanner(
                    status = manager.payjoinStatus,
                    onSendWithoutPayjoin = { actions += WalletManagerAction.CancelPayjoin(it) },
                )
            }
        }
        manager.reconcileOnUi(PayjoinStatus.Negotiating(SESSION_ID, 1uL))
        compose.onNodeWithTag(PAYJOIN_PENDING_BANNER_TAG).assertIsDisplayed()
        checkExpiredNegotiation(manager, actions)
    }

    private fun checkExpiredNegotiation(manager: WalletManager, actions: List<WalletManagerAction>) {
        compose.runOnIdle { assertEquals(PayjoinStatus.Negotiating(SESSION_ID, 1uL), manager.payjoinStatus) }
        val button = compose.onNodeWithTag(PAYJOIN_SEND_WITHOUT_TAG)
        button.assertIsDisplayed().assertIsEnabled().performClick()
        button.assertIsNotEnabled()
        assertEquals(listOf(WalletManagerAction.CancelPayjoin(SESSION_ID)), actions)
        manager.reconcileOnUi(PayjoinStatus.Broadcasting(SESSION_ID, previewTxId(), PayjoinTransactionKind.FALLBACK))
        button.assertDoesNotExist()
    }

    @Test
    fun cancellationWarningSurvivesRotationBeforeDismissal() {
        check(Auth.type == AuthType.NONE)
        checkWarningRestoration(locked = false)
    }

    @Test
    fun cancellationWarningSurvivesRotationWhileLocked() {
        check(Auth.type == AuthType.NONE)
        val pin = "135791"
        try {
            checkWarningRestoration(locked = true, pin = pin)
        } finally {
            Auth.dispatch(AuthManagerAction.DisablePin)
            compose.runOnUiThread { Auth.unlockIfAuthDisabled() }
        }
    }

    private fun checkWarningRestoration(locked: Boolean, pin: String = "") {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        val restoration = StateRestorationTester(compose)
        val device = UiDevice.getInstance(InstrumentationRegistry.getInstrumentation())
        val warning = context.getString(R.string.send_payjoin_cancellation_not_saved)
        val dispatched = mutableListOf<WalletManagerAction>()

        restoration.setContent {
            CoveTheme {
                AppLockScope(Auth) {
                    LockView {
                        PayjoinConfirmRoute(manager, dispatchWalletAction = { dispatched += it })
                    }
                }
            }
        }

        // let the delayed hot-wallet confirmation check finish before introducing a PIN
        compose.mainClock.advanceTimeBy(250L)
        compose.runOnIdle { check(!Auth.isLocked) }
        manager.reconcileOnUi(PayjoinStatus.Negotiating(SESSION_ID, expiresInFiveMinutes()))
        compose.onNodeWithTag(PAYJOIN_SEND_WITHOUT_TAG).performScrollTo().performClick()
        assertEquals(listOf(WalletManagerAction.CancelPayjoin(SESSION_ID)), dispatched)

        if (locked) {
            Auth.setPin(pin)
            compose.waitUntil(timeoutMillis = 10_000) { Auth.type == AuthType.PIN }
            compose.runOnIdle {
                Auth.lock(AppLockReason.REAUTHENTICATION)
                check(Auth.isLocked)
            }
            compose.onNodeWithText("Enter Cove PIN").assertIsDisplayed()
        }

        // reconciliation runs on Main.immediate, before the route can consume the warning
        compose.runOnIdle {
            assertEquals(locked, Auth.isLocked)
            val error = SendFlowErrorAlert.PAYJOIN_CANCELLATION_NOT_SAVED
            manager.reconcile(WalletManagerReconcileMessage.SendFlowException(error))
            assertEquals(error, manager.sendFlowErrorAlert?.item)
        }
        compose.waitForIdle()
        manager.reconcileOnUi(PayjoinStatus.NoPendingRecord)
        compose.runOnIdle { assertEquals(PayjoinStatus.NoPendingRecord, manager.payjoinStatus) }
        if (locked) {
            compose.runOnIdle { check(Auth.isLocked) }
            compose.onNodeWithText("Enter Cove PIN").assertIsDisplayed()
            compose.onNodeWithText(warning).assertDoesNotExist()
        } else {
            compose.onNodeWithText(warning).assertIsDisplayed()
        }

        restoration.emulateSavedInstanceStateRestore()
        if (locked) {
            compose.mainClock.advanceTimeBy(250L)
            compose.runOnIdle { check(Auth.isLocked) }
            compose.onNodeWithText("Enter Cove PIN").assertIsDisplayed()
            compose.onNodeWithText(warning).assertDoesNotExist()
            compose.enterPinAndAwaitUnlock(pin)
        }

        compose.waitForIdle()
        assertTrue("warning lost on recreation", device.wait(Until.hasObject(By.text(warning)), 5_000))
        assertEquals(1, device.findObjects(By.text(warning)).size)
        requireNotNull(device.findObject(By.text(context.getString(R.string.wallet_send_ok)))).click()
        compose.waitForIdle()
        compose.onNodeWithText(warning).assertDoesNotExist()
        restoration.emulateSavedInstanceStateRestore()
        compose.mainClock.advanceTimeBy(250L)
        if (locked && Auth.isLocked) compose.enterPinAndAwaitUnlock(pin)
        compose.onNodeWithText(warning).assertDoesNotExist()
        compose.runOnIdle { assertEquals(null, manager.sendFlowErrorAlert) }
        assertEquals(1, dispatched.size)
    }

    private fun assertCancellationWarning(manager: WalletManager) {
        manager.reconcileOnUi(
            WalletManagerReconcileMessage.SendFlowException(SendFlowErrorAlert.PAYJOIN_CANCELLATION_NOT_SAVED),
        )
        manager.reconcileOnUi(PayjoinStatus.NoPendingRecord)
        compose.onNodeWithText(context.getString(R.string.send_payjoin_cancellation_not_saved)).assertIsDisplayed()
        compose.onNodeWithText(context.getString(R.string.wallet_send_ok)).performClick()
        compose.runOnIdle { assertEquals(null, manager.sendFlowErrorAlert) }
    }

    @Test
    fun confirmScreenRebuiltWhileWaitingStillShowsABroadcastError() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        val restoration = StateRestorationTester(compose)
        restoration.setContent { PayjoinConfirmRoute(manager, dispatchWalletAction = {}) }

        manager.reconcileOnUi(PayjoinStatus.Negotiating(SESSION_ID, expiresInFiveMinutes()))
        compose.onNodeWithTag(PAYJOIN_WAITING_CARD_TAG).assertExists()

        // a rotation rebuilds the route and drops its remembered send state
        restoration.emulateSavedInstanceStateRestore()
        compose.onNodeWithTag(PAYJOIN_WAITING_CARD_TAG).assertExists()

        // the wallet reports a failed broadcast before it returns to idle
        manager.reconcileOnUi(
            WalletManagerReconcileMessage.SendFlowException(SendFlowErrorAlert.SIGN_AND_BROADCAST),
        )
        manager.reconcileOnUi(PayjoinStatus.NoPendingRecord)
        compose.onNodeWithText(broadcastError).assertIsDisplayed()
    }

    @Test
    fun confirmScreenRebuiltAfterItsBroadcastFailedStillShowsTheError() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        var routeShown by mutableStateOf(true)

        // the holder keeps the route's saved state while it is gone, as an activity recreation does
        compose.setContent {
            val savedState = rememberSaveableStateHolder()
            if (routeShown) {
                savedState.SaveableStateProvider("confirm") { PayjoinConfirmRoute(manager, dispatchWalletAction = {}) }
            }
        }

        manager.reconcileOnUi(PayjoinStatus.Negotiating(SESSION_ID, expiresInFiveMinutes()))
        manager.reconcileOnUi(PayjoinStatus.Broadcasting(SESSION_ID, previewTxId(), PayjoinTransactionKind.PROPOSAL))

        // a rotation tears the route down while the broadcast fails, so the wallet reports the
        // error and returns to idle, no longer naming the session, before the route is back
        compose.runOnUiThread { routeShown = false }
        compose.waitForIdle()
        manager.reconcileOnUi(
            WalletManagerReconcileMessage.SendFlowException(SendFlowErrorAlert.SIGN_AND_BROADCAST),
        )
        manager.reconcileOnUi(PayjoinStatus.NoPendingRecord)
        compose.runOnUiThread { routeShown = true }

        compose.onNodeWithText(broadcastError).assertIsDisplayed()
    }

    @Test
    fun laterPaymentRebuiltWhileWaitingNeverShowsAnEarlierError() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        var sessionId by mutableStateOf(SESSION_ID)
        val restoration = StateRestorationTester(compose)

        // each payment opens its own route, as navigation does
        restoration.setContent {
            key(sessionId) { PayjoinConfirmRoute(manager, sessionId, dispatchWalletAction = {}) }
        }

        // the first payment fails, and the user dismisses its error
        manager.reconcileOnUi(PayjoinStatus.Negotiating(SESSION_ID, expiresInFiveMinutes()))
        manager.reconcileOnUi(
            WalletManagerReconcileMessage.SendFlowException(SendFlowErrorAlert.SIGN_AND_BROADCAST),
        )
        manager.reconcileOnUi(PayjoinStatus.NoPendingRecord)
        compose.onNodeWithText(broadcastError).assertIsDisplayed()
        compose.onNodeWithText("OK").performClick()
        compose.onNodeWithText(broadcastError).assertDoesNotExist()

        // a later payment waits for its receiver when a rotation rebuilds its route
        compose.runOnUiThread { sessionId = OTHER_SESSION_ID }
        manager.reconcileOnUi(PayjoinStatus.Negotiating(OTHER_SESSION_ID, expiresInFiveMinutes()))
        restoration.emulateSavedInstanceStateRestore()

        compose.onNodeWithTag(PAYJOIN_WAITING_CARD_TAG).assertExists()
        compose.onNodeWithText(broadcastError).assertDoesNotExist()
    }

    @Test
    fun idleStartupWarningAppearsOnceBeforeNextSend() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        val device = UiDevice.getInstance(InstrumentationRegistry.getInstrumentation())
        val error = SendFlowErrorAlert.PAYJOIN_INPUTS_SPENT
        val warning = context.getString(R.string.send_payjoin_inputs_spent)
        var confirming by mutableStateOf(false)
        val restoration = StateRestorationTester(compose)

        // the preview wallet reads its initial status asynchronously
        compose.waitUntil(timeoutMillis = 10_000) { manager.payjoinStatus != null }

        // recovery can finish before the wallet is first composed
        compose.runOnUiThread {
            assertEquals(PayjoinStatus.NoPendingRecord, manager.payjoinStatus)
            manager.reconcile(WalletManagerReconcileMessage.SendFlowException(error))
            assertEquals(PayjoinStatus.NoPendingRecord, manager.payjoinStatus)
            assertEquals(error, manager.sendFlowErrorAlert?.item)
        }

        restoration.setContent {
            if (confirming) {
                PayjoinConfirmRoute(manager, dispatchWalletAction = {})
            } else {
                CoveTheme {
                    SelectedWalletScreen(
                        onBack = {},
                        onSend = {},
                        onReceive = {},
                        onQrCode = {},
                        onMore = {},
                        isDarkList = false,
                        manager = manager,
                        app = AppManager.getInstance(),
                        isCloudBackupOn = true,
                    )
                }
            }
        }

        assertTrue("missing startup warning", device.wait(Until.hasObject(By.text(warning)), 5_000))
        assertEquals(1, device.findObjects(By.text(warning)).size)
        compose.onNodeWithTag(PAYJOIN_PENDING_BANNER_TAG).assertDoesNotExist()
        requireNotNull(device.findObject(By.text(context.getString(R.string.wallet_send_ok)))).click()
        compose.waitForIdle()
        compose.onNodeWithText(warning).assertDoesNotExist()
        compose.runOnIdle { assertEquals(null, manager.sendFlowErrorAlert) }
        restoration.emulateSavedInstanceStateRestore()
        compose.onNodeWithText(warning).assertDoesNotExist()
        compose.runOnIdle { confirming = true }
        compose.onNodeWithTag("sendFlowConfirm.swipeToSend").performScrollTo().assertIsDisplayed()
        compose.onNodeWithText(warning).assertDoesNotExist()
    }

    @Test
    fun walletScreenShowsAResumedSessionUntilItCompletes() {
        val manager = WalletManager.previewNew().also(walletManagers::add)

        compose.setContent {
            CoveTheme {
                SelectedWalletScreen(
                    onBack = {},
                    onSend = {},
                    onReceive = {},
                    onQrCode = {},
                    onMore = {},
                    isDarkList = false,
                    manager = manager,
                    app = AppManager.getInstance(),
                    isCloudBackupOn = true,
                )
            }
        }

        compose.onNodeWithTag(PAYJOIN_PENDING_BANNER_TAG).assertDoesNotExist()

        manager.reconcileOnUi(PayjoinStatus.Negotiating(SESSION_ID, expiresInFiveMinutes()))
        compose.onNodeWithTag(PAYJOIN_PENDING_BANNER_TAG).assertIsDisplayed()
        compose.onNodeWithText("Payjoin payment waiting for the receiver").assertIsDisplayed()
        compose.onNodeWithTag(PAYJOIN_SEND_WITHOUT_TAG).assertIsDisplayed()
        assertCountdownShowsFiveMinutes()
        saveScreenshotIfRequested("payjoin-pending-wallet.png")

        manager.reconcileOnUi(PayjoinStatus.Broadcasting(SESSION_ID, previewTxId(), PayjoinTransactionKind.FALLBACK))
        compose.onNodeWithText("Sending without Payjoin…").assertIsDisplayed()

        manager.reconcileOnUi(PayjoinStatus.Completed(SESSION_ID, previewTxId(), PayjoinTransactionKind.PROPOSAL, feePaid = null))
        compose.onNodeWithTag(PAYJOIN_PENDING_BANNER_TAG).assertDoesNotExist()

        manager.reconcileOnUi(PayjoinStatus.Negotiating(OTHER_SESSION_ID, expiresInFiveMinutes()))
        assertCancellationWarning(manager)
    }

    @Composable
    private fun PayjoinConfirmRoute(
        manager: WalletManager,
        sessionId: String = SESSION_ID,
        mode: UnsignedPaymentMode = UnsignedPaymentMode.Payjoin(PayjoinIntent(sessionId, "https://payjo.in/receiver", feeContribution = null)),
        dispatchWalletAction: (WalletManagerAction) -> Unit,
    ) {
        val app = AppManager.getInstance()
        val route = remember(manager, sessionId) {
            SendRoute.Confirm(SendRouteConfirmArgs(manager.id, confirmDetailsPreviewNew(), SendConfirmationInput.Unsigned(mode), null))
        }
        DisposableEffect(route) {
            val previous = app.router.routes
            app.router.routes = previous + Route.Send(route)
            onDispose { app.router.routes = previous }
        }

        // the confirm screen asks the send flow which of the user's wallets the payment pays
        val sendFlowManager =
            remember(manager) {
                SendFlowManager(manager.newSendFlowManager(manager.balance), SendFlowPresenter(app, manager))
                    .also(sendFlowManagers::add)
            }

        CoveTheme {
            SendFlowConfirmRoute(
                app = app,
                walletManager = manager,
                sendFlowManager = sendFlowManager,
                route = route,
                dispatchWalletAction = dispatchWalletAction,
            )
        }
    }

    private fun WalletManager.reconcileOnUi(status: PayjoinStatus) =
        reconcileOnUi(WalletManagerReconcileMessage.PayjoinStatusChanged(status))

    private fun WalletManager.reconcileOnUi(message: WalletManagerReconcileMessage) {
        compose.runOnUiThread { reconcile(message) }
        compose.waitForIdle()
    }

    private fun assertCountdownShowsFiveMinutes() {
        val text =
            compose
                .onNodeWithTag(PAYJOIN_COUNTDOWN_TAG)
                .fetchSemanticsNode()
                .config
                .getOrElse(androidx.compose.ui.semantics.SemanticsProperties.Text) { emptyList() }
                .joinToString("")

        assertTrue("unexpected countdown: $text", FIVE_MINUTE_COUNTDOWN.matches(text))
    }

    // screenshots for review only, taken when the run passes -e payjoinScreenshots true
    private fun saveScreenshotIfRequested(name: String) {
        val requested = InstrumentationRegistry.getArguments().getString("payjoinScreenshots") == "true"
        if (!requested) return

        saveNodeScreenshotToLayoutAudit(compose.onRoot(), name)
    }

    private fun expiresInFiveMinutes(): ULong = (System.currentTimeMillis() / 1_000 + FIVE_MINUTES_SECS).toULong()

    @Test
    fun declinedSwipeRequiresANewGesture() {
        val manager = WalletManager.previewNew().also(walletManagers::add)
        val app = AppManager.getInstance()
        val send = SendFlowManager(manager.newSendFlowManager(manager.balance), SendFlowPresenter(app, manager))
            .also(sendFlowManagers::add)
        val details = confirmDetailsPreviewNew()
        val gestures = java.util.concurrent.atomic.AtomicInteger()
        compose.setContent {
            CoveTheme {
                SendFlowConfirmScreen(
                    app = app,
                    walletManager = manager,
                    sendFlowManager = send,
                    details = details,
                    sendState = SendState.Idle,
                    payjoinWaiting = null,
                    onSendWithoutPayjoin = {},
                    onBack = {},
                    onSwipeToSend = { gestures.incrementAndGet() > 1 },
                )
            }
        }

        val device = UiDevice.getInstance(InstrumentationRegistry.getInstrumentation())
        val swipe = compose.onNodeWithTag("sendFlowConfirm.swipeToSend")
        swipe.performScrollTo().assertIsDisplayed()
        val bounds = swipe.fetchSemanticsNode().boundsInWindow
        // a warning interrupts the gesture even if the user releases after acknowledgement
        swipe.performTouchInput {
            down(androidx.compose.ui.geometry.Offset(40f, center.y))
            for (step in 1..20) {
                moveTo(androidx.compose.ui.geometry.Offset(40f + (width - 45f) * step / 20f, center.y), 20L)
            }
        }
        compose.waitForIdle()
        manager.reconcileOnUi(WalletManagerReconcileMessage.SendFlowException(SendFlowErrorAlert.PAYJOIN_UNRESOLVED))
        compose.runOnIdle { manager.acknowledgeSendError(requireNotNull(manager.sendFlowErrorAlert)) }
        compose.waitForIdle()
        swipe.performTouchInput { up() }
        compose.waitForIdle()
        assertEquals(0, gestures.get())

        fun drag() {
            assertTrue(device.swipe(bounds.left.toInt() + 40, bounds.center.y.toInt(), bounds.right.toInt() - 4, bounds.center.y.toInt(), 40))
            compose.waitForIdle()
        }

        drag()
        compose.mainClock.advanceTimeBy(600L)
        assertEquals(1, gestures.get())
        drag()
        assertEquals(2, gestures.get())

        // the accepted gesture stays latched until the send state changes
        drag()
        assertEquals(2, gestures.get())
    }

    private fun previewTxId(): TxId =
        when (val transaction = transactionsPreviewNew(1u, 0u).first()) {
            is Transaction.Confirmed -> transaction.v1.id()
            is Transaction.Unconfirmed -> transaction.v1.id()
        }
}
