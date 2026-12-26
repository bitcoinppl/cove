use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use act_zero::{Addr, WeakAddr, call, send};
use bip39::Mnemonic;
use cove_cspp::backup_data::{
    MASTER_KEY_RECORD_ID, WalletEntry, WalletMode as CloudWalletMode, WalletSecret,
    wallet_filename_from_record_id,
};
use cove_device::cloud_storage::{
    CloudAccessPolicy, CloudStorage, CloudStorageAccess, CloudStorageError,
    CloudStorageInventorySnapshot, CloudSyncHealth,
};
use cove_device::keychain::Keychain;
use cove_tokio::FutureTimeoutExt as _;

use crate::manager::cloud_backup_manager::actors::{PermitTicket, dispatch_test_support};
use crate::manager::cloud_backup_manager::wallets::{
    PasskeyRequestAuthority, PermitIntent, authority_test_support,
};
use crate::test_support::{LoadedHostDeadline, MockKeychain, loaded_host_wait};
use cove_device::passkey::{
    DiscoveredPasskeyResult, PasskeyAccess, PasskeyCredentialPresence, PasskeyError,
    PasskeyFailureReason, PasskeyOperation, PasskeyProvider, PasskeyRegistrationPlatform,
    PasskeyRegistrationResult, PasskeyRegistrationUser,
};
use parking_lot::{Mutex, RwLock};
use sha2::Digest as _;
use strum::IntoEnumIterator as _;

use super::*;
use crate::database::Database;
use crate::database::cloud_backup::{
    CloudBlobDirtyState, CloudBlobFailedState, CloudBlobUploadingState, CloudStorageIssue,
    PersistedBackupSyncState, PersistedBackupVerificationState, PersistedCloudBackupState,
    PersistedCloudBlobState, PersistedCloudBlobSyncState, PersistedConfiguredCloudBackup,
    PersistedPasskeyState,
};
use crate::manager::cloud_backup_manager::actors::ConfigGeneration;
use crate::manager::cloud_backup_manager::admission::ContinuationOwner;
use crate::manager::cloud_backup_manager::{
    CloudBackupCloudOnlyFetchOutcome, CloudBackupDetail, CloudBackupEnableContext,
    CloudBackupExclusiveOperation, CloudBackupExclusiveOperationClaim, CloudBackupKeychain,
    CloudBackupListedDetail, CloudBackupRestoreReport, CloudBackupStateReducer, CloudBackupStore,
    CloudBackupWalletItem, CloudBackupWriteClient, CloudOnlyFetch, InventoryOwner,
    PendingEnableCoordinator, PendingEnableJournal, PendingEnableLocalMetadataSnapshot,
    PendingEnableNamespaceOwnership, PendingEnableSession, PendingUploadVerificationState,
    PublishedScreen,
    actors::restore::RestoreOperation,
    actors::supervisor::{CloudBackupSupervisor, test_support::LeftoverOperationForTest},
    master_key_wrapper_revision_hash,
};

use crate::manager::connectivity_manager::CONNECTIVITY_MANAGER;
use crate::manager::reconcile_channel::ReconcileChannel;
use crate::mnemonic::MnemonicExt as _;
use crate::network::Network;
use crate::wallet::metadata::{WalletId, WalletMetadata, WalletMode, WalletType};

/// A manager with no supervisor or write lane running
///
/// For a test that asserts the state an applied outcome leaves behind. A running supervisor
/// answers what the outcome asks of it, such as the fetch an invalidated cloud-only cache
/// requests, and so moves that state on while the test reads it. Messages to this manager's
/// actors are dropped, which leaves the test as the state's only writer
pub(crate) fn manager_without_actors() -> Arc<RustCloudBackupManager> {
    Arc::new(RustCloudBackupManager {
        state: Arc::new(RwLock::new(CloudBackupStateReducer::default())),
        inventory: Arc::new(RwLock::new(InventoryOwner::default())),
        reconciler: ReconcileChannel::new(1000),
        published_screen: Arc::new(PublishedScreen::default()),
        published_recovery: Arc::default(),
        pending_enable: PendingEnableCoordinator::new(Keychain::global().clone()),
        cloud_writes: Addr::detached(),
        supervisor: Addr::detached(),
        local_reset_in_progress: Arc::new(AtomicBool::new(false)),
        pending_sync_states_unreadable: Arc::new(AtomicBool::new(false)),
    })
}

/// A write client for the operation with `claim`, on the manager's own lane
pub(crate) fn operation_writes(
    manager: &RustCloudBackupManager,
    claim: CloudBackupExclusiveOperationClaim,
) -> CloudBackupWriteClient {
    CloudBackupWriteClient::for_operation(manager.cloud_writes.clone(), claim)
}

/// A write client for calling an operation's preparation directly, outside the supervisor
///
/// No operation runs under its claim, so the write lane refuses any keychain save it carries: a
/// test that uses it must seed the keys the preparation reads
pub(crate) fn unowned_writes(
    manager: &RustCloudBackupManager,
    operation: CloudBackupExclusiveOperation,
) -> CloudBackupWriteClient {
    let claim = CloudBackupExclusiveOperationClaim::new(
        operation,
        crate::manager::cloud_backup_manager::owner::operation::test_support::operation_id(
            u64::MAX - 1,
        ),
    );
    operation_writes(manager, claim)
}

/// The background write client of the current configuration, for a test that saves as a
/// producer outside an operation
///
/// The checkpoint comes first, so the ticket reflects every policy the owner published before
pub(crate) async fn current_background_writes(
    manager: &RustCloudBackupManager,
) -> CloudBackupWriteClient {
    supervisor_checkpoint(manager).await;
    manager.background_writes().await.expect("background write client")
}

/// The supervisor's current configuration generation, for a test that runs a producer directly
pub(crate) async fn current_config(manager: &RustCloudBackupManager) -> ConfigGeneration {
    call!(manager.supervisor.evidence_basis_for_confirmation())
        .await
        .expect("evidence basis")
        .config()
}

/// A complete fetch result stamped with the manager's current listing generation
pub(crate) fn complete_cloud_only_fetch(
    manager: &RustCloudBackupManager,
    wallets: Vec<CloudBackupWalletItem>,
) -> CloudOnlyFetch {
    CloudOnlyFetch {
        rows: crate::manager::cloud_backup_manager::owner::inventory::test_support::listed_rows(
            &wallets,
        ),
        listing_generation: manager.inventory.read().cloud_only_listing_generation(),
        namespace_id:
            crate::manager::cloud_backup_manager::owner::inventory::test_support::LISTED_NAMESPACE
                .into(),
    }
}

pub(crate) fn complete_loaded_outcome(
    manager: &RustCloudBackupManager,
    wallets: Vec<CloudBackupWalletItem>,
) -> CloudBackupCloudOnlyFetchOutcome {
    CloudBackupCloudOnlyFetchOutcome::Loaded(complete_cloud_only_fetch(manager, wallets))
}

/// A listed detail with no local wallets and the given cloud-only record IDs
pub(crate) fn listed_detail(cloud_only_record_ids: &[&str]) -> CloudBackupListedDetail {
    CloudBackupListedDetail {
        detail: CloudBackupDetail {
            last_sync: None,
            up_to_date: Vec::new(),
            needs_sync: Vec::new(),
        },
        cloud_only_record_ids: cloud_only_record_ids
            .iter()
            .map(|record_id| (*record_id).to_owned())
            .collect(),
        own_secrets: Default::default(),
    }
}

pub(crate) fn staged_pending_enable_journal(
    context: CloudBackupEnableContext,
    namespace_id: String,
    namespace_ownership: PendingEnableNamespaceOwnership,
    previous_metadata: PendingEnableLocalMetadataSnapshot,
) -> PendingEnableJournal {
    let mut journal = PendingEnableJournal::staging(
        context,
        namespace_id,
        namespace_ownership,
        previous_metadata,
    );
    assert!(journal.mark_staged());

    journal
}

#[derive(Debug, Default)]
pub(crate) struct MockStore {
    pub(crate) entries: Mutex<HashMap<String, String>>,
    pub(crate) save_count: Mutex<usize>,
}

#[derive(Debug, Clone)]
pub(crate) struct MockStoreHandle(pub(crate) Arc<MockStore>);

impl cove_cspp::CsppStore for MockStoreHandle {
    type Error = String;

    fn save(&self, key: String, value: String) -> Result<(), Self::Error> {
        *self.0.save_count.lock() += 1;
        self.0.entries.lock().insert(key, value);
        Ok(())
    }

    fn get(&self, key: String) -> Result<Option<String>, Self::Error> {
        Ok(self.0.entries.lock().get(&key).cloned())
    }

    fn delete(&self, key: String) -> bool {
        self.0.entries.lock().remove(&key).is_some()
    }
}

type MockDiscoverResult = Result<(Vec<u8>, Vec<u8>), PasskeyError>;
type MockPasskeyActionResults = Arc<Mutex<VecDeque<Result<Vec<u8>, PasskeyError>>>>;
type MockPasskeyStickyResult = Arc<Mutex<Option<Result<Vec<u8>, PasskeyError>>>>;
type MockPasskeyCreateResult = Arc<Mutex<Option<Result<PasskeyRegistrationResult, PasskeyError>>>>;
#[derive(Debug, Default)]
struct MockCloudState {
    wallet_files: HashMap<String, Vec<String>>,
    master_key_backups: HashMap<String, Vec<u8>>,
    master_key_download_errors: HashMap<String, CloudStorageError>,
    backup_upload_state_errors: HashMap<(String, String), CloudStorageError>,
    master_key_download_attempts: usize,
    master_key_download_active: usize,
    master_key_download_max_active: usize,
    master_key_download_gate: Option<Arc<MockCloudDownloadGate>>,
    master_key_download_namespace_gates: HashMap<String, Arc<MockCloudDownloadGate>>,
    wallet_backups: HashMap<(String, String), Vec<u8>>,
    wallet_backup_download_overrides: HashMap<(String, String), Vec<u8>>,
    wallet_backup_download_errors: HashMap<(String, String), CloudStorageError>,
    wallet_backup_download_failures_after_successes:
        HashMap<(String, String), (usize, CloudStorageError)>,
    wallet_backup_download_gates: HashMap<(String, String), (usize, Arc<MockCloudDownloadGate>)>,
    silent_wallet_backup_download_gates: HashMap<(String, String), Arc<MockCloudDownloadGate>>,
    next_list_wallet_files_error: Option<CloudStorageError>,
    list_wallet_files_error: Option<CloudStorageError>,
    list_wallet_files_namespace_errors: HashMap<String, CloudStorageError>,
    list_wallet_files_non_interactive_error: Option<CloudStorageError>,
    upload_master_key_error: Option<CloudStorageError>,
    next_upload_wallet_backup_error: Option<CloudStorageError>,
    upload_wallet_backup_error: Option<CloudStorageError>,
    upload_wallet_backup_error_after_successes: Option<(usize, CloudStorageError)>,
    delete_namespace_error: Option<CloudStorageError>,
    wallet_backup_delete_errors: HashMap<(String, String), CloudStorageError>,
    list_namespaces_error: Option<CloudStorageError>,
    list_namespaces_attempts: usize,
    next_list_namespaces_gate: Option<Arc<MockCloudDownloadGate>>,
    wallet_file_snapshots: HashMap<String, CloudStorageInventorySnapshot>,
    reflect_uploaded_wallets_in_listing: bool,
    uploaded_wallets_pending_confirmation: bool,
    uploaded_master_key_pending_confirmation: bool,
    pending_master_key_uploads: HashSet<String>,
    uploaded_wallet_backups: Vec<(String, String)>,
    wallet_backup_success_count: usize,
    deleted_namespace_policies: Vec<CloudAccessPolicy>,
    delete_namespace_attempts: usize,
    next_delete_namespace_gate: Option<Arc<MockCloudDownloadGate>>,
    next_wallet_upload_gate: Option<Arc<MockCloudDownloadGate>>,
    next_list_wallet_files_gate: Option<Arc<MockCloudDownloadGate>>,
    list_wallet_files_attempts: usize,
    list_wallet_files_attempts_by_namespace: HashMap<String, usize>,
    list_wallet_files_snapshot_attempts: usize,
    wallet_backup_download_attempts: usize,
    wallet_backup_download_attempts_by_record: HashMap<(String, String), usize>,
    wallet_backup_upload_attempts: usize,
    dirty_wallet_on_next_upload: Option<WalletId>,
    changed_wallet_on_next_upload: Option<WalletId>,
    dirty_wallet_on_next_backup_check: Option<WalletId>,
    download_requests: Vec<MockCloudDownloadRequest>,
    uploads: Vec<MockCloudUpload>,
    explicit_missing_record_lookup: MockMissingRecordLookup,
}

