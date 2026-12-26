use std::collections::{HashMap, HashSet};

use super::wallets::{BackupSecret, RemoteWalletBackupSummary};
use super::{
    CloudBackupDetail, CloudBackupError, CloudBackupInventoryAuthority, CloudBackupKeychain,
    CloudBackupListedDetail, CloudBackupStore, CloudBackupWalletItem, CloudBackupWalletStatus,
    CloudCopySecret, OwnSecretFacts,
};
use crate::database::Database;
use crate::database::cloud_backup::{
    CloudBlobFailedState, PersistedCloudBlobState, PersistedCloudBlobSyncState,
};
use crate::wallet::metadata::{WalletId, WalletMetadata};

#[derive(Debug, Clone, Default)]
pub(crate) struct RemoteWalletTruth {
    pub(crate) summaries_by_record_id: HashMap<String, RemoteWalletBackupSummary>,
    pub(crate) unsupported_record_ids: HashSet<String>,
    pub(crate) unknown_record_ids: HashSet<String>,
}

/// What one read of the provider showed of a local wallet's copy
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProviderCopy {
    pub(crate) wallet_id: WalletId,
    pub(crate) record_id: String,
    /// The local revision the read compared the copy against
    pub(crate) local_revision_hash: String,
    pub(crate) shown: ProviderCopyShown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProviderCopyShown {
    /// The copy is at the local revision
    Matching,
    /// The provider holds no copy
    Missing,
    /// The provider holds a copy at another revision
    Stale { revision_hash: String },
}

#[derive(Debug, Clone)]
pub(crate) struct LocalWalletSnapshot {
    pub(crate) metadata: WalletMetadata,
    pub(crate) record_id: String,
    pub(crate) revision_hash: String,
    pub(crate) local_label_count: u32,
    /// Whether this device holds the wallet's secret, as an upload from it would carry
    pub(crate) local_secret: BackupSecret,
}

enum WalletItemBucket {
    UpToDate,
    NeedsSync,
}

enum RemoteWalletState {
    Unknown,
    Unsupported,
    Missing,
    Matching(RemoteWalletBackupSummary),
    Stale(RemoteWalletBackupSummary),
}

pub(crate) struct CloudWalletInventory {
    last_sync: Option<u64>,
    local_wallets: Vec<LocalWalletSnapshot>,
    cloud_wallet_record_ids: HashSet<String>,
    sync_states_by_record_id: HashMap<String, PersistedCloudBlobSyncState>,
    remote_wallet_truth: RemoteWalletTruth,
    strict_cloud_presence: bool,
    /// Whether this device gave up on the master key in the cloud, or read another backup's
    /// there, so a new phone can't open even a copy that matches
    master_key_failed: bool,
}

impl CloudWalletInventory {
    pub(crate) async fn load_with_remote_truth(
        wallet_record_ids: &[String],
        remote_wallet_truth: RemoteWalletTruth,
    ) -> Result<Self, CloudBackupError> {
        let db = Database::global();
        let store = CloudBackupStore::new(&db);
        let local_wallets = store.local_inventory_snapshots().await?;
        let last_sync = store.last_sync();
        let sync_states_by_record_id = store.sync_states_by_record_id()?;
        let namespace = CloudBackupKeychain::global().namespace_id().map_err(|source| {
            CloudBackupError::internal_context("read cloud backup namespace", source)
        })?;
        let master_key_failed = sync_states_by_record_id.values().any(|row| {
            row.is_master_key_wrapper()
                && Some(&row.namespace_id) == namespace.as_ref()
                && matches!(row.state, PersistedCloudBlobState::Failed(_))
        });

        Ok(Self {
            last_sync,
            local_wallets,
            cloud_wallet_record_ids: wallet_record_ids.iter().cloned().collect(),
            sync_states_by_record_id,
            remote_wallet_truth,
            strict_cloud_presence: false,
            master_key_failed,
        })
    }

    pub(crate) fn cloud_wallet_count(&self) -> usize {
        self.cloud_wallet_record_ids.len()
    }

    pub(crate) fn upload_candidate_wallets(&self) -> Vec<WalletMetadata> {
        if self.strict_cloud_presence {
            return self
                .local_wallets
                .iter()
                .filter(|wallet| !self.cloud_wallet_record_ids.contains(&wallet.record_id))
                .map(|wallet| wallet.metadata.clone())
                .collect();
        }

        self.local_wallets
            .iter()
            .filter(|wallet| self.is_upload_candidate_wallet(wallet))
            .map(|wallet| wallet.metadata.clone())
            .collect()
    }

    pub(crate) fn build_detail(&self) -> CloudBackupListedDetail {
        let local_record_ids: HashSet<_> =
            self.local_wallets.iter().map(|wallet| wallet.record_id.clone()).collect();

        let mut up_to_date = Vec::new();
        let mut needs_sync = Vec::new();

        for wallet in &self.local_wallets {
            let item = self.local_wallet_item(wallet);

            match wallet_item_bucket(&item) {
                Some(WalletItemBucket::UpToDate) => up_to_date.push(item),
                Some(WalletItemBucket::NeedsSync) => needs_sync.push(item),
                None => {}
            }
        }

        let cloud_only_record_ids: HashSet<_> = self
            .cloud_wallet_record_ids
            .iter()
            .filter(|record_id| !local_record_ids.contains(*record_id))
            .cloned()
            .collect();

        CloudBackupListedDetail {
            detail: CloudBackupDetail { last_sync: self.last_sync, up_to_date, needs_sync },
            cloud_only_record_ids,
            own_secrets: self.own_secret_facts(),
        }
    }

    /// What each own record's cloud copy holds, and which hold a secret this device lacked when
    /// it was read, from the records the remote truth already decrypted with the local master key
    ///
    /// A wallet that holds no secret here and whose cloud copy is watch-only too, such as an
    /// imported xpub, risks nothing. A copy that couldn't be read is unread rather than assumed
    /// either way
    fn own_secret_facts(&self) -> OwnSecretFacts {
        let mut facts = OwnSecretFacts::default();
        for wallet in &self.local_wallets {
            let copy = match self.remote_wallet_state(wallet) {
                RemoteWalletState::Matching(summary) | RemoteWalletState::Stale(summary) => {
                    // the write lane refuses an upload that may not replace this copy, so the key
                    // it holds is only in the cloud
                    if !wallet.local_secret.may_replace(summary.secret) {
                        facts.missing_locally.insert(wallet.record_id.clone());
                    }

                    match summary.secret {
                        BackupSecret::Held => CloudCopySecret::Held,
                        BackupSecret::WatchOnly => CloudCopySecret::WatchOnly,
                    }
                }
                RemoteWalletState::Unknown | RemoteWalletState::Unsupported => {
                    CloudCopySecret::Unread
                }
                RemoteWalletState::Missing => continue,
            };

            facts.cloud_copies.insert(wallet.record_id.clone(), copy);
        }

        facts
    }

    /// What the provider showed of each local wallet's copy, for every wallet whose copy it
    /// read or found absent
    ///
    /// A copy it could not read, or one at a version this app can't read, says nothing about the
    /// wallet and is left out, unless a listing the provider confirmed left the copy out too.
    /// iCloud waits for a copy it doesn't list until the read times out, so the listing is all
    /// that shows a copy another device deleted
    pub(crate) fn provider_copies(
        &self,
        authority: CloudBackupInventoryAuthority,
    ) -> Vec<ProviderCopy> {
        let listing_is_complete = authority == CloudBackupInventoryAuthority::ProviderConfirmed;

        self.local_wallets
            .iter()
            .filter_map(|wallet| {
                let shown = match self.remote_wallet_state(wallet) {
                    RemoteWalletState::Matching(_) => ProviderCopyShown::Matching,
                    RemoteWalletState::Missing => ProviderCopyShown::Missing,
                    RemoteWalletState::Stale(summary) => {
                        ProviderCopyShown::Stale { revision_hash: summary.revision_hash }
                    }
                    RemoteWalletState::Unknown
                        if listing_is_complete
                            && !self.cloud_wallet_record_ids.contains(&wallet.record_id) =>
                    {
                        ProviderCopyShown::Missing
                    }
                    RemoteWalletState::Unknown | RemoteWalletState::Unsupported => return None,
                };

                Some(ProviderCopy {
                    wallet_id: wallet.metadata.id.clone(),
                    record_id: wallet.record_id.clone(),
                    local_revision_hash: wallet.revision_hash.clone(),
                    shown,
                })
            })
            .collect()
    }

    pub(crate) fn has_unknown_remote_wallets(&self) -> bool {
        self.local_wallets.iter().any(|wallet| {
            matches!(
                self.sync_status_for_wallet(wallet),
                CloudBackupWalletStatus::RemoteStateUnknown
            )
        })
    }

    fn local_wallet_item(&self, wallet: &LocalWalletSnapshot) -> CloudBackupWalletItem {
        let remote_summary = self.remote_wallet_truth.summaries_by_record_id.get(&wallet.record_id);

        CloudBackupWalletItem {
            name: wallet.metadata.name.clone(),
            network: Some(wallet.metadata.network),
            wallet_mode: Some(wallet.metadata.wallet_mode),
            wallet_type: Some(wallet.metadata.wallet_type),
            fingerprint: wallet.metadata.master_fingerprint.as_ref().map(|fp| fp.as_uppercase()),
            label_count: remote_summary
                .map(|summary| summary.label_count)
                .or(Some(wallet.local_label_count)),
            backup_updated_at: self.backup_updated_at_for_wallet(wallet),
            sync_status: self.shown_sync_status(wallet),
            restore_failure: None,
            record_id: wallet.record_id.clone(),
        }
    }

    fn is_upload_candidate_wallet(&self, wallet: &LocalWalletSnapshot) -> bool {
        let sync_state = self.sync_states_by_record_id.get(&wallet.record_id);

        match self.remote_wallet_state(wallet) {
            RemoteWalletState::Unsupported | RemoteWalletState::Matching(_) => false,
            RemoteWalletState::Unknown => has_local_upload_candidate(sync_state),
            RemoteWalletState::Missing | RemoteWalletState::Stale(_) => !matches!(
                sync_state.map(|state| &state.state),
                Some(PersistedCloudBlobState::Uploading(_))
                    | Some(PersistedCloudBlobState::UploadedPendingConfirmation(_))
            ),
        }
    }

    /// The status a wallet's row shows, which claims a backup only while the master key that
    /// opens it is one the cloud holds, by the same rule as the Wipe Data PIN's coverage
    fn shown_sync_status(&self, wallet: &LocalWalletSnapshot) -> CloudBackupWalletStatus {
        match self.sync_status_for_wallet(wallet) {
            CloudBackupWalletStatus::Confirmed if self.master_key_failed => {
                CloudBackupWalletStatus::RemoteStateUnknown
            }
            status => status,
        }
    }

    fn sync_status_for_wallet(&self, wallet: &LocalWalletSnapshot) -> CloudBackupWalletStatus {
        let sync_state = self.sync_states_by_record_id.get(&wallet.record_id);
        match self.remote_wallet_state(wallet) {
            // the write lane refuses this wallet's uploads, so no upload state applies
            RemoteWalletState::Matching(summary) | RemoteWalletState::Stale(summary)
                if !wallet.local_secret.may_replace(summary.secret) =>
            {
                CloudBackupWalletStatus::SecretMissingLocally
            }
            RemoteWalletState::Matching(_) => CloudBackupWalletStatus::Confirmed,
            RemoteWalletState::Unsupported => {
                sync_status_from_state(sync_state, CloudBackupWalletStatus::UnsupportedVersion)
            }
            RemoteWalletState::Unknown => sync_status_for_unknown_remote(sync_state),
            RemoteWalletState::Missing | RemoteWalletState::Stale(_) => {
                sync_status_from_state(sync_state, CloudBackupWalletStatus::Dirty)
            }
        }
    }

    fn backup_updated_at_for_wallet(&self, wallet: &LocalWalletSnapshot) -> Option<u64> {
        match self.remote_wallet_state(wallet) {
            RemoteWalletState::Matching(remote_summary)
            | RemoteWalletState::Stale(remote_summary) => {
                if let Some(updated_at) = remote_summary.updated_at {
                    return Some(updated_at);
                }
            }
            RemoteWalletState::Unknown
            | RemoteWalletState::Unsupported
            | RemoteWalletState::Missing => {}
        }

        let sync_state = self.sync_states_by_record_id.get(&wallet.record_id)?;

        match &sync_state.state {
            PersistedCloudBlobState::UploadedPendingConfirmation(state) => Some(state.uploaded_at),
            PersistedCloudBlobState::Confirmed(state) => Some(state.confirmed_at),
            PersistedCloudBlobState::Dirty(_)
            | PersistedCloudBlobState::Uploading(_)
            | PersistedCloudBlobState::Failed(_) => None,
        }
    }

    fn remote_wallet_state(&self, wallet: &LocalWalletSnapshot) -> RemoteWalletState {
        if self.remote_wallet_truth.unsupported_record_ids.contains(&wallet.record_id) {
            return RemoteWalletState::Unsupported;
        }

        if self.remote_wallet_truth.unknown_record_ids.contains(&wallet.record_id) {
            return RemoteWalletState::Unknown;
        }

        let Some(remote_summary) =
            self.remote_wallet_truth.summaries_by_record_id.get(&wallet.record_id)
        else {
            return RemoteWalletState::Missing;
        };

        if remote_summary.revision_hash == wallet.revision_hash {
            return RemoteWalletState::Matching(remote_summary.clone());
        }

        RemoteWalletState::Stale(remote_summary.clone())
    }
}

fn wallet_item_bucket(item: &CloudBackupWalletItem) -> Option<WalletItemBucket> {
    match item.sync_status {
        CloudBackupWalletStatus::Confirmed => Some(WalletItemBucket::UpToDate),
        CloudBackupWalletStatus::DeletedFromDevice | CloudBackupWalletStatus::AlreadyOnDevice => {
            None
        }
        CloudBackupWalletStatus::Dirty
        | CloudBackupWalletStatus::Uploading
        | CloudBackupWalletStatus::UploadedPendingConfirmation
        | CloudBackupWalletStatus::Failed
        | CloudBackupWalletStatus::UnsupportedVersion
        | CloudBackupWalletStatus::RemoteStateUnknown
        | CloudBackupWalletStatus::SecretMissingLocally => Some(WalletItemBucket::NeedsSync),
    }
}

/// The status an upload's persisted state alone decides for its wallet's row, wherever the cloud
/// copy stands
///
/// `Confirmed` is only for live notices after the verifier (or a late re-read) settles a row. A
/// refresh still derives Confirmed from the cloud copy via `sync_status_for_wallet`, so
/// [`Self::from_persisted`] returns `None` for a confirmed row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalUploadStatus {
    Uploading,
    UploadedPendingConfirmation,
    Failed,
    /// The verifier confirmed the upload; an open detail moves the row out of Needs Sync
    Confirmed,
}

