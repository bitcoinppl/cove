package org.bitcoinppl.cove

import org.bitcoinppl.cove_core.BackupException
import org.bitcoinppl.cove_core.CatastrophicCloudRestoreInconclusiveReason
import org.bitcoinppl.cove_core.CatastrophicCloudRestoreProvider
import org.bitcoinppl.cove_core.CatastrophicCloudRestoreResult
import org.bitcoinppl.cove_core.CloudCheckIssue
import org.bitcoinppl.cove_core.DeepVerificationFailure
import org.bitcoinppl.cove_core.OnboardingError
import org.bitcoinppl.cove_core.OnboardingRestoreFailure

fun CatastrophicCloudRestoreResult.localizedFailureMessage(): UiText? =
    when (this) {
        CatastrophicCloudRestoreResult.BackupFound -> null
        is CatastrophicCloudRestoreResult.NoBackupFound -> UiText.resource(
            R.string.common_remaining_no_cloud_backup_found,
            provider.localizedAccountName(),
        )
        is CatastrophicCloudRestoreResult.Offline -> UiText.resource(
            R.string.common_remaining_cannot_check_cloud_backup_offline,
            provider.localizedStorageName(),
        )
        CatastrophicCloudRestoreResult.Unreadable -> UiText.resource(
            R.string.common_remaining_cloud_backup_unreadable,
        )
        is CatastrophicCloudRestoreResult.Inconclusive -> reason.localizedMessage(provider)
    }

private fun CatastrophicCloudRestoreProvider.localizedStorageName(): UiText =
    when (this) {
        CatastrophicCloudRestoreProvider.I_CLOUD_DRIVE -> UiText.resource(R.string.common_remaining_icloud)
        CatastrophicCloudRestoreProvider.GOOGLE_DRIVE -> UiText.resource(R.string.common_remaining_google_drive)
    }

private fun CatastrophicCloudRestoreProvider.localizedAccountName(): UiText =
    when (this) {
        CatastrophicCloudRestoreProvider.I_CLOUD_DRIVE -> UiText.resource(R.string.common_remaining_icloud_account)
        CatastrophicCloudRestoreProvider.GOOGLE_DRIVE -> UiText.resource(R.string.common_remaining_google_account)
    }

private fun CatastrophicCloudRestoreInconclusiveReason.localizedMessage(
    provider: CatastrophicCloudRestoreProvider,
): UiText =
    when (this) {
        CatastrophicCloudRestoreInconclusiveReason.AUTHORIZATION_REQUIRED -> UiText.resource(
            R.string.common_remaining_cloud_backup_authorization_required,
            provider.localizedStorageName(),
        )
        CatastrophicCloudRestoreInconclusiveReason.QUOTA_EXCEEDED -> UiText.resource(
            R.string.common_remaining_cloud_backup_quota_exceeded,
            provider.localizedStorageName(),
        )
        CatastrophicCloudRestoreInconclusiveReason.PROVIDER_UNAVAILABLE -> UiText.resource(
            R.string.common_remaining_cloud_backup_provider_unavailable,
            provider.localizedStorageName(),
        )
        CatastrophicCloudRestoreInconclusiveReason.ACCOUNT_UNAVAILABLE -> UiText.resource(
            R.string.restore_account_unavailable,
            provider.localizedAccountName(),
        )
        CatastrophicCloudRestoreInconclusiveReason.SYNC_PENDING -> UiText.resource(
            R.string.restore_sync_pending,
            provider.localizedStorageName(),
        )
        CatastrophicCloudRestoreInconclusiveReason.UNKNOWN -> UiText.resource(
            R.string.common_remaining_cloud_backup_check_failed,
        )
    }

fun CloudCheckIssue.localizedMessage(): UiText =
    when (this) {
        CloudCheckIssue.OFFLINE -> UiText.resource(R.string.cloud_restore_issue_offline)
        CloudCheckIssue.CLOUD_UNAVAILABLE -> UiText.resource(R.string.cloud_restore_issue_cloud_unavailable)
        CloudCheckIssue.BACKUP_METADATA_PENDING -> UiText.resource(R.string.cloud_restore_issue_metadata_pending)
        CloudCheckIssue.UNKNOWN -> UiText.resource(R.string.cloud_restore_issue_unknown)
    }

fun OnboardingRestoreFailure.localizedMessage(): UiText =
    when (this) {
        OnboardingRestoreFailure.INTERRUPTED -> UiText.resource(R.string.onboarding_restore_failure_interrupted)
        OnboardingRestoreFailure.FAILED -> UiText.resource(R.string.onboarding_restore_failure_failed)
    }

fun OnboardingError.localizedMessage(): UiText =
    when (this) {
        OnboardingError.WALLET_CREATION_FAILED -> UiText.resource(R.string.onboarding_error_wallet_creation_failed)
        OnboardingError.COMPLETION_FAILED -> UiText.resource(R.string.onboarding_error_completion_failed)
    }

fun DeepVerificationFailure.localizedMessage(): UiText =
    when (this) {
        is DeepVerificationFailure.Retry -> UiText.resource(R.string.deep_verification_retry)
        is DeepVerificationFailure.RecreateManifest -> UiText.resource(R.string.deep_verification_recreate_manifest)
        is DeepVerificationFailure.ReinitializeBackup -> UiText.resource(R.string.deep_verification_reinitialize_backup)
        is DeepVerificationFailure.UnsupportedVersion -> UiText.resource(R.string.deep_verification_unsupported_version)
    }

fun DeepVerificationFailure.localizedWarning(): UiText? =
    when (this) {
        is DeepVerificationFailure.Retry,
        is DeepVerificationFailure.UnsupportedVersion,
        -> null
        is DeepVerificationFailure.RecreateManifest ->
            UiText.resource(R.string.deep_verification_recreate_manifest_warning)
        is DeepVerificationFailure.ReinitializeBackup ->
            UiText.resource(R.string.deep_verification_reinitialize_backup_warning)
    }

internal fun backupErrorMessage(error: Throwable): UiText =
    when (error) {
        is BackupException.PasswordTooShort -> UiText.resource(R.string.settings_backup_password_minimum)
        is BackupException.DecryptionFailed -> UiText.resource(R.string.settings_backup_error_corrupt_or_wrong_password)
        is BackupException.InvalidFormat -> UiText.resource(R.string.settings_backup_error_invalid_format)
        is BackupException.FileTooLarge -> UiText.resource(R.string.settings_backup_error_file_too_large)
        is BackupException.Truncated -> UiText.resource(R.string.settings_backup_error_truncated)
        is BackupException.UnsupportedVersion,
        is BackupException.UnsupportedPayloadVersion,
        -> UiText.resource(R.string.settings_backup_error_unsupported_version)
        else -> UiText.resource(R.string.settings_backup_error_operation_failed)
    }
