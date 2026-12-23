use std::sync::Arc;

use ::redb::{Database as RedbDatabase, ReadableTable as _, WriteTransaction};

use cove_cspp::backup_data::wallet_record_id;
use cove_util::result_ext::ResultExt as _;

use super::Error;
use crate::manager::cloud_backup_manager::LifecycleCapability;
use crate::wallet::metadata::WalletId;

mod compat;
mod compatibility;
pub(crate) mod restore_activation;
mod state;
mod tables;
#[cfg(test)]
pub(crate) mod test_support;

pub(crate) use compat::ensure_table_type_compatibility;
pub use state::{
    CloudBackupRecordKey, CloudBlobConfirmedState, CloudBlobDirtyState, CloudBlobFailedState,
    CloudBlobUploadedPendingConfirmationState, CloudBlobUploadingState, CloudStorageIssue,
    DriveAccountSwitchId, PersistedBackupSyncState, PersistedBackupVerificationState,
    PersistedCloudBackupState, PersistedCloudBackupStatus, PersistedCloudBackupTransition,
    PersistedCloudBlobState, PersistedCloudBlobSyncState, PersistedConfiguredCloudBackup,
    PersistedDeepVerificationReport, PersistedDisableDisposition, PersistedDisablingCloudBackup,
    PersistedDriveAccountSwitch, PersistedDriveAccountSwitchPhase,
    PersistedDriveAccountSwitchState, PersistedHealNotice, PersistedPasskeyState,
    PersistedPendingSourceDelete, PersistedPendingVerificationCompletion,
    PersistedPendingVerificationUpload, PersistedRestoreAllMarker, PersistedSourceReplacement,
    PersistedVerificationRequirement, PersistedWalletVerificationIssues,
};
pub(crate) use tables::{CLOUD_BACKUP_STATE_TABLE, CLOUD_BLOB_SYNC_STATE_TABLE};

const CURRENT_KEY: &str = "current";

#[derive(Debug, Clone)]
pub struct CloudBackupStateTable {
    db: Arc<RedbDatabase>,
}

pub(crate) struct CommittedCloudBackupStateMutation<T> {
    pub(crate) outcome: T,
    pub(crate) state: PersistedCloudBackupState,
}

impl CloudBackupStateTable {
    pub fn new(db: Arc<RedbDatabase>, write_txn: &WriteTransaction) -> Self {
        write_txn
            .open_table(CLOUD_BACKUP_STATE_TABLE)
            .expect("failed to create cloud backup state table");

        Self { db }
    }

    pub fn get(&self) -> Result<PersistedCloudBackupState, Error> {
        // a test can fail reads of the record, as a transient redb read error would
        #[cfg(test)]
        Self::take_read_fault()?;

        let read_txn = self.db.begin_read().map_err_str(Error::DatabaseAccess)?;
        let table =
            read_txn.open_table(CLOUD_BACKUP_STATE_TABLE).map_err_str(Error::TableAccess)?;

        Ok(table
            .get(CURRENT_KEY)
            .map_err_str(Error::TableAccess)?
            .map(|value| value.value())
            .unwrap_or_default())
    }

    /// Read, change and write the record in one transaction
    ///
    /// Only the lifecycle owner holds a capability, so this is the owner's write route
    pub(crate) fn mutate<T>(
        &self,
        _owner: &LifecycleCapability,
        mutation: impl FnOnce(&mut PersistedCloudBackupState) -> T,
    ) -> Result<CommittedCloudBackupStateMutation<T>, Error> {
        let write_txn = self.db.begin_write().map_err_str(Error::DatabaseAccess)?;

        let (outcome, state) = {
            let mut table =
                write_txn.open_table(CLOUD_BACKUP_STATE_TABLE).map_err_str(Error::TableAccess)?;
            let mut state = table
                .get(CURRENT_KEY)
                .map_err_str(Error::TableAccess)?
                .map(|value| value.value())
                .unwrap_or_default();
            let outcome = mutation(&mut state);

            // a test can fail this write before it commits; the transaction then aborts
            #[cfg(test)]
            Self::take_write_fault(&state)?;

            table.insert(CURRENT_KEY, &state).map_err_str(Error::TableAccess)?;
            (outcome, state)
        };

        write_txn.commit().map_err_str(Error::DatabaseAccess)?;

        Ok(CommittedCloudBackupStateMutation { outcome, state })
    }
}

