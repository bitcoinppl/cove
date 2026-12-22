import os
import SwiftUI

extension WeakReconciler: WalletManagerReconciler where Reconciler == WalletManager {}

extension WalletScanStatus {
    var isActive: Bool {
        // internal visibility lets wallet screens share the same active-scan definition
        switch self {
        case .idle:
            false
        case .scanning, .scanningPendingProgress:
            true
        }
    }
}

extension WalletLedgerState {
    var initialScanComplete: Bool {
        if case .complete = self {
            return true
        }

        return false
    }

    var initialScanIncomplete: Bool {
        !initialScanComplete
    }

    var initialScanActive: Bool {
        if case .initialScanIncomplete(.active) = self {
            return true
        }

        return false
    }
}

private struct InitialScanLifecycleChangedHandler: @unchecked Sendable {
    let notify: () -> Void
}

private struct WalletManagerBootstrap {
    let rust: RustWalletManager
    let initialState: WalletInitialState
}

private enum WalletManagerAccessError: LocalizedError {
    case closed

    var errorDescription: String? {
        "Wallet manager is closed"
    }
}

enum WalletAddressTypeSwitchResult: Equatable {
    case committed
    case committedWithRecoveryPending
}

func walletManagerIsClosing(_ error: Error, walletId: WalletId) -> Bool {
    guard case let WalletManagerError.WalletLifecycle(.managerClosing(closingId)) = error else {
        return false
    }

    return closingId == walletId
}

func walletManagerConstructionIsInProgress(_ error: Error, walletId: WalletId) -> Bool {
    guard case let WalletManagerError.WalletLifecycle(
        .constructionInProgress(constructionId)
    ) = error else {
        return false
    }

    return constructionId == walletId
}

func committedAddressTypeSwitchResult(
    _ error: Error,
    requestedType: WalletAddressType
) -> WalletAddressTypeSwitchResult? {
    guard case let WalletManagerError.AddressTypeSwitchCommittedWithRecoveryPending(
        addressType,
        _
    ) = error, addressType == requestedType else {
        return nil
    }

    return .committedWithRecoveryPending
}

enum WalletManagerPreview {
    case only
}

@Observable final class WalletManager: ReconcilingManager, WalletManagerReconciler {
    typealias Message = WalletManagerReconcileMessage
    typealias Action = WalletManagerAction

    private let logger = Log(id: "WalletManager")

    private struct RustState {
        var rust: RustWalletManager? = nil
        var isClosed = false
    }

    let id: WalletId
    @ObservationIgnored
    private let rustState = OSAllocatedUnfairLock(initialState: RustState())
    @ObservationIgnored
    private let initialScanLifecycleChanged =
        OSAllocatedUnfairLock<InitialScanLifecycleChangedHandler?>(initialState: nil)
    @ObservationIgnored
    private var walletScanStarted = false
    @ObservationIgnored
    private weak var delegate: WalletManagerDelegate?

    private var rust: RustWalletManager? {
        rustState.withLock { $0.rust }
    }

    var walletMetadata: WalletMetadata
    var ledgerState: WalletLedgerState
    var loadState: WalletLoadState
    var scanStatus: WalletScanStatus
    var balancePresentation: BalancePresentation
    var balance: Balance = .zero()
    var foundAddresses: [FoundAddress] = []
    var unsignedTransactions: [UnsignedTransaction] = []

    func hasRecoveryWords() -> Bool {
        withRustOr(false) { try $0.hasRecoveryWords() }
    }

    func hasXprvSecret() -> Bool {
        withRustOr(false) { try $0.hasXprvSecret() }
    }

    func switchToDifferentWalletAddressType(
        _ addressType: WalletAddressType
    ) async throws -> WalletAddressTypeSwitchResult {
        do {
            try await withRustAsync {
                try await $0.switchToDifferentWalletAddressType(walletAddressType: addressType)
            }
            return .committed
        } catch {
            guard let result = committedAddressTypeSwitchResult(
                error,
                requestedType: addressType
            ) else {
                throw error
            }

            logger.error("Wallet address type switched with recovery pending: \(error)")
            return result
        }
    }

