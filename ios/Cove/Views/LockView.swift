//
//  LockView.swift
//  Cove
//
//  Created by Praveen Perera on 12/10/24.
//

import LocalAuthentication
import SwiftUI

extension UIApplication {
    func endEditing() {
        sendAction(
            #selector(UIResponder.resignFirstResponder),
            to: nil, from: nil, for: nil
        )
    }
}

private enum Screen {
    case biometric, pin
}

enum LockState: Equatable {
    case locked, unlocked
}

struct LockView<Content: View>: View {
    @Environment(AppManager.self) var app
    @Environment(AuthManager.self) var auth

    /// Args: Lock Properties
    var lockType: AuthType
    var isPinCorrect: (String) async -> Bool
    var showPin: Bool
    var bioMetricUnlockMessage: String

    /// default calllbacks on success and failure
    var onUnlock: (String) -> Void
    var onWrongPin: (String) -> Void

    /// The user cancelled the system's Face ID or passcode prompt
    var onCancel: () -> Void

    @ViewBuilder var content: Content

    // lock state
    private let lockStateBinding: Binding<LockState>?
    @State private var innerLockState: LockState = .locked

    /// back button
    private var backEnabled: Bool
    var _backAction: (() -> Void)?

    /// View Properties
    @State private var animateField: Bool
    @State private var screen: Screen = .biometric

    /// private consts
    private let pinLength: Int

    /// Scene Phase
    @Environment(\.scenePhase) private var phase

    init(
        lockType: AuthType,
        isPinCorrect: @escaping (String) async -> Bool,
        showPin: Bool = false,
        lockState: Binding<LockState>? = nil,
        bioMetricUnlockMessage: String = "Unlock your wallet",
        onUnlock: @escaping (String) -> Void = { _ in },
        onWrongPin: @escaping (String) -> Void = { _ in },
        onCancel: @escaping () -> Void = {},
        backAction: (() -> Void)? = nil,
        @ViewBuilder content: () -> Content
    ) {
        self.lockType = lockType

        lockStateBinding = lockState

        self.isPinCorrect = isPinCorrect
        self.showPin = showPin
        self.bioMetricUnlockMessage = bioMetricUnlockMessage
        self.onUnlock = onUnlock
        self.onWrongPin = onWrongPin
        self.onCancel = onCancel
        self.content = content()

        // back
        let backEnabled =
            if backAction != nil { true } else {
                lockType == .both && isBiometricAvailable
            }

        self.backEnabled = backEnabled
        _backAction = backAction

        // private
        animateField = false
        pinLength = 6
    }

    var backAction: () -> Void {
        if let _backAction { return _backAction }

        if backEnabled {
            return {
                withAnimation {
                    screen = .biometric
                }
            }
        } else {
            return {}
        }
    }

    private var lockState: Binding<LockState> {
        lockStateBinding
            ?? Binding(
                get: { innerLockState },
                set: { innerLockState = $0 }
            )
    }

    var body: some View {
        LockContentLayer(
            content: content,
            lockState: lockState,
            screen: $screen,
            lockType: lockType,
            isPinCorrect: isPinCorrect,
            showPin: showPin,
            pinLength: pinLength,
            backEnabled: backEnabled,
            backAction: backAction,
            onUnlock: onUnlock,
            onWrongPin: onWrongPin,
            unlockWithBiometrics: tryUnlockingView
        )
        .onChange(of: lockState.wrappedValue) { _, state in
            if state == .locked { tryUnlockingView() }
        }
        .onChange(of: phase) { old, phase in
            if old == .inactive, phase == .background, lockType == .both {
                screen = .biometric
            }

            if old == .background, phase == .inactive, lockState.wrappedValue == .locked {
                tryUnlockingView()
            }
        }
        .onAppear {
            tryUnlockingView()
        }
    }

    private func bioMetricUnlock() async throws -> Bool {
        // Lock Context
        let context = LAContext()

        return try await context.evaluatePolicy(
            .deviceOwnerAuthentication,
            localizedReason: bioMetricUnlockMessage
        )
    }

    /// Runs the biometric prompt, logging why it did not unlock
    ///
    /// The lock screen stays up on any failure, so the log is the only record of a system error
    @MainActor
    private func biometricUnlockResult() async -> Bool {
        do {
            return try await bioMetricUnlock()
        } catch let error as LAError {
            if error.code == .userCancel { onCancel() }

            switch error.code {
            case .userCancel, .appCancel, .systemCancel, .userFallback:
                Log.info("biometric unlock cancelled: LAError code=\(error.code.rawValue)")
            default:
                Log.warn("biometric unlock failed: LAError code=\(error.code.rawValue)")
            }

            return false
        } catch {
            Log.warn("biometric unlock failed: \(error.logSummary)")
            return false
        }
    }

