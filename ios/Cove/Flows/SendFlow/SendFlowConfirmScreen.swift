//
//  SendFlowConfirmScreen.swift
//  Cove
//
//  Created by Praveen Perera on 10/29/24.
//

import Foundation
import SwiftUI

private let sendConfirmationActionTopPadding: CGFloat = 20
private let sendConfirmationActionBottomPadding: CGFloat = 8

/// wallet warnings can belong to a previous confirmation on the same wallet
extension SendState {
    mutating func paymentWarningChanged(_ warning: TaggedItem<PaymentFailure>?) {
        if warning == nil, case .error = self { self = .idle }
    }

    mutating func endPayjoinIfNeeded(
        session: PayjoinSessionId?,
        ended: TaggedItem<PayjoinSessionId>?,
        previousEndID: UUID?,
        current: PayjoinStatus?
    ) {
        guard case .sending = self, let ended, ended.id != previousEndID,
              ended.item == session, current?.endsProgress(for: ended.item) == true else { return }

        self = .idle
    }
}

struct SendFlowConfirmScreen: View {
    @Environment(AppManager.self) private var app
    @Environment(AuthManager.self) private var auth
    @Environment(SendFlowPresenter.self) private var presenter

    let id: WalletId
    var confirmationID = UUID()
    @State var manager: WalletManager
    let details: ConfirmDetails
    let input: SendConfirmationInput
    /// The user's own wallet this send pays, when they picked it from Your Wallets
    var recipient: TransferRecipient? = nil

    /// The pending send this transaction replaces when it is a fee bump, which the route
    /// carries so the screen shows Speed Up from its first frame
    let feeBump: FeeBumpConfirmContext?

    let prices: PriceResponse? = nil

    // private
    @State private var finalizedTransaction: BitcoinTransaction? = nil
    @State private var sendState: SendState = .idle
    @State private var previousEndID: UUID?
    @State private var confirmationAlertState: TaggedItem<SendFlowConfirmAlertState>?

    /// popover to change btc and sats
    @State private var showingMenu: Bool = false

    /// locking task, cancel if its screen is leaving
    @State private var lockingTask: Task<Void, Never>? = nil

    /// Lock this screen took to ask for authentication before sending
    @State private var sendConfirmationLock: SendConfirmationLock? = nil

    /// The per-payment Payjoin switch, off sends a Payjoin payment as a normal transaction
    @State private var usePayjoin = true

    /// The fee bump's replacement once broadcast, which this screen then shows as Sped Up
    @State private var spedUp: FeeBumpBroadcast?

    var fiatAmount: String {
        guard let prices = prices ?? app.prices else {
            app.dispatch(action: .updateFiatPrices)
            return "---"
        }

        let amount = details.sendingAmount()
        return manager.convertAndDisplayFiat(amount: amount, prices: prices)
    }

    var metadata: WalletMetadata {
        manager.walletMetadata
    }

    /// The send result waits for any app lock to clear, so a send that finishes while the app
    /// is away never shows its result above the lock screen
    private var resultAlertBinding: Binding<TaggedItem<SendFlowConfirmAlertState>?> {
        Binding(
            get: { auth.lockState == .unlocked ? confirmationAlertState : nil },
            set: { newValue in
                // the user can't act on a hidden alert, so a write while locked is the lock
                // hiding it and must keep the result for after unlock
                guard auth.lockState == .unlocked else { return }
                confirmationAlertState = newValue
            }
        )
    }

    /// The Payjoin this payment can use, nil for an ordinary send
    private var payjoinIntent: PayjoinIntent? {
        guard case let .unsigned(mode: .payjoin(intent: intent)) = input else { return nil }
        return intent
    }

    /// Turning off negotiation does not cancel a saved broadcast from this confirmation
    private var paymentMode: UnsignedPaymentMode {
        guard let payjoinIntent else { return .standard }
        return usePayjoin ? .payjoin(intent: payjoinIntent) : .standardForPayjoin(sessionId: payjoinIntent.sessionId)
    }

