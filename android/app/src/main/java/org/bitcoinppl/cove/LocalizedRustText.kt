package org.bitcoinppl.cove

import org.bitcoinppl.cove_core.AfterPinAction
import org.bitcoinppl.cove_core.AppAlertState
import org.bitcoinppl.cove_core.PinUpdateFailure
import org.bitcoinppl.cove_core.ScanProgress
import org.bitcoinppl.cove_core.WalletAddressType
import org.bitcoinppl.cove_core.WalletSecretType
import org.bitcoinppl.cove_core.WalletType
import org.bitcoinppl.cove_core.types.Network

private const val PERCENT_SCALE = 100.0

fun Network.localizedDisplayText(): UiText =
    when (this) {
        Network.BITCOIN -> UiText.resource(R.string.network_bitcoin)
        Network.TESTNET -> UiText.resource(R.string.network_testnet)
        Network.TESTNET4 -> UiText.resource(R.string.network_testnet4)
        Network.SIGNET -> UiText.resource(R.string.network_signet)
    }

fun WalletType.localizedDisplayText(): UiText =
    when (this) {
        WalletType.HOT -> UiText.resource(R.string.wallet_type_hot)
        WalletType.COLD -> UiText.resource(R.string.wallet_type_cold)
        WalletType.XPUB_ONLY -> UiText.resource(R.string.wallet_type_xpub_only)
        WalletType.WATCH_ONLY -> UiText.resource(R.string.wallet_type_watch_only)
    }

fun WalletSecretType.localizedDisplayText(): UiText =
    when (this) {
        WalletSecretType.MNEMONIC -> UiText.resource(R.string.wallet_secret_mnemonic)
        WalletSecretType.XPRV -> UiText.resource(R.string.wallet_secret_xprv)
        WalletSecretType.TAP_SIGNER_BACKUP -> UiText.resource(R.string.wallet_secret_tap_signer_backup)
        WalletSecretType.NONE -> UiText.resource(R.string.wallet_secret_none)
        WalletSecretType.UNKNOWN -> UiText.resource(R.string.wallet_secret_unknown)
    }

fun WalletAddressType.localizedDisplayText(): UiText =
    when (this) {
        WalletAddressType.NATIVE_SEGWIT -> UiText.resource(R.string.wallet_address_type_native_segwit)
        WalletAddressType.WRAPPED_SEGWIT -> UiText.resource(R.string.wallet_address_type_wrapped_segwit)
        WalletAddressType.LEGACY -> UiText.resource(R.string.wallet_address_type_legacy)
    }

fun PinUpdateFailure.localizedMessage(): UiText =
    when (this) {
        PinUpdateFailure.WIPE_DATA_PIN_NOT_ENABLED ->
            UiText.resource(R.string.pin_failure_wipe_data_pin_not_enabled)
        PinUpdateFailure.WIPE_DATA_SAME_AS_CURRENT_PIN ->
            UiText.resource(R.string.pin_failure_wipe_data_same_as_current_pin)
        PinUpdateFailure.WIPE_DATA_SAME_AS_ANOTHER_PIN ->
            UiText.resource(R.string.pin_failure_wipe_data_same_as_another_pin)
        PinUpdateFailure.WIPE_DATA_BIOMETRICS_ENABLED ->
            UiText.resource(R.string.pin_failure_wipe_data_biometrics_enabled)
        PinUpdateFailure.DECOY_PIN_NOT_ENABLED ->
            UiText.resource(R.string.pin_failure_decoy_pin_not_enabled)
        PinUpdateFailure.DECOY_SAME_AS_CURRENT_PIN ->
            UiText.resource(R.string.pin_failure_decoy_same_as_current_pin)
        PinUpdateFailure.DECOY_SAME_AS_ANOTHER_PIN ->
            UiText.resource(R.string.pin_failure_decoy_same_as_another_pin)
        PinUpdateFailure.DECOY_BIOMETRICS_ENABLED ->
            UiText.resource(R.string.pin_failure_decoy_biometrics_enabled)
        PinUpdateFailure.UPDATE_FAILED -> UiText.resource(R.string.settings_security_update_pin_error)
        PinUpdateFailure.SAME_AS_WIPE_DATA_PIN -> UiText.resource(
            R.string.settings_security_update_pin_same_as_wipe_data_pin,
        )
        PinUpdateFailure.SAME_AS_DECOY_PIN -> UiText.resource(
            R.string.settings_security_update_pin_same_as_decoy_pin,
        )
    }

fun AfterPinAction.localizedUserMessage(): UiText =
    when (this) {
        is AfterPinAction.Derive -> UiText.resource(R.string.after_pin_derive)
        is AfterPinAction.Change -> UiText.resource(R.string.after_pin_change)
        is AfterPinAction.Backup -> UiText.resource(R.string.after_pin_backup)
        is AfterPinAction.Sign -> UiText.resource(R.string.after_pin_sign)
    }