    var activeIncompleteInitialScan: Bool {
        // ledger activity and scan status arrive as separate reconcile messages
        ledgerState.initialScanActive || (ledgerState.initialScanIncomplete && scanStatus.isActive)
    }

    /// general wallet errors
    var errorAlert: TaggedItem<WalletErrorAlert>? = nil

    /// The cache keeps this queue for the wallet without retaining its manager
    @Observable final class PaymentWarnings {
        fileprivate struct Pending {
            let alert: TaggedItem<PaymentFailure>
            let confirmation: UUID?
        }

        fileprivate var pending: [Pending] = []
    }

    private var warnings = PaymentWarnings()

    /// a new manager can receive recovery deltas before its load wins the cache slot
    func attachPaymentWarnings(_ session: PaymentWarnings) {
        guard session !== warnings else { return }

        session.pending.append(contentsOf: warnings.pending)
        warnings = session
    }

    var sendFlowErrorAlert: TaggedItem<PaymentFailure>? { warnings.pending.first?.alert }

    func isEarlierPayment(on confirmation: UUID?) -> Bool {
        guard let origin = warnings.pending.first?.confirmation else { return false }
        return origin != confirmation
    }

    func reportPaymentFailure(_ failure: PaymentFailure, from confirmation: UUID) {
        warnings.pending.append(.init(alert: TaggedItem(failure), confirmation: confirmation))
    }

    func acknowledgePaymentFailure(_ id: UUID) {
        guard canApplyReconcileMessages, warnings.pending.first?.alert.id == id else { return }
        warnings.pending.removeFirst()
    }

    /// the wallet's payjoin send; each session has its own id, so a new session's status
    /// always differs from the last one's
    private(set) var payjoinStatus: PayjoinStatus?

    /// SwiftUI can combine progress and cleanup into one update, so retain the session that ended
    private(set) var endedPayjoin: TaggedItem<PayjoinSessionId>?

    /// Counts applied `payjoinStatusChanged` deltas, so the initial read never overwrites a newer one
    @ObservationIgnored
    private var payjoinStatusDeltas = 0

    /// cached transaction detail presentations
    var transactionDetailsPresentations: [TxId: TransactionDetailsPresentation] = [:]
    var transactionLockStates: [TxId: TransactionLockState] = [:]

    var receiveAddressState: ReceiveAddressState?
    var receiveAddressPresentation = ReceiveAddressPresentation(
        copyPolicy: .copy,
        refreshState: .idle
    )
    var receiveAddressIsLoading = false
    var receiveAddressError: TaggedItem<Void>?

    /// scroll position for transaction list (persists across navigation)
    var scrolledTransactionId: String?

    private init(
        rust: RustWalletManager,
        initialState: WalletInitialState,
        delegate: WalletManagerDelegate?
    ) {
        self.id = initialState.metadata.id
        self.loadState = initialState.loadState
        self.scanStatus = initialState.scanStatus
        self.ledgerState = initialState.ledgerState
        self.balancePresentation = initialState.balancePresentation
        self.balance = initialState.balance
        self.delegate = delegate
        walletMetadata = initialState.metadata
        unsignedTransactions = initialState.unsignedTransactions

        rustState.withLock { $0.rust = rust }
        rust.listenForUpdates(reconciler: WeakReconciler(self))
        loadPayjoinStatus()
    }

    /// A session resumed after a relaunch reports no delta until it changes, so the wallet screen
    /// needs this first read to show it
    private func loadPayjoinStatus() {
        Task { [weak self] in
            guard let self else { return }
            let deltasBeforeRead = await MainActor.run { self.payjoinStatusDeltas }

            let status: PayjoinStatus
            do {
                status = try await withRustAsync { try await $0.payjoinStatus() }
            } catch {
                logger.error("Unable to read the payjoin status: \(error)")
                return
            }

            await MainActor.run {
                // once a delta arrives, later deltas keep the status current, while the read's
                // answer may predate that delta
                guard self.payjoinStatusDeltas == deltasBeforeRead else { return }
                self.payjoinStatus = status
            }
        }
    }