impl LocalUploadStatus {
    /// Statuses a refresh can take from the persisted upload alone
    ///
    /// `None` for a dirty or confirmed upload, whose row the cloud copy decides
    pub(crate) fn from_persisted(state: &PersistedCloudBlobState) -> Option<Self> {
        match state {
            PersistedCloudBlobState::Uploading(_) => Some(Self::Uploading),
            PersistedCloudBlobState::UploadedPendingConfirmation(_) => {
                Some(Self::UploadedPendingConfirmation)
            }
            PersistedCloudBlobState::Failed(_) => Some(Self::Failed),
            PersistedCloudBlobState::Dirty(_) | PersistedCloudBlobState::Confirmed(_) => None,
        }
    }

    /// Statuses an open-detail notice can take from the persisted upload, including Confirmed
    pub(crate) fn from_persisted_notice(state: &PersistedCloudBlobState) -> Option<Self> {
        match state {
            PersistedCloudBlobState::Confirmed(_) => Some(Self::Confirmed),
            other => Self::from_persisted(other),
        }
    }
}

impl From<LocalUploadStatus> for CloudBackupWalletStatus {
    fn from(status: LocalUploadStatus) -> Self {
        match status {
            LocalUploadStatus::Uploading => Self::Uploading,
            LocalUploadStatus::UploadedPendingConfirmation => Self::UploadedPendingConfirmation,
            LocalUploadStatus::Failed => Self::Failed,
            LocalUploadStatus::Confirmed => Self::Confirmed,
        }
    }
}

