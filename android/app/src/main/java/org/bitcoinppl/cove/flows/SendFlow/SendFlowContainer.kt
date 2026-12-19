package org.bitcoinppl.cove.flows.SendFlow

import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.SnackbarDuration
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import kotlinx.coroutines.CancellationException
import androidx.compose.ui.res.stringResource
import kotlinx.coroutines.launch
import org.bitcoinppl.cove.AppManager
import org.bitcoinppl.cove.Auth
import org.bitcoinppl.cove.QrCodeScanView
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.TaggedItem
import org.bitcoinppl.cove.WalletManager
import org.bitcoinppl.cove.shouldShowNoBalanceAlertOnEntry
import org.bitcoinppl.cove.flows.FeeBumpFlow.SpedUpScreen
import org.bitcoinppl.cove.flows.SendFlow.ConfirmScreen.SendFlowConfirmScreen
import org.bitcoinppl.cove.flows.SendFlow.HardwareScreen.SendFlowHardwareScreen
import org.bitcoinppl.cove.flows.SendFlow.SetAmountScreen.CoinControlSetAmountScreen
import org.bitcoinppl.cove.flows.SendFlow.SetAmountScreen.SendFlowSetAmountScreen
import org.bitcoinppl.cove.flows.SendFlow.SetAmountScreen.TransferDestinationSheet
import org.bitcoinppl.cove.sheets.FeeRateSelectorSheet
import org.bitcoinppl.cove.views.lockaware.AlertDialog
import org.bitcoinppl.cove.views.lockaware.ModalBottomSheet
import org.bitcoinppl.cove_core.*
import org.bitcoinppl.cove_core.AppAlertState
import org.bitcoinppl.cove_core.types.*
import org.bitcoinppl.cove.Log

@StringRes
internal fun Exception.sendFailureResource(): Int =
    when (this) {
        is WalletManagerException.PayjoinRecorded -> R.string.send_blocked_payjoin_recorded
        is WalletManagerException.PayjoinUnresolved -> R.string.send_blocked_payjoin_unresolved
        is WalletManagerException.PayjoinInputsSpent -> R.string.send_blocked_payjoin_inputs_spent
        else -> R.string.wallet_send_failed_to_send_transaction
    }

@StringRes
internal fun SendFlowErrorAlert.messageResource(): Int =
    when (this) {
        SendFlowErrorAlert.SIGN_AND_BROADCAST -> R.string.wallet_send_sign_and_broadcast_failed_message
        SendFlowErrorAlert.RECOVERY_STATE_NOT_SAVED -> R.string.send_recovery_not_saved
        SendFlowErrorAlert.PAYJOIN_CANCELLATION_NOT_SAVED -> R.string.send_payjoin_cancellation_not_saved
        SendFlowErrorAlert.PAYJOIN_UNRESOLVED -> R.string.send_payjoin_unresolved
        SendFlowErrorAlert.PAYJOIN_INPUTS_SPENT -> R.string.send_payjoin_inputs_spent
        SendFlowErrorAlert.BROADCAST_NEEDS_RESTART -> R.string.send_broadcast_needs_restart
        SendFlowErrorAlert.CONFIRM_DETAILS -> R.string.wallet_send_confirm_details_failed_message
    }

/** UI state for tracking send transaction progress */
sealed interface SendState {
    data object Idle : SendState

    data object Sending : SendState

    data object Sent : SendState

    data class Error(
        val message: String,
    ) : SendState
}