    convenience init(id: WalletId, delegate: WalletManagerDelegate? = AppManager.shared) throws {
        let rust = try RustWalletManager(id: id)
        let initialState = rust.initialState()

        self.init(rust: rust, initialState: initialState, delegate: delegate)
    }

    @MainActor
    static func load(id: WalletId, delegate: WalletManagerDelegate? = AppManager.shared) async throws -> WalletManager {
        let bootstrap = try await loadBootstrapAfterPreviousManagerCloses(id: id)

        do {
            try Task.checkCancellation()
        } catch {
            throw error
        }

        return WalletManager(
            rust: bootstrap.rust,
            initialState: bootstrap.initialState,
            delegate: delegate
        )
    }

    private static func loadBootstrapAfterPreviousManagerCloses(
        id: WalletId
    ) async throws -> WalletManagerBootstrap {
        while true {
            do {
                return try await Task.detached(priority: .userInitiated) {
                    let rust = try RustWalletManager(id: id)
                    let initialState = rust.initialState()

                    return WalletManagerBootstrap(rust: rust, initialState: initialState)
                }.value
            } catch {
                guard walletManagerIsClosing(error, walletId: id)
                    || walletManagerConstructionIsInProgress(error, walletId: id)
                else { throw error }
                try await Task.sleep(for: .milliseconds(50))
            }
        }
    }

    func close() {
        guard takeRustForClose() != nil else { return }

        setInitialScanLifecycleChanged(nil)
        logger.debug("Closed WalletManager for wallet \(id)")
    }

    func setInitialScanLifecycleChanged(_ notify: (() -> Void)?) {
        initialScanLifecycleChanged.withLock { handler in
            handler = notify.map(InitialScanLifecycleChangedHandler.init(notify:))
        }
    }

    private func notifyInitialScanLifecycleChanged() {
        let handler = initialScanLifecycleChanged.withLock { $0?.notify }
        handler?()
    }

    private func takeRustForClose() -> RustWalletManager? {
        rustState.withLock { state in
            guard !state.isClosed else { return nil }

            state.isClosed = true
            let rust = state.rust
            state.rust = nil
            return rust
        }
    }

    private func requireRust() throws -> RustWalletManager {
        guard let rust else { throw WalletManagerAccessError.closed }
        return rust
    }

    private func withRust<T>(_ body: (RustWalletManager) throws -> T) throws -> T {
        try body(requireRust())
    }

    private func withRustOr<T>(
        _ defaultValue: T,
        _ body: (RustWalletManager) throws -> T
    ) -> T {
        guard let rust else { return defaultValue }
        return (try? body(rust)) ?? defaultValue
    }

    private func withRustAsync<T>(
        _ body: (RustWalletManager) async throws -> T
    ) async throws -> T {
        let rust = try requireRust()
        return try await body(rust)
    }

    var canApplyReconcileMessages: Bool {
        rust != nil
    }

    convenience init(xpub: String, delegate: WalletManagerDelegate? = AppManager.shared) throws {
        let rust = try RustWalletManager.tryNewFromXpub(xpub: xpub)
        let initialState = rust.initialState()

        self.init(rust: rust, initialState: initialState, delegate: delegate)
    }

    convenience init(
        tapSigner: TapSigner,
        deriveInfo: DeriveInfo,
        backup: Data? = nil,
        birthday: WalletBirthday? = nil,
        delegate: WalletManagerDelegate? = AppManager.shared
    ) throws {
        let rust = try RustWalletManager.tryNewFromTapSigner(
            tapSigner: tapSigner,
            deriveInfo: deriveInfo,
            backup: backup,
            birthday: birthday
        )
        let initialState = rust.initialState()

        self.init(rust: rust, initialState: initialState, delegate: delegate)
    }

    var unit: String {
        switch walletMetadata.selectedUnit {
        case .btc: "btc"
        case .sat: "sats"
        }
    }

    var hasTransactions: Bool {
        switch loadState {
        case .loading: false
        case let .scanning(txns): !txns.isEmpty
        case let .loaded(txns): !txns.isEmpty
        }
    }

