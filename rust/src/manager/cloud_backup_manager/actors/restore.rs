use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use act_zero::{Addr, call};
use cove_cspp::backup_data::PasskeyProviderHint;
use cove_cspp::master_key::MasterKey;
use cove_device::cloud_storage::{CloudStorage, CloudStorageClient};
use cove_device::keychain::Keychain;
use cove_device::passkey::{PasskeyAccess, PasskeyError};
use futures::stream::{self, StreamExt as _};
use tokio::time::Instant;
use tracing::{info, warn};
use zeroize::Zeroizing;

use crate::database::cloud_backup::PersistedCloudBackupState;
use crate::manager::cloud_backup_manager::cloud_folders::DownloadedWrapper;
use crate::manager::cloud_backup_manager::ops::{
    CLOUD_BACKUP_LOAD_FAILED_MESSAGE, try_restore_from_local_master_key,
};
use crate::manager::cloud_backup_manager::wallets::{
    DownloadedWalletBackup, NamespaceMatch, NamespaceMatchOutcome, NamespaceMatchSnapshotOutcome,
    NamespacePasskeyMatcher, PasskeyRequestAuthority, Unopened, UnopenedReason, WalletBackupLookup,
    WalletBackupReader, WalletRestoreOutcome,
};

use crate::manager::cloud_backup_manager::{
    BlockingCloudStep, CLOUD_BACKUP_COMPATIBILITY_MESSAGE, CLOUD_BACKUP_IO_CONCURRENCY,
    CLOUD_BACKUP_LABELS_WARNING_MESSAGE, CloudBackupError, CloudBackupFailureReason,
    CloudBackupRestoreFlow, CloudBackupRestoreOutcome, CloudBackupRestoreReport, CloudBackupStatus,
    CloudBackupStore, GENERIC_CLOUD_BACKUP_ERROR_MESSAGE, RustCloudBackupManager,
    blocking_cloud_error, is_connectivity_related_issue, is_provider_wide_interruption,
    offline_error_for_step,
};
use crate::wallet::metadata::WalletId;

use crate::manager::cloud_backup_manager::keychain::{
    CloudBackupKeychain, RestoreActivationKeychainSnapshot,
};
use crate::manager::cloud_backup_manager::model::CloudBackupExclusiveOperationClaim;
use crate::manager::cloud_backup_manager::timing::log_elapsed;

use super::CloudBackupSupervisor;
use super::write::CloudBackupWriteClient;

#[derive(Clone, Debug)]
pub(crate) enum CloudBackupRestoreEvent {
    Progress(CloudBackupRestoreFlow),
    Complete(CloudBackupRestoreReport),
    NoBackupFound,
    Failed(CloudBackupFailureReason),
}

struct RestorableNamespace {
    namespace_id: String,
    master_key: MasterKey,
    passkey: Option<RestorableNamespacePasskey>,
}

#[derive(Clone)]
struct RestorableNamespacePasskey {
    credential_id: Vec<u8>,
    prf_salt: [u8; 32],
    provider_hint: Option<PasskeyProviderHint>,
    /// The wrapper the passkey opened, which activation writes back to the namespace
    opened_wrapper: DownloadedWrapper,
}

struct RestoreDownloadProgress {
    completed: u32,
    total: u32,
}

const PASSKEY_NAMESPACE_REFRESH_OFFSETS: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(7),
    Duration::from_secs(11),
    Duration::from_secs(15),
];

const PASSKEY_NAMESPACE_MATCH_GRACE_OFFSETS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(7),
    Duration::from_secs(10),
];

#[derive(Debug, Clone, Copy)]
enum RestoreProgressPhase {
    Downloading,
    Restoring,
}

fn restore_progress_flow(
    phase: RestoreProgressPhase,
    completed: u32,
    total: u32,
) -> CloudBackupRestoreFlow {
    if total == 0 {
        return CloudBackupRestoreFlow::Finding;
    }

    match phase {
        RestoreProgressPhase::Downloading => {
            CloudBackupRestoreFlow::Downloading { completed, total }
        }
        RestoreProgressPhase::Restoring => CloudBackupRestoreFlow::Restoring { completed, total },
    }
}

fn merge_namespace_matches(accumulated: &mut Vec<NamespaceMatch>, discovered: Vec<NamespaceMatch>) {
    for namespace_match in discovered {
        if let Some(existing) = accumulated
            .iter_mut()
            .find(|existing| existing.namespace_id == namespace_match.namespace_id)
        {
            *existing = namespace_match;
        } else {
            accumulated.push(namespace_match);
        }
    }
}

/// A downloaded wallet backup paired with the record id it was listed under
type DownloadedWalletRecord = (String, DownloadedWalletBackup);

/// What the apply phase found, keyed by the first namespace that produced each outcome
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestoreResolution {
    Restored { namespace_index: usize },
    OnlyDuplicates { namespace_index: usize },
    Nothing,
}

/// What applying the downloaded wallets produced locally
struct RestoreApplication {
    resolution: RestoreResolution,
    failures: RestoreFailureCategory,
}

/// The one failure category a restore can report when no wallet was restored
///
/// A run where every wallet found the keychain unreadable must keep that category: the
/// reader has to learn that unlocking the device and retrying can finish it
#[derive(Clone, Copy)]
enum RestoreFailureCategory {
    None,
    LocalKeychainUnavailable,
    Mixed,
}

impl RestoreFailureCategory {
    fn record(self, error: &CloudBackupError) -> Self {
        match (self, error) {
            (
                Self::None | Self::LocalKeychainUnavailable,
                CloudBackupError::LocalKeychainUnavailable,
            ) => Self::LocalKeychainUnavailable,
            _ => Self::Mixed,
        }
    }

    /// The error to report when every wallet in the run failed
    fn all_failed_error(self) -> CloudBackupError {
        match self {
            Self::LocalKeychainUnavailable => CloudBackupError::LocalKeychainUnavailable,
            Self::None | Self::Mixed => {
                CloudBackupError::Internal("all wallets failed to restore".into())
            }
        }
    }
}

impl RestoreResolution {
    fn restored(self, namespace_index: usize) -> Self {
        match self {
            Self::Restored { .. } => self,
            Self::OnlyDuplicates { .. } | Self::Nothing => Self::Restored { namespace_index },
        }
    }

    fn skipped_duplicate(self, namespace_index: usize) -> Self {
        match self {
            Self::Nothing => Self::OnlyDuplicates { namespace_index },
            Self::Restored { .. } | Self::OnlyDuplicates { .. } => self,
        }
    }
}

pub(crate) async fn lookup_wallet_backup(
    reader: WalletBackupReader,
    record_id: String,
) -> (String, Result<WalletBackupLookup<DownloadedWalletBackup>, CloudBackupError>) {
    let lookup = reader.lookup(&record_id).await;
    (record_id, lookup)
}

