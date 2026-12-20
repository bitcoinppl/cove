import SwiftUI

extension Network {
    var localizedDisplayName: String {
        switch self {
        case .bitcoin:
            String(localized: "Bitcoin")
        case .testnet:
            String(localized: "Testnet")
        case .testnet4:
            String(localized: "Testnet 4")
        case .signet:
            String(localized: "Signet")
        }
    }
}

extension WalletType {
    var localizedDisplayName: String {
        switch self {
        case .hot:
            String(localized: "On This Device")
        case .cold:
            String(localized: "Hardware Wallet")
        case .xpubOnly:
            String(localized: "Xpub Only")
        case .watchOnly:
            String(localized: "Watch Only")
        }
    }
}

extension WalletSecretType {
    var localizedDisplayName: String {
        switch self {
        case .mnemonic:
            String(localized: "Recovery Words")
        case .xprv:
            String(localized: "Extended Private Key")
        case .tapSignerBackup:
            String(localized: "TAPSIGNER")
        case .none:
            String(localized: "Xpub Only")
        case .unknown:
            String(localized: "Unknown")
        }
    }
}

extension WalletAddressType {
    var localizedDisplayName: String {
        switch self {
        case .nativeSegwit:
            String(localized: "Native Segwit")
        case .wrappedSegwit:
            String(localized: "Wrapped Segwit")
        case .legacy:
            String(localized: "Legacy")
        }
    }
}

extension CatastrophicCloudRestoreProvider {
    var localizedStorageName: String {
        switch self {
        case .iCloudDrive:
            String(localized: "iCloud")
        case .googleDrive:
            String(localized: "Google Drive")
        }
    }
}

extension CatastrophicCloudRestoreInconclusiveReason {
    func localizedCatastrophicRestoreMessage(provider: CatastrophicCloudRestoreProvider) -> LocalizedStringKey {
        switch self {
        case .authorizationRequired:
            "\(provider.localizedStorageName) access is required before local data can be reset"
        case .quotaExceeded:
            "\(provider.localizedStorageName) quota is exceeded. Cove couldn't check for a Cloud Backup."
        case .providerUnavailable:
            "\(provider.localizedStorageName) is unavailable. Cove couldn't check for a Cloud Backup."
        case .accountUnavailable:
            "The account used for \(provider.localizedStorageName) is no longer on this device. Cove could not check for a Cloud Backup."
        case .syncPending:
            "\(provider.localizedStorageName) is still loading Cove backup files. Keep Cove open, then try again."
        case .unknown:
            "Cove couldn't check for a Cloud Backup."
        }
    }
}

extension CloudCheckIssue {
    var localizedMessage: String {
        switch self {
        case .offline:
            String(localized: "You're offline, so Cove can't check for a cloud backup right now. You can continue onboarding now and check Cloud Backup later in Settings.")
        case .cloudUnavailable:
            String(localized: "Cove couldn't confirm whether a cloud backup is available because cloud storage may be unavailable. You can still try restoring with your passkey if you're reinstalling this device.")
        case .backupMetadataPending:
            String(localized: "Cove found cloud backup data, but its recovery files are still loading. You can try restoring now or check again in a moment.")
        case .unknown:
            String(localized: "Cove couldn't confirm whether a cloud backup is available. You can still try restoring with your passkey if you're reinstalling this device.")
        }
    }
}