    var isVerified: Bool {
        walletMetadata.verified
    }

    var accentColor: Color {
        walletMetadata.swiftColor
    }

    func deleteWallet() async throws {
        try await withRustAsync { try await $0.deleteWallet() }
    }

    func retryDeleteWallet(attemptId: ShutdownAttemptId) async throws {
        try await withRustAsync { try await $0.retryDeleteWallet(attemptId: attemptId) }
    }

    func setWalletType(_ walletType: WalletType) async throws {
        try await withRustAsync { try await $0.setWalletType(walletType: walletType) }
    }

    func validateMetadata() async throws {
        try await withRustAsync { try await $0.validateMetadata() }
    }

    func markWalletAsVerified() async throws {
        try await withRustAsync { try await $0.markWalletAsVerified() }
    }

    func forceWalletScan() async {
        _ = try? await withRustAsync { try await $0.forceWalletScan() }
    }

    @MainActor
    func startWalletScanIfNeeded() async throws {
        guard !walletScanStarted else { return }
        walletScanStarted = true

        do {
            try await withRustAsync { try await $0.startWalletScan() }
        } catch {
            walletScanStarted = false
            throw error
        }
    }

    func firstAddress() async throws -> AddressInfo {
        try await withRustAsync { try await $0.addressAt(index: 0) }
    }

    func newCoinControlManager() async throws -> RustCoinControlManager {
        try await withRustAsync { try await $0.newCoinControlManager() }
    }

    /// A manager that speeds up the pending send `txId`, for the screen that opens it to own
    func newFeeBumpManager(txId: TxId) throws -> FeeBumpManager {
        let rust = try withRust { $0.newFeeBumpManager(txId: txId) }
        return FeeBumpManager(rust, txId: txId)
    }

    func newSendFlowManager() throws -> RustSendFlowManager {
        try withRust { try $0.newSendFlowManager(balance: balance) }
    }

    func labelManager() throws -> LabelManager {
        try withRust { $0.labelManager() }
    }

    func refreshTransactions() async throws {
        try await withRustAsync { try await $0.getTransactions() }
    }

    func forceUpdateHeight() async throws {
        _ = try await withRustAsync { try await $0.forceUpdateHeight() }
    }

    func exportLabelsForQr(density: QrDensity) async throws -> BbqrAnimation {
        try await withRustAsync { try await $0.exportLabelsForQr(density: density) }
    }

    func exportLabelsForShare() async throws -> LabelExportResult {
        try await withRustAsync { try await $0.exportLabelsForShare() }
    }

    func exportXpubForQr(density: QrDensity) async throws -> BbqrAnimation {
        try await withRustAsync { try await $0.exportXpubForQr(density: density) }
    }

    func exportXpubForShare() async throws -> XpubExportResult {
        try await withRustAsync { try await $0.exportXpubForShare() }
    }

    func exportTransactionsCsv() async throws -> TransactionExportResult {
        try await withRustAsync { try await $0.exportTransactionsCsv() }
    }

    func deleteUnsignedTransaction(txId: TxId) throws {
        try withRust { try $0.deleteUnsignedTransaction(txId: txId) }
    }

    func deletionWarningMessage() -> String {
        withRustOr(String(localized: "Make sure you have a backup before deleting this wallet.")) {
            try $0.deletionWarning().localizedMessage
        }
    }

    func masterFingerprint() -> String? {
        withRustOr(nil) { $0.masterFingerprint() }
    }

    func nonDefaultAccountNumber() -> UInt32? {
        withRustOr(nil) { try $0.nonDefaultAccountNumber() }
    }

    func requiredDeletionConfirmations() -> UInt8 {
        withRustOr(1) { $0.requiredDeletionConfirmations() }
    }

    func exposeXprv() throws -> String {
        try withRust { try $0.exposeXprv() }
    }

    func convertAndDisplayFiat(amount: Amount, prices: PriceResponse) -> String {
        withRustOr("") { $0.convertAndDisplayFiat(amount: amount, prices: prices) }
    }

