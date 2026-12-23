use cove_cspp::master_key::NamespaceKey;
use cove_device::cloud_storage::{CloudStorage, CloudStorageClient};
use tracing::{info, warn};
use zeroize::Zeroizing;

use super::types::{
    CloudBackupEnableRecoveryCompletion, CloudBackupEnableRecoveryPreparation,
    CloudBackupEnableRecoveryStep, MergeNamespace,
};
use super::{BlockingCloudStep, RustCloudBackupManager, blocking_cloud_error};
use crate::manager::cloud_backup_manager::actors::{
    CleanupExpectedWalletRecord, CleanupSourceNamespace, CloudBackupUploadedWallet,
    CloudBackupWriteClient,
};
use crate::manager::cloud_backup_manager::wallets::{
    FolderReader, NamespaceMatch, WalletBackupLookup, WalletRestoreOutcome,
    restored_content_revision_hash,
};
use crate::manager::cloud_backup_manager::{
    CloudBackupEnableContext, CloudBackupError, CloudBackupStore, is_connectivity_related_issue,
};
use crate::wallet::metadata::WalletMetadata;

struct MergedNamespaceWallets {
    source: CleanupSourceNamespace,
    restored_wallets: Vec<WalletMetadata>,
}

impl RustCloudBackupManager {
    /// Picks the folder an Enable goes on with from those its passkey opened
    ///
    /// A folder that holds another backup's key can't become the active one, though its wallets
    /// are still restored; it stays in the cloud
    pub(crate) async fn prepare_enable_recovery(
        &self,
        context: CloudBackupEnableContext,
        matches: Vec<NamespaceMatch>,
    ) -> Result<CloudBackupEnableRecoveryStep, CloudBackupError> {
        let cloud = CloudStorage::global_explicit_client();
        let merge_namespaces = self.load_enable_merge_namespaces(&cloud, matches).await?;
        let Some((active_index, active_key)) = active_merge_namespace(&merge_namespaces) else {
            info!(
                "Enable: no opened folder has its own key, restoring from them into a new backup"
            );
            self.restore_enable_merge_wallets(&cloud, &merge_namespaces).await?;
            return Ok(CloudBackupEnableRecoveryStep::CreateNew { context });
        };

        info!(
            "Enable: merging {} recovered namespace(s) into active namespace {}",
            merge_namespaces.len(),
            active_key.namespace_id()
        );

        Ok(CloudBackupEnableRecoveryStep::Recover(CloudBackupEnableRecoveryPreparation {
            context,
            merge_namespaces,
            active_index,
            active_key,
        }))
    }

    pub(crate) async fn prepare_enable_recovery_completion(
        &self,
        preparation: CloudBackupEnableRecoveryPreparation,
        writes: CloudBackupWriteClient,
    ) -> Result<CloudBackupEnableRecoveryCompletion, CloudBackupError> {
        let cloud = CloudStorage::global_explicit_client();
        let active_namespace_id = preparation.active_key.namespace_id().to_owned();
        let merged_wallets =
            self.restore_enable_merge_wallets(&cloud, &preparation.merge_namespaces).await?;

        for merged in &merged_wallets {
            info!(
                "Enable: recovered {} wallet(s) from matched namespace {}",
                merged.restored_wallets.len(),
                merged.source.namespace_id
            );
        }

        let passkey = preparation.recovered_passkey_metadata();
        self.pending_enable
            .mark_enable_recovery_remote_writes_started(&active_namespace_id, passkey.clone())?;

        // the lane runs this enable's writes in order, so the namespace holds its key before any
        // wallet lands there, even if the wrapper the passkey opened was a stale local copy;
        // finalization records it for confirmation, as a fresh Enable does its new wrapper
        let opened_wrapper =
            &preparation.merge_namespaces[preparation.active_index].matched.opened_wrapper;
        let wrapper_completion = writes
            .write_back_opened_wrapper(&active_namespace_id, opened_wrapper)
            .await
            .map_err(|error| blocking_cloud_error(BlockingCloudStep::Enable, error))?;

        let active_critical_key = Zeroizing::new(preparation.active_key.critical_data_key());
        let uploaded_wallets = CloudBackupStore::global()
            .upload_all_wallets_with_progress(
                &writes,
                &cloud,
                &active_namespace_id,
                &active_critical_key,
                0,
                |progress| self.report_enable_progress(progress),
            )
            .await
            .map_err(|error| blocking_cloud_error(BlockingCloudStep::Enable, error))?;
        let pending_uploads = Self::pending_verification_uploads(&uploaded_wallets);

        let uploaded_wallets = uploaded_wallets
            .into_iter()
            .map(|wallet| {
                CloudBackupUploadedWallet::new(
                    wallet.metadata.id,
                    wallet.record_id,
                    wallet.revision_hash,
                )
            })
            .collect();

        // a folder whose key isn't its own stays: this enable saves no key that reads it, so
        // merging its wallets is no reason to delete it
        let cleanup_sources = merged_wallets
            .into_iter()
            .zip(&preparation.merge_namespaces)
            .filter(|(_, namespace)| namespace.matched.key.owned().is_some())
            .map(|(merged, _)| merged.source)
            .filter(|source| source.namespace_id != active_namespace_id)
            .collect::<Vec<_>>();

        Ok(CloudBackupEnableRecoveryCompletion {
            context: preparation.context,
            namespace_id: active_namespace_id,
            passkey,
            active_critical_key,
            wrapper_completion,
            uploaded_wallets,
            pending_uploads,
            cleanup_sources,
        })
    }

