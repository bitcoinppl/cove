use std::collections::HashSet;

use crate::manager::cloud_backup_manager::owner::lifecycle::LifecycleWriter;
use act_zero::send;

use super::cloud_inventory::LocalUploadStatus;
use serde::{Deserialize, Serialize};
use tracing::error;

use super::owner::inventory::{
    InventoryInput, InventoryReadAt, InventoryResult, InventoryScope, RestoreAllBatch,
};
use super::verify::coordinator::CloudBackupVerificationCoordinator;
use super::{
    CloudBackupDetail, CloudBackupExclusiveOperationClaim, CloudBackupInventoryAuthority,
    CloudBackupInventoryIncompleteReason, CloudBackupListedDetail, CloudBackupManagerAction,
    CloudBackupRestoreAllState, CloudBackupRestoreFlow, CloudBackupStateReducerEvent,
    CloudBackupStore, CloudOnlyFetch, CloudOnlyListingUpdate, CloudOnlyState,
    DeepVerificationFailure, DeepVerificationReport, DeepVerificationResult, OwnSecretUpdate,
    RustCloudBackupManager,
};

type Action = CloudBackupManagerAction;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecoveryAction {
    RecreateManifest,
    ReinitializeBackup,
    RepairPasskey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VerificationState {
    Idle,
    Verifying,
    Verified(DeepVerificationReport),
    NeedsAttention(DeepVerificationReport),
    PasskeyConfirmed,
    Failed(DeepVerificationFailure),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum CloudBackupVerificationReason {
    BackupChanged,
}

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
pub enum CloudBackupVerificationSource {
    RootPrompt,
    Settings,
    CloudBackupDetail,
    Onboarding,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum CloudBackupVerificationPresentation {
    Hidden {
        source: Option<CloudBackupVerificationSource>,
    },
    /// The verification sheet is only for an unanswered user decision
    NeedsDecision {
        reason: CloudBackupVerificationReason,
        source: CloudBackupVerificationSource,
    },
    /// Native passkey UI may appear while this state is active
    ManualVerifying {
        source: CloudBackupVerificationSource,
    },
    BackgroundConfirming(CloudBackupVerificationSource),
    BackgroundBlockedOnAuthorization(CloudBackupVerificationSource),
    /// Completion feedback should match the source instead of reopening the sheet
    Completed {
        source: CloudBackupVerificationSource,
    },
    /// Failure is a result, not another request to show the decision sheet
    Failed {
        source: CloudBackupVerificationSource,
        failure: DeepVerificationFailure,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingUploadVerificationState {
    Idle,
    Confirming,
    BlockedOnAuthorization,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SyncState {
    Idle,
    Syncing,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecoveryState {
    Idle,
    Recovering(RecoveryAction),
    Failed { action: RecoveryAction, error: String },
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum CloudOnlyOperation {
    Idle,
    Operating { record_id: String },
    Warning { message: String, error: String },
    Failed { error: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CloudBackupCloudOnlyFetchOutcome {
    Reset,
    Started,
    Loaded(CloudOnlyFetch),
    Failed(CloudBackupInventoryIncompleteReason),
}

/// Whether a loaded fetch result became the cloud-only cache or was dropped as stale
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloudOnlyFetchApplication {
    Applied,
    Discarded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CloudBackupCloudOnlyOperationWarning {
    pub(crate) message: String,
    pub(crate) error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CloudBackupCloudOnlyWalletOutcome {
    Started {
        record_id: String,
    },
    Restored {
        record_id: String,
        warning: Option<CloudBackupCloudOnlyOperationWarning>,
    },
    /// The local wallets `covered_by` hold everything the record can recover, so it stays as a
    /// deletable row
    ///
    /// `listing_generation` is the generation observed before the restore read the local
    /// wallets, so a later local wallet change can discard the result
    ///
    /// `warning` is set when the restore added the record's seed to a local wallet but some of
    /// its labels failed to import
    AlreadyOnDevice {
        record_id: String,
        covered_by: crate::wallet_identity::CoveringWallets,
        listing_generation: u64,
        warning: Option<CloudBackupCloudOnlyOperationWarning>,
    },
    Deleted {
        record_id: String,
    },
    RestoreFailed {
        record_id: String,
        error: String,
    },
    /// The operation ended without changing its row; the control that started it shows why
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CloudBackupOtherBackupsOutcome {
    Idle,
    Recovering,
    Recovered { wallets_restored: u32, wallets_failed: u32, failed_wallet_errors: Vec<String> },
    Deleting,
    Deleted,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CloudBackupRestoreOutcome {
    ProgressCleared,
    ProgressReported(CloudBackupRestoreFlow),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CloudBackupDetailOutcome {
    Cleared,
    Checking,
    Provisional(CloudBackupDetail),
    RefreshedWithAuthority {
        listed: CloudBackupListedDetail,
        authority: CloudBackupInventoryAuthority,
    },
    /// Detail a verification built from the local wallets it read at `read_at`
    Verified {
        listed: CloudBackupListedDetail,
        read_at: InventoryReadAt,
    },
    /// Detail a verification built from the local wallets it read at `read_at`, whose report
    /// carries no listing, so loaded cloud-only rows cannot be matched to a listing and are reset
    VerifiedWithoutListing {
        detail: CloudBackupDetail,
        read_at: InventoryReadAt,
    },
    Failed {
        reason: CloudBackupInventoryIncompleteReason,
        error: String,
    },
}

#[uniffi::export]
impl RustCloudBackupManager {
    // every action goes to this instance's supervisor, which admits it and starts the work; a
    // plain comment so the exported method and its UniFFI checksum stay unchanged
    #[uniffi::method]
    pub fn dispatch(&self, action: Action) {
        send!(self.supervisor.dispatch(action.into()));
    }
}

impl RustCloudBackupManager {
    pub(crate) fn listing_is_provider_confirmed(&self) -> bool {
        self.inventory.read().listing_is_provider_confirmed()
    }

    pub(crate) fn detail_inventory_is_ready(&self) -> bool {
        self.inventory.read().detail_inventory_is_ready()
    }

    pub(crate) fn other_backups_inventory_is_ready(&self) -> bool {
        self.inventory.read().other_backups_is_loaded()
    }

    /// Shows a Verify that joined the uploads already waiting for confirmation, and resumes
    /// their confirmation
    pub(crate) fn join_pending_upload_confirmation(
        &self,
        lifecycle: &LifecycleWriter,
        source: CloudBackupVerificationSource,
    ) {
        if let Err(error) = self.dismiss_verification_prompt_impl(lifecycle) {
            error!("Failed to dismiss verification prompt before verification: {error}");
        }

        self.apply_verification_effect(
            CloudBackupVerificationCoordinator::begin_background_confirmation(source),
        );
        self.resume_pending_cloud_upload_verification();
    }

    /// Shows a manual verification whose operation already started
    pub(crate) fn present_manual_verification(
        &self,
        lifecycle: &LifecycleWriter,
        source: CloudBackupVerificationSource,
    ) {
        if let Err(error) = self.dismiss_verification_prompt_impl(lifecycle) {
            error!("Failed to dismiss verification prompt before verification: {error}");
        }

        self.apply_verification_effect(
            CloudBackupVerificationCoordinator::begin_manual_presentation(source),
        );
    }

    pub(crate) fn dismiss_verification_prompt(&self, lifecycle: &LifecycleWriter) {
        if let Err(error) = self.dismiss_verification_prompt_impl(lifecycle) {
            error!("Failed to dismiss verification prompt: {error}");
        }
        self.apply_verification_effect(CloudBackupVerificationCoordinator::dismiss_decision(
            self.current_verification_source(),
        ));
    }

    /// Shows a deep verification's result; `read_at` is the owner's local-wallet epoch from before
    /// the verification read the wallets, so a detail it built is dropped after a wallet change
    pub(crate) fn handle_deep_verification_result(
        &self,
        result: DeepVerificationResult,
        read_at: InventoryReadAt,
    ) {
        self.apply_deep_verification_result(result, read_at);
    }

    pub(crate) fn apply_deep_verification_result(
        &self,
        result: DeepVerificationResult,
        read_at: InventoryReadAt,
    ) {
        let apply_detail = |detail: Option<CloudBackupDetail>| {
            if let Some(detail) = detail {
                self.apply_detail_outcome(
                    read_at.scope(),
                    CloudBackupDetailOutcome::VerifiedWithoutListing { detail, read_at },
                );
            }
        };

        match result {
            DeepVerificationResult::Verified(report) => {
                self.apply_verified_report(report, read_at);
            }
            DeepVerificationResult::NeedsAttention(report) => {
                self.apply_needs_attention_report(report, read_at);
            }
            DeepVerificationResult::AwaitingUploadConfirmation(report) => {
                apply_detail(report.detail);
                self.apply_verification_effect(
                    CloudBackupVerificationCoordinator::begin_background_confirmation(
                        self.current_verification_source(),
                    ),
                );
            }
            DeepVerificationResult::PasskeyConfirmed(detail) => {
                apply_detail(detail);
                self.apply_verification_state(VerificationState::PasskeyConfirmed);
            }
            DeepVerificationResult::PasskeyMissing(detail) => {
                apply_detail(detail);
                self.apply_verification_state(VerificationState::Idle);
                self.apply_recovery_state(RecoveryState::Idle);
            }
            DeepVerificationResult::NotCompleted(detail) => {
                apply_detail(detail);
                self.apply_verification_state(VerificationState::Cancelled);
            }
            DeepVerificationResult::NotEnabled => {
                self.apply_verification_state(VerificationState::Idle);
                self.apply_recovery_state(RecoveryState::Idle);
            }
            DeepVerificationResult::Failed(failure) => {
                self.apply_failed_verification(failure, read_at);
            }
        }
    }
}

impl RustCloudBackupManager {
    /// Applies a detail refresh, keeping loaded cloud-only rows only when they are a complete read
    /// of exactly the wallets the listing found that are not local
    ///
    /// A detail read the local wallets when it was built, so one that finishes after a wallet was
    /// deleted would list that wallet as local again. Its rows are checked against the wallets on
    /// this device now before it is applied
    ///
    /// `scope` is the configuration the producer read when its request started, so a detail from
    /// before a configuration change is dropped
    pub(crate) fn apply_detail_outcome(
        &self,
        scope: InventoryScope,
        outcome: CloudBackupDetailOutcome,
    ) {
        let outcome = Self::retain_local_wallets(outcome);

        // the owner decides whether loaded rows survive and asks for a refetch when they do not
        let result = match outcome {
            CloudBackupDetailOutcome::Checking => InventoryResult::DetailRefreshStarted,
            CloudBackupDetailOutcome::Provisional(detail) => {
                InventoryResult::DetailRefreshProvisional(detail)
            }
            CloudBackupDetailOutcome::Failed { reason, error } => {
                InventoryResult::DetailRefreshFailed { reason, error }
            }
            CloudBackupDetailOutcome::Cleared => InventoryResult::DetailCleared,
            CloudBackupDetailOutcome::Verified { listed, read_at } => {
                InventoryResult::VerifiedDetailApplied {
                    read_at,
                    detail: listed.detail,
                    cloud_only_listing: CloudOnlyListingUpdate::Listed(
                        listed.cloud_only_record_ids,
                    ),
                    own_secrets: OwnSecretUpdate::Read(listed.own_secrets),
                }
            }
            CloudBackupDetailOutcome::RefreshedWithAuthority { listed, authority } => {
                InventoryResult::DetailRefreshApplied {
                    detail: listed.detail,
                    authority,
                    cloud_only_listing: CloudOnlyListingUpdate::Listed(
                        listed.cloud_only_record_ids,
                    ),
                    own_secrets: OwnSecretUpdate::Read(listed.own_secrets),
                }
            }
            CloudBackupDetailOutcome::VerifiedWithoutListing { detail, read_at } => {
                InventoryResult::VerifiedDetailApplied {
                    read_at,
                    detail,
                    cloud_only_listing: CloudOnlyListingUpdate::Unlisted,
                    own_secrets: OwnSecretUpdate::Unread,
                }
            }
        };

        // the result may have read an upload before its latest state, such as a failure, and
        // that state's own input may have landed before this result replaced the rows it marked
        self.apply_inventory_with(|| {
            let mut result = result;
            if let Some(detail) = result.detail_mut() {
                Self::apply_local_upload_states(detail);
            }

            Some(InventoryInput::Result { scope, result })
        });
    }

    /// Shows each row's current upload state where that state decides the row, as a refresh
    /// reading it now would
    ///
    /// Called under the inventory lock, so an upload state persisted after this read sends its own
    /// `LocalUploadStateChanged` once this detail is applied
    fn apply_local_upload_states(detail: &mut CloudBackupDetail) {
        let sync_states = match CloudBackupStore::global().sync_states_by_record_id() {
            Ok(sync_states) => sync_states,
            Err(error) => {
                error!("read upload states to apply a detail refresh: {error}");
                return;
            }
        };

        for (record_id, sync_state) in sync_states {
            if let Some(status) = LocalUploadStatus::from_persisted(&sync_state.state) {
                detail.apply_local_upload_status(&record_id, status);
            }
        }
    }

    fn apply_cloud_only_state(&self, scope: InventoryScope, cloud_only: CloudOnlyState) {
        let result = InventoryResult::CloudOnlyStateResolved(cloud_only);
        self.apply_inventory(InventoryInput::Result { scope, result });
    }

    /// The configuration the inventory describes, read by a producer when its request starts
    pub(crate) fn inventory_scope(&self) -> InventoryScope {
        self.inventory.read().scope()
    }

    /// Moves the inventory to a new configuration, dropping what it knew of the old one, and asks
    /// the supervisor to load the new one's
    pub(crate) fn enter_inventory_scope(&self, scope: InventoryScope) {
        let effects = self.apply_inventory(InventoryInput::ScopeEntered(scope));

        if effects.changed {
            send!(self.supervisor.reload_inventory_for_new_scope());
        }
    }

    /// Drops the outcome's local rows for wallets no longer on this device, leaving it as it is
    /// when the local wallets cannot be read
    fn retain_local_wallets(mut outcome: CloudBackupDetailOutcome) -> CloudBackupDetailOutcome {
        let carries_no_rows = matches!(
            outcome,
            CloudBackupDetailOutcome::Checking
                | CloudBackupDetailOutcome::Cleared
                | CloudBackupDetailOutcome::Failed { .. }
        );

        if carries_no_rows {
            return outcome;
        }

        let Some(local_record_ids) = Self::local_wallet_record_ids("apply a detail refresh") else {
            return outcome;
        };

        match &mut outcome {
            CloudBackupDetailOutcome::RefreshedWithAuthority { listed, .. }
            | CloudBackupDetailOutcome::Verified { listed, .. } => {
                listed.retain_local_wallets(&local_record_ids);
            }

            CloudBackupDetailOutcome::Provisional(detail)
            | CloudBackupDetailOutcome::VerifiedWithoutListing { detail, .. } => {
                detail.retain_local_wallets(&local_record_ids);
            }

            CloudBackupDetailOutcome::Checking
            | CloudBackupDetailOutcome::Cleared
            | CloudBackupDetailOutcome::Failed { .. } => {}
        }

        outcome
    }

    fn local_wallet_record_ids(purpose: &str) -> Option<HashSet<String>> {
        CloudBackupStore::global()
            .local_wallet_record_ids()
            .inspect_err(|error| {
                error!("read local wallets to {purpose}: {error}");
            })
            .ok()
    }

    /// What evidence about to read the cloud and the local wallets is read under
    ///
    /// Returned by value with the inventory lock already released, so it can sit inside a call
    /// that then applies an inventory input without deadlocking on its own read guard
    pub(crate) fn inventory_read_at(&self) -> InventoryReadAt {
        self.inventory.read().read_at()
    }

    pub(crate) fn apply_local_wallets_changed(&self) {
        let local_record_ids = Self::local_wallet_record_ids("apply a wallet change");

        self.apply_inventory(InventoryInput::LocalWalletsChanged { local_record_ids });
    }

    /// Applies a fetch outcome, reporting whether a `Loaded` result was dropped as stale
    ///
    /// `scope` is the configuration the fetch was requested under
    pub(crate) fn apply_cloud_only_fetch_outcome(
        &self,
        scope: InventoryScope,
        outcome: CloudBackupCloudOnlyFetchOutcome,
    ) -> CloudOnlyFetchApplication {
        match outcome {
            CloudBackupCloudOnlyFetchOutcome::Reset => {
                self.apply_inventory(InventoryInput::CloudOnlyInventoryInvalidated);
                self.apply_cloud_only_state(scope, CloudOnlyState::NotFetched);
                self.apply_cloud_only_operation(CloudOnlyOperation::Idle);
            }
            CloudBackupCloudOnlyFetchOutcome::Started => {
                self.apply_cloud_only_state(scope, CloudOnlyState::Loading);
                self.apply_cloud_only_operation(CloudOnlyOperation::Idle);
            }
            CloudBackupCloudOnlyFetchOutcome::Loaded(fetch) => {
                let result = InventoryResult::CloudOnlyFetchLoaded(fetch);
                let effects = self.apply_inventory(InventoryInput::Result { scope, result });

                return if effects.refetch_needed || effects.dropped {
                    CloudOnlyFetchApplication::Discarded
                } else {
                    CloudOnlyFetchApplication::Applied
                };
            }
            CloudBackupCloudOnlyFetchOutcome::Failed(reason) => {
                self.apply_cloud_only_state(scope, CloudOnlyState::Failed { reason });
            }
        }

        CloudOnlyFetchApplication::Applied
    }

    pub(crate) fn apply_cloud_only_operation(&self, cloud_only_operation: CloudOnlyOperation) {
        self.apply_inventory(InventoryInput::CloudOnlyOperationResolved(cloud_only_operation));
    }

    pub(crate) fn apply_cloud_only_wallet_outcome(
        &self,
        outcome: CloudBackupCloudOnlyWalletOutcome,
    ) {
        match outcome {
            CloudBackupCloudOnlyWalletOutcome::Started { record_id } => {
                self.clear_cloud_only_restore_failures(std::slice::from_ref(&record_id));
                self.apply_cloud_only_operation(CloudOnlyOperation::Operating { record_id });
            }
            CloudBackupCloudOnlyWalletOutcome::Restored { record_id, warning } => {
                self.apply_finished_cloud_only_wallet_operation(record_id, warning);
            }
            CloudBackupCloudOnlyWalletOutcome::AlreadyOnDevice {
                record_id,
                covered_by,
                listing_generation,
                warning,
            } => {
                let operation = match warning {
                    Some(warning) => CloudOnlyOperation::Warning {
                        message: warning.message,
                        error: warning.error,
                    },
                    None => CloudOnlyOperation::Idle,
                };
                self.apply_cloud_only_operation(operation);
                self.apply_inventory(InventoryInput::CloudOnlyRowAlreadyOnDevice {
                    record_id,
                    covered_by,
                    listing_generation,
                });
            }
            CloudBackupCloudOnlyWalletOutcome::Deleted { record_id } => {
                self.apply_finished_cloud_only_wallet_operation(record_id, None);
            }
            CloudBackupCloudOnlyWalletOutcome::RestoreFailed { record_id, error } => {
                self.apply_cloud_only_restore_failure(record_id, error.clone());
                self.apply_cloud_only_operation(CloudOnlyOperation::Failed { error });
            }
            CloudBackupCloudOnlyWalletOutcome::Stopped => {
                self.apply_cloud_only_operation(CloudOnlyOperation::Idle);
            }
        }
    }

    pub(crate) fn clear_cloud_only_restore_failures(&self, record_ids: &[String]) {
        self.apply_inventory(InventoryInput::CloudOnlyRestoreFailuresCleared(record_ids.to_vec()));
    }

    pub(crate) fn apply_cloud_only_restore_failure(&self, record_id: String, error: String) {
        self.apply_inventory(InventoryInput::CloudOnlyRestoreFailed { record_id, error });
    }

    /// Restore All as the screen shows it, or `NotShown` outside a configured backup
    pub(crate) fn projected_restore_all_state(&self) -> CloudBackupRestoreAllState {
        let reducer = self.state.read();
        if reducer.configured_state().is_none() {
            return CloudBackupRestoreAllState::NotShown;
        }

        let inventory = self.inventory.read();
        inventory.restore_all(reducer.restore_all_runtime(), reducer.active_operation().is_some())
    }

    /// The run Restore All would start, or `None` while the inventory is not classified, which
    /// is unknown rather than empty
    pub(crate) fn restore_all_batch(&self) -> Option<RestoreAllBatch> {
        self.inventory.read().restore_all_batch()
    }

    pub(crate) fn apply_restore_all_started(
        &self,
        claim: CloudBackupExclusiveOperationClaim,
        total: u32,
    ) {
        self.apply_model_event(CloudBackupStateReducerEvent::RestoreAllStarted { claim, total });
    }

    pub(crate) fn apply_restore_all_progress(
        &self,
        claim: CloudBackupExclusiveOperationClaim,
        completed: u32,
        current_wallet_name: Option<String>,
    ) {
        self.apply_model_event(CloudBackupStateReducerEvent::RestoreAllProgressed {
            claim,
            completed,
            current_wallet_name,
        });
    }

    pub(crate) fn apply_restore_all_cancellation_requested(
        &self,
        claim: CloudBackupExclusiveOperationClaim,
    ) {
        self.apply_model_event(CloudBackupStateReducerEvent::RestoreAllCancellationRequested(
            claim,
        ));
    }

    pub(crate) fn apply_restore_all_retry_required(&self) {
        self.apply_model_event(CloudBackupStateReducerEvent::RestoreAllRetryRequired);
    }

    pub(crate) fn finish_restore_all_run(
        &self,
        claim: CloudBackupExclusiveOperationClaim,
        retry_remaining: bool,
    ) {
        self.apply_model_event(CloudBackupStateReducerEvent::RestoreAllFinished {
            claim,
            retry_remaining,
        });
    }

    pub(crate) fn reset_restore_all(&self) {
        self.apply_model_event(CloudBackupStateReducerEvent::RestoreAllReset);
    }

    fn apply_finished_cloud_only_wallet_operation(
        &self,
        record_id: String,
        warning: Option<CloudBackupCloudOnlyOperationWarning>,
    ) {
        if let Some(warning) = warning {
            self.apply_cloud_only_operation(CloudOnlyOperation::Warning {
                message: warning.message,
                error: warning.error,
            });
        } else {
            self.apply_cloud_only_operation(CloudOnlyOperation::Idle);
        }

        self.apply_inventory(InventoryInput::CloudOnlyRowRemoved(record_id));
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::{CloudBackupDetailOutcome, CloudBackupInventoryAuthority, CloudBackupListedDetail};

    impl CloudBackupDetailOutcome {
        /// A provider-confirmed refresh, as the detail workflow applies one
        pub(crate) fn refreshed(listed: CloudBackupListedDetail) -> Self {
            Self::RefreshedWithAuthority {
                listed,
                authority: CloudBackupInventoryAuthority::ProviderConfirmed,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ops::test_support::{
        complete_loaded_outcome, ensure_cloud_backup_test_tokio_runtime, listed_detail,
        manager_without_actors, test_globals, test_lock,
    };
    use super::super::{CloudBackupWalletItem, CloudBackupWalletStatus, PersistedCloudBackupState};
    use super::*;
    use crate::database::Database;
    use crate::manager::cloud_backup_manager::CloudBackupWalletRestoreFailure;
    use crate::manager::cloud_backup_manager::owner::inventory::test_support::{
        CloudOnlyStateTestExt as _, listed_rows,
    };

    // these tests assert the cache state an outcome leaves, which a running supervisor would
    // move on by starting the fetch an invalidated cache asks for
    fn init_manager() -> std::sync::Arc<RustCloudBackupManager> {
        ensure_cloud_backup_test_tokio_runtime();
        test_globals().reset();
        Database::global().cloud_backup_state.set(&PersistedCloudBackupState::default()).unwrap();
        manager_without_actors()
    }

    fn cloud_backup_wallet_item(record_id: &str) -> CloudBackupWalletItem {
        CloudBackupWalletItem {
            name: record_id.into(),
            network: None,
            wallet_mode: None,
            wallet_type: None,
            fingerprint: None,
            label_count: None,
            backup_updated_at: None,
            sync_status: CloudBackupWalletStatus::DeletedFromDevice,
            restore_failure: None,
            record_id: record_id.into(),
        }
    }

    #[test]
    fn detail_refresh_resets_empty_cloud_only_cache_when_remote_count_increases() {
        let _guard = test_lock().lock();
        let manager = init_manager();

        manager.apply_cloud_only_fetch_outcome(
            manager.inventory_scope(),
            complete_loaded_outcome(&manager, Vec::new()),
        );
        manager.apply_detail_outcome(
            manager.inventory_scope(),
            CloudBackupDetailOutcome::refreshed(listed_detail(&["wallet-1"])),
        );

        assert!(matches!(manager.inventory.read().cloud_only(), CloudOnlyState::NotFetched));
    }

    #[test]
    fn detail_refresh_resets_loaded_cloud_only_cache_when_remote_count_drops_to_zero() {
        let _guard = test_lock().lock();
        let manager = init_manager();

        manager.apply_cloud_only_fetch_outcome(
            manager.inventory_scope(),
            complete_loaded_outcome(&manager, vec![cloud_backup_wallet_item("wallet-1")]),
        );
        manager.apply_detail_outcome(
            manager.inventory_scope(),
            CloudBackupDetailOutcome::refreshed(listed_detail(&[])),
        );

        assert!(matches!(manager.inventory.read().cloud_only(), CloudOnlyState::NotFetched));
    }

    #[test]
    fn detail_refresh_preserves_loaded_cloud_only_cache_after_delete_when_listing_matches() {
        let _guard = test_lock().lock();
        let manager = init_manager();
        let wallet_a = cloud_backup_wallet_item("wallet-a");
        let wallet_b = cloud_backup_wallet_item("wallet-b");

        manager.apply_detail_outcome(
            manager.inventory_scope(),
            CloudBackupDetailOutcome::refreshed(listed_detail(&["wallet-a", "wallet-b"])),
        );
        manager.apply_cloud_only_fetch_outcome(
            manager.inventory_scope(),
            complete_loaded_outcome(&manager, vec![wallet_a.clone(), wallet_b.clone()]),
        );
        manager.apply_cloud_only_wallet_outcome(CloudBackupCloudOnlyWalletOutcome::Deleted {
            record_id: wallet_a.record_id,
        });
        manager.apply_detail_outcome(
            manager.inventory_scope(),
            CloudBackupDetailOutcome::refreshed(listed_detail(&["wallet-b"])),
        );

        assert_eq!(
            manager.inventory.read().cloud_only(),
            CloudOnlyState::Loaded { rows: listed_rows(&[wallet_b]), incomplete: false, namespace_id: crate::manager::cloud_backup_manager::owner::inventory::test_support::LISTED_NAMESPACE.into() }
        );
    }

    #[test]
    fn detail_refresh_preserves_empty_loaded_cloud_only_cache_after_restore_when_listing_matches() {
        let _guard = test_lock().lock();
        let manager = init_manager();
        let wallet = cloud_backup_wallet_item("wallet-a");

        manager.apply_detail_outcome(
            manager.inventory_scope(),
            CloudBackupDetailOutcome::refreshed(listed_detail(&["wallet-a"])),
        );
        manager.apply_cloud_only_fetch_outcome(
            manager.inventory_scope(),
            complete_loaded_outcome(&manager, vec![wallet.clone()]),
        );
        manager.apply_cloud_only_wallet_outcome(CloudBackupCloudOnlyWalletOutcome::Restored {
            record_id: wallet.record_id,
            warning: None,
        });
        manager.apply_detail_outcome(
            manager.inventory_scope(),
            CloudBackupDetailOutcome::refreshed(listed_detail(&[])),
        );

        assert_eq!(
            manager.inventory.read().cloud_only(),
            CloudOnlyState::Loaded { rows: listed_rows(&[]), incomplete: false, namespace_id: crate::manager::cloud_backup_manager::owner::inventory::test_support::LISTED_NAMESPACE.into() }
        );
    }

    #[test]
    fn detail_refresh_resets_cloud_only_cache_when_listing_replaced_a_wallet() {
        let _guard = test_lock().lock();
        let manager = init_manager();
        let wallet_a = cloud_backup_wallet_item("wallet-a");
        let wallet_b = cloud_backup_wallet_item("wallet-b");

        manager.apply_detail_outcome(
            manager.inventory_scope(),
            CloudBackupDetailOutcome::refreshed(listed_detail(&["wallet-a", "wallet-b"])),
        );
        manager.apply_cloud_only_fetch_outcome(
            manager.inventory_scope(),
            complete_loaded_outcome(&manager, vec![wallet_a, wallet_b]),
        );

        // same count and same local rows, so only the listing's identity shows the replacement
        manager.apply_detail_outcome(
            manager.inventory_scope(),
            CloudBackupDetailOutcome::refreshed(listed_detail(&["wallet-b", "wallet-c"])),
        );

        assert!(matches!(manager.inventory.read().cloud_only(), CloudOnlyState::NotFetched));
    }

    #[test]
    fn detail_without_a_listing_resets_loaded_cloud_only_cache() {
        let _guard = test_lock().lock();
        let manager = init_manager();
        let wallet = cloud_backup_wallet_item("wallet-a");

        manager.apply_cloud_only_fetch_outcome(
            manager.inventory_scope(),
            complete_loaded_outcome(&manager, vec![wallet]),
        );
        manager.apply_detail_outcome(
            manager.inventory_scope(),
            CloudBackupDetailOutcome::VerifiedWithoutListing {
                detail: listed_detail(&["wallet-a"]).detail,
                read_at: manager.inventory_read_at(),
            },
        );

        assert!(matches!(manager.inventory.read().cloud_only(), CloudOnlyState::NotFetched));
    }

    #[test]
    fn detail_refresh_resets_cloud_only_cache_when_loaded_wallet_is_now_local() {
        let _guard = test_lock().lock();
        let manager = init_manager();
        let wallet = cloud_backup_wallet_item("wallet-1");
        let mut listed = listed_detail(&[]);
        listed.detail.up_to_date.push(wallet.clone());

        manager.apply_cloud_only_fetch_outcome(
            manager.inventory_scope(),
            complete_loaded_outcome(&manager, vec![wallet]),
        );
        manager.apply_detail_outcome(
            manager.inventory_scope(),
            CloudBackupDetailOutcome::refreshed(listed),
        );

        assert!(matches!(manager.inventory.read().cloud_only(), CloudOnlyState::NotFetched));
    }

    #[test]
    fn restore_failure_stays_on_its_row_across_authoritative_refetch_and_clears_on_retry() {
        let _guard = test_lock().lock();
        let manager = init_manager();
        let wallet = cloud_backup_wallet_item("wallet-1");
        manager.apply_detail_outcome(
            manager.inventory_scope(),
            CloudBackupDetailOutcome::refreshed(listed_detail(&["wallet-1"])),
        );
        manager.apply_cloud_only_fetch_outcome(
            manager.inventory_scope(),
            complete_loaded_outcome(&manager, vec![wallet.clone()]),
        );

        manager.apply_cloud_only_wallet_outcome(CloudBackupCloudOnlyWalletOutcome::RestoreFailed {
            record_id: wallet.record_id.clone(),
            error: "wallet data could not be restored".into(),
        });
        manager.apply_cloud_only_fetch_outcome(
            manager.inventory_scope(),
            complete_loaded_outcome(&manager, vec![wallet.clone()]),
        );

        let Some(wallets) = manager.inventory.read().cloud_only().loaded_wallets() else {
            panic!("expected loaded cloud-only rows");
        };
        assert_eq!(
            wallets[0].restore_failure,
            Some(CloudBackupWalletRestoreFailure {
                message: "wallet data could not be restored".into(),
            }),
        );

        manager.apply_cloud_only_wallet_outcome(CloudBackupCloudOnlyWalletOutcome::Started {
            record_id: wallet.record_id,
        });

        let Some(wallets) = manager.inventory.read().cloud_only().loaded_wallets() else {
            panic!("expected loaded cloud-only rows");
        };
        assert_eq!(wallets[0].restore_failure, None);
    }
}
