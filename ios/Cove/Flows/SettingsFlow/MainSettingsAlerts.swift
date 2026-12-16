import SwiftUI

extension MainSettingsAlertState: TaggedAlertPresentable {
    func alert(context: MainSettingsPresentationContext) -> AnyAlertBuilder {
        switch self {
        case let .unverifiedWallets(walletId):
            unverifiedWalletsAlert(walletId: walletId, context: context)

        case .unverifiedDecoyWallets:
            unverifiedDecoyWalletsAlert(context: context)

        case .unreadableWallets:
            unreadableWalletsAlert(context: context)

        case .cloudBackupKeyMissing:
            cloudBackupKeyAlert(message: cloudBackupKeyMissingMessage, context: context)

        case .cloudBackupKeyUploading:
            cloudBackupKeyAlert(message: cloudBackupKeyUploadingMessage, context: context)

        case .confirmEnableWipeMePin:
            confirmEnableWipeDataPinAlert(context: context)

        case .confirmDecoyPin:
            confirmDecoyPinAlert(context: context)

        case .notePinRequired:
            notePinRequiredAlert(context: context)

        case let .noteFaceIdDisabling(nextAlertState):
            noteFaceIdDisablingAlert(next: nextAlertState, context: context)

        case .noteNoFaceIdWhenTrickPins:
            noFaceIdWithTrickPinsAlert(context: context)

        case .noteNoFaceIdWhenWipeMePin:
            noFaceIdWithWipeDataPinAlert(context: context)

        case .noteNoFaceIdWhenDecoyPin:
            noFaceIdWithDecoyPinAlert(context: context)

        case .confirmBetaImportExport:
            confirmBetaImportExportAlert(context: context)

        case let .extraSetPinError(error):
            extraSetPinErrorAlert(error: error, context: context)
        }
    }
}

private func unverifiedWalletsAlert(
    walletId: WalletId,
    context: MainSettingsPresentationContext
) -> AnyAlertBuilder {
    AlertBuilder(
        title: "Can't Enable Wipe Data PIN",
        message: """
        You have wallets that have not been backed up. Please back up your wallets before enabling the Wipe Data PIN.\
        If you wipe the data without having a back up of your wallet, you will lose the bitcoin in that wallet.
        """,
        actions: {
            Button("Go To Wallet") {
                try? context.app.selectWalletOrThrow(walletId)
            }
            Button("Cancel", role: .cancel) { context.dismissAlert() }
        }
    ).eraseToAny()
}

private func unverifiedDecoyWalletsAlert(context: MainSettingsPresentationContext) -> AnyAlertBuilder {
    AlertBuilder(
        title: "Can't Enable Wipe Data PIN",
        message: """
        A decoy wallet has not been backed up. Unlock Cove with your decoy PIN and back up that wallet before enabling the Wipe Data PIN. \
        If the decoy PIN is off, set a new one in Settings first. \
        If you wipe the data without having a back up of your wallet, you will lose the bitcoin in that wallet.
        """,
        actions: { Button("OK") { context.dismissAlert() } }
    ).eraseToAny()
}

/// Sync Now uploads only wallets, so neither message sends the user there
private let cloudBackupKeyMissingMessage =
    "Cove couldn't confirm the key for your cloud backup, so it can't restore your wallets after a wipe. Open Cloud Backup and run Verify to fix it, then you can set the Wipe Data PIN. Or back up each wallet's recovery words first."

private let cloudBackupKeyUploadingMessage =
    "iCloud hasn't finished uploading the key for your cloud backup, so it can't restore your wallets after a wipe yet. Check that you're online, iCloud Drive is on for Cove and your iCloud storage isn't full, then try again. Or back up each wallet's recovery words first."

private func cloudBackupKeyAlert(
    message: String,
    context: MainSettingsPresentationContext
) -> AnyAlertBuilder {
    AlertBuilder(
        title: "Can't Enable Wipe Data PIN",
        message: { Text(message) },
        actions: { Button("OK") { context.dismissAlert() } }
    ).eraseToAny()
}

private func unreadableWalletsAlert(context: MainSettingsPresentationContext) -> AnyAlertBuilder {
    AlertBuilder(
        title: "Can't Enable Wipe Data PIN",
        message: "Cove couldn't read your wallets to check that they're backed up, so the Wipe Data PIN stays off. Please try again.",
        actions: { Button("OK") { context.dismissAlert() } }
    ).eraseToAny()
}

private func confirmEnableWipeDataPinAlert(
    context: MainSettingsPresentationContext
) -> AnyAlertBuilder {
    AlertBuilder(
        title: "Are you sure?",
        message:
        """

        Enabling the Wipe Data PIN will let you chose a PIN that if entered will wipe all Cove wallet data on this device.

        If you wipe the data without having a back up of your wallet, you will lose the bitcoin in that wallet.\u{20}

        Please make sure you have a backup of your wallet before enabling this.
        """,
        actions: {
            Button("Yes, Enable Wipe Data PIN") {
                context.dismissAlert()
                context.presentSheet(.enableWipeDataPin)
            }
            Button("Cancel", role: .cancel) { context.dismissAlert() }
        }
    ).eraseToAny()
}