    func feeBumpFiatCost(originalFee: Amount, newFee: Amount, prices: PriceResponse) -> FeeBumpFiatCost? {
        withRustOr(nil) { $0.feeBumpFiatCost(originalFee: originalFee, newFee: newFee, prices: prices) }
    }

    func broadcastTransaction(_ transaction: BitcoinTransaction, approved details: ConfirmDetails) async throws {
        try await withRustAsync {
            try await $0.broadcastTransaction(details: details, signedTransaction: transaction)
        }
    }

    func initiatePayment(details: ConfirmDetails, mode: UnsignedPaymentMode) async throws {
        try await withRustAsync {
            try await $0.initiatePayment(details: details, mode: mode)
        }
    }

    func finalizePsbt(_ psbt: Psbt, approved details: ConfirmDetails) async throws -> BitcoinTransaction {
        try await withRustAsync { try await $0.finalizePsbt(details: details, psbt: psbt) }
    }

    func splitTransactionOutputs(
        _ outputs: [AddressAndAmount]
    ) async throws -> SplitOutput {
        try await withRustAsync { try await $0.splitTransactionOutputs(outputs: outputs) }
    }

    func wordValidator() throws -> WordValidator {
        try withRust { try $0.wordValidator() }
    }

    func transactionDetails(for txId: TxId) async throws -> TransactionDetailsPresentation {
        if let presentation = await MainActor.run(
            body: { transactionDetailsPresentations[txId] }
        ) {
            return presentation
        }

        let presentation = try await withRustAsync {
            try await $0.transactionDetails(txId: txId)
        }

        await MainActor.run {
            transactionDetailsPresentations[txId] = presentation
        }

        return presentation
    }

    func refreshTransactionDetails(for txId: TxId) async throws -> TransactionDetailsPresentation {
        let presentation = try await withRustAsync {
            try await $0.transactionDetails(txId: txId)
        }

        await MainActor.run {
            transactionDetailsPresentations[txId] = presentation
        }

        return presentation
    }

    func transactionLockState(for txId: TxId) async throws -> TransactionLockState {
        let state = try await withRustAsync {
            try await $0.transactionLockState(txId: txId)
        }

        await MainActor.run {
            transactionLockStates[txId] = state
        }

        return state
    }

    func toggleTransactionLockState(for txId: TxId) async throws -> TransactionLockState {
        let state = try await withRustAsync {
            try await $0.toggleTransactionLockState(txId: txId)
        }

        await MainActor.run {
            transactionLockStates[txId] = state
        }
        await delegate?.reconcileAfterLabelsChanged(walletId: id)

        return state
    }

    func unlockTransactionOutputs(for txId: TxId) async throws -> TransactionLockState {
        let state = try await withRustAsync {
            try await $0.unlockTransactionOutputs(txId: txId)
        }

        await MainActor.run {
            transactionLockStates[txId] = state
        }
        await delegate?.reconcileAfterLabelsChanged(walletId: id)

        return state
    }

    @MainActor
    func clearTransactionLockState(for txId: TxId) {
        transactionLockStates[txId] = nil
    }

    @MainActor
    func importLabels(labels: Bip329Labels) throws {
        try withRust { try $0.labelManager().import(labels: labels) }
        delegate?.reconcileAfterLabelsChanged(walletId: id)
    }

    @MainActor
    func reconcileAfterLabelsChanged() {
        let cachedTransactionIds = Array(transactionDetailsPresentations.keys)
        let cachedLockStateTransactionIds = Array(transactionLockStates.keys)

        Task {
            for txId in cachedTransactionIds {
                do {
                    _ = try await refreshTransactionDetails(for: txId)
                } catch {
                    logger.error("Failed to refresh transaction details after label change: \(error)")
                }
            }

            for txId in cachedLockStateTransactionIds {
                do {
                    _ = try await transactionLockState(for: txId)
                } catch {
                    logger.error("Failed to refresh transaction lock state after label change: \(error)")
                    await clearTransactionLockState(for: txId)
                }
            }

            _ = try? await withRustAsync { try await $0.getTransactions() }
        }
    }

