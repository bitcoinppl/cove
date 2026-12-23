use std::collections::HashSet;

use crate::database::Database;
use crate::database::cloud_backup::{
    CloudBackupRecordKey, CloudBlobDirtyState, CloudBlobUploadingState, PersistedCloudBlobState,
    PersistedCloudBlobSyncState,
};
use crate::wallet::metadata::WalletMetadata;
use cove_cspp::backup_data::remote_payload::RemotePayloadMetadata;
use cove_cspp::backup_data::wallet_record_id;
use cove_cspp::wallet_crypto;
use cove_device::cloud_storage::{CloudStorage, CloudStorageClient, CloudStorageError};
use cove_device::keychain::Keychain;
use tracing::{info, warn};
use zeroize::Zeroizing;

use super::{
    BackupSecret, PasskeyRequestAuthority, PreparedWalletBackup, UPLOAD_WALLET_RECOVERY_MESSAGE,
    WalletBackupLookup, WalletBackupReader, prepare_wallet_backup,
};
use crate::manager::cloud_backup_manager::actors::{
    CloudBackupUploadedWallet, CloudBackupWalletCountRefresh, CloudBackupWriteClient,
    CloudBackupWriteCompletion, Decision, WalletUploadOutcome,
};
use crate::manager::cloud_backup_manager::ops::load_master_key_for_cloud_action;
use crate::manager::cloud_backup_manager::{
    CloudBackupError, CloudBackupStore, CloudStorageIssue, RustCloudBackupManager,
    is_connectivity_related_issue,
};

const STALE_UPLOADING_RETRY_THRESHOLD_SECS: u64 = 60;

/// One encrypted wallet record for the write lane, and the kind of secret it carries
///
/// It is built only by encrypting a prepared entry, so what it says it carries can't disagree
/// with what it uploads
pub(crate) struct WalletUpload {
    record_id: String,
    data: Vec<u8>,
    secret: UploadSecret,
}

/// What an upload carries; one without key material keeps the key that reads the record it
/// would replace
enum UploadSecret {
    Held,
    WatchOnly { critical_key: Zeroizing<[u8; 32]> },
}

impl std::fmt::Debug for WalletUpload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let secret = match self.secret {
            UploadSecret::Held => BackupSecret::Held,
            UploadSecret::WatchOnly { .. } => BackupSecret::WatchOnly,
        };

        f.debug_struct("WalletUpload")
            .field("record_id", &self.record_id)
            .field("bytes", &self.data.len())
            .field("secret", &secret)
            .finish()
    }
}

impl WalletUpload {
    pub(crate) fn encrypt(
        prepared: &PreparedWalletBackup,
        namespace: &str,
        critical_key: &[u8; 32],
    ) -> Result<Self, CloudBackupError> {
        let remote_metadata = RemotePayloadMetadata::wallet(
            namespace,
            &prepared.record_id,
            prepared.entry.wallet_id.as_str(),
            prepared.entry.updated_at,
        );
        let encrypted = wallet_crypto::encrypt_wallet_entry_with_remote_metadata(
            &prepared.entry,
            critical_key,
            remote_metadata,
        )
        .map_err(CloudBackupError::crypto)?;

        let data = serde_json::to_vec(&encrypted).map_err(CloudBackupError::internal)?;
        let secret = match BackupSecret::from(&prepared.entry.secret) {
            BackupSecret::Held => UploadSecret::Held,
            BackupSecret::WatchOnly => {
                UploadSecret::WatchOnly { critical_key: Zeroizing::new(*critical_key) }
            }
        };

        Ok(Self { record_id: prepared.record_id.clone(), data, secret })
    }

    /// Whether writing this record would replace key material the cloud record holds
    ///
    /// Only an upload without key material reads the record. One whose version this build can't
    /// read counts as holding key material, and one that doesn't decrypt or parse fails the
    /// upload, since replacing it unchecked could drop the last copy of a key
    pub(crate) async fn drops_key_material(
        &self,
        cloud: &CloudStorageClient,
        namespace: &str,
    ) -> Result<bool, CloudBackupError> {
        let UploadSecret::WatchOnly { critical_key } = &self.secret else {
            return Ok(false);
        };

        let reader = WalletBackupReader::with_critical_key(
            cloud.clone(),
            namespace.to_owned(),
            critical_key.clone(),
        );

        let replaced = match reader.summary_if_present(&self.record_id).await? {
            WalletBackupLookup::NotFound => return Ok(false),
            WalletBackupLookup::Found(summary) => summary.secret,
            WalletBackupLookup::UnsupportedVersion(version) => {
                warn!("Cloud backup upload found wallet backup version {version} in its place");
                BackupSecret::Held
            }
        };

        Ok(!BackupSecret::WatchOnly.may_replace(replaced))
    }

