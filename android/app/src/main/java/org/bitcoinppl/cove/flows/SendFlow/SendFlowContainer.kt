package org.bitcoinppl.cove.flows.SendFlow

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
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch
import org.bitcoinppl.cove.AppManager
import org.bitcoinppl.cove.Auth
import org.bitcoinppl.cove.QrCodeScanView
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
import org.bitcoinppl.cove.displayMessage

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
            app.showInitialScanIncompleteAlert()
            app.popRoute()
        } catch (e: WalletManagerException.DatabaseCorruption) {
            Log.e(tag, "wallet database corrupted for ${e.`id`}: ${e.`error`}", e)
            app.alertState =
                TaggedItem(
                    AppAlertState.WalletDatabaseCorrupted(walletId = e.`id`, error = e.`error`),
                )
            app.popRoute()
        } catch (e: WalletManagerException.WalletDoesNotExist) {
            Log.e(tag, "wallet does not exist for SendRoute $walletId", e)
            app.alertState =
                TaggedItem(
                    AppAlertState.General(
                        title = "Wallet Not Found",
                        message = "This wallet is no longer available.",
                    ),
                )
            app.trySelectLatestOrNewWallet()
        } catch (e: WalletManagerException) {
            Log.e(tag, "unable to open wallet for send flow", e)
            app.alertState =
                TaggedItem(
                    AppAlertState.General(
                        title = "Unable to Open Wallet",
                        message = "The wallet could not be opened for sending. Please try again from the wallet screen.",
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
                        title = "Unable to Open Wallet",
                        message = "The wallet could not be opened for sending. Please try again from the wallet screen.",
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
                        message = "Exceeds available balance",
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
                                        message = "Address not valid. Please try again.",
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
                                                        title = "Invalid QR Code",
                                                        message = "Please scan a valid Bitcoin address QR code",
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
            val payjoinEndpoint = sendRoute.v1.payjoinEndpoint

            var sendState by remember { mutableStateOf<SendState>(SendState.Idle) }
            var finalizedTransaction by remember { mutableStateOf<BitcoinTransaction?>(null) }
            var showSuccessAlert by remember { mutableStateOf(false) }
            var showErrorAlert by remember { mutableStateOf(false) }
            val scope = rememberCoroutineScope()

            // asked as the screen opens and before sending at the latest, since after the broadcast
            // nothing is left to replace
            var feeBump by remember(details) { mutableStateOf<FeeBumpCheck>(FeeBumpCheck.Checking) }

            // asks once, keeping the first answer, since one that arrives after the broadcast would
            // find nothing left to replace
            suspend fun checkFeeBump() {
                if (feeBump !is FeeBumpCheck.Checking) return

                val context = walletManager.feeBumpContext(details)
                if (feeBump !is FeeBumpCheck.Checking) return

                feeBump = FeeBumpCheck.Checked(context)
            }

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

            // show success UI on payjoin broadcast; TaggedItem key changes each time so
            // no manual reset is needed even if the user sends multiple payjoin transactions
            LaunchedEffect(walletManager.payjoinTxBroadcast) {
                if (walletManager.payjoinTxBroadcast != null && sendState == SendState.Sending) {
                    sendState = SendState.Sent
                    showSuccessAlert = true
                }
            }

            // payjoin broadcast failure arrives via sendFlowErrorAlert reconcile (not the
            // catch block), so unblock the UI from Sending and show the error alert
            LaunchedEffect(walletManager.sendFlowErrorAlert) {
                if (walletManager.sendFlowErrorAlert != null && sendState == SendState.Sending) {
                    val message =
                        when (val alert = walletManager.sendFlowErrorAlert!!.item) {
                            is SendFlowErrorAlert.SignAndBroadcast -> alert.v1
                            is SendFlowErrorAlert.ConfirmDetails -> alert.v1
                        }
                    sendState = SendState.Error(message)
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
                        app.alertState =
                            TaggedItem(
                                AppAlertState.General(
                                    title = "Unable to finalize transaction",
                                    message = e.displayMessage("Unknown error"),
                                ),
                            )
                        app.popRoute()
                    } catch (e: Exception) {
                        app.alertState =
                            TaggedItem(
                                AppAlertState.General(
                                    title = "Unknown error",
                                    message = e.displayMessage("Unknown error"),
                                ),
                            )
                        app.popRoute()
                    }
                }
            }

            // the screen shows as a plain send until the answer comes, a few milliseconds later,
            // so no send waits behind a spinner
            LaunchedEffect(details) { checkFeeBump() }

            // a fee bump goes on to Sped Up in place, any other send shows the sent alert
            fun sent(txId: TxId) {
                sendState = SendState.Sent
                if (feeBump.context == null) {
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
                feeBump = feeBump.context,
                sendState = sendState,
                onBack = { app.popRoute() },
                onSwipeToSend = {
                    sendState = SendState.Sending
                    scope.launch {
                        // a swipe that beats the check still needs its answer, which the
                        // broadcast would erase
                        checkFeeBump()

                        try {
                            when (input) {
                                is SendConfirmationInput.SignedTransaction -> {
                                    walletManager.broadcastTransaction(input.v1)
                                    sent(input.v1.txId())
                                }
                                is SendConfirmationInput.SignedPsbt -> {
                                    val txnToBroadcast =
                                        finalizedTransaction
                                            ?: error("Unable to finalize transaction")
                                    walletManager.broadcastTransaction(txnToBroadcast)
                                    sent(txnToBroadcast.txId())
                                }
                                SendConfirmationInput.Unsigned -> {
                                    walletManager.initiatePayment(details.psbt(), payjoinEndpoint)
                                    // for payjoin, stay in Sending — PayjoinTxBroadcast reconcile triggers success UI
                                    if (payjoinEndpoint != null) return@launch
                                    sent(details.id())
                                }
                            }
                        } catch (e: WalletManagerException) {
                            sendState = SendState.Error(e.displayMessage("Unknown error"))
                            showErrorAlert = true
                        } catch (e: Exception) {
                            sendState = SendState.Error(e.displayMessage("Unknown error"))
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
                    title = { Text("Success") },
                    text = { Text("Transaction sent successfully!") },
                    confirmButton = {
                        TextButton(
                            onClick = {
                                showSuccessAlert = false
                                app.loadAndReset(Route.SelectedWallet(walletManager.id))
                            },
                        ) {
                            Text("OK")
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
                    title = { Text("Error") },
                    text = {
                        val errorMessage =
                            when (val state = sendState) {
                                is SendState.Error -> state.message
                                else -> "Failed to send transaction"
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
                            Text("OK")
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
            title = { Text(presenter.alertTitle()) },
            text = { Text(presenter.alertMessage()) },
            confirmButton = {
                when (alert) {
                    is SendFlowAlertState.Warning -> {
                        TextButton(
                            onClick = {
                                presenter.setDisappearing()
                                presenter.alertState = null
                                sendFlowManager.dispatch(
                                    SendFlowManagerAction.AcknowledgeWarningAndFinalize(alert.kind),
                                )
                            },
                        ) {
                            Text("Send Anyway")
                        }
                    }
                    else -> {
                        TextButton(
                            onClick = {
                                presenter.setDisappearing()
                                presenter.alertButtonAction()?.invoke()
                            },
                        ) {
                            Text("OK")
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
                        Text("Cancel")
                    }
                }
            },
        )
    }
}

/** Whether a confirm screen's transaction replaces a pending send, which takes a moment to learn */
private sealed interface FeeBumpCheck {
    data object Checking : FeeBumpCheck

    data class Checked(
        val context: FeeBumpConfirmContext?,
    ) : FeeBumpCheck
}

private val FeeBumpCheck.context: FeeBumpConfirmContext?
    get() = (this as? FeeBumpCheck.Checked)?.context