fun ScanProgress.localizedDisplayText(): UiText =
    when (this) {
        is ScanProgress.Bbqr -> UiText.resource(
            R.string.scan_progress_bbqr,
            scanned.toInt(),
            total.toInt(),
        )
        is ScanProgress.Ur -> UiText.resource(
            R.string.scan_progress_ur,
            (percentage * PERCENT_SCALE).toInt(),
        )
    }

fun ScanProgress.localizedDetailText(): UiText? =
    when (this) {
        is ScanProgress.Bbqr -> {
            val remaining = if (total > scanned) total - scanned else 0u
            if (remaining == 1u) {
                UiText.resource(R.string.scan_progress_one_part_left)
            } else {
                UiText.resource(R.string.scan_progress_parts_left, remaining.toInt())
            }
        }
        is ScanProgress.Ur -> null
    }

// keep the mapping exhaustive so a new Rust case fails to compile until it has native copy
@Suppress("CyclomaticComplexMethod")
fun AppAlertState.localizedTitle(): UiText =
    when (this) {
        is AppAlertState.InvalidWordGroup -> UiText.resource(R.string.app_alert_words_not_valid_title)
        is AppAlertState.DuplicateWallet -> UiText.resource(R.string.app_alert_duplicate_wallet_title)
        is AppAlertState.HotWalletKeyMissing -> UiText.resource(R.string.app_alert_wallet_needs_recovery_title)
        is AppAlertState.ErrorImportingHotWallet -> UiText.resource(R.string.app_alert_error_title)
        is AppAlertState.ImportedSuccessfully,
        is AppAlertState.ImportedLabelsSuccessfully,
        -> UiText.resource(R.string.app_alert_success_title)
        is AppAlertState.UnableToSelectWallet -> UiText.resource(R.string.app_alert_error_title)
        is AppAlertState.ErrorImportingHardwareWallet ->
            UiText.resource(R.string.app_alert_error_importing_hardware_title)
        AppAlertState.InvalidFileFormat -> UiText.resource(R.string.app_alert_invalid_file_format_title)
        AppAlertState.InvalidKeyTeleportPacket,
        AppAlertState.UnsupportedKeyTeleportPsbt,
        AppAlertState.InvalidPaymentRequest,
        AppAlertState.InvalidFormat -> UiText.resource(R.string.app_alert_invalid_format_title)
        is AppAlertState.AddressWrongNetwork -> UiText.resource(R.string.app_alert_wrong_network_title)
        is AppAlertState.NoWalletSelected -> UiText.resource(R.string.app_alert_select_wallet_title)
        is AppAlertState.FoundAddress -> UiText.resource(R.string.app_alert_found_address_title)
        is AppAlertState.NoCameraPermission -> UiText.resource(R.string.app_alert_camera_required_title)
        is AppAlertState.FailedToScanQr -> UiText.resource(R.string.app_alert_failed_scan_qr_title)
        is AppAlertState.NoUnsignedTransactionFound -> UiText.resource(R.string.app_alert_no_unsigned_transaction_title)
        is AppAlertState.UnableToGetAddress -> UiText.resource(R.string.app_alert_unable_get_address_title)
        is AppAlertState.CantSendOnWatchOnlyWallet,
        is AppAlertState.ConfirmWatchOnly,
        -> UiText.resource(R.string.app_alert_watch_only_title)
        is AppAlertState.WatchOnlyImportHardware -> UiText.resource(R.string.app_alert_import_hardware_title)
        is AppAlertState.WatchOnlyImportWords -> UiText.resource(R.string.app_alert_import_words_title)
        is AppAlertState.UninitializedTapSigner -> UiText.resource(R.string.app_alert_setup_tapsigner_title)
        is AppAlertState.TapSignerSetupFailed -> UiText.resource(R.string.app_alert_setup_failed_title)
        is AppAlertState.TapSignerDeriveFailed -> UiText.resource(R.string.app_alert_tapsigner_import_failed_title)
        is AppAlertState.TapSignerInvalidAuth,
        is AppAlertState.TapSignerWrongPin,
        -> UiText.resource(R.string.app_alert_wrong_pin_title)
        is AppAlertState.TapSignerWalletFound -> UiText.resource(R.string.app_alert_wallet_found_title)
        is AppAlertState.InitializedTapSigner -> UiText.resource(R.string.app_alert_import_tapsigner_title)
        is AppAlertState.TapSignerNoBackup -> UiText.resource(R.string.app_alert_no_backup_found_title)
        is AppAlertState.WalletDatabaseCorrupted -> UiText.resource(R.string.app_alert_wallet_database_error_title)
        is AppAlertState.General -> UiText.raw(title)
        is AppAlertState.Loading -> UiText.resource(R.string.app_alert_loading_title)
    }

