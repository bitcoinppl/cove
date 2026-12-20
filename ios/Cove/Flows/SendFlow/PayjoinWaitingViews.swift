//
//  PayjoinWaitingViews.swift
//  Cove
//

import SwiftUI

/// A Payjoin payment waiting for its receiver, with the Unix time its wait ends
struct PayjoinNegotiation: Equatable {
    let sessionId: PayjoinSessionId
    let expiresAtSecs: UInt64
}

extension PayjoinStatus {
    /// The session that owns progress or a completed payment
    var sessionId: PayjoinSessionId? {
        if case let .completed(sessionId, _, _, _) = self { return sessionId }
        return progressSession
    }

    /// Only observed progress can identify which payment stopped
    var progressSession: PayjoinSessionId? {
        switch self {
        case .noPendingRecord, .recoveryRequired, .completed:
            nil
        case let .negotiating(sessionId: sessionId, expiresAtSecs: _):
            sessionId
        case let .broadcasting(sessionId: sessionId, txid: _, kind: _):
            sessionId
        case let .settling(sessionId):
            sessionId
        }
    }

    func endsProgress(for session: PayjoinSessionId) -> Bool {
        switch self {
        case .noPendingRecord: true
        case let .recoveryRequired(id): id == nil || id == session
        default: false
        }
    }

    /// The payment's wait for its receiver, nil unless it is still negotiating
    var negotiation: PayjoinNegotiation? {
        guard case let .negotiating(sessionId: sessionId, expiresAtSecs: expiresAtSecs) = self
        else { return nil }

        return PayjoinNegotiation(sessionId: sessionId, expiresAtSecs: expiresAtSecs)
    }
}

private func secondsUntil(_ expiresAtSecs: UInt64) -> Int64 {
    max(0, Int64(expiresAtSecs) - Int64(Date().timeIntervalSince1970))
}

private func formatCountdown(_ seconds: Int64) -> String {
    "\(seconds / 60):" + String(format: "%02lld", seconds % 60)
}

/// Ticks `secondsLeft` once a second until `expiresAtSecs`, a Unix time
///
/// The ticker runs in `.task`, which SwiftUI cancels when the view disappears
private struct PayjoinCountdown: ViewModifier {
    let expiresAtSecs: UInt64
    @Binding var secondsLeft: Int64

    func body(content: Content) -> some View {
        content.task(id: expiresAtSecs) {
            secondsLeft = secondsUntil(expiresAtSecs)

            while secondsLeft > 0, !Task.isCancelled {
                // wake on the next wall clock second so the display never skips a second
                let millisIntoSecond = Int(Date().timeIntervalSince1970 * 1000) % 1000
                try? await Task.sleep(for: .milliseconds(1000 - millisIntoSecond))
                if Task.isCancelled { return }

                secondsLeft = secondsUntil(expiresAtSecs)
            }
        }
    }
}

/// A clock change can take the countdown to zero while the wallet still negotiates
/// Only a cancellation request changes the countdown to a sending note
///
/// The note never claims a fallback: a proposal the receiver signed before the cancel reached the
/// wallet still goes out, and only the broadcast status says which transaction did
private struct PayjoinCountdownText: View {
    let secondsLeft: Int64
    let cancelRequested: Bool

    var body: some View {
        Group {
            if cancelRequested {
                Text("Sending payment…")
            } else {
                Text("\(formatCountdown(secondsLeft)) left")
            }
        }
        .foregroundStyle(.secondary)
        .monospacedDigit()
    }
}

/// The confirm screen's waiting state while the receiver may still join its Payjoin payment
///
/// `sendWithoutPayjoin` receives the session to cancel; the wallet then broadcasts the normal
/// transaction at once. Give each session its own view identity with `.id(sessionId)`
struct PayjoinWaitingCard: View {
    let negotiation: PayjoinNegotiation
    let sendWithoutPayjoin: (PayjoinSessionId) -> Void

    @State private var secondsLeft: Int64
    @State private var cancelRequested = false

    init(
        negotiation: PayjoinNegotiation,
        sendWithoutPayjoin: @escaping (PayjoinSessionId) -> Void
    ) {
        self.negotiation = negotiation
        self.sendWithoutPayjoin = sendWithoutPayjoin
        _secondsLeft = State(initialValue: secondsUntil(negotiation.expiresAtSecs))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 10) {
                ProgressView()
                    .controlSize(.small)

                Text("Waiting for the receiver")
                    .font(.subheadline)
                    .fontWeight(.semibold)

                Spacer(minLength: 8)

                PayjoinCountdownText(
                    secondsLeft: secondsLeft,
                    cancelRequested: cancelRequested
                )
                .font(.footnote)
            }

