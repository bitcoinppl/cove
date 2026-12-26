//! Pending upload confirmation for Cloud Backup blobs
//!
//! Uploaded blobs are not trusted until a later cloud read confirms that the
//! expected revision is visible remotely. Authorization failures pause this
//! verifier without rewriting the persisted blob state. Each pass ends by
//! settling the pending source deletes whose replacements it may have confirmed

use act_zero::call;
use cove_cspp::backup_data::EncryptedWalletBackup;
use cove_device::cloud_storage::{CloudBackupUploadStatus, CloudStorage, CloudStorageError};
use cove_device::keychain::Keychain;
use cove_util::json::JsonDecodeError;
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
use crate::manager::cloud_backup_manager::wallets::WalletBackupReader;
use crate::manager::cloud_backup_manager::{
    PendingUploadVerificationState, RustCloudBackupManager, SYNC_HEALTH_MISSING_MASTER_KEY_MESSAGE,
    master_key_wrapper_revision_hash,
};

enum BlobCheckResult {
    Confirmed,
    NotYetUploaded,
    Stale(String),
    AuthorizationRequired { error: String },
    Failed { error: String, retryable: bool, issue: Option<CloudStorageIssue> },
}

impl BlobCheckResult {
    fn terminal_failure(error: String) -> Self {
        Self::Failed { error, retryable: false, issue: None }
    }

    /// An unreadable keychain, such as a locked device, proves nothing about the key, so the
    /// check stays pending and resumes on a later pass
    fn master_key_load_failure(error: cove_cspp::CsppError) -> Self {
        let retryable = matches!(error, cove_cspp::CsppError::Read(_));

        Self::Failed { error: format!("load local master key: {error}"), retryable, issue: None }
    }

    fn cloud_storage_failure(error: CloudStorageError) -> Self {
        if error.requires_account_action() {
            return Self::AuthorizationRequired { error: error.to_string() };
        }

        let retryable = matches!(
            error,
            CloudStorageError::Offline(_)
                | CloudStorageError::NotAvailable(_)
                | CloudStorageError::DownloadFailed(_)
        );

        let issue = RustCloudBackupManager::persistable_cloud_storage_issue(error.clone().into());

        Self::Failed { error: error.to_string(), retryable, issue }
    }
}

