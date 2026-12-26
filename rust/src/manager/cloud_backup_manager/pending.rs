mod detail;
mod queue_processor;
mod remote_evidence;
mod source_deletes;

use std::time::Duration;

use act_zero::send;
use backon::{BackoffBuilder as _, FibonacciBuilder};
use tokio::sync::Mutex;
use tracing::error;

use self::queue_processor::PendingUploadVerifier;
use super::cloud_inventory::LocalUploadStatus;
use super::owner::inventory::InventoryInput;
use super::{CloudBackupError, PendingUploadVerificationState, RustCloudBackupManager};
use crate::database::Database;
use crate::database::cloud_backup::{
    CloudBackupRecordKey, CloudBlobDirtyState, CloudBlobFailedState,
    CloudBlobUploadedPendingConfirmationState, CloudStorageIssue, PersistedCloudBlobState,
    PersistedCloudBlobSyncState,
};

pub(crate) use detail::remote_wallet_revision_matches;
pub(crate) use remote_evidence::RemoteRevisionEvidence;

pub(crate) const MASTER_KEY_UPLOAD_CONFIRMATION_GRACE: Duration = Duration::from_secs(60);
pub(crate) const MAX_PENDING_UPLOAD_VERIFICATION_DELAY: Duration = Duration::from_secs(10);

static PENDING_UPLOAD_VERIFIER_LOCK: Mutex<()> = Mutex::const_new(());

pub(crate) fn build_pending_upload_backoff() -> backon::FibonacciBackoff {
    FibonacciBuilder::default()
        .with_max_delay(MAX_PENDING_UPLOAD_VERIFICATION_DELAY)
        .without_max_times()
        .build()
}

/// The state of an upload that returned and that nothing has checked at the provider yet
pub(crate) fn uploaded_pending_confirmation(
    revision_hash: String,
    uploaded_at: u64,
) -> PersistedCloudBlobState {
    PersistedCloudBlobState::UploadedPendingConfirmation(
        CloudBlobUploadedPendingConfirmationState {
            revision_hash,
            uploaded_at,
            attempt_count: 0,
            last_checked_at: None,
        },
    )
}

impl RustCloudBackupManager {
    /// Hands remote revision evidence to the supervisor, the one owner that confirms uploads
    /// from it
    ///
    /// Sent rather than awaited: an Enable recovery refreshes the detail inside a supervisor
    /// handler, so waiting for the supervisor here would deadlock it
    pub(crate) fn confirm_remote_revisions(&self, evidence: RemoteRevisionEvidence) {
        send!(self.supervisor.confirm_remote_revisions(evidence));
    }

    pub(crate) fn replace_blob_state_if_current(
        &self,
        current_state: &PersistedCloudBlobSyncState,
        next_state: PersistedCloudBlobState,
        error_context: &'static str,
    ) -> Result<bool, CloudBackupError> {
        let next_sync_state = current_state.with_state(next_state);

        Database::global()
            .cloud_blob_sync_states
            .set_if_current(current_state, &next_sync_state)
            .map_err(|source| CloudBackupError::internal_context(error_context, source))
    }

    pub(crate) fn mark_blob_uploaded_pending_confirmation(
        &self,
        namespace_id: &str,
        record_key: CloudBackupRecordKey,
        revision_hash: String,
        uploaded_at: u64,
    ) -> Result<(), CloudBackupError> {
        let sync_state = PersistedCloudBlobSyncState::from_record_key(
            namespace_id.to_string(),
            record_key,
            uploaded_pending_confirmation(revision_hash, uploaded_at),
        );

        Database::global().cloud_blob_sync_states.set(&sync_state).map_err(|source| {
            CloudBackupError::internal_context("persist uploaded cloud blob state", source)
        })?;
        self.start_confirming_upload(&sync_state);

        Ok(())
    }

