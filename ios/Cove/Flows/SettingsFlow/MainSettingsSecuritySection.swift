import SwiftUI

struct MainSettingsSecuritySection: View {
    let canUseBiometrics: Bool
    let toggleBiometric: Binding<Bool>
    let togglePin: Binding<Bool>
    let toggleWipeMePin: Binding<Bool>
    let toggleDecoyPin: Binding<Bool>
    let trickPinNotice: DuplicateTrickPin?
    let onChangePin: () -> Void
    let onDismissTrickPinNotice: () -> Void

    var body: some View {
        Section("Security") {
            if let trickPinNotice {
                TrickPinNoticeRow(notice: trickPinNotice, onDismiss: onDismissTrickPinNotice)
            }

            if canUseBiometrics {
                SettingsToggle(title: "Enable FaceID", symbol: "faceid", item: toggleBiometric)
            }

            SettingsToggle(title: "Enable PIN", symbol: "lock", item: togglePin)

            if togglePin.wrappedValue {
                SettingsRow(title: String(localized: "Change PIN"), symbol: "lock.open.rotation") {
                    onChangePin()
                }
                .foregroundStyle(.link)

                SettingsToggle(
                    title: "Enable Wipe Data PIN",
                    symbol: "exclamationmark.lock.fill",
                    item: toggleWipeMePin
                )

                SettingsToggle(
                    title: "Enable Decoy PIN",
                    symbol: "theatermasks",
                    item: toggleDecoyPin
                )
            }
        }
    }
}

/// Says which trick PINs an unlock turned off for matching the app PIN, until the user dismisses it
private struct TrickPinNoticeRow: View {
    let notice: DuplicateTrickPin
    let onDismiss: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Label(notice.notice(), systemImage: "exclamationmark.triangle.fill")
                .font(.footnote)
                .foregroundStyle(.primary)

            Button("Dismiss", action: onDismiss)
                .font(.footnote.weight(.semibold))
                .buttonStyle(.borderless)
                .accessibilityIdentifier("settings.trickPinNotice.dismiss")
        }
        .padding(.vertical, 4)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("settings.trickPinNotice")
    }
}