/// Summary of one pending upload verifier pass
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingUploadRunOutcome {
    Idle,
    StillPending,
    Confirmed,
    Failed,
    BlockedOnAuthorization,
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

        let mut had_pending = false;
        let mut any_failed = false;
        let mut blocked_on_authorization = false;

        for sync_state in &states {
            let current_state = match &sync_state.state {
                PersistedCloudBlobState::UploadedPendingConfirmation(state) => state.clone(),
                _ => continue,
            };

            had_pending = true;
            let result = self.check_blob(sync_state, &current_state).await;

            if let BlobCheckResult::AuthorizationRequired { error } = &result {
                warn!(
                    "Pending upload verification: paused until cloud authorization is restored error={error}"
                );
                // pause without changing blob state so authorization recovery can resume
                blocked_on_authorization = true;
                break;
            }

            let next_state = Self::apply_blob_result(sync_state, &current_state, &result);
            let persisted = match table.set_if_current(sync_state, &next_state) {
                Ok(persisted) => persisted,
                Err(error) => {
                    error!("Pending upload verification: failed to persist state: {error}");
                    return PendingUploadVerificationState::Confirming;
                }
            };

            if !persisted {
                continue;
            }

            if matches!(next_state.state, PersistedCloudBlobState::Failed(_)) {
                any_failed = true;
            }

            // Failed and Confirmed both change what an open detail shows; Dirty notices are
            // dropped inside show_upload_state because only a refresh can place that row
            self.0.show_upload_state(&next_state);

            self.log_blob_result(&next_state, &result);
            self.schedule_retry_if_needed(&next_state);
        }

        if !blocked_on_authorization
            && let Some(settlement) = self.ready_pending_verification_settlement().await
        {
            // a worker may wait on the lifecycle owner, and waiting here means the pending state
            // read below already reflects the settle
            if let Err(error) =
                call!(self.0.supervisor.settle_pending_verification(settlement)).await
            {
                warn!(
                    "Pending upload verification: lifecycle owner stopped before settling: {error}"
                );
            }
        }

        // after this pass's confirmations, so a source whose replacements just confirmed is
        // deleted in the same pass
        if !blocked_on_authorization {
            PendingSourceDeletes(&self.0).settle().await;
        }

        let has_pending = self.0.has_pending_cloud_upload_verification();
        self.send_pending_state(blocked_on_authorization, has_pending);
        self.0.refresh_sync_health();

        let outcome =
            Self::run_outcome(blocked_on_authorization, had_pending, has_pending, any_failed);
        match outcome {
            PendingUploadRunOutcome::Idle => {
                info!("Pending upload verification: no pending blobs");
            }
            PendingUploadRunOutcome::StillPending => {
                info!("Pending upload verification: still pending");
            }
            PendingUploadRunOutcome::Confirmed => {
                info!("Pending upload verification: all blobs confirmed");
            }
            PendingUploadRunOutcome::Failed => {
                warn!("Pending upload verification: completed with failures");
            }
            PendingUploadRunOutcome::BlockedOnAuthorization => {}
        }

        match outcome {
            PendingUploadRunOutcome::BlockedOnAuthorization => {
                PendingUploadVerificationState::BlockedOnAuthorization
            }
            PendingUploadRunOutcome::StillPending => PendingUploadVerificationState::Confirming,
            PendingUploadRunOutcome::Idle
            | PendingUploadRunOutcome::Confirmed
            | PendingUploadRunOutcome::Failed => PendingUploadVerificationState::Idle,
        }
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

    fn run_outcome(
        blocked_on_authorization: bool,
        had_pending: bool,
        has_pending: bool,
        any_failed: bool,
    ) -> PendingUploadRunOutcome {
        if blocked_on_authorization {
            return PendingUploadRunOutcome::BlockedOnAuthorization;
        }

        if has_pending {
            return PendingUploadRunOutcome::StillPending;
        }

        if any_failed {
            return PendingUploadRunOutcome::Failed;
        }

        if had_pending {
            return PendingUploadRunOutcome::Confirmed;
        }

        PendingUploadRunOutcome::Idle
    }

    async fn check_blob(
        &self,
        sync_state: &PersistedCloudBlobSyncState,
        current: &CloudBlobUploadedPendingConfirmationState,
    ) -> BlobCheckResult {
        if sync_state.is_master_key_wrapper() {
            return self.check_master_key_wrapper(&sync_state.namespace_id, current).await;
        }

        self.check_wallet_blob(sync_state, current).await
    }

    async fn check_master_key_wrapper(
        &self,
        namespace_id: &str,
        current: &CloudBlobUploadedPendingConfirmationState,
    ) -> BlobCheckResult {
        let cloud = CloudStorage::global_silent_client();

        // a legacy copy counts only when nothing is at the written location, so it never vouches
        // for a new upload still staged there, and a wrapper Verify read only at the legacy
        // location still confirms
        match cloud
            .is_current_backup_uploaded(
                namespace_id.to_string(),
                cove_cspp::backup_data::MASTER_KEY_RECORD_ID.to_string(),
            )
            .await
        {
            Ok(CloudBackupUploadStatus::Uploaded) => {
                info!("Pending upload verification: master key wrapper upload_state=uploaded")
            }
            Ok(CloudBackupUploadStatus::Pending) => {
                info!("Pending upload verification: master key wrapper upload_state=pending");
                return BlobCheckResult::NotYetUploaded;
            }
            Ok(CloudBackupUploadStatus::NotFound) => {
                info!("Pending upload verification: master key wrapper upload_state=not_found");
                return BlobCheckResult::NotYetUploaded;
            }
            Err(error) => return BlobCheckResult::cloud_storage_failure(error),
        }

        match cloud.download_master_key_backup(namespace_id.to_string()).await {
            Ok(bytes) => {
                let remote_revision = master_key_wrapper_revision_hash(&bytes);
                if remote_revision == current.revision_hash {
                    BlobCheckResult::Confirmed
                } else {
                    warn!(
                        "master key wrapper hash mismatch expected_revision={} actual_revision={remote_revision}",
                        current.revision_hash
                    );
                    BlobCheckResult::NotYetUploaded
                }
            }
            Err(CloudStorageError::NotFound(_)) => BlobCheckResult::NotYetUploaded,
            Err(error) => BlobCheckResult::cloud_storage_failure(error),
        }
    }

    async fn check_wallet_blob(
        &self,
        sync_state: &PersistedCloudBlobSyncState,
        current: &CloudBlobUploadedPendingConfirmationState,
    ) -> BlobCheckResult {
        let cloud = CloudStorage::global_silent_client();

        // this device wrote the record to its upload location, so a legacy copy proves nothing,
        // and a missing written copy uploads again rather than being judged by a legacy one
        match cloud
            .is_written_backup_uploaded(
                sync_state.namespace_id.clone(),
                sync_state.record_id().to_string(),
            )
            .await
        {
            Ok(CloudBackupUploadStatus::Uploaded) => info!(
                "Pending upload verification: wallet upload_state=uploaded record_id={}",
                sync_state.record_id()
            ),
            Ok(CloudBackupUploadStatus::Pending) => {
                info!(
                    "Pending upload verification: wallet upload_state=pending record_id={}",
                    sync_state.record_id()
                );
                return BlobCheckResult::NotYetUploaded;
            }
            Ok(CloudBackupUploadStatus::NotFound) => {
                info!(
                    "Pending upload verification: wallet upload_state=not_found record_id={}",
                    sync_state.record_id()
                );
                return BlobCheckResult::NotYetUploaded;
            }
            Err(error) => return BlobCheckResult::cloud_storage_failure(error),
        }

        let cspp = cove_cspp::Cspp::new(Keychain::global().clone());
        let master_key = match cspp.load_master_key_from_store() {
            Ok(master_key) => {
                master_key.and_then(|key| key.for_namespace(&sync_state.namespace_id).into_owned())
            }
            Err(error) => return BlobCheckResult::master_key_load_failure(error),
        };

        // a copy another backup's key opens is no backup of this one, as if there were no key
        let Some(master_key) = master_key else {
            return BlobCheckResult::terminal_failure("no local master key available".into());
        };

        let reader = WalletBackupReader::new(cloud.clone(), &master_key);

        let wallet_download_result = cloud
            .download_wallet_backup(
                sync_state.namespace_id.clone(),
                sync_state.record_id().to_string(),
            )
            .await;

        let wallet_json = match wallet_download_result {
            Ok(wallet_json) => wallet_json,
            Err(CloudStorageError::NotFound(_)) => return BlobCheckResult::NotYetUploaded,
            Err(error) => return BlobCheckResult::cloud_storage_failure(error),
        };

        let encrypted: EncryptedWalletBackup = match serde_json::from_slice(&wallet_json) {
            Ok(encrypted) => encrypted,
            Err(error) => {
                let error = JsonDecodeError::from(error);
                return BlobCheckResult::terminal_failure(format!(
                    "deserialize wallet backup: {error}"
                ));
            }
        };

        if let Err(unsupported) = encrypted.backup_version() {
            return BlobCheckResult::terminal_failure(format!(
                "unsupported wallet backup version {}",
                unsupported.0
            ));
        }
        match reader.decrypt_entry(&encrypted) {
            Ok(entry) => {
                if let Err(error) = encrypted.remote_metadata.normalized_wallet(
                    &sync_state.namespace_id,
                    sync_state.record_id(),
                    Some(entry.wallet_id.as_str()),
                ) {
                    return BlobCheckResult::terminal_failure(format!(
                        "normalize wallet payload: {error}"
                    ));
                }

                if entry.content_revision_hash == current.revision_hash {
                    BlobCheckResult::Confirmed
                } else {
                    BlobCheckResult::Stale(entry.content_revision_hash.clone())
                }
            }
            Err(error) => {
                BlobCheckResult::terminal_failure(format!("decrypt wallet backup: {error}"))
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
            | BlobCheckResult::Failed { retryable: true, .. } => {
                PersistedCloudBlobState::UploadedPendingConfirmation(
                    CloudBlobUploadedPendingConfirmationState {
                        revision_hash: current.revision_hash.clone(),
                        uploaded_at: current.uploaded_at,
                        attempt_count: next_attempt_count,
                        last_checked_at: Some(checked_at),
                    },
                )
            }
            BlobCheckResult::Failed { error, retryable: false, issue } => {
                PersistedCloudBlobState::Failed(CloudBlobFailedState {
                    revision_hash: Some(current.revision_hash.clone()),
                    retryable: false,
                    error: error.clone(),
                    issue: *issue,
                    failed_at: checked_at,
                })
            }
            BlobCheckResult::AuthorizationRequired { .. } => unreachable!(
                "authorization-required results should pause verification without persisting a new state"
            ),
        };

        sync_state.with_state(state)
    }

    fn schedule_retry_if_needed(&self, sync_state: &PersistedCloudBlobSyncState) {
        let wallet_id = match sync_state.record_key() {
            CloudBackupRecordKey::Wallet(wallet_id, _) => wallet_id.clone(),
            CloudBackupRecordKey::MasterKeyWrapper | CloudBackupRecordKey::Corrupted(_) => {
                return;
            }
        };

        if !matches!(sync_state.state, PersistedCloudBlobState::Dirty(_)) {
            return;
        }

        self.0.schedule_wallet_upload(wallet_id, true);
    }

    fn log_blob_result(&self, sync_state: &PersistedCloudBlobSyncState, result: &BlobCheckResult) {
        match (&sync_state.state, result) {
            (PersistedCloudBlobState::Confirmed(_), BlobCheckResult::Confirmed) => {
                info!(
                    "Pending upload verification: confirmed record_id={}",
                    sync_state.record_id()
                );
            }
            (
                PersistedCloudBlobState::UploadedPendingConfirmation(state),
                BlobCheckResult::NotYetUploaded,
            ) => {
                info!(
                    "Pending upload verification: not yet uploaded record_id={} attempts={} checked_at={}",
                    sync_state.record_id(),
                    state.attempt_count,
                    state.last_checked_at.unwrap_or_default()
                );
            }
            (PersistedCloudBlobState::Dirty(_), BlobCheckResult::NotYetUploaded) => {
                warn!(
                    "Pending upload verification: retrying wallet upload after repeated missing remote confirmation"
                );
            }
            (
                PersistedCloudBlobState::UploadedPendingConfirmation(state),
                BlobCheckResult::Stale(remote_revision),
            ) => {
                info!(
                    "Pending upload verification: stale remote revision record_id={} attempts={} checked_at={} expected_revision={} remote_revision={remote_revision}",
                    sync_state.record_id(),
                    state.attempt_count,
                    state.last_checked_at.unwrap_or_default(),
                    state.revision_hash
                );
            }
            (PersistedCloudBlobState::Dirty(_), BlobCheckResult::Stale(remote_revision)) => {
                warn!(
                    "Pending upload verification: retrying wallet upload after repeated stale remote revision remote_revision={remote_revision}"
                );
            }
            (
                PersistedCloudBlobState::UploadedPendingConfirmation(state),
                BlobCheckResult::Failed { error, .. },
            ) => {
                warn!(
                    "Pending upload verification: check failed attempts={} checked_at={} error={error}",
                    state.attempt_count,
                    state.last_checked_at.unwrap_or_default()
                );
            }
            (PersistedCloudBlobState::Failed(_), BlobCheckResult::Failed { error, .. }) => {
                warn!("Pending upload verification: terminal failure error={error}");
            }
            (
                PersistedCloudBlobState::UploadedPendingConfirmation(state),
                BlobCheckResult::AuthorizationRequired { error },
            ) => {
                warn!(
                    "Pending upload verification: authorization required attempts={} checked_at={} error={error}",
                    state.attempt_count,
                    state.last_checked_at.unwrap_or_default()
                );
            }
            _ => {}
        }
    }

    fn send_pending_state(&self, blocked_on_authorization: bool, pending: bool) {
        if blocked_on_authorization {
            let state = PendingUploadVerificationState::BlockedOnAuthorization;
            self.0.reconcile_pending_upload_verification(state);
            return;
        }

        if pending {
            let state = PendingUploadVerificationState::Confirming;
            self.0.reconcile_pending_upload_verification(state);
            return;
        }

        let state = match self.0.pending_verification_completion() {
            Some(_) => PendingUploadVerificationState::Confirming,
            None => PendingUploadVerificationState::Idle,
        };

        self.0.reconcile_pending_upload_verification(state);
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
            &BlobCheckResult::Failed { error: "offline".into(), retryable: true, issue: None },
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
            &BlobCheckResult::Failed { error: "bad data".into(), retryable: false, issue: None },
        );

        assert!(matches!(blob.state, PersistedCloudBlobState::Failed(_)));
    }

    #[test]
    fn cloud_storage_failure_result_retries_offline_errors() {
        let result =
            BlobCheckResult::cloud_storage_failure(CloudStorageError::Offline("offline".into()));

        assert!(matches!(result, BlobCheckResult::Failed { retryable: true, .. }));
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
        assert!(matches!(corrupt, BlobCheckResult::Failed { retryable: false, .. }));
    }

    #[test]
    fn run_outcome_treats_failures_as_distinct_from_confirmed() {
        assert_eq!(
            PendingUploadVerifier::run_outcome(false, true, false, true),
            PendingUploadRunOutcome::Failed
        );
        assert_eq!(
            PendingUploadVerifier::run_outcome(false, true, false, false),
            PendingUploadRunOutcome::Confirmed
        );
        assert_eq!(
            PendingUploadVerifier::run_outcome(false, false, false, false),
            PendingUploadRunOutcome::Idle
        );
        assert_eq!(
            PendingUploadVerifier::run_outcome(true, true, true, true),
            PendingUploadRunOutcome::BlockedOnAuthorization
        );
    }
}
