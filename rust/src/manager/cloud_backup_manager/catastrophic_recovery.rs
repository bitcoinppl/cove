use crate::database::Database;
use cove_cspp::backup_data::MASTER_KEY_RECORD_ID;
use cove_device::{
    cloud_storage::{CloudBackupUploadStatus, CloudStorage, CloudStorageError},
    keychain::Keychain,
    passkey::PasskeyAccess,
};
use cove_util::ResultExt as _;
use tracing::warn;

use super::CloudBackupKeychain;
use super::wallets::{FolderReader, NamespacePasskeyMatcher, PasskeyRequestAuthority, PermitGrant};

#[derive(Debug, Clone, uniffi::Error, thiserror::Error)]
#[uniffi::export(Display)]
pub enum CatastrophicRecoveryError {
    #[error("Cove could not verify the backup. Local data was kept.")]
    BackupNotVerified,
    #[error("{0}")]
    Failure(String),
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum CatastrophicCloudRestoreResult {
    BackupFound,
    NoBackupFound {
        provider: CatastrophicCloudRestoreProvider,
    },
    Offline {
        provider: CatastrophicCloudRestoreProvider,
    },
    Unreadable,
    Inconclusive {
        provider: CatastrophicCloudRestoreProvider,
        reason: CatastrophicCloudRestoreInconclusiveReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum CatastrophicCloudRestoreProvider {
    ICloudDrive,
    GoogleDrive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum CatastrophicCloudRestoreInconclusiveReason {
    AuthorizationRequired,
    QuotaExceeded,
    ProviderUnavailable,
    AccountUnavailable,
    SyncPending,
    Unknown,
}

/// Only the explicit startup confirmation can request a passkey before bootstrap
pub(crate) struct StartupRestoreTap(());

struct VerifiedRestore;

#[derive(Debug)]
enum StartupCheckFailure {
    FolderListing,
    PasskeyOrWrapper,
    WrapperUpload,
    WalletListing,
    WalletUpload,
    WalletRead,
    WalletImport,
    NoWallets,
}

impl StartupRestoreTap {
    async fn verify(self) -> Result<VerifiedRestore, StartupCheckFailure> {
        let cloud = CloudStorage::global_explicit_client();
        let namespaces =
            cloud.list_namespaces().await.map_err(|_| StartupCheckFailure::FolderListing)?;

        let grant = PermitGrant::startup_restore(self);
        let authority = PasskeyRequestAuthority::Interactive(grant.permit());
        let matcher = NamespacePasskeyMatcher::new(&cloud, PasskeyAccess::global(), &authority);
        let matches = matcher
            .match_for_erase(&namespaces)
            .await
            .ok_or(StartupCheckFailure::PasskeyOrWrapper)?;

        let mut has_wallet = false;
        for matched in matches {
            let reader = FolderReader::new(cloud.clone(), &matched.key);

            // a legacy wrapper must not vouch for a replacement still uploading on this device
            let wrapper = cloud
                .is_current_backup_uploaded(
                    reader.namespace().to_owned(),
                    MASTER_KEY_RECORD_ID.to_owned(),
                )
                .await
                .map_err(|_| StartupCheckFailure::WrapperUpload)?;

            if wrapper != CloudBackupUploadStatus::Uploaded {
                return Err(StartupCheckFailure::WrapperUpload);
            }

            // iCloud's fast snapshot contains only the files visible on this device
            let records = cloud
                .list_wallet_backups(reader.namespace().to_owned())
                .await
                .map_err(|_| StartupCheckFailure::WalletListing)?;

            for id in records {
                let status = cloud
                    .is_current_backup_uploaded(reader.namespace().to_owned(), id.clone())
                    .await
                    .map_err(|_| StartupCheckFailure::WalletUpload)?;

                if status != CloudBackupUploadStatus::Uploaded {
                    return Err(StartupCheckFailure::WalletUpload);
                }

                let wallet =
                    reader.download(&id).await.map_err(|_| StartupCheckFailure::WalletRead)?;
                wallet.check_startup_restore().map_err(|_| StartupCheckFailure::WalletImport)?;
                has_wallet = true;
            }
        }

        has_wallet.then_some(VerifiedRestore).ok_or(StartupCheckFailure::NoWallets)
    }
}

/// Verify the selected passkey and wallet contents before the confirmed Erase and Restore
#[uniffi::export(async_runtime = "tokio")]
pub async fn reset_local_data_for_cloud_restore() -> Result<(), CatastrophicRecoveryError> {
    let verified = StartupRestoreTap(()).verify().await.map_err(|stage| {
        warn!(?stage, "Startup backup verification stopped");
        CatastrophicRecoveryError::BackupNotVerified
    })?;

    reset_local_data(ResetConsent::CloudRestore(verified))
}

enum ResetConsent {
    CloudRestore(VerifiedRestore),
    WipeOnly,
}

/// Erase local data after the separate Wipe Data confirmation
///
/// Removes wallet keychain items, deletes local databases, then reinitializes
/// the database handle so bootstrap can start from a clean state
#[uniffi::export]
pub fn reset_local_data_for_catastrophic_recovery() -> Result<(), CatastrophicRecoveryError> {
    reset_local_data(ResetConsent::WipeOnly)
}

fn reset_local_data(_consent: ResetConsent) -> Result<(), CatastrophicRecoveryError> {
    // the cleanup permit is held until the database is reinitialized, so no Cloud Backup manager
    // can bootstrap on the old database in between; it would own a namespace this reset deletes
    let cleanup = wipe_local_data_for_catastrophic_recovery()?;
    cove_cspp::Cspp::<Keychain>::clear_cached_master_key();
    let reinit = reinit_database_after_catastrophic_recovery();
    drop(cleanup);
    reinit
}

// runtime-free: awaits only the platform's CloudStorageAccess callbacks
#[uniffi::export]
pub async fn check_catastrophic_cloud_restore_backup(
    provider: CatastrophicCloudRestoreProvider,
) -> CatastrophicCloudRestoreResult {
    catastrophic_cloud_restore_check_result(
        CloudStorage::global_explicit_client().has_cloud_restore_candidate().await,
        provider,
    )
}

fn catastrophic_cloud_restore_check_result(
    result: Result<bool, CloudStorageError>,
    provider: CatastrophicCloudRestoreProvider,
) -> CatastrophicCloudRestoreResult {
    match result {
        Ok(true) => CatastrophicCloudRestoreResult::BackupFound,
        Ok(false) => CatastrophicCloudRestoreResult::NoBackupFound { provider },
        Err(error) => catastrophic_cloud_restore_error(error, provider),
    }
}

fn catastrophic_cloud_restore_error(
    error: CloudStorageError,
    provider: CatastrophicCloudRestoreProvider,
) -> CatastrophicCloudRestoreResult {
    match error {
        CloudStorageError::AuthorizationRequired(message) => {
            if !message.trim().is_empty() {
                warn!("Catastrophic cloud restore check authorization required: {message}");
            }

            CatastrophicCloudRestoreResult::Inconclusive {
                provider,
                reason: CatastrophicCloudRestoreInconclusiveReason::AuthorizationRequired,
            }
        }
        CloudStorageError::Offline(message) => {
            warn!("Catastrophic cloud restore check offline: {message}");
            CatastrophicCloudRestoreResult::Offline { provider }
        }
        CloudStorageError::NotFound(_) => {
            CatastrophicCloudRestoreResult::NoBackupFound { provider }
        }
        CloudStorageError::DownloadFailed(message) => {
            warn!("Catastrophic cloud restore check unreadable backup: {message}");
            CatastrophicCloudRestoreResult::Unreadable
        }
        CloudStorageError::InvalidNamespace(message) => {
            warn!("Catastrophic cloud restore check invalid namespace: {message}");
            CatastrophicCloudRestoreResult::Unreadable
        }
        CloudStorageError::AccountUnavailable(_) => CatastrophicCloudRestoreResult::Inconclusive {
            provider,
            reason: CatastrophicCloudRestoreInconclusiveReason::AccountUnavailable,
        },
        CloudStorageError::SyncPending(_) => CatastrophicCloudRestoreResult::Inconclusive {
            provider,
            reason: CatastrophicCloudRestoreInconclusiveReason::SyncPending,
        },
        CloudStorageError::QuotaExceeded => CatastrophicCloudRestoreResult::Inconclusive {
            provider,
            reason: CatastrophicCloudRestoreInconclusiveReason::QuotaExceeded,
        },
        CloudStorageError::NotAvailable(message) => {
            warn!("Catastrophic cloud restore check provider unavailable: {message}");
            CatastrophicCloudRestoreResult::Inconclusive {
                provider,
                reason: CatastrophicCloudRestoreInconclusiveReason::ProviderUnavailable,
            }
        }
        CloudStorageError::UploadFailed(message) => {
            warn!("Catastrophic cloud restore check failed: {message}");
            CatastrophicCloudRestoreResult::Inconclusive {
                provider,
                reason: CatastrophicCloudRestoreInconclusiveReason::Unknown,
            }
        }
    }
}

fn wipe_local_data_for_catastrophic_recovery()
-> Result<crate::wallet::deletion::RecoveryCleanup, CatastrophicRecoveryError> {
    let cleanup = crate::wallet::deletion::RecoveryCleanup::prepare_database_unavailable()
        .map_err_str(CatastrophicRecoveryError::Failure)?;
    cleanup.delete_all_wallet_items().map_err_str(CatastrophicRecoveryError::Failure)?;
    let receive_session_reset = cleanup
        .delete_key_teleport_receive_session()
        .map_err_str(CatastrophicRecoveryError::Failure)?;

    // no supervisor exists while the permit is held, so the permit owns the namespace here
    let owner = cleanup.cloud_backup_owner().ok_or_else(|| {
        CatastrophicRecoveryError::Failure("cloud backup cleanup permit missing".into())
    })?;
    CloudBackupKeychain::global()
        .clear_local_state(&owner)
        .map_err_str(CatastrophicRecoveryError::Failure)?;

    cleanup
        .purge_orphan_wallet_artifacts()
        .map_err_prefix("remove wallet artifacts", CatastrophicRecoveryError::Failure)?;

    // restore markers and locks must not survive the wallets they describe, or
    // the next bootstrap replays recovery against data this reset removed
    crate::backup::recovery::remove_all_restore_recovery_state()
        .map_err_str(CatastrophicRecoveryError::Failure)?;

    let root = &*cove_common::consts::ROOT_DATA_DIR;

    crate::database::migration::delete_main_database_files(root)
        .map_err_prefix("remove database", CatastrophicRecoveryError::Failure)?;

    receive_session_reset.commit();
    Ok(cleanup)
}

fn reinit_database_after_catastrophic_recovery() -> Result<(), CatastrophicRecoveryError> {
    crate::database::wallet_data::clear_database_connections();
    Database::try_reinit()
        .map_err_prefix("reinitialize database", CatastrophicRecoveryError::Failure)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cove_device::cloud_storage::CloudStorageError;

    #[test]
    fn catastrophic_cloud_restore_check_result_reports_backup_found() {
        assert_eq!(
            catastrophic_cloud_restore_check_result(
                Ok(true),
                CatastrophicCloudRestoreProvider::GoogleDrive
            ),
            CatastrophicCloudRestoreResult::BackupFound
        );
    }

    #[test]
    fn catastrophic_cloud_restore_check_result_reports_no_backup_found() {
        assert_eq!(
            catastrophic_cloud_restore_check_result(
                Ok(false),
                CatastrophicCloudRestoreProvider::ICloudDrive
            ),
            CatastrophicCloudRestoreResult::NoBackupFound {
                provider: CatastrophicCloudRestoreProvider::ICloudDrive
            }
        );
    }

    #[test]
    fn catastrophic_cloud_restore_error_requires_access_for_blank_authorization_message() {
        assert_eq!(
            catastrophic_cloud_restore_check_result(
                Err(CloudStorageError::AuthorizationRequired(" ".into())),
                CatastrophicCloudRestoreProvider::ICloudDrive
            ),
            CatastrophicCloudRestoreResult::Inconclusive {
                provider: CatastrophicCloudRestoreProvider::ICloudDrive,
                reason: CatastrophicCloudRestoreInconclusiveReason::AuthorizationRequired
            }
        );
    }

    #[test]
    fn catastrophic_cloud_restore_error_classifies_authorization_message() {
        assert_eq!(
            catastrophic_cloud_restore_check_result(
                Err(CloudStorageError::AuthorizationRequired("sign in before continuing".into())),
                CatastrophicCloudRestoreProvider::GoogleDrive
            ),
            CatastrophicCloudRestoreResult::Inconclusive {
                provider: CatastrophicCloudRestoreProvider::GoogleDrive,
                reason: CatastrophicCloudRestoreInconclusiveReason::AuthorizationRequired
            }
        );
    }

    #[test]
    fn catastrophic_cloud_restore_error_reports_offline_state() {
        assert_eq!(
            catastrophic_cloud_restore_check_result(
                Err(CloudStorageError::Offline("offline".into())),
                CatastrophicCloudRestoreProvider::GoogleDrive
            ),
            CatastrophicCloudRestoreResult::Offline {
                provider: CatastrophicCloudRestoreProvider::GoogleDrive
            }
        );
    }

    #[test]
    fn catastrophic_cloud_restore_error_treats_not_found_as_no_backup() {
        assert_eq!(
            catastrophic_cloud_restore_check_result(
                Err(CloudStorageError::NotFound("namespace".into())),
                CatastrophicCloudRestoreProvider::ICloudDrive
            ),
            CatastrophicCloudRestoreResult::NoBackupFound {
                provider: CatastrophicCloudRestoreProvider::ICloudDrive
            }
        );
    }

    #[test]
    fn catastrophic_cloud_restore_error_reports_unreadable_download_failure() {
        assert_eq!(
            catastrophic_cloud_restore_check_result(
                Err(CloudStorageError::DownloadFailed("bad json".into())),
                CatastrophicCloudRestoreProvider::GoogleDrive
            ),
            CatastrophicCloudRestoreResult::Unreadable
        );
    }

    #[test]
    fn catastrophic_cloud_restore_error_reports_unreadable_invalid_namespace() {
        assert_eq!(
            catastrophic_cloud_restore_check_result(
                Err(CloudStorageError::InvalidNamespace("bad namespace".into())),
                CatastrophicCloudRestoreProvider::GoogleDrive
            ),
            CatastrophicCloudRestoreResult::Unreadable
        );
    }

    #[test]
    fn catastrophic_cloud_restore_error_reports_quota_as_inconclusive() {
        assert_eq!(
            catastrophic_cloud_restore_check_result(
                Err(CloudStorageError::QuotaExceeded),
                CatastrophicCloudRestoreProvider::ICloudDrive
            ),
            CatastrophicCloudRestoreResult::Inconclusive {
                provider: CatastrophicCloudRestoreProvider::ICloudDrive,
                reason: CatastrophicCloudRestoreInconclusiveReason::QuotaExceeded
            }
        );
    }

    #[test]
    fn catastrophic_cloud_restore_error_reports_provider_unavailable_as_inconclusive() {
        assert_eq!(
            catastrophic_cloud_restore_check_result(
                Err(CloudStorageError::NotAvailable("service unavailable".into())),
                CatastrophicCloudRestoreProvider::GoogleDrive
            ),
            CatastrophicCloudRestoreResult::Inconclusive {
                provider: CatastrophicCloudRestoreProvider::GoogleDrive,
                reason: CatastrophicCloudRestoreInconclusiveReason::ProviderUnavailable
            }
        );
    }

    #[test]
    fn catastrophic_cloud_restore_error_reports_upload_failure_as_inconclusive() {
        assert_eq!(
            catastrophic_cloud_restore_check_result(
                Err(CloudStorageError::UploadFailed("upload failed".into())),
                CatastrophicCloudRestoreProvider::ICloudDrive
            ),
            CatastrophicCloudRestoreResult::Inconclusive {
                provider: CatastrophicCloudRestoreProvider::ICloudDrive,
                reason: CatastrophicCloudRestoreInconclusiveReason::Unknown
            }
        );
    }
}
