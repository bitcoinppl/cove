//! Pending upload confirmation for Cloud Backup blobs
//!
//! Uploaded blobs are not trusted until a later cloud read confirms that the
//! expected revision is visible remotely. Authorization failures pause this
//! verifier without rewriting the persisted blob state. Each pass ends by
//! settling the pending source deletes whose replacements it may have confirmed

use act_zero::call;
use cove_device::cloud_storage::{CloudBackupUploadStatus, CloudStorage, CloudStorageError};
use cove_device::keychain::Keychain;
use tracing::{error, info, warn};

use super::MASTER_KEY_UPLOAD_CONFIRMATION_GRACE;
use super::source_deletes::PendingSourceDeletes;
use crate::database::Database;
use crate::database::cloud_backup::{
    CloudBackupRecordKey, CloudBlobConfirmedState, CloudBlobDirtyState, CloudBlobFailedState,
    CloudBlobUploadedPendingConfirmationState, CloudStorageIssue, PersistedCloudBlobState,
    PersistedCloudBlobSyncState,
};
use crate::manager::cloud_backup_manager::verify::PendingVerificationSettlement;
use crate::manager::cloud_backup_manager::wallets::{
    WalletBackupLookup, WalletBackupReadError, WalletBackupReader,
};
use crate::manager::cloud_backup_manager::{
    PendingUploadVerificationState, RustCloudBackupManager, SYNC_HEALTH_MISSING_MASTER_KEY_MESSAGE,
    master_key_wrapper_revision_hash,
};

enum BlobCheckResult {
    Confirmed,
    NotYetUploaded,
    Stale(String),
    Retry(String),
    Failed { error: String, issue: Option<CloudStorageIssue> },
}

impl BlobCheckResult {
    fn terminal_failure(error: String) -> Self {
        Self::Failed { error, issue: None }
    }

    fn master_key_load_failure(error: cove_cspp::CsppError) -> Self {
        let message = format!("load local master key: {error}");

        match error {
            cove_cspp::CsppError::Read(_) => Self::Retry(message),
            _ => Self::terminal_failure(message),
        }
    }
}

impl TryFrom<CloudStorageError> for BlobCheckResult {
    type Error = CloudStorageError;

    fn try_from(error: CloudStorageError) -> Result<Self, Self::Error> {
        match error {
            error if error.requires_account_action() => Err(error),
            CloudStorageError::Offline(_)
            | CloudStorageError::NotAvailable(_)
            | CloudStorageError::DownloadFailed(_) => Ok(Self::Retry(error.to_string())),
            _ => Ok(Self::Failed {
                issue: CloudStorageIssue::from(&error).persistable(),
                error: error.to_string(),
            }),
        }
    }
}

const MAX_PENDING_WALLET_UPLOAD_CONFIRMATION_ATTEMPTS: u32 = 3;

/// Confirms pending uploaded blobs against remote cloud storage
pub(crate) struct PendingUploadVerifier(pub(crate) RustCloudBackupManager);

impl PendingUploadVerifier {
    pub(crate) async fn run_once(&self) -> PendingUploadVerificationState {
        // before the rows are listed, so this pass already checks what it records
        self.0.record_uploads_missing_blob_rows().await;

        let table = &Database::global().cloud_blob_sync_states;
        let states = match table.list() {
            Ok(states) => states,
            Err(error) => {
                error!("Pending upload verification: failed to read sync states: {error}");
                return PendingUploadVerificationState::Confirming;
            }
        };

        for sync_state in &states {
            let PersistedCloudBlobState::UploadedPendingConfirmation(current) = &sync_state.state
            else {
                continue;
            };

            let result = match Self::check_blob(sync_state, current)
                .await
                .or_else(BlobCheckResult::try_from)
            {
                Ok(result) => result,
                Err(error) => {
                    warn!("Pending upload verification paused for cloud authorization: {error}");
                    return self.publish(PendingUploadVerificationState::BlockedOnAuthorization);
                }
            };

            let next = Self::apply_blob_result(sync_state, current, &result);

            match table.set_if_current(sync_state, &next) {
                Ok(true) => self.record_result(&next, result),
                Ok(false) => continue,
                Err(error) => {
                    error!("Pending upload verification: failed to persist state: {error}");
                    return PendingUploadVerificationState::Confirming;
                }
            }
        }

        if let Some(settlement) = self.ready_pending_verification_settlement().await
            && let Err(error) =
                call!(self.0.supervisor.settle_pending_verification(settlement)).await
        {
            warn!("Pending upload verification: lifecycle owner stopped before settling: {error}");
        }

        PendingSourceDeletes(&self.0).settle().await;

        let state = if self.0.has_pending_cloud_upload_verification() {
            PendingUploadVerificationState::Confirming
        } else {
            PendingUploadVerificationState::Idle
        };

        self.publish(state)
    }