            Text(
                "The receiver can join this payment with Payjoin. If they don't in time, Cove sends it as a normal transaction."
            )
            .font(.footnote)
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)

            Button("Send without Payjoin", action: cancel)
                .font(.subheadline)
                .fontWeight(.semibold)
                .disabled(cancelRequested)
                .padding(.top, 4)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.secondarySystemBackground, in: RoundedRectangle(cornerRadius: 16))
        .modifier(PayjoinCountdown(expiresAtSecs: negotiation.expiresAtSecs, secondsLeft: $secondsLeft))
    }

    private func cancel() {
        cancelRequested = true
        sendWithoutPayjoin(negotiation.sessionId)
    }
}

/// A small wallet screen notice for a Payjoin payment still in progress, such as one resumed
/// after a relaunch once its confirm screen is gone
///
/// Shows only an active payment
struct PayjoinPendingBanner: View {
    let status: PayjoinStatus?
    let sendWithoutPayjoin: (PayjoinSessionId) -> Void

    var body: some View {
        switch status {
        case let .negotiating(sessionId: sessionId, expiresAtSecs: expiresAtSecs):
            PayjoinPendingNegotiationRow(
                negotiation: PayjoinNegotiation(sessionId: sessionId, expiresAtSecs: expiresAtSecs),
                sendWithoutPayjoin: sendWithoutPayjoin
            )
            .id(sessionId)

        // the broadcasting status names the transaction, so only now can it say fallback
        case let .broadcasting(sessionId: _, txid: _, kind: kind):
            progress(kind == .fallback ? "Sending without Payjoin…" : "Sending payment…")

        case .settling:
            progress("Sending payment…")

        case nil, .noPendingRecord, .recoveryRequired, .completed:
            EmptyView()
        }
    }

    private func progress(_ label: LocalizedStringKey) -> some View {
        HStack(spacing: 10) {
            ProgressView()
                .controlSize(.small)

            Text(label)
                .font(.footnote)

            Spacer()
        }
        .padding(.horizontal)
        .padding(.vertical, 14)
        .frame(maxWidth: .infinity)
        .background(Color.secondarySystemBackground)
    }
}

private struct PayjoinPendingNegotiationRow: View {
    let negotiation: PayjoinNegotiation
    let sendWithoutPayjoin: (PayjoinSessionId) -> Void

    @State private var secondsLeft: Int64
    @State private var cancelRequested = false

    init(
        negotiation: PayjoinNegotiation,
        sendWithoutPayjoin: @escaping (PayjoinSessionId) -> Void
    ) {
        self.negotiation = negotiation
        self.sendWithoutPayjoin = sendWithoutPayjoin
        _secondsLeft = State(initialValue: secondsUntil(negotiation.expiresAtSecs))
    }

    var body: some View {
        HStack(spacing: 10) {
            ProgressView()
                .controlSize(.small)

            VStack(alignment: .leading, spacing: 2) {
                Text("Payjoin payment waiting for the receiver")
                    .font(.footnote)
                    .fontWeight(.semibold)

                PayjoinCountdownText(
                    secondsLeft: secondsLeft,
                    cancelRequested: cancelRequested
                )
                .font(.caption)
            }

            Spacer(minLength: 8)

            Button("Send without Payjoin", action: cancel)
                .font(.footnote)
                .fontWeight(.semibold)
                .disabled(cancelRequested)
        }
        .padding(.horizontal)
        .padding(.vertical, 10)
        .frame(maxWidth: .infinity)
        .background(Color.secondarySystemBackground)
        .modifier(PayjoinCountdown(expiresAtSecs: negotiation.expiresAtSecs, secondsLeft: $secondsLeft))
    }

    private func cancel() {
        cancelRequested = true
        sendWithoutPayjoin(negotiation.sessionId)
    }
}

#Preview("Waiting card") {
    PayjoinWaitingCard(
        negotiation: PayjoinNegotiation(
            sessionId: "preview",
            expiresAtSecs: UInt64(Date().timeIntervalSince1970) + 300
        ),
        sendWithoutPayjoin: { _ in }
    )
    .padding()
}

#Preview("Wallet banner") {
    PayjoinPendingBanner(
        status: .negotiating(
            sessionId: "preview",
            expiresAtSecs: UInt64(Date().timeIntervalSince1970) + 300
        ),
        sendWithoutPayjoin: { _ in }
    )
}