    /// The session this confirmation owns, including a retry with Payjoin off
    private var payjoinSessionId: PayjoinSessionId? {
        payjoinIntent?.sessionId
    }

    /// The wallet's Payjoin status when it is this screen's payment; another payment's
    /// status never changes this screen
    private var ownPayjoinStatus: PayjoinStatus? {
        guard let payjoinSessionId, manager.payjoinStatus?.sessionId == payjoinSessionId
        else { return nil }

        return manager.payjoinStatus
    }

    private var confirmationAlertContext: SendFlowConfirmAlertContext {
        SendFlowConfirmAlertContext(presenter: presenter)
    }

    var body: some View {
        if let spedUp, let feeBump {
            FeeBumpedScreen(broadcast: spedUp, previousFee: feeBump.previousFee, manager: manager)
        } else if case let .signedPsbt(psbt) = input, finalizedTransaction == nil {
            SendFlowFinalizePsbtView(
                manager: manager,
                details: details,
                psbt: psbt,
                finalizedTransaction: $finalizedTransaction
            )
        } else {
            SendFlowConfirmationContent(
                manager: manager,
                details: details,
                recipient: recipient,
                feeBump: feeBump,
                prices: prices,
                fiatAmount: fiatAmount,
                showingMenu: $showingMenu,
                sendState: sendState,
                lockingTask: $lockingTask,
                walletType: metadata.walletType,
                payjoin: payjoinIntent.map { SendFlowPayjoinChoice(intent: $0, usePayjoin: $usePayjoin) },
                payjoinWaiting: ownPayjoinStatus?.negotiation,
                confirmSend: confirmSend,
                lockWallet: lockForSendConfirmation,
                sendWithoutPayjoin: sendWithoutPayjoin
            )
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(Color.coveBg)
            // nothing here takes text, and the amount screen's keyboard and its toolbar must not
            // lift the swipe control while they leave
            .ignoresSafeArea(.keyboard)
            .onDisappear(perform: handleDisappear)
            // initial, so a status the wallet already holds for this session applies on appear
            .onChange(of: manager.payjoinStatus, initial: true, payjoinStatusChanged)
            .onChange(of: manager.endedPayjoin) { _, ended in
                sendState.endPayjoinIfNeeded(
                    session: payjoinSessionId,
                    ended: ended,
                    previousEndID: previousEndID,
                    current: manager.payjoinStatus
                )
            }
            .onChange(of: manager.sendFlowErrorAlert, sendFlowErrorChanged)
            .presentingAlert(
                resultAlertBinding,
                context: confirmationAlertContext,
                defaultTitle: "Error Broadcasting!"
            )
        }
    }

    /// A fee bump goes on to the Sped Up screen, any other send shows the sent alert
    private func sent(txId: TxId) {
        sendState = .sent

        guard feeBump != nil else {
            confirmationAlertState = .init(.sent(id))
            return
        }

        withAnimation { spedUp = feeBumpBroadcast(txId: txId, details: details) }
    }

    private func confirmSend() {
        guard sendState == .idle, ownPayjoinStatus == nil, manager.sendFlowErrorAlert == nil else { return }

        sendState = .sending
        previousEndID = manager.endedPayjoin?.id
        Task { await sendTransaction() }
    }

    private func lockForSendConfirmation() {
        sendConfirmationLock = auth.lockForSendConfirmation()
    }

    /// Gives back only this screen's lock, any other lock still needs authentication
    private func handleDisappear() {
        lockingTask?.cancel()
        guard let sendConfirmationLock else { return }

        auth.releaseSendConfirmationLock(sendConfirmationLock)
        self.sendConfirmationLock = nil
    }

