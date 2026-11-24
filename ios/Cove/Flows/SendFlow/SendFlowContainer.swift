//
//  SendRouteContainer.swift
//  Cove
//
//  Created by Praveen Perera on 10/30/24.
//
import Foundation
import SwiftUI

public struct SendFlowContainer: View {
    @Environment(AppManager.self) private var app

    /// passed in
    let sendRoute: SendRoute

    public var body: some View {
        WalletManagerHost(walletId: sendRoute.id(), loading: {
            ProgressView()
                .tint(.primary)
        }, onError: { error in
            Log.error("Something went very wrong: \(error)")
            app.trySelectLatestOrNewWallet()
        }) { manager in
            SendFlowLoadedView(sendRoute: sendRoute, manager: manager)
        }
    }
}

private struct SendFlowLoadedView: View {
    @Environment(AppManager.self) private var app
    @Environment(AuthManager.self) private var auth

    let sendRoute: SendRoute
    let manager: WalletManager

    @State private var initializedSendFlowManagerId: ObjectIdentifier?

    private var sendFlowManager: SendFlowManager? {
        app.cachedSendFlowManager(id: manager.id)
    }

    private var initializedSendFlowManager: SendFlowManager? {
        guard let sendFlowManager else { return nil }

        guard initializedSendFlowManagerId == ObjectIdentifier(sendFlowManager) else {
            return nil
        }

        return sendFlowManager
    }

    var body: some View {
        Group {
            if let sendFlowManager = initializedSendFlowManager {
                SendFlowLoadedContent(
                    sendRoute: sendRoute,
                    manager: manager,
                    sendFlowManager: sendFlowManager,
                    errorAlert: sendFlowErrorAlert
                )
            } else {
                ProgressView()
                    .tint(.primary)
            }
        }
        .task(id: ObjectIdentifier(manager)) {
            await ensureSendFlowManagerInitialized()
        }
    }

    /// The one presenter of the wallet's send flow errors, which the confirm screen follows for
    /// its send state; a second alert for the same error raced this one, and the user saw neither
    ///
    /// The error waits for any app lock to clear, as the confirm screen's result does, since a
    /// Payjoin payment's broadcast can fail minutes after the user left the app
    private var sendFlowErrorAlert: Binding<TaggedItem<SendFlowErrorAlert>?> {
        Binding(
            get: { auth.lockState == .unlocked ? manager.sendFlowErrorAlert : nil },
            set: { newValue in
                // a write while locked is the lock hiding the alert, which must keep the error
                guard auth.lockState == .unlocked else { return }
                manager.sendFlowErrorAlert = newValue
            }
        )
    }

    private func applyRouteArguments(to sendFlowManager: SendFlowManager) async {
        switch sendRoute {
        case let .setAmount(id: _, request: request):
            if let request { sendFlowManager.setPaymentRequest(request) }
        case let .coinControlSetAmount(id: _, utxos: utxos):
            await sendFlowManager.prepareCoinControl(utxos: utxos)
        default:
            ()
        }
    }

    @MainActor
    private func ensureSendFlowManagerInitialized() async {
        if initializedSendFlowManager != nil { return }

        let presenter = SendFlowPresenter(app: app, manager: manager)
        let ensuredSendFlowManager: SendFlowManager?
        do {
            ensuredSendFlowManager = try app.ensureSendFlowManager(
                manager,
                presenter: presenter,
                for: sendRoute
            )
        } catch {
            handleSendFlowManagerError(error)
            return
        }

        // nil once the router dropped this send route, while the screen animates out
        guard let sendFlowManager = ensuredSendFlowManager else { return }
        let sendFlowManagerId = ObjectIdentifier(sendFlowManager)

        initializedSendFlowManagerId = nil
        await applyRouteArguments(to: sendFlowManager)
        guard !Task.isCancelled else { return }

        // rust handles alert + popRoute on failure
        if await sendFlowManager.waitForInit() {
            guard !Task.isCancelled else { return }

            initializedSendFlowManagerId = sendFlowManagerId
        }
    }