    private func tryUnlockingView() {
        guard lockType == .biometric || lockType == .both else { return }
        guard !auth.isUsingBiometrics else { return }
        guard isBiometricAvailable else { return }
        guard lockState.wrappedValue == .locked else { return }

        // Checking and Unlocking View
        Task {
            // Requesting Biometric Unlock
            auth.isUsingBiometrics = true

            if await biometricUnlockResult() {
                await MainActor.run {
                    withAnimation(.snappy, completionCriteria: .logicallyComplete) {
                        lockState.wrappedValue = .unlocked
                    } completion: {
                        auth.isUsingBiometrics = false
                        onUnlock("")
                    }
                }
            } else {
                await MainActor.run { auth.isUsingBiometrics = false }
            }
        }
    }
}

/// Asks for the main credential before a secret export, which only the app PIN or biometrics
/// satisfy: the decoy and wipe data PINs are wrong PINs here, and Cancel closes it
struct MainCredentialVerificationView: View {
    @Environment(\.dismiss) private var dismiss

    let auth: AuthManager
    let onVerified: () -> Void

    @State private var lockState = LockState.locked

    /// read once, so the prompt keeps the credential it opened asking for
    @State private var lockType: AuthType

    init(auth: AuthManager, onVerified: @escaping () -> Void) {
        self.auth = auth
        self.onVerified = onVerified

        // only reached when Rust asks for a credential, so anything else still asks for the PIN
        let lockType: AuthType = switch auth.secretExportAccess() {
        case let .mainCredential(lockType): lockType
        case .trusted: .pin
        }
        _lockType = State(initialValue: lockType)
    }

    var body: some View {
        NavigationStack {
            LockView(
                lockType: lockType,
                isPinCorrect: auth.checkPin,
                lockState: $lockState,
                bioMetricUnlockMessage: "Confirm access to your private key",
                onUnlock: { _ in
                    onVerified()
                    dismiss()
                },
                backAction: { dismiss() }
            ) {
                Color.black
                    .ignoresSafeArea()
            }
            .navigationTitle("Verify Identity")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .navigationBarLeading) {
                    Button("Cancel") {
                        dismiss()
                    }
                }
            }
        }
        .interactiveDismissDisabled()
    }
}

private struct LockContentLayer<Content: View>: View {
    let content: Content
    @Binding var lockState: LockState
    @Binding var screen: Screen
    let lockType: AuthType
    let isPinCorrect: (String) async -> Bool
    let showPin: Bool
    let pinLength: Int
    let backEnabled: Bool
    let backAction: () -> Void
    let onUnlock: (String) -> Void
    let onWrongPin: (String) -> Void
    let unlockWithBiometrics: () -> Void

    var body: some View {
        GeometryReader { geometry in
            // the overlay only covers the content visually, so hide it from VoiceOver while
            // locked; otherwise VoiceOver can still read the screen under it and activate controls.
            // On iOS 26 accessibilityHidden doesn't reach the UIKit views a NavigationStack hosts,
            // which VoiceOver and XCUITest still found under the lock, so the content is also
            // drawn transparent, which UIKit accessibility skips; the opaque overlay covers it anyway
            content
                .frame(width: geometry.size.width, height: geometry.size.height)
                .opacity(lockState == .locked ? 0 : 1)
                .accessibilityHidden(lockState == .locked)

            if lockState == .locked {
                LockOverlay(
                    screen: $screen,
                    lockState: $lockState,
                    lockType: lockType,
                    isPinCorrect: isPinCorrect,
                    showPin: showPin,
                    pinLength: pinLength,
                    backEnabled: backEnabled,
                    backAction: backAction,
                    onUnlock: onUnlock,
                    onWrongPin: onWrongPin,
                    unlockWithBiometrics: unlockWithBiometrics
                )
                .transition(.offset(y: geometry.size.height + 100))
            }
        }
    }
}

private struct LockOverlay: View {
    @Binding var screen: Screen
    @Binding var lockState: LockState
    let lockType: AuthType
    let isPinCorrect: (String) async -> Bool
    let showPin: Bool
    let pinLength: Int
    let backEnabled: Bool
    let backAction: () -> Void
    let onUnlock: (String) -> Void
    let onWrongPin: (String) -> Void
    let unlockWithBiometrics: () -> Void

