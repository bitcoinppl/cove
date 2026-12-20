//
//  SendFlowDetailsView.swift
//  Cove
//
//  Created by Praveen Perera on 11/21/24.
//

import SwiftUI

struct SendFlowDetailsView: View {
    @Environment(AppManager.self) private var app
    @Environment(SendFlowPresenter.self) private var presenter

    // args
    let manager: WalletManager
    let details: ConfirmDetails
    @State var prices: PriceResponse?

    /// The picked wallet the send pays, shown in place of the bare address
    var recipient: TransferRecipient? = nil

    /// The per-payment Payjoin switch, nil for a payment that cannot use Payjoin
    var payjoinSwitch: SendFlowPayjoinSwitch? = nil

    /// What a Payjoin payment offers toward the receiver's coin, nil when it offers nothing or is
    /// sent without Payjoin
    var payjoinFeeContribution: PayjoinFeeContribution? = nil

    /// The pending send this one replaces when it bumps a fee, whose fee shows struck through
    var feeBump: FeeBumpConfirmContext? = nil

    // private
    @State private var presentingInputOutputDetails = false
    @State private var presentationSize: PresentationDetent = .medium

    var metadata: WalletMetadata {
        manager.walletMetadata
    }

    func fiatAmount(_ amount: Amount) -> String {
        guard let prices = prices ?? app.prices else {
            app.dispatch(action: .updateFiatPrices)
            return "---"
        }

        return manager.convertAndDisplayFiat(amount: amount, prices: prices)
    }

    func displayFiatOrBtcAmount(_ amount: Amount) -> String {
        switch metadata.fiatOrBtc {
        case .fiat:
            "≈ \(fiatAmount(amount))"
        case .btc:
            manager.sendFlowAmountFmt(amount)
        }
    }

    /// The most the receiver can take from the change, under the fee
    private var payjoinFeeHelp: String? {
        guard let payjoinFeeContribution else { return nil }
        return "+ up to \(displayFiatOrBtcAmount(payjoinFeeContribution.max())) with Payjoin"
    }

    /// A Payjoin that offers fee help can cost up to its maximum, never less than the plain total
    private var spendingAmount: String {
        guard let payjoinFeeContribution else { return displayFiatOrBtcAmount(details.spendingAmount()) }
        return "up to \(displayFiatOrBtcAmount(payjoinFeeContribution.maxSpendingAmount()))"
    }

    var body: some View {
        VStack(spacing: 12) {
            SendFlowDetailsDestination(recipient: recipient, details: details)
                .padding(.top, 6)
                .onTapGesture { presentingInputOutputDetails = true }

            // above the fee rows its fee help changes
            if let payjoinSwitch {
                SendFlowPayjoinToggle(isOn: payjoinSwitch.$isOn)
                    .disabled(payjoinSwitch.isLocked)
            }

            SendFlowDetailsAmountRows(
                previousFeeAmount: feeBump.map { displayFiatOrBtcAmount($0.previousFee) },
                recipientReceivesLess: feeBump?.recipientReceivesLess.map { "\($0.satsString()) sats" },
                feeAmount: displayFiatOrBtcAmount(details.feeTotal()),
                feePercentage: details.feePercentage(),
                payjoinFeeHelp: payjoinFeeHelp,
                receiveAmount: displayFiatOrBtcAmount(details.sendingAmount()),
                spendingAmount: spendingAmount
            )
            .onTapGesture { manager.dispatch(action: .toggleFiatOrBtc) }
        }
        .onChange(of: app.prices, initial: true) { _, newPrices in
            guard let prices = newPrices else { return }
            self.prices = prices
        }
        .sheet(isPresented: $presentingInputOutputDetails) {
            SendFlowAdvancedDetailsView(manager: manager, details: details)
                .presentationDetents(
                    [.height(300), .height(400), .height(500), .large], selection: $presentationSize
                )
        }
        .onAppear(perform: updatePresentationSize)
    }

    private func updatePresentationSize() {
        let total = details.outputs().count + details.inputs().count
        if total == 3 { presentationSize = .height(300) }
        if total > 3 { presentationSize = .height(400) }
        if total > 5 { presentationSize = .height(500) }
    }
}

private struct SendFlowDetailsDestination: View {
    let recipient: TransferRecipient?
    let details: ConfirmDetails

    var body: some View {
        if let recipient {
            SendFlowDetailsRecipientCard(recipient: recipient)
        } else {
            SendFlowDetailsAddressRow(address: details.sendingTo())
        }
    }
}

/// The user's own wallet a transfer pays, with the address it handed out
private struct SendFlowDetailsRecipientCard: View {
    let recipient: TransferRecipient

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("TO WALLET")
                .font(.caption2)
                .fontWeight(.semibold)
                .tracking(0.6)
                .foregroundStyle(.secondary)

