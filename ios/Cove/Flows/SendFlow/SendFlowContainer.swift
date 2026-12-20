//
//  SendRouteContainer.swift
//  Cove
//
//  Created by Praveen Perera on 10/30/24.
//
import Foundation
import SwiftUI
import UIKit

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
                    sendFlowManager: sendFlowManager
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

    private func applyRouteArguments(to sendFlowManager: SendFlowManager) async {
        switch sendRoute {
        case let .setAmount(id: _, address: address, amount: amount):
            if let address { sendFlowManager.setAddress(address) }
            if let amount { sendFlowManager.setAmount(amount) }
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
        case let WalletManagerError.DatabaseCorruption(walletId):
            Log.error("Wallet database corrupted for \(walletId)")
            app.alertState = TaggedItem(
                .walletDatabaseCorrupted(walletId: walletId)
            )
            app.popRoute()
        case WalletManagerError.WalletDoesNotExist:
            // the wallet id, not the route: send routes carry UTXO labels and transaction details
            Log.error("Wallet does not exist for send route, wallet id=\(sendRoute.id())")
            app.alertState = .init(.general(
                title: String(localized: "Wallet Not Found"),
                message: String(localized: "This wallet is no longer available.")
            ))
            app.trySelectLatestOrNewWallet()
        case let walletError as WalletManagerError:
            Log.error("Unable to open wallet for send flow: \(walletError)")
            app.alertState = .init(.general(
                title: String(localized: "Unable to Open Wallet"),
                message: String(localized: "The wallet could not be opened for sending. Please try again from the wallet screen.")
            ))
            app.popRoute()
        default:
            Log.error("Unable to open wallet for send flow: \(error)")
            app.alertState = .init(.general(
                title: String(localized: "Unable to Open Wallet"),
                message: String(localized: "The wallet could not be opened for sending. Please try again from the wallet screen.")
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
    @State private var routeID = UUID()
    @State private var presentedErrorID: UUID?

    private var presenter: SendFlowPresenter {
        sendFlowManager.presenter
    }

    private var pendingErrorID: UUID? {
        guard AuthManager.shared.lockState == .unlocked,
              app.currentRoute == .send(sendRoute),
              presenter.sheetState == nil,
              presenter.alertState == nil else { return nil }

        return manager.sendFlowErrorAlert?.id
    }

    private func presentPendingError() async {
        guard let pending = pendingErrorID else {
            presentedErrorID = nil
            return
        }

        guard pending != presentedErrorID else { return }

        // SwiftUI clears the sheet binding before UIKit finishes dismissing it
        while !Task.isCancelled, pendingErrorID == pending {
            if case let .ready(window) = await PresenterIdle.waitUntilReady(),
               PresenterIdle.canPresentPaymentWarning(in: window)
            {
                guard !Task.isCancelled, pendingErrorID == pending else { return }

                presentedErrorID = pending
                return
            }
        }
    }

    private var errorAlert: Binding<TaggedItem<PaymentFailure>?> {
        manager.paymentFailureBinding {
            presentedErrorID == pendingErrorID ? presentedErrorID : nil
        }
    }

    var body: some View {
        SendFlowRouteView(sendRoute: sendRoute, manager: manager, routeID: routeID)
            .environment(presenter)
            .environment(sendFlowManager)
            .onAppear(perform: validateWallet)
            .task(id: pendingErrorID) { await presentPendingError() }
            .presentingAlert(
                errorAlert,
                context: SendFlowErrorAlertContext(alertState: errorAlert, isEarlierPayment: manager.isEarlierPayment(on: routeID)),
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

        // only amount entry presents balance errors. A replacement can take its fee from the sent amount
        switch sendRoute {
        case .setAmount, .coinControlSetAmount: break
        case .confirm, .hardwareExport: return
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
    let routeID: UUID

    var body: some View {
        switch sendRoute {
        case let .setAmount(id: id, address: _, amount: amount):
            SendFlowSetAmountScreen(id: id, amount: amount)
        case let .coinControlSetAmount(id: id, utxos: utxos):
            SendFlowCoinControlSetAmountScreen(id: id, utxos: utxos)
        case let .confirm(confirm):
            SendFlowConfirmScreen(
                id: confirm.id,
                confirmationID: routeID,
                manager: manager,
                details: confirm.details,
                input: confirm.input,
                // every send route shares this manager, which keeps the pick out of the persisted
                // confirm details and the route
                recipient: sendFlowManager.transferRecipientPaying(confirm.details.sendingTo()),
                feeBump: confirm.feeBump
            )
        case let .hardwareExport(id: id, details: details):
            SendFlowHardwareScreen(id: id, manager: manager, details: details)
        }
    }
}