#[derive(Clone, Debug)]
pub(crate) struct RestoreOperation {
    operation_claim: CloudBackupExclusiveOperationClaim,
    supervisor: Addr<CloudBackupSupervisor>,
    /// Writes under the restore's claim, which the lane runs only once it activated a namespace
    writes: CloudBackupWriteClient,
    event_sender: Option<flume::Sender<CloudBackupRestoreEvent>>,
    cancellation: Arc<AtomicBool>,
    /// What may present the passkey requests that find the restorable backups
    authority: PasskeyRequestAuthority,
}

impl RestoreOperation {
    pub(crate) fn new(
        operation_claim: CloudBackupExclusiveOperationClaim,
        supervisor: Addr<CloudBackupSupervisor>,
        writes: CloudBackupWriteClient,
        cancellation: Arc<AtomicBool>,
        authority: PasskeyRequestAuthority,
    ) -> Self {
        Self { operation_claim, supervisor, writes, event_sender: None, cancellation, authority }
    }

    pub(crate) fn new_with_events(
        operation_claim: CloudBackupExclusiveOperationClaim,
        supervisor: Addr<CloudBackupSupervisor>,
        writes: CloudBackupWriteClient,
        event_sender: flume::Sender<CloudBackupRestoreEvent>,
        cancellation: Arc<AtomicBool>,
        authority: PasskeyRequestAuthority,
    ) -> Self {
        Self {
            operation_claim,
            supervisor,
            writes,
            event_sender: Some(event_sender),
            cancellation,
            authority,
        }
    }

    pub(crate) async fn ensure_current(&self) -> Result<(), CloudBackupError> {
        if self.cancellation_requested() {
            return Err(CloudBackupError::Cancelled);
        }

        call!(self.supervisor.ensure_restore_current(self.operation_claim))
            .await
            .map_err(|_| CloudBackupError::Cancelled)??;

        if self.cancellation_requested() {
            return Err(CloudBackupError::Cancelled);
        }

        Ok(())
    }

    fn cancellation_requested(&self) -> bool {
        self.cancellation.load(Ordering::Acquire)
    }

    pub(crate) async fn apply_status(
        &self,
        status: CloudBackupStatus,
    ) -> Result<(), CloudBackupError> {
        call!(self.supervisor.apply_restore_status(self.operation_claim, status))
            .await
            .map_err(|_| CloudBackupError::Cancelled)?
    }

    pub(crate) async fn apply_outcome(
        &self,
        outcome: CloudBackupRestoreOutcome,
    ) -> Result<(), CloudBackupError> {
        let progress = match &outcome {
            CloudBackupRestoreOutcome::ProgressReported(progress) => Some(progress.clone()),
            CloudBackupRestoreOutcome::ProgressCleared => None,
        };
        call!(self.supervisor.apply_restore_outcome(self.operation_claim, outcome))
            .await
            .map_err(|_| CloudBackupError::Cancelled)??;

        if let Some(progress) = progress {
            self.send_event_if_current(CloudBackupRestoreEvent::Progress(progress)).await;
        }

        Ok(())
    }

    pub(crate) async fn clear_enable_progress(&self) -> Result<(), CloudBackupError> {
        call!(self.supervisor.clear_restore_enable_progress(self.operation_claim))
            .await
            .map_err(|_| CloudBackupError::Cancelled)?
    }

    pub(crate) async fn send_event_if_current(&self, event: CloudBackupRestoreEvent) {
        if self.ensure_current().await.is_err() {
            return;
        }

        let Some(sender) = &self.event_sender else {
            return;
        };

        if let Err(error) = sender.send_async(event).await {
            warn!("restore_from_cloud_backup: failed to send restore event: {error}");
        }
    }

    pub(crate) async fn record_restore_without_backup(&self) -> Result<(), CloudBackupError> {
        call!(self.supervisor.record_restore_without_backup(self.operation_claim))
            .await
            .map_err(|_| CloudBackupError::Cancelled)?
    }

    pub(crate) async fn commit_restored_namespace(
        &self,
        master_key: MasterKey,
        passkey: Option<RestoredPasskeyMaterial>,
        namespace_id: String,
        state: PersistedCloudBackupState,
        wallet_ids: Vec<WalletId>,
    ) -> Result<(), CloudBackupError> {
        let commit =
            RestoredNamespaceCommit { master_key, passkey, namespace_id, state, wallet_ids };

        call!(self.supervisor.commit_restore_namespace_activation(self.operation_claim, commit))
            .await
            .map_err(|_| CloudBackupError::Cancelled)?
    }

    pub(crate) async fn restore_from_cloud_backup(
        &self,
        manager: &RustCloudBackupManager,
    ) -> Result<CloudBackupRestoreReport, CloudBackupError> {
        self.ensure_current().await?;
        manager.ensure_cloud_connectivity(BlockingCloudStep::Restore)?;
        self.clear_enable_progress().await?;
        self.apply_outcome(CloudBackupRestoreOutcome::ProgressCleared).await?;
        self.apply_status(CloudBackupStatus::Restoring).await?;
        self.send_restore_progress(CloudBackupRestoreFlow::Finding).await?;

        let cloud = CloudStorage::global_explicit_client();
        let restorable_namespaces = self.discover_restorable_namespaces(&cloud).await?;

        self.ensure_current().await?;
        let (namespace_wallets, listed_wallet_count) =
            self.list_namespace_wallets(&cloud, restorable_namespaces).await?;

        let mut report = CloudBackupRestoreReport {
            wallets_restored: 0,
            wallets_failed: 0,
            failed_wallet_errors: Vec::new(),
            labels_failed_wallet_names: Vec::new(),
            labels_failed_errors: Vec::new(),
        };
        let downloaded_wallets = self
            .download_namespace_wallets(
                &cloud,
                &namespace_wallets,
                listed_wallet_count,
                &mut report,
            )
            .await?;
        let applied =
            self.apply_downloaded_wallets(manager, &downloaded_wallets, &mut report).await?;

        if matches!(applied.resolution, RestoreResolution::Nothing) && report.wallets_failed > 0 {
            self.apply_outcome(CloudBackupRestoreOutcome::ProgressCleared).await?;
            return Err(applied.failures.all_failed_error());
        }

        let restored_status =
            self.resolve_restored_status(applied.resolution, &namespace_wallets).await?;

        self.apply_outcome(CloudBackupRestoreOutcome::ProgressCleared).await?;
        self.apply_status(restored_status).await?;

        info!("Cloud backup restore complete");
        Ok(report)
    }