    pub(crate) fn into_parts(self) -> (String, Vec<u8>) {
        (self.record_id, self.data)
    }
}

#[cfg(test)]
mod test_support {
    use super::{UploadSecret, WalletUpload};

    impl WalletUpload {
        /// Raw bytes for lane tests that check ordering, not what the record holds; it claims
        /// key material, so the lane never reads the record it replaces
        pub(crate) fn opaque_for_test(record_id: impl Into<String>, data: Vec<u8>) -> Self {
            Self { record_id: record_id.into(), data, secret: UploadSecret::Held }
        }
    }
}

struct PreparedDirtyWalletUpload {
    prepared: PreparedWalletBackup,
    upload: WalletUpload,
}

struct PreparedCloudWalletUpload {
    prepared: PreparedWalletBackup,
    upload: WalletUpload,
}

struct CloudWalletUploadBatch {
    cloud: CloudStorageClient,
    namespace: String,
    previous_count: u32,
    existing_cloud_record_ids: Option<HashSet<String>>,
    existing_sync_state_record_ids: Option<HashSet<String>>,
}

impl CloudWalletUploadBatch {
    fn count_refresh(&self, uploaded_record_ids: &[String]) -> CloudBackupWalletCountRefresh {
        let uploaded_record_ids =
            uploaded_record_ids.iter().map(String::as_str).collect::<HashSet<_>>();

        let estimated_wallet_count =
            self.existing_cloud_record_ids.as_ref().map(|existing_record_ids| {
                let new_record_count = uploaded_record_ids
                    .iter()
                    .filter(|&&record_id| !existing_record_ids.contains(record_id))
                    .count() as u32;

                existing_record_ids.len() as u32 + new_record_count
            });

        let sync_state_estimated_wallet_count =
            self.existing_sync_state_record_ids.as_ref().map(|existing_record_ids| {
                let new_record_count = uploaded_record_ids
                    .iter()
                    .filter(|&&record_id| !existing_record_ids.contains(record_id))
                    .count() as u32;

                self.previous_count + new_record_count
            });

        CloudBackupWalletCountRefresh::new(
            self.previous_count,
            estimated_wallet_count,
            sync_state_estimated_wallet_count,
        )
    }
}

#[derive(Debug)]
pub(crate) struct CloudBackupWalletBatchUploadError {
    uploaded_wallets: Vec<CloudBackupUploadedWallet>,
    source: CloudBackupError,
}

impl CloudBackupWalletBatchUploadError {
    fn new(uploaded_wallets: Vec<CloudBackupUploadedWallet>, source: CloudBackupError) -> Self {
        Self { uploaded_wallets, source }
    }

    pub(crate) fn into_parts(self) -> (Vec<CloudBackupUploadedWallet>, CloudBackupError) {
        (self.uploaded_wallets, self.source)
    }
}

struct DirtyWalletUploadPreparationError {
    revision_hash: Option<String>,
    source: CloudBackupError,
}

impl DirtyWalletUploadPreparationError {
    fn new(source: CloudBackupError, revision_hash: Option<String>) -> Self {
        Self { revision_hash, source }
    }

    fn without_revision_hash(source: CloudBackupError) -> Self {
        Self::new(source, None)
    }
}