    fn publish(&self, state: PendingUploadVerificationState) -> PendingUploadVerificationState {
        self.0.reconcile_pending_upload_verification(state);
        self.0.refresh_sync_health();
        state
    }

    /// Reads the owner's configuration and wallet set first, then the upload evidence under them,
    /// so a wallet change or a new configuration after the read makes the settlement stale instead
    /// of recording old evidence
    async fn ready_pending_verification_settlement(&self) -> Option<PendingVerificationSettlement> {
        // a worker may wait on the lifecycle owner
        let basis = match call!(self.0.supervisor.evidence_basis_for_confirmation()).await {
            Ok(basis) => basis,
            Err(error) => {
                warn!("Pending upload verification: lifecycle owner stopped: {error}");
                return None;
            }
        };

        self.0.ready_pending_verification_settlement(basis).await
    }

    async fn check_blob(
        row: &PersistedCloudBlobSyncState,
        current: &CloudBlobUploadedPendingConfirmationState,
    ) -> Result<BlobCheckResult, CloudStorageError> {
        use BlobCheckResult as Check;

        let cloud = CloudStorage::global_silent_client();
        let namespace = &row.namespace_id;
        let record_id = row.record_id();

        // A legacy wrapper may be the current backup. Only the written copy proves a wallet upload.
        let status = if row.is_master_key_wrapper() {
            cloud.is_current_backup_uploaded(namespace.clone(), record_id.to_owned()).await?
        } else {
            cloud.is_written_backup_uploaded(namespace.clone(), record_id.to_owned()).await?
        };

        if status != CloudBackupUploadStatus::Uploaded {
            return Ok(Check::NotYetUploaded);
        }

        if row.is_master_key_wrapper() {
            return match cloud.download_master_key_backup(namespace.clone()).await {
                Ok(bytes) if master_key_wrapper_revision_hash(&bytes) == current.revision_hash => {
                    Ok(Check::Confirmed)
                }
                Ok(_) | Err(CloudStorageError::NotFound(_)) => Ok(Check::NotYetUploaded),
                Err(error) => Err(error),
            };
        }

        let cspp = cove_cspp::Cspp::new(Keychain::global().clone());
        let master_key = match cspp.load_master_key_from_store() {
            Ok(master_key) => master_key.and_then(|key| key.for_namespace(namespace).into_owned()),
            Err(error) => return Ok(Check::master_key_load_failure(error)),
        };

        // a copy another backup's key opens is no backup of this one, as if there were no key
        let Some(master_key) = master_key else {
            return Ok(Check::terminal_failure("no local master key available".into()));
        };

        let reader = WalletBackupReader::new(cloud, &master_key);

        match reader.read_entry(record_id).await {
            Ok(WalletBackupLookup::Found(entry))
                if entry.content_revision_hash == current.revision_hash =>
            {
                Ok(Check::Confirmed)
            }
            Ok(WalletBackupLookup::Found(entry)) => {
                Ok(Check::Stale(entry.content_revision_hash.clone()))
            }
            Ok(WalletBackupLookup::NotFound) => Ok(Check::NotYetUploaded),
            Ok(WalletBackupLookup::UnsupportedVersion(version)) => {
                Ok(Check::terminal_failure(format!("unsupported wallet backup version {version}")))
            }
            Err(WalletBackupReadError::Download(error)) => Err(error),
            Err(WalletBackupReadError::Parse(error) | WalletBackupReadError::Decrypt(error)) => {
                Ok(Check::terminal_failure(error.to_string()))
            }
        }
    }