    /// Cancels only the wait for the receiver; the wallet broadcasts the normal transaction at once
    private func sendWithoutPayjoin(_ sessionId: PayjoinSessionId) {
        manager.dispatch(action: .cancelPayjoin(sessionId))
    }

    private func payjoinStatusChanged(_: PayjoinStatus?, _: PayjoinStatus?) {
        guard let status = ownPayjoinStatus else { return }

        switch status {
        // the session id is new to this screen, so a status naming it means this payment started
        case .negotiating, .broadcasting, .settling:
            if case .idle = sendState { sendState = .sending }

        // a fallback is a normal send, not an error
        case let .completed(sessionId: _, txid: _, kind: kind, feePaid: feePaid):
            if case .sent = sendState { return }

            sendState = .sent
            confirmationAlertState = .init(payjoinSentAlert(kind: kind, feePaid: feePaid))

        case .noPendingRecord, .recoveryRequired:
            break
        }
    }

    /// The success alert for a completed Payjoin session, which names its fee when the wallet
    /// could work it out
    private func payjoinSentAlert(
        kind: PayjoinTransactionKind,
        feePaid: PayjoinFeePaid?
    ) -> SendFlowConfirmAlertState {
        guard let feePaid else {
            return switch kind {
            case .proposal: .sent(id)
            case .fallback: .sentWithoutPayjoin(id)
            }
        }

        return .sentWithPayjoinFee(
            id,
            PayjoinSentFee(kind: kind, feePaid: feePaid, format: manager.sendFlowAmountFmt)
        )
    }

    private func sendFlowErrorChanged(
        _: TaggedItem<PaymentFailure>?,
        _ alert: TaggedItem<PaymentFailure>?
    ) {
        sendState.paymentWarningChanged(alert)
    }

    @MainActor
    private func sendTransaction() async {
        do {
            switch input {
            case let .signedTransaction(txn):
                try await manager.broadcastTransaction(txn, approved: details)
                sent(txId: txn.txId())
            case .signedPsbt:
                guard let finalizedTransaction else {
                    throw SendConfirmationError.unfinalizedSignedPsbt
                }
                try await manager.broadcastTransaction(finalizedTransaction, approved: details)
                sent(txId: finalizedTransaction.txId())
            case .unsigned:
                let mode = paymentMode
                try await manager.initiatePayment(details: details, mode: mode)

                // for payjoin, stay in .sending until its session completes
                if case .payjoin = mode { return }
                sent(txId: details.id())
            }
        } catch WalletManagerError.PayjoinSessionError where payjoinSessionId != nil {
            let warning = SendFlowErrorAlert.recoveryStateNotSaved
            sendState = .error(warning.localizedMessage)
            manager.reportPaymentFailure(.wallet(warning), from: confirmationID)
        } catch {
            Log.error("Failed to send transaction: \(error)")
            let failure = PaymentFailure(error)
            sendState = .error(failure.localizedMessage)
            manager.reportPaymentFailure(failure, from: confirmationID)
        }
    }
}

private struct SendFlowFinalizePsbtView: View {
    @Environment(AppManager.self) private var app

    let manager: WalletManager
    let details: ConfirmDetails
    let psbt: Psbt
    @Binding var finalizedTransaction: BitcoinTransaction?

    var body: some View {
        FullPageLoadingView()
            .task { await finalizePsbt() }
    }

    private func finalizePsbt() async {
        do {
            finalizedTransaction = try await manager.finalizePsbt(psbt, approved: details)
        } catch let error as WalletManagerError {
            app.alertState = .init(.general(
                title: "Unable to finalize transaction",
                message: error.description
            ))
        } catch {
            app.alertState = .init(.general(
                title: "Unknown error",
                message: error.localizedDescription
            ))
        }
    }
}

private struct SendFlowConfirmationContent: View {
    @Bindable var manager: WalletManager

