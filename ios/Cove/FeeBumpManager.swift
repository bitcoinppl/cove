import os
import SwiftUI

extension WeakReconciler: FeeBumpManagerReconciler where Reconciler == FeeBumpManager {}

/// Speeds up one pending send by replacing it with a transaction that pays a higher fee
///
/// The sheet or popup that opens it owns it, and it is never cached: Rust builds the options
/// when it is made, so a new screen gets fresh rates
@Observable final class FeeBumpManager: ReconcilingManager, FeeBumpManagerReconciler {
    typealias Message = FeeBumpManagerReconcileMessage
    typealias Action = FeeBumpManagerAction

    private let logger = Log(id: "FeeBumpManager")

    @ObservationIgnored
    private let rust: RustFeeBumpManager

    @ObservationIgnored
    private let rustBridge = DispatchQueue(label: "cove.FeeBumpManager.rustbridge", qos: .userInitiated)

    let txId: TxId

    private(set) var status: FeeBumpStatus
    private(set) var selected: FeeRateOptionWithTotalFee?

    private enum Phase: Equatable {
        case choosing
        case pricing(UUID)
        case continuing
    }

    private var phase = Phase.choosing

    var isContinuing: Bool { phase == .continuing }
    var canContinue: Bool { phase == .choosing && selected != nil && options != nil }

    /// The confirm or export route Continue built, which the screen that owns this manager pushes
    /// once it has closed
    private(set) var readyRoute: Route?

    var alert: TaggedItem<FeeBumpAlert>?

    init(_ rust: RustFeeBumpManager, txId: TxId) {
        self.rust = rust
        self.txId = txId
        self.status = rust.status()
        self.selected = rust.selectedFeeRate()

        rust.listenForUpdates(reconciler: WeakReconciler(self))
    }

    /// The options while they are ready, `nil` while loading or when the send can't be sped up
    var options: FeeBumpOptions? {
        if case let .ready(options) = status { return options }
        return nil
    }

    func childQuote(_ option: FeeRateOptionWithTotalFee) -> ChildPayment? {
        rust.childQuote(option: option)
    }

    var unavailableMessage: String? {
        if case let .unavailable(unavailable) = status { return unavailable.localizedMessage }
        return nil
    }

    /// Whether the options are still loading, with or without a spinner yet
    var isLoading: Bool {
        switch status {
        case .loading, .loadingWithSpinner: true
        case .ready, .unavailable: false
        }
    }

    /// Whether loading has run long enough to show a spinner, which Rust decides so a fast load
    /// never flashes one
    var showsLoadingSpinner: Bool {
        if case .loadingWithSpinner = status { return true }
        return false
    }

    func apply(_ message: Message) {
        switch message {
        case let .updateStatus(status):
            withAnimation { self.status = status }

            // a send that confirmed or was replaced meanwhile can't continue any more
            if case .unavailable = status { phase = .choosing }

        case let .updateSelectedFeeRate(selected):
            withAnimation { self.selected = selected }

        case .quoteChanged:
            phase = .choosing
            alert = TaggedItem(.continueFailed(String(localized: "The payment changed. Review the updated fee before continuing.")))

        case let .continueFailed(message):
            phase = .choosing
            alert = TaggedItem(.continueFailed(message))

        case let .feeWarning(warning):
            phase = .choosing
            alert = TaggedItem(.feeWarning(warning))

        // stays continuing while the screen closes, so Continue can't be tapped again
        case let .readyToConfirm(route):
            readyRoute = route
        }
    }

    func logReconcile(message: Message) {
        logger.debug("reconcile: \(String(describing: message).prefix { $0 != "(" })")
    }

    func logReconcileMany(messages: [Message]) {
        logger.debug("reconcile_messages: \(messages.count) messages")
    }

    /// The replacement's total fee at a custom rate, failing below the lowest rate a node takes
    func customFeeOption(_ feeRate: FeeRate) async throws -> FeeRateOptionWithTotalFee {
        try await rust.customFeeOption(feeRate: feeRate)
    }

    /// Rust's message for a custom rate that can't pay for the replacement
    static func customRateFailureMessage(_ error: Error) -> String? {
        guard case let .Unavailable(message)? = error as? FeeBumpRateError else { return nil }
        return message
    }

    func select(_ option: FeeRateOptionWithTotalFee) {
        guard !isContinuing else { return }

        phase = .choosing
        selected = option
        dispatch(.selectFeeRate(option))
    }

    /// Prices a custom rate and selects it once priced, unless the user picked another fee meanwhile
    ///
    /// For a custom rate sheet that closed before its typed rate finished pricing: the work runs
    /// here, as this manager outlives that sheet
    func selectCustomFeeRate(_ feeRate: FeeRate) {
        guard !isContinuing else { return }

        let request = Phase.pricing(UUID())
        phase = request

        Task { @MainActor in
            do {
                let option = try await customFeeOption(feeRate)
                guard phase == request else { return }

                select(option)
            } catch {
                logger.warn("Unable to select a fee bump at \(feeRate.satPerVb()) sat/vB: \(error)")

                // the sheet that would have shown why closed already, so say it here
                guard phase == request else { return }
                phase = .choosing
                guard let message = Self.customRateFailureMessage(error) else { return }
                alert = TaggedItem(.customRateFailed(message))
            }
        }
    }

    /// Builds the replacement and moves on to confirm or export it
    func continueWithSelected() {
        guard canContinue else { return }

        phase = .continuing
        dispatch(.continue)
    }

    func acknowledge(_ warning: FeeBumpFeeWarning) {
        phase = .continuing
        dispatch(.acknowledgeFeeWarning(warning))
    }

    func screenAppeared() {
        if isContinuing { phase = .choosing }
        dispatch(.screenAppeared)
    }

    func dispatch(_ action: Action) {
        rustBridge.async { [rust, logger] in
            logger.debug("dispatch: \(String(describing: action).prefix { $0 != "(" })")
            rust.dispatch(action: action)
        }
    }
}

/// What the bump fee screens tell the user in an alert
enum FeeBumpAlert {
    case continueFailed(String)
    case customRateFailed(String)
    case feeWarning(FeeBumpFeeWarning)
}

extension FeeBumpUnavailable {
    var localizedMessage: String {
        switch self {
        case .blocked(.lockedCoin): String(localized: "Unlock this coin to speed it up.")
        case .blocked(.draftCoin): String(localized: "A saved transaction uses this coin. Finish or delete it first.")
        case .blocked(.unknownPackage): String(localized: "The node could not verify the pending payments. Refresh and try again.")
        case .blocked(.tooManyAncestors): String(localized: "More than 25 transactions are pending in this chain. Wait for a confirmation.")
        case .blocked(.parentConfirmed): String(localized: "A parent transaction confirmed. Open Speed Up again to review the new fee.")
        default: userMessage()
        }
    }
}

extension FeeBumpFeeWarning {
    var localizedTitle: String {
        level == .high ? String(localized: "High Network Fee") : String(localized: "Very High Network Fee")
    }

    var localizedMessage: String {
        guard let childPercentage else { return message }

        switch level {
        case .high: return String(localized: "The new network fee is \(childPercentage)% of the payment you are speeding up.")
        case .veryHigh: return String(localized: "The new network fee is \(childPercentage)% of the payment you are speeding up. That is unusually high for an on-chain payment, check the fee rate before continuing.")
        }
    }
}