    /// Marks the upload to `namespace_id` pending confirmation, only while no row holds its record
    pub(crate) fn mark_blob_uploaded_pending_confirmation_if_absent(
        &self,
        namespace_id: &str,
        record_key: CloudBackupRecordKey,
        revision_hash: String,
        uploaded_at: u64,
    ) -> Result<bool, CloudBackupError> {
        let sync_state = PersistedCloudBlobSyncState::from_record_key(
            namespace_id.to_string(),
            record_key,
            uploaded_pending_confirmation(revision_hash, uploaded_at),
        );
        let inserted = Database::global()
            .cloud_blob_sync_states
            .set_if_absent(&sync_state)
            .map_err(|source| {
                CloudBackupError::internal_context("persist uploaded cloud blob state", source)
            })?;

        if inserted {
            self.start_confirming_upload(&sync_state);
        }

        Ok(inserted)
    }

    /// Marks the upload to `namespace_id` pending confirmation, only while the row is still
    /// `current_state`; the row then names `namespace_id`, where the confirmation reads it
    pub(crate) fn mark_blob_uploaded_pending_confirmation_if_current(
        &self,
        current_state: &PersistedCloudBlobSyncState,
        namespace_id: &str,
        revision_hash: String,
        uploaded_at: u64,
    ) -> Result<bool, CloudBackupError> {
        let next_state = current_state
            .uploaded_to(namespace_id, uploaded_pending_confirmation(revision_hash, uploaded_at));
        let updated = Database::global()
            .cloud_blob_sync_states
            .set_if_current(current_state, &next_state)
            .map_err(|source| {
                CloudBackupError::internal_context("persist uploaded cloud blob state", source)
            })?;

        if updated {
            self.start_confirming_upload(&next_state);
        }

        Ok(updated)
    }

    /// Shows an upload just marked pending confirmation and sets the verifier on it
    fn start_confirming_upload(&self, sync_state: &PersistedCloudBlobSyncState) {
        self.show_upload_state(sync_state);

        if sync_state.is_master_key_wrapper() {
            send!(
                self.supervisor
                    .start_master_key_upload_confirmation_grace(sync_state.namespace_id.clone())
            );
        }

        self.reconcile_pending_upload_verification(PendingUploadVerificationState::Confirming);
        self.wake_pending_upload_verifier();
        self.start_pending_upload_verification_loop();
    }

    pub(crate) fn mark_blob_failed_if_current(
        &self,
        current_state: &PersistedCloudBlobSyncState,
        revision_hash: Option<String>,
        retryable: bool,
        issue: Option<CloudStorageIssue>,
        error: String,
    ) -> Result<bool, CloudBackupError> {
        let failed_at = cove_util::time::unix_timestamp_secs_or_zero();

        let failed = PersistedCloudBlobState::Failed(CloudBlobFailedState {
            revision_hash,
            retryable,
            error,
            issue,
            failed_at,
        });
        let updated = self.replace_blob_state_if_current(
            current_state,
            failed.clone(),
            "persist failed cloud blob state",
        )?;

        if updated {
            self.show_upload_state(&current_state.with_state(failed));
        }

        Ok(updated)
    }

    /// Shows a wallet upload's state on the detail after its row was written, when that state
    /// decides the wallet's row on its own
    ///
    /// The detail reads upload states only when it refreshes, and an upload asks for no refresh,
    /// so without this the detail keeps the state it read before, such as a failure after its
    /// retry succeeded, or a row still Failed after the verifier confirmed. The row is read
    /// again under the inventory lock rather than taken from `sync_state`, since a newer write,
    /// such as the verifier confirming an upload that just finished, may have landed before
    /// this call — and that confirmation is the status the open detail must show
    pub(crate) fn show_upload_state(&self, sync_state: &PersistedCloudBlobSyncState) {
        let CloudBackupRecordKey::Wallet(_, record_id) = sync_state.record_key() else { return };

        self.apply_inventory_with(|| {
            let current = Database::global()
                .cloud_blob_sync_states
                .get(record_id)
                .inspect_err(|error| error!("read upload state to show on the detail: {error}"))
                .ok()??;
            let status = LocalUploadStatus::from_persisted_notice(&current.state)?;

            Some(InventoryInput::LocalUploadStateChanged { record_id: record_id.clone(), status })
        });
    }