    let details: ConfirmDetails
    let recipient: TransferRecipient?
    let feeBump: FeeBumpConfirmContext?
    let prices: PriceResponse?
    let fiatAmount: String
    @Binding var showingMenu: Bool
    let sendState: SendState
    @Binding var lockingTask: Task<Void, Never>?
    let walletType: WalletType
    let payjoin: SendFlowPayjoinChoice?
    let payjoinWaiting: PayjoinNegotiation?
    let confirmSend: () -> Void
    let lockWallet: () -> Void
    let sendWithoutPayjoin: (PayjoinSessionId) -> Void

    var body: some View {
        VStack(spacing: 0) {
            SendFlowHeaderView(manager: manager, amount: manager.balance.spendable())

            GeometryReader { geometry in
                SendFlowConfirmationBody(
                    manager: manager,
                    details: details,
                    recipient: recipient,
                    feeBump: feeBump,
                    prices: prices,
                    fiatAmount: fiatAmount,
                    showingMenu: $showingMenu,
                    sendState: sendState,
                    lockingTask: $lockingTask,
                    walletType: walletType,
                    payjoin: payjoin,
                    payjoinWaiting: payjoinWaiting,
                    confirmSend: confirmSend,
                    lockWallet: lockWallet,
                    sendWithoutPayjoin: sendWithoutPayjoin,
                    size: geometry.size
                )
            }
        }
    }
}

private struct SendFlowConfirmationBody: View {
    @Bindable var manager: WalletManager

    let details: ConfirmDetails
    let recipient: TransferRecipient?
    let feeBump: FeeBumpConfirmContext?
    let prices: PriceResponse?
    let fiatAmount: String
    @Binding var showingMenu: Bool
    let sendState: SendState
    @Binding var lockingTask: Task<Void, Never>?
    let walletType: WalletType
    let payjoin: SendFlowPayjoinChoice?
    let payjoinWaiting: PayjoinNegotiation?
    let confirmSend: () -> Void
    let lockWallet: () -> Void
    let sendWithoutPayjoin: (PayjoinSessionId) -> Void
    let size: CGSize

    var body: some View {
        // the swipe control scrolls with the details, and filling the visible height keeps it at
        // the bottom of the screen whenever the details are short enough to fit
        ScrollView {
            FillHeightLayout(minHeight: size.height) {
                content
            }
        }
        .scrollIndicators(.hidden)
        .background(Color.coveBg)
    }

    private var content: some View {
        VStack(spacing: 0) {
            VStack(spacing: 24) {
                SendFlowConfirmationSummary(
                    manager: manager,
                    details: details,
                    isFeeBump: feeBump != nil,
                    fiatAmount: fiatAmount,
                    showingMenu: $showingMenu
                )

                SendFlowAccountSection(manager: manager)
                    .padding(.top)

                Divider()

                SendFlowDetailsView(
                    manager: manager,
                    details: details,
                    prices: prices,
                    recipient: recipient,
                    payjoinSwitch: payjoin.map {
                        // the payment's mode is fixed once sending starts
                        SendFlowPayjoinSwitch(isOn: $0.$usePayjoin, isLocked: sendState != .idle)
                    },
                    payjoinFeeContribution: payjoin?.feeContribution,
                    feeBump: feeBump
                )
            }

            Spacer(minLength: 0)

            SendFlowConfirmationFooter(
                sendState: sendState,
                lockingTask: $lockingTask,
                swipePrompt: feeBump == nil ? "Swipe to Send" : "Swipe to confirm new fee",
                idleWarningID: sendState == .idle ? manager.sendFlowErrorAlert?.id : nil,
                walletType: walletType,
                payjoinWaiting: payjoinWaiting,
                confirmSend: confirmSend,
                lockWallet: lockWallet,
                sendWithoutPayjoin: sendWithoutPayjoin
            )
        }
        .padding(.horizontal)
    }
}

/// A Payjoin payment's per-payment switch and what it offers while the switch is on
private struct SendFlowPayjoinChoice {
    let intent: PayjoinIntent
    @Binding var usePayjoin: Bool