    /// Lists wallet records for each matched namespace
    async fn list_namespace_wallets(
        &self,
        cloud: &CloudStorageClient,
        namespaces: Vec<RestorableNamespace>,
    ) -> Result<(Vec<(RestorableNamespace, Vec<String>)>, u32), CloudBackupError> {
        let mut namespace_wallets = Vec::with_capacity(namespaces.len());
        let mut listed_wallet_count = 0;

        for namespace in namespaces {
            self.ensure_current().await?;
            let result = log_elapsed(
                "Restore: cloud wallet listing",
                cloud.list_wallet_backups(namespace.namespace_id.clone()),
            )
            .await;
            self.ensure_current().await?;
            let wallet_record_ids = result.map_err(|error| {
                blocking_cloud_error(
                    BlockingCloudStep::Restore,
                    CloudBackupError::cloud_storage_context("list wallet backups", error),
                )
            })?;
            listed_wallet_count += wallet_record_ids.len() as u32;
            namespace_wallets.push((namespace, wallet_record_ids));
        }

        Ok((namespace_wallets, listed_wallet_count))
    }

    /// Passkey matching first, with the local master key as the fallback
    async fn discover_restorable_namespaces(
        &self,
        cloud: &CloudStorageClient,
    ) -> Result<Vec<RestorableNamespace>, CloudBackupError> {
        let passkey = PasskeyAccess::global();
        let unopened = match self.restore_via_passkey_matching(cloud, passkey).await? {
            NamespaceMatchOutcome::Matched(matches) => {
                return Ok(matches
                    .into_iter()
                    .map(|matched| RestorableNamespace {
                        namespace_id: matched.namespace_id,
                        master_key: matched.master_key,
                        passkey: Some(RestorableNamespacePasskey {
                            credential_id: matched.credential_id,
                            prf_salt: matched.prf_salt,
                            provider_hint: matched.provider_hint,
                            opened_wrapper: matched.opened_wrapper,
                        }),
                    })
                    .collect());
            }
            NamespaceMatchOutcome::UserDeclined => {
                info!("Restore: passkey discovery cancelled");
                return Err(CloudBackupError::PasskeyDiscoveryCancelled);
            }
            NamespaceMatchOutcome::Unopened(unopened) => unopened,
        };

        // the local master key may open a backup no passkey did; a backup still uploading, or a
        // cloud that couldn't be read, is waited for instead
        let error = match unopened {
            Unopened { uploading: true, .. }
            | Unopened { reason: UnopenedReason::Inconclusive, .. } => {
                return Err(offline_error_for_step(BlockingCloudStep::Restore));
            }
            Unopened { reason: UnopenedReason::UnsupportedVersions, .. } => {
                return Err(CloudBackupError::Internal(
                    "some cloud backups use a newer format, please update the app".into(),
                ));
            }
            Unopened { reason: UnopenedReason::PasskeyMismatch, .. } => {
                CloudBackupError::PasskeyMismatch
            }
            Unopened { reason: UnopenedReason::NoBackupFiles, .. } => {
                CloudBackupError::NoBackupFound
            }
            Unopened { reason: UnopenedReason::NoPasskeyOnDevice, .. } => {
                CloudBackupError::from(PasskeyError::NoCredentialFound)
            }
        };

        info!("Restore: passkey matching found no restore, trying local master key fallback");
        self.ensure_current().await?;
        let cspp = cove_cspp::Cspp::new(Keychain::global().clone());
        let fallback = try_restore_from_local_master_key(cloud, &cspp).await;
        self.ensure_current().await?;
        let (master_key, namespace_id) = fallback
            .map_err(|error| blocking_cloud_error(BlockingCloudStep::Restore, error))?
            .ok_or(error)?;

        // the local master key opens the namespace without reading its wrapper, so there is no
        // wrapper to write back when it activates
        Ok(vec![RestorableNamespace { namespace_id, master_key, passkey: None }])
    }

    /// Download every listed wallet, tagging each with the index of its namespace
    async fn download_namespace_wallets(
        &self,
        cloud: &CloudStorageClient,
        namespace_wallets: &[(RestorableNamespace, Vec<String>)],
        listed_wallet_count: u32,
        report: &mut CloudBackupRestoreReport,
    ) -> Result<Vec<(usize, DownloadedWalletRecord)>, CloudBackupError> {
        let mut downloaded_wallets = Vec::new();
        let mut download_progress =
            RestoreDownloadProgress { completed: 0, total: listed_wallet_count };

        self.send_restore_progress(restore_progress_flow(
            RestoreProgressPhase::Downloading,
            0,
            listed_wallet_count,
        ))
        .await?;

        for (namespace_index, (namespace, wallet_record_ids)) in
            namespace_wallets.iter().enumerate()
        {
            let reader = WalletBackupReader::new(
                cloud.clone(),
                namespace.namespace_id.clone(),
                Zeroizing::new(namespace.master_key.critical_data_key()),
            );

            let namespace_downloaded = self
                .download_wallets_for_restore(
                    &reader,
                    &namespace.namespace_id,
                    wallet_record_ids,
                    report,
                    &mut download_progress,
                )
                .await?;

            downloaded_wallets.extend(
                namespace_downloaded.into_iter().map(|downloaded| (namespace_index, downloaded)),
            );
        }

        Ok(downloaded_wallets)
    }

    /// Restore the downloaded wallets locally and say which namespace, if any, proved usable
    async fn apply_downloaded_wallets(
        &self,
        manager: &RustCloudBackupManager,
        downloaded_wallets: &[(usize, DownloadedWalletRecord)],
        report: &mut CloudBackupRestoreReport,
    ) -> Result<RestoreApplication, CloudBackupError> {
        let mut restore_session = manager.restore_session()?;
        let restore_total = downloaded_wallets.len() as u32;
        let mut resolution = RestoreResolution::Nothing;
        // download failures already counted here have no local category of their own
        let mut failures = match report.wallets_failed {
            0 => RestoreFailureCategory::None,
            _ => RestoreFailureCategory::Mixed,
        };

        self.send_restore_progress(restore_progress_flow(
            RestoreProgressPhase::Restoring,
            0,
            restore_total,
        ))
        .await?;

        for (index, (namespace_index, (_record_id, wallet))) in
            downloaded_wallets.iter().enumerate()
        {
            self.ensure_current().await?;
            match restore_session.restore(wallet) {
                // activation marks every local wallet dirty, so an upgraded wallet uploads too
                Ok(WalletRestoreOutcome::Restored { labels_warning, .. })
                | Ok(WalletRestoreOutcome::SecretAdded { labels_warning, .. }) => {
                    resolution = resolution.restored(*namespace_index);
                    report.wallets_restored += 1;
                    if let Some(warning) = labels_warning {
                        report.labels_failed_wallet_names.push(warning.wallet_name);
                        report
                            .labels_failed_errors
                            .push(CLOUD_BACKUP_LABELS_WARNING_MESSAGE.into());
                    }
                }
                Ok(WalletRestoreOutcome::AlreadyOnDevice { .. }) => {
                    resolution = resolution.skipped_duplicate(*namespace_index);
                }
                Err(CloudBackupError::Cancelled) => return Err(CloudBackupError::Cancelled),
                Err(error) => {
                    warn!("Failed to restore wallet backup: {error}");
                    failures = failures.record(&error);
                    report.wallets_failed += 1;
                    report.failed_wallet_errors.push(error.reader_message());
                }
            }

            self.send_restore_progress(restore_progress_flow(
                RestoreProgressPhase::Restoring,
                (index + 1) as u32,
                restore_total,
            ))
            .await?;
        }

        Ok(RestoreApplication { resolution, failures })
    }