/// How a consent-allowed download answers for a record the provider doesn't hold
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum MockMissingRecordLookup {
    /// `NotFound` at once, as Google Drive and the silent iOS client answer
    #[default]
    NotFound,
    /// `SyncPending`, as iOS's consent-allowed lookup ends once it stops waiting for the record
    /// to sync; the fake answers at once instead of after the wait
    SyncPending,
}

impl MockMissingRecordLookup {
    fn missing(self, policy: CloudAccessPolicy, path: String) -> CloudStorageError {
        match (self, policy) {
            (Self::SyncPending, CloudAccessPolicy::ConsentAllowed) => {
                CloudStorageError::SyncPending(path)
            }
            _ => CloudStorageError::NotFound(path),
        }
    }
}

/// A file the provider accepted, at the path it was asked to write
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MockCloudUpload {
    pub(crate) namespace: String,
    pub(crate) record_id: String,
    pub(crate) relative_path: String,
    pub(crate) data: Vec<u8>,
}

/// A download as the provider received it, with the paths it was asked to read
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MockCloudDownloadRequest {
    pub(crate) namespace: String,
    pub(crate) record_id: String,
    pub(crate) relative_paths: Vec<String>,
}

#[derive(Debug, Default)]
pub(crate) struct MockCloudDownloadGate {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[derive(Debug, Default)]
pub(crate) struct MockPasskeyCallGate {
    started: AtomicBool,
    released: AtomicBool,
    wait_lock: StdMutex<()>,
    wait_condvar: Condvar,
}

impl MockPasskeyCallGate {
    fn block(&self) {
        self.started.store(true, Ordering::Release);
        let mut guard = self.wait_lock.lock().expect("passkey call gate lock");
        while !self.released.load(Ordering::Acquire) {
            guard = self.wait_condvar.wait(guard).expect("passkey call gate wait");
        }
    }

    pub(crate) fn is_started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }

    pub(crate) fn release(&self) {
        // set the flag under the waiter's lock so it cannot be missed between its check and wait
        let _guard = self.wait_lock.lock().expect("passkey call gate lock");
        self.released.store(true, Ordering::Release);
        self.wait_condvar.notify_all();
    }
}

impl MockCloudDownloadGate {
    async fn block(&self) {
        self.started.notify_one();
        self.release.notified().await;
    }

    pub(crate) async fn wait_until_blocked(&self) {
        self.started.notified().await;
    }