impl CloudBackupWalletStatus {
    /// Whether this row's status comes from its upload's persisted state, so a newer upload
    /// state replaces it as a refresh would, following `sync_status_for_wallet`
    ///
    /// A row whose status comes from the remote copy or the local wallet keeps it: a matching
    /// cloud copy is confirmed whatever the upload did, and a wallet whose cloud copy holds a key
    /// this device lacks never uploads
    pub(crate) fn follows_upload_state(&self) -> bool {
        match self {
            Self::Confirmed
            | Self::SecretMissingLocally
            | Self::DeletedFromDevice
            | Self::AlreadyOnDevice => false,
            Self::Dirty
            | Self::Uploading
            | Self::UploadedPendingConfirmation
            | Self::Failed
            | Self::UnsupportedVersion
            | Self::RemoteStateUnknown => true,
        }
    }
}

fn sync_status_from_state(
    sync_state: Option<&PersistedCloudBlobSyncState>,
    fallback_status: CloudBackupWalletStatus,
) -> CloudBackupWalletStatus {
    sync_state
        .and_then(|state| LocalUploadStatus::from_persisted(&state.state))
        .map_or(fallback_status, CloudBackupWalletStatus::from)
}

fn sync_status_for_unknown_remote(
    sync_state: Option<&PersistedCloudBlobSyncState>,
) -> CloudBackupWalletStatus {
    if let Some(PersistedCloudBlobState::Dirty(_)) = sync_state.map(|state| &state.state) {
        return CloudBackupWalletStatus::Dirty;
    }

    sync_status_from_state(sync_state, CloudBackupWalletStatus::RemoteStateUnknown)
}