impl RustCloudBackupManager {
    /// Upload wallets to cloud and update local cache, returning the records actually written
    ///
    /// A wallet whose cloud copy holds key material it lacks keeps that copy and is left out of
    /// the result, so a caller never counts a record it did not write as replaced
    ///
    /// `writes` decides when the lane runs these uploads: a background client's generation
    /// must be read before this reads the namespace, and an operation's client runs them only
    /// while that operation does
    pub(crate) async fn do_backup_wallets(
        &self,
        writes: &CloudBackupWriteClient,
        wallets: &[crate::wallet::metadata::WalletMetadata],
    ) -> Result<Vec<CloudBackupUploadedWallet>, CloudBackupError> {
        if wallets.is_empty() {
            return Ok(Vec::new());
        }

        let namespace = self.current_namespace_id()?;
        let db = Database::global();
        let cspp = cove_cspp::Cspp::new(Keychain::global().clone());
        let master_key = load_master_key_for_cloud_action(&cspp, &namespace, || {
            self.recover_local_master_key_from_cloud_without_discovery(
                writes,
                &namespace,
                UPLOAD_WALLET_RECOVERY_MESSAGE,
                PasskeyRequestAuthority::Silent,
            )
        })
        .await?;

        let critical_key = Zeroizing::new(master_key.critical_data_key());
        let cloud = CloudStorage::global_explicit_client();
        // each read only refines the wallet count, so a failure falls back instead of failing
        // the upload, and the log keeps the cause of a wrong count
        let existing_cloud_record_ids = cloud
            .list_wallet_backups(namespace.clone())
            .await
            .inspect_err(|error| {
                warn!("Wallet upload: failed to list cloud wallet backups: {error}")
            })
            .ok()
            .map(|record_ids| record_ids.into_iter().collect::<HashSet<_>>());

        let existing_sync_state_record_ids = db
            .cloud_blob_sync_states
            .list()
            .inspect_err(|error| {
                warn!("Wallet upload: failed to read cloud blob sync states: {error}")
            })
            .ok()
            .map(|states| {
                states
                    .into_iter()
                    .map(|state| state.record_id().to_string())
                    .collect::<HashSet<_>>()
            });

        let previous_count = db
            .cloud_backup_state
            .get()
            .inspect_err(|error| warn!("Wallet upload: failed to read cloud backup state: {error}"))
            .ok()
            .and_then(|state| state.wallet_count())
            .unwrap_or(0);

        let batch = CloudWalletUploadBatch {
            cloud,
            namespace,
            previous_count,
            existing_cloud_record_ids,
            existing_sync_state_record_ids,
        };
        let mut uploaded_record_ids = Vec::with_capacity(wallets.len());
        let mut uploaded_wallets = Vec::with_capacity(wallets.len());

        for (index, metadata) in wallets.iter().enumerate() {
            info!("Backup: uploading wallet {}/{}", index + 1, wallets.len());
            let prepared_upload = match prepare_cloud_wallet_upload(
                metadata,
                &batch.namespace,
                &critical_key,
            )
            .await
            {
                Ok(prepared_upload) => prepared_upload,
                Err(error) => {
                    return self
                        .finish_partial_cloud_wallet_upload_batch(
                            writes,
                            batch,
                            uploaded_wallets,
                            uploaded_record_ids,
                            error,
                        )
                        .await;
                }
            };

            let PreparedCloudWalletUpload { prepared, upload } = prepared_upload;
            let outcome = writes
                .upload_wallet_backup(batch.cloud.clone(), batch.namespace.clone(), upload)
                .await;

            match outcome {
                Ok(WalletUploadOutcome::Uploaded) => {}

                // the cloud copy stays as it is and the rest of the batch still uploads
                Ok(WalletUploadOutcome::KeptKeyMaterial) => {
                    info!("Backup: wallet {}/{} kept its cloud copy", index + 1, wallets.len());
                    continue;
                }

                Err(error) => {
                    return self
                        .finish_partial_cloud_wallet_upload_batch(
                            writes,
                            batch,
                            uploaded_wallets,
                            uploaded_record_ids,
                            error,
                        )
                        .await;
                }
            }

            uploaded_record_ids.push(prepared.record_id.clone());
            uploaded_wallets.push(CloudBackupUploadedWallet::new(
                prepared.metadata.id,
                prepared.record_id,
                prepared.revision_hash,
            ));
            info!("Backup: wallet {}/{} uploaded", index + 1, wallets.len());
        }

        self.complete_cloud_wallet_upload_batch_for_records(
            writes,
            batch,
            uploaded_wallets.clone(),
            uploaded_record_ids,
        )
        .await?;

        info!("Backed up {} wallet(s) to cloud", wallets.len());
        Ok(uploaded_wallets)
    }