    fn apply_blob_result(
        sync_state: &PersistedCloudBlobSyncState,
        current: &CloudBlobUploadedPendingConfirmationState,
        result: &BlobCheckResult,
    ) -> PersistedCloudBlobSyncState {
        let checked_at = cove_util::time::unix_timestamp_secs_or_zero();
        let next_attempt_count = current.attempt_count + 1;

        let state = match result {
            BlobCheckResult::Confirmed => {
                PersistedCloudBlobState::Confirmed(CloudBlobConfirmedState {
                    revision_hash: current.revision_hash.clone(),
                    confirmed_at: checked_at,
                })
            }
            BlobCheckResult::NotYetUploaded | BlobCheckResult::Stale(_)
                if Self::should_retry_wallet_upload(sync_state, next_attempt_count) =>
            {
                PersistedCloudBlobState::Dirty(CloudBlobDirtyState { changed_at: checked_at })
            }
            BlobCheckResult::NotYetUploaded
                if Self::master_key_confirmation_expired(sync_state, current, checked_at) =>
            {
                PersistedCloudBlobState::Failed(CloudBlobFailedState {
                    revision_hash: Some(current.revision_hash.clone()),
                    retryable: false,
                    error: SYNC_HEALTH_MISSING_MASTER_KEY_MESSAGE.into(),
                    issue: None,
                    failed_at: checked_at,
                })
            }
            BlobCheckResult::NotYetUploaded
            | BlobCheckResult::Stale(_)
            | BlobCheckResult::Retry(_) => PersistedCloudBlobState::UploadedPendingConfirmation(
                CloudBlobUploadedPendingConfirmationState {
                    revision_hash: current.revision_hash.clone(),
                    uploaded_at: current.uploaded_at,
                    attempt_count: next_attempt_count,
                    last_checked_at: Some(checked_at),
                },
            ),
            BlobCheckResult::Failed { error, issue } => {
                PersistedCloudBlobState::Failed(CloudBlobFailedState {
                    revision_hash: Some(current.revision_hash.clone()),
                    retryable: false,
                    error: error.clone(),
                    issue: *issue,
                    failed_at: checked_at,
                })
            }
        };

        sync_state.with_state(state)
    }

    fn record_result(&self, row: &PersistedCloudBlobSyncState, result: BlobCheckResult) {
        let record_id = row.record_id();

        if let PersistedCloudBlobState::Failed(failure) = &row.state {
            warn!(record_id, "Pending upload verification failed: {}", failure.error);
            self.0.show_upload_state(row);
            return;
        }

        if row.is_dirty()
            && let CloudBackupRecordKey::Wallet(wallet_id, _) = row.record_key()
        {
            warn!(record_id, "Retrying wallet upload after repeated missing or stale revisions");
            self.0.schedule_wallet_upload(wallet_id.clone(), true);
            return;
        }

        match result {
            BlobCheckResult::Confirmed => info!(record_id, "Upload confirmed"),
            BlobCheckResult::Stale(revision) => {
                info!(record_id, revision, "Remote revision is stale")
            }
            BlobCheckResult::NotYetUploaded => info!(record_id, "Upload still pending"),
            BlobCheckResult::Retry(error) | BlobCheckResult::Failed { error, .. } => {
                warn!(record_id, "Upload check failed: {error}")
            }
        }
    }

    fn should_retry_wallet_upload(
        sync_state: &PersistedCloudBlobSyncState,
        next_attempt_count: u32,
    ) -> bool {
        sync_state.is_wallet_record()
            && next_attempt_count >= MAX_PENDING_WALLET_UPLOAD_CONFIRMATION_ATTEMPTS
    }