/** send flow container - manages WalletManager + SendFlowManager lifecycle */
@Composable
fun SendFlowContainer(
    app: AppManager,
    sendRoute: SendRoute,
    modifier: Modifier = Modifier,
) {
    // extract wallet ID from sendRoute
    val walletId =
        when (sendRoute) {
            is SendRoute.SetAmount -> sendRoute.id
            is SendRoute.CoinControlSetAmount -> sendRoute.id
            is SendRoute.HardwareExport -> sendRoute.id
            is SendRoute.Confirm -> sendRoute.v1.id
        }

    var walletManager by remember(walletId) { mutableStateOf<WalletManager?>(null) }
    var sendFlowManager by remember(walletId) { mutableStateOf<SendFlowManager?>(null) }
    var initCompleted by remember(walletId) { mutableStateOf(false) }
    val tag = "SendFlowContainer"
    val initialScanIncompleteTitle = stringResource(R.string.common_remaining_initial_scan_incomplete_title)
    val initialScanIncompleteMessage = stringResource(R.string.common_remaining_initial_scan_incomplete_message)
    val walletNotFoundTitle = stringResource(R.string.common_remaining_wallet_not_found_title)
    val walletNoLongerAvailableMessage = stringResource(R.string.common_remaining_wallet_no_longer_available_message)
    val unableToOpenWalletTitle = stringResource(R.string.common_remaining_unable_to_open_wallet_title)
    val unableToOpenSendMessage = stringResource(R.string.wallet_send_unable_to_open_wallet_for_sending)
    // initialize managers on appear
    LaunchedEffect(sendRoute) {
        try {
            Log.d(tag, "getting wallet for SendRoute $walletId")

            val wm = app.getWalletManagerLoaded(walletId)
            val presenter = SendFlowPresenter(app, wm)
            val sfm =
                app.getSendFlowManager(wm, presenter, sendRoute) ?: run {
                    Log.d(tag, "send route for $walletId is gone, not starting a send session")
                    return@LaunchedEffect
                }

            // pre-populate address/amount based on route type
            when (sendRoute) {
                is SendRoute.SetAmount -> {
                    sendRoute.address?.let { sfm.updateAddress(it) }
                    sendRoute.amount?.let { sfm.updateAmount(it) }
                }
                is SendRoute.CoinControlSetAmount -> {
                    sfm.dispatch(SendFlowManagerAction.SetCoinControlMode(sendRoute.utxos))
                }
                else -> {}
            }

            // wait for initialization after Rust accepts the send path
            val initSuccess = sfm.waitForInit()
            if (initSuccess) {
                walletManager = wm
                sendFlowManager = sfm
                initCompleted = true
            }
        } catch (e: WalletManagerException.InitialScanIncomplete) {
            Log.e(tag, "initial scan incomplete", e)
            app.showInitialScanIncompleteAlert(initialScanIncompleteTitle, initialScanIncompleteMessage)
            app.popRoute()
        } catch (e: WalletManagerException.DatabaseCorruption) {
            Log.e(tag, "wallet database corrupted for ${e.`id`}", e)
            app.alertState =
                TaggedItem(
                    AppAlertState.WalletDatabaseCorrupted(walletId = e.`id`),
                )
            app.popRoute()
        } catch (e: WalletManagerException.WalletDoesNotExist) {
            Log.e(tag, "wallet does not exist for SendRoute $walletId", e)
            app.alertState =
                TaggedItem(
                    AppAlertState.General(
                        title = walletNotFoundTitle,
                        message = walletNoLongerAvailableMessage,
                    ),
                )
            app.trySelectLatestOrNewWallet()
        } catch (e: WalletManagerException) {
            Log.e(tag, "unable to open wallet for send flow", e)
            app.alertState =
                TaggedItem(
                    AppAlertState.General(
                        title = unableToOpenWalletTitle,
                        message = unableToOpenSendMessage,
                    ),
                )
            app.popRoute()
        } catch (e: CancellationException) {
            // the screen left, such as when another send replaced it, which is no wallet error and
            // must not pop the route now on top
            throw e
        } catch (e: Exception) {
            Log.e(tag, "unable to initialize send flow", e)
            app.alertState =
                TaggedItem(
                    AppAlertState.General(
                        title = unableToOpenWalletTitle,
                        message = unableToOpenSendMessage,
                    ),
                )
            app.popRoute()
        }
    }

    // render
    when {
        walletManager != null && sendFlowManager != null && initCompleted -> {
            val wm = walletManager ?: return
            val sfm = sendFlowManager ?: return
            val presenter = sfm.presenter

            DisposableEffect(presenter) {
                onDispose {
                    presenter.setDisappearing()
                }
            }

            LaunchedEffect(wm, sendRoute) {
                if (
                    shouldShowNoBalanceAlertOnEntry(
                        sendRoute = sendRoute,
                        spendableSats = wm.balance.spendable().asSats(),
                    )
                ) {
                    presenter.alertState = TaggedItem(SendFlowAlertState.Error(SendFlowException.NoBalance()))
                }
            }

            // observe app prices changes and notify send flow manager
            LaunchedEffect(app.prices) {
                app.prices?.let { prices ->
                    sfm.dispatch(SendFlowManagerAction.NotifyPricesChanged(prices))
                }
            }

            // observe focus field changes and notify send flow manager
            var previousFocusField by remember { mutableStateOf(presenter.focusField) }
            LaunchedEffect(presenter.focusField) {
                val currentFocusField = presenter.focusField
                val oldFocusField = previousFocusField
                if (oldFocusField != currentFocusField) {
                    sfm.dispatch(SendFlowManagerAction.NotifyFocusFieldChanged(oldFocusField, currentFocusField))
                }
                previousFocusField = currentFocusField
            }

            // observe auth lock state changes
            LaunchedEffect(Auth.isLocked) {
                if (!Auth.isLocked) {
                    // after unlock, validate and focus appropriate field
                    if (!sfm.validateAmount()) {
                        sfm.dispatch(SendFlowManagerAction.ChangeSetAmountFocusField(SetAmountFocusField.AMOUNT))
                    } else if (!sfm.validateAddress()) {
                        sfm.dispatch(SendFlowManagerAction.ChangeSetAmountFocusField(SetAmountFocusField.ADDRESS))
                    }
                }
            }

            SendFlowRouteToScreen(
                app = app,
                sendRoute = sendRoute,
                walletManager = wm,
                sendFlowManager = sfm,
                presenter = presenter,
                modifier = modifier,
            )
        }
        else -> {
            Box(
                modifier = modifier.fillMaxSize(),
                contentAlignment = Alignment.Center,
            ) {
                CircularProgressIndicator()
            }
        }
    }
}