    /// The fee help the confirm screen shows, nil when the payment offers none or Payjoin is off
    var feeContribution: PayjoinFeeContribution? {
        usePayjoin ? intent.feeContribution : nil
    }
}

private struct SendFlowConfirmationSummary: View {
    @Bindable var manager: WalletManager

    let details: ConfirmDetails
    let isFeeBump: Bool
    let fiatAmount: String
    @Binding var showingMenu: Bool

    var body: some View {
        VStack(spacing: 24) {
            SendFlowConfirmationTitle(isFeeBump: isFeeBump)
                .padding(.top, 10)

            SendFlowConfirmationAmount(
                amount: manager.amountFmt(details.sendingAmount()),
                unit: manager.walletMetadata.selectedUnit,
                fiatAmount: fiatAmount,
                showingMenu: $showingMenu,
                selectSats: selectSats,
                selectBtc: selectBtc
            )
        }
    }

    private func selectSats() {
        manager.dispatch(action: .updateUnit(.sat))
        showingMenu = false
    }

    private func selectBtc() {
        manager.dispatch(action: .updateUnit(.btc))
        showingMenu = false
    }
}

private struct SendFlowConfirmationTitle: View {
    let isFeeBump: Bool

    var body: some View {
        VStack(spacing: 8) {
            HStack {
                Text(isFeeBump ? "Speed Up" : "You're sending")
                    .font(.headline)
                    .fontWeight(.bold)
                    .accessibilityIdentifier("sendFlowConfirm.title")

                Spacer()
            }
            .padding(.top, 6)

            HStack {
                Text("The amount they will receive")
                    .font(.footnote)
                    .foregroundStyle(.secondary.opacity(0.80))
                    .fontWeight(.medium)
                Spacer()
            }
        }
    }
}

private struct SendFlowConfirmationAmount: View {
    let amount: String
    let unit: Unit
    let fiatAmount: String
    @Binding var showingMenu: Bool
    let selectSats: () -> Void
    let selectBtc: () -> Void

    var body: some View {
        VStack(spacing: 8) {
            HStack(alignment: .bottom) {
                Spacer()

                Text(amount)
                    .frame(minWidth: screenWidth / 2)
                    .font(.system(size: 48, weight: .bold))
                    .minimumScaleFactor(0.01)
                    .lineLimit(1)
                    .multilineTextAlignment(.center)
                    .accessibilityIdentifier("sendFlowConfirm.amount")

                SendFlowConfirmationUnitSelector(
                    unit: unit,
                    showingMenu: $showingMenu,
                    selectSats: selectSats,
                    selectBtc: selectBtc
                )
            }
            .frame(alignment: .center)

            Text(fiatAmount)
                .font(.title3)
                .foregroundColor(.secondary)
        }
        .padding(.top, 8)
    }
}

private struct SendFlowConfirmationUnitSelector: View {
    let unit: Unit
    @Binding var showingMenu: Bool
    let selectSats: () -> Void
    let selectBtc: () -> Void

    var body: some View {
        Button(action: toggleMenu) {
            HStack(spacing: 0) {
                Text(unit == .sat ? "sats" : "btc")

                Image(systemName: "chevron.down")
                    .font(.caption)
                    .fontWeight(.bold)
                    .padding(.top, 2)
                    .padding(.leading, 4)
            }
            .frame(alignment: .trailing)
        }
        .foregroundStyle(.primary)
        .padding(.vertical, 10)
        .padding(.leading, 16)
        .accessibilityIdentifier("sendFlowConfirm.unit")
        .popover(isPresented: $showingMenu) {
            SendFlowConfirmationUnitMenu(
                selectSats: selectSats,
                selectBtc: selectBtc
            )
        }
    }

    private func toggleMenu() {
        showingMenu.toggle()
    }
}