    pub(crate) async fn upload_wallets_with_writer(
        &self,
        writes: &CloudBackupWriteClient,
        cloud: CloudStorageClient,
        namespace: &str,
        wallets: &[WalletMetadata],
        critical_key: &[u8; 32],
    ) -> Result<Vec<CloudBackupUploadedWallet>, CloudBackupWalletBatchUploadError> {
        let mut uploaded_wallets = Vec::with_capacity(wallets.len());

        for (index, metadata) in wallets.iter().enumerate() {
            info!("Backup: uploading wallet {}/{}", index + 1, wallets.len());
            let prepared_upload =
                match prepare_cloud_wallet_upload(metadata, namespace, critical_key).await {
                    Ok(prepared_upload) => prepared_upload,
                    Err(error) => {
                        return Err(CloudBackupWalletBatchUploadError::new(
                            uploaded_wallets,
                            error,
                        ));
                    }
                };

            let PreparedCloudWalletUpload { prepared, upload } = prepared_upload;
            match writes.upload_wallet_backup(cloud.clone(), namespace.to_string(), upload).await {
                Ok(WalletUploadOutcome::Uploaded) => {}

                // the cloud copy stays as it is and the rest of the batch still uploads
                Ok(WalletUploadOutcome::KeptKeyMaterial) => {
                    info!("Backup: wallet {}/{} kept its cloud copy", index + 1, wallets.len());
                    continue;
                }

                Err(error) => {
                    return Err(CloudBackupWalletBatchUploadError::new(uploaded_wallets, error));
                }
            }

            uploaded_wallets.push(CloudBackupUploadedWallet::new(
                prepared.metadata.id,
                prepared.record_id,
                prepared.revision_hash,
            ));
            info!("Backup: wallet {}/{} uploaded", index + 1, wallets.len());
        }

        Ok(uploaded_wallets)
    }

    async fn complete_cloud_wallet_upload_batch_for_records(
        &self,
        writes: &CloudBackupWriteClient,
        batch: CloudWalletUploadBatch,
        uploaded_wallets: Vec<CloudBackupUploadedWallet>,
        uploaded_record_ids: Vec<String>,
    ) -> Result<(), CloudBackupError> {
        let count_refresh = batch.count_refresh(&uploaded_record_ids);

        writes
            .complete_uploaded_wallet_batch(
                batch.cloud,
                batch.namespace,
                uploaded_wallets,
                count_refresh,
            )
            .await
    }

    async fn finish_partial_cloud_wallet_upload_batch(
        &self,
        writes: &CloudBackupWriteClient,
        batch: CloudWalletUploadBatch,
        uploaded_wallets: Vec<CloudBackupUploadedWallet>,
        uploaded_record_ids: Vec<String>,
        upload_error: CloudBackupError,
    ) -> Result<Vec<CloudBackupUploadedWallet>, CloudBackupError> {
        if uploaded_wallets.is_empty() {
            return Err(upload_error);
        }

        match self
            .complete_cloud_wallet_upload_batch_for_records(
                writes,
                batch,
                uploaded_wallets,
                uploaded_record_ids,
            )
            .await
        {
            Ok(()) => Err(upload_error),

            // the lane paused the batch, and recording its uploads is a lane write the same pause
            // stops: the batch was paused, not broken
            Err(CloudBackupError::WritesPaused(_))
                if matches!(upload_error, CloudBackupError::WritesPaused(_)) =>
            {
                Err(upload_error)
            }

            Err(persist_error) => Err(CloudBackupError::Internal(format!(
                "wallet upload failed: {upload_error}; persist partial wallet upload batch failed: {persist_error}"
            )
            .into())),
        }
    }

