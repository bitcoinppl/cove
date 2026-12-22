//
//  TapSignerEnterPinView.swift
//  Cove
//
//  Created by Praveen Perera on 3/12/25.
//

import CoveCore
import SwiftUI

struct TapSignerEnterPin: View {
    @Environment(AppManager.self) private var app
    @Environment(TapSignerManager.self) private var manager

    let tapSigner: TapSigner
    let action: AfterPinAction

    var message: String {
        action.localizedUserMessage
    }

    // private
    @State private var pin = ""
    @State private var errorMessage: String?
    @State private var isSubmitting = false
    @FocusState private var isFocused

    /// confirmed pin is correct, now run the action
    private func runAction(_ nfc: TapSignerNFC, _ pin: String) {
        switch action {
        case .derive: deriveAction(nfc, pin)
        case .change:
            manager.navigate(
                to:
                .newPin(
                    TapSignerNewPinArgs(
                        tapSigner: tapSigner,
                        startingPin: pin,
                        chainCode: .none,
                        action: .change
                    )
                )
            )
        case .backup:
            backupAction(nfc, pin)
        case let .sign(psbt):
            signAction(nfc, psbt, pin)
        }
    }

    private func deriveAction(_ nfc: TapSignerNFC, _ pin: String) {
        let session = app.walletSession

        Task {
            let result = await nfc.derive(pin: pin)
            guard app.isCurrentSession(session) else { return }

            switch result {
            case let .success(deriveInfo):
                manager.enteredPin = nil
                manager.resetRoute(to: .importSuccess(tapSigner, deriveInfo))
            case let .failure(error):
                if error.isAuthError() {
                    app.sheetState = nil
                    app.alertState = .init(.tapSignerWrongPin(tapSigner: tapSigner, action: .derive))
                } else if nfc.hasPendingRetry {
                    // the retry screen resumes the interrupted derive with its continuation
                    manager.resetRoute(to: .importRetry(tapSigner))
                } else {
                    app.alertState = .init(
                        .tapSignerDeriveFailed
                    )
                }
            }

            await MainActor.run {
                self.pin = ""
                self.isSubmitting = false
            }
        }
    }

    private func backupAction(_ nfc: TapSignerNFC, _ pin: String) {
        let session = app.walletSession

        Task {
            let result = await nfc.backup(pin: pin)
            guard app.isCurrentSession(session) else { return }

            switch result {
            case let .success(backup):
                _ = app.saveTapSignerBackup(tapSigner, backup)
                manager.enteredPin = nil
                await MainActor.run {
                    self.pin = ""
                    self.isSubmitting = false
                    app.sheetState = .none

                    // use imperative ShareSheet for automatic share after NFC read
                    ShareSheet.present(
                        data: hexEncode(bytes: backup),
                        filename: "\(tapSigner.identFileNamePrefix())_backup.txt"
                    ) { _ in }
                }

            case let .failure(error):
                if error.isAuthError() {
                    app.sheetState = nil
                    app.alertState = .init(.tapSignerWrongPin(tapSigner: tapSigner, action: .backup))
                } else {
                    app.alertState = .init(
                        .general(
                            title: "Backup Failed!",
                            message: "TapSigner backup failed. Please try again."
                        )
                    )
                }

                await MainActor.run {
                    self.pin = ""
                    self.isSubmitting = false
                }
            }
        }
    }

    private func signAction(_ nfc: TapSignerNFC, _ psbt: Psbt, _ pin: String) {
        let session = app.walletSession

        Task {
            let result = await nfc.sign(psbt: psbt, pin: pin)
            guard app.isCurrentSession(session) else { return }

            switch result {
            case let .success(signedPsbt):
                do {
                    let db = Database().unsignedTransactions()
                    let txId = psbt.txId()
                    let record = try db.getTxThrow(txId: txId)
                    let route = RouteFactory()
                        .sendConfirmSignedPsbt(
                            id: record.walletId(),
                            details: record.confirmDetails(),
                            psbt: signedPsbt,
                            feeBump: record.feeBump()
                        )

                    await MainActor.run {
                        manager.enteredPin = nil
                        self.pin = ""
                        self.isSubmitting = false
                        app.sheetState = .none
                        app.pushRoute(route)
                    }
                } catch {
                    await MainActor.run {
                        app.alertState = .init(
                            .general(
                                title: "Error",
                                message: "Unable to load the pending transaction."
                            )
                        )

                        self.pin = ""
                        self.isSubmitting = false
                        app.sheetState = .none
                    }
                }
            case let .failure(error):
                if error.isAuthError() {
                    app.sheetState = nil
                    app.alertState = .init(.tapSignerWrongPin(tapSigner: tapSigner, action: .sign(psbt)))
                } else {
                    app.alertState = .init(
                        .general(
                            title: "Signing Failed!",
                            message: signingFailedMessage(error)
                        )
                    )
                    app.sheetState = .none
                }

                await MainActor.run {
                    self.pin = ""
                    self.isSubmitting = false
                }
            }
        }
    }

    private func signingFailedMessage(_ error: TapSignerReaderError) -> String {
        let message = "TapSigner signing failed. Please try again."

        #if DEBUG
            // the message is the same for every error, so under the card emulator bridge UI tests
            // also see the underlying one, to excuse only a known signing bug
            if UITestTapSignerBridge.configured != nil {
                return "\(message)\n\n\(error.description)"
            }
        #endif

        return message
    }

    var body: some View {
        TapSignerCvcScreen(
            cvc: $pin,
            focus: $isFocused,
            spacing: 40,
            header: TapSignerPinHeader(actionTitle: "Cancel", systemImage: nil, action: cancel),
            description: TapSignerPinDescription(
                title: "Enter TAPSIGNER CVC",
                message: message
            ),
            submitTitle: "Continue",
            errorMessage: errorMessage,
            submitAction: submitPin,
            isSubmitting: isSubmitting
        )
        .onAppear(perform: resetPin)
        .onDisappear(perform: clearSensitiveState)
    }

    private func cancel() {
        clearSensitiveState()
        manager.cancel()
        app.sheetState = .none
    }

    private func resetPin() {
        pin = ""
        errorMessage = nil
        isSubmitting = false
        isFocused = true
    }

    private func submitPin() {
        guard !isSubmitting else { return }

        guard let inputError = tapSignerCvcInputError(value: pin) else {
            let nfc = manager.getOrCreateNfc(tapSigner)
            manager.enteredPin = pin
            isSubmitting = true

            isFocused = false
            runAction(nfc, pin)
            return
        }

        errorMessage = inputError
    }

    private func clearSensitiveState() {
        pin = ""
        errorMessage = nil
        isSubmitting = false
        isFocused = false
    }
}

#Preview {
    TapSignerContainer(
        route: .enterPin(
            tapSigner: tapSignerPreviewNew(preview: true),
            action: .derive
        )
    )
    .environment(AppManager.shared)
    .environment(AuthManager.shared)
}
