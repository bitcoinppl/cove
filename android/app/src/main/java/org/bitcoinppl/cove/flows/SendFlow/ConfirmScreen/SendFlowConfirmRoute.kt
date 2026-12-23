@file:Suppress("PackageNaming")

package org.bitcoinppl.cove.flows.SendFlow.ConfirmScreen

import java.util.UUID
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.isActive
import org.bitcoinppl.cove_core.SendRoute
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.testTagsAsResourceId
import kotlinx.coroutines.delay
import org.bitcoinppl.cove.AppManager
import org.bitcoinppl.cove.Auth
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.TaggedItem
import org.bitcoinppl.cove.WalletManager
import org.bitcoinppl.cove.PaymentAttempts
import org.bitcoinppl.cove.findActivity
import kotlinx.coroutines.CancellationException
import org.bitcoinppl.cove.Log
import org.bitcoinppl.cove.flows.FeeBumpFlow.SpedUpScreen
import org.bitcoinppl.cove.flows.SendFlow.PendingSendErrorDialog
import org.bitcoinppl.cove_core.FeeBumpBroadcast
import org.bitcoinppl.cove_core.feeBumpBroadcast
import org.bitcoinppl.cove.flows.SendFlow.Common.sessionId
import org.bitcoinppl.cove.flows.SendFlow.SendFlowManager
import org.bitcoinppl.cove.flows.SendFlow.SendState
import org.bitcoinppl.cove.views.lockaware.AlertDialog
import org.bitcoinppl.cove_core.AppAlertState
import org.bitcoinppl.cove_core.BitcoinTransaction
import org.bitcoinppl.cove_core.PayjoinStatus
import org.bitcoinppl.cove_core.PayjoinTransactionKind
import org.bitcoinppl.cove_core.Route
import org.bitcoinppl.cove_core.SendConfirmationInput
import org.bitcoinppl.cove_core.SendConfirmationLock
import org.bitcoinppl.cove_core.UnsignedPaymentMode
import org.bitcoinppl.cove_core.WalletManagerAction
import org.bitcoinppl.cove_core.WalletManagerException
import org.bitcoinppl.cove_core.WalletType

// lets the route settle before the hot wallet lock covers it, matching the iOS confirm footer
private const val SEND_CONFIRMATION_LOCK_DELAY_MILLIS = 50L

internal const val SEND_CONFIRM_SUCCESS_MESSAGE_TAG = "sendConfirm.successMessage"

/**
 * The send confirm route: sends the payment and shows its result
 *
 * A Payjoin payment shows its waiting state while the wallet reports this route's session as
 * negotiating, and finishes like any send once that session completes. [dispatchWalletAction]
 * receives the cancel that sends it without Payjoin. Its Payjoin switch, on by default, sends it
 * as a standard payment when turned off
 */