#[derive(Debug, Clone)]
pub struct CloudBlobSyncStateTable {
    db: Arc<RedbDatabase>,
}

impl CloudBlobSyncStateTable {
    pub fn new(db: Arc<RedbDatabase>, write_txn: &WriteTransaction) -> Self {
        write_txn
            .open_table(CLOUD_BLOB_SYNC_STATE_TABLE)
            .expect("failed to create cloud blob sync state table");

        Self { db }
    }

    pub fn get(&self, record_id: &str) -> Result<Option<PersistedCloudBlobSyncState>, Error> {
        let read_txn = self.db.begin_read().map_err_str(Error::DatabaseAccess)?;
        let table =
            read_txn.open_table(CLOUD_BLOB_SYNC_STATE_TABLE).map_err_str(Error::TableAccess)?;

        Ok(table.get(record_id).map_err_str(Error::TableAccess)?.map(|value| value.value()))
    }

    pub fn list(&self) -> Result<Vec<PersistedCloudBlobSyncState>, Error> {
        let read_txn = self.db.begin_read().map_err_str(Error::DatabaseAccess)?;
        let table =
            read_txn.open_table(CLOUD_BLOB_SYNC_STATE_TABLE).map_err_str(Error::TableAccess)?;

        let mut states = Vec::new();
        let iter = table.iter().map_err_str(Error::TableAccess)?;
        for entry in iter {
            let (_, value) = entry.map_err_str(Error::TableAccess)?;
            states.push(value.value());
        }

        Ok(states)
    }

    pub fn set(&self, value: &PersistedCloudBlobSyncState) -> Result<(), Error> {
        let write_txn = self.db.begin_write().map_err_str(Error::DatabaseAccess)?;

        {
            let mut table = write_txn
                .open_table(CLOUD_BLOB_SYNC_STATE_TABLE)
                .map_err_str(Error::TableAccess)?;
            table.insert(value.record_id(), value).map_err_str(Error::TableAccess)?;
        }

        write_txn.commit().map_err_str(Error::DatabaseAccess)?;

        Ok(())
    }

    /// Records a wallet change at `changed_at` as a row waiting to upload
    ///
    /// A change made in the same second as the one already waiting gets a later time, so its row
    /// differs and a writer that read the earlier row can't replace it
    pub(crate) fn record_wallet_change(
        &self,
        namespace_id: String,
        wallet_id: WalletId,
        changed_at: u64,
    ) -> Result<(), Error> {
        let write_txn = self.db.begin_write().map_err_str(Error::DatabaseAccess)?;

        {
            let mut table = write_txn
                .open_table(CLOUD_BLOB_SYNC_STATE_TABLE)
                .map_err_str(Error::TableAccess)?;

            let record_id = wallet_record_id(wallet_id.as_ref());
            let waiting =
                table.get(record_id.as_str()).map_err_str(Error::TableAccess)?.and_then(|stored| {
                    match stored.value().state {
                        PersistedCloudBlobState::Dirty(dirty) => Some(dirty.changed_at),
                        _ => None,
                    }
                });
            let changed_at =
                waiting.map_or(changed_at, |waiting| changed_at.max(waiting.saturating_add(1)));

            let change =
                PersistedCloudBlobSyncState::dirty_wallet(namespace_id, wallet_id, changed_at);
            table.insert(change.record_id(), &change).map_err_str(Error::TableAccess)?;
        }
        write_txn.commit().map_err_str(Error::DatabaseAccess)?;

        Ok(())
    }