    pub(crate) async fn do_upload_wallet_if_dirty(
        &self,
        wallet_id: &crate::wallet::metadata::WalletId,
    ) -> Result<(), CloudBackupError> {
        // the generation is read before the namespace, so a configuration change after this
        // leaves the upload with an older generation, which the write lane drops
        let ticket = self.write_ticket().await?;
        let writes =
            CloudBackupWriteClient::background(self.cloud_writes.clone(), ticket.generation);

        // the lane would answer paused anyway; asking first skips loading keys and encrypting
        // while the backup is turning off, switching accounts or resetting
        if let Decision::Paused(reason) = ticket.ordinary {
            return Err(CloudBackupError::WritesPaused(reason));
        }

        let record_id = wallet_record_id(wallet_id.as_ref());
        let Some(current_state) =
            Database::global().cloud_blob_sync_states.get(&record_id).map_err(|source| {
                CloudBackupError::internal_context("read cloud blob sync state", source)
            })?
        else {
            return Ok(());
        };

        let Some(current_state) = self.recover_uploadable_blob_state(current_state)? else {
            return Ok(());
        };

        if !matches!(
            current_state.state,
            PersistedCloudBlobState::Dirty(_) | PersistedCloudBlobState::Failed(_)
        ) {
            return Ok(());
        }

        let Some(metadata) = CloudBackupStore::global()
            .all_wallets()?
            .into_iter()
            .find(|wallet| wallet.id == *wallet_id)
        else {
            self.remove_blob_sync_states(std::iter::once(record_id))?;
            return Ok(());
        };

        if self.is_known_offline() {
            return Err(CloudBackupError::Deferred(
                "wallet backup upload is waiting for a connection".into(),
            ));
        }

        let namespace = match self.current_namespace_id() {
            Ok(namespace) => namespace,

            // record a retryable failure so the upload worker waits before trying again
            Err(error) if error.is_keychain_unreadable() => {
                return self.handle_dirty_wallet_upload_error(&current_state, None, error);
            }

            Err(error) => return Err(error),
        };

        let prepared_upload =
            match self.prepare_dirty_wallet_upload(&writes, &namespace, &metadata).await {
                Ok(prepared_upload) => prepared_upload,

                // a missing key's recovery waits like the upload would: the upload's own row goes
                // back to Dirty with no retry timer, and the lane wakes the scheduler when
                // ordinary writes run again
                Err(DirtyWalletUploadPreparationError {
                    source: CloudBackupError::WritesPaused(reason),
                    ..
                }) => {
                    self.mark_blob_dirty_if_current(&current_state)?;
                    return Err(CloudBackupError::WritesPaused(reason));
                }

                Err(error) => {
                    return self.handle_dirty_wallet_upload_error(
                        &current_state,
                        error.revision_hash,
                        error.source,
                    );
                }
            };

        let PreparedDirtyWalletUpload { prepared, upload } = prepared_upload;
        let cloud = CloudStorage::global_silent_client();

        // the row names the namespace this upload writes to, so its confirmation, and a failure
        // recorded from it, describe this upload even when the row began in a replaced namespace
        let uploading_state = current_state.uploaded_to(
            &namespace,
            PersistedCloudBlobState::Uploading(CloudBlobUploadingState {
                revision_hash: prepared.revision_hash.clone(),
                started_at: cove_util::time::unix_timestamp_secs_or_zero(),
            }),
        );

        // the detail isn't shown that the upload started: a deferred upload goes back to Dirty,
        // whose row only a refresh can derive from the cloud copy, so Uploading would outlive it
        let wrote_uploading = Database::global()
            .cloud_blob_sync_states
            .set_if_current(&current_state, &uploading_state)
            .map_err(|source| {
                CloudBackupError::internal_context("persist uploading cloud blob state", source)
            })?;
        if !wrote_uploading {
            return Ok(());
        }

        let uploaded_at = cove_util::time::unix_timestamp_secs_or_zero();
        let completion = CloudBackupWriteCompletion::mark_uploaded_pending_confirmation_if_current(
            uploading_state.clone(),
            namespace.clone(),
            prepared.revision_hash.clone(),
            uploaded_at,
        );
        let upload_result = writes
            .upload_wallet_backup_with_completion(
                cloud.clone(),
                namespace.clone(),
                upload,
                completion,
            )
            .await;

        match upload_result {
            Ok(WalletUploadOutcome::Uploaded) => Ok(()),

            // the lane kept the cloud copy, which holds key material this device lacks; the row
            // fails without a retry, since uploading again changes nothing until the device has
            // the key back, and restoring it marks the wallet dirty again
            Ok(WalletUploadOutcome::KeptKeyMaterial) => {
                self.mark_blob_failed_if_current(
                    &uploading_state,
                    Some(prepared.revision_hash),
                    false,
                    None,
                    "kept the cloud backup, which holds key material this device lacks".into(),
                )?;

                Ok(())
            }

            // pausing is not failing: the upload's own row goes back to Dirty with no retry timer,
            // and the write lane wakes the scheduler when ordinary writes run again
            Err(CloudBackupError::WritesPaused(reason)) => {
                self.mark_blob_dirty_if_current(&uploading_state)?;
                Err(CloudBackupError::WritesPaused(reason))
            }
            Err(CloudBackupError::CloudStorage(error)) => self
                .handle_dirty_wallet_upload_cloud_error(
                    &uploading_state,
                    Some(prepared.revision_hash.clone()),
                    error,
                ),
            Err(error) => self.handle_dirty_wallet_upload_error(
                &uploading_state,
                Some(prepared.revision_hash),
                error,
            ),
        }
    }