    private func replaceTransactionInLoadState(_ transaction: CoveCore.Transaction) {
        func replace(in txns: [CoveCore.Transaction]) -> [CoveCore.Transaction] {
            let txId = transaction.id
            var replaced = false
            let updated = txns.map { current in
                guard current.id == txId else { return current }
                replaced = true
                return transaction
            }

            return replaced ? updated : [transaction] + updated
        }

        switch loadState {
        case .loading:
            loadState = ledgerState.initialScanComplete ? .loaded([transaction]) : .scanning([transaction])
        case let .scanning(txns):
            loadState = .scanning(replace(in: txns))
        case let .loaded(txns):
            loadState = .loaded(replace(in: txns))
        }
    }

    func updateWalletBalance() async {
        guard let balance = try? await withRustAsync({ try await $0.balance() }) else { return }

        await MainActor.run {
            self.balance = balance
        }
    }

    func apply(_ message: Message) {
        switch message {
        case .walletScanStatusChanged, .ledgerStateChanged, .scanComplete:
            applyScanLifecycleMessage(message)
        case .availableTransactions, .updatedTransactions, .transactionUpdated,
             .transactionDetailsUpdated:
            applyTransactionMessage(message)
        case .walletBalanceChanged, .unsignedTransactionsChanged, .walletMetadataChanged,
             .walletScannerResponse, .nodeConnectionFailed, .walletError, .unknownError,
             .sendFlowError, .hotWalletKeyMissing, .payjoinStatusChanged:
            applyWalletStateMessage(message)
        case .receiveAddressUpdated, .receiveAddressPresentationUpdated,
             .receiveAddressLoadingChanged, .receiveAddressError, .receiveAddressClosed:
            applyReceiveAddressMessage(message)
        }
    }

    private let rustBridge = DispatchQueue(
        label: "cove.walletmanager.rustbridge", qos: .userInitiated
    )

    private func reconcileLoadStateWithLedgerState() {
        switch loadState {
        case .loading:
            break
        case let .scanning(txns), let .loaded(txns):
            loadState = loadStateForTransactions(txns)
        }
    }

    private func loadStateForTransactions(_ transactions: [CoveCore.Transaction]) -> WalletLoadState {
        if scanStatus.isActive {
            return .scanning(transactions)
        }

        if ledgerState.initialScanComplete {
            return .loaded(transactions)
        }

        if transactions.isEmpty {
            return .loading
        }

        return .scanning(transactions)
    }

    private func recomputeLedgerStateForMetadataChange() {
        ledgerState = if walletMetadata.internal.performedFullScanAt == nil {
            .initialScanIncomplete(scanStatus.isActive ? .active : .idle)
        } else {
            .complete
        }
        balancePresentation = withRustOr(balancePresentation) {
            $0.balancePresentationForState(ledgerState: ledgerState)
        }
        reconcileLoadStateWithLedgerState()
        notifyInitialScanLifecycleChanged()
    }

    /// Logs only the case name and count, since messages carry the user-entered wallet name
    func logReconcile(message: Message) {
        logger.debug("reconcile \(String(describing: message).prefix { $0 != "(" })")
    }

    func logReconcileMany(messages: [Message]) {
        logger.debug("reconcile_messages: \(messages.count) messages")
    }

    func dispatch(action: Action) {
        dispatch(action)
    }

    func dispatch(_ action: Action) {
        if case .openReceiveAddress = action {
            receiveAddressError = nil
        }

        if case .createNewReceiveAddress = action {
            receiveAddressError = nil
        }

        rustBridge.async { [weak self] in
            guard let self else { return }

            // a queued action can reach a closed manager, which drops it, so the case name is
            // logged without its payload, which can hold labels or names
            let actionKind = Mirror(reflecting: action).children.first?.label ?? "\(action)"
            guard let rust = self.rust else {
                self.logger.warn("dropped wallet action \(actionKind): manager closed")
                return
            }

            self.logger.debug("dispatch: \(actionKind)")
            do {
                try rust.dispatch(action: action)
            } catch {
                self.logger.warn("dropped wallet action \(actionKind): \(error.logSummary)")
            }
        }
    }

    /// PREVIEW only
    convenience init(preview _: WalletManagerPreview, _ walletMetadata: WalletMetadata? = nil) {
        let rust =
            if let walletMetadata {
                RustWalletManager.previewNewWalletWithMetadata(metadata: walletMetadata)
            } else {
                RustWalletManager.previewNewWallet()
            }

        let initialState = rust.initialState()

        self.init(rust: rust, initialState: initialState, delegate: nil)
    }

    deinit {
        close()
        logger.debug("WalletManager deinit called for wallet \(id)")
    }
}

extension WalletManager {
    func amountFmt(_ amount: Amount) -> String {
        amount.fmtString(unit: walletMetadata.selectedUnit)
    }

