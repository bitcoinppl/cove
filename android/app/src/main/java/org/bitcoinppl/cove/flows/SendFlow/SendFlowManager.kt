package org.bitcoinppl.cove.flows.SendFlow

import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import org.bitcoinppl.cove.RustHandleGuard
import org.bitcoinppl.cove.TaggedItem
import org.bitcoinppl.cove_core.*
import org.bitcoinppl.cove_core.types.*
import java.io.Closeable
import java.util.concurrent.atomic.AtomicBoolean
import org.bitcoinppl.cove.Log

/**
 * send flow manager - manages send transaction flow state
 * ported from iOS SendFlowManager.swift
 */
@Stable
class SendFlowManager internal constructor(
    private val rust: RustSendFlowManager,
    var presenter: SendFlowPresenter,
) : SendFlowManagerReconciler,
    Closeable {
    private val tag = "SendFlowManager"

    // Scope for UI-bound work; reconcile and UI updates run on Main
    private val mainScope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val isClosed = AtomicBoolean(false)
    private val rustGuard =
        RustHandleGuard(
            ownerName = "SendFlowManager",
            handleName = "RustSendFlowManager",
            isClosed = isClosed,
        ) {
            logWarn(it)
        }

    val id: WalletId = rust.walletId()

    /**
     * The unit and field the amount is entered in, which Rust keeps in step with the wallet's
     * display preferences and rewrites the entered text for
     */
    var amountEntryMode by mutableStateOf(rust.amountEntryMode())
        private set

    val isFiatEntry: Boolean
        get() = amountEntryMode.fiatOrBtc == FiatOrBtc.FIAT

    /** The bitcoin unit label for this send, from the same owner as the entered text */
    val unit: String
        get() =
            when (amountEntryMode.unit) {
                BitcoinUnit.BTC -> "btc"
                BitcoinUnit.SAT -> "sats"
            }

    // user input state
    var enteringBtcAmount by mutableStateOf("")
        private set

    var enteringFiatAmount by mutableStateOf("")
        private set

    private var _enteringAddress by mutableStateOf("")

    // validated state
    var address by mutableStateOf<Address?>(null)

    /**
     * the wallet the user picked to pay, while the address is still the one it handed out
     */
    var transferRecipient by mutableStateOf<TransferRecipient?>(null)
        private set

    private var addressOwnership by mutableStateOf<SendFlowAddressOwnership?>(null)

    // which of the user's wallets owns the address being sent to, while the note is still about it;
    // the field's text changes before rust confirms the new address, so the note must match both. a
    // wallet picked from send between wallets shows on its own card, which already names it
    val addressOwnershipMessage: String?
        get() =
            addressOwnership
                ?.takeIf { transferRecipient == null }
                ?.takeIf { it.address == address && it.address.unformatted() == _enteringAddress }
                ?.message

    var amount by mutableStateOf<Amount?>(null)

    var fiatAmount by mutableStateOf<Double?>(null)
        private set

    // fee state
    var feeSelection by mutableStateOf<FeeSelection?>(null)
        private set

    val selectedFeeRate: FeeRateOptionWithTotalFee?
        get() = feeSelection?.selected

    val feeRateOptions: FeeRateOptionsWithTotalFee?
        get() = feeSelection?.options

    var maxSelected by mutableStateOf<Amount?>(null)
        private set

    // presenting strings
    var sendAmountFiat by mutableStateOf("")
        private set

    var sendAmountBtc by mutableStateOf("")
        private set

    var totalSpentInFiat by mutableStateOf("")
        private set

    var totalSpentInBtc by mutableStateOf("")
        private set

    var totalFeeString by mutableStateOf<String?>(null)
        private set

    // debounce task, and the action it will dispatch
    private var debouncedTask: Job? = null
    private var pendingAction: SendFlowManagerAction? = null

    init {
        logDebug("Initializing SendFlowManager for $id")
        enteringFiatAmount = rust.enteringFiatAmount()
        sendAmountFiat = rust.sendAmountFiat()
        sendAmountBtc = rust.sendAmountBtc()
        totalSpentInFiat = rust.totalSpentInFiat()
        totalSpentInBtc = rust.totalSpentInBtc()
        totalFeeString = rust.totalFeeString()

        rust.listenForUpdates(this)
    }

    private fun logDebug(message: String) {
        Log.d(tag, message)
    }

    // the error's toString is the Rust Display text, which leaves out entered text; its generated
    // message and the other alerts' fields can carry it, so they stay out
    private fun alertKind(alert: SendFlowAlertState): String =
        when (alert) {
            is SendFlowAlertState.Error -> "error: ${alert.v1}"
            is SendFlowAlertState.General,
            SendFlowAlertState.UnableToLoadFees,
            SendFlowAlertState.FeeTooHigh,
            SendFlowAlertState.FeeEstimateStillLoading,
            SendFlowAlertState.UnableToReadLockedCoins,
            SendFlowAlertState.BalanceStillLoading,
            -> "general"
            is SendFlowAlertState.Warning -> "warning: ${alert.v1.kind()}"
        }

    private fun logWarn(message: String) {
        Log.w(tag, message)
    }

    private suspend fun <T> withRustSuspend(
        block: suspend RustSendFlowManager.() -> T,
    ): T = rustGuard.withHandleSuspend(rust, block)

    private fun <T> withRustOr(
        defaultValue: T,
        block: RustSendFlowManager.() -> T,
    ): T = rustGuard.withHandleOr(rust, defaultValue, block)

    private suspend fun <T> withRustOrSuspend(
        defaultValue: T,
        block: suspend RustSendFlowManager.() -> T,
    ): T = rustGuard.withHandleOrSuspend(rust, defaultValue, block)

    /**
     * get/set entering address with dispatch
     * only dispatches if value actually changed (matches iOS pattern), since Rust treats every
     * edit as a newer address that drops a wallet pick still on its way
     */
    var enteringAddress: String
        get() = _enteringAddress
        set(value) {
            if (isClosed.get()) return
            if (_enteringAddress == value) return
            _enteringAddress = value
            dispatch(SendFlowManagerAction.NotifyEnteringAddressChanged(value))
        }

    /**
     * update entering BTC amount with debounced dispatch
     * only dispatches if value actually changed (matches iOS pattern)
     */
    fun updateEnteringBtcAmount(value: String) {
        if (isClosed.get()) return
        if (enteringBtcAmount != value) {
            enteringBtcAmount = value
            // the unit is read at the keystroke, not when the debounce fires, so Rust parses an
            // edit the unit changed under in the unit it was typed in, not the new one
            val unit = amountEntryMode.unit
            debouncedDispatch(SendFlowManagerAction.NotifyEnteringBtcAmountChanged(value, unit))
        }
    }

    /**
     * update entering fiat amount with debounced dispatch
     * only dispatches if value actually changed (matches iOS pattern)
     */
    fun updateEnteringFiatAmount(value: String) {
        if (isClosed.get()) return
        if (enteringFiatAmount != value) {
            enteringFiatAmount = value
            debouncedDispatch(SendFlowManagerAction.NotifyEnteringFiatAmountChanged(value))
        }
    }

    /**
     * validate entire send flow
     */
    fun validate(displayAlert: Boolean = false): Boolean {
        if (isClosed.get()) return false
        return validateAmount(displayAlert) && validateAddress(displayAlert)
    }

    suspend fun waitForInit(): Boolean =
        withRustOrSuspend(false) {
            waitForInit()
        }

    fun amountExceedsBalance(): Boolean =
        withRustOr(false) {
            amountExceedsBalance()
        }

    fun currentAmount(): Amount? =
        withRustOr(null) {
            amount()
        }

    fun maxSendMinusFees(): Amount? =
        withRustOr(null) {
            maxSendMinusFees()
        }

    fun maxSendMinusFeesAndSmallUtxo(): Amount? =
        withRustOr(null) {
            maxSendMinusFeesAndSmallUtxo()
        }

    fun sanitizeBtcEnteringAmount(
        oldValue: String,
        newValue: String,
    ): String? =
        withRustOr(null) {
            // in the unit the screen shows, which Rust can move on from before the screen does
            sanitizeBtcEnteringAmount(oldValue, newValue, amountEntryMode.unit)
        }

    fun sanitizeFiatEnteringAmount(
        oldValue: String,
        newValue: String,
    ): String? =
        withRustOr(null) {
            sanitizeFiatEnteringAmount(oldValue, newValue)
        }

    fun validateAddress(displayAlert: Boolean = false): Boolean =
        withRustOr(false) {
            validateAddress(displayAlert)
        }

    fun validateAmount(displayAlert: Boolean = false): Boolean =
        withRustOr(false) {
            validateAmount(displayAlert)
        }

    /** Pay the address or BIP 21 payment request Send opened with, with its amount and Payjoin endpoint */
    fun setPaymentRequest(request: AddressWithNetwork) {
        if (isClosed.get()) return
        dispatch(SendFlowManagerAction.SetPaymentRequest(request))
    }

    /** Pay an address or BIP 21 payment request scanned in the send screen, with its amount and Payjoin endpoint */
    fun setScannedPaymentRequest(request: AddressWithNetwork) {
        if (isClosed.get()) return
        dispatch(SendFlowManagerAction.SetScannedPaymentRequest(request))
    }

    /**
     * the user's other wallets this send can pay directly, for the wallet picker
     */
    fun transferDestinations(): List<TransferDestination> =
        withRustOr(emptyList()) {
            transferDestinations()
        }

    /**
     * fill the address with another wallet's next receive address
     */
    fun selectTransferDestination(walletId: WalletId) {
        dispatch(SendFlowManagerAction.SelectTransferDestination(walletId))
    }

    /**
     * the picked wallet a send to [address] pays, for the Confirm screen
     */
    fun transferRecipientPaying(address: Address): TransferRecipient? =
        withRustOr(null) {
            transferRecipientPaying(address)
        }

    /** Commits the released slider amount and returns the authoritative Rust amount */
    fun commitCoinControlAmount(amount: Amount): Amount {
        cancelDebouncedDispatch()

        return withRustOr(amount) {
            dispatch(SendFlowManagerAction.NotifyCoinControlAmountChanged(amount))
            this.amount()
        }
    }

    fun refreshPresenters() {
        totalSpentInFiat =
            withRustOr(totalSpentInFiat) {
                totalSpentInFiat()
            }
        totalSpentInBtc =
            withRustOr(totalSpentInBtc) {
                totalSpentInBtc()
            }
        totalFeeString =
            withRustOr(totalFeeString) {
                totalFeeString()
            }
        sendAmountBtc =
            withRustOr(sendAmountBtc) {
                sendAmountBtc()
            }
        sendAmountFiat =
            withRustOr(sendAmountFiat) {
                sendAmountFiat()
            }
    }

    fun reconcileAfterLabelImport() {
        dispatch(SendFlowManagerAction.RefreshWalletBalance)
    }

    suspend fun getNewCustomFeeRateWithTotal(
        feeRate: FeeRate,
        feeSpeed: FeeSpeed,
    ): FeeRateOptionWithTotalFee =
        withRustSuspend {
            getCustomFeeOption(feeRate, feeSpeed)
        }

    /** Applies what the user is entering, and the unit and field it is entered in */
    private fun applyEntry(message: SendFlowManagerReconcileMessage) {
        when (message) {
            is SendFlowManagerReconcileMessage.UpdateAmountEntryMode -> {
                // an edit typed before the mode change goes out now, tagged with the unit it was
                // typed in, so Rust commits it instead of dropping it for the new unit
                flushDebouncedDispatch()
                amountEntryMode = message.v1
            }

            is SendFlowManagerReconcileMessage.UpdateEnteringBtcAmount -> enteringBtcAmount = message.v1
            is SendFlowManagerReconcileMessage.UpdateEnteringFiatAmount -> enteringFiatAmount = message.v1
            is SendFlowManagerReconcileMessage.UpdateEnteringAddress -> _enteringAddress = message.v1
            else -> Unit
        }
    }

    private fun showAlert(alert: SendFlowAlertState) {
        logWarn("setAlert: ${alertKind(alert)}")

        val hadSheet = presenter.sheetState != null
        val hadAlert = presenter.alertState != null
        val isDismissingAlert = presenter.isDisappearing

        if (hadSheet || hadAlert || isDismissingAlert) {
            presenter.clearAlert()
            presenter.sheetState = null
            mainScope.launch {
                delay(ALERT_PRESENTATION_DELAY_MS)
                presenter.alertState = TaggedItem(alert)
            }
        } else {
            presenter.alertState = TaggedItem(alert)
        }
    }

    private fun apply(message: SendFlowManagerReconcileMessage) {
        when (message) {
            is SendFlowManagerReconcileMessage.UpdateAmountFiat -> {
                fiatAmount = message.v1
            }

            is SendFlowManagerReconcileMessage.UpdateAmountSats -> {
                refreshPresenters()
                amount = Amount.fromSat(message.v1)
            }

            is SendFlowManagerReconcileMessage.UpdateFeeSelection -> {
                refreshPresenters()
                feeSelection = message.v1
            }

            is SendFlowManagerReconcileMessage.UpdateAddress -> {
                address = message.v1
            }

            is SendFlowManagerReconcileMessage.UpdateTransferRecipient -> {
                transferRecipient = message.v1
            }

            is SendFlowManagerReconcileMessage.UpdateAddressOwnership -> {
                addressOwnership = message.v1
            }

            is SendFlowManagerReconcileMessage.UpdateAmountEntryMode,
            is SendFlowManagerReconcileMessage.UpdateEnteringBtcAmount,
            is SendFlowManagerReconcileMessage.UpdateEnteringFiatAmount,
            is SendFlowManagerReconcileMessage.UpdateEnteringAddress,
            -> {
                applyEntry(message)
            }

            is SendFlowManagerReconcileMessage.UpdateFocusField -> {
                presenter.focusField = message.v1
            }

            is SendFlowManagerReconcileMessage.SetAlert -> {
                showAlert(message.v1)
            }

            is SendFlowManagerReconcileMessage.ClearAlert -> {
                presenter.clearAlert()
            }

            is SendFlowManagerReconcileMessage.SetMaxSelected -> {
                maxSelected = message.v1
            }

            is SendFlowManagerReconcileMessage.UnsetMaxSelected -> {
                maxSelected = null
            }

            is SendFlowManagerReconcileMessage.RefreshPresenters -> {
                refreshPresenters()
            }
        }
    }

    override fun reconcile(message: SendFlowManagerReconcileMessage) {
        // log only the kind: messages carry typed amounts and addresses
        logDebug("reconcile: ${message::class.simpleName}")
        mainScope.launch { apply(message) }
    }

    override fun reconcileMany(messages: List<SendFlowManagerReconcileMessage>) {
        logDebug("reconcile_messages: ${messages.size} messages")
        mainScope.launch { messages.forEach { apply(it) } }
    }

    fun dispatch(action: SendFlowManagerAction) {
        if (isClosed.get()) return

        // log only the kind: actions carry typed or scanned text, which can be a pasted seed
        logDebug("dispatch: ${action::class.simpleName}")
        mainScope.launch {
            withRustOr(Unit) {
                dispatch(action)
            }
        }
    }

    /**
     * dispatch with debouncing for high-frequency updates
     */
    fun debouncedDispatch(
        action: SendFlowManagerAction,
        debounceDelayMs: Long = DEFAULT_DEBOUNCE_MS,
    ) {
        cancelDebouncedDispatch()

        if (debounceDelayMs <= 0) {
            dispatch(action)
            return
        }

        pendingAction = action
        debouncedTask =
            mainScope.launch {
                delay(debounceDelayMs)
                if (!isActive) return@launch
                flushDebouncedDispatch()
            }
    }

    /** Dispatches the pending debounced action now, if there is one */
    private fun flushDebouncedDispatch() {
        val action = pendingAction ?: return
        cancelDebouncedDispatch()
        dispatch(action)
    }

    private fun cancelDebouncedDispatch() {
        debouncedTask?.cancel()
        debouncedTask = null
        pendingAction = null
    }

    override fun close() {
        rustGuard.closeOnce {
            logDebug("Closing SendFlowManager for $id")
            cancelDebouncedDispatch()
            mainScope.cancel()
            rust.close()
        }
    }

    companion object {

        /**
         * delay before showing alert when another modal (sheet/alert) was visible
         *
         * allows previous modal dismiss animation to complete before presenting a new alert
         * material3 bottom sheet dismiss animation ≈ 500ms → extra buffer prevents flicker
         */
        private const val ALERT_PRESENTATION_DELAY_MS = 600L

        /**
         * default debounce for amount input
         * ~60fps target = 16.67ms per frame, 66ms = ~4 frames
         * balances responsiveness vs rust bridge overhead
         */
        private const val DEFAULT_DEBOUNCE_MS = 66L
    }
}
