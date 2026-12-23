package org.bitcoinppl.cove

import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.runtime.snapshots.SnapshotStateMap
import androidx.compose.ui.graphics.Color
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.bitcoinppl.cove.ui.theme.CoveColor
import org.bitcoinppl.cove.utils.toComposeColor
import org.bitcoinppl.cove_core.*
import org.bitcoinppl.cove_core.tapcard.TapSigner
import org.bitcoinppl.cove_core.types.*
import java.io.Closeable
import java.util.UUID
import java.util.concurrent.atomic.AtomicBoolean

private val walletDeletionWarningFallback = UiText.resource(R.string.wallet_delete_warning_backup)
private const val WALLET_MANAGER_CLOSE_RETRY_DELAY_MILLIS = 50L

internal enum class WalletAddressTypeSwitchResult {
    COMMITTED,
    COMMITTED_WITH_RECOVERY_PENDING,
}

internal inline fun <T> walletManagerValueOr(
    defaultValue: T,
    onError: (WalletManagerException) -> Unit,
    block: () -> T,
): T =
    try {
        block()
    } catch (e: WalletManagerException) {
        onError(e)
        defaultValue
    }

internal inline fun <T> walletLabelValueOr(
    defaultValue: T,
    onError: (Exception) -> Unit,
    block: () -> T,
): T =
    try {
        block()
    } catch (e: WalletManagerException) {
        onError(e)
        defaultValue
    } catch (e: LabelManagerException) {
        onError(e)
        defaultValue
    }

internal fun Throwable.isWalletManagerClosing(id: WalletId): Boolean =
    (this as? WalletManagerException.WalletLifecycle)?.v1 ==
        WalletLifecycleFailure.ManagerClosing(id)

internal fun Throwable.isWalletManagerConstructionInProgress(id: WalletId): Boolean =
    (this as? WalletManagerException.WalletLifecycle)?.v1 ==
        WalletLifecycleFailure.ConstructionInProgress(id)

internal fun Throwable.committedAddressTypeSwitchResult(
    requestedType: WalletAddressType,
): WalletAddressTypeSwitchResult? =
    (this as? WalletManagerException.AddressTypeSwitchCommittedWithRecoveryPending)
        ?.takeIf { it.addressType == requestedType }
        ?.let { WalletAddressTypeSwitchResult.COMMITTED_WITH_RECOVERY_PENDING }

private val WalletScanStatus.isActive: Boolean
    get() =
        when (this) {
            WalletScanStatus.Idle -> false
            is WalletScanStatus.Scanning, is WalletScanStatus.ScanningPendingProgress -> true
        }

val WalletLedgerState.initialScanComplete: Boolean
    get() = this is WalletLedgerState.Complete

val WalletLedgerState.initialScanIncomplete: Boolean
    get() = !initialScanComplete

val WalletLedgerState.initialScanActive: Boolean
    get() = this is WalletLedgerState.InitialScanIncomplete && v1 == InitialScanActivity.ACTIVE

/**
 * wallet manager - manages wallet state, balance, transactions
 * ported from iOS WalletManager.swift
 */