private func confirmDecoyPinAlert(context: MainSettingsPresentationContext) -> AnyAlertBuilder {
    AlertBuilder(
        title: "Are you sure?",
        message:
        """

        Enabling Decoy PIN will let you chose a PIN that if entered, will show you a different set of wallets.

        These wallets will only be accessible by entering the decoy PIN instead of your regular PIN.

        To access your regular wallets, you will have to close the app, start it again and enter your regular PIN.
        """,
        actions: {
            Button("Yes, Enable Decoy PIN") {
                context.dismissAlert()
                context.presentSheet(.enableDecoyPin)
            }
            Button("Cancel", role: .cancel) { context.dismissAlert() }
        }
    ).eraseToAny()
}

private func notePinRequiredAlert(context: MainSettingsPresentationContext) -> AnyAlertBuilder {
    AlertBuilder(
        title: "PIN is required",
        message: "Setting a PIN is required to have a wipe data PIN",
        actions: { Button("OK") { context.dismissAlert() } }
    ).eraseToAny()
}

private func noteFaceIdDisablingAlert(
    next: MainSettingsAlertState,
    context: MainSettingsPresentationContext
) -> AnyAlertBuilder {
    AlertBuilder(
        title: "Disable FaceID Unlock?",
        message: """

        Enabling this trick PIN will disable FaceID unlock for Cove.\u{20}

        Going forward, you will have to use your PIN to unlock Cove.
        """,
        actions: {
            Button("Disable FaceID", role: .destructive) {
                context.auth.dispatch(action: .disableBiometric)
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.350) {
                    context.presentAlert(next)
                }
            }
            Button("Cancel", role: .cancel) { context.dismissAlert() }
        }
    ).eraseToAny()
}

private func noFaceIdWithTrickPinsAlert(
    context: MainSettingsPresentationContext
) -> AnyAlertBuilder {
    AlertBuilder(
        title: "Can't do that",
        message: """

        You can't have Decoy PIN & Wipe Data Pin enabled and FaceID active at the same time.

        Do you wan't to disable both of these trick PINs and enable FaceID?
        """,
        actions: {
            Button("Cancel", role: .cancel) { context.dismissAlert() }
            Button("Yes, Disable trick PINs", role: .destructive) {
                context.presentSheet(.removeAllTrickPins)
            }
        }
    ).eraseToAny()
}

private func noFaceIdWithWipeDataPinAlert(
    context: MainSettingsPresentationContext
) -> AnyAlertBuilder {
    AlertBuilder(
        title: "Can't do that",
        message: "You can't have both Wipe Data PIN and FaceID active at the same time",
        actions: {
            Button("Cancel", role: .cancel) { context.dismissAlert() }
            Button("Disable Wipe Data PIN", role: .destructive) {
                if !context.auth.isDecoyPinEnabled {
                    let next = TaggedItem(MainSettingsSheetState.enableBiometric)
                    context.presentSheet(.removeWipeDataPin(next))
                } else {
                    context.presentSheet(.removeWipeDataPin(.none))
                }
            }
        }
    ).eraseToAny()
}

private func noFaceIdWithDecoyPinAlert(
    context: MainSettingsPresentationContext
) -> AnyAlertBuilder {
    AlertBuilder(
        title: "Can't do that",
        message: "You can't have both Decoy PIN and FaceID active at the same time",
        actions: {
            Button("Cancel", role: .cancel) { context.dismissAlert() }
            Button("Disable Decoy Pin", role: .destructive) {
                if !context.auth.isWipeDataPinEnabled {
                    let next = TaggedItem(MainSettingsSheetState.enableBiometric)
                    context.presentSheet(.removeDecoyPin(next))
                } else {
                    context.presentSheet(.removeDecoyPin(.none))
                }
            }
        }
    ).eraseToAny()
}

private func confirmBetaImportExportAlert(
    context: MainSettingsPresentationContext
) -> AnyAlertBuilder {
    AlertBuilder(
        title: "Experimental Feature",
        message: "This is a very experimental feature. Use with caution. This is mostly used by developers for testing purposes.",
        actions: {
            Button("Accept") {
                try? Database().globalFlag().set(key: .betaImportExportEnabled, value: true)
                context.isBetaImportExportEnabled.wrappedValue = true
                context.dismissAlert()
            }
            Button("Cancel", role: .cancel) { context.dismissAlert() }
        }
    ).eraseToAny()
}

private func extraSetPinErrorAlert(
    error: PinUpdateFailure,
    context: MainSettingsPresentationContext
) -> AnyAlertBuilder {
    AlertBuilder(
        title: "Something went wrong!",
        message: error.localizedMessage,
        actions: { Button("OK") { context.dismissAlert() } }
    )
    .eraseToAny()
}