    /// Inserts `value` only when no row holds its record, so it never replaces another writer's
    pub fn set_if_absent(&self, value: &PersistedCloudBlobSyncState) -> Result<bool, Error> {
        let write_txn = self.db.begin_write().map_err_str(Error::DatabaseAccess)?;

        {
            let mut table = write_txn
                .open_table(CLOUD_BLOB_SYNC_STATE_TABLE)
                .map_err_str(Error::TableAccess)?;

            if table.get(value.record_id()).map_err_str(Error::TableAccess)?.is_some() {
                return Ok(false);
            }

            table.insert(value.record_id(), value).map_err_str(Error::TableAccess)?;
        }
        write_txn.commit().map_err_str(Error::DatabaseAccess)?;

        Ok(true)
    }

    pub fn set_if_current(
        &self,
        current: &PersistedCloudBlobSyncState,
        next: &PersistedCloudBlobSyncState,
    ) -> Result<bool, Error> {
        debug_assert_eq!(current.record_id(), next.record_id());

        let write_txn = self.db.begin_write().map_err_str(Error::DatabaseAccess)?;

        {
            let mut table = write_txn
                .open_table(CLOUD_BLOB_SYNC_STATE_TABLE)
                .map_err_str(Error::TableAccess)?;

            let matches_current = table
                .get(current.record_id())
                .map_err_str(Error::TableAccess)?
                .map(|stored| stored.value() == *current)
                .unwrap_or(false);

            if !matches_current {
                return Ok(false);
            }

            table.insert(next.record_id(), next).map_err_str(Error::TableAccess)?;
        }
        write_txn.commit().map_err_str(Error::DatabaseAccess)?;

        Ok(true)
    }

    /// Writes `next` only while its record's row is still `current` and Cloud Backup still waits on
    /// `completion`
    ///
    /// Both are checked in the transaction that writes, so a row never comes back after Turn Off
    /// and never replaces one that a newer backup or a wallet change wrote
    pub(crate) fn set_while_confirming(
        &self,
        completion: &PersistedPendingVerificationCompletion,
        current: Option<&PersistedCloudBlobSyncState>,
        next: &PersistedCloudBlobSyncState,
    ) -> Result<bool, Error> {
        debug_assert!(current.is_none_or(|current| current.record_id() == next.record_id()));

        let write_txn = self.db.begin_write().map_err_str(Error::DatabaseAccess)?;

        {
            let states =
                write_txn.open_table(CLOUD_BACKUP_STATE_TABLE).map_err_str(Error::TableAccess)?;
            let state = states
                .get(CURRENT_KEY)
                .map_err_str(Error::TableAccess)?
                .map(|value| value.value())
                .unwrap_or_default();

            // a Turn Off in progress still carries the completion of the backup it deletes
            if state.disabling().is_some()
                || state.pending_verification_completion() != Some(completion)
            {
                return Ok(false);
            }

            let mut rows = write_txn
                .open_table(CLOUD_BLOB_SYNC_STATE_TABLE)
                .map_err_str(Error::TableAccess)?;
            let stored = rows
                .get(next.record_id())
                .map_err_str(Error::TableAccess)?
                .map(|stored| stored.value());

            if stored.as_ref() != current {
                return Ok(false);
            }

            rows.insert(next.record_id(), next).map_err_str(Error::TableAccess)?;
        }
        write_txn.commit().map_err_str(Error::DatabaseAccess)?;

        Ok(true)
    }

    pub fn delete(&self, record_id: &str) -> Result<(), Error> {
        let write_txn = self.db.begin_write().map_err_str(Error::DatabaseAccess)?;

        {
            let mut table = write_txn
                .open_table(CLOUD_BLOB_SYNC_STATE_TABLE)
                .map_err_str(Error::TableAccess)?;
            table.remove(record_id).map_err_str(Error::TableAccess)?;
        }

        write_txn.commit().map_err_str(Error::DatabaseAccess)?;

        Ok(())
    }

