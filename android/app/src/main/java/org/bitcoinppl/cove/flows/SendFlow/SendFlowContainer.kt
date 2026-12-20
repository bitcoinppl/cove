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
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.currentStateAsState
import kotlinx.coroutines.isActive
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import kotlinx.coroutines.CancellationException
import androidx.compose.ui.res.stringResource
import kotlinx.coroutines.launch
import org.bitcoinppl.cove.AppManager
import org.bitcoinppl.cove.Auth
import org.bitcoinppl.cove.QrCodeScanView
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.TaggedItem
import org.bitcoinppl.cove.WalletManager
import org.bitcoinppl.cove.PaymentAttempts
import java.util.UUID
import org.bitcoinppl.cove.shouldShowNoBalanceAlertOnEntry
import org.bitcoinppl.cove.flows.SendFlow.ConfirmScreen.SendFlowConfirmRoute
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

private fun WalletManager.canPresentSendError(state: Lifecycle.State): Boolean =
    state == Lifecycle.State.RESUMED && isOpen && !Auth.isLocked

// the wallet owns the warning across screen changes and activity recreation
@Composable
internal fun PendingSendErrorDialog(manager: WalletManager, confirmation: UUID? = null) {
    // both entries can be composed during a pop, but only the resumed entry owns the dialog
    val entry = LocalLifecycleOwner.current.lifecycle
    val state by entry.currentStateAsState()
    if (!manager.canPresentSendError(state)) return

    val alert = manager.sendFlowErrorAlert
    val failure = manager.paymentAttempts.state as? PaymentAttempts.Failed
    val message = when {
        alert != null -> stringResource(alert.item.messageResource())
        failure != null -> stringResource(failure.messageFor(confirmation))
        else -> return
    }

    val presentation = rememberCoroutineScope()

    fun acknowledge() {
        if (!presentation.isActive || !manager.canPresentSendError(entry.currentState)) return

        if (alert != null) {
            manager.acknowledgeSendError(alert)
        } else if (failure != null && manager.sendFlowErrorAlert == null) {
            manager.paymentAttempts.acknowledge(failure)
        }
    }

    AlertDialog(
        onDismissRequest = ::acknowledge,
        title = { Text(stringResource(R.string.wallet_send_error)) },
        text = { Text(message) },
        confirmButton = {
            TextButton(onClick = ::acknowledge) {
                Text(stringResource(R.string.wallet_send_ok))
            }
        },
    )
}

/** UI state for tracking send transaction progress */
sealed interface SendState {
    data object Idle : SendState

    data object EarlierPaymentPending : SendState

    data object Handled : SendState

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
    val okText = stringResource(R.string.wallet_send_ok)
    val exceedsBalanceMessage = stringResource(R.string.wallet_send_exceeds_available_balance)
    val invalidAddressMessage = stringResource(R.string.wallet_send_address_not_valid)
    val invalidQrCodeTitle = stringResource(R.string.wallet_send_invalid_qr_code_title)
    val invalidQrCodeMessage = stringResource(R.string.wallet_send_invalid_bitcoin_address_qr)

    val showTransferDestinations = {
        presenter.sheetState = TaggedItem(SendFlowPresenter.SheetState.TransferDestination)
    }

    // app.wallets holds only this network and mode, so any other wallet is one to send to
    val otherWalletColors = app.wallets.filter { it.id != walletManager.id }.map { it.color }

    if (sendRoute !is SendRoute.Confirm) PendingSendErrorDialog(walletManager)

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
            SendFlowConfirmRoute(
                app = app,
                walletManager = walletManager,
                sendFlowManager = sendFlowManager,
                route = sendRoute,
                dispatchWalletAction = walletManager::dispatch,
            )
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
