import SwiftUI

@MainActor
extension WalletManager {
    /// SwiftUI can write nil again after the button action or when a route becomes covered
    func paymentFailureBinding(visibleID: @escaping () -> UUID?) -> Binding<TaggedItem<PaymentFailure>?> {
        let id = sendFlowErrorAlert?.id
        func isVisible() -> Bool {
            id != nil && id == visibleID() && id == self.sendFlowErrorAlert?.id
        }

        return Binding(
            get: { isVisible() ? self.sendFlowErrorAlert : nil },
            set: { value in
                guard value == nil, let id, isVisible() else { return }
                self.acknowledgePaymentFailure(id)
            }
        )
    }
}

enum SendFlowConfirmAlertState: Equatable {
    case sent(WalletId)
    /// A Payjoin payment that went out as the normal transaction, a normal send and not an error
    case sentWithoutPayjoin(WalletId)
    /// A completed Payjoin session that reported what it cost in fees
    case sentWithPayjoinFee(WalletId, PayjoinSentFee)
}

/// What a completed Payjoin payment cost in fees, with its amounts already formatted
enum PayjoinSentFee: Equatable {
    /// The receiver's proposal went out; `feeHelp` is nil when the receiver took nothing for its coin
    case proposal(total: String, feeHelp: String?)
    /// The original went out as a normal payment
    case fallback(total: String)

    init(kind: PayjoinTransactionKind, feePaid: PayjoinFeePaid, format: (Amount) -> String) {
        let total = format(feePaid.total)

        switch kind {
        case .proposal:
            let feeHelp = feePaid.feeHelp.asSats() == 0 ? nil : format(feePaid.feeHelp)
            self = .proposal(total: total, feeHelp: feeHelp)
        case .fallback:
            self = .fallback(total: total)
        }
    }

    var message: String {
        switch self {
        case let .proposal(total: total, feeHelp: feeHelp?):
            "Sent with Payjoin. You paid \(total) in fees, including \(feeHelp) toward the receiver's coin."
        case let .proposal(total: total, feeHelp: nil):
            "Sent with Payjoin. You paid \(total) in fees."
        case let .fallback(total: total):
            "Sent without Payjoin. You paid \(total) in fees."
        }
    }
}

struct SendFlowErrorAlertContext {
    let alertState: Binding<TaggedItem<PaymentFailure>?>
    var isEarlierPayment = false

    func dismissAlert() {
        alertState.wrappedValue = nil
    }
}

struct SendFlowConfirmAlertContext {
    let presenter: SendFlowPresenter
}

struct SendFlowAlertContext {
    let presenter: SendFlowPresenter
    let sendFlowManager: SendFlowManager

    func dismissAlert() {
        presenter.clearAlert()
    }
}

extension SendFlowAlertState: TaggedAlertPresentable {
    func alert(context: SendFlowAlertContext) -> AnyAlertBuilder {
        AlertBuilder(
            title: "\(localizedTitle)",
            message: { Text(localizedMessage) },
            actions: { SendFlowAlertActions(alert: self, context: context) }
        ).eraseToAny()
    }
}

extension PaymentFailure: TaggedAlertPresentable {
    func alert(context: SendFlowErrorAlertContext) -> AnyAlertBuilder {
        AlertBuilder(
            title: self == .wallet(.signAndBroadcast) ? "Error Broadcasting!" : "Error!",
            message: { Text(context.isEarlierPayment ? earlierMessage : localizedMessage) },
            actions: {
                Button("OK") {
                    context.dismissAlert()
                }
            }
        ).eraseToAny()
    }
}

extension SendFlowConfirmAlertState: TaggedAlertPresentable {
    func alert(context: SendFlowConfirmAlertContext) -> AnyAlertBuilder {
        switch self {
        case let .sent(walletId):
            AlertBuilder(
                title: "Sent!",
                message: "Transaction was successfully sent!",
                actions: {
                    Button("OK") {
                        context.presenter.loadAndReset(to: Route.selectedWallet(walletId))
                    }
                }
            ).eraseToAny()

        case let .sentWithoutPayjoin(walletId):
            AlertBuilder(
                title: "Sent!",
                message: "Transaction was successfully sent, without Payjoin.",
                actions: {
                    Button("OK") {
                        context.presenter.loadAndReset(to: Route.selectedWallet(walletId))
                    }
                }
            ).eraseToAny()

        case let .sentWithPayjoinFee(walletId, fee):
            AlertBuilder(
                title: "Sent!",
                message: { Text(verbatim: fee.message) },
                actions: {
                    Button("OK") {
                        context.presenter.loadAndReset(to: Route.selectedWallet(walletId))
                    }
                }
            ).eraseToAny()
        }
    }
}

private struct SendFlowAlertActions: View {
    let alert: SendFlowAlertState
    let context: SendFlowAlertContext

    private var presenter: SendFlowPresenter {
        context.presenter
    }

    var body: some View {
        switch alert {
        case let .error(error):
            SendFlowErrorAlertActions(error: error, context: context)
        case .general, .unableToLoadFees, .feeTooHigh, .feeEstimateStillLoading, .unableToReadLockedCoins, .balanceStillLoading:
            Button("OK") { context.dismissAlert() }
        case let .warning(warning):
            Button("Send Anyway") {
                context.sendFlowManager.dispatch(action: .acknowledgeWarningAndFinalize(warning.kind()))
            }
            Button("Cancel", role: .cancel) {
                context.dismissAlert()
            }
        }
    }
}

private struct SendFlowErrorAlertActions: View {
    let error: SendFlowError
    let context: SendFlowAlertContext

    private var presenter: SendFlowPresenter {
        context.presenter
    }

    var body: some View {
        switch error {
        case .EmptyAddress, .WrongNetwork, .InvalidAddress:
            Button("OK") {
                context.dismissAlert()
                presenter.focusField = .address
            }

        case .NoBalance:
            Button("Go Back") {
                context.dismissAlert()
                presenter.popRoute()
            }

        case .InvalidNumber,
             .InsufficientFunds,
             .SpendExceedsBalance,
             .AmountExceedsBalance,
             .FeeRateBelowMinimum,
             .SendBelowDustLimit,
             .ZeroAmount,
             .LockedOutputsSelected,
             .WalletManager,
             .UnableToGetFeeDetails,
             .UnableToGetFeeRate,
             .UnableToBuildTxn,
             .UnableToSaveUnsignedTransaction,
             .UnableToGetMaxSend:
            Button("OK") {
                presenter.focusField = .amount
                context.dismissAlert()
            }
        }
    }
}