            HStack(spacing: 8) {
                Circle()
                    .fill(Color(recipient.color))
                    .frame(width: 8, height: 8)

                Text(recipient.name)
                    .font(.subheadline)
                    .fontWeight(.semibold)
                    .lineLimit(1)
                    .accessibilityIdentifier("sendFlowConfirm.transferRecipient.name")
            }

            Divider()

            // no line limit: the user compares this address, so the card shows all of it
            Text(address: recipient.address)
                .font(.footnote)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(RoundedRectangle(cornerRadius: 16).fill(Color.systemGray6))
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("sendFlowConfirm.transferRecipient")
    }
}

/// The confirm screen's per-payment Payjoin switch; off sends the payment as a normal transaction
struct SendFlowPayjoinSwitch {
    @Binding var isOn: Bool
    let isLocked: Bool
}

private struct SendFlowPayjoinToggle: View {
    @Binding var isOn: Bool

    var body: some View {
        Toggle(isOn: $isOn) {
            VStack(alignment: .leading, spacing: 2) {
                Text("Payjoin")
                    .font(.footnote)
                    .fontWeight(.semibold)

                Text("Combines a coin from the receiver for better privacy.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .accessibilityIdentifier("sendConfirm.payjoinToggle")
    }
}

private struct SendFlowDetailsAddressRow: View {
    let address: Address

    var body: some View {
        HStack {
            Text("Address")
                .font(.footnote)
                .fontWeight(.medium)
                .foregroundStyle(.secondary)
                .foregroundColor(.primary)

            Spacer()
            Spacer()
            Spacer()
            Spacer()

            Text(address: address)
                .font(.footnote)
                .fontWeight(.semibold)
                .padding(.leading, 60)
                .lineLimit(3)
        }
    }
}

private struct SendFlowDetailsAmountRows: View {
    let previousFeeAmount: String?

    /// How much less the recipient gets when a bump takes its fee from the amount sent
    let recipientReceivesLess: String?

    let feeAmount: String
    let feePercentage: UInt64
    let payjoinFeeHelp: String?
    let receiveAmount: String
    let spendingAmount: String

    var body: some View {
        if let previousFeeAmount {
            HStack {
                Text("Previous Fee")
                    .font(.footnote)
                    .fontWeight(.medium)
                    .foregroundStyle(.secondary)

                Spacer()

                Text(previousFeeAmount)
                    .font(.footnote)
                    .fontWeight(.medium)
                    .foregroundStyle(.secondary)
                    .strikethrough()
            }
            .accessibilityElement(children: .combine)
            .accessibilityIdentifier("sendFlowConfirm.previousFee")
        }

        HStack {
            Text(previousFeeAmount == nil ? "Network Fee" : "New Network Fee")
                .font(.footnote)
                .fontWeight(.medium)
                .foregroundStyle(.secondary)

            Spacer()

            VStack(alignment: .trailing, spacing: 2) {
                Text(feeAmount)
                    .font(.footnote)
                    .fontWeight(feePercentage > 20 ? .bold : .medium)
                    .foregroundStyle(feePercentage > 20 ? .red : .secondary)
                    .accessibilityIdentifier("sendFlowConfirm.fee")

                if let payjoinFeeHelp {
                    Text(payjoinFeeHelp)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("sendConfirm.payjoinFeeHelp")
                }
            }
            .padding(.vertical, 10)
        }

        HStack {
            Text("They'll receive")
            Spacer()
            Text(receiveAmount)
                .accessibilityIdentifier("sendFlowConfirm.receive")
        }
        .font(.footnote)
        .fontWeight(.semibold)

        if let recipientReceivesLess {
            Text("The recipient receives \(recipientReceivesLess) less.")
                .font(.caption)
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, alignment: .trailing)
                .accessibilityIdentifier("sendFlowConfirm.recipientReceivesLess")
        }

        HStack {
            Text("You'll pay")
            Spacer()
            Text(spendingAmount)
                .accessibilityIdentifier("sendFlowConfirm.total")
        }
        .font(.footnote)
        .fontWeight(.semibold)
    }
}

extension WalletManager {
    /// An amount in the wallet's bitcoin unit, labelled the way the send flow labels it
    func sendFlowAmountFmt(_ amount: Amount) -> String {
        let units = walletMetadata.selectedUnit == .sat ? "sats" : "btc"
        return "\(amountFmt(amount)) \(units)"
    }
}

#Preview {
    AsyncPreview {
        SendFlowDetailsView(
            manager: WalletManager(preview: .only),
            details: confirmDetailsPreviewNew(),
            prices: nil
        )
        .padding()
        .environment(AppManager.shared)
        .environment(
            SendFlowPresenter(
                app: AppManager.shared, manager: WalletManager(preview: .only)
            )
        )
    }
}