/**
 * routes SendRoute to appropriate screen
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun SendFlowRouteToScreen(
    app: AppManager,
    sendRoute: SendRoute,
    walletManager: WalletManager,
    sendFlowManager: SendFlowManager,
    presenter: SendFlowPresenter,
    modifier: Modifier = Modifier,
) {
    val unknownError = stringResource(R.string.wallet_send_unknown_error)
    val okText = stringResource(R.string.wallet_send_ok)
    val exceedsBalanceMessage = stringResource(R.string.wallet_send_exceeds_available_balance)
    val invalidAddressMessage = stringResource(R.string.wallet_send_address_not_valid)
    val invalidQrCodeTitle = stringResource(R.string.wallet_send_invalid_qr_code_title)
    val invalidQrCodeMessage = stringResource(R.string.wallet_send_invalid_bitcoin_address_qr)
    val unableToFinalizeTitle = stringResource(R.string.wallet_send_unable_to_finalize_transaction)
    val unableToFinalizeMessage = stringResource(R.string.wallet_send_unable_to_finalize_transaction_message)
    val successTitle = stringResource(R.string.wallet_send_success)
    val sentSuccessfullyMessage = stringResource(R.string.wallet_send_transaction_sent_successfully)
    val errorTitle = stringResource(R.string.wallet_send_error)
    val failedToSendMessage = stringResource(R.string.wallet_send_failed_to_send_transaction)
    val context = LocalContext.current

    val showTransferDestinations = {
        presenter.sheetState = TaggedItem(SendFlowPresenter.SheetState.TransferDestination)
    }

    // app.wallets holds only this network and mode, so any other wallet is one to send to
    val otherWalletColors = app.wallets.filter { it.id != walletManager.id }.map { it.color }

    when (sendRoute) {
        is SendRoute.SetAmount -> {
            val exceedsBalance = sendFlowManager.amountExceedsBalance()
            var previouslyExceeded by remember { mutableStateOf(false) }
            val snackbarHostState = remember { SnackbarHostState() }
            val validationScope = rememberCoroutineScope()

            LaunchedEffect(exceedsBalance) {
                if (exceedsBalance && !previouslyExceeded) {
                    snackbarHostState.showSnackbar(
                        message = exceedsBalanceMessage,
                        duration = SnackbarDuration.Short,
                    )
                }
                previouslyExceeded = exceedsBalance
            }

            SendFlowSetAmountScreen(
                app = app,
                walletManager = walletManager,
                sendFlowManager = sendFlowManager,
                presenter = presenter,
                snackbarHostState = snackbarHostState,
                onBack = { app.popRoute() },
                onNext = {
                    val addressValid = sendFlowManager.validateAddress()
                    val amountValid = sendFlowManager.validateAmount()
                    val hasAddress = sendFlowManager.enteringAddress.isNotEmpty()
                    val hasAmount = (sendFlowManager.currentAmount()?.asSats() ?: 0uL) > 0uL

                    when {
                        !addressValid -> {
                            // only show snackbar if address has content (not just empty)
                            if (hasAddress) {
                                validationScope.launch {
                                    snackbarHostState.showSnackbar(
                                        message = invalidAddressMessage,
                                        duration = SnackbarDuration.Short,
                                    )
                                }
                            }
                            presenter.focusField = SetAmountFocusField.ADDRESS
                        }
                        !amountValid -> {
                            // only alert if amount has content (not just empty/zero), and let rust
                            // explain the failure, such as how far amount plus fee overshoots the balance
                            if (hasAmount) sendFlowManager.validateAmount(displayAlert = true)
                            presenter.focusField = SetAmountFocusField.AMOUNT
                        }
                        else -> {
                            sendFlowManager.dispatch(SendFlowManagerAction.FinalizeAndGoToNextScreen)
                        }
                    }
                },
                onScanQr = {
                    presenter.sheetState = TaggedItem(SendFlowPresenter.SheetState.Qr)
                },
                onChangeSpeed = {
                    presenter.sheetState = TaggedItem(SendFlowPresenter.SheetState.Fee)
                },
                onPickWallet = showTransferDestinations,
                otherWalletColors = otherWalletColors,
            )

            // handle sheets for SendFlowSetAmountScreen
            presenter.sheetState?.let { taggedSheet ->
                when (taggedSheet.item) {
                    is SendFlowPresenter.SheetState.Qr -> {
                        ModalBottomSheet(
                            onDismissRequest = { presenter.sheetState = null },
                            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
                        ) {
                            QrCodeScanView(
                                onScanned = { multiFormat ->
                                    presenter.sheetState = null
                                    when (multiFormat) {
                                        is MultiFormat.Address -> {
                                            val addressWithNetwork = multiFormat.v1
                                            sendFlowManager.enteringAddress = addressWithNetwork.address().unformatted()
                                            // if QR contains an amount (BIP21), set it
                                            addressWithNetwork.amount()?.let { amount ->
                                                sendFlowManager.updateAmount(amount)
                                            }
                                            // focus management: if amount valid clear focus, otherwise focus amount
                                            presenter.focusField =
                                                if (sendFlowManager.validateAmount()) {
                                                    null
                                                } else {
                                                    SetAmountFocusField.AMOUNT
                                                }
                                        }
                                        else -> {
                                            app.alertState =
                                                TaggedItem(
                                                    AppAlertState.General(
                                                        title = invalidQrCodeTitle,
                                                        message = invalidQrCodeMessage,
                                                    ),
                                                )
                                        }
                                    }
                                },
                                onDismiss = { presenter.sheetState = null },
                                app = app,
                            )
                        }
                    }
                    is SendFlowPresenter.SheetState.TransferDestination -> {
                        TransferDestinationSheet(
                            destinations = sendFlowManager.transferDestinations(),
                            onSelect = { walletId ->
                                presenter.sheetState = null
                                presenter.focusField = null
                                sendFlowManager.selectTransferDestination(walletId)
                            },
                            onDismiss = { presenter.sheetState = null },
                        )
                    }
                    is SendFlowPresenter.SheetState.Fee -> {
                        sendFlowManager.feeSelection?.let { feeSelection ->
                                FeeRateSelectorSheet(
                                    app = app,
                                    walletManager = walletManager,
                                    sendFlowManager = sendFlowManager,
                                    presenter = presenter,
                                    feeOptions = feeSelection.options,
                                    selectedOption = feeSelection.selected,
                                    onSelectFee = { newFeeOption ->
                                        sendFlowManager.dispatch(
                                            SendFlowManagerAction.SelectFeeRate(newFeeOption),
                                        )
                                    },
                                    onUpdateFeeOptions = { newOptions ->
                                        sendFlowManager.dispatch(
                                            SendFlowManagerAction.ChangeFeeRateOptions(newOptions),
                                        )
                                    },
                                    onDismiss = { presenter.sheetState = null },
                                )
                        }
                    }
                    else -> {}
                }
            }
        }
        is SendRoute.CoinControlSetAmount -> {
            CoinControlSetAmountScreen(
                onBack = { app.popRoute() },
                onNext = {
                    if (sendFlowManager.validate(displayAlert = true)) {
                        sendFlowManager.dispatch(SendFlowManagerAction.FinalizeAndGoToNextScreen)
                    }
                },
                onScanQr = {
                    presenter.sheetState = TaggedItem(SendFlowPresenter.SheetState.Qr)
                },
                onChangeSpeed = {
                    presenter.sheetState = TaggedItem(SendFlowPresenter.SheetState.Fee)
                },
                onPickWallet = showTransferDestinations,
                otherWalletColors = otherWalletColors,
                onToggleBalanceVisibility = {
                    walletManager.dispatch(WalletManagerAction.ToggleSensitiveVisibility)
                },
                onAmountTap = {
                    presenter.sheetState = TaggedItem(SendFlowPresenter.SheetState.CoinControlCustomAmount)
                },
                onUtxoDetailsClick = {
                    presenter.sheetState = TaggedItem(SendFlowPresenter.SheetState.CoinControlCustomAmount)
                },
                isBalanceHidden = !(walletManager.walletMetadata?.sensitiveVisible ?: true),
                balanceAmount = walletManager.amountFmt(walletManager.balance.spendable()),
                balanceDenomination = walletManager.unit,
                sendingAmount = sendFlowManager.sendAmountBtc,
                sendingDenomination = sendFlowManager.unit,
                dollarEquivalentText = sendFlowManager.sendAmountFiat,
                initialAddress = sendFlowManager.enteringAddress,
                feeEta =
                    sendFlowManager.selectedFeeRate?.let {
                        when (it.feeSpeed()) {
                            is FeeSpeed.Slow -> "~1 hour"
                            is FeeSpeed.Medium -> "~30 minutes"
                            is FeeSpeed.Fast -> "~10 minutes"
                            is FeeSpeed.Custom -> "Custom"
                        }
                    } ?: "~30 minutes",
                feeAmount = sendFlowManager.totalFeeString,
                totalSpendingCrypto = sendFlowManager.totalSpentInBtc,
                totalSpendingFiat = sendFlowManager.totalSpentInFiat,
                utxoCount = sendRoute.utxos.size,
                utxos = sendRoute.utxos,
                app = app,
                sendFlowManager = sendFlowManager,
                walletManager = walletManager,
                presenter = presenter,
                onAddressChanged = { newAddress ->
                    sendFlowManager.enteringAddress = newAddress
                },
                onAddressDone = { presenter.focusField = null },
            )
        }
        is SendRoute.Confirm -> {
            val details = sendRoute.v1.details
            val input = sendRoute.v1.input
            val payjoinSessionId =
                ((input as? SendConfirmationInput.Unsigned)?.mode as? UnsignedPaymentMode.Payjoin)
                    ?.intent
                    ?.sessionId

            // the pending send this transaction replaces when it is a fee bump, which the route
            // carries so the screen shows Speed Up from its first frame
            val feeBump = sendRoute.v1.feeBump

            var sendState by remember { mutableStateOf<SendState>(SendState.Idle) }
            var finalizedTransaction by remember { mutableStateOf<BitcoinTransaction?>(null) }
            var showSuccessAlert by remember { mutableStateOf(false) }
            var showErrorAlert by remember { mutableStateOf(false) }
            val scope = rememberCoroutineScope()

            // a fee bump's replacement once broadcast, which this screen then shows as Sped Up
            var spedUp by remember { mutableStateOf<FeeBumpBroadcast?>(null) }

            var sendConfirmationLock by remember { mutableStateOf<SendConfirmationLock?>(null) }

            // ask hot wallet users to authenticate again before sending
            LaunchedEffect(walletManager) {
                kotlinx.coroutines.delay(50)
                if (walletManager.walletMetadata?.walletType == WalletType.HOT) {
                    sendConfirmationLock = Auth.lockForSendConfirmation()
                }
            }

            // show success UI once this screen's own payjoin session completes
            LaunchedEffect(walletManager.payjoinStatus) {
                val status = walletManager.payjoinStatus
                if (status is PayjoinStatus.Completed &&
                    status.sessionId == payjoinSessionId &&
                    sendState == SendState.Sending
                ) {
                    sendState = SendState.Sent
                    showSuccessAlert = true
                }
            }

            // payjoin broadcast failure arrives via sendFlowErrorAlert reconcile (not the
            // catch block), so unblock the UI from Sending and show the error alert
            val alert = walletManager.sendFlowErrorAlert
            val alertMessage = alert?.let { stringResource(it.item.messageResource()) }

            LaunchedEffect(alert) {
                if (alertMessage != null && sendState == SendState.Sending) {
                    sendState = SendState.Error(alertMessage)
                    showErrorAlert = true
                }
            }

            // give back only this screen's lock, any other lock still needs authentication
            DisposableEffect(Unit) {
                onDispose {
                    sendConfirmationLock?.let(Auth::releaseSendConfirmationLock)
                }
            }

            // finalize signed PSBT from TapSigner
            LaunchedEffect(input) {
                val signedPsbt = (input as? SendConfirmationInput.SignedPsbt)?.v1
                if (signedPsbt != null && finalizedTransaction == null) {
                    try {
                        finalizedTransaction = walletManager.finalizePsbt(signedPsbt)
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

            // a fee bump goes on to Sped Up in place, any other send shows the sent alert
            fun sent(txId: TxId) {
                sendState = SendState.Sent
                if (feeBump == null) {
                    showSuccessAlert = true
                    return
                }

                spedUp = feeBumpBroadcast(txId, details)
            }

            spedUp?.let {
                SpedUpScreen(app = app, walletManager = walletManager, broadcast = it)
                return@SendFlowRouteToScreen
            }

            // show loading while PSBT is being finalized (matches iOS pattern)
            // this prevents user from swiping before finalization completes
            val needsFinalization =
                input is SendConfirmationInput.SignedPsbt && finalizedTransaction == null
            if (needsFinalization) {
                Box(
                    modifier = Modifier.fillMaxSize(),
                    contentAlignment = Alignment.Center,
                ) {
                    CircularProgressIndicator()
                }
                return@SendFlowRouteToScreen
            }

            SendFlowConfirmScreen(
                app = app,
                walletManager = walletManager,
                sendFlowManager = sendFlowManager,
                details = details,
                feeBump = feeBump,
                sendState = sendState,
                onBack = { app.popRoute() },
                onSwipeToSend = {
                    sendState = SendState.Sending
                    scope.launch {
                        try {
                            when (input) {
                                is SendConfirmationInput.SignedTransaction -> {
                                    walletManager.broadcastTransaction(input.v1)
                                    sent(input.v1.txId())
                                }
                                is SendConfirmationInput.SignedPsbt -> {
                                    val txnToBroadcast = finalizedTransaction ?: error(unableToFinalizeMessage)
                                    walletManager.broadcastTransaction(txnToBroadcast)
                                    sent(txnToBroadcast.txId())
                                }
                                is SendConfirmationInput.Unsigned -> {
                                    walletManager.initiatePayment(details.psbt(), input.mode)
                                    // for payjoin, stay in Sending until its session completes
                                    if (input.mode is UnsignedPaymentMode.Payjoin) return@launch
                                    sent(details.id())
                                }
                            }
                        } catch (e: Exception) {
                            Log.e("SendFlowContainer", "Unable to send transaction", e)
                            sendState = SendState.Error(context.getString(e.sendFailureResource()))
                            showErrorAlert = true
                        }
                    }
                },
            )

            // send results wait for any app lock to clear, so a send that finishes while the
            // app is away never shows its result above the lock screen
            if (showSuccessAlert && !Auth.isLocked) {
                AlertDialog(
                    onDismissRequest = {
                        showSuccessAlert = false
                        app.loadAndReset(Route.SelectedWallet(walletManager.id))
                    },
                    title = { Text(successTitle) },
                    text = { Text(sentSuccessfullyMessage) },
                    confirmButton = {
                        TextButton(
                            onClick = {
                                showSuccessAlert = false
                                app.loadAndReset(Route.SelectedWallet(walletManager.id))
                            },
                        ) {
                            Text(okText)
                        }
                    },
                )
            }

            if (showErrorAlert && !Auth.isLocked) {
                AlertDialog(
                    onDismissRequest = {
                        showErrorAlert = false
                        sendState = SendState.Idle
                    },
                    title = { Text(errorTitle) },
                    text = {
                        val errorMessage =
                            when (val state = sendState) {
                                is SendState.Error -> state.message
                                else -> failedToSendMessage
                            }
                        Text(errorMessage)
                    },
                    confirmButton = {
                        TextButton(
                            onClick = {
                                showErrorAlert = false
                                sendState = SendState.Idle
                            },
                        ) {
                            Text(okText)
                        }
                    },
                )
            }
        }
        is SendRoute.HardwareExport -> {
            SendFlowHardwareScreen(
                app = app,
                walletManager = walletManager,
                details = sendRoute.details,
                modifier = modifier,
            )
        }
    }

    // validation alert dialog (shown across all send routes)
    if (presenter.isShowingAlert) {
        val alert = presenter.alertState?.item

        AlertDialog(
            onDismissRequest = {
                presenter.setDisappearing()
                presenter.alertState = null
            },
            title = { Text(presenter.alertTitle().asString()) },
            text = { Text(presenter.alertMessage().asString()) },
            confirmButton = {
                when (alert) {
                    is SendFlowAlertState.Warning -> {
                        TextButton(
                            onClick = {
                                presenter.setDisappearing()
                                presenter.alertState = null
                                sendFlowManager.dispatch(
                                    SendFlowManagerAction.AcknowledgeWarningAndFinalize(alert.v1.kind()),
                                )
                            },
                        ) {
                            Text(stringResource(R.string.send_anyway))
                        }
                    }
                    else -> {
                        TextButton(
                            onClick = {
                                presenter.setDisappearing()
                                presenter.alertButtonAction()?.invoke()
                            },
                        ) {
                            Text(okText)
                        }
                    }
                }
            },
            dismissButton = {
                if (alert is SendFlowAlertState.Warning) {
                    TextButton(
                        onClick = {
                            presenter.setDisappearing()
                            presenter.alertState = null
                        },
                    ) {
                        Text(stringResource(R.string.action_cancel))
                    }
                }
            },
        )
    }
}