    func displayAmount(_ amount: Amount, showUnit: Bool = true) -> String {
        walletDisplayAmount(metadata: walletMetadata, amount: amount, showUnit: showUnit)
    }

    func displayAmountPendingFmt(_ amount: Amount) -> String? {
        walletDisplayAmountPendingFmt(metadata: walletMetadata, amount: amount)
    }

    func displayAmountWithDirection(
        _ amount: Amount,
        direction: TransactionDirection
    ) -> String {
        walletDisplayAmountWithDirection(metadata: walletMetadata, amount: amount, direction: direction)
    }

    func displaySentAndReceivedAmount(_ sentAndReceived: SentAndReceived) -> String {
        walletDisplaySentAndReceivedAmount(metadata: walletMetadata, sentAndReceived: sentAndReceived)
    }

    func displayFiatAmount(_ amount: Double, withSuffix: Bool = true) -> String {
        walletDisplayFiatAmount(metadata: walletMetadata, amount: amount, withSuffix: withSuffix)
    }

    func displayFiatAmountPendingFmt(
        _ amount: Double,
        withSuffix: Bool = true
    ) -> String? {
        walletDisplayFiatAmountPendingFmt(metadata: walletMetadata, amount: amount, withSuffix: withSuffix)
    }

    func displayFiatAmountWithDirection(
        _ amount: Double,
        direction: TransactionDirection,
        withSuffix: Bool = true
    ) -> String {
        walletDisplayFiatAmountWithDirection(
            metadata: walletMetadata,
            amount: amount,
            direction: direction,
            withSuffix: withSuffix
        )
    }

    func amountInFiatCached(_ amount: Amount) -> Double? {
        walletAmountInFiatCached(amount: amount)
    }

    func displayConfirmationCount(_ confirmations: UInt32) -> String {
        withRustOr(String(confirmations)) {
            $0.displayConfirmationCount(confirmations: confirmations)
        }
    }

    func amountFmtUnit(_ amount: Amount) -> String {
        amount.fmtStringWithUnit(unit: walletMetadata.selectedUnit)
    }
}

extension WalletManager {
    private func applyScanLifecycleMessage(_ message: Message) {
        switch message {
        case let .walletScanStatusChanged(status):
            scanStatus = status
            balancePresentation = withRustOr(balancePresentation) {
                $0.balancePresentationForState(ledgerState: ledgerState)
            }
            if status.isActive {
                switch loadState {
                case .scanning:
                    break
                case let .loaded(transactions):
                    loadState = .scanning(transactions)
                case .loading:
                    loadState = .scanning([])
                }
            } else if case let .scanning(transactions) = loadState,
                      ledgerState.initialScanComplete
            {
                loadState = .loaded(transactions)
            }
            notifyInitialScanLifecycleChanged()

        case let .ledgerStateChanged(ledgerState):
            self.ledgerState = ledgerState
            balancePresentation = withRustOr(balancePresentation) {
                $0.balancePresentationForState(ledgerState: ledgerState)
            }
            reconcileLoadStateWithLedgerState()
            notifyInitialScanLifecycleChanged()

        case let .scanComplete(transactions):
            loadState = loadStateForTransactions(transactions)
            notifyInitialScanLifecycleChanged()

        default:
            preconditionFailure("Expected a wallet scan lifecycle reconcile message")
        }
    }