extension CloudBackupFailureReason {
    var localizedMessage: String {
        switch self {
        case .passkeyAccess:
            String(localized: "Cove couldn't access your passkey. Check your connection and passkey account, then try again. If this keeps happening, choose another passkey provider or contact support.")
        case .passkeyNotFound:
            String(localized: "Cove couldn't find the requested passkey. Please try again or choose another passkey.")
        case .passkeyFailed:
            String(localized: "Cove couldn't use this passkey. Please try again.")
        case .unsupportedProvider:
            String(localized: "This passkey provider can't protect Cove backups. Choose another passkey provider.")
        case .requestFailed:
            String(localized: "Cove couldn't complete this cloud backup request. Please try again.")
        case .authorizationRequired:
            String(localized: "Cove couldn't access your cloud backup. Reconnect your cloud account, then try again.")
        case .accountUnavailable:
            String(localized: "The account Cove backs up to is no longer on this device. Switch accounts to keep backing up.")
        case .offline:
            String(localized: "Cove couldn't reach your cloud backup. Reconnect to the internet, then try again.")
        case .syncPending:
            String(localized: "Your cloud provider is still loading Cove backup files. Keep Cove open, then try again.")
        case .unavailable:
            String(localized: "Your cloud backup is temporarily unavailable. Please try again.")
        case .notFound:
            String(localized: "Cove couldn't find that cloud backup. Refresh and try again.")
        case .quotaExceeded:
            String(localized: "Your cloud storage is full. Free up space, then try again.")
        case .cannotUnlock:
            String(localized: "Cove couldn't unlock this cloud backup. Check the selected passkey and try again.")
        case .unsupportedVersion:
            String(localized: "This cloud backup was created by an unsupported version of Cove.")
        case .unsupportedWallet:
            String(localized: "This cloud backup contains a wallet this version of Cove can't restore.")
        case .passkeyIncomplete:
            String(localized: "The passkey request didn't finish. If your passkey is in a password manager like 1Password, unlock it, then try again.")
        case .needsPasskey:
            String(localized: "Cloud Backup needs your passkey. Open Cloud Backup and tap Verify to continue.")
        case .passkeyBusy:
            String(localized: "Another passkey request is still open. Finish or close it, then try again.")
        case .keychainUnavailable:
            String(localized: "Cove unlocked your backup, but couldn't read the wallet data saved on this device. Unlock your device, then try again.")
        case .passkeySetup:
            String(localized: "Cove could not verify Android passkey setup yet. Wait a few minutes and try again. If this keeps happening, update Cove or contact support.")
        case .passkeyMismatch:
            String(localized: "This passkey did not unlock backups currently available in cloud storage. Wait for cloud storage to finish syncing, then try again.")
        case .noBackupFound:
            String(localized: "No cloud backups found.")
        case .filesUnavailable:
            String(localized: "The backup's files still aren't available on this device. Wait for cloud storage to finish syncing, then try again.")
        case .cancelled:
            String(localized: "Restore cancelled.")
        case .restoreBusy:
            String(localized: "A restore is already in progress.")
        case .confirmationExpired:
            String(localized: "Cloud backup upload confirmation expired. Start verification again.")
        case .uploadNotConfirmed:
            String(localized: "Cloud backup upload could not be confirmed. Check your cloud storage and try again.")
        case .missingLocalKey:
            String(localized: "The local backup key is missing. Verify Cloud Backup with your passkey.")
        }
    }
}

extension OnboardingRestoreFailure {
    var localizedMessage: String {
        switch self {
        case .interrupted:
            String(localized: "The restore stopped before it finished. Please try again.")
        case let .failed(reason):
            reason.localizedMessage
        }
    }
}

extension OnboardingError {
    var localizedMessage: String {
        switch self {
        case .walletCreationFailed:
            String(localized: "Unable to continue setup. Please try again.")
        case .completionFailed:
            String(localized: "Unable to complete onboarding. Please try again.")
        }
    }
}

extension PinUpdateFailure {
    var localizedMessage: LocalizedStringKey {
        switch self {
        case .wipeDataPinNotEnabled:
            "Unable to set the wipe data PIN, because PIN is not enabled"
        case .wipeDataSameAsCurrentPin:
            "Unable to set the wipe data PIN, because it is the same as your current PIN"
        case .wipeDataSameAsAnotherPin:
            "Unable to set the wipe data PIN, because it is the same as another PIN"
        case .wipeDataBiometricsEnabled:
            "Unable to set the wipe data PIN, because biometrics is enabled"
        case .decoyPinNotEnabled:
            "Unable to set the decoy PIN, because PIN is not enabled"
        case .decoySameAsCurrentPin:
            "Unable to set the decoy PIN, because it is the same as your current PIN"
        case .decoySameAsAnotherPin:
            "Unable to set the decoy PIN, because it is the same as another PIN"
        case .decoyBiometricsEnabled:
            "Unable to set the decoy PIN, because biometrics is enabled"
        case .updateFailed:
            "Unable to update the PIN. Please try again."
        case .sameAsWipeDataPin:
            "Can't update PIN because it's the same as your wipe data PIN."
        case .sameAsDecoyPin:
            "Can't update PIN because it's the same as your decoy PIN."
        }
    }
}