    var body: some View {
        ZStack {
            Rectangle()
                .fill(.black)
                .ignoresSafeArea()

            LockMethodView(
                screen: $screen,
                lockState: $lockState,
                lockType: lockType,
                isPinCorrect: isPinCorrect,
                showPin: showPin,
                pinLength: pinLength,
                backEnabled: backEnabled,
                backAction: backAction,
                onUnlock: onUnlock,
                onWrongPin: onWrongPin,
                unlockWithBiometrics: unlockWithBiometrics
            )
        }
        .environment(\.colorScheme, .dark)
    }
}

private struct LockMethodView: View {
    @Binding var screen: Screen
    @Binding var lockState: LockState
    let lockType: AuthType
    let isPinCorrect: (String) async -> Bool
    let showPin: Bool
    let pinLength: Int
    let backEnabled: Bool
    let backAction: () -> Void
    let onUnlock: (String) -> Void
    let onWrongPin: (String) -> Void
    let unlockWithBiometrics: () -> Void

    var body: some View {
        switch (screen, lockType, isBiometricAvailable) {
        case (_, .biometric, false):
            LockPermissionsNeededView()

        case (_, .biometric, true), (.biometric, .both, true):
            LockBiometricView(
                lockType: lockType,
                unlock: unlockWithBiometrics,
                showPin: { screen = .pin }
            )

        case (_, .pin, _), (.biometric, .both, false), (.pin, .both, _):
            NumberPadPinView(
                title: "Enter Cove PIN",
                lockState: $lockState,
                isPinCorrect: isPinCorrect,
                showPin: showPin,
                pinLength: pinLength,
                backAction: backEnabled ? backAction : nil,
                onUnlock: onUnlock,
                onWrongPin: onWrongPin
            )

        case (_, .none, _):
            let _ = Log.error("invalid lock type none for screen")
            EmptyView()
        }
    }
}

private struct LockPermissionsNeededView: View {
    var body: some View {
        VStack(spacing: 20) {
            Text(
                "Cove needs permissions to FaceID to unlock your wallet. Please open settings and enable FaceID."
            )
            .font(.callout)
            .multilineTextAlignment(.center)
            .padding(.horizontal, 50)

            Button("Open Settings") {
                let url = URL(string: UIApplication.openSettingsURLString)!
                UIApplication.shared.open(url)
            }
        }
    }
}

private struct LockBiometricView: View {
    let lockType: AuthType
    let unlock: () -> Void
    let showPin: () -> Void

    var body: some View {
        VStack(spacing: 12) {
            VStack(spacing: 6) {
                Image(systemName: "faceid")
                    .font(.largeTitle)

                Text("Tap to Unlock")
                    .font(.caption2)
                    .foregroundStyle(.gray)
            }
            .frame(width: 100, height: 100)
            .background(.ultraThinMaterial, in: .rect(cornerRadius: 10))
            .contentShape(.rect)
            .onTapGesture(perform: unlock)

            if lockType == .both {
                Button(action: showPin) {
                    Text("Enter Cove PIN")
                        .frame(width: 100, height: 40)
                        .background(
                            .ultraThinMaterial,
                            in: .rect(cornerRadius: 10)
                        )
                        .contentShape(.rect)
                }
                .buttonStyle(.plain)
                .foregroundStyle(.white)
            }
        }
        .frame(maxHeight: .infinity)
    }
}

private var isBiometricAvailable: Bool {
    // Lock Context
    let context = LAContext()
    return context.canEvaluatePolicy(.deviceOwnerAuthentication, error: nil)
}

#Preview("normal") {
    LockView(lockType: .both, isPinCorrect: { $0 == "111111" }) {
        VStack {
            Text("Hello World")
        }
    }
    .environment(AppManager.shared)
}

#Preview("need permissions") {
    LockView(lockType: .biometric, isPinCorrect: { $0 == "111111" }) {
        VStack {
            Text("Hello World")
        }
    }
    .environment(AppManager.shared)
}

#Preview("with navigation") {
    NavigationStack {
        LockView(lockType: .pin, isPinCorrect: { $0 == "111111" }) {
            VStack {
                Text("Hello World")
            }
        }
        .toolbar {
            ToolbarItem(placement: .navigationBarLeading) {
                Button("Cancel") {
                    ()
                }
            }

            ToolbarItem(placement: .principal) {
                Text("Lock").foregroundStyle(.white)
            }
        }
    }
    .environment(AppManager.shared)
}
