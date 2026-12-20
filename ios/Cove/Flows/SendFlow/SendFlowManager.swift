//
//  SendFlowManager.swift
//  Cove
//
//  Created by Praveen Perera on 4/24/25.
//

import Foundation
import os
import SwiftUI

extension WeakReconciler: SendFlowManagerReconciler where Reconciler == SendFlowManager {}

protocol SendFlowRustManaging: AnyObject, Sendable {
    func walletId() -> WalletId
    func amountEntryMode() -> SendFlowAmountEntryMode
    func enteringFiatAmount() -> String
    func sendAmountFiat() -> String
    func sendAmountBtc() -> String
    func totalSpentInFiat() -> String
    func totalSpentInBtc() -> String
    func totalFeeString() -> String?
    func listenForUpdates(reconciler: SendFlowManagerReconciler)
    func validateAddress(displayAlert: Bool) -> Bool
    func validateAmount(displayAlert: Bool) -> Bool
    func checkPrefilledAmount() -> Bool
    func getCustomFeeOption(
        feeRate: FeeRate,
        feeSpeed: FeeSpeed
    ) async throws -> FeeRateOptionWithTotalFee
    func waitForInit() async -> Bool
    func amountExceedsBalance() -> Bool
    func sanitizeBtcEnteringAmount(oldValue: String, newValue: String, unit: BitcoinUnit) -> String?
    func sanitizeFiatEnteringAmount(oldValue: String, newValue: String) -> String?
    func utxos() -> [Utxo]?
    func maxSendMinusFees() -> Amount?
    func maxSendMinusFeesAndSmallUtxo() -> Amount?
    func amount() -> Amount
    func transferDestinations() -> [TransferDestination]
    func transferRecipientPaying(address: Address) -> TransferRecipient?
    func dispatch(action: SendFlowManagerAction)
}

extension RustSendFlowManager: SendFlowRustManaging {}

private enum SendFlowManagerAccessError: LocalizedError {
    case closed

    var errorDescription: String? {
        "Send flow manager is closed"
    }
}

@Observable final class SendFlowManager: ReconcilingManager, SendFlowManagerReconciler {
    typealias Message = SendFlowManagerReconcileMessage
    typealias Action = SendFlowManagerAction

    private struct RustState {
        var rust: SendFlowRustManaging? = nil
        var debouncedTask: Task<Void, Never>? = nil
        var delayedAlertWorkItem: DispatchWorkItem? = nil
        var isClosed = false
    }

    private let logger = Log(id: "SendFlowManager")
    @ObservationIgnored
    private let rustState = OSAllocatedUnfairLock(initialState: RustState())
    @ObservationIgnored
    private let rustBridge = DispatchQueue(
        label: "cove.SendFlowManager.rustbridge", qos: .userInitiated
    )

    @ObservationIgnored
    let id: WalletId

    private var rust: SendFlowRustManaging? {
        rustState.withLock { $0.rust }
    }

    /// The unit and field the amount is entered in, which Rust keeps in step with the wallet's
    /// display preferences and rewrites the entered text for
    var amountEntryMode: SendFlowAmountEntryMode

    /// The bitcoin unit label for this send, from the same owner as the entered text
    var unit: String {
        switch amountEntryMode.unit {
        case .btc: "btc"
        case .sat: "sats"
        }
    }

    var enteringBtcAmount: String = ""
    var enteringFiatAmount: String = ""
    private var _enteringAddress: String = ""

    var address: Address? = nil

    /// The wallet the user picked to pay, while the address is still the one it handed out
    var transferRecipient: TransferRecipient? = nil

    private var addressOwnership: SendFlowAddressOwnership? = nil
    var amount: Amount? = nil
    var fiatAmount: Double? = nil

    var presenter: SendFlowPresenter
    var feeSelection: FeeSelection? = nil
    var selectedFeeRate: FeeRateOptionWithTotalFee? {
        feeSelection?.selected
    }

    var feeRateOptions: FeeRateOptionsWithTotalFee? {
        feeSelection?.options
    }

    var maxSelected: Amount? = nil

    // presenting
    var sendAmountFiat: String = ""
    var sendAmountBtc: String = ""

    var totalSpentInFiat: String = ""
    var totalSpentInBtc: String = ""
    var totalFeeString: String? = nil