extension AfterPinAction {
    var localizedUserMessage: String {
        switch self {
        case .derive:
            String(localized: "For security purposes, enter your TAPSIGNER PIN before importing your wallet.")
        case .change:
            String(localized: "Please enter your current PIN.")
        case .backup:
            String(localized: "For security purposes, enter your TAPSIGNER PIN before backing up your wallet.")
        case .sign:
            String(localized: "For security purposes, enter your TAPSIGNER PIN before signing a transaction.")
        }
    }
}

extension ScanProgress {
    var localizedDisplayText: String {
        switch self {
        case let .bbqr(scanned, total):
            String(localized: "Scanned \(scanned) of \(total)")
        case let .ur(percentage):
            String(localized: "Scanned \(UInt32(percentage * 100.0))%")
        }
    }

    var localizedDetailText: String? {
        switch self {
        case let .bbqr(scanned, total):
            let remaining = total.saturatingSubtract(scanned)
            if remaining == 1 {
                return String(localized: "1 part left")
            }

            return String(localized: "\(remaining) parts left")
        case .ur:
            return nil
        }
    }
}

private extension UInt32 {
    func saturatingSubtract(_ value: UInt32) -> UInt32 {
        self > value ? self - value : 0
    }
}

extension WalletDeletionWarning {
    var localizedMessage: String {
        switch self {
        case .irreversible:
            String(localized: "This action cannot be undone.")
        case .saveRecoveryWords:
            String(localized: "This wallet is not backed up. Make sure you have your secret words saved before deleting.")
        case .saveExtendedPrivateKey:
            String(localized: "This wallet is not backed up. Make sure you have your extended private key saved before deleting.")
        }
    }
}

extension DeepVerificationFailure {
    var localizedMessage: String {
        switch self {
        case let .retry(reason, _, _):
            reason.localizedMessage
        case .recreateManifest:
            String(localized: "Some wallet backups are missing from your cloud backup.")
        case .reinitializeBackup:
            String(localized: "Cove could not verify the key needed to unlock this cloud backup.")
        case .unsupportedVersion:
            String(localized: "This Cloud Backup uses a newer format. Update Cove before continuing.")
        }
    }

    var localizedWarning: String? {
        switch self {
        case .retry, .unsupportedVersion:
            nil
        case .recreateManifest:
            String(localized: "Recreating from this device will remove references to wallets that only exist in the cloud backup.")
        case .reinitializeBackup:
            String(localized: "This will replace your entire cloud backup set. Wallets that only exist in the cloud backup will be lost.")
        }
    }
}

extension BackupError {
    static func localizedMessage(for error: Error) -> String {
        (error as? BackupError)?.localizedMessage ?? error.localizedDescription
    }

    var localizedMessage: String {
        switch self {
        case .PasswordTooShort:
            String(localized: "Password must be at least 20 characters.")
        case .DecryptionFailed:
            String(localized: "Wrong password or corrupted backup file.")
        case .InvalidFormat:
            String(localized: "This backup file is not valid.")
        case .FileTooLarge:
            String(localized: "This backup file is too large.")
        case .UnsupportedVersion, .UnsupportedPayloadVersion:
            String(localized: "This backup was created by a newer version of Cove. Please update Cove and try again.")
        case .Truncated:
            String(localized: "The backup file is incomplete. Select the original backup and try again.")
        case .ImportApprovalStale:
            String(localized: "The existing wallet data changed while the import was waiting for approval. Review the backup again and try again.")
        case .ImportApprovalRequired:
            String(localized: "This import needs approval before existing wallet data can be removed. Review the backup again and try again.")
        case .ImportApprovalUsed:
            String(localized: "This import review has expired. Review the backup again and try again.")
        case .InvalidWalletId:
            String(localized: "The backup contains an invalid wallet record and cannot be imported.")
        case .WalletIdOccupied:
            String(localized: "A wallet changed while the import was waiting. Review the backup again and try again.")
        case .Encryption, .Serialization, .Deserialization, .Gather, .Restore, .Keychain, .Database, .Decompression:
            String(localized: "Cove could not complete this backup operation. Review it and try again.")
        }
    }
}