    fn master_key_confirmation_expired(
        sync_state: &PersistedCloudBlobSyncState,
        current: &CloudBlobUploadedPendingConfirmationState,
        checked_at: u64,
    ) -> bool {
        sync_state.is_master_key_wrapper()
            && checked_at.saturating_sub(current.uploaded_at)
                >= MASTER_KEY_UPLOAD_CONFIRMATION_GRACE.as_secs()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::cloud_backup::PersistedCloudBlobSyncState;

    fn wallet_pending_blob(attempt_count: u32) -> PersistedCloudBlobSyncState {
        PersistedCloudBlobSyncState::wallet(
            "ns-1".into(),
            "wallet-a".into(),
            "wallet-a".into(),
            PersistedCloudBlobState::UploadedPendingConfirmation(
                CloudBlobUploadedPendingConfirmationState {
                    revision_hash: "rev-1".into(),
                    uploaded_at: 10,
                    attempt_count,
                    last_checked_at: None,
                },
            ),
        )
    }

    #[test]
    fn apply_blob_result_confirms_blob() {
        let blob = wallet_pending_blob(0);

        let current = match &blob.state {
            PersistedCloudBlobState::UploadedPendingConfirmation(state) => state.clone(),
            _ => panic!("expected uploaded pending confirmation state"),
        };

        let blob =
            PendingUploadVerifier::apply_blob_result(&blob, &current, &BlobCheckResult::Confirmed);

        assert!(matches!(blob.state, PersistedCloudBlobState::Confirmed(_)));
    }

    #[test]
    fn apply_blob_result_tracks_pending_blob() {
        let blob = wallet_pending_blob(0);

        let current = match &blob.state {
            PersistedCloudBlobState::UploadedPendingConfirmation(state) => state.clone(),
            _ => panic!("expected uploaded pending confirmation state"),
        };

        let blob = PendingUploadVerifier::apply_blob_result(
            &blob,
            &current,
            &BlobCheckResult::NotYetUploaded,
        );

        let PersistedCloudBlobState::UploadedPendingConfirmation(state) = &blob.state else {
            panic!("expected uploaded pending confirmation state");
        };

        assert_eq!(state.attempt_count, 1);
        assert!(state.last_checked_at.is_some());
    }

    #[test]
    fn apply_blob_result_fails_expired_master_key_confirmation() {
        let checked_at = u64::try_from(jiff::Timestamp::now().as_second()).unwrap_or(0);
        let uploaded_at =
            checked_at.saturating_sub(super::super::MASTER_KEY_UPLOAD_CONFIRMATION_GRACE.as_secs());
        let blob = PersistedCloudBlobSyncState::master_key_wrapper(
            "ns-1".into(),
            PersistedCloudBlobState::UploadedPendingConfirmation(
                CloudBlobUploadedPendingConfirmationState {
                    revision_hash: "master-key-wrapper".into(),
                    uploaded_at,
                    attempt_count: 0,
                    last_checked_at: None,
                },
            ),
        );

        let current = match &blob.state {
            PersistedCloudBlobState::UploadedPendingConfirmation(state) => state.clone(),
            _ => panic!("expected uploaded pending confirmation state"),
        };

        let blob = PendingUploadVerifier::apply_blob_result(
            &blob,
            &current,
            &BlobCheckResult::NotYetUploaded,
        );

        assert!(matches!(
            blob.state,
            PersistedCloudBlobState::Failed(CloudBlobFailedState { retryable: false, .. })
        ));
    }

    #[test]
    fn apply_blob_result_keeps_pending_blob_when_remote_revision_is_stale() {
        let blob = wallet_pending_blob(0);

        let current = match &blob.state {
            PersistedCloudBlobState::UploadedPendingConfirmation(state) => state.clone(),
            _ => panic!("expected uploaded pending confirmation state"),
        };

        let blob = PendingUploadVerifier::apply_blob_result(
            &blob,
            &current,
            &BlobCheckResult::Stale("rev-0".into()),
        );

        let PersistedCloudBlobState::UploadedPendingConfirmation(state) = &blob.state else {
            panic!("expected uploaded pending confirmation state");
        };

        assert_eq!(state.revision_hash, "rev-1");
        assert_eq!(state.attempt_count, 1);
        assert!(state.last_checked_at.is_some());
    }

    #[test]
    fn apply_blob_result_retries_wallet_upload_after_threshold() {
        let blob = wallet_pending_blob(MAX_PENDING_WALLET_UPLOAD_CONFIRMATION_ATTEMPTS - 1);

        let current = match &blob.state {
            PersistedCloudBlobState::UploadedPendingConfirmation(state) => state.clone(),
            _ => panic!("expected uploaded pending confirmation state"),
        };

        let blob = PendingUploadVerifier::apply_blob_result(
            &blob,
            &current,
            &BlobCheckResult::NotYetUploaded,
        );

        assert!(matches!(blob.state, PersistedCloudBlobState::Dirty(_)));
    }

    #[test]
    fn apply_blob_result_keeps_retryable_failures_pending() {
        let blob = wallet_pending_blob(0);

        let current = match &blob.state {
            PersistedCloudBlobState::UploadedPendingConfirmation(state) => state.clone(),
            _ => panic!("expected uploaded pending confirmation state"),
        };

        let blob = PendingUploadVerifier::apply_blob_result(
            &blob,
            &current,
            &BlobCheckResult::Retry("offline".into()),
        );

        assert!(matches!(blob.state, PersistedCloudBlobState::UploadedPendingConfirmation(_)));
    }

    #[test]
    fn apply_blob_result_marks_terminal_failures_failed() {
        let blob = wallet_pending_blob(0);

        let current = match &blob.state {
            PersistedCloudBlobState::UploadedPendingConfirmation(state) => state.clone(),
            _ => panic!("expected uploaded pending confirmation state"),
        };

        let blob = PendingUploadVerifier::apply_blob_result(
            &blob,
            &current,
            &BlobCheckResult::terminal_failure("bad data".into()),
        );

        assert!(matches!(blob.state, PersistedCloudBlobState::Failed(_)));
    }

    #[test]
    fn cloud_storage_failure_result_retries_offline_errors() {
        let result = BlobCheckResult::try_from(CloudStorageError::Offline("offline".into()));

        assert!(matches!(result, Ok(BlobCheckResult::Retry(_))));
    }

    #[test]
    fn unreadable_master_key_keeps_the_upload_pending() {
        let blob = wallet_pending_blob(0);
        let PersistedCloudBlobState::UploadedPendingConfirmation(current) = blob.state.clone()
        else {
            panic!("expected uploaded pending confirmation state");
        };

        let unreadable = BlobCheckResult::master_key_load_failure(cove_cspp::CsppError::Read(
            "keychain locked".into(),
        ));
        let blob = PendingUploadVerifier::apply_blob_result(&blob, &current, &unreadable);
        assert!(matches!(blob.state, PersistedCloudBlobState::UploadedPendingConfirmation(_)));

        let corrupt = BlobCheckResult::master_key_load_failure(cove_cspp::CsppError::InvalidData(
            "bad entries".into(),
        ));
        assert!(matches!(corrupt, BlobCheckResult::Failed { issue: None, .. }));
    }

    #[test]
    fn account_action_pauses_instead_of_writing_a_failure() {
        for error in [
            CloudStorageError::AuthorizationRequired("consent".into()),
            CloudStorageError::AccountUnavailable("missing".into()),
        ] {
            assert_eq!(BlobCheckResult::try_from(error.clone()).err(), Some(error));
        }

        let quota = BlobCheckResult::try_from(CloudStorageError::QuotaExceeded).unwrap();
        assert!(matches!(
            quota,
            BlobCheckResult::Failed { issue: Some(CloudStorageIssue::QuotaExceeded), .. }
        ));
    }
}