    /// Pick the cloud backup status to end on and activate the namespace it came from
    async fn resolve_restored_status(
        &self,
        resolution: RestoreResolution,
        namespace_wallets: &[(RestorableNamespace, Vec<String>)],
    ) -> Result<CloudBackupStatus, CloudBackupError> {
        let namespace_at =
            |index: usize| namespace_wallets.get(index).map(|(namespace, _)| namespace);
        match resolution {
            RestoreResolution::Restored { namespace_index } => {
                if let Some(active) = namespace_at(namespace_index) {
                    self.activate_restored_namespace(active).await?;
                }

                Ok(CloudBackupStatus::Enabled)
            }

            RestoreResolution::OnlyDuplicates { namespace_index } => {
                let state = RustCloudBackupManager::load_persisted_state();
                if matches!(state, PersistedCloudBackupState::Disabled)
                    && let Some(active) = namespace_at(namespace_index)
                {
                    self.activate_restored_namespace(active).await?;

                    return Ok(CloudBackupStatus::Enabled);
                }

                // an unnormalized record admits no restore, so the fallback is never reached
                Ok(RustCloudBackupManager::runtime_status_for(&state).unwrap_or_else(|| {
                    CloudBackupStatus::Error(CLOUD_BACKUP_LOAD_FAILED_MESSAGE.into())
                }))
            }

            RestoreResolution::Nothing => {
                self.record_restore_without_backup().await?;

                Ok(CloudBackupStatus::Disabled)
            }
        }
    }

    async fn send_restore_progress(
        &self,
        flow: CloudBackupRestoreFlow,
    ) -> Result<(), CloudBackupError> {
        self.apply_outcome(CloudBackupRestoreOutcome::ProgressReported(flow)).await
    }

    async fn activate_restored_namespace(
        &self,
        active: &RestorableNamespace,
    ) -> Result<(), CloudBackupError> {
        self.ensure_current().await?;

        // the namespace must hold its key before activation queues the wallet uploads, so a
        // failed write-back fails the restore before anything is activated; the wallets it
        // restored stay, and a second restore activates the namespace once the write lands
        let wrapper_completion = match &active.passkey {
            Some(passkey) => Some(
                self.writes
                    .write_back_opened_wrapper(&active.namespace_id, &passkey.opened_wrapper)
                    .await
                    .map_err(|error| blocking_cloud_error(BlockingCloudStep::Restore, error))?,
            ),
            None => None,
        };

        let master_key = MasterKey::from_bytes(*active.master_key.as_bytes());
        let passkey = active.passkey.as_ref().map(RestoredPasskeyMaterial::from);
        let wallets = CloudBackupStore::global().all_wallets()?;
        let wallet_count = wallets.len() as u32;
        let enabled_state = PersistedCloudBackupState::configured_after_restore(
            cove_util::time::unix_timestamp_secs_or_zero(),
            wallet_count,
        );

        self.commit_restored_namespace(
            master_key,
            passkey,
            active.namespace_id.clone(),
            enabled_state,
            wallets.into_iter().map(|wallet| wallet.id).collect(),
        )
        .await?;

        // the wrapper is already in the cloud, so a failure here only skips its confirmation
        if let Some(completion) = wrapper_completion
            && let Err(error) = self.writes.apply_completion(completion).await
        {
            warn!("Restore: failed to record the written-back master key wrapper: {error}");
        }

        Ok(())
    }

    async fn download_wallets_for_restore(
        &self,
        reader: &WalletBackupReader,
        namespace_id: &str,
        wallet_record_ids: &[String],
        report: &mut CloudBackupRestoreReport,
        progress: &mut RestoreDownloadProgress,
    ) -> Result<Vec<(String, DownloadedWalletBackup)>, CloudBackupError> {
        self.ensure_current().await?;
        let mut downloaded_wallets = Vec::with_capacity(wallet_record_ids.len());
        let mut failed_wallet_errors = Vec::new();
        let mut lookups = stream::iter(wallet_record_ids.iter().cloned().enumerate().map(
            |(index, record_id)| {
                let reader = reader.clone();

                async move { (index, lookup_wallet_backup(reader, record_id).await) }
            },
        ))
        .buffer_unordered(CLOUD_BACKUP_IO_CONCURRENCY);

        while let Some((index, (record_id, lookup))) = lookups.next().await {
            self.ensure_current().await?;
            let record_name = format!("{namespace_id}/{record_id}");

            match lookup {
                Ok(WalletBackupLookup::Found(wallet)) => {
                    downloaded_wallets.push((index, (record_name, wallet)));
                }
                Ok(WalletBackupLookup::NotFound) => {
                    let error = CloudBackupError::NoBackupFound.reader_message();
                    warn!("Failed to download wallet backup: {error}");
                    report.wallets_failed += 1;
                    failed_wallet_errors.push((index, error));
                }
                Ok(WalletBackupLookup::UnsupportedVersion(version)) => {
                    warn!("Failed to download wallet backup: unsupported version {version}");
                    let error = CLOUD_BACKUP_COMPATIBILITY_MESSAGE.to_string();
                    report.wallets_failed += 1;
                    failed_wallet_errors.push((index, error));
                }
                Err(error) => {
                    if is_provider_wide_interruption(&error) {
                        return Err(blocking_cloud_error(BlockingCloudStep::Restore, error));
                    }
                    // the restore report keeps generic copy, so only this log keeps the cause
                    // the record name comes from a cloud filename, which a user can rename to
                    // anything, so the log leaves it out
                    warn!("Failed to download wallet backup: {error}");
                    let error = GENERIC_CLOUD_BACKUP_ERROR_MESSAGE.to_string();
                    report.wallets_failed += 1;
                    failed_wallet_errors.push((index, error));
                }
            }

            progress.completed += 1;

            self.send_restore_progress(restore_progress_flow(
                RestoreProgressPhase::Downloading,
                progress.completed,
                progress.total,
            ))
            .await?;
        }

        self.ensure_current().await?;

        // completion order must not change which duplicate wallet is restored first
        downloaded_wallets.sort_by_key(|(index, _)| *index);
        failed_wallet_errors.sort_by_key(|(index, _)| *index);
        report
            .failed_wallet_errors
            .extend(failed_wallet_errors.into_iter().map(|(_, error)| error));

        Ok(downloaded_wallets.into_iter().map(|(_, wallet)| wallet).collect())
    }