    fn handle_dirty_wallet_upload_cloud_error(
        &self,
        current_state: &PersistedCloudBlobSyncState,
        revision_hash: Option<String>,
        error: CloudStorageError,
    ) -> Result<(), CloudBackupError> {
        let issue = CloudStorageIssue::from(&error);
        let retryable = Self::is_upload_failure_retryable(&error);
        let persisted_issue = Self::persistable_cloud_storage_issue(issue);
        let cloud_error = CloudBackupError::CloudStorage(error);
        if is_connectivity_related_issue(issue) {
            self.mark_blob_dirty_if_current(current_state)?;
            return Err(CloudBackupError::Deferred(
                "wallet backup upload is waiting for a connection".into(),
            ));
        }

        self.mark_blob_failed_if_current(
            current_state,
            revision_hash,
            retryable,
            persisted_issue,
            cloud_error.to_string(),
        )?;
        Err(cloud_error)
    }

    fn handle_dirty_wallet_upload_error(
        &self,
        current_state: &PersistedCloudBlobSyncState,
        revision_hash: Option<String>,
        error: CloudBackupError,
    ) -> Result<(), CloudBackupError> {
        let issue = CloudStorageIssue::from(&error);
        if is_connectivity_related_issue(issue) {
            self.mark_blob_dirty_if_current(current_state)?;
            return Err(CloudBackupError::Deferred(
                "wallet backup upload is waiting for a connection".into(),
            ));
        }

        // an unreadable keychain, for example while the device is locked, says nothing about the
        // wallet, so the upload stays retryable instead of becoming a terminal failure
        let retryable =
            error.is_keychain_unreadable() || Self::is_upload_preparation_failure_retryable(&error);

        self.mark_blob_failed_if_current(
            current_state,
            revision_hash,
            retryable,
            Self::persistable_cloud_storage_issue(issue),
            error.to_string(),
        )?;
        Err(error)
    }

    fn recover_uploadable_blob_state(
        &self,
        current_state: PersistedCloudBlobSyncState,
    ) -> Result<Option<PersistedCloudBlobSyncState>, CloudBackupError> {
        let PersistedCloudBlobState::Uploading(uploading_state) = &current_state.state else {
            return Ok(Some(current_state));
        };

        if !Self::is_stale_uploading_state(uploading_state.started_at) {
            return Ok(Some(current_state));
        }

        let dirty_state =
            current_state.with_state(PersistedCloudBlobState::Dirty(CloudBlobDirtyState {
                changed_at: cove_util::time::unix_timestamp_secs_or_zero(),
            }));
        let wrote_dirty = Database::global()
            .cloud_blob_sync_states
            .set_if_current(&current_state, &dirty_state)
            .map_err(|source| {
                CloudBackupError::internal_context(
                    "persist stale uploading cloud blob state",
                    source,
                )
            })?;

        Ok(wrote_dirty.then_some(dirty_state))
    }

    async fn prepare_dirty_wallet_upload(
        &self,
        writes: &CloudBackupWriteClient,
        namespace: &str,
        metadata: &WalletMetadata,
    ) -> Result<PreparedDirtyWalletUpload, DirtyWalletUploadPreparationError> {
        let prepared = prepare_wallet_backup(metadata, metadata.wallet_mode)
            .await
            .map_err(DirtyWalletUploadPreparationError::without_revision_hash)?;

        let revision_hash = Some(prepared.revision_hash.clone());
        let cspp = cove_cspp::Cspp::new(Keychain::global().clone());
        let master_key = load_master_key_for_cloud_action(&cspp, namespace, || {
            self.recover_local_master_key_from_cloud_without_discovery(
                writes,
                namespace,
                UPLOAD_WALLET_RECOVERY_MESSAGE,
                PasskeyRequestAuthority::Silent,
            )
        })
        .await
        .map_err(|source| DirtyWalletUploadPreparationError::new(source, revision_hash.clone()))?;

        let critical_key = Zeroizing::new(master_key.critical_data_key());
        let upload = WalletUpload::encrypt(&prepared, namespace, &critical_key)
            .map_err(|source| DirtyWalletUploadPreparationError::new(source, revision_hash))?;

        Ok(PreparedDirtyWalletUpload { prepared, upload })
    }