    private func handleSendFlowManagerError(_ error: Error) {
        switch error {
        case WalletManagerError.InitialScanIncomplete:
            app.showInitialScanIncompleteAlert()
            app.popRoute()
        case let WalletManagerError.DatabaseCorruption(walletId, errorMessage):
            Log.error("Wallet database corrupted for \(walletId): \(errorMessage)")
            app.alertState = TaggedItem(
                .walletDatabaseCorrupted(walletId: walletId, error: errorMessage)
            )
            app.popRoute()
        case WalletManagerError.WalletDoesNotExist:
            // the wallet id, not the route: send routes carry UTXO labels and transaction details
            Log.error("Wallet does not exist for send route, wallet id=\(sendRoute.id())")
            app.alertState = .init(.general(
                title: "Wallet Not Found",
                message: "This wallet is no longer available."
            ))
            app.trySelectLatestOrNewWallet()
        case let walletError as WalletManagerError:
            Log.error("Unable to open wallet for send flow: \(walletError)")
            app.alertState = .init(.general(
                title: "Unable to Open Wallet",
                message: "The wallet could not be opened for sending. Please try again from the wallet screen."
            ))
            app.popRoute()
        default:
            Log.error("Unable to open wallet for send flow: \(error)")
            app.alertState = .init(.general(
                title: "Unable to Open Wallet",
                message: "The wallet could not be opened for sending. Please try again from the wallet screen."
            ))
            app.popRoute()
        }
    }
}

private struct SendFlowLoadedContent: View {
    @Environment(AppManager.self) private var app

    let sendRoute: SendRoute
    let manager: WalletManager
    let sendFlowManager: SendFlowManager
    let errorAlert: Binding<TaggedItem<SendFlowErrorAlert>?>

    private var presenter: SendFlowPresenter {
        sendFlowManager.presenter
    }

    var body: some View {
        SendFlowRouteView(sendRoute: sendRoute, manager: manager)
            .environment(presenter)
            .environment(sendFlowManager)
            .onAppear(perform: validateWallet)
            .presentingAlert(
                errorAlert,
                context: SendFlowErrorAlertContext(alertState: errorAlert),
                defaultTitle: "Error!"
            )
            .onDisappear(perform: presenter.setDisappearing)
    }

    private func validateWallet() {
        if manager.ledgerState.initialScanIncomplete {
            app.showInitialScanIncompleteAlert()
            app.popRoute()
            return
        }

        guard manager.balance.spendable().asSats() == 0 else { return }

        DispatchQueue.main.asyncAfter(deadline: .now() + 0.3) {
            withAnimation(.easeInOut(duration: 0.4)) {
                presenter.focusField = .none
            }
        }

        presenter.alertState = .init(.error(.NoBalance))
    }
}

private struct SendFlowRouteView: View {
    @Environment(SendFlowManager.self) private var sendFlowManager

    let sendRoute: SendRoute
    let manager: WalletManager

    var body: some View {
        switch sendRoute {
        case let .setAmount(id: id, request: request):
            SendFlowSetAmountScreen(id: id, amount: request?.amount())
        case let .coinControlSetAmount(id: id, utxos: utxos):
            SendFlowCoinControlSetAmountScreen(id: id, utxos: utxos)
        case let .confirm(confirm):
            SendFlowConfirmScreen(
                id: confirm.id,
                manager: manager,
                details: confirm.details,
                input: confirm.input,
                // every send route shares this manager, which keeps the pick out of the persisted
                // confirm details and the route
                recipient: sendFlowManager.transferRecipientPaying(confirm.details.sendingTo())
            )
        case let .hardwareExport(id: id, details: details):
            SendFlowHardwareScreen(id: id, manager: manager, details: details)
        }
    }
}