extension SendFlowError {
    var localizedTitle: String {
        switch self {
        case .EmptyAddress, .InvalidAddress, .WrongNetwork:
            String(localized: "Invalid Address")
        case .InvalidNumber, .ZeroAmount:
            String(localized: "Invalid Amount")
        case .InsufficientFunds, .NoBalance, .SpendExceedsBalance, .AmountExceedsBalance, .LockedOutputsSelected:
            String(localized: "Insufficient Funds")
        case .SendBelowDustLimit:
            String(localized: "Amount Below Dust Limit")
        case .FeeRateBelowMinimum:
            String(localized: "Fee Rate Too Low")
        case .UnableToGetFeeRate:
            String(localized: "Unable to Get Fee Rate")
        case .UnableToBuildTxn:
            String(localized: "Unable to Build Transaction")
        case .UnableToGetMaxSend:
            String(localized: "Unable to Get Max Send")
        case .UnableToSaveUnsignedTransaction:
            String(localized: "Unable to Save Unsigned Transaction")
        case .WalletManager:
            String(localized: "Error")
        case .UnableToGetFeeDetails:
            String(localized: "Fee Details Error")
        }
    }

    var localizedMessage: String {
        switch self {
        case .EmptyAddress:
            String(localized: "Please enter an address.")
        case .InvalidNumber:
            String(localized: "Please enter a valid amount to send.")
        case .ZeroAmount:
            String(localized: "Enter an amount greater than zero.")
        case .NoBalance:
            String(localized: "You do not have any bitcoin in this wallet. Add bitcoin before sending a transaction.")
        case let .InvalidAddress(address):
            String(localized: "The address \(address) is invalid.")
        case let .WrongNetwork(address, validFor, current):
            String(localized: "The address \(address) is for \(validFor.localizedDisplayName), but your wallet is on \(current.localizedDisplayName).")
        case .InsufficientFunds:
            String(localized: "You do not have enough bitcoin to cover the amount plus fees.")
        case let .SpendExceedsBalance(shortfall):
            String(localized: "The amount plus the network fee is \(shortfall) sats more than your spendable balance. Lower the amount or the fee.")
        case let .AmountExceedsBalance(excess):
            String(localized: "The amount is \(excess) sats more than your spendable balance, before the network fee. Lower the amount.")
        case .SendBelowDustLimit:
            String(localized: "This amount is below Bitcoin's dust limit for this address type. The network would reject it. Please send a bit more.")
        case .FeeRateBelowMinimum:
            String(localized: "The network fee rate must be at least 1 sat/vB")
        case .LockedOutputsSelected:
            String(localized: "Selected coins include locked coins. Unlock them or choose different coins.")
        case .UnableToGetFeeRate:
            String(localized: "Check your internet connection and try again.")
        case .WalletManager:
            String(localized: "Unable to complete the wallet operation. Please try again.")
        case .UnableToGetFeeDetails:
            String(localized: "Unable to get fee details. Please try again.")
        case .UnableToBuildTxn:
            String(localized: "Unable to build the transaction. Please try again.")
        case .UnableToGetMaxSend:
            String(localized: "Unable to calculate the maximum send amount. Please try again.")
        case .UnableToSaveUnsignedTransaction:
            String(localized: "Unable to save the unsigned transaction. Please try again.")
        }
    }
}

/// Direct gate failures describe the new payment, wallet warnings describe recovery
enum PaymentFailure: Equatable {
    case wallet(SendFlowErrorAlert)
    case earlierPaymentUnresolved
    case earlierPaymentRecorded
    case currentPaymentRecorded
    case earlierInputsSpent