@Stable
class WalletManager :
    WalletManagerReconciler,
    Closeable {
    private val tag = "WalletManager"

    private val mainScope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)

    private var payments = PaymentSession(mainScope)
    internal val paymentAttempts: PaymentAttempts get() = payments.attempts
    internal val isOpen: Boolean get() = !isClosed.get()

    internal fun attachPayments(session: PaymentSession) {
        if (payments === session) return

        // recovery deltas may arrive before the cache publishes this manager
        session.warnings.addAll(payments.warnings)
        payments = session
        payjoinUpdates.attach(session.attempts)
        // an empty bootstrap read can predate acceptance by the previous manager
        val attempts = session.attempts
        val start = attempts.state
        if (start is PaymentAttempts.Initiating && start.mode is UnsignedPaymentMode.Payjoin) {
            mainScope.launch {
                snapshotFlow { attempts.state }.first { it !== start }
                if (attempts.detachedPayment != null) loadPayjoinStatus()
            }
        } else if (attempts.detachedPayment != null) {
            loadPayjoinStatus()
        }
    }

    internal fun sendUnsignedPayment(
        confirmation: UUID,
        details: ConfirmDetails,
        mode: UnsignedPaymentMode,
        host: PaymentAttempts.Host,
    ): Boolean {
        val start = PaymentAttempts.Initiating(confirmation, mode)

        return runPayment(start, host) {
            initiatePayment(details, mode)
            paymentAttempts.accepted(start)
        }
    }

    internal fun sendSignedPayment(
        confirmation: UUID,
        details: ConfirmDetails,
        transaction: BitcoinTransaction,
        host: PaymentAttempts.Host,
    ): Boolean {
        val start = PaymentAttempts.Broadcasting(confirmation)

        // keep the signed transaction alive until the wallet receives the broadcast result
        return runPayment(start, host) {
            broadcastTransaction(details, transaction)
            paymentAttempts.broadcasted(start, transaction.txId())
        }
    }

    // a failed binding call must also release the attempt and show its warning
    @Suppress("TooGenericExceptionCaught")
    private fun runPayment(
        start: PaymentAttempts.Starting,
        host: PaymentAttempts.Host,
        send: suspend () -> Unit,
    ): Boolean {
        if (!isOpen || sendFlowErrorAlert != null || paymentAttempts.begin(start, host) == null) return false

        payments.scope.launch {
            try {
                send()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                logError("Unable to send transaction", e)
                val mode = (start as? PaymentAttempts.Initiating)?.mode
                paymentAttempts.rejected(start, e.paymentFailure(mode))
            }
        }

        return true
    }

    // one lane keeps actions reaching Rust in the order the UI sent them, as iOS's serial bridge
    // queue does, so an earlier rename keystroke can't be saved after a later one
    private val dispatchLane = Dispatchers.IO.limitedParallelism(1)
    private val isClosed = AtomicBoolean(false)

    val id: WalletId
    private val rust: RustWalletManager
    private val walletScanStarted = AtomicBoolean(false)

    // observable state
    var walletMetadata by mutableStateOf<WalletMetadata?>(null)
        private set

    var ledgerState by mutableStateOf<WalletLedgerState>(WalletLedgerState.InitialScanIncomplete(InitialScanActivity.IDLE))
        private set

    var loadState by mutableStateOf<WalletLoadState>(WalletLoadState.Loading)
        private set

    var scanStatus by mutableStateOf<WalletScanStatus>(WalletScanStatus.Idle)
        private set

    private var balancePresentationState by mutableStateOf(
        BalancePresentation(
            primaryOpacity = 1.0,
            secondaryOpacity = 0.75,
            pendingOpacity = 0.6,
        ),
    )

    val balancePresentation: BalancePresentation
        get() = balancePresentationState

    var balance by mutableStateOf(Balance.zero())
        private set

    var foundAddresses by mutableStateOf<List<FoundAddress>>(emptyList())
        private set

    var unsignedTransactions by mutableStateOf<List<UnsignedTransaction>>(emptyList())
        private set

    fun hasRecoveryWords(): Boolean =
        walletManagerValueOr(false, { logError("Unable to check for recovery words", it) }) {
            withRustOr(false) {
                hasRecoveryWords()
            }
        }

    fun hasXprvSecret(): Boolean =
        walletManagerValueOr(false, { logError("Unable to check for an xprv secret", it) }) {
            withRustOr(false) {
                hasXprvSecret()
            }
        }

    fun exposeXprv(): String =
        withRust {
            exposeXprv()
        }

    // errors
    private val sendWarnings get() = payments.warnings
    val sendFlowErrorAlert: TaggedItem<SendFlowErrorAlert>? get() = sendWarnings.firstOrNull()

    internal fun acknowledgeSendError(alert: TaggedItem<SendFlowErrorAlert>) {
        if (isOpen && !Auth.isLocked && sendFlowErrorAlert?.id == alert.id) sendWarnings.removeAt(0)
    }

    var errorAlert by mutableStateOf<TaggedItem<WalletErrorAlert>?>(null)
    var labelRefreshFailed by mutableStateOf<TaggedItem<Unit>?>(null)
        private set

    private val payjoinUpdates = PayjoinUpdates(paymentAttempts)
    val payjoinStatus: PayjoinStatus? get() = payjoinUpdates.status

    // cached transaction detail presentations (observable for Compose)
    val transactionDetailsPresentations: SnapshotStateMap<TxId, TransactionDetailsPresentation> =
        mutableStateMapOf()
    val transactionLockStates: SnapshotStateMap<TxId, TransactionLockState> = mutableStateMapOf()

    var receiveAddressState by mutableStateOf<ReceiveAddressState?>(null)
    var receiveAddressPresentation by mutableStateOf(
        ReceiveAddressPresentation(
            copyPolicy = ReceiveAddressCopyPolicy.COPY,
            refreshState = ReceiveAddressRefreshState.IDLE,
        ),
    )
    var receiveAddressIsLoading by mutableStateOf(false)
    var receiveAddressError by mutableStateOf<TaggedItem<Unit>?>(null)

    // scroll position for transaction list (persists across navigation)
    var scrolledTransactionId: String? by mutableStateOf(null)

    // pending scroll ID set when clicking a transaction, transferred to scrolledTransactionId
    // when returning to the wallet screen (avoids scrolling during navigation transition)
    var pendingScrollTransactionId: String? = null

    // computed properties
    val unit: String
        get() =
            when (walletMetadata?.selectedUnit) {
                BitcoinUnit.BTC -> "btc"
                BitcoinUnit.SAT -> "sats"
                else -> "sats"
            }

    val hasTransactions: Boolean
        get() =
            when (val state = loadState) {
                is WalletLoadState.Loading -> false
                is WalletLoadState.Scanning -> state.v1.isNotEmpty()
                is WalletLoadState.Loaded -> state.v1.isNotEmpty()
            }

    val isVerified: Boolean
        get() = walletMetadata?.verified ?: false

    val accentColor: Color
        get() = walletMetadata?.color?.toComposeColor() ?: CoveColor.pastelBlue

    private val requiredWalletMetadata: WalletMetadata
        get() = walletMetadata ?: error("wallet metadata is not initialized")

    private class Bootstrap private constructor(
        private val rust: RustWalletManager,
        private val initialState: WalletInitialState,
    ) : Closeable {
        private val consumed = AtomicBoolean(false)

        fun install(): WalletManager {
            check(consumed.compareAndSet(false, true)) { "Wallet manager bootstrap already consumed" }

            var installed = false
            try {
                return WalletManager(initialState.metadata.id, rust, initialState)
                    .also { installed = true }
            } finally {
                if (!installed) {
                    closeRust()
                }
            }
        }

        override fun close() {
            if (!consumed.compareAndSet(false, true)) return

            closeRust()
        }

        private fun closeRust() {
            rust.close()
        }

        companion object {
            fun create(id: WalletId): Bootstrap {
                val rust = RustWalletManager(id)

                var created = false
                try {
                    return Bootstrap(rust, rust.initialState())
                        .also { created = true }
                } finally {
                    if (!created) {
                        rust.close()
                    }
                }
            }
        }
    }

    // private constructor - use companion factory methods
    private constructor(
        walletId: WalletId,
        rustManager: RustWalletManager,
        initialState: WalletInitialState,
    ) {
        this.id = walletId
        this.rust = rustManager
        this.walletMetadata = initialState.metadata
        this.ledgerState = initialState.ledgerState
        this.loadState = initialState.loadState
        this.scanStatus = initialState.scanStatus
        this.balancePresentationState = initialState.balancePresentation
        this.balance = initialState.balance
        this.unsignedTransactions = initialState.unsignedTransactions

        rustManager.listenForUpdates(this)
        loadPayjoinStatus()
    }

    companion object {
        // create from wallet ID
        operator fun invoke(id: WalletId): WalletManager {
            val bootstrap = Bootstrap.create(id)
            val manager = bootstrap.install()
            Log.d("WalletManager", "Initialized WalletManager for $id")
            return manager
        }

        suspend fun load(
            id: WalletId,
            rustDispatcher: CoroutineDispatcher = Dispatchers.IO,
        ): WalletManager {
            var pendingBootstrap: Bootstrap? = null
            while (pendingBootstrap == null) {
                currentCoroutineContext().ensureActive()
                try {
                    pendingBootstrap =
                        withContext(NonCancellable + rustDispatcher) {
                            val bootstrap = Bootstrap.create(id)
                            Log.d(
                                "WalletManager",
                                "Initialized WalletManager for $id",
                            )

                            bootstrap
                        }
                } catch (e: WalletManagerException) {
                    if (!e.isWalletManagerClosing(id) && !e.isWalletManagerConstructionInProgress(id)) {
                        throw e
                    }

                    delay(WALLET_MANAGER_CLOSE_RETRY_DELAY_MILLIS)
                }
            }
            val bootstrap = checkNotNull(pendingBootstrap)

            var manager: WalletManager? = null
            var loaded = false
            try {
                currentCoroutineContext().ensureActive()

                return withContext(Dispatchers.Main.immediate) {
                    bootstrap.install().also { manager = it }
                }.also { loaded = true }
            } finally {
                if (!loaded) {
                    manager?.close() ?: bootstrap.close()
                }
            }
        }

        // create from TapSigner
        fun fromTapSigner(
            tapSigner: TapSigner,
            deriveInfo: DeriveInfo,
            backup: ByteArray? = null,
            birthday: WalletBirthday? = null,
        ): WalletManager {
            val rust =
                RustWalletManager.tryNewFromTapSigner(
                    tapSigner,
                    deriveInfo,
                    backup,
                    birthday,
                )
            val initialState = rust.initialState()
            Log.d("WalletManager", "Initialized WalletManager from TapSigner")
            return WalletManager(initialState.metadata.id, rust, initialState)
        }

        internal fun previewNew(): WalletManager {
            val rust = RustWalletManager.previewNewWallet()
            val initialState = rust.initialState()
            return WalletManager(initialState.metadata.id, rust, initialState)
        }
    }

    private fun logDebug(message: String) {
        Log.d(tag, message)
    }

    private fun logError(message: String, throwable: Throwable? = null) {
        if (throwable != null) {
            Log.e(tag, message, throwable)
        } else {
            Log.e(tag, message)
        }
    }

    private val rustGuard =
        RustHandleGuard(
            ownerName = "WalletManager",
            handleName = "RustWalletManager",
            isClosed = isClosed,
        ) {
            Log.w(tag, it)
        }

    private fun <T> withRust(
        block: RustWalletManager.() -> T,
    ): T = rustGuard.withHandle(rust, block)

    private fun <T> withRustOr(
        defaultValue: T,
        block: RustWalletManager.() -> T,
    ): T = rustGuard.withHandleOr(rust, defaultValue, block)

    private suspend fun <T> withRustSuspend(
        block: suspend RustWalletManager.() -> T,
    ): T = rustGuard.withHandleSuspend(rust, block)

    suspend fun validateMetadata() {
        withRustSuspend {
            validateMetadata()
        }
    }

    suspend fun forceWalletScan() {
        withRustSuspend {
            forceWalletScan()
        }
    }

    suspend fun startWalletScan() {
        withRustSuspend {
            startWalletScan()
        }
    }

    suspend fun startWalletScanIfNeeded() {
        if (!walletScanStarted.compareAndSet(false, true)) return

        try {
            startWalletScan()
        } catch (e: Exception) {
            walletScanStarted.set(false)
            throw e
        }
    }

    fun setScanning() {
        val currentTxns =
            when (val state = loadState) {
                is WalletLoadState.Loaded -> state.v1
                is WalletLoadState.Scanning -> state.v1
                else -> emptyList()
            }
        loadState = WalletLoadState.Scanning(currentTxns)
    }

    suspend fun firstAddress(): AddressInfo =
        withRustSuspend {
            addressAt(0u)
        }

    internal fun newSendFlowManager(balance: Balance): RustSendFlowManager =
        withRust {
            newSendFlowManager(balance)
        }

    suspend fun newCoinControlManager(): CoinControlManager =
        CoinControlManager(
            withRustSuspend {
                newCoinControlManager()
            },
        )

    /** A manager that speeds up the pending send [txId], for the sheet or popup that opens it to own */
    fun newFeeBumpManager(txId: TxId): FeeBumpManager =
        FeeBumpManager(
            withRust {
                newFeeBumpManager(txId)
            },
            txId,
        )

    suspend fun refreshTransactions() {
        withRustSuspend {
            getTransactions()
        }
    }

    suspend fun forceUpdateHeight(): UInt =
        withRustSuspend {
            forceUpdateHeight()
        }

    fun labelManager(): LabelManager =
        withRust {
            labelManager()
        }

    fun hasLabels(): Boolean =
        walletLabelValueOr(false, { logError("Unable to check for wallet labels", it) }) {
            withRustOr(false) {
                labelManager().use { it.hasLabels() }
            }
        }

    internal suspend fun switchToDifferentWalletAddressType(
        type: WalletAddressType,
    ): WalletAddressTypeSwitchResult =
        try {
            withRustSuspend {
                switchToDifferentWalletAddressType(type)
            }
            WalletAddressTypeSwitchResult.COMMITTED
        } catch (e: WalletManagerException) {
            val result = e.committedAddressTypeSwitchResult(type) ?: throw e
            logError("Wallet address type switched with recovery pending", e)
            result
        }

    suspend fun deleteWallet() {
        withRustSuspend {
            deleteWallet()
        }
    }

    suspend fun retryDeleteWallet(attemptId: ShutdownAttemptId) {
        withRustSuspend {
            retryDeleteWallet(attemptId)
        }
    }

    fun deletionWarningMessage(): UiText =
        walletManagerValueOr(
            walletDeletionWarningFallback,
            { logError("Unable to load the wallet deletion warning", it) },
        ) {
            withRustOr(walletDeletionWarningFallback) {
                when (deletionWarning()) {
                    WalletDeletionWarning.IRREVERSIBLE ->
                        UiText.resource(R.string.wallet_delete_warning_action_cannot_be_undone)
                    WalletDeletionWarning.SAVE_RECOVERY_WORDS ->
                        UiText.resource(R.string.wallet_delete_warning_not_backed_up)
                    WalletDeletionWarning.SAVE_EXTENDED_PRIVATE_KEY ->
                        UiText.resource(R.string.wallet_delete_warning_save_extended_private_key)
                }
            }
        }

    fun requiredDeletionConfirmations(): UByte =
        withRustOr(1u) {
            requiredDeletionConfirmations()
        }

    fun nonDefaultAccountNumber(): UInt? =
        walletManagerValueOr(null, { logError("Unable to load the wallet account number", it) }) {
            withRustOr(null) {
                nonDefaultAccountNumber()
            }
        }

    fun masterFingerprint(): String? =
        withRustOr(null) {
            masterFingerprint()
        }

    suspend fun exportLabelsForQr(density: QrDensity): BbqrAnimation =
        withRustSuspend {
            exportLabelsForQr(density)
        }

    suspend fun exportLabelsForShare(): LabelExportResult =
        withRustSuspend {
            exportLabelsForShare()
        }

    suspend fun exportTransactionsCsv(): TransactionExportResult =
        withRustSuspend {
            exportTransactionsCsv()
        }

    suspend fun exportXpubForQr(density: QrDensity): BbqrAnimation =
        withRustSuspend {
            exportXpubForQr(density)
        }

    suspend fun exportXpubForShare(): XpubExportResult =
        withRustSuspend {
            exportXpubForShare()
        }

    suspend fun setWalletType(walletType: WalletType) {
        withRustSuspend {
            setWalletType(walletType)
        }
    }

    suspend fun markWalletAsVerified() {
        withRustSuspend {
            markWalletAsVerified()
        }
    }

    fun wordValidator(): WordValidator =
        withRust {
            wordValidator()
        }

    fun deleteUnsignedTransaction(txnId: TxId) {
        withRust {
            deleteUnsignedTransaction(txnId)
        }
    }

    suspend fun splitTransactionOutputs(outputs: List<AddressAndAmount>): SplitOutput =
        withRustSuspend {
            splitTransactionOutputs(outputs)
        }

    fun convertAndDisplayFiat(amount: Amount, prices: PriceResponse): String =
        withRustOr("") {
            convertAndDisplayFiat(amount, prices)
        }

    fun feeBumpFiatCost(
        originalFee: Amount,
        newFee: Amount,
        prices: PriceResponse,
    ): FeeBumpFiatCost? =
        withRustOr(null) {
            feeBumpFiatCost(originalFee, newFee, prices)
        }

    suspend fun finalizePsbt(details: ConfirmDetails, psbt: Psbt): BitcoinTransaction =
        withRustSuspend {
            finalizePsbt(details, psbt)
        }

    suspend fun broadcastTransaction(details: ConfirmDetails, transaction: BitcoinTransaction) {
        withRustSuspend {
            broadcastTransaction(details, transaction)
        }
    }

    suspend fun initiatePayment(details: ConfirmDetails, mode: UnsignedPaymentMode) {
        withRustSuspend {
            initiatePayment(details, mode)
        }
    }

    fun displayConfirmationCount(confirmations: UInt): String =
        withRustOr("") {
            displayConfirmationCount(confirmations)
        }

    // metadata is absent until the wallet loads; sats is the unit shown until then
    private val selectedUnit: BitcoinUnit
        get() = walletMetadata?.selectedUnit ?: BitcoinUnit.SAT

    fun amountFmt(amount: Amount): String = amount.fmtString(selectedUnit)

    fun displayAmount(amount: Amount, showUnit: Boolean = true): String {
        return walletDisplayAmount(requiredWalletMetadata, amount, showUnit)
    }

    fun displayAmountPendingFmt(amount: Amount): String? {
        return walletDisplayAmountPendingFmt(requiredWalletMetadata, amount)
    }

    fun displayAmountWithDirection(
        amount: Amount,
        direction: TransactionDirection,
    ): String {
        return walletDisplayAmountWithDirection(requiredWalletMetadata, amount, direction)
    }

    fun displaySentAndReceivedAmount(sentAndReceived: SentAndReceived): String {
        return walletDisplaySentAndReceivedAmount(requiredWalletMetadata, sentAndReceived)
    }

    fun displayFiatAmount(
        amount: Double,
        withSuffix: Boolean = true,
    ): String {
        return walletDisplayFiatAmount(requiredWalletMetadata, amount, withSuffix)
    }

    fun displayFiatAmountPendingFmt(
        amount: Double,
        withSuffix: Boolean = true,
    ): String? {
        return walletDisplayFiatAmountPendingFmt(requiredWalletMetadata, amount, withSuffix)
    }

    fun displayFiatAmountWithDirection(
        amount: Double,
        direction: TransactionDirection,
        withSuffix: Boolean = true,
    ): String {
        return walletDisplayFiatAmountWithDirection(requiredWalletMetadata, amount, direction, withSuffix)
    }

    fun amountInFiatCached(amount: Amount): Double? = walletAmountInFiatCached(amount)

    fun amountFmtUnit(amount: Amount): String = amount.fmtStringWithUnit(selectedUnit)

    suspend fun transactionDetails(txId: TxId): TransactionDetailsPresentation {
        transactionDetailsPresentations[txId]?.let { return it }

        val presentation =
            withRustSuspend {
                transactionDetails(txId)
            }
        transactionDetailsPresentations[txId] = presentation
        return presentation
    }

    suspend fun refreshTransactionDetails(txId: TxId): TransactionDetailsPresentation {
        val presentation =
            withRustSuspend {
                transactionDetails(txId)
            }
        transactionDetailsPresentations[txId] = presentation
        return presentation
    }

    suspend fun transactionLockState(txId: TxId): TransactionLockState {
        val state =
            withRustSuspend {
                transactionLockState(txId)
            }
        transactionLockStates[txId] = state

        return state
    }

    suspend fun toggleTransactionLockState(txId: TxId): TransactionLockState {
        val state =
            withRustSuspend {
                toggleTransactionLockState(txId)
            }
        transactionLockStates[txId] = state
        AppManager.getInstance().reconcileAfterLabelImport(id)

        return state
    }

    suspend fun unlockTransactionOutputs(txId: TxId): TransactionLockState {
        val state =
            withRustSuspend {
                unlockTransactionOutputs(txId)
            }
        transactionLockStates[txId] = state
        AppManager.getInstance().reconcileAfterLabelImport(id)

        return state
    }

    fun clearTransactionLockState(txId: TxId) {
        transactionLockStates.remove(txId)
    }

    fun importLabels(labels: Bip329Labels) {
        labelManager().use { it.importLabels(labels) }
        AppManager.getInstance().reconcileAfterLabelImport(id)
    }

    suspend fun reconcileAfterLabelImportAndWait(): Boolean {
        val cachedTransactionIds = transactionDetailsPresentations.keys.toList()
        val cachedLockStateTransactionIds = transactionLockStates.keys.toList()
        var refreshedDetails = true

        for (txId in cachedTransactionIds) {
            val refreshed =
                runCatchingCancellable(tag, "failed to refresh transaction details after label import") {
                    refreshTransactionDetails(txId)
                }.isSuccess
            if (!refreshed) {
                refreshedDetails = false
            }
        }

        for (txId in cachedLockStateTransactionIds) {
            val refreshed =
                runCatchingCancellable(tag, "failed to refresh transaction lock state after label import") {
                    transactionLockState(txId)
                }.isSuccess
            if (!refreshed) {
                clearTransactionLockState(txId)
            }
        }

        return runCatchingCancellable(tag, "failed to refresh transactions after label import") {
            withRustSuspend {
                getTransactions()
            }
            refreshedDetails
        }.getOrDefault(false)
    }

    fun notifyLabelRefreshFailed() {
        labelRefreshFailed = TaggedItem(Unit)
    }

    fun clearLabelRefreshFailed() {
        labelRefreshFailed = null
    }

    private fun replaceTransactionInLoadState(transaction: Transaction) {
        fun replace(txns: List<Transaction>): List<Transaction> {
            val txId = transaction.txId()
            var replaced = false
            val updated =
                txns.map { current ->
                    if (current.txId() == txId) {
                        replaced = true
                        transaction
                    } else {
                        current
                    }
                }

            return if (replaced) updated else listOf(transaction) + updated
        }

        loadState =
            when (val current = loadState) {
                is WalletLoadState.Loading ->
                    if (ledgerState.initialScanComplete) {
                        WalletLoadState.Loaded(listOf(transaction))
                    } else {
                        WalletLoadState.Scanning(listOf(transaction))
                    }
                is WalletLoadState.Scanning -> WalletLoadState.Scanning(replace(current.v1))
                is WalletLoadState.Loaded -> WalletLoadState.Loaded(replace(current.v1))
            }
    }

    suspend fun updateWalletBalance() {
        val bal =
            withRustSuspend {
                balance()
            }
        withContext(Dispatchers.Main) {
            balance = bal
        }
    }

    private fun apply(message: WalletManagerReconcileMessage) {
        when (message) {
            is WalletManagerReconcileMessage.WalletScanStatusChanged -> {
                scanStatus = message.v1
                balancePresentationState =
                    withRustOr(balancePresentationState) {
                        balancePresentationForState(ledgerState)
                    }
                if (message.v1.isActive) {
                    when (val current = loadState) {
                        is WalletLoadState.Scanning -> Unit
                        is WalletLoadState.Loaded -> loadState = WalletLoadState.Scanning(current.v1)
                        is WalletLoadState.Loading -> loadState = WalletLoadState.Scanning(listOf())
                    }
                } else {
                    when (val current = loadState) {
                        is WalletLoadState.Scanning -> {
                            if (ledgerState.initialScanComplete) {
                                loadState = WalletLoadState.Loaded(current.v1)
                            }
                        }
                        is WalletLoadState.Loaded, is WalletLoadState.Loading -> Unit
                    }
                }
            }

            is WalletManagerReconcileMessage.LedgerStateChanged -> {
                ledgerState = message.v1
                balancePresentationState =
                    withRustOr(balancePresentationState) {
                        balancePresentationForState(message.v1)
                    }
                reconcileLoadStateWithLedgerState()
            }

            is WalletManagerReconcileMessage.AvailableTransactions -> {
                val txns = message.v1
                when (val current = loadState) {
                    is WalletLoadState.Loading -> {
                        loadState = loadStateForTransactions(txns)
                    }
                    is WalletLoadState.Scanning -> {
                        if (txns.size >= current.v1.size) {
                            loadState = loadStateForTransactions(txns)
                        }
                    }
                    is WalletLoadState.Loaded -> {
                        if (txns.size >= current.v1.size) {
                            loadState = loadStateForTransactions(txns)
                        }
                    }
                }
            }

            is WalletManagerReconcileMessage.UpdatedTransactions -> {
                loadState = loadStateForTransactions(message.v1)
            }

            is WalletManagerReconcileMessage.TransactionUpdated -> {
                replaceTransactionInLoadState(message.v1)
            }

            is WalletManagerReconcileMessage.TransactionDetailsUpdated -> {
                transactionDetailsPresentations[message.v1.txId()] = message.v1
            }

            is WalletManagerReconcileMessage.ScanComplete -> {
                loadState = loadStateForTransactions(message.v1)
            }

            is WalletManagerReconcileMessage.WalletBalanceChanged -> {
                balance = message.v1
            }

            is WalletManagerReconcileMessage.UnsignedTransactionsChanged -> {
                unsignedTransactions =
                    runCatching {
                        withRustOr(emptyList()) {
                            getUnsignedTransactions()
                        }
                    }.getOrElse { error ->
                        logError("Unable to refresh unsigned transactions", error)
                        emptyList()
                    }
            }

            is WalletManagerReconcileMessage.WalletMetadataChanged -> {
                walletMetadata = message.v1
            }

            is WalletManagerReconcileMessage.WalletScannerResponse -> {
                // only the kind and count: the response carries each type's first address
                when (val response = message.v1) {
                    is ScannerResponse.FoundAddresses -> {
                        logDebug("walletScannerResponse: FoundAddresses, ${response.v1.size} address types")
                        foundAddresses = response.v1
                    }
                    else -> logDebug("walletScannerResponse: ${response::class.simpleName}")
                }
            }

            is WalletManagerReconcileMessage.NodeConnectionFailed -> {
                logError("Node connection failed")
                errorAlert = TaggedItem(WalletErrorAlert.NODE_CONNECTION_FAILED)
            }

            is WalletManagerReconcileMessage.WalletException -> {
                logError("WalletException: ${message.v1}")
            }

            is WalletManagerReconcileMessage.UnknownError -> {
                logError("Unknown wallet actor error")
            }

            is WalletManagerReconcileMessage.SendFlowException -> {
                sendWarnings.add(TaggedItem(message.v1))
            }

            is WalletManagerReconcileMessage.HotWalletKeyMissing -> {
                AppManager.getInstance().alertState = TaggedItem(AppAlertState.HotWalletKeyMissing(message.v1))
            }

            is WalletManagerReconcileMessage.ReceiveAddressUpdated -> {
                receiveAddressState = message.v1
            }

            is WalletManagerReconcileMessage.ReceiveAddressPresentationUpdated -> {
                receiveAddressPresentation = message.v1
            }

            is WalletManagerReconcileMessage.ReceiveAddressLoadingChanged -> {
                receiveAddressIsLoading = message.v1
            }

            is WalletManagerReconcileMessage.ReceiveAddressError -> {
                receiveAddressError = TaggedItem(Unit)
            }

            is WalletManagerReconcileMessage.ReceiveAddressClosed -> {
                if (receiveAddressState?.requestId == message.v1) {
                    receiveAddressState = null
                    receiveAddressPresentation =
                        ReceiveAddressPresentation(
                            copyPolicy = ReceiveAddressCopyPolicy.COPY,
                            refreshState = ReceiveAddressRefreshState.IDLE,
                        )
                    receiveAddressIsLoading = false
                    receiveAddressError = null
                }
            }

            is WalletManagerReconcileMessage.PayjoinStatusChanged -> {
                payjoinUpdates.update(message.v1)
            }
        }
    }

    override fun reconcile(message: WalletManagerReconcileMessage) {
        mainScope.launch {
            // only the kind: metadata messages carry the user-entered wallet name
            logDebug("reconcile: ${message::class.simpleName}")
            apply(message)
        }
    }

    override fun reconcileMany(messages: List<WalletManagerReconcileMessage>) {
        mainScope.launch {
            logDebug("reconcile_messages: ${messages.size} messages")
            messages.forEach { apply(it) }
        }
    }

    // a session resumed after a relaunch reports no delta until it changes, so the wallet screen
    // needs this first read to show it
    private fun loadPayjoinStatus() {
        mainScope.launch {
            val read = payjoinUpdates.beginRead()
            val status =
                try {
                    rustGuard.withHandleOrSuspend<RustWalletManager, PayjoinStatus?>(rust, null) { payjoinStatus() }
                } catch (e: WalletManagerException) {
                    logError("Unable to read the payjoin status", e)
                    null
                } ?: return@launch

            payjoinUpdates.applyRead(read, status)
        }
    }

    fun dispatch(action: WalletManagerAction) {
        when (action) {
            is WalletManagerAction.OpenReceiveAddress,
            is WalletManagerAction.CreateNewReceiveAddress -> receiveAddressError = null
            else -> Unit
        }

        // only the kind: actions like UpdateName carry user-entered text
        val actionKind = action::class.simpleName
        logDebug("dispatch: $actionKind")

        mainScope.launch(dispatchLane) {
            try {
                withRustOr(Unit) {
                    dispatch(action)
                }
            } catch (e: WalletManagerException) {
                logError("Unable to dispatch wallet action $actionKind", e)
            }
        }
    }

    private fun Transaction.txId(): TxId =
        when (this) {
            is Transaction.Confirmed -> v1.id()
            is Transaction.Unconfirmed -> v1.id()
        }


    private fun reconcileLoadStateWithLedgerState() {
        when (val current = loadState) {
            is WalletLoadState.Scanning -> {
                loadState = loadStateForTransactions(current.v1)
            }
            is WalletLoadState.Loaded -> {
                loadState = loadStateForTransactions(current.v1)
            }
            is WalletLoadState.Loading -> Unit
        }
    }

    private fun loadStateForTransactions(transactions: List<Transaction>): WalletLoadState =
        when {
            scanStatus.isActive -> WalletLoadState.Scanning(transactions)
            ledgerState.initialScanComplete -> WalletLoadState.Loaded(transactions)
            transactions.isEmpty() -> WalletLoadState.Loading
            else -> WalletLoadState.Scanning(transactions)
        }

    override fun close() {
        rustGuard.closeOnce {
            logDebug("Closing WalletManager for $id")
            paymentAttempts.reconcileOrigin { false }
            mainScope.cancel()
            rust.close()
        }
    }
}