// any failure while finalizing or sending must reach the user as an error instead of crashing the
// screen, and the bindings can also throw for a Rust panic, hence the generic catches; the send
// flow manager only passes through to the screen, which names a picked wallet with it
@Composable
@Suppress("LongMethod", "CyclomaticComplexMethod", "TooGenericExceptionCaught", "LongParameterList")
internal fun SendFlowConfirmRoute(
    app: AppManager,
    walletManager: WalletManager,
    sendFlowManager: SendFlowManager,
    route: SendRoute.Confirm,
    dispatchWalletAction: (WalletManagerAction) -> Unit,
) {
    val details = route.v1.details
    val input = route.v1.input
    val feeBump = route.v1.feeBump
    val unknownError = stringResource(R.string.wallet_send_unknown_error)
    val okText = stringResource(R.string.wallet_send_ok)
    val unableToFinalizeTitle = stringResource(R.string.wallet_send_unable_to_finalize_transaction)
    val unableToFinalizeMessage = stringResource(R.string.wallet_send_unable_to_finalize_transaction_message)
    val successTitle = stringResource(R.string.wallet_send_success)
    val context = LocalContext.current

    val confirmation = rememberSaveable { UUID.randomUUID() }
    val confirmationRoute = remember(route) { Route.Send(route) }
    val entry = LocalLifecycleOwner.current.lifecycle
    val currentVisit = app.currentRoute
    val composition = rememberCoroutineScope()
    val payments = walletManager.paymentAttempts
    val payment = payments.state

    var spedUp by remember { mutableStateOf<FeeBumpBroadcast?>(null) }
    val payjoinIntent =
        ((input as? SendConfirmationInput.Unsigned)?.mode as? UnsignedPaymentMode.Payjoin)?.intent

    // a per-payment choice, saved so a rotation keeps it with its confirmation
    var isPayjoinOn by rememberSaveable { mutableStateOf(true) }

    // switching off negotiation does not cancel an earlier broadcast from this confirmation
    val payjoinSessionId = payjoinIntent?.sessionId

    val completion = payments.completionFor(confirmation, payjoinSessionId)
    val success = completion as? PaymentAttempts.Sent
    var finalizedTransaction by remember { mutableStateOf<BitcoinTransaction?>(null) }

    var sendConfirmationLock by remember { mutableStateOf<SendConfirmationLock?>(null) }

    // statuses of another payment never change this screen
    val ownPayjoinStatus =
        walletManager.payjoinStatus.takeIf {
            completion == null && payjoinSessionId != null && it.sessionId == payjoinSessionId
        }

    // ask hot wallet users to authenticate again before sending
    LaunchedEffect(walletManager) {
        delay(SEND_CONFIRMATION_LOCK_DELAY_MILLIS)
        if (walletManager.walletMetadata?.walletType == WalletType.HOT) {
            sendConfirmationLock = Auth.lockForSendConfirmation()
        }
    }

    PendingSendErrorDialog(walletManager, confirmation)

    // give back only this screen's lock, any other lock still needs authentication
    DisposableEffect(Unit) {
        onDispose {
            sendConfirmationLock?.let(Auth::releaseSendConfirmationLock)
        }
    }

    // a restored broadcast already owns the finalized transaction
    val needsFinalization = input is SendConfirmationInput.SignedPsbt && finalizedTransaction == null && payment == null
    LaunchedEffect(input, needsFinalization) {
        if (input is SendConfirmationInput.SignedPsbt && needsFinalization) {
            val signedPsbt = input.v1
            try {
                finalizedTransaction = walletManager.finalizePsbt(details, signedPsbt)
            } catch (e: WalletManagerException) {
                Log.e("SendFlowContainer", "Unable to finalize signed transaction", e)
                app.alertState =
                    TaggedItem(
                        AppAlertState.General(
                            title = unableToFinalizeTitle,
                            message = unableToFinalizeMessage,
                        ),
                    )
                app.popRoute()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Log.e("SendFlowContainer", "Failed to finalize signed transaction", e)
                app.alertState =
                    TaggedItem(
                        AppAlertState.General(
                            title = unknownError,
                            message = unableToFinalizeMessage,
                        ),
                    )
                app.popRoute()
            }
        }
    }

    LaunchedEffect(success) {
        if (success != null && feeBump != null) {
            val txId = (success as? PaymentAttempts.SignedSent)?.txId ?: details.id()
            spedUp = feeBumpBroadcast(txId, details)
        }
    }

    spedUp?.let {
        SpedUpScreen(app = app, walletManager = walletManager, broadcast = it)
        return
    }

    // show loading while PSBT is being finalized (matches iOS pattern)
    // this prevents user from swiping before finalization completes
    if (needsFinalization) {
        Box(
            modifier = Modifier.fillMaxSize(),
            contentAlignment = Alignment.Center,
        ) {
            CircularProgressIndicator()
        }
        return
    }

    val displayState = when {
        payment is PaymentAttempts.Failed && payment.confirmation == confirmation ->
            SendState.Error(stringResource(payment.messageFor(confirmation)))

        completion is PaymentAttempts.Handled -> SendState.Handled
        payments.pendingFor(confirmation) -> SendState.Sending
        ownPayjoinStatus is PayjoinStatus.Negotiating ||
            ownPayjoinStatus is PayjoinStatus.Settling ||
            ownPayjoinStatus is PayjoinStatus.Broadcasting -> SendState.Sending
        payment is PaymentAttempts.Pending -> SendState.EarlierPaymentPending
        success != null -> SendState.Sent
        else -> SendState.Idle
    }

    SendFlowConfirmScreen(
        app = app,
        walletManager = walletManager,
        sendFlowManager = sendFlowManager,
        details = details,
        feeBump = feeBump,
        sendState = displayState,
        payjoinWaiting = ownPayjoinStatus as? PayjoinStatus.Negotiating,
        onSendWithoutPayjoin = { sessionId ->
            dispatchWalletAction(WalletManagerAction.CancelPayjoin(sessionId))
        },
        onBack = { app.popRoute() },
        payjoinIntent = payjoinIntent,
        isPayjoinOn = isPayjoinOn,
        onPayjoinChange = { isPayjoinOn = it },
        onSwipeToSend = submit@{
            // the outgoing entry can still receive a drag release during its exit animation
            if (!composition.isActive || entry.currentState != Lifecycle.State.RESUMED) return@submit false
            if (app.currentRoute !== currentVisit || !currentVisit.isActiveConfirmation(route)) return@submit false

            if (Auth.isLocked || displayState !is SendState.Idle) return@submit false
            if (walletManager.sendFlowErrorAlert != null || payments.state != null) return@submit false
            if (payjoinSessionId != null && walletManager.payjoinStatus.sessionId == payjoinSessionId) {
                return@submit false
            }

            val host = PaymentAttempts.Host(confirmationRoute, context.findActivity()?.taskId ?: return@submit false)
            when (input) {
                is SendConfirmationInput.Unsigned ->
                    walletManager.sendUnsignedPayment(
                        confirmation,
                        details,
                        if (!isPayjoinOn && payjoinSessionId != null) {
                            UnsignedPaymentMode.StandardForPayjoin(payjoinSessionId)
                        } else {
                            input.mode
                        },
                        host,
                    )
                is SendConfirmationInput.SignedTransaction ->
                    walletManager.sendSignedPayment(confirmation, details, input.v1, host)
                is SendConfirmationInput.SignedPsbt ->
                    walletManager.sendSignedPayment(
                        confirmation,
                        details,
                        finalizedTransaction ?: return@submit false,
                        host,
                    )
            }
        },
    )

    // send results wait for any app lock to clear, so a send that finishes while the
    // app is away never shows its result above the lock screen
    val canShowResult =
        walletManager.sendFlowErrorAlert == null && payment !is PaymentAttempts.Failed && !Auth.isLocked

    if (success != null && feeBump == null && canShowResult) {
        val successMessage = sendSuccessMessage(walletManager, success.payjoin)

        fun dismissSuccess() {
            if (Auth.isLocked) return
            payments.acknowledge(success)
            app.loadAndReset(Route.SelectedWallet(walletManager.id))
        }

        AlertDialog(
            onDismissRequest = ::dismissSuccess,
            title = { Text(successTitle) },
            text = {
                // the alert has its own window, outside the app shell that exposes tags to ui tests
                Text(
                    successMessage,
                    modifier =
                        Modifier
                            .semantics { testTagsAsResourceId = true }
                            .testTag(SEND_CONFIRM_SUCCESS_MESSAGE_TAG),
                )
            },
            confirmButton = {
                TextButton(onClick = ::dismissSuccess) {
                    Text(okText)
                }
            },
        )
    }
}