    init(_ error: Swift.Error) {
        self = switch error {
        case WalletManagerError.PayjoinUnresolved: .earlierPaymentUnresolved
        case WalletManagerError.PayjoinRecorded: .earlierPaymentRecorded
        case WalletManagerError.PayjoinCurrentRecorded: .currentPaymentRecorded
        case WalletManagerError.PayjoinInputsSpent: .earlierInputsSpent
        case WalletManagerError.PayjoinCurrentInputsSpent: .wallet(.payjoinInputsSpent)
        case WalletManagerError.PayjoinCurrentUnresolved: .wallet(.payjoinUnresolved)
        default: .wallet(.signAndBroadcast)
        }
    }

    var earlierMessage: String {
        switch self {
        case .wallet(.signAndBroadcast):
            String(localized: "Unable to broadcast an earlier payment. Check your transaction history.")
        case .earlierPaymentUnresolved, .wallet(.payjoinUnresolved):
            String(localized: "An earlier payment may still complete. Do not send it again. Check your transaction history.")
        case .earlierPaymentRecorded, .currentPaymentRecorded:
            String(localized: "Your wallet recorded an earlier payment. Check your transaction history before you pay again.")
        case .earlierInputsSpent, .wallet(.payjoinInputsSpent):
            String(localized: "Another confirmed transaction spent funds for an earlier payment. Check your transaction history.")
        case let .wallet(error): error.localizedMessage
        }
    }

    var localizedMessage: String {
        switch self {
        case .earlierPaymentUnresolved:
            String(localized: "This payment was not sent. An earlier payment may still complete. Do not send that earlier payment again. Check your transaction history.")
        case .currentPaymentRecorded:
            String(localized: "Your wallet recorded this payment. Do not send it again. Check your transaction history.")
        case .earlierPaymentRecorded:
            String(localized: "This payment was not sent. Your wallet recorded an earlier payment. Check your transaction history before you pay again.")
        case .earlierInputsSpent:
            String(localized: "This payment was not sent. Another confirmed transaction spent funds for an earlier payment. Check your transaction history.")
        case let .wallet(error): error.localizedMessage
        }
    }
}

extension SendFlowErrorAlert {
    var localizedMessage: String {
        switch self {
        case .signAndBroadcast:
            String(localized: "Unable to broadcast this transaction. Please try again.")
        case .recoveryStateNotSaved:
            String(localized: "Failed to persist recovery state. Please restart the app.")
        case .payjoinUnresolved:
            String(localized: "The original payment may still complete. Do not send it again. Check your transaction history.")
        case .payjoinInputsSpent:
            String(localized: "Another confirmed transaction spent funds needed for a payment. Check your transaction history.")
        case .payjoinCancellationNotSaved:
            String(localized: "Could not save your cancellation. The payment may still complete if you restart the app.")
        case .broadcastNeedsRestart:
            String(localized: "Transaction was broadcast. Restart the app to unlock sending.")
        case .confirmDetails:
            String(localized: "Unable to prepare the transaction. Please try again.")
        }
    }
}

extension SendFlowAlertState {
    var localizedTitle: String {
        switch self {
        case let .error(error):
            error.localizedTitle
        case let .general(title, _):
            title
        case .unableToLoadFees:
            String(localized: "Unable to Load Fees")
        case .feeTooHigh:
            String(localized: "Fee Too High")
        case .feeEstimateStillLoading:
            String(localized: "Fee Estimate Still Loading")
        case .warning(.smallAmount):
            String(localized: "Small On-chain Payment")
        case .warning(.highFee):
            String(localized: "High Network Fee")
        case .warning(.veryHighFee):
            String(localized: "Very High Network Fee")
        case .unableToReadLockedCoins:
            String(localized: "Unable to Read Locked Coins")
        case .balanceStillLoading:
            String(localized: "Balance Still Loading")
        }
    }