    /// Records that the wrapper in `namespace_id` holds another backup's master key, so no wallet
    /// there counts as backed up until a Verify opens one that holds the namespace's own
    ///
    /// Only this device's record changes. The wrapper may be the only copy of the other key, so
    /// the row isn't retryable and nothing uploads over it
    pub(crate) fn mark_master_key_wrapper_foreign(
        &self,
        namespace_id: String,
    ) -> Result<(), CloudBackupError> {
        let failed = PersistedCloudBlobState::Failed(CloudBlobFailedState {
            revision_hash: None,
            retryable: false,
            error: "the master key in the cloud belongs to another backup".into(),
            issue: None,
            failed_at: cove_util::time::unix_timestamp_secs_or_zero(),
        });
        let row = PersistedCloudBlobSyncState::master_key_wrapper(namespace_id, failed);

        Database::global().cloud_blob_sync_states.set(&row).map_err(|source| {
            CloudBackupError::internal_context("persist failed cloud blob state", source)
        })?;
        self.refresh_pending_upload_verification_state();
        self.refresh_sync_health();

        Ok(())
    }

    /// Puts an upload's row back to Dirty, only while the row is still the one the upload wrote
    ///
    /// A reset or a newer upload may have replaced or removed the row while the upload ran, and
    /// the newer row wins
    pub(crate) fn mark_blob_dirty_if_current(
        &self,
        current_state: &PersistedCloudBlobSyncState,
    ) -> Result<bool, CloudBackupError> {
        let changed_at = cove_util::time::unix_timestamp_secs_or_zero();

        self.replace_blob_state_if_current(
            current_state,
            PersistedCloudBlobState::Dirty(CloudBlobDirtyState { changed_at }),
            "persist dirty cloud blob state",
        )
    }

    pub(crate) fn remove_blob_sync_states<I>(&self, record_ids: I) -> Result<(), CloudBackupError>
    where
        I: IntoIterator<Item = String>,
    {
        let table = &Database::global().cloud_blob_sync_states;

        for record_id in record_ids {
            table.delete(&record_id).map_err(|source| {
                CloudBackupError::internal_context("remove cloud blob sync state", source)
            })?;
        }

        self.refresh_pending_upload_verification_state();
        self.wake_pending_upload_verifier();

        Ok(())
    }

    pub(crate) fn start_pending_upload_verification_loop(&self) {
        send!(self.supervisor.ensure_pending_upload_verification_loop());
    }

    pub(crate) async fn verify_pending_uploads_once(&self) -> PendingUploadVerificationState {
        // the persisted queue is process-global, so every manager shares one verifier pass
        let _guard = PENDING_UPLOAD_VERIFIER_LOCK.lock().await;

        PendingUploadVerifier(self.clone()).run_once().await
    }

    pub(crate) fn wake_pending_upload_verifier(&self) {
        send!(self.supervisor.wake_pending_upload_verifier());
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use tokio::sync::MutexGuard;

    use super::{
        PENDING_UPLOAD_VERIFIER_LOCK, PendingUploadVerificationState, PendingUploadVerifier,
        RustCloudBackupManager,
    };

    /// The one verifier pass, held by a test that reads and settles a confirmation itself
    ///
    /// A manager's own verifier loop waits for the guard before its next pass, so it cannot settle
    /// the marker under the test while the pass is held
    pub(crate) struct HeldVerifierPass {
        // held only so no other pass runs until this one is dropped
        _guard: MutexGuard<'static, ()>,
    }

    impl HeldVerifierPass {
        /// Runs the held pass for `manager`, as the manager's own verifier loop would
        pub(crate) async fn verify_once(
            &self,
            manager: &RustCloudBackupManager,
        ) -> PendingUploadVerificationState {
            PendingUploadVerifier(manager.clone()).run_once().await
        }
    }

    pub(crate) async fn hold_verifier_pass() -> HeldVerifierPass {
        HeldVerifierPass { _guard: PENDING_UPLOAD_VERIFIER_LOCK.lock().await }
    }
}