    pub fn delete_all(&self) -> Result<(), Error> {
        let write_txn = self.db.begin_write().map_err_str(Error::DatabaseAccess)?;

        {
            let mut table = write_txn
                .open_table(CLOUD_BLOB_SYNC_STATE_TABLE)
                .map_err_str(Error::TableAccess)?;
            // collect keys before removal because redb iterators borrow table from write_txn,
            // so CLOUD_BLOB_SYNC_STATE_TABLE cannot be mutated while iterating
            let keys = table
                .iter()
                .map_err_str(Error::TableAccess)?
                .map(|entry| {
                    let (key, _) = entry.map_err_str(Error::TableAccess)?;
                    Ok(key.value().to_string())
                })
                .collect::<Result<Vec<_>, Error>>()?;

            for key in keys {
                table.remove(key.as_str()).map_err_str(Error::TableAccess)?;
            }
        }

        write_txn.commit().map_err_str(Error::DatabaseAccess)?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured_state(
        passkey: PersistedPasskeyState,
        verification: PersistedBackupVerificationState,
        last_sync: Option<u64>,
        wallet_count: Option<u32>,
    ) -> PersistedCloudBackupState {
        PersistedCloudBackupState::Configured(PersistedConfiguredCloudBackup {
            passkey,
            verification,
            sync: PersistedBackupSyncState { last_sync, wallet_count },
            pending_verification_completion: None,
            pending_restore_all: None,
            heal_notice: None,
            pending_source_deletes: Vec::new(),
        })
    }

    /// The finishing facts are optional fields, so a record that never had them writes the
    /// same JSON an older build reads, and an older build's record loads as a remote delete
    /// nobody retried by hand
    #[test]
    fn disabling_record_finishing_facts_keep_the_stored_json_compatible() {
        let previous_configured = match configured_state(
            PersistedPasskeyState::Available,
            PersistedBackupVerificationState::NotVerified {
                requested_at: None,
                dismissed_at: None,
            },
            None,
            Some(1),
        ) {
            PersistedCloudBackupState::Configured(configured) => configured,
            _ => unreachable!("configured_state builds a configured record"),
        };
        let mut disabling = PersistedDisablingCloudBackup {
            previous_configured,
            namespace_id: "namespace-1".into(),
            disable_generation: 3,
            started_at: 10,
            delete_started_at: Some(11),
            last_error: None,
            retry_after: None,
            disposition: PersistedDisableDisposition::DeleteRemote,
            try_again_failed: false,
            other_namespace_ids: Default::default(),
        };

        let json = serde_json::to_value(&disabling).unwrap();
        assert!(json.get("disposition").is_none(), "{json}");
        assert!(json.get("try_again_failed").is_none(), "{json}");
        assert!(json.get("other_namespace_ids").is_none(), "{json}");
        let older: PersistedDisablingCloudBackup = serde_json::from_value(json).unwrap();
        assert_eq!(older, disabling);

        disabling.disposition = PersistedDisableDisposition::LocalOnly;
        disabling.try_again_failed = true;
        disabling.other_namespace_ids = ["namespace-2".to_owned()].into();
        let json = serde_json::to_string(&disabling).unwrap();
        let read: PersistedDisablingCloudBackup = serde_json::from_str(&json).unwrap();
        assert_eq!(read, disabling);
    }

    #[test]
    fn pending_restore_all_marker_requires_configured_state() {
        let marker = PersistedRestoreAllMarker { namespace_id: "namespace-1".into() };
        let mut disabled = PersistedCloudBackupState::Disabled;

        assert!(!disabled.replace_pending_restore_all(marker));
        assert!(disabled.pending_restore_all().is_none());
        assert!(!disabled.clear_pending_restore_all());
    }

    #[test]
    fn pending_restore_all_marker_replaces_and_clears() {
        let mut state = configured_state(
            PersistedPasskeyState::Available,
            PersistedBackupVerificationState::NotVerified {
                requested_at: None,
                dismissed_at: None,
            },
            None,
            Some(2),
        );
        let first = PersistedRestoreAllMarker { namespace_id: "namespace-1".into() };
        let second = PersistedRestoreAllMarker { namespace_id: "namespace-2".into() };

        assert!(state.replace_pending_restore_all(first));
        assert!(state.replace_pending_restore_all(second.clone()));
        assert_eq!(state.pending_restore_all(), Some(&second));
        assert!(state.clear_pending_restore_all());
        assert!(state.pending_restore_all().is_none());
        assert!(!state.clear_pending_restore_all());
    }

    /// One entry per source: a later entry for the same source replaces the earlier one, and a
    /// clear of the earlier one leaves the later in place
    #[test]
    fn pending_source_delete_replaces_by_source_and_clears_only_the_stored_entry() {
        let mut state = configured_state(
            PersistedPasskeyState::Available,
            PersistedBackupVerificationState::NotVerified {
                requested_at: None,
                dismissed_at: None,
            },
            None,
            Some(2),
        );
        let pending = |record_id: &str| PersistedPendingSourceDelete {
            source_namespace_id: "source-1".into(),
            active_namespace_id: "namespace-1".into(),
            replacements: vec![PersistedSourceReplacement {
                source_record_id: record_id.into(),
                replacement_record_id: record_id.into(),
                revision_hash: "revision-1".into(),
            }],
        };

        assert!(state.replace_pending_source_delete(pending("wallet-1")));
        assert!(state.replace_pending_source_delete(pending("wallet-2")));
        assert_eq!(state.pending_source_deletes(), [pending("wallet-2")]);
        assert!(!state.clear_pending_source_delete(&pending("wallet-1")));
        assert!(state.clear_pending_source_delete(&pending("wallet-2")));
        assert!(state.pending_source_deletes().is_empty());

        let mut disabled = PersistedCloudBackupState::Disabled;
        assert!(!disabled.replace_pending_source_delete(pending("wallet-1")));
        assert!(disabled.pending_source_deletes().is_empty());
    }

    #[test]
    fn enabling_preserves_pending_restore_all_marker() {
        let marker = PersistedRestoreAllMarker { namespace_id: "namespace-1".into() };
        let mut state = configured_state(
            PersistedPasskeyState::Available,
            PersistedBackupVerificationState::NotVerified {
                requested_at: None,
                dismissed_at: None,
            },
            None,
            Some(2),
        );
        assert!(state.replace_pending_restore_all(marker.clone()));

        assert!(state.record_successful_sync(20, 3));

        assert_eq!(state.pending_restore_all(), Some(&marker));
    }

    #[test]
    fn successful_sync_updates_configured_payload_without_finishing_disable_transition() {
        let mut state = configured_state(
            PersistedPasskeyState::Available,
            PersistedBackupVerificationState::NotVerified {
                requested_at: None,
                dismissed_at: None,
            },
            Some(10),
            Some(2),
        );
        let PersistedCloudBackupState::Configured(previous_configured) = state.clone() else {
            panic!("configured fixture");
        };
        state = PersistedCloudBackupState::disabling_transition(PersistedDisablingCloudBackup {
            previous_configured,
            namespace_id: "namespace".into(),
            disable_generation: 7,
            started_at: 20,
            delete_started_at: Some(20),
            last_error: None,
            retry_after: None,
            disposition: PersistedDisableDisposition::DeleteRemote,
            try_again_failed: false,
            other_namespace_ids: Default::default(),
        });

        assert!(state.record_successful_sync(30, 3));

        assert!(state.disabling().is_some());
        assert_eq!(state.last_sync(), Some(30));
        assert_eq!(state.wallet_count(), Some(3));
        assert_eq!(state.disabling().map(|disabling| disabling.disable_generation), Some(7));
    }

    #[test]
    fn verification_prompt_requires_newer_request() {
        let state = configured_state(
            PersistedPasskeyState::Available,
            PersistedBackupVerificationState::Required {
                reason: PersistedVerificationRequirement::Unknown,
                last_verified_at: None,
                requested_at: Some(20),
                dismissed_at: Some(10),
            },
            None,
            None,
        );

        assert!(state.should_prompt_verification());
    }

    #[test]
    fn verification_prompt_respects_dismissal() {
        let state = configured_state(
            PersistedPasskeyState::Available,
            PersistedBackupVerificationState::Required {
                reason: PersistedVerificationRequirement::Unknown,
                last_verified_at: None,
                requested_at: Some(20),
                dismissed_at: Some(20),
            },
            None,
            None,
        );

        assert!(!state.should_prompt_verification());
    }
}