    /// Restore via passkey-based namespace matching (fresh device path)
    ///
    /// Tries the selected passkey across all downloaded namespaces, saying why when it opens
    /// none of them so the caller can try the local master key. Successful matches are
    /// non-empty, including the ones kept when the user cancels or authentication fails after an
    /// earlier match
    async fn restore_via_passkey_matching(
        &self,
        cloud: &CloudStorageClient,
        passkey: &PasskeyAccess,
    ) -> Result<NamespaceMatchOutcome, CloudBackupError> {
        let matcher = NamespacePasskeyMatcher::new(cloud, passkey, &self.authority);
        let mut session = matcher.start_session_with_cancellation(self.cancellation.clone());
        let started_at = Instant::now();
        let mut first_match_at = None;
        let mut no_match_refresh_index = 0;
        let mut grace_refresh_index = 0;
        let mut refresh_index = 0;
        let mut accumulated_matches = Vec::new();

        loop {
            self.ensure_current().await?;

            let namespace_result =
                log_elapsed("Restore: cloud namespace listing", cloud.list_namespaces()).await;
            self.ensure_current().await?;

            let mut namespaces = match namespace_result {
                Ok(namespaces) => namespaces,
                Err(error) if is_connectivity_related_issue(&error) => {
                    warn!(
                        "Restore: cloud namespace refresh failed refresh_index={refresh_index}: {error}"
                    );
                    session.note_namespace_discovery_failure();
                    Vec::new()
                }
                Err(error) => {
                    return Err(blocking_cloud_error(
                        BlockingCloudStep::Restore,
                        CloudBackupError::cloud_storage_context(
                            "list cloud backup namespaces",
                            error,
                        ),
                    ));
                }
            };
            namespaces.sort();
            namespaces.dedup();

            info!(
                "Restore: passkey candidate refresh refresh_index={refresh_index} namespace_count={}",
                namespaces.len()
            );
            let match_result = session.match_snapshot(&namespaces).await;
            self.ensure_current().await?;
            let match_result = match_result?;

            match match_result {
                NamespaceMatchSnapshotOutcome::Matched(matches) => {
                    info!("Restore: matched {} namespace(s)", matches.len());
                    merge_namespace_matches(&mut accumulated_matches, matches);
                    first_match_at.get_or_insert_with(Instant::now);
                }
                NamespaceMatchSnapshotOutcome::UserDeclined => {
                    if accumulated_matches.is_empty() {
                        return Ok(NamespaceMatchOutcome::UserDeclined);
                    }

                    return Ok(NamespaceMatchOutcome::Matched(accumulated_matches));
                }
                NamespaceMatchSnapshotOutcome::Cancelled(matches) => {
                    merge_namespace_matches(&mut accumulated_matches, matches);
                    return Ok(NamespaceMatchOutcome::Matched(accumulated_matches));
                }
                NamespaceMatchSnapshotOutcome::OperationCancelled => {
                    return Err(CloudBackupError::Cancelled);
                }
                NamespaceMatchSnapshotOutcome::AuthenticationFailed { matches, error } => {
                    merge_namespace_matches(&mut accumulated_matches, matches);

                    // a device with no passkey for the backup may still hold its local master key
                    if accumulated_matches.is_empty()
                        && matches!(error, PasskeyError::NoCredentialFound)
                    {
                        return Ok(NamespaceMatchOutcome::Unopened(Unopened {
                            reason: UnopenedReason::NoPasskeyOnDevice,
                            uploading: false,
                        }));
                    }

                    return NamespaceMatchSnapshotOutcome::authentication_failure_result(
                        accumulated_matches,
                        error,
                    )
                    .map(NamespaceMatchOutcome::Matched);
                }
                NamespaceMatchSnapshotOutcome::Continue => {}
            }

            let next_refresh_at = if let Some(first_match_at) = first_match_at {
                let Some(refresh_offset) =
                    PASSKEY_NAMESPACE_MATCH_GRACE_OFFSETS.get(grace_refresh_index)
                else {
                    return Ok(NamespaceMatchOutcome::Matched(accumulated_matches));
                };
                grace_refresh_index += 1;

                // keep scanning through the anchored 10-second grace window so another matching namespace can appear
                // then restore without waiting longer
                first_match_at + *refresh_offset
            } else {
                let Some(refresh_offset) =
                    PASSKEY_NAMESPACE_REFRESH_OFFSETS.get(no_match_refresh_index)
                else {
                    break;
                };
                no_match_refresh_index += 1;

                started_at + *refresh_offset
            };

            tokio::time::sleep_until(next_refresh_at).await;
            self.ensure_current().await?;
            refresh_index += 1;
        }

        Ok(session.finish())
    }
}

pub(crate) struct RestoredPasskeyMaterial {
    pub(crate) credential_id: Vec<u8>,
    pub(crate) prf_salt: [u8; 32],
    /// Where the passkey was created, from the wrapper it opened, saved with the credential
    pub(crate) provider_hint: Option<PasskeyProviderHint>,
}

pub(crate) struct RestoredNamespaceCommit {
    pub(crate) master_key: MasterKey,
    pub(crate) passkey: Option<RestoredPasskeyMaterial>,
    pub(crate) namespace_id: String,
    pub(crate) state: PersistedCloudBackupState,
    pub(crate) wallet_ids: Vec<WalletId>,
}

impl From<&RestorableNamespacePasskey> for RestoredPasskeyMaterial {
    fn from(passkey: &RestorableNamespacePasskey) -> Self {
        Self {
            credential_id: passkey.credential_id.clone(),
            prf_salt: passkey.prf_salt,
            provider_hint: passkey.provider_hint.clone(),
        }
    }
}

impl std::fmt::Debug for RestoredPasskeyMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RestoredPasskeyMaterial")
            .field("credential_id", &format_args!("<redacted len={}>", self.credential_id.len()))
            .field("prf_salt", &"<redacted>")
            .field("provider_hint", &self.provider_hint)
            .finish()
    }
}