    pub(crate) async fn mark_wallet_uploaded_pending_confirmation_if_revision_current(
        &self,
        namespace_id: &str,
        wallet_id: crate::wallet::metadata::WalletId,
        record_id: String,
        revision_hash: String,
        uploaded_at: u64,
    ) -> Result<(), CloudBackupError> {
        // read before the wallet is, so a change that lands meanwhile keeps the row it wrote
        let current_state =
            Database::global().cloud_blob_sync_states.get(&record_id).map_err(|source| {
                CloudBackupError::internal_context("read cloud blob sync state", source)
            })?;

        let Some(current_metadata) = CloudBackupStore::global()
            .all_wallets()?
            .into_iter()
            .find(|wallet| wallet.id == wallet_id)
        else {
            return self.mark_blob_uploaded_pending_confirmation(
                namespace_id,
                CloudBackupRecordKey::Wallet(wallet_id, record_id),
                revision_hash,
                uploaded_at,
            );
        };

        let current_revision_hash =
            prepare_wallet_backup(&current_metadata, current_metadata.wallet_mode)
                .await?
                .revision_hash;

        if current_revision_hash != revision_hash {
            return Ok(());
        }

        match current_state {
            Some(current_state) => self.mark_blob_uploaded_pending_confirmation_if_current(
                &current_state,
                namespace_id,
                revision_hash,
                uploaded_at,
            )?,

            None => self.mark_blob_uploaded_pending_confirmation_if_absent(
                namespace_id,
                CloudBackupRecordKey::Wallet(wallet_id, record_id),
                revision_hash,
                uploaded_at,
            )?,
        };

        Ok(())
    }

    fn is_stale_uploading_state(started_at: u64) -> bool {
        let now: u64 = cove_util::time::unix_timestamp_secs_or_zero();
        now.saturating_sub(started_at) >= STALE_UPLOADING_RETRY_THRESHOLD_SECS
    }

    fn is_upload_preparation_failure_retryable(error: &CloudBackupError) -> bool {
        match error {
            CloudBackupError::Cloud(_)
            | CloudBackupError::CloudStorage(_)
            | CloudBackupError::CloudStorageContext { .. }
            | CloudBackupError::Offline(_)
            | CloudBackupError::Deferred(_)
            | CloudBackupError::WritesPaused(_) => true,
            CloudBackupError::NotSupported(_)
            | CloudBackupError::UnsupportedPasskeyProvider
            | CloudBackupError::RecoveryRequired(_)
            | CloudBackupError::Passkey(_)
            | CloudBackupError::Crypto(_)
            | CloudBackupError::Internal(_)
            | CloudBackupError::NotAdmitted(_)
            | CloudBackupError::Compatibility(_)
            | CloudBackupError::PasskeyMismatch
            | CloudBackupError::NoBackupFound
            | CloudBackupError::BackupFilesUnavailable
            | CloudBackupError::PasskeyDiscoveryCancelled
            | CloudBackupError::LocalKeychainUnavailable
            | CloudBackupError::NeedsPasskey
            | CloudBackupError::PasskeyBusy
            | CloudBackupError::Cancelled => false,
        }
    }

    fn is_upload_failure_retryable(error: &CloudStorageError) -> bool {
        matches!(
            error,
            CloudStorageError::AuthorizationRequired(_)
                | CloudStorageError::AccountUnavailable(_)
                | CloudStorageError::Offline(_)
                | CloudStorageError::NotAvailable(_)
                | CloudStorageError::UploadFailed(_)
                | CloudStorageError::DownloadFailed(_)
        )
    }
}

async fn prepare_cloud_wallet_upload(
    metadata: &WalletMetadata,
    namespace: &str,
    critical_key: &[u8; 32],
) -> Result<PreparedCloudWalletUpload, CloudBackupError> {
    let prepared = prepare_wallet_backup(metadata, metadata.wallet_mode).await?;
    let upload = WalletUpload::encrypt(&prepared, namespace, critical_key)?;

    Ok(PreparedCloudWalletUpload { prepared, upload })
}