/**
 * The success alert's message, naming the fees a completed Payjoin payment paid when the wallet
 * knows them
 *
 * [completed] is null for a payment sent without a Payjoin session
 */
@Composable
private fun sendSuccessMessage(
    walletManager: WalletManager,
    completed: PayjoinStatus.Completed?,
): String {
    val feePaid = completed?.feePaid

    return when {
        completed == null -> {
            stringResource(R.string.wallet_send_transaction_sent_successfully)
        }

        // the wallet could not work out the fee, so say only which transaction went out
        feePaid == null -> {
            when (completed.kind) {
                PayjoinTransactionKind.FALLBACK -> stringResource(R.string.payjoin_sent_without)
                PayjoinTransactionKind.PROPOSAL -> stringResource(R.string.wallet_send_transaction_sent_successfully)
            }
        }

        completed.kind == PayjoinTransactionKind.FALLBACK -> {
            stringResource(R.string.payjoin_sent_without_fee, walletManager.amountFmtUnit(feePaid.total))
        }

        feePaid.feeHelp.asSats() == 0UL -> {
            stringResource(R.string.payjoin_sent_with_fee, walletManager.amountFmtUnit(feePaid.total))
        }

        else -> {
            stringResource(
                R.string.payjoin_sent_with_fee_help,
                walletManager.amountFmtUnit(feePaid.total),
                walletManager.amountFmtUnit(feePaid.feeHelp),
            )
        }
    }
}

// the router can rebuild the same destination with fresh UniFFI handles
internal fun Route.isActiveConfirmation(expected: SendRoute.Confirm): Boolean =
    this is Route.Send && v1 is SendRoute.Confirm && (v1 === expected || isEqual(Route.Send(expected)))