    /// Which of the user's wallets owns the address being sent to, while the note is still about it
    ///
    /// The field's text changes before Rust confirms the new address, so the note must match both.
    /// A wallet picked from Send between wallets shows on its own card, which already names it
    var addressOwnershipMessage: String? {
        guard transferRecipient == nil,
              let addressOwnership,
              addressOwnership.address == address,
              addressOwnership.address.unformatted() == _enteringAddress
        else { return nil }

        return addressOwnership.message
    }

    var enteringAddress: Binding<String> {
        Binding<String>(
            get: { self._enteringAddress },
            set: { newValue in
                guard self.canApplyReconcileMessages else { return }

                // views write back the text Rust just set, which is no edit, and Rust treats
                // every edit as a newer address that drops a wallet pick still on its way
                guard newValue != self._enteringAddress else { return }

                self._enteringAddress = newValue
                self.dispatch(action: .notifyEnteringAddressChanged(newValue))
            }
        )
    }

    func validate(displayAlert: Bool = false) -> Bool {
        validateAmount(displayAlert: displayAlert)
            && validateAddress(displayAlert: displayAlert)
    }

    func validateAddress(displayAlert: Bool = false) -> Bool {
        withRustOr(false) { $0.validateAddress(displayAlert: displayAlert) }
    }

    func validateAmount(displayAlert: Bool = false) -> Bool {
        withRustOr(false) { $0.validateAmount(displayAlert: displayAlert) }
    }

    /// Checks an amount Send opened with, alerting on what is wrong with it once its fee is known
    func checkPrefilledAmount() -> Bool {
        withRustOr(false) { $0.checkPrefilledAmount() }
    }

    init(_ rust: SendFlowRustManaging, presenter: SendFlowPresenter) {
        self.presenter = presenter

        self.id = rust.walletId()
        self.amountEntryMode = rust.amountEntryMode()
        self.enteringFiatAmount = rust.enteringFiatAmount()
        self.sendAmountFiat = rust.sendAmountFiat()
        self.sendAmountBtc = rust.sendAmountBtc()
        self.totalSpentInFiat = rust.totalSpentInFiat()
        self.totalSpentInBtc = rust.totalSpentInBtc()
        self.totalFeeString = rust.totalFeeString()

        rustState.withLock { $0.rust = rust }
        rust.listenForUpdates(reconciler: WeakReconciler(self))
    }

    deinit {
        close()
    }

    func close() {
        let state = takeRustAndQueuedWorkForClose()
        guard state.rust != nil else { return }

        state.debouncedTask?.cancel()
        state.delayedAlertWorkItem?.cancel()
        logger.debug("Closed SendFlowManager for wallet \(id)")
    }

    private func takeRustAndQueuedWorkForClose() -> (
        rust: SendFlowRustManaging?,
        debouncedTask: Task<Void, Never>?,
        delayedAlertWorkItem: DispatchWorkItem?
    ) {
        rustState.withLock { state in
            guard !state.isClosed else { return (nil, nil, nil) }

            state.isClosed = true
            let rust = state.rust
            let debouncedTask = state.debouncedTask
            let delayedAlertWorkItem = state.delayedAlertWorkItem
            state.rust = nil
            state.debouncedTask = nil
            state.delayedAlertWorkItem = nil
            return (rust, debouncedTask, delayedAlertWorkItem)
        }
    }

    private func requireRust() throws -> SendFlowRustManaging {
        guard let rust else { throw SendFlowManagerAccessError.closed }
        return rust
    }

    private func withRustOr<T>(
        _ defaultValue: T,
        _ body: (SendFlowRustManaging) -> T
    ) -> T {
        guard let rust else { return defaultValue }
        return body(rust)
    }

    private func installDebouncedTask(_ task: Task<Void, Never>) {
        let previousTask = rustState.withLock { state -> Task<Void, Never>? in
            guard !state.isClosed else {
                task.cancel()
                return nil
            }

            let previousTask = state.debouncedTask
            state.debouncedTask = task
            return previousTask
        }

        previousTask?.cancel()
    }

    private func cancelDebouncedTask() {
        let task = rustState.withLock { state in
            let task = state.debouncedTask
            state.debouncedTask = nil
            return task
        }

        task?.cancel()
    }