    async fn load_enable_merge_namespaces(
        &self,
        cloud: &CloudStorageClient,
        matches: Vec<NamespaceMatch>,
    ) -> Result<Vec<MergeNamespace>, CloudBackupError> {
        let mut merge_namespaces = Vec::with_capacity(matches.len());

        for matched in matches {
            let wallet_record_ids =
                match cloud.list_wallet_backups(matched.namespace_id().to_owned()).await {
                    Ok(wallet_record_ids) => wallet_record_ids,
                    Err(error) => {
                        return Err(blocking_cloud_error(
                            BlockingCloudStep::Enable,
                            CloudBackupError::cloud_storage_context("list wallet backups", error),
                        ));
                    }
                };

            merge_namespaces.push(MergeNamespace { matched, wallet_record_ids });
        }

        Ok(merge_namespaces)
    }

    async fn restore_enable_merge_wallets(
        &self,
        cloud: &CloudStorageClient,
        namespaces: &[MergeNamespace],
    ) -> Result<Vec<MergedNamespaceWallets>, CloudBackupError> {
        let mut restore_session = self.restore_session()?;
        let mut merged_namespaces = Vec::with_capacity(namespaces.len());

        for namespace in namespaces {
            let reader = FolderReader::new(cloud.clone(), &namespace.matched.key);
            let mut expected_wallets = Vec::with_capacity(namespace.wallet_record_ids.len());
            let mut restored_wallets = Vec::new();

            for record_id in &namespace.wallet_record_ids {
                let wallet = match reader.lookup(record_id).await {
                    Ok(WalletBackupLookup::Found(wallet)) => {
                        // the restored copy is uploaded with the key in its wallet's network form
                        let content_revision_hash =
                            restored_content_revision_hash(&wallet.metadata, &wallet.entry);

                        expected_wallets.push(CleanupExpectedWalletRecord {
                            record_id: record_id.clone(),
                            content_revision_hash: Some(content_revision_hash),
                        });

                        wallet
                    }
                    Ok(WalletBackupLookup::NotFound) => {
                        expected_wallets.push(CleanupExpectedWalletRecord {
                            record_id: record_id.clone(),
                            content_revision_hash: None,
                        });
                        warn!("Enable: matched namespace listed a missing wallet backup");
                        continue;
                    }
                    Ok(WalletBackupLookup::UnsupportedVersion(version)) => {
                        expected_wallets.push(CleanupExpectedWalletRecord {
                            record_id: record_id.clone(),
                            content_revision_hash: None,
                        });
                        warn!(
                            "Enable: matched namespace uses unsupported wallet backup version {version}"
                        );
                        continue;
                    }
                    Err(error) => {
                        if is_connectivity_related_issue(&error) {
                            return Err(blocking_cloud_error(BlockingCloudStep::Enable, error));
                        }
                        expected_wallets.push(CleanupExpectedWalletRecord {
                            record_id: record_id.clone(),
                            content_revision_hash: None,
                        });
                        warn!("Enable: failed to inspect wallet during namespace merge: {error}");
                        continue;
                    }
                };

                match restore_session.restore(&wallet) {
                    Ok(WalletRestoreOutcome::Restored { wallet: restored, .. }) => {
                        restored_wallets.push(restored.into_metadata())
                    }

                    // enable uploads every local wallet after the merge, the upgraded one too, and
                    // cleanup keeps the source while the upgraded wallet's record differs from it
                    Ok(WalletRestoreOutcome::SecretAdded { .. })
                    | Ok(WalletRestoreOutcome::AlreadyOnDevice { .. }) => {}
                    Err(error) => {
                        if is_connectivity_related_issue(&error) {
                            return Err(blocking_cloud_error(BlockingCloudStep::Enable, error));
                        }
                        warn!("Enable: failed to restore wallet during namespace merge: {error}");
                    }
                }
            }

            merged_namespaces.push(MergedNamespaceWallets {
                source: CleanupSourceNamespace {
                    namespace_id: namespace.matched.namespace_id().to_owned(),
                    expected_wallets,
                },
                restored_wallets,
            });
        }

        Ok(merged_namespaces)
    }
}

/// The folder the others merge into and its key: the one with the most wallets, among those whose
/// key belongs to them
fn active_merge_namespace(namespaces: &[MergeNamespace]) -> Option<(usize, NamespaceKey)> {
    namespaces
        .iter()
        .enumerate()
        .filter_map(|(index, namespace)| Some((index, namespace, namespace.matched.key.owned()?)))
        .max_by(|(_, left, left_key), (_, right, right_key)| {
            left.wallet_record_ids
                .len()
                .cmp(&right.wallet_record_ids.len())
                .then_with(|| right_key.namespace_id().cmp(left_key.namespace_id()))
        })
        .map(|(index, _, key)| (index, key.clone()))
}
