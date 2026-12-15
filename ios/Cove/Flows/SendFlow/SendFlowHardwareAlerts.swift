import SwiftUI

struct SendFlowHardwarePresentationContext {
    let manager: WalletManager
    let details: ConfirmDetails
    let dismissAlert: () -> Void
    let inputOutputDetailsPresentationSize: Binding<PresentationDetent>
}

extension SendFlowHardwareAlertState: TaggedAlertPresentable {
    func alert(context: SendFlowHardwarePresentationContext) -> AnyAlertBuilder {
        let singleOkCancel = {
            Button("Ok", role: .cancel) {
                context.dismissAlert()
            }
        }

        switch self {
        case let .bbqrError(message):
            return AlertBuilder(
                title: "QR Error",
                message: "Unable to create BBQr: \(message)",
                actions: singleOkCancel
            ).eraseToAny()

        case let .fileError(message):
            return AlertBuilder(
                title: "File Import Error",
                message: { Text(message) },
                actions: singleOkCancel
            ).eraseToAny()

        case let .nfcError(error):
            return AlertBuilder(
                title: "NFC Error",
                message: { Text(error) },
                actions: singleOkCancel
            ).eraseToAny()

        case let .pasteError(error):
            return AlertBuilder(
                title: "Paste Error",
                message: { Text(error) },
                actions: singleOkCancel
            ).eraseToAny()
        }
    }
}