    private func installDelayedAlertWorkItem(_ workItem: DispatchWorkItem?) {
        let previousWorkItem = rustState.withLock { state -> DispatchWorkItem? in
            guard !state.isClosed else {
                workItem?.cancel()
                return nil
            }

            let previousWorkItem = state.delayedAlertWorkItem
            state.delayedAlertWorkItem = workItem
            return previousWorkItem
        }

        previousWorkItem?.cancel()
    }

    /// Pay the address or BIP 21 payment request Send opened with, with its amount and Payjoin
    /// endpoint
    public func setPaymentRequest(_ request: AddressWithNetwork) {
        guard canApplyReconcileMessages else { return }

        self.dispatch(action: .setPaymentRequest(request))
    }

    /// Pay an address or BIP 21 payment request scanned in the send screen, with its amount and
    /// Payjoin endpoint
    public func setScannedPaymentRequest(_ request: AddressWithNetwork) {
        guard canApplyReconcileMessages else { return }

        self.dispatch(action: .setScannedPaymentRequest(request))
    }

    /// The user's other wallets this send can pay directly, for the wallet picker
    func transferDestinations() -> [TransferDestination] {
        withRustOr([]) { $0.transferDestinations() }
    }

    /// Fill the address with another wallet's next receive address
    func selectTransferDestination(_ walletId: WalletId) {
        dispatch(action: .selectTransferDestination(walletId))
    }

    /// The picked wallet a send to `address` pays, for the Confirm screen
    func transferRecipientPaying(_ address: Address) -> TransferRecipient? {
        withRustOr(nil) { $0.transferRecipientPaying(address: address) }
    }

    public func refreshPresenters() {
        guard let rust else { return }

        self.totalSpentInFiat = rust.totalSpentInFiat()
        self.totalSpentInBtc = rust.totalSpentInBtc()
        self.totalFeeString = rust.totalFeeString()
        self.sendAmountBtc = rust.sendAmountBtc()
        self.sendAmountFiat = rust.sendAmountFiat()
    }

    public func reconcileAfterLabelsChanged() {
        dispatch(action: .refreshWalletBalance)
    }

    public func getNewCustomFeeRateWithTotal(
        feeRate: FeeRate, feeSpeed: FeeSpeed
    ) async throws -> FeeRateOptionWithTotalFee {
        let rust = try requireRust()
        return try await rust.getCustomFeeOption(
            feeRate: feeRate, feeSpeed: feeSpeed
        )
    }

    func waitForInit() async -> Bool {
        guard let rust else { return false }
        return await rust.waitForInit()
    }

    /// Applies the route-owned coin selection before the send screen becomes visible
    func prepareCoinControl(utxos: [Utxo]) async {
        await dispatchAndWait(.setCoinControlMode(utxos))
    }

    /// Commits the released slider amount and returns the authoritative Rust amount
    func commitCoinControlAmount(_ amount: Amount) async -> Amount {
        cancelDebouncedTask()
        await dispatchAndWait(.notifyCoinControlAmountChanged(amount))
        return withRustOr(amount) { $0.amount() }
    }

    /// Waits until Rust synchronously handles an action, but not for tasks that the action starts
    private func dispatchAndWait(_ action: Action) async {
        dispatch(action)

        await withCheckedContinuation { continuation in
            rustBridge.async {
                continuation.resume()
            }
        }
    }

    func amountExceedsBalance() -> Bool {
        withRustOr(false) { $0.amountExceedsBalance() }
    }

    func sanitizeBtcEnteringAmount(oldValue: String, newValue: String) -> String? {
        withRustOr(nil) {
            // in the unit the screen shows, which Rust can move on from before the screen does
            $0.sanitizeBtcEnteringAmount(oldValue: oldValue, newValue: newValue, unit: amountEntryMode.unit)
        }
    }

    func sanitizeFiatEnteringAmount(oldValue: String, newValue: String) -> String? {
        withRustOr(nil) {
            $0.sanitizeFiatEnteringAmount(oldValue: oldValue, newValue: newValue)
        }
    }

    func utxos() -> [Utxo]? {
        withRustOr(nil) { $0.utxos() }
    }

    func maxSendMinusFees() -> Amount? {
        withRustOr(nil) { $0.maxSendMinusFees() }
    }

    func maxSendMinusFeesAndSmallUtxo() -> Amount? {
        withRustOr(nil) { $0.maxSendMinusFeesAndSmallUtxo() }
    }

    var canApplyReconcileMessages: Bool {
        rust != nil
    }