    private func applyTransactionMessage(_ message: Message) {
        switch message {
        // a cache replay proves nothing about the network, so it must not clear `errorAlert`
        case let .availableTransactions(transactions):
            switch loadState {
            case .loading:
                loadState = loadStateForTransactions(transactions)
            case let .scanning(current) where transactions.count >= current.count:
                loadState = loadStateForTransactions(transactions)
            case .scanning:
                break
            case let .loaded(current) where transactions.count >= current.count:
                loadState = loadStateForTransactions(transactions)
            case .loaded:
                break
            }

        case let .updatedTransactions(transactions):
            loadState = loadStateForTransactions(transactions)

        case let .transactionUpdated(transaction):
            replaceTransactionInLoadState(transaction)

        case let .transactionDetailsUpdated(presentation):
            transactionDetailsPresentations[presentation.txId()] = presentation

        default:
            preconditionFailure("Expected a wallet transaction reconcile message")
        }
    }

    private func applyWalletStateMessage(_ message: Message) {
        switch message {
        case let .walletBalanceChanged(balance):
            withAnimation { self.balance = balance }

        case .unsignedTransactionsChanged:
            do {
                unsignedTransactions = try withRust { try $0.getUnsignedTransactions() }
            } catch {
                logger.error(
                    "Unable to refresh unsigned transactions: \(error.localizedDescription)"
                )
                unsignedTransactions = []
            }

        case let .walletMetadataChanged(metadata):
            withAnimation { walletMetadata = metadata }
            recomputeLedgerStateForMetadataChange()

        case let .walletScannerResponse(scannerResponse):
            // only the kind and count: the response carries each type's first address
            switch scannerResponse {
            case let .foundAddresses(addressTypes):
                logger.debug("walletScannerResponse: foundAddresses, \(addressTypes.count) address types")
                foundAddresses = addressTypes
            case .noneFound:
                logger.debug("walletScannerResponse: noneFound")
            }

        case .nodeConnectionFailed:
            errorAlert = TaggedItem(WalletErrorAlert.nodeConnectionFailed)

        case let .walletError(error):
            logger.error("WalletError \(error)")

        case .unknownError:
            logger.error("Unknown wallet actor error")

        case let .sendFlowError(error):
            warnings.pending.append(.init(alert: TaggedItem(.wallet(error)), confirmation: nil))

        case let .hotWalletKeyMissing(walletId):
            delegate?.showWalletAlert(.hotWalletKeyMissing(walletId: walletId))

        case let .payjoinStatusChanged(status):
            applyPayjoinStatus(status)

        default:
            preconditionFailure("Expected a wallet state reconcile message")
        }
    }

    private func applyPayjoinStatus(_ status: PayjoinStatus) {
        if let session = payjoinStatus?.progressSession, status.endsProgress(for: session) {
            endedPayjoin = TaggedItem(session)
        }

        payjoinStatusDeltas += 1
        payjoinStatus = status
    }

    private func applyReceiveAddressMessage(_ message: Message) {
        switch message {
        case let .receiveAddressUpdated(state):
            receiveAddressState = state

        case let .receiveAddressPresentationUpdated(presentation):
            receiveAddressPresentation = presentation

        case let .receiveAddressLoadingChanged(isLoading):
            receiveAddressIsLoading = isLoading

        case .receiveAddressError:
            receiveAddressError = TaggedItem(())

        case let .receiveAddressClosed(requestId):
            if receiveAddressState?.requestId == requestId {
                receiveAddressState = nil
                receiveAddressPresentation = ReceiveAddressPresentation(
                    copyPolicy: .copy,
                    refreshState: .idle
                )
                receiveAddressIsLoading = false
                receiveAddressError = nil
            }

        default:
            preconditionFailure("Expected a receive address reconcile message")
        }
    }
}

extension WalletLoadState: @retroactive Equatable {
    public static func == (lhs: WalletLoadState, rhs: WalletLoadState) -> Bool {
        lhs.isEqual(other: rhs)
    }
}