/// Saves restored keychain entries, rolling back to `snapshot` if any save fails
///
/// The caller captures `snapshot` before this call so it can also roll back
/// later steps of the same restore commit
pub(crate) fn save_restore_keychain_entries(
    snapshot: &RestoreActivationKeychainSnapshot,
    master_key: MasterKey,
    passkey: Option<RestoredPasskeyMaterial>,
    namespace_id: String,
) -> Result<(), CloudBackupError> {
    let keychain = Keychain::global();
    let cloud_keychain = CloudBackupKeychain::new(keychain.clone());
    let cspp = cove_cspp::Cspp::new(keychain.clone());

    // the master key is saved only after the metadata save succeeds
    let saved = match passkey {
        Some(passkey) => cloud_keychain
            .save_passkey_namespace_and_hint(
                &passkey.credential_id,
                passkey.prf_salt,
                &namespace_id,
                passkey.provider_hint.as_ref(),
            )
            .map_err(|error| CloudBackupError::internal_context("save cspp credentials", error)),
        None => cloud_keychain
            .save_namespace_id(&namespace_id)
            .map_err(|error| CloudBackupError::internal_context("save namespace_id", error)),
    }
    .and_then(|()| {
        cspp.save_master_key(&master_key)
            .map_err(|error| CloudBackupError::internal_context("save master key", error))
    });

    saved.map_err(|error| rollback_restore_activation_keychain(snapshot, error))
}

