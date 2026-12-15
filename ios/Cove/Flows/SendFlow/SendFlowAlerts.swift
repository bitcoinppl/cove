import SwiftUI

enum SendFlowConfirmAlertState: Equatable {
    case sent(WalletId)
    case broadcastError(String)
}

struct SendFlowErrorAlertContext {
    let alertState: Binding<TaggedItem<SendFlowErrorAlert>?>

    func dismissAlert() {
        alertState.wrappedValue = nil
    }
}

struct SendFlowConfirmAlertContext {
    let presenter: SendFlowPresenter
    let sendState: Binding<SendState>

    func dismissAlert() {
        presenter.confirmationAlertState = nil
    }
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

extension SendFlowErrorAlert: TaggedAlertPresentable {
    func alert(context: SendFlowErrorAlertContext) -> AnyAlertBuilder {
        AlertBuilder(
            title: "Error!",
            message: { Text(localizedMessage) },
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
                        context.dismissAlert()
                        context.presenter.loadAndReset(to: Route.selectedWallet(walletId))
                    }
                }
            ).eraseToAny()

        case let .broadcastError(error):
            AlertBuilder(
                title: "Error Broadcasting!",
                message: { Text(error) },
                actions: {
                    Button("OK") {
                        context.sendState.wrappedValue = .idle
                        context.dismissAlert()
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