fn has_local_upload_candidate(sync_state: Option<&PersistedCloudBlobSyncState>) -> bool {
    match sync_state.map(|state| &state.state) {
        Some(PersistedCloudBlobState::Dirty(_)) => true,
        Some(PersistedCloudBlobState::Failed(CloudBlobFailedState { retryable, .. })) => *retryable,
        Some(PersistedCloudBlobState::Uploading(_))
        | Some(PersistedCloudBlobState::UploadedPendingConfirmation(_))
        | Some(PersistedCloudBlobState::Confirmed(_))
        | None => false,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::database::cloud_backup::{
        CloudBlobConfirmedState, CloudBlobDirtyState, CloudBlobFailedState,
        CloudBlobUploadedPendingConfirmationState, CloudBlobUploadingState,
        PersistedCloudBlobState,
    };
    use crate::manager::cloud_backup_manager::wallets::LocalSecret;

    fn sync_state(state: PersistedCloudBlobState) -> PersistedCloudBlobSyncState {
        PersistedCloudBlobSyncState::wallet(
            "ns-1".into(),
            "wallet-1".into(),
            "record-1".into(),
            state,
        )
    }

    #[test]
    fn status_is_confirmed_when_remote_revision_matches() {
        let state = sync_state(PersistedCloudBlobState::Confirmed(CloudBlobConfirmedState {
            revision_hash: "old".into(),
            confirmed_at: 10,
        }));
        let wallet = LocalWalletSnapshot {
            metadata: WalletMetadata::preview_new(),
            record_id: "record-1".into(),
            revision_hash: "rev-1".into(),
            local_label_count: 3,
            local_secret: BackupSecret::Held,
        };
        let inventory = CloudWalletInventory {
            last_sync: None,
            local_wallets: vec![wallet.clone()],
            cloud_wallet_record_ids: HashSet::new(),
            sync_states_by_record_id: HashMap::from([(wallet.record_id.clone(), state)]),
            remote_wallet_truth: RemoteWalletTruth {
                summaries_by_record_id: HashMap::from([(
                    wallet.record_id.clone(),
                    RemoteWalletBackupSummary {
                        revision_hash: "rev-1".into(),
                        label_count: 2,
                        updated_at: Some(50),
                        secret: BackupSecret::Held,
                    },
                )]),
                unsupported_record_ids: HashSet::new(),
                unknown_record_ids: HashSet::new(),
            },
            strict_cloud_presence: false,
            master_key_failed: false,
        };

        assert_eq!(inventory.sync_status_for_wallet(&wallet), CloudBackupWalletStatus::Confirmed);
        assert_eq!(inventory.backup_updated_at_for_wallet(&wallet), Some(50));
    }

    #[test]
    fn matching_remote_without_updated_at_uses_local_confirmed_timestamp() {
        let state = sync_state(PersistedCloudBlobState::Confirmed(CloudBlobConfirmedState {
            revision_hash: "old".into(),
            confirmed_at: 10,
        }));
        let wallet = LocalWalletSnapshot {
            metadata: WalletMetadata::preview_new(),
            record_id: "record-1".into(),
            revision_hash: "rev-1".into(),
            local_label_count: 3,
            local_secret: BackupSecret::Held,
        };
        let inventory = CloudWalletInventory {
            last_sync: None,
            local_wallets: vec![wallet.clone()],
            cloud_wallet_record_ids: HashSet::new(),
            sync_states_by_record_id: HashMap::from([(wallet.record_id.clone(), state)]),
            remote_wallet_truth: RemoteWalletTruth {
                summaries_by_record_id: HashMap::from([(
                    wallet.record_id.clone(),
                    RemoteWalletBackupSummary {
                        revision_hash: "rev-1".into(),
                        label_count: 2,
                        updated_at: None,
                        secret: BackupSecret::Held,
                    },
                )]),
                unsupported_record_ids: HashSet::new(),
                unknown_record_ids: HashSet::new(),
            },
            strict_cloud_presence: false,
            master_key_failed: false,
        };

        assert_eq!(inventory.backup_updated_at_for_wallet(&wallet), Some(10));
    }

    #[test]
    fn status_stays_uploaded_pending_confirmation_when_remote_is_stale() {
        let state = sync_state(PersistedCloudBlobState::UploadedPendingConfirmation(
            CloudBlobUploadedPendingConfirmationState {
                revision_hash: "rev-2".into(),
                uploaded_at: 20,
                attempt_count: 0,
                last_checked_at: None,
            },
        ));
        let wallet = LocalWalletSnapshot {
            metadata: WalletMetadata::preview_new(),
            record_id: "record-1".into(),
            revision_hash: "rev-2".into(),
            local_label_count: 1,
            local_secret: BackupSecret::Held,
        };
        let inventory = CloudWalletInventory {
            last_sync: None,
            local_wallets: vec![wallet.clone()],
            cloud_wallet_record_ids: HashSet::new(),
            sync_states_by_record_id: HashMap::from([(wallet.record_id.clone(), state)]),
            remote_wallet_truth: RemoteWalletTruth {
                summaries_by_record_id: HashMap::from([(
                    wallet.record_id.clone(),
                    RemoteWalletBackupSummary {
                        revision_hash: "rev-1".into(),
                        label_count: 1,
                        updated_at: Some(10),
                        secret: BackupSecret::Held,
                    },
                )]),
                unsupported_record_ids: HashSet::new(),
                unknown_record_ids: HashSet::new(),
            },
            strict_cloud_presence: false,
            master_key_failed: false,
        };

        assert_eq!(
            inventory.sync_status_for_wallet(&wallet),
            CloudBackupWalletStatus::UploadedPendingConfirmation
        );
    }

    #[test]
    fn status_is_unknown_when_remote_truth_failed_without_active_upload() {
        let wallet = LocalWalletSnapshot {
            metadata: WalletMetadata::preview_new(),
            record_id: "record-1".into(),
            revision_hash: "rev-1".into(),
            local_label_count: 0,
            local_secret: BackupSecret::Held,
        };
        let inventory = CloudWalletInventory {
            last_sync: None,
            local_wallets: vec![wallet.clone()],
            cloud_wallet_record_ids: HashSet::new(),
            sync_states_by_record_id: HashMap::new(),
            remote_wallet_truth: RemoteWalletTruth {
                summaries_by_record_id: HashMap::new(),
                unsupported_record_ids: HashSet::new(),
                unknown_record_ids: HashSet::from([wallet.record_id.clone()]),
            },
            strict_cloud_presence: false,
            master_key_failed: false,
        };

        assert_eq!(
            inventory.sync_status_for_wallet(&wallet),
            CloudBackupWalletStatus::RemoteStateUnknown
        );
        assert!(inventory.has_unknown_remote_wallets());
        assert!(inventory.upload_candidate_wallets().is_empty());
    }

    #[test]
    fn status_stays_dirty_when_remote_truth_failed_for_dirty_wallet() {
        let wallet = LocalWalletSnapshot {
            metadata: WalletMetadata::preview_new(),
            record_id: "record-1".into(),
            revision_hash: "rev-1".into(),
            local_label_count: 0,
            local_secret: BackupSecret::Held,
        };
        let inventory = CloudWalletInventory {
            last_sync: None,
            local_wallets: vec![wallet.clone()],
            cloud_wallet_record_ids: HashSet::new(),
            sync_states_by_record_id: HashMap::from([(
                wallet.record_id.clone(),
                sync_state(PersistedCloudBlobState::Dirty(CloudBlobDirtyState { changed_at: 10 })),
            )]),
            remote_wallet_truth: RemoteWalletTruth {
                summaries_by_record_id: HashMap::new(),
                unsupported_record_ids: HashSet::new(),
                unknown_record_ids: HashSet::from([wallet.record_id.clone()]),
            },
            strict_cloud_presence: false,
            master_key_failed: false,
        };

        assert_eq!(inventory.sync_status_for_wallet(&wallet), CloudBackupWalletStatus::Dirty);
        assert!(!inventory.has_unknown_remote_wallets());
        assert_eq!(inventory.upload_candidate_wallets(), vec![wallet.metadata]);
    }

    #[test]
    fn retryable_failed_unknown_wallet_stays_upload_candidate() {
        let wallet = LocalWalletSnapshot {
            metadata: WalletMetadata::preview_new(),
            record_id: "record-1".into(),
            revision_hash: "rev-1".into(),
            local_label_count: 0,
            local_secret: BackupSecret::Held,
        };
        let inventory = CloudWalletInventory {
            last_sync: None,
            local_wallets: vec![wallet.clone()],
            cloud_wallet_record_ids: HashSet::new(),
            sync_states_by_record_id: HashMap::from([(
                wallet.record_id.clone(),
                sync_state(PersistedCloudBlobState::Failed(CloudBlobFailedState {
                    revision_hash: Some("rev-1".into()),
                    retryable: true,
                    error: "offline".into(),
                    issue: None,
                    failed_at: 10,
                })),
            )]),
            remote_wallet_truth: RemoteWalletTruth {
                summaries_by_record_id: HashMap::new(),
                unsupported_record_ids: HashSet::new(),
                unknown_record_ids: HashSet::from([wallet.record_id.clone()]),
            },
            strict_cloud_presence: false,
            master_key_failed: false,
        };

        assert_eq!(inventory.sync_status_for_wallet(&wallet), CloudBackupWalletStatus::Failed);
        assert_eq!(inventory.upload_candidate_wallets(), vec![wallet.metadata]);
    }

    #[test]
    fn strict_inventory_only_treats_listed_wallets_as_synced() {
        let wallet_a = LocalWalletSnapshot {
            metadata: WalletMetadata::preview_new(),
            record_id: "record-a".into(),
            revision_hash: "rev-a".into(),
            local_label_count: 0,
            local_secret: BackupSecret::Held,
        };
        let wallet_b = LocalWalletSnapshot {
            metadata: WalletMetadata::preview_new(),
            record_id: "record-b".into(),
            revision_hash: "rev-b".into(),
            local_label_count: 0,
            local_secret: BackupSecret::Held,
        };
        let inventory = CloudWalletInventory {
            last_sync: None,
            local_wallets: vec![wallet_a.clone(), wallet_b.clone()],
            cloud_wallet_record_ids: HashSet::from([wallet_a.record_id]),
            sync_states_by_record_id: HashMap::new(),
            remote_wallet_truth: RemoteWalletTruth::default(),
            strict_cloud_presence: true,
            master_key_failed: false,
        };

        let unsynced = inventory.upload_candidate_wallets();

        assert_eq!(unsynced.len(), 1);
        assert_eq!(unsynced[0].id, wallet_b.metadata.id);
    }

    #[test]
    fn upload_candidates_exclude_pending_states_but_detail_keeps_them_visible() {
        let uploading_wallet = LocalWalletSnapshot {
            metadata: WalletMetadata::preview_new(),
            record_id: "record-uploading".into(),
            revision_hash: "rev-uploading".into(),
            local_label_count: 0,
            local_secret: BackupSecret::Held,
        };
        let pending_wallet = LocalWalletSnapshot {
            metadata: WalletMetadata::preview_new(),
            record_id: "record-pending".into(),
            revision_hash: "rev-pending".into(),
            local_label_count: 0,
            local_secret: BackupSecret::Held,
        };
        let inventory = CloudWalletInventory {
            last_sync: None,
            local_wallets: vec![uploading_wallet.clone(), pending_wallet.clone()],
            cloud_wallet_record_ids: HashSet::new(),
            sync_states_by_record_id: HashMap::from([
                (
                    uploading_wallet.record_id.clone(),
                    PersistedCloudBlobSyncState::wallet(
                        "ns-1".into(),
                        uploading_wallet.metadata.id.clone(),
                        uploading_wallet.record_id.clone(),
                        PersistedCloudBlobState::Uploading(CloudBlobUploadingState {
                            revision_hash: "rev-uploading".into(),
                            started_at: 10,
                        }),
                    ),
                ),
                (
                    pending_wallet.record_id.clone(),
                    PersistedCloudBlobSyncState::wallet(
                        "ns-1".into(),
                        pending_wallet.metadata.id.clone(),
                        pending_wallet.record_id.clone(),
                        PersistedCloudBlobState::UploadedPendingConfirmation(
                            CloudBlobUploadedPendingConfirmationState {
                                revision_hash: "rev-pending".into(),
                                uploaded_at: 20,
                                attempt_count: 0,
                                last_checked_at: None,
                            },
                        ),
                    ),
                ),
            ]),
            remote_wallet_truth: RemoteWalletTruth {
                summaries_by_record_id: HashMap::from([
                    (
                        uploading_wallet.record_id.clone(),
                        RemoteWalletBackupSummary {
                            revision_hash: "stale-uploading".into(),
                            label_count: 0,
                            updated_at: Some(5),
                            secret: BackupSecret::Held,
                        },
                    ),
                    (
                        pending_wallet.record_id.clone(),
                        RemoteWalletBackupSummary {
                            revision_hash: "stale-pending".into(),
                            label_count: 0,
                            updated_at: Some(6),
                            secret: BackupSecret::Held,
                        },
                    ),
                ]),
                unsupported_record_ids: HashSet::new(),
                unknown_record_ids: HashSet::new(),
            },
            strict_cloud_presence: false,
            master_key_failed: false,
        };

        let upload_candidates = inventory.upload_candidate_wallets();

        assert!(upload_candidates.is_empty());

        let detail = inventory.build_detail().detail;

        assert_eq!(detail.needs_sync.len(), 2);
        assert!(detail.needs_sync.iter().any(|item| {
            item.record_id == uploading_wallet.record_id
                && item.sync_status == CloudBackupWalletStatus::Uploading
        }));
        assert!(detail.needs_sync.iter().any(|item| {
            item.record_id == pending_wallet.record_id
                && item.sync_status == CloudBackupWalletStatus::UploadedPendingConfirmation
        }));
    }

    #[test]
    fn unsupported_remote_backups_are_visible_but_not_upload_candidates() {
        let wallet = LocalWalletSnapshot {
            metadata: WalletMetadata::preview_new(),
            record_id: "record-1".into(),
            revision_hash: "rev-1".into(),
            local_label_count: 3,
            local_secret: BackupSecret::Held,
        };
        let inventory = CloudWalletInventory {
            last_sync: None,
            local_wallets: vec![wallet.clone()],
            cloud_wallet_record_ids: HashSet::from([wallet.record_id.clone()]),
            sync_states_by_record_id: HashMap::new(),
            remote_wallet_truth: RemoteWalletTruth {
                summaries_by_record_id: HashMap::new(),
                unsupported_record_ids: HashSet::from([wallet.record_id.clone()]),
                unknown_record_ids: HashSet::new(),
            },
            strict_cloud_presence: false,
            master_key_failed: false,
        };

        assert_eq!(
            inventory.sync_status_for_wallet(&wallet),
            CloudBackupWalletStatus::UnsupportedVersion
        );
        assert!(inventory.upload_candidate_wallets().is_empty());

        let detail = inventory.build_detail().detail;

        assert_eq!(detail.needs_sync.len(), 1);
        assert_eq!(detail.needs_sync[0].record_id, wallet.record_id);
        assert_eq!(detail.needs_sync[0].sync_status, CloudBackupWalletStatus::UnsupportedVersion);
    }

    /// Loads an inventory of these local wallets and the cloud copies the remote truth read,
    /// with every listed record its own, and returns what a Turn Off impact reads from it
    fn impact_inputs_for(
        wallets: &[(&str, BackupSecret, Option<BackupSecret>)],
    ) -> crate::manager::cloud_backup_manager::inventory::InventoryImpactInputs {
        use crate::manager::cloud_backup_manager::inventory::InventoryFacts;
        use crate::manager::cloud_backup_manager::owner::inventory::test_support::InventoryOwnerTestExt as _;
        use crate::manager::cloud_backup_manager::{
            CloudBackupInventoryAuthority, CloudBackupStateReducer, CloudOnlyFetch,
            CloudOnlyListingUpdate, InventoryOwner, InventoryResult, OwnSecretUpdate,
        };

        let mut remote_wallet_truth = RemoteWalletTruth::default();
        let local_wallets = wallets
            .iter()
            .map(|(name, local_secret, cloud_secret)| {
                let mut metadata = WalletMetadata::preview_new();
                metadata.name = (*name).into();

                let record_id = format!("record-{name}");
                match cloud_secret {
                    Some(secret) => {
                        let summary = RemoteWalletBackupSummary {
                            revision_hash: format!("cloud-rev-{name}"),
                            label_count: 0,
                            updated_at: Some(10),
                            secret: *secret,
                        };
                        remote_wallet_truth
                            .summaries_by_record_id
                            .insert(record_id.clone(), summary);
                    }
                    None => {
                        remote_wallet_truth.unknown_record_ids.insert(record_id.clone());
                    }
                }

                LocalWalletSnapshot {
                    metadata,
                    record_id,
                    revision_hash: format!("local-rev-{name}"),
                    local_label_count: 0,
                    local_secret: *local_secret,
                }
            })
            .collect::<Vec<_>>();

        let cloud_wallet_record_ids =
            local_wallets.iter().map(|wallet| wallet.record_id.clone()).collect();
        let inventory = CloudWalletInventory {
            last_sync: Some(10),
            local_wallets,
            cloud_wallet_record_ids,
            sync_states_by_record_id: HashMap::new(),
            remote_wallet_truth,
            strict_cloud_presence: false,
            master_key_failed: false,
        };

        let listed = inventory.build_detail();
        let mut owner = InventoryOwner::default();
        owner.apply_current(InventoryResult::DetailRefreshApplied {
            detail: listed.detail,
            authority: CloudBackupInventoryAuthority::ProviderConfirmed,
            cloud_only_listing: CloudOnlyListingUpdate::Listed(listed.cloud_only_record_ids),
            own_secrets: OwnSecretUpdate::Read(listed.own_secrets),
        });
        owner.apply_current(InventoryResult::CloudOnlyFetchLoaded(CloudOnlyFetch {
            rows: Vec::new(),
            listing_generation: owner.cloud_only_listing_generation(),
            namespace_id: crate::manager::cloud_backup_manager::owner::inventory::test_support::LISTED_NAMESPACE.into(),
        }));

        InventoryFacts::new(&owner, &CloudBackupStateReducer::default()).view().impact_inputs()
    }

    /// The impact of turning off a namespace that lists exactly these local wallets, each read by
    /// the inventory with the cloud copy given, on a device holding the secrets given now
    fn impact_of(
        wallets: &[(&str, BackupSecret, Option<BackupSecret>)],
        secrets_now: &[(&str, LocalSecret)],
    ) -> crate::manager::cloud_backup_manager::screen::CloudBackupDisableImpact {
        use crate::manager::cloud_backup_manager::InventoryReadAt;
        use crate::manager::cloud_backup_manager::turn_off::{
            DisableEvidence, DisableImpact, ImpactFacts, ListingEvidence, LocalEvidence,
            LocalWallet, OtherBackups, OwnSeedCoverage,
        };

        let listing = wallets.iter().map(|(name, ..)| format!("record-{name}")).collect();
        let local = secrets_now
            .iter()
            .map(|(name, secret)| {
                let own_seed = match secret {
                    LocalSecret::Held => OwnSeedCoverage::Held,
                    LocalSecret::Unreadable => OwnSeedCoverage::Unknown,
                    LocalSecret::Missing | LocalSecret::NeverHeld => OwnSeedCoverage::NotHeld,
                };
                let wallet = LocalWallet { name: (*name).into(), secret: *secret, own_seed };
                (format!("record-{name}"), wallet)
            })
            .collect::<BTreeMap<_, _>>();
        let evidence = DisableEvidence {
            namespace_id: "ns".into(),
            listing: ListingEvidence::Listed(listing),
            local: LocalEvidence::Read { read_at: InventoryReadAt::default(), wallets: local },
            other_backups: OtherBackups::Listed(Default::default()),
        };

        let facts = ImpactFacts::from(impact_inputs_for(wallets));
        DisableImpact::assess(&evidence, &facts).screen()
    }

    #[test]
    fn own_record_with_its_secret_only_in_the_cloud_is_at_risk() {
        use crate::manager::cloud_backup_manager::screen::{
            CloudBackupDisableConfirmation, CloudBackupInventoryAssessment,
        };

        // a wallet downgraded to watch-only here whose backup still holds its seed, an imported
        // xpub backed up as watch-only, and a hot wallet holding its own seed
        let checked = impact_of(
            &[
                ("Downgraded", BackupSecret::WatchOnly, Some(BackupSecret::Held)),
                ("Imported Xpub", BackupSecret::WatchOnly, Some(BackupSecret::WatchOnly)),
                ("Hot", BackupSecret::Held, Some(BackupSecret::Held)),
            ],
            &[
                ("Downgraded", LocalSecret::Missing),
                ("Imported Xpub", LocalSecret::NeverHeld),
                ("Hot", LocalSecret::Held),
            ],
        );

        assert_eq!(checked.own_backups, 3);
        assert_eq!(checked.own_secret_missing_locally.names, ["Downgraded"]);
        assert_eq!(checked.unchecked, 0);
        assert_eq!(checked.assessment, CloudBackupInventoryAssessment::Complete);
        assert_eq!(checked.confirmation, CloudBackupDisableConfirmation::Two);

        // the hot wallet lost its seed after the inventory read it, and its copy still holds it
        let lost_since = impact_of(
            &[("Hot", BackupSecret::Held, Some(BackupSecret::Held))],
            &[("Hot", LocalSecret::Missing)],
        );

        assert_eq!(lost_since.own_secret_missing_locally.names, ["Hot"]);
        assert_eq!(lost_since.confirmation, CloudBackupDisableConfirmation::Two);
    }

    #[test]
    fn an_unreadable_watch_only_backup_makes_turn_off_ask_twice() {
        use crate::manager::cloud_backup_manager::screen::{
            CloudBackupDisableConfirmation, CloudBackupInventoryAssessment,
        };

        // a watch-only wallet whose backup couldn't be read might have its seed only there, and
        // a backup Cove couldn't read is never known safe, even beside a hot wallet's own seed
        let screen = impact_of(
            &[("Unread", BackupSecret::WatchOnly, None), ("Hot Unread", BackupSecret::Held, None)],
            &[("Unread", LocalSecret::Missing), ("Hot Unread", LocalSecret::Held)],
        );

        assert_eq!(screen.own_backups, 2);
        assert_eq!(screen.unchecked, 2);
        assert!(matches!(screen.assessment, CloudBackupInventoryAssessment::Partial { .. }));
        assert_eq!(screen.confirmation, CloudBackupDisableConfirmation::Two);
    }
}