    var localizedMessage: String {
        switch self {
        case let .error(error):
            error.localizedMessage
        case let .general(_, message):
            message
        case .unableToLoadFees:
            String(localized: "Cannot create a transaction without fee information. Check your internet connection and try again.")
        case .feeTooHigh:
            String(localized: "The fee is higher than the amount you are sending.")
        case .feeEstimateStillLoading:
            String(localized: "Cove is still calculating the network fee for this send. Please try again shortly.")
        case .warning(.smallAmount):
            String(localized: "On-chain payments always pay a network fee, so they are usually best for larger amounts. If you are making lots of small payments, Lightning may be a better fit outside Cove because it is built for fast, low-fee microtransactions.")
        case let .warning(.highFee(percentage)):
            String(localized: "The network fee is \(percentage)% of the amount you are sending. On-chain fees are per transaction, so they take a bigger bite out of small payments. Consider a larger amount or an external Lightning option.")
        case let .warning(.veryHighFee(percentage)):
            String(localized: "The network fee is \(percentage)% of the amount you are sending. That is unusually high for an on-chain payment. Consider sending a larger amount, lowering the fee rate if timing allows, or using an external Lightning option for small payments.")
        case .unableToReadLockedCoins:
            String(localized: "Cove could not read the lock state for this wallet. Locked coins are excluded for safety. Please try again shortly.")
        case .balanceStillLoading:
            String(localized: "Cove is still checking which coins are unlocked. Please try again shortly.")
        }
    }
}

extension AppAlertState {
    var localizedTitle: String {
        switch self {
        case .invalidWordGroup:
            String(localized: "Words Not Valid")
        case .duplicateWallet:
            String(localized: "Duplicate Wallet")
        case .hotWalletKeyMissing:
            String(localized: "Wallet Needs Recovery")
        case .errorImportingHotWallet:
            String(localized: "Error")
        case .importedSuccessfully, .importedLabelsSuccessfully:
            String(localized: "Success")
        case .unableToSelectWallet:
            String(localized: "Error")
        case .errorImportingHardwareWallet:
            String(localized: "Error Importing Hardware Wallet")
        case .invalidFileFormat:
            String(localized: "Invalid File Format")
        case .invalidFormat, .invalidPaymentRequest, .invalidKeyTeleportPacket, .unsupportedKeyTeleportPsbt:
            String(localized: "Invalid Format")
        case .addressWrongNetwork:
            String(localized: "Wrong Network")
        case .noWalletSelected:
            String(localized: "Select a Wallet")
        case .foundAddress:
            String(localized: "Found Address")
        case .noCameraPermission:
            String(localized: "Camera Access is Required")
        case .failedToScanQr:
            String(localized: "Failed to Scan QR")
        case .noUnsignedTransactionFound:
            String(localized: "No Unsigned Transaction Found")
        case .unableToGetAddress:
            String(localized: "Unable to Get Address")
        case .cantSendOnWatchOnlyWallet, .confirmWatchOnly:
            String(localized: "Watch Only Wallet")
        case .watchOnlyImportHardware:
            String(localized: "Import Hardware Wallet")
        case .watchOnlyImportWords:
            String(localized: "Import Words")
        case .uninitializedTapSigner:
            String(localized: "Set Up TAPSIGNER?")
        case .tapSignerSetupFailed:
            String(localized: "Setup Failed")
        case .tapSignerDeriveFailed:
            String(localized: "TAPSIGNER Import Failed")
        case .tapSignerInvalidAuth, .tapSignerWrongPin:
            String(localized: "Wrong PIN")
        case .tapSignerWalletFound:
            String(localized: "Wallet Found")
        case .initializedTapSigner:
            String(localized: "Import TAPSIGNER?")
        case .tapSignerNoBackup:
            String(localized: "No Backup Found")
        case .walletDatabaseCorrupted:
            String(localized: "Wallet Database Error")
        case let .general(title, _):
            title
        case .loading:
            String(localized: "Working on it...")
        }
    }