    pub(crate) fn release(&self) {
        self.release.notify_one();
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct MockCloudStorage {
    state: Arc<Mutex<MockCloudState>>,
}

/// What a provider would still hold after the app process dies
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct MockCloudDurableContents {
    pub(crate) wallet_files: HashMap<String, Vec<String>>,
    pub(crate) master_key_backups: HashMap<String, Vec<u8>>,
    pub(crate) wallet_backups: Vec<((String, String), Vec<u8>)>,
}

impl MockCloudStorage {
    pub(crate) fn reset(&self) {
        *self.state.lock() = MockCloudState::default();
    }

    /// The remote files only, without fault scripts, gates or call counters
    pub(crate) fn durable_contents(&self) -> MockCloudDurableContents {
        let state = self.state.lock();
        MockCloudDurableContents {
            wallet_files: state.wallet_files.clone(),
            master_key_backups: state.master_key_backups.clone(),
            wallet_backups: state
                .wallet_backups
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        }
    }

    /// Replace the remote files, keeping fault scripts and counters
    pub(crate) fn restore_durable_contents(&self, contents: MockCloudDurableContents) {
        let mut state = self.state.lock();
        state.wallet_files = contents.wallet_files;
        state.master_key_backups = contents.master_key_backups;
        state.wallet_backups = contents.wallet_backups.into_iter().collect();
    }

    pub(crate) fn set_wallet_files(&self, namespace: String, wallet_files: Vec<String>) {
        self.state.lock().wallet_files.insert(namespace, wallet_files);
    }

    pub(crate) fn set_wallet_files_snapshot(
        &self,
        namespace: String,
        wallet_files: Vec<String>,
        is_complete: bool,
    ) {
        self.state
            .lock()
            .wallet_file_snapshots
            .insert(namespace, CloudStorageInventorySnapshot { names: wallet_files, is_complete });
    }

    pub(crate) fn set_master_key_backup(&self, namespace: String, backup: Vec<u8>) {
        self.state.lock().master_key_backups.insert(namespace, backup);
    }

    /// Deletes `namespace`'s master key wrapper, as someone removing it from the provider would
    pub(crate) fn remove_master_key_backup(&self, namespace: &str) {
        self.state.lock().master_key_backups.remove(namespace);
    }

    pub(crate) fn set_wallet_backup(&self, namespace: String, record_id: String, backup: Vec<u8>) {
        self.state.lock().wallet_backups.insert((namespace, record_id), backup);
    }

    /// Removes a backup as another device deleting it would
    pub(crate) fn remove_wallet_backup(&self, namespace: &str, record_id: &str) {
        self.state.lock().wallet_backups.remove(&(namespace.to_owned(), record_id.to_owned()));
    }

    pub(crate) fn set_wallet_backup_download_override(
        &self,
        namespace: String,
        record_id: String,
        backup: Vec<u8>,
    ) {
        self.state.lock().wallet_backup_download_overrides.insert((namespace, record_id), backup);
    }

    pub(crate) fn clear_wallet_backup_download_override(&self, namespace: &str, record_id: &str) {
        self.state
            .lock()
            .wallet_backup_download_overrides
            .remove(&(namespace.to_owned(), record_id.to_owned()));
    }

    pub(crate) fn fail_wallet_backup_download_offline(
        &self,
        namespace: String,
        record_id: String,
        message: &str,
    ) {
        self.state
            .lock()
            .wallet_backup_download_errors
            .insert((namespace, record_id), CloudStorageError::Offline(message.into()));
    }

    pub(crate) fn fail_wallet_backup_download(
        &self,
        namespace: String,
        record_id: String,
        error: CloudStorageError,
    ) {
        self.state.lock().wallet_backup_download_errors.insert((namespace, record_id), error);
    }

    pub(crate) fn fail_wallet_backup_download_after_successes(
        &self,
        namespace: String,
        record_id: String,
        success_count: usize,
        error: CloudStorageError,
    ) {
        self.state
            .lock()
            .wallet_backup_download_failures_after_successes
            .insert((namespace, record_id), (success_count, error));
    }

    pub(crate) fn gate_wallet_backup_download_after_successes(
        &self,
        namespace: String,
        record_id: String,
        success_count: usize,
    ) -> Arc<MockCloudDownloadGate> {
        let gate = Arc::new(MockCloudDownloadGate::default());
        self.state
            .lock()
            .wallet_backup_download_gates
            .insert((namespace, record_id), (success_count, gate.clone()));
        gate
    }

    /// Holds the next read of this wallet backup made under [`CloudAccessPolicy::Silent`]
    ///
    /// Background readers such as the pending-upload verifier read silently, while user-started
    /// flows such as deep verification may prompt, so this parks only a silent reader's read
    pub(crate) fn gate_next_silent_wallet_backup_download(
        &self,
        namespace: String,
        record_id: String,
    ) -> Arc<MockCloudDownloadGate> {
        let gate = Arc::new(MockCloudDownloadGate::default());
        self.state
            .lock()
            .silent_wallet_backup_download_gates
            .insert((namespace, record_id), gate.clone());
        gate
    }

    pub(crate) fn fail_list_wallet_files(&self, message: &str) {
        self.state.lock().list_wallet_files_error =
            Some(CloudStorageError::DownloadFailed(message.into()));
    }

    pub(crate) fn clear_list_wallet_files_error(&self) {
        self.state.lock().list_wallet_files_error = None;
    }

    pub(crate) fn fail_list_wallet_files_for_namespace(
        &self,
        namespace: String,
        error: CloudStorageError,
    ) {
        self.state.lock().list_wallet_files_namespace_errors.insert(namespace, error);
    }

    pub(crate) fn fail_next_list_wallet_files_offline(&self, message: &str) {
        self.state.lock().next_list_wallet_files_error =
            Some(CloudStorageError::Offline(message.into()));
    }

    pub(crate) fn fail_list_wallet_files_non_interactive(&self, message: &str) {
        self.state.lock().list_wallet_files_non_interactive_error =
            Some(CloudStorageError::DownloadFailed(message.into()));
    }

    pub(crate) fn fail_list_namespaces(&self, message: &str) {
        self.state.lock().list_namespaces_error =
            Some(CloudStorageError::DownloadFailed(message.into()));
    }

    pub(crate) fn fail_list_namespaces_authorization_required(&self, message: &str) {
        self.state.lock().list_namespaces_error =
            Some(CloudStorageError::AuthorizationRequired(message.into()));
    }

    pub(crate) fn list_namespaces_attempt_count(&self) -> usize {
        self.state.lock().list_namespaces_attempts
    }

    pub(crate) fn gate_next_list_namespaces(&self) -> Arc<MockCloudDownloadGate> {
        let gate = Arc::new(MockCloudDownloadGate::default());
        self.state.lock().next_list_namespaces_gate = Some(gate.clone());
        gate
    }

    /// Holds the next namespace delete until the test releases it
    pub(crate) fn gate_next_delete_namespace(&self) -> Arc<MockCloudDownloadGate> {
        let gate = Arc::new(MockCloudDownloadGate::default());
        self.state.lock().next_delete_namespace_gate = Some(gate.clone());
        gate
    }

    /// Holds the next wallet upload until the test releases it
    pub(crate) fn gate_next_wallet_upload(&self) -> Arc<MockCloudDownloadGate> {
        let gate = Arc::new(MockCloudDownloadGate::default());
        self.state.lock().next_wallet_upload_gate = Some(gate.clone());
        gate
    }

    /// Holds the next wallet listing, silent or not, until the test releases it
    pub(crate) fn gate_next_list_wallet_files(&self) -> Arc<MockCloudDownloadGate> {
        let gate = Arc::new(MockCloudDownloadGate::default());
        self.state.lock().next_list_wallet_files_gate = Some(gate.clone());
        gate
    }

    pub(crate) fn clear_list_wallet_files_non_interactive_failure(&self) {
        self.state.lock().list_wallet_files_non_interactive_error = None;
    }

    pub(crate) fn fail_master_key_upload(&self, message: &str) {
        self.state.lock().upload_master_key_error =
            Some(CloudStorageError::UploadFailed(message.into()));
    }

    pub(crate) fn fail_master_key_download_offline(&self, namespace: String, message: &str) {
        self.state
            .lock()
            .master_key_download_errors
            .insert(namespace, CloudStorageError::Offline(message.into()));
    }

    pub(crate) fn fail_master_key_download_authorization_required(
        &self,
        namespace: String,
        message: &str,
    ) {
        self.state
            .lock()
            .master_key_download_errors
            .insert(namespace, CloudStorageError::AuthorizationRequired(message.into()));
    }

    pub(crate) fn fail_backup_upload_state(
        &self,
        namespace: String,
        record_id: String,
        error: CloudStorageError,
    ) {
        self.state.lock().backup_upload_state_errors.insert((namespace, record_id), error);
    }

    /// Undoes `fail_backup_upload_state`, so the record's status reads back again
    pub(crate) fn restore_backup_upload_state(&self, namespace: String, record_id: String) {
        self.state.lock().backup_upload_state_errors.remove(&(namespace, record_id));
    }

    pub(crate) fn fail_wallet_backup_upload(&self, message: &str) {
        self.state.lock().upload_wallet_backup_error =
            Some(CloudStorageError::UploadFailed(message.into()));
    }

    pub(crate) fn fail_wallet_backup_upload_quota_exceeded(&self) {
        self.state.lock().upload_wallet_backup_error = Some(CloudStorageError::QuotaExceeded);
    }

    pub(crate) fn fail_wallet_backup_upload_after_successes(
        &self,
        success_count: usize,
        message: &str,
    ) {
        self.state.lock().upload_wallet_backup_error_after_successes =
            Some((success_count, CloudStorageError::UploadFailed(message.into())));
    }

    pub(crate) fn fail_next_wallet_backup_upload_offline(&self, message: &str) {
        self.state.lock().next_upload_wallet_backup_error =
            Some(CloudStorageError::Offline(message.into()));
    }

    pub(crate) fn clear_wallet_backup_upload_failure(&self) {
        let mut state = self.state.lock();
        state.next_upload_wallet_backup_error = None;
        state.upload_wallet_backup_error = None;
    }

    /// Fails every delete of one wallet record with `error`, leaving the record as it is
    pub(crate) fn fail_wallet_backup_delete(
        &self,
        namespace: String,
        record_id: String,
        error: CloudStorageError,
    ) {
        self.state.lock().wallet_backup_delete_errors.insert((namespace, record_id), error);
    }

    pub(crate) fn fail_delete_namespace(&self, message: &str) {
        self.state.lock().delete_namespace_error =
            Some(CloudStorageError::DownloadFailed(message.into()));
    }

    pub(crate) fn clear_delete_namespace_failure(&self) {
        self.state.lock().delete_namespace_error = None;
    }

    pub(crate) fn fail_delete_namespace_not_found(&self, message: &str) {
        self.state.lock().delete_namespace_error =
            Some(CloudStorageError::NotFound(message.into()));
    }

    /// Answers consent-allowed downloads of missing records the way iOS does, until the next
    /// reset
    pub(crate) fn set_explicit_missing_record_lookup(&self, lookup: MockMissingRecordLookup) {
        self.state.lock().explicit_missing_record_lookup = lookup;
    }

    pub(crate) fn set_reflect_uploaded_wallets_in_listing(&self, enabled: bool) {
        self.state.lock().reflect_uploaded_wallets_in_listing = enabled;
    }

    pub(crate) fn set_uploaded_wallets_pending_confirmation(&self, enabled: bool) {
        self.state.lock().uploaded_wallets_pending_confirmation = enabled;
    }

    pub(crate) fn set_uploaded_master_key_pending_confirmation(&self, enabled: bool) {
        self.state.lock().uploaded_master_key_pending_confirmation = enabled;
    }

    /// Reports only `namespace`'s master key upload as unconfirmed
    pub(crate) fn set_master_key_upload_pending(&self, namespace: String) {
        self.state.lock().pending_master_key_uploads.insert(namespace);
    }

    /// Undoes `set_master_key_upload_pending`, as iCloud finishing the upload would
    pub(crate) fn finish_master_key_upload(&self, namespace: &str) {
        self.state.lock().pending_master_key_uploads.remove(namespace);
    }

    pub(crate) fn uploads(&self) -> Vec<MockCloudUpload> {
        self.state.lock().uploads.clone()
    }

    pub(crate) fn download_requests(&self) -> Vec<MockCloudDownloadRequest> {
        self.state.lock().download_requests.clone()
    }

    pub(crate) fn uploaded_wallet_backup_count(&self) -> usize {
        self.state.lock().uploaded_wallet_backups.len()
    }

    pub(crate) fn master_key_backup_bytes(&self, namespace: &str) -> Option<Vec<u8>> {
        self.state.lock().master_key_backups.get(namespace).cloned()
    }

    pub(crate) fn has_master_key_backup(&self, namespace: &str) -> bool {
        self.state.lock().master_key_backups.contains_key(namespace)
    }

    pub(crate) fn wallet_backup_bytes(&self, namespace: &str, record_id: &str) -> Option<Vec<u8>> {
        self.state.lock().wallet_backups.get(&(namespace.to_owned(), record_id.to_owned())).cloned()
    }

    pub(crate) fn has_wallet_backup(&self, namespace: &str, record_id: &str) -> bool {
        self.state.lock().wallet_backups.contains_key(&(namespace.to_owned(), record_id.to_owned()))
    }

    pub(crate) fn has_namespace(&self, namespace: &str) -> bool {
        let state = self.state.lock();
        state.master_key_backups.contains_key(namespace)
            || state.wallet_files.contains_key(namespace)
            || state
                .wallet_backups
                .keys()
                .any(|(backup_namespace, _)| backup_namespace == namespace)
    }

    pub(crate) fn deleted_namespace_policies(&self) -> Vec<CloudAccessPolicy> {
        self.state.lock().deleted_namespace_policies.clone()
    }

    pub(crate) fn delete_namespace_attempt_count(&self) -> usize {
        self.state.lock().delete_namespace_attempts
    }

    pub(crate) fn wallet_backup_upload_attempt_count(&self) -> usize {
        self.state.lock().wallet_backup_upload_attempts
    }

    pub(crate) fn wallet_backup_download_attempt_count(&self) -> usize {
        self.state.lock().wallet_backup_download_attempts
    }

    pub(crate) fn master_key_download_attempt_count(&self) -> usize {
        self.state.lock().master_key_download_attempts
    }

    pub(crate) fn gate_master_key_downloads(&self) -> Arc<MockCloudDownloadGate> {
        let gate = Arc::new(MockCloudDownloadGate::default());
        self.state.lock().master_key_download_gate = Some(gate.clone());
        gate
    }

    /// Holds the master key downloads of `namespace` only, until the gate is released
    pub(crate) fn gate_master_key_download_for_namespace(
        &self,
        namespace: String,
    ) -> Arc<MockCloudDownloadGate> {
        let gate = Arc::new(MockCloudDownloadGate::default());
        self.state.lock().master_key_download_namespace_gates.insert(namespace, gate.clone());
        gate
    }

    pub(crate) fn clear_master_key_download_gate(&self) {
        self.state.lock().master_key_download_gate = None;
    }

    pub(crate) fn master_key_download_max_concurrency(&self) -> usize {
        self.state.lock().master_key_download_max_active
    }

    pub(crate) fn wallet_backup_download_attempt_count_for_record(
        &self,
        namespace: &str,
        record_id: &str,
    ) -> usize {
        self.state
            .lock()
            .wallet_backup_download_attempts_by_record
            .get(&(namespace.into(), record_id.into()))
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn list_wallet_files_attempt_count(&self) -> usize {
        self.state.lock().list_wallet_files_attempts
    }

    pub(crate) fn list_wallet_files_attempt_count_for_namespace(&self, namespace: &str) -> usize {
        self.state
            .lock()
            .list_wallet_files_attempts_by_namespace
            .get(namespace)
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn list_wallet_files_snapshot_attempt_count(&self) -> usize {
        self.state.lock().list_wallet_files_snapshot_attempts
    }

    pub(crate) fn dirty_wallet_on_next_upload(&self, wallet_id: WalletId) {
        self.state.lock().dirty_wallet_on_next_upload = Some(wallet_id);
    }

    pub(crate) fn change_wallet_on_next_upload(&self, wallet_id: WalletId) {
        self.state.lock().changed_wallet_on_next_upload = Some(wallet_id);
    }

    pub(crate) fn dirty_wallet_on_next_backup_check(&self, wallet_id: WalletId) {
        self.state.lock().dirty_wallet_on_next_backup_check = Some(wallet_id);
    }
}

#[async_trait::async_trait]
impl CloudStorageAccess for MockCloudStorage {
    async fn upload_master_key_backup(
        &self,
        namespace: String,
        location: cove_device::cloud_storage::RemoteBackupLocation,
        data: Vec<u8>,
        _policy: CloudAccessPolicy,
    ) -> Result<(), CloudStorageError> {
        let mut state = self.state.lock();
        if let Some(error) = state.upload_master_key_error.clone() {
            return Err(error);
        }

        state.uploads.push(MockCloudUpload {
            namespace: namespace.clone(),
            record_id: MASTER_KEY_RECORD_ID.to_string(),
            relative_path: location.relative_path,
            data: data.clone(),
        });

        state.master_key_backups.insert(namespace, data);
        Ok(())
    }

    async fn upload_wallet_backup(
        &self,
        namespace: String,
        record_id: String,
        location: cove_device::cloud_storage::RemoteBackupLocation,
        data: Vec<u8>,
        _policy: CloudAccessPolicy,
    ) -> Result<(), CloudStorageError> {
        let gate = self.state.lock().next_wallet_upload_gate.take();
        if let Some(gate) = gate {
            gate.block().await;
        }

        let (dirty_wallet, changed_wallet) = {
            let mut state = self.state.lock();
            state.wallet_backup_upload_attempts += 1;
            if let Some(error) = state.next_upload_wallet_backup_error.take() {
                return Err(error);
            }

            if let Some(error) = state.upload_wallet_backup_error.clone() {
                return Err(error);
            }

            if let Some((success_count, error)) =
                state.upload_wallet_backup_error_after_successes.clone()
                && state.wallet_backup_success_count >= success_count
            {
                return Err(error);
            }

            let dirty_wallet = state.dirty_wallet_on_next_upload.take();
            let changed_wallet = state.changed_wallet_on_next_upload.take();
            state.uploads.push(MockCloudUpload {
                namespace: namespace.clone(),
                record_id: record_id.clone(),
                relative_path: location.relative_path,
                data: data.clone(),
            });

            state.wallet_backups.insert((namespace.clone(), record_id.clone()), data);
            state.uploaded_wallet_backups.push((namespace, record_id));
            state.wallet_backup_success_count += 1;
            (dirty_wallet, changed_wallet)
        };

        if let Some(wallet_id) = dirty_wallet {
            persist_dirty_blob_state(wallet_id);
        }
        if let Some(wallet_id) = changed_wallet {
            mutate_wallet_and_persist_dirty(wallet_id);
        }
        Ok(())
    }

    async fn download_master_key_backup(
        &self,
        namespace: String,
        locations: Vec<cove_device::cloud_storage::RemoteBackupLocation>,
        policy: CloudAccessPolicy,
    ) -> Result<Vec<u8>, CloudStorageError> {
        let gate = {
            let mut state = self.state.lock();
            state.download_requests.push(MockCloudDownloadRequest {
                namespace: namespace.clone(),
                record_id: MASTER_KEY_RECORD_ID.to_string(),
                relative_paths: locations
                    .into_iter()
                    .map(|location| location.relative_path)
                    .collect(),
            });
            state.master_key_download_attempts += 1;
            state.master_key_download_active += 1;
            state.master_key_download_max_active =
                state.master_key_download_max_active.max(state.master_key_download_active);
            state
                .master_key_download_namespace_gates
                .get(&namespace)
                .cloned()
                .or_else(|| state.master_key_download_gate.clone())
        };

        if let Some(gate) = gate {
            gate.block().await;
        }

        let result = {
            let state = self.state.lock();
            if let Some(error) = state.master_key_download_errors.get(&namespace).cloned() {
                Err(error)
            } else {
                let lookup = state.explicit_missing_record_lookup;
                state
                    .master_key_backups
                    .get(&namespace)
                    .cloned()
                    .ok_or_else(|| lookup.missing(policy, namespace))
            }
        };

        self.state.lock().master_key_download_active -= 1;
        result
    }

    async fn download_wallet_backup(
        &self,
        namespace: String,
        record_id: String,
        locations: Vec<cove_device::cloud_storage::RemoteBackupLocation>,
        policy: CloudAccessPolicy,
    ) -> Result<Vec<u8>, CloudStorageError> {
        let override_key = (namespace.clone(), record_id.clone());
        let (dirty_wallet, deferred_error, gate) = {
            let mut state = self.state.lock();
            state.download_requests.push(MockCloudDownloadRequest {
                namespace: namespace.clone(),
                record_id: record_id.clone(),
                relative_paths: locations
                    .into_iter()
                    .map(|location| location.relative_path)
                    .collect(),
            });
            state.wallet_backup_download_attempts += 1;
            let attempt = {
                let attempts = state
                    .wallet_backup_download_attempts_by_record
                    .entry(override_key.clone())
                    .or_default();
                *attempts += 1;
                *attempts
            };

            let deferred_error = state
                .wallet_backup_download_failures_after_successes
                .get(&override_key)
                .filter(|(success_count, _)| attempt > *success_count)
                .map(|(_, error)| error.clone());
            let should_gate = state
                .wallet_backup_download_gates
                .get(&override_key)
                .is_some_and(|(success_count, _)| attempt > *success_count);
            let gate = should_gate
                .then(|| state.wallet_backup_download_gates.remove(&override_key))
                .flatten()
                .map(|(_, gate)| gate)
                .or_else(|| {
                    (policy == CloudAccessPolicy::Silent)
                        .then(|| state.silent_wallet_backup_download_gates.remove(&override_key))
                        .flatten()
                });

            (state.dirty_wallet_on_next_backup_check.take(), deferred_error, gate)
        };

        if let Some(wallet_id) = dirty_wallet {
            persist_dirty_blob_state(wallet_id);
        }

        if let Some(error) = deferred_error {
            return Err(error);
        }

        if let Some(gate) = gate {
            gate.block().await;
        }

        if let Some(error) =
            self.state.lock().wallet_backup_download_errors.get(&override_key).cloned()
        {
            return Err(error);
        }

        if let Some(backup) =
            self.state.lock().wallet_backup_download_overrides.get(&override_key).cloned()
        {
            return Ok(backup);
        }

        let state = self.state.lock();
        state.wallet_backups.get(&(namespace.clone(), record_id.clone())).cloned().ok_or_else(
            || {
                state
                    .explicit_missing_record_lookup
                    .missing(policy, format!("{namespace}/{record_id}"))
            },
        )
    }

    async fn delete_wallet_backup(
        &self,
        namespace: String,
        record_id: String,
        _locations: Vec<cove_device::cloud_storage::RemoteBackupLocation>,
        _policy: CloudAccessPolicy,
    ) -> Result<(), CloudStorageError> {
        let mut state = self.state.lock();
        if let Some(error) =
            state.wallet_backup_delete_errors.get(&(namespace.clone(), record_id.clone()))
        {
            return Err(error.clone());
        }

        if record_id == MASTER_KEY_RECORD_ID {
            state.master_key_backups.remove(&namespace);
            return Ok(());
        }

        state.wallet_backups.remove(&(namespace.clone(), record_id.clone()));
        state.uploaded_wallet_backups.retain(|(uploaded_namespace, uploaded_record_id)| {
            uploaded_namespace != &namespace || uploaded_record_id != &record_id
        });

        // a provider stops listing a deleted file, so later listings must not find it either
        let filename = wallet_filename_from_record_id(&record_id);
        if let Some(wallet_files) = state.wallet_files.get_mut(&namespace) {
            wallet_files.retain(|wallet_file| wallet_file != &filename);
        }

        Ok(())
    }

    async fn delete_namespace(
        &self,
        namespace: String,
        policy: CloudAccessPolicy,
    ) -> Result<(), CloudStorageError> {
        let gate = self.state.lock().next_delete_namespace_gate.take();
        if let Some(gate) = gate {
            gate.block().await;
        }

        let mut state = self.state.lock();
        state.delete_namespace_attempts += 1;
        if let Some(error) = state.delete_namespace_error.clone() {
            return Err(error);
        }

        state.deleted_namespace_policies.push(policy);
        state.master_key_backups.remove(&namespace);
        state.master_key_download_errors.remove(&namespace);
        state.wallet_files.remove(&namespace);
        state.wallet_backups.retain(|(backup_namespace, _), _| backup_namespace != &namespace);
        state
            .wallet_backup_download_overrides
            .retain(|(backup_namespace, _), _| backup_namespace != &namespace);
        state
            .wallet_backup_download_errors
            .retain(|(backup_namespace, _), _| backup_namespace != &namespace);
        state
            .uploaded_wallet_backups
            .retain(|(uploaded_namespace, _)| uploaded_namespace != &namespace);
        Ok(())
    }

    async fn list_namespaces(
        &self,
        _policy: CloudAccessPolicy,
    ) -> Result<Vec<String>, CloudStorageError> {
        let (namespaces, gate) = {
            let mut state = self.state.lock();
            state.list_namespaces_attempts += 1;
            if let Some(error) = state.list_namespaces_error.clone() {
                return Err(error);
            }

            let mut namespaces: std::collections::HashSet<String> =
                state.wallet_files.keys().cloned().collect();
            namespaces.extend(state.master_key_backups.keys().cloned());
            namespaces.extend(state.wallet_backups.keys().map(|(namespace, _)| namespace.clone()));
            (namespaces, state.next_list_namespaces_gate.take())
        };

        if let Some(gate) = gate {
            gate.block().await;
        }

        Ok(namespaces.into_iter().collect())
    }

    async fn list_wallet_files(
        &self,
        namespace: String,
        policy: CloudAccessPolicy,
    ) -> Result<Vec<String>, CloudStorageError> {
        let gate = self.state.lock().next_list_wallet_files_gate.take();
        if let Some(gate) = gate {
            gate.block().await;
        }

        let mut state = self.state.lock();
        state.list_wallet_files_attempts += 1;
        *state.list_wallet_files_attempts_by_namespace.entry(namespace.clone()).or_default() += 1;
        if let Some(error) = state.next_list_wallet_files_error.take() {
            return Err(error);
        }

        let error = if policy == CloudAccessPolicy::Silent {
            state.list_wallet_files_non_interactive_error.clone()
        } else {
            state.list_wallet_files_error.clone()
        };

        if let Some(error) = error {
            return Err(error);
        }
        if let Some(error) = state.list_wallet_files_namespace_errors.get(&namespace).cloned() {
            return Err(error);
        }

        let mut wallet_files = state.wallet_files.get(&namespace).cloned().unwrap_or_default();

        if state.reflect_uploaded_wallets_in_listing {
            for (uploaded_namespace, record_id) in &state.uploaded_wallet_backups {
                if uploaded_namespace == &namespace {
                    let filename = wallet_filename_from_record_id(record_id);
                    if !wallet_files.contains(&filename) {
                        wallet_files.push(filename);
                    }
                }
            }
        }

        Ok(wallet_files)
    }

    async fn list_wallet_files_snapshot(
        &self,
        namespace: String,
        policy: CloudAccessPolicy,
    ) -> Result<CloudStorageInventorySnapshot, CloudStorageError> {
        let snapshot = {
            let mut state = self.state.lock();
            state.list_wallet_files_snapshot_attempts += 1;
            state.wallet_file_snapshots.get(&namespace).cloned()
        };

        if let Some(snapshot) = snapshot {
            return Ok(snapshot);
        }

        Ok(CloudStorageInventorySnapshot {
            names: self.list_wallet_files(namespace, policy).await?,
            is_complete: true,
        })
    }

    async fn is_backup_uploaded(
        &self,
        namespace: String,
        record_id: String,
        _locations: Vec<cove_device::cloud_storage::RemoteBackupLocation>,
        _policy: CloudAccessPolicy,
    ) -> Result<cove_device::cloud_storage::CloudBackupUploadStatus, CloudStorageError> {
        let state = self.state.lock();
        if let Some(error) =
            state.backup_upload_state_errors.get(&(namespace.clone(), record_id.clone())).cloned()
        {
            return Err(error);
        }

        if record_id == MASTER_KEY_RECORD_ID {
            let pending = state.uploaded_master_key_pending_confirmation
                || state.pending_master_key_uploads.contains(&namespace);
            if pending && state.master_key_backups.contains_key(&namespace) {
                return Ok(cove_device::cloud_storage::CloudBackupUploadStatus::Pending);
            }

            return Ok(if state.master_key_backups.contains_key(&namespace) {
                cove_device::cloud_storage::CloudBackupUploadStatus::Uploaded
            } else {
                cove_device::cloud_storage::CloudBackupUploadStatus::NotFound
            });
        }

        if state.uploaded_wallets_pending_confirmation
            && state.uploaded_wallet_backups.contains(&(namespace.clone(), record_id.clone()))
        {
            return Ok(cove_device::cloud_storage::CloudBackupUploadStatus::Pending);
        }

        Ok(if state.wallet_backups.contains_key(&(namespace, record_id)) {
            cove_device::cloud_storage::CloudBackupUploadStatus::Uploaded
        } else {
            cove_device::cloud_storage::CloudBackupUploadStatus::NotFound
        })
    }

    async fn overall_sync_health(&self, _policy: CloudAccessPolicy) -> CloudSyncHealth {
        CloudSyncHealth::AllUploaded
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct MockPasskeyProviderImpl {
    discover_results: Arc<Mutex<VecDeque<MockDiscoverResult>>>,
    create_result: MockPasskeyCreateResult,
    authenticate_results: MockPasskeyActionResults,
    authenticate_result_default: MockPasskeyStickyResult,
    create_count: Arc<Mutex<usize>>,
    authenticate_count: Arc<Mutex<usize>>,
    discover_count: Arc<Mutex<usize>>,
    authenticated_requests: Arc<Mutex<Vec<MockPasskeyAuthenticationRequest>>>,
    discovered_requests: Arc<Mutex<Vec<MockPasskeyDiscoveryRequest>>>,
    authenticate_gate: Arc<Mutex<Option<Arc<MockPasskeyCallGate>>>>,
}

/// A discoverable-credential request as the platform passkey received it
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MockPasskeyDiscoveryRequest {
    pub(crate) rp_id: String,
    pub(crate) prf_salt: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MockPasskeyAuthenticationRequest {
    pub(crate) rp_id: String,
    pub(crate) credential_id: Vec<u8>,
    pub(crate) prf_salt: Vec<u8>,
    pub(crate) challenge_len: usize,
}

impl MockPasskeyProviderImpl {
    pub(crate) fn reset(&self) {
        self.discover_results.lock().clear();
        *self.create_result.lock() = None;
        self.authenticate_results.lock().clear();
        *self.authenticate_result_default.lock() = None;
        *self.create_count.lock() = 0;
        *self.authenticate_count.lock() = 0;
        *self.discover_count.lock() = 0;
        self.authenticated_requests.lock().clear();
        self.discovered_requests.lock().clear();
        *self.authenticate_gate.lock() = None;
    }

    pub(crate) fn set_discover_result(
        &self,
        result: Result<DiscoveredPasskeyResult, PasskeyError>,
    ) {
        let mut results = self.discover_results.lock();
        results.clear();
        results.push_back(result.map(|value| (value.prf_output, value.credential_id)));
    }

    pub(crate) fn push_discover_result(
        &self,
        result: Result<DiscoveredPasskeyResult, PasskeyError>,
    ) {
        self.discover_results
            .lock()
            .push_back(result.map(|value| (value.prf_output, value.credential_id)));
    }

    pub(crate) fn set_create_result(&self, result: Result<Vec<u8>, PasskeyError>) {
        *self.create_result.lock() = Some(result.map(|credential_id| PasskeyRegistrationResult {
            credential_id,
            provider_aaguid: "ea9b8d66-4d01-1d21-3ce4-b6b48cb575d4".into(),
            registered_platform: PasskeyRegistrationPlatform::Android,
        }));
    }

    /// Registrations make `credential_id` in the iOS provider `aaguid` names
    pub(crate) fn set_ios_registration(&self, credential_id: Vec<u8>, aaguid: &str) {
        *self.create_result.lock() = Some(Ok(PasskeyRegistrationResult {
            credential_id,
            provider_aaguid: aaguid.into(),
            registered_platform: PasskeyRegistrationPlatform::Ios,
        }));
    }

    pub(crate) fn set_authenticate_result(&self, result: Result<Vec<u8>, PasskeyError>) {
        self.authenticate_results.lock().clear();
        *self.authenticate_result_default.lock() = Some(result);
    }

    pub(crate) fn push_authenticate_result(&self, result: Result<Vec<u8>, PasskeyError>) {
        self.authenticate_results.lock().push_back(result);
    }

    pub(crate) fn authenticate_count(&self) -> usize {
        *self.authenticate_count.lock()
    }

    pub(crate) fn create_count(&self) -> usize {
        *self.create_count.lock()
    }

    pub(crate) fn discover_count(&self) -> usize {
        *self.discover_count.lock()
    }

    pub(crate) fn authenticated_credential_ids(&self) -> Vec<Vec<u8>> {
        self.authenticated_requests
            .lock()
            .iter()
            .map(|request| request.credential_id.clone())
            .collect()
    }

    pub(crate) fn authenticated_requests(&self) -> Vec<MockPasskeyAuthenticationRequest> {
        self.authenticated_requests.lock().clone()
    }

    pub(crate) fn discovered_requests(&self) -> Vec<MockPasskeyDiscoveryRequest> {
        self.discovered_requests.lock().clone()
    }

    pub(crate) fn gate_next_authenticate(&self) -> Arc<MockPasskeyCallGate> {
        let gate = Arc::new(MockPasskeyCallGate::default());
        *self.authenticate_gate.lock() = Some(gate.clone());
        gate
    }
}

impl PasskeyProvider for MockPasskeyProviderImpl {
    fn create_passkey(
        &self,
        _rp_id: String,
        _challenge: Vec<u8>,
        _user: PasskeyRegistrationUser,
    ) -> Result<PasskeyRegistrationResult, PasskeyError> {
        *self.create_count.lock() += 1;
        self.create_result.lock().take().unwrap_or_else(|| {
            Err(PasskeyError::RequestFailed {
                operation: PasskeyOperation::Registration,
                reason: PasskeyFailureReason::Unknown {
                    diagnostic_message: "unexpected create_passkey call".into(),
                },
            })
        })
    }

    fn authenticate_with_prf(
        &self,
        rp_id: String,
        credential_id: Vec<u8>,
        prf_salt: Vec<u8>,
        challenge: Vec<u8>,
    ) -> Result<Vec<u8>, PasskeyError> {
        *self.authenticate_count.lock() += 1;
        self.authenticated_requests.lock().push(MockPasskeyAuthenticationRequest {
            rp_id,
            credential_id,
            prf_salt,
            challenge_len: challenge.len(),
        });

        // take the gate first so the lock is released before blocking; an if-let scrutinee
        // guard lives until the end of the then-block
        let gate = self.authenticate_gate.lock().take();
        if let Some(gate) = gate {
            gate.block();
        }

        if let Some(result) = self.authenticate_results.lock().pop_front() {
            return result;
        }

        if let Some(result) = self.authenticate_result_default.lock().clone() {
            return result;
        }

        Err(PasskeyError::RequestFailed {
            operation: PasskeyOperation::AuthenticateAssertion,
            reason: PasskeyFailureReason::Unknown {
                diagnostic_message: "unexpected authenticate_with_prf call".into(),
            },
        })
    }

    fn discover_and_authenticate_with_prf(
        &self,
        rp_id: String,
        prf_salt: Vec<u8>,
        _challenge: Vec<u8>,
    ) -> Result<DiscoveredPasskeyResult, PasskeyError> {
        *self.discover_count.lock() += 1;
        self.discovered_requests.lock().push(MockPasskeyDiscoveryRequest { rp_id, prf_salt });
        self.discover_results
            .lock()
            .pop_front()
            .unwrap_or(Err(PasskeyError::NoCredentialFound))
            .map(|(prf_output, credential_id)| DiscoveredPasskeyResult {
                prf_output,
                credential_id,
            })
    }

    fn is_prf_supported(&self) -> bool {
        true
    }

    fn check_passkey_presence(
        &self,
        _rp_id: String,
        _credential_id: Vec<u8>,
    ) -> PasskeyCredentialPresence {
        PasskeyCredentialPresence::Present
    }
}

pub(crate) struct TestGlobals {
    pub(crate) keychain: MockKeychain,
    pub(crate) cloud: MockCloudStorage,
    pub(crate) passkey: MockPasskeyProviderImpl,
}

impl TestGlobals {
    fn init() -> Self {
        let keychain = crate::test_support::shared_mock_keychain().clone();
        let cloud = MockCloudStorage::default();
        let passkey = MockPasskeyProviderImpl::default();

        crate::test_support::init_test_keychain();
        let _ = CloudStorage::new(Box::new(cloud.clone()));
        let _ = PasskeyAccess::new(Box::new(passkey.clone()));

        Self { keychain, cloud, passkey }
    }

    pub(crate) fn reset(&self) {
        self.keychain.reset();
        self.cloud.reset();
        self.passkey.reset();
        cove_cspp::Cspp::<Keychain>::clear_cached_master_key();
        CONNECTIVITY_MANAGER.set_connection_state(true);
    }
}

pub(crate) fn ensure_cloud_backup_test_tokio_runtime() {
    crate::test_support::ensure_tokio_runtime();
}

static TEST_GLOBALS: OnceLock<TestGlobals> = OnceLock::new();

impl TestGlobals {
    /// Mocks a harness process owns, behind its own call-identity wrappers
    pub(crate) fn unregistered() -> Self {
        Self {
            keychain: MockKeychain::default(),
            cloud: MockCloudStorage::default(),
            passkey: MockPasskeyProviderImpl::default(),
        }
    }
}

/// Make `globals` the process mocks that `test_globals()` returns
///
/// The harness installs wrapped providers itself, so shared helpers that take
/// `test_globals()` drive the same mocks the harness wraps
pub(crate) fn install_test_globals(globals: TestGlobals) -> &'static TestGlobals {
    assert!(TEST_GLOBALS.set(globals).is_ok(), "test globals were already initialized");
    TEST_GLOBALS.get().expect("test globals just installed")
}

pub(crate) fn test_globals() -> &'static TestGlobals {
    TEST_GLOBALS.get_or_init(|| {
        crate::database::test_support::init_test_database();
        ensure_cloud_backup_test_tokio_runtime();
        TestGlobals::init()
    })
}

pub(crate) struct SyncTestLock(&'static tokio::sync::Mutex<()>);

impl SyncTestLock {
    pub(crate) fn lock(&self) -> tokio::sync::MutexGuard<'static, ()> {
        self.0.blocking_lock()
    }
}

pub(crate) fn test_lock() -> &'static SyncTestLock {
    static LOCK: OnceLock<SyncTestLock> = OnceLock::new();
    LOCK.get_or_init(|| SyncTestLock(shared_test_lock()))
}

pub(crate) fn async_test_lock() -> &'static tokio::sync::Mutex<()> {
    shared_test_lock()
}

fn shared_test_lock() -> &'static tokio::sync::Mutex<()> {
    crate::test_support::global_state_test_lock()
}

fn clear_local_wallets() {
    let wallets = Database::global().wallets();
    for network in Network::iter() {
        for mode in WalletMode::iter() {
            wallets.save_all_wallets(network, mode, Vec::new()).unwrap();
        }
    }
}

pub(crate) fn persist_dirty_blob_state(wallet_id: WalletId) {
    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(wallet_id.as_ref());
    let changed_at = cove_util::time::unix_timestamp_secs_or_zero();

    Database::global()
        .cloud_blob_sync_states
        .set(&PersistedCloudBlobSyncState::wallet(
            namespace_id,
            wallet_id,
            record_id,
            PersistedCloudBlobState::Dirty(CloudBlobDirtyState { changed_at }),
        ))
        .unwrap();
}

pub(crate) fn mutate_wallet_and_persist_dirty(wallet_id: WalletId) {
    let mut wallet = CloudBackupStore::global()
        .all_wallets()
        .unwrap()
        .into_iter()
        .find(|wallet| wallet.id == wallet_id)
        .unwrap();
    wallet.name.push_str(" updated");
    Database::global()
        .wallets()
        .save_all_wallets(wallet.network, wallet.wallet_mode, vec![wallet.clone()])
        .unwrap();
    persist_dirty_blob_state(wallet.id);
}

pub(crate) fn persist_failed_blob_state(wallet_id: WalletId, retryable: bool) {
    persist_failed_blob_state_with_issue(wallet_id, retryable, None);
}

pub(crate) fn persist_failed_blob_state_with_issue(
    wallet_id: WalletId,
    retryable: bool,
    issue: Option<CloudStorageIssue>,
) {
    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(wallet_id.as_ref());
    let failed_at = cove_util::time::unix_timestamp_secs_or_zero();

    Database::global()
        .cloud_blob_sync_states
        .set(&PersistedCloudBlobSyncState::wallet(
            namespace_id,
            wallet_id,
            record_id,
            PersistedCloudBlobState::Failed(CloudBlobFailedState {
                revision_hash: Some("rev-1".into()),
                retryable,
                error: "failed".into(),
                issue,
                failed_at,
            }),
        ))
        .unwrap();
}

pub(crate) fn persist_uploading_blob_state(wallet_id: WalletId, started_at: u64) {
    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(wallet_id.as_ref());

    Database::global()
        .cloud_blob_sync_states
        .set(&PersistedCloudBlobSyncState::wallet(
            namespace_id,
            wallet_id,
            record_id,
            PersistedCloudBlobState::Uploading(CloudBlobUploadingState {
                revision_hash: "rev-1".into(),
                started_at,
            }),
        ))
        .unwrap();
}

pub(crate) fn reset_cloud_backup_test_state(
    manager: &RustCloudBackupManager,
    globals: &TestGlobals,
) {
    reset_cloud_backup_test_state_with_hook(manager, globals, || {});
}

pub(crate) fn reset_cloud_backup_test_state_with_hook(
    manager: &RustCloudBackupManager,
    globals: &TestGlobals,
    before_reconnect: impl FnOnce(),
) {
    ensure_cloud_backup_test_tokio_runtime();
    register_test_supervisor(manager.supervisor.downgrade());
    // Earlier managers in this process can still run cleanup / sync-health / upload
    // workers against the shared fakes; wait them out before resetting counters.
    wait_for_registered_supervisors_cleanup_idle_for_test();

    // a previous test can end with its operation still running on its own manager's
    // supervisor, such as an Enable it started last; ending it first, after any passkey
    // registration it began answers, keeps its late calls from counting against the shared
    // fakes this test is about to reset
    end_leftover_operations_for_test(manager);
    // Quiesce every registered supervisor so a later rebase / seed can't start a
    // background listing on a leftover manager inside the next test's window (#1160).
    quiesce_registered_supervisors_for_test();
    crate::database::cloud_backup::restore_activation::test_support::reset();
    globals.reset();
    clear_local_wallets();
    let reset_manager = manager.clone();
    std::thread::spawn(move || reset_manager.debug_reset_cloud_backup_state())
        .join()
        .expect("reset cloud backup test state thread");
    let supervisor = manager.supervisor.clone();
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let _task = cove_tokio::task::spawn(async move {
        let result = match call!(supervisor.clear_upload_runtime_state()).await {
            Ok(()) => call!(supervisor.workers_checkpoint_for_test()).await,
            Err(error) => Err(error),
        };
        let result = match result {
            Ok(()) => call!(supervisor.reset_runtime_for_test()).await,
            Err(error) => Err(error),
        };
        sender.send(result).expect("send clear upload runtime state result");
    });

    receiver
        .recv()
        .expect("receive clear upload runtime state result")
        .expect("clear upload runtime state");
    // Other supervisors still hold workers; checkpoint them again after the shared
    // fakes were cleared so they can't list into the new test's counters.
    quiesce_registered_supervisors_for_test();
    before_reconnect();
    CONNECTIVITY_MANAGER.set_connection_state(true);
}

/// Supervisors of the managers tests built that may still run an operation
///
/// Each test builds its own manager, but every manager shares the process-global fakes, so a
/// reset has to reach the supervisors of earlier tests too, not only its own
static TEST_SUPERVISORS: StdMutex<Vec<WeakAddr<CloudBackupSupervisor>>> = StdMutex::new(Vec::new());

/// Adds a supervisor to the registry, so test resets and seeded record writes reach it
pub(crate) fn register_test_supervisor(supervisor: WeakAddr<CloudBackupSupervisor>) {
    let mut supervisors = TEST_SUPERVISORS.lock().expect("test supervisors lock");
    if !supervisors.contains(&supervisor) {
        supervisors.push(supervisor);
    }
}

/// Clears upload runtime and checkpoints workers on every registered supervisor
///
/// Shared-process `cargo test` keeps earlier managers alive. Their sync-health / upload
/// workers can list the process-global fake cloud after the next test resets counters
/// (#1159, #1160). Checkpointing every registered supervisor drains those messages.
fn quiesce_registered_supervisors_for_test() {
    let supervisors = TEST_SUPERVISORS.lock().expect("test supervisors lock").clone();
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let _task = cove_tokio::task::spawn(async move {
        for supervisor in supervisors {
            let _ = call!(supervisor.clear_upload_runtime_state()).await;
            let _ = call!(supervisor.workers_checkpoint_for_test()).await;
        }
        let _ = sender.send(());
    });
    receiver.recv().expect("receive registered supervisor quiesce");
}

/// Waits until every registered supervisor's cleanup worker is idle (or dropped)
fn wait_for_registered_supervisors_cleanup_idle_for_test() {
    let deadline = LoadedHostDeadline::after(Duration::from_secs(1));
    while !deadline.has_passed() {
        let supervisors = TEST_SUPERVISORS.lock().expect("test supervisors lock").clone();
        if supervisors.is_empty() {
            return;
        }

        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let _task = cove_tokio::task::spawn(async move {
            let mut all_idle = true;
            for supervisor in supervisors {
                match call!(supervisor.cleanup_idle_for_test()).await {
                    Ok(true) | Err(_) => {}
                    Ok(false) => all_idle = false,
                }
            }
            sender.send(all_idle).expect("send registered cleanup idle");
        });

        if receiver.recv().expect("receive registered cleanup idle") {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    panic!("cleanup workers should become idle before resetting cloud backup test state");
}

/// Tells every registered supervisor that a test seeded the record without the owner
///
/// Production record writes go through `OwnedRuntime::commit`, which rebases and publishes on
/// its own. A seed bypasses the owner, so the owner rebases on a message queued before the
/// test's next one, and an idle body never lags the seeded record
pub(crate) fn rebase_owners_after_test_write() {
    let supervisors = TEST_SUPERVISORS.lock().expect("test supervisors lock").clone();
    for supervisor in supervisors {
        send!(supervisor.rebase_after_test_write());
    }
}

/// Ends the operation any test's supervisor left running, waiting, bounded, for its effects
///
/// A supervisor whose test dropped its manager can begin no operation again, so once it is
/// ended it leaves the registry. One that parks an effect for good, such as a gated passkey
/// call, delays a single reset by the bound and is then dropped from the registry too, since
/// waiting on it again would only delay every later reset
fn end_leftover_operations_for_test(manager: &RustCloudBackupManager) {
    let current = manager.supervisor.downgrade();
    register_test_supervisor(current.clone());
    let supervisors = TEST_SUPERVISORS.lock().expect("test supervisors lock").clone();

    let bound = loaded_host_wait(Duration::from_secs(2));
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let _task = cove_tokio::task::spawn(async move {
        let mut finished = Vec::new();
        for supervisor in supervisors {
            let ended = tokio::time::timeout(bound, end_leftover_operation(supervisor.clone()));
            match ended.await {
                Ok(Some(LeftoverOperationForTest::Ended { orphaned: false })) => {}
                Ok(Some(_) | None) => finished.push(supervisor),
                Err(_) => {
                    eprintln!(
                        "cloud backup test reset: a previous operation was still effecting after {bound:?}"
                    );
                    finished.push(supervisor);
                }
            }
        }

        let _ = sender.send(finished);
    });

    // the resetting test keeps using its manager, so its seeded record writes must still reach
    // that supervisor even when this reset gave up waiting on it
    let finished = receiver.recv().expect("receive ended test supervisors");
    TEST_SUPERVISORS
        .lock()
        .expect("test supervisors lock")
        .retain(|supervisor| *supervisor == current || !finished.contains(supervisor));
}

/// Asks one supervisor until its leftover operation has ended, or `None` once the actor is gone
async fn end_leftover_operation(
    supervisor: WeakAddr<CloudBackupSupervisor>,
) -> Option<LeftoverOperationForTest> {
    loop {
        match call!(supervisor.end_leftover_operation_for_test()).await {
            // a dropped waiter means the effect's operation ended; asking again sees it
            Ok(LeftoverOperationForTest::Settling(settled)) => {
                let _ = settled.await;
            }
            Ok(ended) => return Some(ended),
            Err(_) => return None,
        }
    }
}

/// Restores from the cloud the way onboarding does on a new device, returning the final report
pub(crate) async fn restore_like_onboarding(
    manager: &RustCloudBackupManager,
) -> crate::manager::cloud_backup_manager::CloudBackupRestoreReport {
    use crate::manager::cloud_backup_manager::CloudBackupRestoreEvent;

    let receiver = manager.restore_from_cloud_backup_with_events();

    let report = loop {
        let event = tokio::time::timeout(Duration::from_secs(30), receiver.recv_async())
            .await
            .expect("restore finishes")
            .expect("restore event");

        match event {
            CloudBackupRestoreEvent::Progress(_) => {}
            CloudBackupRestoreEvent::Complete(report) => break report,
            CloudBackupRestoreEvent::NoBackupFound => panic!("restore found no backup"),
            CloudBackupRestoreEvent::Failed(message) => panic!("restore failed: {message:?}"),
        }
    };

    // the report is sent just before the restore gives up its claim, and the status reads as
    // restoring until it does
    wait_for_test_condition(Duration::from_secs(30), "the restore ends", || {
        manager.projected_exclusive_operation().is_none()
    })
    .await;

    report
}

fn label_lines(jsonl: &str) -> Vec<serde_json::Value> {
    jsonl
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Every field of every expected label is in the exported label for the same type and ref
pub(crate) fn assert_labels_restored(
    wallet_name: &str,
    expected_jsonl: &str,
    exported_jsonl: &str,
) {
    let exported = label_lines(exported_jsonl);

    for expected in label_lines(expected_jsonl) {
        let found = exported.iter().find(|label| {
            label.get("type") == expected.get("type") && label.get("ref") == expected.get("ref")
        });
        let Some(found) = found else {
            panic!("{wallet_name}: label {expected} missing from {exported_jsonl}");
        };

        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(found.get(key), Some(value), "{wallet_name}: label field {key}");
        }
    }
}

/// Polls until `condition` holds, failing with `message` if it never does
///
/// `timeout` is how long the wait may take on an idle machine; the deadline is never shorter than
/// [`crate::test_support::LOADED_HOST_WAIT_FLOOR`]. A test whose deadline is itself the assertion
/// must check that bound some other way
pub(crate) async fn wait_for_test_condition(
    timeout: Duration,
    message: &str,
    mut condition: impl FnMut() -> bool,
) {
    async {
        loop {
            if condition() {
                break;
            }

            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    .with_timeout(loaded_host_wait(timeout))
    .await
    .expect(message);
}

pub(crate) async fn take_pending_enable_session_for_test(
    manager: &RustCloudBackupManager,
) -> Option<PendingEnableSession> {
    call!(manager.supervisor.take_pending_enable_session_for_test())
        .await
        .expect("take pending enable session")
}

/// Stores `session` as the paused work of `owner`
pub(crate) async fn replace_enable_continuation_for_test(
    manager: &RustCloudBackupManager,
    owner: ContinuationOwner,
    session: PendingEnableSession,
) {
    call!(manager.supervisor.replace_enable_continuation_for_test(owner, session))
        .await
        .expect("replace enable continuation");
}

/// Runs Discard's cleanup on the held continuation without admission
pub(crate) async fn discard_held_continuation_for_test(manager: &RustCloudBackupManager) {
    call!(manager.supervisor.discard_held_continuation_for_test())
        .await
        .expect("discard held continuation");
}

pub(crate) async fn has_awaiting_saved_passkey_confirmation_for_test(
    manager: &RustCloudBackupManager,
) -> bool {
    call!(manager.supervisor.has_awaiting_saved_passkey_confirmation_for_test())
        .await
        .expect("check saved passkey confirmation session")
}

pub(crate) async fn assert_test_condition_stays_true(
    duration: Duration,
    message: &str,
    mut condition: impl FnMut() -> bool,
) {
    let deadline = tokio::time::Instant::now() + duration;
    while tokio::time::Instant::now() < deadline {
        assert!(condition(), "{message}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub(crate) fn configure_enabled_cloud_backup(
    manager: &RustCloudBackupManager,
    globals: &TestGlobals,
    wallet_count: u32,
) {
    reset_cloud_backup_test_state(manager, globals);
    enable_cloud_backup_without_reset(manager, wallet_count);
}

pub(crate) fn enable_cloud_backup_without_reset(
    manager: &RustCloudBackupManager,
    wallet_count: u32,
) {
    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let keychain = Keychain::global();
    CloudBackupKeychain::new(keychain.clone()).save_namespace_id(&namespace).unwrap();
    cove_cspp::Cspp::new(keychain.clone()).save_master_key(&master_key).unwrap();

    let state = persisted_enabled_cloud_backup_state(Some(wallet_count));
    Database::global().cloud_backup_state.set(&state).unwrap();
    manager.reconcile_persisted_state(&state);
    manager.sync_persisted_state();

    // the supervisor publishes the Configured write policy while it projects the record, so
    // a write a test starts next is decided against it
    block_on_supervisor_checkpoint(manager);
}

/// Puts the configured namespace's master key wrapper in the mock cloud, as every real backup
/// holds one, for tests whose code requires the provider to report it uploaded
pub(crate) fn upload_active_master_key_wrapper(globals: &TestGlobals) {
    let master_key = cove_cspp::Cspp::new(Keychain::global().clone())
        .load_master_key_from_store()
        .unwrap()
        .expect("a configured backup has a local master key");
    let encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &[7; 32], &[9; 32]).unwrap();

    globals
        .cloud
        .set_master_key_backup(master_key.namespace_id(), serde_json::to_vec(&encrypted).unwrap());
}

/// Blocks sync test code until the supervisor handled every message sent before this call
pub(crate) fn block_on_supervisor_checkpoint(manager: &RustCloudBackupManager) {
    let supervisor = manager.supervisor.clone();
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let _task = cove_tokio::task::spawn(async move {
        let result = call!(supervisor.harness_checkpoint()).await;
        sender.send(result).expect("send supervisor checkpoint result");
    });

    receiver.recv().expect("receive supervisor checkpoint result").expect("supervisor checkpoint");
}

/// Starts an upload of the dirty wallet and holds it at the provider, so it stays the lane's
/// write in flight until the test releases the returned gate
pub(crate) async fn hold_wallet_upload_in_flight(
    manager: &Arc<RustCloudBackupManager>,
    globals: &TestGlobals,
    wallet_id: WalletId,
) -> (Arc<MockCloudDownloadGate>, tokio::task::JoinHandle<Result<(), CloudBackupError>>) {
    persist_dirty_blob_state(wallet_id.clone());
    let gate = globals.cloud.gate_next_wallet_upload();
    let uploading = manager.clone();
    let upload = tokio::spawn(async move { uploading.do_upload_wallet_if_dirty(&wallet_id).await });
    gate.wait_until_blocked().await;
    (gate, upload)
}

/// Waits until a command queues behind the lane's write in flight
pub(crate) async fn wait_for_queued_lane_write(manager: &RustCloudBackupManager) {
    let deadline = tokio::time::Instant::now() + loaded_host_wait(Duration::from_secs(5));
    loop {
        let queued = call!(manager.cloud_writes.queued_writes_for_test()).await.expect("lane");
        if queued > 0 {
            return;
        }

        assert!(tokio::time::Instant::now() < deadline, "no write queued behind the held one");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Runs Recover Other Backups under its own operation claim, the way the supervisor does
pub(crate) async fn recover_other_backups_for_test(
    manager: &RustCloudBackupManager,
) -> Result<CloudBackupRestoreReport, CloudBackupError> {
    let (claim, writes) = begin_operation_writes_for_test(
        manager,
        CloudBackupExclusiveOperation::RecoverOtherBackups,
    )
    .await;

    let result =
        manager.do_recover_other_backups(&writes, permit(PermitIntent::RecoverOtherBackups)).await;
    finish_operation_for_test(manager, claim).await;
    result
}

/// Runs Delete Other Backups under its own operation claim, the way the supervisor does
pub(crate) async fn delete_other_backups_for_test(
    manager: &RustCloudBackupManager,
) -> Result<(), CloudBackupError> {
    let (claim, writes) =
        begin_operation_writes_for_test(manager, CloudBackupExclusiveOperation::DeleteOtherBackups)
            .await;

    let result = manager.do_delete_other_backups(&writes).await;
    finish_operation_for_test(manager, claim).await;
    result
}

/// Begins an exclusive operation on the supervisor and hands back its write client
pub(crate) async fn begin_operation_writes_for_test(
    manager: &RustCloudBackupManager,
    operation: CloudBackupExclusiveOperation,
) -> (CloudBackupExclusiveOperationClaim, CloudBackupWriteClient) {
    call!(manager.supervisor.begin_operation_writes_for_test(operation))
        .await
        .expect("begin operation writes")
}

/// Completes an operation begun with [`begin_operation_writes_for_test`]
pub(crate) async fn finish_operation_for_test(
    manager: &RustCloudBackupManager,
    claim: CloudBackupExclusiveOperationClaim,
) {
    call!(manager.supervisor.complete_exclusive_operation(claim))
        .await
        .expect("complete exclusive operation");
}

/// The active records `pending` waits on, in the order it lists them
pub(crate) fn replacement_record_ids(
    pending: &crate::database::cloud_backup::PersistedPendingSourceDelete,
) -> Vec<String> {
    pending
        .replacements
        .iter()
        .map(|replacement| replacement.replacement_record_id.clone())
        .collect()
}

/// Backs up wallets through a background write ticket, the way the upload worker does
pub(crate) async fn backup_wallets_for_test(
    manager: &RustCloudBackupManager,
    wallets: &[crate::wallet::metadata::WalletMetadata],
) -> Result<(), CloudBackupError> {
    let writes = manager.background_writes().await?;
    manager.do_backup_wallets(&writes, wallets).await.map(|_| ())
}

pub(crate) fn persisted_enabled_cloud_backup_state(
    wallet_count: Option<u32>,
) -> PersistedCloudBackupState {
    PersistedCloudBackupState::Configured(PersistedConfiguredCloudBackup {
        passkey: PersistedPasskeyState::Available,
        verification: PersistedBackupVerificationState::NotVerified {
            requested_at: None,
            dismissed_at: None,
        },
        sync: PersistedBackupSyncState { last_sync: None, wallet_count },
        pending_verification_completion: None,
        pending_restore_all: None,
        heal_notice: None,
        pending_source_deletes: Vec::new(),
    })
}

pub(crate) fn persisted_passkey_missing_cloud_backup_state(
    wallet_count: Option<u32>,
) -> PersistedCloudBackupState {
    PersistedCloudBackupState::Configured(PersistedConfiguredCloudBackup {
        passkey: PersistedPasskeyState::Missing,
        verification: PersistedBackupVerificationState::NotVerified {
            requested_at: None,
            dismissed_at: None,
        },
        sync: PersistedBackupSyncState { last_sync: None, wallet_count },
        pending_verification_completion: None,
        pending_restore_all: None,
        heal_notice: None,
        pending_source_deletes: Vec::new(),
    })
}

pub(crate) fn xpub_only_wallet_metadata() -> WalletMetadata {
    let mut metadata = WalletMetadata::preview_new();
    metadata.wallet_type = WalletType::XpubOnly;
    metadata
}

pub(crate) fn sample_xpub(metadata: &WalletMetadata) -> String {
    let mnemonic = Mnemonic::parse(
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
    )
    .unwrap();
    mnemonic.xpub(metadata.network.into()).to_string()
}

pub(crate) fn persist_xpub_wallets(wallets: Vec<WalletMetadata>) {
    for wallet in &wallets {
        let xpub = sample_xpub(wallet);
        Keychain::global().save_wallet_xpub(&wallet.id, xpub.parse().unwrap()).unwrap();
    }

    let mut wallets_by_scope = HashMap::new();
    for wallet in wallets {
        wallets_by_scope
            .entry((wallet.network, wallet.wallet_mode))
            .or_insert_with(Vec::new)
            .push(wallet);
    }

    for ((network, wallet_mode), wallets) in wallets_by_scope {
        Database::global().wallets().save_all_wallets(network, wallet_mode, wallets).unwrap();
    }
}

pub(crate) async fn encrypted_wallet_backup_bytes(
    metadata: &WalletMetadata,
    master_key: &cove_cspp::master_key::MasterKey,
    revision_hash: &str,
    version: u32,
) -> Vec<u8> {
    let mut prepared = crate::manager::cloud_backup_manager::wallets::prepare_wallet_backup(
        metadata,
        metadata.wallet_mode,
    )
    .await
    .unwrap();
    prepared.entry.content_revision_hash = revision_hash.to_string();

    let critical_key = zeroize::Zeroizing::new(master_key.critical_data_key());
    let mut encrypted =
        cove_cspp::wallet_crypto::encrypt_wallet_entry(&prepared.entry, &critical_key).unwrap();
    encrypted.version = version;
    serde_json::to_vec(&encrypted).unwrap()
}

pub(crate) async fn encrypted_remote_wallet_backup_bytes(
    metadata: &WalletMetadata,
    master_key: &cove_cspp::master_key::MasterKey,
    revision_hash: &str,
    version: u32,
) -> Vec<u8> {
    let bytes = encrypted_wallet_backup_bytes(metadata, master_key, revision_hash, version).await;

    assert!(Keychain::global().delete_wallet_items(&metadata.id));
    assert!(!Keychain::global().wallet_items_exist(&metadata.id));
    crate::wallet::delete_wallet_specific_data(&metadata.id)
        .expect("remote restore fixture has no local wallet data");

    bytes
}

/// Build a wallet backup, then leave the device as an app reinstall does
///
/// A reinstall removes local files and the database but keeps the iOS keychain items
pub(crate) async fn encrypted_reinstalled_wallet_backup_bytes(
    metadata: &WalletMetadata,
    master_key: &cove_cspp::master_key::MasterKey,
    revision_hash: &str,
    version: u32,
) -> Vec<u8> {
    let bytes = encrypted_wallet_backup_bytes(metadata, master_key, revision_hash, version).await;

    crate::wallet::delete_wallet_specific_data(&metadata.id)
        .expect("reinstall fixture removes local wallet data");
    assert!(Keychain::global().wallet_items_exist(&metadata.id));

    bytes
}

pub(crate) fn wallet_entry_with_labels(
    metadata: &WalletMetadata,
    labels_jsonl: Option<&str>,
) -> WalletEntry {
    let labels_count = labels_jsonl
        .map(|jsonl| jsonl.lines().filter(|line| !line.trim().is_empty()).count() as u32)
        .unwrap_or_default();
    let labels_zstd_jsonl =
        labels_jsonl.map(|jsonl| crate::backup::crypto::compress(jsonl.as_bytes()));
    let labels_hash = labels_jsonl
        .filter(|jsonl| !jsonl.is_empty())
        .map(|jsonl| hex::encode(sha2::Sha256::digest(jsonl.as_bytes())));
    let labels_uncompressed_size =
        labels_jsonl.map(|jsonl| jsonl.len().try_into().unwrap_or(u32::MAX));

    WalletEntry {
        wallet_id: metadata.id.to_string(),
        secret: WalletSecret::WatchOnly,
        metadata: serde_json::to_value(metadata).unwrap(),
        descriptors: None,
        xpub: Some(sample_xpub(metadata)),
        wallet_mode: CloudWalletMode::Main,
        labels_zstd_jsonl,
        labels_count,
        labels_hash,
        labels_uncompressed_size,
        content_revision_hash: "test-content-hash".to_string(),
        updated_at: 42,
    }
}

pub(crate) fn encrypted_wallet_backup_bytes_for_entry(
    entry: &WalletEntry,
    master_key: &cove_cspp::master_key::MasterKey,
    version: u32,
) -> Vec<u8> {
    let critical_key = zeroize::Zeroizing::new(master_key.critical_data_key());
    let mut encrypted =
        cove_cspp::wallet_crypto::encrypt_wallet_entry(entry, &critical_key).unwrap();
    encrypted.version = version;
    serde_json::to_vec(&encrypted).unwrap()
}

/// Encrypts wallet entry JSON as-is, so a test can upload decrypted content that fails to parse
pub(crate) fn encrypted_wallet_backup_bytes_for_json(
    entry_json: &serde_json::Value,
    master_key: &cove_cspp::master_key::MasterKey,
    remote_metadata: cove_cspp::backup_data::remote_payload::RemotePayloadMetadata,
) -> Vec<u8> {
    use chacha20poly1305::{ChaCha20Poly1305, KeyInit as _, aead::Aead as _};

    let critical_key = zeroize::Zeroizing::new(master_key.critical_data_key());
    let wallet_salt = [3; 32];
    let nonce = [5; 12];
    let wallet_key = zeroize::Zeroizing::new(cove_cspp::key_derivation::derive_wallet_key(
        &critical_key,
        &wallet_salt,
    ));

    let plaintext = serde_json::to_vec(entry_json).unwrap();
    let ciphertext = ChaCha20Poly1305::new((&*wallet_key).into())
        .encrypt((&nonce).into(), plaintext.as_slice())
        .unwrap();

    let encrypted = cove_cspp::backup_data::EncryptedWalletBackup {
        version: 1,
        remote_metadata,
        wallet_salt,
        nonce,
        ciphertext,
    };

    serde_json::to_vec(&encrypted).unwrap()
}

pub(crate) fn sample_labels_jsonl() -> &'static str {
    r#"{"type":"tx","ref":"d97bf8892657980426c879e4ab2001f09342f1ab61cfa602741a7715a3d60290","label":"last txn received","origin":"pkh([73c5da0a/44h/0h/0h])"}"#
}

pub(crate) fn prepare_deep_verify_with_unsynced_wallet(
    manager: &RustCloudBackupManager,
    globals: &TestGlobals,
) -> crate::wallet::metadata::WalletMetadata {
    reset_cloud_backup_test_state(manager, globals);

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let prf_key = [7u8; 32];
    let prf_salt = [9u8; 32];
    let credential_id = vec![1, 2, 3, 4];
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &prf_key, &prf_salt).unwrap();

    globals
        .cloud
        .set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted_master).unwrap());
    globals.cloud.set_reflect_uploaded_wallets_in_listing(false);
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: prf_key.to_vec(),
        credential_id,
    }));

    let keychain = Keychain::global();
    CloudBackupKeychain::new(keychain.clone()).save_namespace_id(&namespace).unwrap();
    cove_cspp::Cspp::new(keychain.clone()).save_master_key(&master_key).unwrap();

    let state = persisted_enabled_cloud_backup_state(None);
    Database::global().cloud_backup_state.set(&state).unwrap();
    manager.reconcile_persisted_state(&state);

    let mut metadata = crate::wallet::metadata::WalletMetadata::preview_new();
    metadata.wallet_type = crate::wallet::metadata::WalletType::WatchOnly;
    Database::global()
        .wallets()
        .save_all_wallets(metadata.network, metadata.wallet_mode, vec![metadata.clone()])
        .unwrap();

    metadata
}
pub(crate) async fn clear_wallet_upload_runtime_for_test_async(manager: &RustCloudBackupManager) {
    call!(manager.supervisor.clear_upload_runtime_state())
        .await
        .expect("clear upload runtime state");
    call!(manager.supervisor.workers_checkpoint_for_test())
        .await
        .expect("the workers cleared their state");
}

pub(crate) async fn resume_wallet_uploads_from_persisted_state_for_test_async(
    manager: &RustCloudBackupManager,
) {
    manager.sync_persisted_state();
    call!(manager.supervisor.resume_wallet_uploads_from_persisted_state())
        .await
        .expect("resume wallet uploads from persisted state");
    call!(manager.supervisor.workers_checkpoint_for_test())
        .await
        .expect("the upload worker resumed its uploads");
}

/// Waits until the supervisor's background sync-health refreshes have landed in the manager's
/// state
///
/// The test-state reset and the pending-upload verifier each request a refresh that computes
/// off the actor and lands later, so a test that compares two state snapshots waits for them
/// first instead of racing them. Each poll goes through the supervisor's mailbox, behind any
/// request sent before it
///
/// The verifier sends its refresh request before it reports stopped, so a poll that sees it
/// stopped can still have that request queued behind it in the supervisor's mailbox. A second
/// poll queues behind the request, so two idle answers in a row mean every refresh has landed
pub(crate) async fn wait_for_background_refreshes(manager: &RustCloudBackupManager) {
    async {
        let mut idle_polls = 0;
        loop {
            let idle = call!(manager.supervisor.background_refreshes_idle_for_test())
                .await
                .expect("background refresh state");

            idle_polls = if idle { idle_polls + 1 } else { 0 };
            if idle_polls == 2 {
                break;
            }

            if !idle {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
    .with_timeout(loaded_host_wait(Duration::from_secs(5)))
    .await
    .expect("the requested sync health refreshes land");
}

/// Lifecycle results reach the supervisor as messages; its mailbox barrier proves every message
/// sent before it was handled
///
/// A message handled before the barrier can ask for a screen publish that queues behind it, so
/// the barrier repeats until the published screen shows everything handled
///
/// A publish clears its request when it starts, so a clear flag can still mean one is running;
/// it was queued before the next barrier, which waits for it
pub(crate) async fn supervisor_checkpoint(manager: &RustCloudBackupManager) {
    const MAX_ROUNDS: usize = 16;

    for _ in 0..MAX_ROUNDS {
        call!(manager.supervisor.harness_checkpoint()).await.expect("supervisor checkpoint");
        if manager.screen_publish_requested() {
            continue;
        }

        call!(manager.supervisor.harness_checkpoint()).await.expect("supervisor checkpoint");
        if !manager.screen_publish_requested() {
            return;
        }
    }

    panic!("screen publishes kept queueing after {MAX_ROUNDS} supervisor checkpoint rounds");
}

/// Runs the pending upload confirmation the way the verifier does, waiting for the settle
pub(crate) async fn finalize_pending_verification_for_test(manager: &RustCloudBackupManager) {
    let basis =
        call!(manager.supervisor.evidence_basis_for_confirmation()).await.expect("evidence basis");
    if let Some(settlement) = manager.ready_pending_verification_settlement(basis).await {
        call!(manager.supervisor.settle_pending_verification(settlement))
            .await
            .expect("settle pending verification");
    }
}

/// Ends a manager the way an app exit does, before a test starts the manager that replaces it
///
/// The Cloud Backup actors and the pending upload verifier loop hold their manager weakly, so
/// while a test keeps the old manager its loop keeps running passes over the process-global
/// persisted queue. One of those passes can settle a confirmation through the old supervisor,
/// leaving the replacement's model without the result. Once the last handle is gone, a wake
/// makes the loop's next pass see the manager dropped and stop
pub(crate) async fn shut_down_manager_for_restart(manager: Arc<RustCloudBackupManager>) {
    let supervisor = manager.supervisor.clone();
    let released = Arc::downgrade(&manager);
    drop(manager);

    // a verifier pass or sync-health refresh in flight holds the manager until it finishes
    wait_for_test_condition(
        Duration::from_secs(5),
        "the old manager's last handle is released",
        || released.strong_count() == 0,
    )
    .await;

    send!(supervisor.wake_pending_upload_verifier());
    async {
        while !call!(supervisor.background_refreshes_idle_for_test())
            .await
            .expect("background refresh state")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    .with_timeout(loaded_host_wait(Duration::from_secs(5)))
    .await
    .expect("the old manager's pending upload verifier stops");
}

impl RustCloudBackupManager {
    /// The health a sync health check with no upload grace would show in Settings
    pub(crate) async fn compute_sync_health(&self) -> CloudSyncHealth {
        self.check_sync_health(None).await.health().clone()
    }
}

pub(crate) async fn verify_pending_uploads_once_for_test_async(
    manager: &RustCloudBackupManager,
) -> bool {
    !matches!(manager.verify_pending_uploads_once().await, PendingUploadVerificationState::Idle)
}

/// Runs one upload of the wallet and returns once its outcome is recorded
///
/// A retry the scheduler armed after an earlier failure can be uploading the wallet already;
/// its outcome isn't recorded until it finishes, so this waits for it and then runs its own
pub(crate) async fn run_wallet_upload_for_test_async(
    manager: &RustCloudBackupManager,
    wallet_id: WalletId,
) {
    let deadline = LoadedHostDeadline::after(Duration::from_secs(10));
    loop {
        let ran = call!(manager.supervisor.run_wallet_upload_inline_for_test(wallet_id.clone()))
            .await
            .expect("run wallet upload");

        if ran {
            return;
        }

        assert!(!deadline.has_passed(), "another upload of wallet {wallet_id} never finished");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub(crate) async fn new_restore_operation_for_test(
    manager: &RustCloudBackupManager,
) -> RestoreOperation {
    call!(manager.supervisor.new_restore_operation()).await.expect("create restore operation")
}

/// Uploads the local master key's wrapper and sets up the passkey that opens it, so a deep
/// verification of the configured backup can verify, and returns the wrapper's revision hash
pub(crate) fn seed_verifiable_cloud_master_key(globals: &TestGlobals) -> String {
    let prf_key = [7u8; 32];
    let prf_salt = [9u8; 32];
    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let master_key = cove_cspp::Cspp::new(Keychain::global().clone())
        .load_master_key_from_store()
        .unwrap()
        .unwrap();
    let encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &prf_key, &prf_salt).unwrap();

    let master_json = serde_json::to_vec(&encrypted).unwrap();
    let revision_hash = master_key_wrapper_revision_hash(&master_json);
    globals.cloud.set_master_key_backup(namespace, master_json);
    CloudBackupKeychain::global().save_passkey_and_hint(&[1, 2, 3], prf_salt, None).unwrap();
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Ok(prf_key.to_vec()));
    revision_hash
}

/// Stores a freshly generated master key wrapper in the mock cloud and returns its namespace
pub(crate) fn seed_master_key_wrapper(
    globals: &TestGlobals,
    prf_key: &[u8; 32],
    prf_salt: &[u8; 32],
    registered_at: u64,
) -> String {
    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    globals.cloud.set_master_key_backup(
        namespace.clone(),
        master_wrapper_for_test(&master_key, prf_key, prf_salt, registered_at),
    );

    namespace
}

/// A master key wrapper whose passkey hint and metadata are stamped with `registered_at`
pub(crate) fn master_wrapper_for_test(
    master_key: &cove_cspp::master_key::MasterKey,
    prf_key: &[u8; 32],
    prf_salt: &[u8; 32],
    registered_at: u64,
) -> Vec<u8> {
    let namespace = master_key.namespace_id();
    let encrypted = cove_cspp::master_key_crypto::encrypt_master_key_with_remote_metadata(
        master_key,
        prf_key,
        prf_salt,
        Some(cove_cspp::backup_data::PasskeyProviderHint {
            aaguid: "ea9b8d66-4d01-1d21-3ce4-b6b48cb575d4".into(),
            registered_platform: cove_cspp::backup_data::PasskeyRegistrationPlatform::Android,
            registered_at,
            name_suffix: format!("{registered_at}"),
        }),
        cove_cspp::backup_data::remote_payload::RemotePayloadMetadata::master_key(
            &namespace,
            registered_at,
        ),
    )
    .unwrap();

    serde_json::to_vec(&encrypted).unwrap()
}

/// The ticket an admitted tap for `intent` carries
pub(crate) fn tap(intent: PermitIntent) -> PermitTicket {
    dispatch_test_support::ticket(intent)
}

/// A live permit for driving one passkey-presenting step by hand
pub(crate) fn permit(intent: PermitIntent) -> PasskeyRequestAuthority {
    authority_test_support::live_permit(intent)
}

/// Saves a hot wallet named `name` holding `mnemonic` in the keychain, as this device's only
/// wallet
pub(crate) fn save_hot_wallet(name: &str, mnemonic: Mnemonic) -> WalletMetadata {
    use crate::wallet_secret::WalletSecretExt as _;

    let secret = cove_device::keychain::WalletSecret::Mnemonic(mnemonic);

    let mut metadata = WalletMetadata::preview_new();
    metadata.name = name.into();
    metadata.wallet_type = WalletType::Hot;

    let xpub = secret.xpub(metadata.network);
    let descriptors = secret.clone().into_descriptors(metadata.network, metadata.address_type);
    metadata.master_fingerprint =
        Some(Arc::new(crate::wallet::fingerprint::Fingerprint::from(xpub.fingerprint())));

    let keychain = Keychain::global();
    keychain.save_wallet_xpub(&metadata.id, xpub).unwrap();
    keychain
        .save_public_descriptor(
            &metadata.id,
            descriptors.external.extended_descriptor.clone(),
            descriptors.internal.extended_descriptor,
        )
        .unwrap();
    keychain.save_wallet_secret(&metadata.id, secret).unwrap();
    Database::global()
        .wallets()
        .save_all_wallets(metadata.network, metadata.wallet_mode, vec![metadata.clone()])
        .unwrap();

    metadata
}

/// A fresh 12-word mnemonic
pub(crate) fn random_mnemonic() -> Mnemonic {
    Mnemonic::from_entropy(&rand::random::<[u8; 16]>()).unwrap()
}

/// The passkey answer and salt that open every wrapper [`leave_folder_with_another_key`] writes
pub(crate) const FOREIGN_WRAPPER_PRF_KEY: [u8; 32] = [7; 32];
pub(crate) const FOREIGN_WRAPPER_PRF_SALT: [u8; 32] = [9; 32];

/// Leaves the configured backup the way v1.3.0 could: its folder id kept, with the wrapper, the
/// wallet backups in it and the local key all under a key that derives another folder
///
/// That release got here with the local key already missing: a reinitialize saved its new key and
/// then failed to upload, which kept the old folder id, and the next Verify wrote the new key's
/// wrapper and wallets into the old folder. Current code refuses the second half of that, so this
/// makes the same keychain and cloud writes itself, in the same order. Keep it as long as a
/// device or a folder from v1.3.0 can exist
pub(crate) fn leave_folder_with_another_key(
    cloud: &MockCloudStorage,
    wallets: &[cove_cspp::backup_data::WalletEntry],
) -> cove_cspp::master_key::MasterKey {
    let keychain = CloudBackupKeychain::global();
    let namespace = keychain.namespace_id().unwrap().expect("a configured backup");
    let other = cove_cspp::master_key::MasterKey::generate();

    keychain.delete_master_key().unwrap();
    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(&other).unwrap();

    let wrapper = cove_cspp::master_key_crypto::encrypt_master_key(
        &other,
        &FOREIGN_WRAPPER_PRF_KEY,
        &FOREIGN_WRAPPER_PRF_SALT,
    )
    .unwrap();
    cloud.set_master_key_backup(namespace.clone(), serde_json::to_vec(&wrapper).unwrap());

    let mut files = Vec::with_capacity(wallets.len());
    for entry in wallets {
        let record_id = cove_cspp::backup_data::wallet_record_id(&entry.wallet_id);
        let backup = encrypted_wallet_backup_bytes_for_entry(entry, &other, 1);
        cloud.set_wallet_backup(namespace.clone(), record_id.clone(), backup);
        files.push(cove_cspp::backup_data::wallet_filename_from_record_id(&record_id));
    }
    cloud.set_wallet_files(namespace, files);

    other
}