    // one exhaustive arm per message, so a message Rust adds fails to compile here; splitting it to
    // lower the count would need a default arm, which would hide that
    // swiftlint:disable:next cyclomatic_complexity
    func apply(_ message: Message) {
        guard canApplyReconcileMessages else { return }

        switch message {
        case let .updateAmountFiat(fiat):
            self.fiatAmount = fiat

        case let .updateAmountSats(sats):
            self.refreshPresenters()
            self.amount = Amount.fromSat(sats: sats)

        case let .updateFeeSelection(selection):
            self.refreshPresenters()
            self.feeSelection = selection

        case let .updateAddress(address):
            self.address = address

        case let .updateTransferRecipient(recipient):
            self.transferRecipient = recipient

        case let .updateAddressOwnership(ownership):
            self.addressOwnership = ownership

        case .updateAmountEntryMode, .updateEnteringBtcAmount, .updateEnteringFiatAmount,
             .updateEnteringAddress:
            applyEntry(message)

        case let .updateFocusField(field):
            self.presenter.focusField = field

        case let .setAlert(alertState):
            applySetAlert(alertState)

        case .clearAlert:
            installDelayedAlertWorkItem(nil)
            self.presenter.clearAlert()

        case let .setMaxSelected(maxSelected):
            self.maxSelected = maxSelected

        case .unsetMaxSelected:
            self.maxSelected = nil

        case .refreshPresenters:
            self.refreshPresenters()
        }
    }

    /// Applies what the user is entering, and the unit and field it is entered in
    private func applyEntry(_ message: Message) {
        switch message {
        case let .updateAmountEntryMode(mode):
            self.amountEntryMode = mode

        case let .updateEnteringBtcAmount(amount):
            self.enteringBtcAmount = amount

        case let .updateEnteringFiatAmount(amount):
            self.enteringFiatAmount = amount

        case let .updateEnteringAddress(address):
            self._enteringAddress = address

        default:
            break
        }
    }

    private func applySetAlert(_ alertState: SendFlowAlertState) {
        // SendFlowError's description is the Rust Display text, which leaves out entered text;
        // interpolating the enum itself reflects its payload, so only kinds are logged
        let alertKind = switch alertState {
        case let .error(error): "error: \(error.description)"
        case .general, .unableToLoadFees, .feeTooHigh, .feeEstimateStillLoading, .unableToReadLockedCoins, .balanceStillLoading: "general"
        case let .warning(warning): "warning: \(warning.kind())"
        }

        Log.warn("setAlert: \(alertKind)")
        let hadSheet = presenter.sheetState != .none
        let hadAlert = presenter.alertState != .none
        let isDismissingAlert = presenter.isDisappearing

        if hadSheet || hadAlert || isDismissingAlert {
            presenter.clearAlert()
            presenter.sheetState = .none

            let workItem = DispatchWorkItem { [weak self] in
                guard let self, self.canApplyReconcileMessages else { return }

                self.presenter.alertState = .init(alertState)
            }
            installDelayedAlertWorkItem(workItem)
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.6, execute: workItem)
        } else {
            installDelayedAlertWorkItem(nil)
            presenter.alertState = .init(alertState)
        }
    }

    func logReconcile(message: Message) {
        // log only the case name: messages carry typed amounts and addresses
        logger.debug("reconcile: \(String(describing: message).prefix { $0 != "(" })")
    }

    func logReconcileMany(messages: [Message]) {
        logger.debug("reconcile_messages: \(messages.count) messages")
    }

    public func dispatch(action: Action) {
        dispatch(action)
    }

    public func dispatch(_ action: Action) {
        rustBridge.async { [weak self] in
            guard let self, let rust = self.rust else { return }

            // log only the case name: actions carry typed or scanned text, which can be a pasted seed
            self.logger.debug("dispatch: \(String(describing: action).prefix { $0 != "(" })")
            rust.dispatch(action: action)
        }
    }

    public func debouncedDispatch(
        _ action: Action, for debounceDelay: Duration? = .milliseconds(66)
    ) {
        guard let debounceDelay else { return self.dispatch(action) }

        let task = Task { [weak self] in
            guard let self else { return }
            try? await Task.sleep(for: debounceDelay)
            guard !Task.isCancelled else { return }
            self.dispatch(action)
        }
        installDebouncedTask(task)
    }
}