    var localizedMessage: String {
        switch self {
        case .invalidWordGroup:
            String(localized: "The words do not create a valid wallet. Please check the words and try again.")
        case .duplicateWallet:
            String(localized: "This wallet has already been imported. Taking you there now...")
        case .hotWalletKeyMissing:
            if canOfferCloudRecovery() {
                String(localized: "This wallet's private key is no longer available on this device. It has been converted to watch-only. To restore full access, recover it from Cloud Backup or import your seed words.\n\nThis can happen when restoring from a backup to a new phone. For security reasons, private keys are not included in regular iOS device backups.")
            } else {
                String(localized: "This wallet's private key is no longer available on this device. It has been converted to watch-only. To restore full access, import your seed words.\n\nThis can happen when restoring from a backup to a new phone. For security reasons, private keys are not included in regular iOS device backups.")
            }
        case .confirmWatchOnly:
            String(localized: "You will not be able to send bitcoin with this wallet. You will only be able to create receive addresses and view transactions.")
        case .errorImportingHotWallet:
            String(localized: "Unable to import this wallet. Please check the file or words and try again.")
        case .importedSuccessfully:
            String(localized: "Wallet imported successfully.")
        case .importedLabelsSuccessfully:
            String(localized: "Labels imported successfully.")
        case .unableToSelectWallet:
            String(localized: "Unable to select wallet. Please try again.")
        case .errorImportingHardwareWallet:
            String(localized: "Unable to import this hardware wallet. Please try again.")
        case .invalidFileFormat:
            String(localized: "This file is not in a format Cove can import.")
        case .invalidPaymentRequest:
            String(localized: "Invalid Bitcoin payment request.")
        case .invalidKeyTeleportPacket:
            String(localized: "This KeyTeleport packet could not be read.")
        case .unsupportedKeyTeleportPsbt:
            String(localized: "KeyTeleport PSBT packets are not supported yet.")
        case .invalidFormat:
            String(localized: "This data is not in a format Cove can import.")
        case let .addressWrongNetwork(address, network, currentNetwork):
            String(localized: "The address \(address.spacedOut()) is for \(network.localizedDisplayName), but your wallet is on \(currentNetwork.localizedDisplayName).")
        case .noWalletSelected:
            String(localized: "Please select a wallet to send to this address.")
        case let .foundAddress(request, _):
            String(localized: "Address: \(request.address().spacedOut())")
        case .noCameraPermission:
            String(localized: "Please allow camera access in Settings to use this feature.")
        case .failedToScanQr:
            String(localized: "Unable to read this QR code. Please try scanning it again.")
        case let .noUnsignedTransactionFound(txId):
            String(localized: "No unsigned transaction found for transaction \(txId.asHashString()).")
        case .unableToGetAddress:
            String(localized: "Unable to get an address for this wallet. Please try again.")
        case .cantSendOnWatchOnlyWallet:
            String(localized: "This wallet can only watch transactions. To send, import the seed words for this wallet or import the public key from your hardware wallet.")
        case .watchOnlyImportHardware:
            String(localized: "Choose how to import your hardware wallet.")
        case .watchOnlyImportWords:
            String(localized: "Choose how to import your seed words.")
        case .uninitializedTapSigner:
            String(localized: "This TAPSIGNER has not been set up yet. Would you like to set it up now?")
        case .tapSignerSetupFailed:
            String(localized: "Unable to set up this TAPSIGNER. Please try again.")
        case .tapSignerDeriveFailed:
            String(localized: "Unable to import this TAPSIGNER. Please try again.")
        case .tapSignerInvalidAuth, .tapSignerWrongPin:
            String(localized: "The PIN you entered was incorrect. Please try again.")
        case .tapSignerWalletFound:
            String(localized: "Would you like to go to this wallet?")
        case .initializedTapSigner:
            String(localized: "Would you like to start using this TAPSIGNER with Cove?")
        case .tapSignerNoBackup:
            String(localized: "You need to back up this wallet before changing the PIN. Would you like to take a backup now?")
        case .walletDatabaseCorrupted:
            String(localized: "The wallet database is corrupted and cannot be opened. You can delete this wallet and re-import it to fix the issue.")
        case let .general(_, message):
            message
        case .loading:
            ""
        }
    }
}
