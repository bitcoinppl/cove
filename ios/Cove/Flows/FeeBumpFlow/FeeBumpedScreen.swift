//
//  FeeBumpedScreen.swift
//  Cove
//
//  Created by Praveen Perera on 11/23/26.
//

import SwiftUI

/// Shown once a fee bump's replacement is broadcast, in place of the send flow's sent alert
///
/// The confirm screen swaps to it rather than pushing it, see `FeeBumpBroadcast`
struct FeeBumpedScreen: View {
    @Environment(AppManager.self) private var app
    @Environment(\.colorScheme) private var colorScheme

    let broadcast: FeeBumpBroadcast
    let previousFee: Amount
    let manager: WalletManager
    let child: ChildPayment?

    var body: some View {
        VStack(spacing: 16) {
            GeometryReader { bounds in
                ScrollView {
                    VStack(spacing: 32) {
                        FeeBumpRipple()
                        FeeBumpPendingStatus()

                        if let child {
                            Text("Combined rate: \(broadcast.feeRate.satsPerVbyteString()) · up to \(child.ancestorVbytes + child.childVbytes) vB")
                                .font(.subheadline)
                        }

                        if let speed = broadcast.confirmationSpeed() {
                            FeeBumpEstimate(speed: speed)
                        }

                        BroadcastFeeSummary(
                            previousFee: previousFee,
                            newFee: broadcast.fee,
                            fiat: FeeBumpFiat(app: app, manager: manager)
                        )
                    }
                    .multilineTextAlignment(.center)
                    .padding(.horizontal, 24)
                    .padding(.vertical, 16)
                    .frame(maxWidth: .infinity, minHeight: bounds.size.height)
                }
                .scrollBounceBehavior(.basedOnSize)
            }

            Button("Done") { app.loadAndReset(to: .selectedWallet(manager.id)) }
                .buttonStyle(DarkButtonStyle())
                .padding(.horizontal)
                .accessibilityIdentifier("spedUp.done")
        }
        .padding(.bottom)
        .background(FeeBumpedBackground(colorScheme: colorScheme))
        .navigationBarBackButtonHidden()
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("spedUp.screen")
    }
}

private struct FeeBumpPendingStatus: View {
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        VStack(spacing: 12) {
            Text("Transaction sped up")
                .font(.title.bold())
                .accessibilityIdentifier("spedUp.title")

            HStack(spacing: 6) {
                Image(systemName: "clock")
                    .accessibilityHidden(true)
                Text("Waiting for confirmation")
            }
            .font(.subheadline.weight(.semibold))
            .foregroundStyle(colorScheme == .dark ? Color.orange : Color(red: 0.58, green: 0.28, blue: 0))
            .padding(.horizontal, 14)
            .padding(.vertical, 8)
            .background(.orange.opacity(0.13), in: Capsule())
        }
    }
}

private struct FeeBumpEstimate: View {
    let speed: FeeSpeed

    var body: some View {
        VStack(spacing: 6) {
            Group {
                if case let .custom(minutes) = speed, minutes < 60 {
                    Text("~\(minutes) min")
                } else {
                    Text(speed.duration)
                }
            }
            .font(.largeTitle.bold())
            .accessibilityIdentifier("spedUp.estimate")

            Text("Estimated time to confirmation")
                .font(.subheadline)
                .foregroundStyle(.secondary)
        }
    }
}

private struct BroadcastFeeSummary: View {
    let previousFee: Amount
    let newFee: Amount
    let fiat: FeeBumpFiat

    var body: some View {
        let cost = fiat.cost(originalFee: previousFee, newFee: newFee)

        VStack(spacing: 14) {
            BroadcastFeeRow(title: "Network fee") {
                VStack(alignment: .trailing, spacing: 3) {
                    Text("\(previousFee.satsString()) → \(newFee.satsString()) sats")
                        .accessibilityLabel("From \(previousFee.satsString()) to \(newFee.satsString()) sats")
                        .accessibilityIdentifier("spedUp.fee")

                    if let cost {
                        Text("≈ \(cost.newFee)")
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                }
            }

            Divider()

            BroadcastFeeRow(title: "Additional cost") {
                Text("\(additional.satsString()) sats")
                    .accessibilityIdentifier("spedUp.additionalCost")
            }
        }
        .font(.subheadline)
        .padding(16)
        .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 18))
    }

    private var additional: Amount {
        let total = newFee.asSats()
        return Amount.fromSat(sats: total - min(previousFee.asSats(), total))
    }
}

private struct BroadcastFeeRow<Value: View>: View {
    let title: String
    @ViewBuilder let value: () -> Value

    var body: some View {
        ViewThatFits(in: .horizontal) {
            HStack(alignment: .firstTextBaseline) {
                Text(title).foregroundStyle(.secondary)
                Spacer(minLength: 8)
                value().fontWeight(.semibold)
            }

            VStack(alignment: .trailing, spacing: 4) {
                Text(title).foregroundStyle(.secondary)
                value().fontWeight(.semibold)
            }
            .frame(maxWidth: .infinity, alignment: .trailing)
        }
    }
}

private struct FeeBumpRipple: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var expanded = false

    var body: some View {
        ZStack {
            ForEach(0 ..< 3) { index in
                let size = CGFloat(112 + index * 26)

                Circle()
                    .stroke(.orange.opacity(0.36 - Double(index) * 0.10), lineWidth: 1.5)
                    .frame(width: size, height: size)
                    .scaleEffect(expanded || reduceMotion ? 1 : 0.55)
                    .animation(reduceMotion ? nil : .easeOut(duration: 0.5).delay(Double(index) * 0.08), value: expanded)
            }

            Image(systemName: "chevron.up.2")
                .font(.system(size: 38, weight: .bold))
                .foregroundStyle(.white)
                .offset(y: expanded || reduceMotion ? 0 : 10)
                .animation(reduceMotion ? nil : .easeOut(duration: 0.35), value: expanded)
                .frame(width: 90, height: 90)
                .background(.orange, in: Circle())
        }
        .accessibilityHidden(true)
        .onAppear { expanded = true }
    }
}

private struct FeeBumpedBackground: View {
    let colorScheme: ColorScheme

    var body: some View {
        ZStack {
            Color.coveBg

            Image(.transactionDetailsPattern)
                .resizable()
                .aspectRatio(contentMode: .fill)
                .opacity(colorScheme == .light ? 0.40 : 1)
        }
        .ignoresSafeArea()
    }
}

/// Formats fee amounts in the user's fiat currency for the fee bump screens
struct FeeBumpFiat {
    let app: AppManager
    let manager: WalletManager

    /// The amount in fiat, `nil` until prices load
    func callAsFunction(_ amount: Amount) -> String? {
        guard let prices = app.prices else {
            app.dispatch(action: .updateFiatPrices)
            return nil
        }

        return manager.convertAndDisplayFiat(amount: amount, prices: prices)
    }

    /// The amount in fiat as an approximation, such as "≈ $1.07 USD"
    func approximate(_ amount: Amount) -> String? {
        self(amount).map { "≈ \($0)" }
    }

    /// The cost rows of a bump from `originalFee` to `newFee` in fiat, whose
    /// current fee and additional cost add up to the new fee, `nil` until prices load
    func cost(originalFee: Amount, newFee: Amount) -> FeeBumpFiatCost? {
        guard let prices = app.prices else {
            app.dispatch(action: .updateFiatPrices)
            return nil
        }

        return manager.feeBumpFiatCost(originalFee: originalFee, newFee: newFee, prices: prices)
    }
}