// keep the mapping exhaustive so a new Rust case fails to compile until it has native copy
@Suppress("CyclomaticComplexMethod")
fun AppAlertState.localizedMessage(): UiText =
    when (this) {
        is AppAlertState.InvalidWordGroup -> UiText.resource(R.string.app_alert_words_not_valid_message)
        is AppAlertState.DuplicateWallet -> UiText.resource(R.string.app_alert_duplicate_wallet_message)
        is AppAlertState.HotWalletKeyMissing -> if (canOfferCloudRecovery()) {
            UiText.resource(R.string.app_alert_hot_wallet_key_missing_message)
        } else {
            UiText.resource(R.string.app_alert_hot_wallet_key_missing_decoy_message)
        }
        is AppAlertState.ConfirmWatchOnly -> UiText.resource(R.string.app_alert_confirm_watch_only_message)
        is AppAlertState.ErrorImportingHotWallet -> UiText.resource(R.string.app_alert_error_importing_wallet_message)
        is AppAlertState.ImportedSuccessfully -> UiText.resource(R.string.app_alert_imported_successfully_message)
        is AppAlertState.ImportedLabelsSuccessfully ->
            UiText.resource(R.string.app_alert_labels_imported_successfully_message)
        is AppAlertState.UnableToSelectWallet -> UiText.resource(R.string.app_alert_unable_select_wallet_message)
        is AppAlertState.ErrorImportingHardwareWallet ->
            UiText.resource(R.string.app_alert_error_importing_hardware_message)
        is AppAlertState.InvalidFileFormat -> UiText.resource(R.string.app_alert_invalid_file_format_message)
        AppAlertState.InvalidPaymentRequest -> UiText.resource(R.string.invalid_bitcoin_payment_request)
        AppAlertState.InvalidKeyTeleportPacket -> UiText.resource(R.string.invalid_key_teleport_packet)
        AppAlertState.UnsupportedKeyTeleportPsbt -> UiText.resource(R.string.unsupported_key_teleport_psbt)
        AppAlertState.InvalidFormat -> UiText.resource(R.string.app_alert_invalid_format_message)
        is AppAlertState.AddressWrongNetwork -> UiText.resource(
            R.string.app_alert_wrong_network_message,
            address.spacedOut(),
            network.localizedDisplayText(),
            currentNetwork.localizedDisplayText(),
        )
        is AppAlertState.NoWalletSelected -> UiText.resource(R.string.app_alert_no_wallet_selected_message)
        is AppAlertState.FoundAddress ->
            UiText.resource(R.string.app_alert_found_address_message, request.address().spacedOut())
        is AppAlertState.NoCameraPermission -> UiText.resource(R.string.app_alert_camera_required_message)
        is AppAlertState.FailedToScanQr -> UiText.resource(R.string.app_alert_failed_scan_qr_message)
        is AppAlertState.NoUnsignedTransactionFound ->
            UiText.resource(R.string.app_alert_no_unsigned_transaction_message, txId.asHashString())
        is AppAlertState.UnableToGetAddress -> UiText.resource(R.string.app_alert_unable_get_address_message)
        is AppAlertState.CantSendOnWatchOnlyWallet -> UiText.resource(R.string.app_alert_watch_only_message)
        is AppAlertState.WatchOnlyImportHardware ->
            UiText.resource(R.string.app_alert_watch_only_import_hardware_message)
        is AppAlertState.WatchOnlyImportWords -> UiText.resource(R.string.app_alert_watch_only_import_words_message)
        is AppAlertState.UninitializedTapSigner -> UiText.resource(R.string.app_alert_uninitialized_tapsigner_message)
        is AppAlertState.TapSignerSetupFailed -> UiText.resource(R.string.app_alert_tapsigner_setup_failed_message)
        is AppAlertState.TapSignerDeriveFailed -> UiText.resource(R.string.app_alert_tapsigner_derive_failed_message)
        is AppAlertState.TapSignerInvalidAuth,
        is AppAlertState.TapSignerWrongPin,
        -> UiText.resource(R.string.app_alert_wrong_pin_message)
        is AppAlertState.TapSignerWalletFound -> UiText.resource(R.string.app_alert_tapsigner_wallet_found_message)
        is AppAlertState.InitializedTapSigner -> UiText.resource(R.string.app_alert_initialized_tapsigner_message)
        is AppAlertState.TapSignerNoBackup -> UiText.resource(R.string.app_alert_tapsigner_no_backup_message)
        is AppAlertState.WalletDatabaseCorrupted ->
            UiText.resource(R.string.app_alert_wallet_database_corrupted_message)
        is AppAlertState.General -> UiText.raw(message)
        is AppAlertState.Loading -> UiText.raw("")
    }