private struct SendFlowConfirmationUnitMenu: View {
    let selectSats: () -> Void
    let selectBtc: () -> Void

    var body: some View {
        VStack(alignment: .center, spacing: 0) {
            Button("sats", action: selectSats)
                .padding(12)
                .buttonStyle(.plain)

            Divider()

            Button("btc", action: selectBtc)
                .padding(12)
                .buttonStyle(.plain)
        }
        .padding(.vertical, 8)
        .padding(.horizontal, 12)
        .frame(minWidth: 120, maxWidth: 200)
        .presentationCompactAdaptation(.popover)
        .foregroundStyle(.primary.opacity(0.8))
    }
}

private struct SendFlowConfirmationFooter: View {
    let sendState: SendState
    @Binding var lockingTask: Task<Void, Never>?

    let swipePrompt: String
    let idleWarningID: UUID?

    let walletType: WalletType
    let payjoinWaiting: PayjoinNegotiation?
    let confirmSend: () -> Void
    let lockWallet: () -> Void
    let sendWithoutPayjoin: (PayjoinSessionId) -> Void

    var body: some View {
        // the body pads its content horizontally, so the card and the control share its insets
        VStack(spacing: 16) {
            if let payjoinWaiting {
                PayjoinWaitingCard(
                    negotiation: payjoinWaiting,
                    sendWithoutPayjoin: sendWithoutPayjoin
                )
                .id(payjoinWaiting.sessionId)
            }

            // only the confirmation can retire a payment, including after a delayed error reset
            SwipeToSendView(
                sendState: .constant(sendState),
                prompt: swipePrompt,
                onConfirm: confirmSend
            )
            // discard a completed drag when a pending warning prevented initiation
            .id(idleWarningID)
        }
        .padding(.top, sendConfirmationActionTopPadding)
        .padding(.bottom, sendConfirmationActionBottomPadding)
        .onAppear(perform: lockAfterAppearance)
    }

    private func lockAfterAppearance() {
        lockingTask = Task {
            try? await Task.sleep(for: .milliseconds(50))
            if Task.isCancelled { return }

            if walletType == .hot { lockWallet() }
        }
    }
}

private enum SendConfirmationError: LocalizedError {
    case unfinalizedSignedPsbt

    var errorDescription: String? {
        "Unable to finalize transaction"
    }
}

#if DEBUG
    #Preview {
        struct Container: View {
            @State private var metadata: WalletMetadata
            @State private var manager: WalletManager?

            init() {
                var metadata = WalletMetadata(preview: true)
                metadata.selectedUnit = .sat

                self.metadata = metadata
                self.manager = nil
            }

            var body: some View {
                NavigationStack {
                    AsyncPreview {
                        Group {
                            if let manager {
                                SendFlowConfirmScreen(
                                    id: WalletId(),
                                    manager: manager,
                                    details: confirmDetailsPreviewNew(),
                                    input: .unsigned(mode: .standard),
                                    feeBump: nil
                                )
                                .environment(AppManager.shared)
                                .environment(AuthManager.shared)
                                .environment(
                                    SendFlowPresenter(app: AppManager.shared, manager: manager)
                                )
                            }
                        }
                    }
                    .task {
                        manager = WalletManager(preview: .only, metadata)
                        manager?.dispatch(action: .updateUnit(.sat))
                    }
                }
            }
        }

        return Container()
    }
#endif

#Preview("large") {
    AsyncPreview {
        SendFlowConfirmScreen(
            id: WalletId(),
            manager: WalletManager(preview: .only),
            details: confirmDetailsPreviewNew(),
            input: .unsigned(mode: .standard),
            feeBump: nil
        )
        .environment(AppManager.shared)
        .environment(AuthManager.shared)
        .environment(
            SendFlowPresenter(
                app: AppManager.shared,
                manager: WalletManager(preview: .only)
            )
        )
    }
}
