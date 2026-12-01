import SwiftUI

/// A one-line Tor status at the bottom of Settings and the sidebar while Tor is on, which opens
/// the Tor screen when tapped
struct TorConnectionStatusLine: View {
    let status: TorStatus
    let textColor: Color
    let identifier: String
    let openTor: () -> Void

    var body: some View {
        if let line = TorConnectionLine(status) {
            Button(action: openTor) {
                HStack(spacing: 8) {
                    Circle()
                        .fill(line.dotColor)
                        .frame(width: 8, height: 8)

                    Text(line.title)
                        .font(.footnote)
                        .foregroundStyle(textColor)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityElement(children: .ignore)
            .accessibilityLabel(line.title)
            .accessibilityAddTraits(.isButton)
            .accessibilityIdentifier(identifier)
        }
    }
}

/// What the line says for a status, nil while Tor is off so the line hides
private struct TorConnectionLine {
    let title: String
    let dotColor: Color

    init?(_ status: TorStatus) {
        switch status {
        case .off:
            return nil
        case let .starting(percent):
            title = "Connecting to Tor… \(percent)%"
            dotColor = .statusWarning
        case .ready:
            title = "Connected via Tor"
            dotColor = .statusSuccess
        case .usingProxy:
            title = "Using your Tor proxy"
            dotColor = .statusSuccess
        case .failed:
            title = "Tor isn't connected"
            dotColor = .statusError
        }
    }
}
