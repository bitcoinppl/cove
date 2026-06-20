package org.bitcoinppl.cove.flows.SendFlow

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import org.bitcoinppl.cove.AppManager
import org.bitcoinppl.cove.TaggedItem
import org.bitcoinppl.cove.UiText
import org.bitcoinppl.cove.WalletManager
import org.bitcoinppl.cove.localizedMessage
import org.bitcoinppl.cove.localizedTitle
import org.bitcoinppl.cove_core.*
import org.bitcoinppl.cove_core.types.*
import java.io.Closeable
import java.util.concurrent.atomic.AtomicBoolean
import org.bitcoinppl.cove.displayMessage

/** send flow presenter - manages UI state for send flow screens */
class SendFlowPresenter(
    val app: AppManager,
    val manager: WalletManager,
) : Closeable {
    // prevents alerts from reappearing during dismissal animations
    private var disappearing by mutableStateOf(false)
    private var disappearingResetJob: Job? = null

    private val mainScope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val isClosed = AtomicBoolean(false)

    var focusField by mutableStateOf<SetAmountFocusField?>(null)
    var sheetState by mutableStateOf<TaggedItem<SheetState>?>(null)
    var alertState by mutableStateOf<TaggedItem<SendFlowAlertState>?>(null)

    val isShowingAlert: Boolean
        get() = alertState != null && !disappearing

    val isDisappearing: Boolean
        get() = disappearing

    var lastWorkingFeeRate by mutableStateOf<Float?>(null)
    var erroredFeeRate by mutableStateOf<Float?>(null)

    /**
     * sheet states for send flow
     */
    sealed class SheetState {
        data object Qr : SheetState()

        data object Fee : SheetState()

        data object CoinControlCustomAmount : SheetState()

        data object TransferDestination : SheetState()

        override fun equals(other: Any?): Boolean {
            if (this === other) return true
            if (other == null) return false
            return this::class == other::class
        }

        override fun hashCode(): Int = this::class.hashCode()
    }

    fun setDisappearing() {
        disappearingResetJob?.cancel()
        disappearing = true
        disappearingResetJob = mainScope.launch {
            delay(500)
            disappearing = false
        }
    }

    fun clearAlert() {
        if (alertState != null) {
            setDisappearing()
        }

        alertState = null
    }

    /**
     * get alert title based on alert state
     */
    fun alertTitle(): UiText =
        when (val state = alertState?.item) {
            is SendFlowAlertState.Error -> errorAlertTitle(state.v1)
            is SendFlowAlertState.General -> state.title
            is SendFlowAlertState.Warning -> state.title
            null -> ""
        }

    private fun errorAlertTitle(error: SendFlowException): String =
        when (error) {
            is SendFlowException.EmptyAddress,
            is SendFlowException.InvalidAddress,
            is SendFlowException.WrongNetwork,
            -> "Invalid Address"

            is SendFlowException.InvalidNumber,
            is SendFlowException.ZeroAmount,
            -> "Invalid Amount"

            is SendFlowException.InsufficientFunds,
            is SendFlowException.NoBalance,
            is SendFlowException.SpendExceedsBalance,
            is SendFlowException.AmountExceedsBalance,
            -> "Insufficient Funds"

            is SendFlowException.FeeRateBelowMinimum -> "Fee Rate Too Low"

            is SendFlowException.SendBelowDustLimit -> "Amount Below Dust Limit"
            is SendFlowException.UnableToGetFeeRate -> "Unable to get fee rate"
            is SendFlowException.UnableToBuildTxn -> "Unable to build transaction"
            is SendFlowException.UnableToGetMaxSend -> "Unable to get max send"
            is SendFlowException.UnableToSaveUnsignedTransaction -> "Unable to Save Unsigned Transaction"
            is SendFlowException.WalletManager ->
                when (error.v1) {
                    is WalletManagerException.LockedOutputsSelected -> "Insufficient Funds"
                    else -> "Error"
                }
            is SendFlowException.UnableToGetFeeDetails -> "Fee Details Error"
        }

    /**
     * get alert message text based on alert state
     */
    fun alertMessage(): UiText =
        when (val state = alertState?.item) {
            is SendFlowAlertState.Error -> errorAlertMessage(state.v1)
            is SendFlowAlertState.General -> state.message
            is SendFlowAlertState.Warning -> state.message
            null -> ""
        }

    private fun errorAlertMessage(error: SendFlowException): String =
        when (error) {
            is SendFlowException.EmptyAddress ->
                "Please enter an address"

            is SendFlowException.InvalidNumber ->
                "Please enter a valid number for the amount to send"

            is SendFlowException.ZeroAmount ->
                "Can't send an empty transaction. Please enter a valid amount"

            is SendFlowException.NoBalance ->
                "You do not have any bitcoin in your wallet. Please add some to send a transaction"

            is SendFlowException.InvalidAddress ->
                "The address ${error.v1} is invalid"

            is SendFlowException.WrongNetwork ->
                "The address ${addressStringSpacedOut(error.address)} is on the wrong network, it is for ${error.validFor}. You are on ${error.current}"

            is SendFlowException.InsufficientFunds ->
                "You do not have enough bitcoin in your wallet to cover the amount plus fees"

            is SendFlowException.SpendExceedsBalance ->
                "The amount plus the network fee is ${error.shortfallSats} sats more than your spendable balance. Lower the amount or the fee."

            is SendFlowException.AmountExceedsBalance ->
                "The amount is ${error.excessSats} sats more than your spendable balance, before the network fee. Lower the amount."

            is SendFlowException.FeeRateBelowMinimum ->
                "The network fee rate must be at least 1 sat/vB"

            is SendFlowException.SendBelowDustLimit ->
                "This amount is below Bitcoin's dust limit for this address type. The network would reject it. Please send a bit more."

            is SendFlowException.UnableToGetFeeRate ->
                "Are you connected to the internet?"

            is SendFlowException.WalletManager ->
                when (error.v1) {
                    is WalletManagerException.LockedOutputsSelected ->
                        "Selected coins include locked coins. Unlock them or choose different coins."
                    else -> error.v1.displayMessage("Wallet Manager Error")
                }

            is SendFlowException.UnableToGetFeeDetails ->
                error.v1

            is SendFlowException.UnableToBuildTxn ->
                error.v1

            is SendFlowException.UnableToGetMaxSend ->
                error.v1

            is SendFlowException.UnableToSaveUnsignedTransaction ->
                error.v1
        }

    /**
     * get alert button action based on error type
     */
    fun alertButtonAction(): (() -> Unit)? =
        when (val state = alertState?.item) {
            is SendFlowAlertState.Error -> errorAlertButtonAction(state.v1)
            is SendFlowAlertState.General,
            is SendFlowAlertState.UnableToLoadFees,
            is SendFlowAlertState.FeeTooHigh,
            is SendFlowAlertState.HighFeeWarning,
            is SendFlowAlertState.UnableToReadLockedCoins,
            is SendFlowAlertState.BalanceStillLoading,
            -> {
                { alertState = null }
            }
            is SendFlowAlertState.Warning -> {
                { alertState = null }
            }
            null -> null
        }

    private fun errorAlertButtonAction(error: SendFlowException): () -> Unit =
        when (error) {
            is SendFlowException.EmptyAddress,
            is SendFlowException.WrongNetwork,
            is SendFlowException.InvalidAddress,
            -> {
                {
                    alertState = null
                    focusField = SetAmountFocusField.ADDRESS
                }
            }

            is SendFlowException.NoBalance -> {
                {
                    alertState = null
                    app.popRoute()
                }
            }

            is SendFlowException.InvalidNumber,
            is SendFlowException.InsufficientFunds,
            is SendFlowException.SpendExceedsBalance,
            is SendFlowException.AmountExceedsBalance,
            is SendFlowException.FeeRateBelowMinimum,
            is SendFlowException.SendBelowDustLimit,
            is SendFlowException.ZeroAmount,
            is SendFlowException.WalletManager,
            is SendFlowException.UnableToGetFeeDetails,
            is SendFlowException.UnableToGetFeeRate,
            is SendFlowException.UnableToBuildTxn,
            is SendFlowException.UnableToSaveUnsignedTransaction,
            is SendFlowException.UnableToGetMaxSend,
            -> {
                {
                    focusField = SetAmountFocusField.AMOUNT
                    alertState = null
                }
            }
        }

    override fun close() {
        if (!isClosed.compareAndSet(false, true)) return
        disappearingResetJob?.cancel()
        disappearingResetJob = null
        mainScope.cancel()
    }
}