pub(crate) fn rollback_restore_activation_keychain(
    snapshot: &RestoreActivationKeychainSnapshot,
    original: CloudBackupError,
) -> CloudBackupError {
    match CloudBackupKeychain::global().restore_activation_snapshot(snapshot) {
        Ok(()) => original,
        Err(rollback) => {
            CloudBackupError::Internal(format!("{original}; rollback failed: {rollback}").into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::database::cloud_backup::{
        PersistedCloudBackupStatus, PersistedCloudBlobState, restore_activation,
    };
    use crate::manager::cloud_backup_manager::CloudBackupLifecycle;
    use crate::manager::cloud_backup_manager::keychain::{
        CSPP_CREDENTIAL_ID_KEY, CSPP_NAMESPACE_ID_KEY, CSPP_PRF_SALT_KEY,
    };
    use crate::manager::cloud_backup_manager::ops::test_support::{
        async_test_lock, encrypted_wallet_backup_bytes, ensure_cloud_backup_test_tokio_runtime,
        new_restore_operation_for_test, persist_dirty_blob_state, persist_xpub_wallets,
        reset_cloud_backup_test_state, sample_xpub, test_globals, test_lock,
        xpub_only_wallet_metadata,
    };
    use crate::test_support::loaded_host_wait;
    use cove_tokio::FutureTimeoutExt as _;

    #[tokio::test(flavor = "current_thread")]
    async fn restore_downloads_refill_slots_before_the_first_file_finishes_and_keep_order() {
        let _guard = async_test_lock().lock().await;
        let globals = test_globals();
        ensure_cloud_backup_test_tokio_runtime();
        let manager = crate::manager::cloud_backup_manager::initialize_cloud_backup_manager();
        reset_cloud_backup_test_state(&manager, globals);

        let master_key = MasterKey::generate();
        let namespace = master_key.namespace_id();
        let mut record_ids = Vec::new();
        let mut gates = Vec::new();
        for _ in 0..CLOUD_BACKUP_IO_CONCURRENCY + 2 {
            let metadata = xpub_only_wallet_metadata();
            Keychain::global()
                .save_wallet_xpub(&metadata.id, sample_xpub(&metadata).parse().unwrap())
                .unwrap();

            let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
            globals.cloud.set_wallet_backup(
                namespace.clone(),
                record_id.clone(),
                encrypted_wallet_backup_bytes(&metadata, &master_key, "revision", 1).await,
            );

            gates.push(globals.cloud.gate_wallet_backup_download_after_successes(
                namespace.clone(),
                record_id.clone(),
                0,
            ));

            record_ids.push(record_id);
        }

        let reader = WalletBackupReader::new(
            CloudStorage::global_explicit_client(),
            namespace.clone(),
            Zeroizing::new(master_key.critical_data_key()),
        );
        let operation = new_restore_operation_for_test(&manager).await;
        let mut report = CloudBackupRestoreReport {
            wallets_restored: 0,
            wallets_failed: 0,
            failed_wallet_errors: Vec::new(),
            labels_failed_wallet_names: Vec::new(),
            labels_failed_errors: Vec::new(),
        };
        let mut progress = RestoreDownloadProgress { completed: 0, total: record_ids.len() as u32 };
        let download = operation.download_wallets_for_restore(
            &reader,
            &namespace,
            &record_ids,
            &mut report,
            &mut progress,
        );
        let release_downloads = async {
            for gate in &gates[..CLOUD_BACKUP_IO_CONCURRENCY] {
                gate.wait_until_blocked().await;
            }

            assert_eq!(
                globals.cloud.wallet_backup_download_attempt_count(),
                CLOUD_BACKUP_IO_CONCURRENCY
            );

            gates[1].release();
            gates[CLOUD_BACKUP_IO_CONCURRENCY].wait_until_blocked().await;
            assert_eq!(
                globals.cloud.wallet_backup_download_attempt_count(),
                CLOUD_BACKUP_IO_CONCURRENCY + 1
            );

            gates[CLOUD_BACKUP_IO_CONCURRENCY].release();
            gates[CLOUD_BACKUP_IO_CONCURRENCY + 1].wait_until_blocked().await;

            for gate in &gates {
                gate.release();
            }
        };

        // the gates and attempt counts prove the order, so this bound only has to outlast load
        let (downloaded, ()) = async { tokio::join!(download, release_downloads) }
            .with_timeout(loaded_host_wait(Duration::from_secs(5)))
            .await
            .expect("later downloads must start while the first file is blocked");
        let downloaded = downloaded.unwrap();

        assert_eq!(
            downloaded.iter().map(|(record_name, _)| record_name.clone()).collect::<Vec<_>>(),
            record_ids
                .iter()
                .map(|record_id| format!("{namespace}/{record_id}"))
                .collect::<Vec<_>>()
        );
        assert_eq!(progress.completed, record_ids.len() as u32);
        assert_eq!(report.wallets_failed, 0);
    }

    #[test]
    fn restore_keychain_save_rolls_back_metadata_when_master_key_save_fails() {
        let _guard = test_lock().lock();
        let globals = test_globals();
        globals.reset();
        globals.keychain.fail_save_at(4);

        let result = save_restore_keychain_entries(
            &CloudBackupKeychain::global().capture_restore_activation_snapshot().unwrap(),
            cove_cspp::master_key::MasterKey::generate(),
            Some(RestoredPasskeyMaterial {
                credential_id: vec![1, 2, 3],
                prf_salt: [4; 32],
                provider_hint: None,
            }),
            "namespace-id".into(),
        );

        assert!(result.is_err());
        assert!(globals.keychain.get_entry(CSPP_CREDENTIAL_ID_KEY).is_none());
        assert!(globals.keychain.get_entry(CSPP_PRF_SALT_KEY).is_none());
        assert!(globals.keychain.get_entry(CSPP_NAMESPACE_ID_KEY).is_none());
    }

    #[test]
    fn restore_keychain_save_rolls_back_when_passkey_metadata_save_fails() {
        let _guard = test_lock().lock();
        let globals = test_globals();
        globals.reset();
        let previous_master = cove_cspp::master_key::MasterKey::generate();
        let cspp = cove_cspp::Cspp::new(Keychain::global().clone());
        cspp.save_master_key(&previous_master).unwrap();
        CloudBackupKeychain::global()
            .save_passkey_and_namespace(&[9, 8, 7], [6; 32], "old-namespace")
            .unwrap();
        globals.keychain.fail_save_at(1);

        let result = save_restore_keychain_entries(
            &CloudBackupKeychain::global().capture_restore_activation_snapshot().unwrap(),
            cove_cspp::master_key::MasterKey::generate(),
            Some(RestoredPasskeyMaterial {
                credential_id: vec![1, 2, 3],
                prf_salt: [4; 32],
                provider_hint: None,
            }),
            "namespace-id".into(),
        );

        assert!(result.is_err());
        assert_eq!(
            cspp.load_master_key_from_store().unwrap().as_ref().map(MasterKey::as_bytes),
            Some(previous_master.as_bytes())
        );
        assert_eq!(globals.keychain.get_entry(CSPP_CREDENTIAL_ID_KEY).as_deref(), Some("090807"));
        assert_eq!(globals.keychain.get_entry(CSPP_PRF_SALT_KEY), Some(hex::encode([6; 32])));
        assert_eq!(
            globals.keychain.get_entry(CSPP_NAMESPACE_ID_KEY).as_deref(),
            Some("old-namespace")
        );
    }

    #[test]
    fn restore_keychain_save_rolls_back_when_namespace_metadata_save_fails() {
        let _guard = test_lock().lock();
        let globals = test_globals();
        globals.reset();
        let previous_master = cove_cspp::master_key::MasterKey::generate();
        let cspp = cove_cspp::Cspp::new(Keychain::global().clone());
        cspp.save_master_key(&previous_master).unwrap();
        CloudBackupKeychain::global()
            .save_passkey_and_namespace(&[9, 8, 7], [6; 32], "old-namespace")
            .unwrap();
        globals.keychain.fail_save_at(1);

        let result = save_restore_keychain_entries(
            &CloudBackupKeychain::global().capture_restore_activation_snapshot().unwrap(),
            cove_cspp::master_key::MasterKey::generate(),
            None,
            "namespace-id".into(),
        );

        assert!(result.is_err());
        assert_eq!(
            cspp.load_master_key_from_store().unwrap().as_ref().map(MasterKey::as_bytes),
            Some(previous_master.as_bytes())
        );
        assert_eq!(globals.keychain.get_entry(CSPP_CREDENTIAL_ID_KEY).as_deref(), Some("090807"));
        assert_eq!(globals.keychain.get_entry(CSPP_PRF_SALT_KEY), Some(hex::encode([6; 32])));
        assert_eq!(
            globals.keychain.get_entry(CSPP_NAMESPACE_ID_KEY).as_deref(),
            Some("old-namespace")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn restore_namespace_commit_stays_consistent_if_cancelled_after_keychain_save() {
        let _guard = async_test_lock().lock().await;
        let globals = test_globals();
        ensure_cloud_backup_test_tokio_runtime();
        let manager = crate::manager::cloud_backup_manager::initialize_cloud_backup_manager();
        reset_cloud_backup_test_state(&manager, globals);

        let first_wallet = xpub_only_wallet_metadata();
        let second_wallet = xpub_only_wallet_metadata();
        persist_xpub_wallets(vec![first_wallet.clone(), second_wallet.clone()]);
        CloudBackupKeychain::global().save_namespace_id("previous-namespace").unwrap();
        Database::global().cloud_backup_state.set(&PersistedCloudBackupState::default()).unwrap();

        let master_key = MasterKey::generate();
        let namespace_id = master_key.namespace_id();
        let active = RestorableNamespace {
            namespace_id: namespace_id.clone(),
            master_key,
            passkey: Some(RestorableNamespacePasskey {
                credential_id: vec![1, 2, 3],
                prf_salt: [4; 32],
                provider_hint: None,
                opened_wrapper: DownloadedWrapper::new(b"{}".to_vec()),
            }),
        };

        let operation = new_restore_operation_for_test(&manager).await;
        let cancellation = operation.cancellation.clone();
        globals.keychain.set_after_save(move |key| {
            if key == CSPP_NAMESPACE_ID_KEY {
                cancellation.store(true, Ordering::Release);
            }
        });

        operation.activate_restored_namespace(&active).await.unwrap();

        assert_eq!(
            globals.keychain.get_entry(CSPP_NAMESPACE_ID_KEY).as_deref(),
            Some(namespace_id.as_str())
        );
        assert_eq!(
            Database::global().cloud_backup_state.get().unwrap().status(),
            PersistedCloudBackupStatus::Enabled
        );
        assert_eq!(manager.current_status(), CloudBackupStatus::Restoring);
        assert!(matches!(manager.model_state().lifecycle, CloudBackupLifecycle::Configured(_)));
        assert_eq!(
            dirty_restore_wallet_ids(),
            sorted_wallet_ids(&[first_wallet.id.clone(), second_wallet.id.clone()])
        );
        assert!(operation.cancellation.load(Ordering::Acquire));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn restore_namespace_commit_rolls_back_keychain_if_configured_state_persist_fails() {
        let _guard = async_test_lock().lock().await;
        let globals = test_globals();
        ensure_cloud_backup_test_tokio_runtime();
        let manager = crate::manager::cloud_backup_manager::initialize_cloud_backup_manager();
        reset_cloud_backup_test_state(&manager, globals);

        let previous = seed_previous_restore_activation();
        let first_wallet = xpub_only_wallet_metadata();
        let second_wallet = xpub_only_wallet_metadata();
        persist_xpub_wallets(vec![first_wallet, second_wallet]);
        restore_activation::test_support::fail_next_configured_state_write();

        let error = activate_new_restore_namespace(&manager).await.unwrap_err();

        assert!(
            error.to_string().contains("injected restored namespace configured-state failure"),
            "{error}"
        );
        assert_previous_restore_activation_preserved(globals, &manager, &previous);
        assert!(dirty_restore_wallet_ids().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn restore_namespace_commit_rolls_back_if_dirty_wallet_persist_fails_after_prefix() {
        let _guard = async_test_lock().lock().await;
        let globals = test_globals();
        ensure_cloud_backup_test_tokio_runtime();
        let manager = crate::manager::cloud_backup_manager::initialize_cloud_backup_manager();
        reset_cloud_backup_test_state(&manager, globals);

        let previous = seed_previous_restore_activation();
        let leftover = xpub_only_wallet_metadata();
        persist_dirty_blob_state(leftover.id.clone());
        let first_wallet = xpub_only_wallet_metadata();
        let second_wallet = xpub_only_wallet_metadata();
        persist_xpub_wallets(vec![first_wallet.clone(), second_wallet.clone()]);
        restore_activation::test_support::fail_dirty_wallet_write_at(1);

        let error = activate_new_restore_namespace(&manager).await.unwrap_err();
        let dirty_wallet_ids = dirty_restore_wallet_ids();

        assert!(
            error.to_string().contains("injected restored namespace dirty-wallet failure"),
            "{error}"
        );
        assert_previous_restore_activation_preserved(globals, &manager, &previous);
        assert_eq!(dirty_wallet_ids, vec![leftover.id.clone()]);
        assert!(!dirty_wallet_ids.contains(&first_wallet.id));
        assert!(!dirty_wallet_ids.contains(&second_wallet.id));
        assert_eq!(
            Database::global()
                .cloud_blob_sync_states
                .get(&cove_cspp::backup_data::wallet_record_id(leftover.id.as_ref()))
                .unwrap()
                .unwrap()
                .namespace_id,
            previous.namespace_id
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn restore_namespace_commit_preserves_persist_error_if_keychain_rollback_fails() {
        let _guard = async_test_lock().lock().await;
        let globals = test_globals();
        ensure_cloud_backup_test_tokio_runtime();
        let manager = crate::manager::cloud_backup_manager::initialize_cloud_backup_manager();
        reset_cloud_backup_test_state(&manager, globals);

        Database::global().cloud_backup_state.set(&PersistedCloudBackupState::default()).unwrap();
        restore_activation::test_support::fail_next_configured_state_write();
        globals.keychain.fail_delete_at(1);

        let error = activate_new_restore_namespace(&manager).await.unwrap_err();
        let message = error.to_string();

        assert!(
            message.contains("injected restored namespace configured-state failure"),
            "{message}"
        );
        assert!(message.contains("rollback failed"), "{message}");
        assert_eq!(
            Database::global().cloud_backup_state.get().unwrap().status(),
            PersistedCloudBackupStatus::Disabled
        );
        assert_eq!(manager.current_status(), CloudBackupStatus::Restoring);
        assert!(matches!(manager.model_state().lifecycle, CloudBackupLifecycle::Restoring(_)));
        assert!(dirty_restore_wallet_ids().is_empty());
    }

    struct PreviousRestoreActivation {
        master_key: MasterKey,
        namespace_id: String,
    }

    fn seed_previous_restore_activation() -> PreviousRestoreActivation {
        let master_key = MasterKey::generate();
        let cspp = cove_cspp::Cspp::new(Keychain::global().clone());
        cspp.save_master_key(&master_key).unwrap();
        CloudBackupKeychain::global()
            .save_passkey_and_namespace(&[9, 8, 7], [6; 32], "previous-namespace")
            .unwrap();
        Database::global().cloud_backup_state.set(&PersistedCloudBackupState::default()).unwrap();

        PreviousRestoreActivation { master_key, namespace_id: "previous-namespace".into() }
    }

    fn assert_previous_restore_activation_preserved(
        globals: &crate::manager::cloud_backup_manager::ops::test_support::TestGlobals,
        manager: &RustCloudBackupManager,
        previous: &PreviousRestoreActivation,
    ) {
        let cspp = cove_cspp::Cspp::new(Keychain::global().clone());
        assert_eq!(
            cspp.load_master_key_from_store().unwrap().as_ref().map(MasterKey::as_bytes),
            Some(previous.master_key.as_bytes())
        );
        assert_eq!(
            globals.keychain.get_entry(CSPP_NAMESPACE_ID_KEY).as_deref(),
            Some(previous.namespace_id.as_str())
        );
        assert_eq!(globals.keychain.get_entry(CSPP_CREDENTIAL_ID_KEY).as_deref(), Some("090807"));
        assert_eq!(
            Database::global().cloud_backup_state.get().unwrap().status(),
            PersistedCloudBackupStatus::Disabled
        );
        assert_eq!(manager.current_status(), CloudBackupStatus::Restoring);
        assert!(matches!(manager.model_state().lifecycle, CloudBackupLifecycle::Restoring(_)));
    }

    async fn activate_new_restore_namespace(
        manager: &RustCloudBackupManager,
    ) -> Result<(), CloudBackupError> {
        let master_key = MasterKey::generate();
        let active = RestorableNamespace {
            namespace_id: master_key.namespace_id(),
            master_key,
            passkey: Some(RestorableNamespacePasskey {
                credential_id: vec![1, 2, 3],
                prf_salt: [4; 32],
                provider_hint: None,
                opened_wrapper: DownloadedWrapper::new(b"{}".to_vec()),
            }),
        };
        let operation = new_restore_operation_for_test(manager).await;
        operation.activate_restored_namespace(&active).await
    }

    fn dirty_restore_wallet_ids() -> Vec<WalletId> {
        let mut wallet_ids = Database::global()
            .cloud_blob_sync_states
            .list()
            .unwrap()
            .into_iter()
            .filter_map(|state| match state.state {
                PersistedCloudBlobState::Dirty(_) => state.wallet_id().cloned(),
                _ => None,
            })
            .collect::<Vec<_>>();
        wallet_ids.sort();
        wallet_ids
    }

    fn sorted_wallet_ids(wallet_ids: &[WalletId]) -> Vec<WalletId> {
        let mut wallet_ids = wallet_ids.to_vec();
        wallet_ids.sort();
        wallet_ids
    }

    #[test]
    fn namespace_match_merge_preserves_first_seen_order_and_replaces_revisions_in_place() {
        let namespace_match = |namespace_id: &str, prf_salt: [u8; 32]| NamespaceMatch {
            namespace_id: namespace_id.into(),
            master_key: MasterKey::generate(),
            prf_salt,
            credential_id: vec![1, 2, 3],
            provider_hint: None,
            opened_wrapper: DownloadedWrapper::new(b"{}".to_vec()),
        };
        let mut accumulated =
            vec![namespace_match("first", [1; 32]), namespace_match("second", [2; 32])];

        merge_namespace_matches(
            &mut accumulated,
            vec![namespace_match("second", [9; 32]), namespace_match("third", [3; 32])],
        );

        assert_eq!(
            accumulated
                .iter()
                .map(|namespace_match| namespace_match.namespace_id.as_str())
                .collect::<Vec<_>>(),
            vec!["first", "second", "third"]
        );
        assert_eq!(accumulated[1].prf_salt, [9; 32]);
    }
}
