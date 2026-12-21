use redb::{ReadableTable as _, TableDefinition};
use std::sync::Arc;
use tracing::{debug, error};

use cove_util::result_ext::ResultExt as _;

use super::Error;

use crate::transaction::{TxId, fee_bump::FeeBumpConfirmContext};
use cove_types::WalletId;
use cove_types::confirm::ConfirmDetails;
use cove_types::redb::Json;

pub const MAIN_TABLE: TableDefinition<TxId, Json<UnsignedTransactionRecord>> =
    TableDefinition::new("unsigned_transactions");

pub const BY_WALLET_TABLE: TableDefinition<WalletId, Vec<TxId>> =
    TableDefinition::new("unsigned_transactions_by_wallet");

#[derive(Debug, Clone, uniffi::Object)]
pub struct UnsignedTransactionsTable {
    db: Arc<redb::Database>,
}

type Result<T, E = UnsignedTransactionsTableError> = std::result::Result<T, E>;

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Error, thiserror::Error)]
#[uniffi::export(Display)]
pub enum UnsignedTransactionsTableError {
    #[error("failed to save unconfirmed transaction: {0}")]
    Save(String),

    #[error("failed to get unconfirmed transaction: {0}")]
    Read(String),

    #[error("no record found")]
    NoRecordFound,
}

#[derive(
    Debug, Clone, Hash, Eq, PartialEq, serde::Serialize, serde::Deserialize, uniffi::Object,
)]
pub struct UnsignedTransactionRecord {
    pub wallet_id: WalletId,
    pub tx_id: TxId,
    pub confirm_details: ConfirmDetails,
    pub created_at: u64,

    /// Older drafts have no owner that can replace them from an active send
    #[serde(default)]
    pub(crate) draft_id: Option<DraftId>,

    /// The pending send this draft replaces when it is a fee bump; records saved before fee
    /// bumps existed have none
    #[serde(default)]
    pub fee_bump: Option<FeeBumpConfirmContext>,
}

/// Identity of one insertion, independent of the transaction and its timestamp
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct DraftId([u8; 16]);

impl DraftId {
    pub(crate) fn new() -> Self {
        Self(rand::random())
    }
}

/// Distinguish an ownership conflict from a storage failure before crossing the FFI boundary
#[derive(Debug, thiserror::Error)]
pub(crate) enum DraftSaveError {
    #[error("another wallet owns this transaction")]
    WalletConflict,
    #[error(transparent)]
    Database(#[from] Error),
    #[error(transparent)]
    Table(#[from] UnsignedTransactionsTableError),
}

impl From<DraftSaveError> for Error {
    fn from(error: DraftSaveError) -> Self {
        match error {
            DraftSaveError::Database(error) => error,
            DraftSaveError::Table(error) => error.into(),
            DraftSaveError::WalletConflict => {
                UnsignedTransactionsTableError::Save(error.to_string()).into()
            }
        }
    }
}

/// Whether the caller created this draft and owns its replacement
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DraftSave {
    New(DraftId),
    Existing(Option<DraftId>),
}

impl UnsignedTransactionsTable {
    pub fn new(db: Arc<redb::Database>, write_txn: &redb::WriteTransaction) -> Self {
        // create table if it doesn't exist
        write_txn.open_table(MAIN_TABLE).expect("failed to create table");

        write_txn.open_table(BY_WALLET_TABLE).expect("failed to create table");

        Self { db }
    }

    pub fn get_tx(&self, tx_id: &TxId) -> Result<Option<UnsignedTransactionRecord>, Error> {
        self.get(tx_id)
    }

    /// Save a record and add it to its wallet's index in one write transaction
    ///
    /// Wallet actor pruning deletes records concurrently with send flow saves, so the index
    /// read and write must not span separate transactions
    pub(crate) fn save_tx(
        &self,
        mut record: UnsignedTransactionRecord,
    ) -> Result<DraftSave, DraftSaveError> {
        let tx_id = record.tx_id;
        let id = DraftId::new();
        record.draft_id = Some(id);
        let write_txn = self.db.begin_write().map_err_str(Error::DatabaseAccess)?;

        {
            let mut main = write_txn.open_table(MAIN_TABLE).map_err_str(Error::TableAccess)?;
            if let Some(existing) =
                main.get(tx_id).map_err_str(UnsignedTransactionsTableError::Read)?
            {
                let existing = existing.value();
                if existing.wallet_id != record.wallet_id {
                    return Err(DraftSaveError::WalletConflict);
                }

                return Ok(DraftSave::Existing(existing.draft_id));
            }

            let mut by_wallet =
                write_txn.open_table(BY_WALLET_TABLE).map_err_str(Error::TableAccess)?;

            let mut wallet_tx_ids = by_wallet
                .get(&record.wallet_id)
                .map_err_str(UnsignedTransactionsTableError::Read)?
                .map(|value| value.value())
                .unwrap_or_default();

            if !wallet_tx_ids.contains(&tx_id) {
                wallet_tx_ids.push(tx_id);
            }

            by_wallet
                .insert(&record.wallet_id, wallet_tx_ids)
                .map_err_str(UnsignedTransactionsTableError::Save)?;

            main.insert(tx_id, record).map_err_str(UnsignedTransactionsTableError::Save)?;
        }

        write_txn.commit().map_err_str(Error::DatabaseAccess)?;

        Ok(DraftSave::New(id))
    }

    /// Delete only the exact row a send or a prune inspected
    pub(crate) fn delete_draft(
        &self,
        wallet: &WalletId,
        tx_id: &TxId,
        id: Option<DraftId>,
    ) -> Result<Option<UnsignedTransactionRecord>, Error> {
        self.remove_matching(tx_id, |row| &row.wallet_id == wallet && row.draft_id == id)
    }

    /// Delete a draft explicitly selected by the user in this wallet
    pub(crate) fn delete_for_wallet(
        &self,
        wallet: &WalletId,
        tx_id: &TxId,
    ) -> Result<UnsignedTransactionRecord, Error> {
        self.remove_matching(tx_id, |row| &row.wallet_id == wallet)?
            .ok_or_else(|| UnsignedTransactionsTableError::NoRecordFound.into())
    }

    fn remove_matching(
        &self,
        tx_id: &TxId,
        matches: impl FnOnce(&UnsignedTransactionRecord) -> bool,
    ) -> Result<Option<UnsignedTransactionRecord>, Error> {
        let write_txn = self.db.begin_write().map_err_str(Error::DatabaseAccess)?;

        let removed = {
            let mut main = write_txn.open_table(MAIN_TABLE).map_err_str(Error::TableAccess)?;

            let Some(record) = main
                .get(tx_id)
                .map_err_str(UnsignedTransactionsTableError::Read)?
                .map(|row| row.value())
            else {
                return Ok(None);
            };

            if !matches(&record) {
                return Ok(None);
            }

            main.remove(tx_id).map_err_str(UnsignedTransactionsTableError::Save)?;
            record
        };

        {
            let mut by_wallet =
                write_txn.open_table(BY_WALLET_TABLE).map_err_str(Error::TableAccess)?;

            let mut wallet_tx_ids = by_wallet
                .get(&removed.wallet_id)
                .map_err_str(UnsignedTransactionsTableError::Read)?
                .map(|value| value.value())
                .unwrap_or_default();

            wallet_tx_ids.retain(|id| id != tx_id);
            by_wallet
                .insert(&removed.wallet_id, wallet_tx_ids)
                .map_err_str(UnsignedTransactionsTableError::Save)?;
        }

        write_txn.commit().map_err_str(Error::DatabaseAccess)?;

        Ok(Some(removed))
    }

    pub fn get_by_wallet_id(
        &self,
        key: &WalletId,
    ) -> Result<Vec<UnsignedTransactionRecord>, Error> {
        // a concurrent prune or save cannot change the rows between index and record reads
        let read = self.db.begin_read().map_err_str(Error::DatabaseAccess)?;
        let by_wallet = read.open_table(BY_WALLET_TABLE).map_err_str(Error::TableAccess)?;
        let main = read.open_table(MAIN_TABLE).map_err_str(Error::TableAccess)?;
        let Some(ids) = by_wallet.get(key).map_err_str(UnsignedTransactionsTableError::Read)?
        else {
            return Ok(Vec::new());
        };

        let mut records = Vec::new();
        for id in ids.value() {
            if let Some(row) = main.get(id).map_err_str(UnsignedTransactionsTableError::Read)? {
                let record = row.value();
                if &record.wallet_id == key {
                    records.push(record);
                }
            }
        }

        Ok(records)
    }

    /// Remove every unsigned transaction that belongs to a wallet
    ///
    /// Wallet deletion owns this call so PSBT data does not outlive its wallet
    pub(crate) fn delete_by_wallet_id(&self, wallet_id: &WalletId) -> Result<(), Error> {
        let write_txn = self.db.begin_write().map_err_str(Error::DatabaseAccess)?;

        let removed_tx_ids = {
            let mut by_wallet =
                write_txn.open_table(BY_WALLET_TABLE).map_err_str(Error::TableAccess)?;

            by_wallet
                .remove(wallet_id)
                .map_err_str(UnsignedTransactionsTableError::Save)?
                .map(|value| value.value())
        };

        let Some(tx_ids) = removed_tx_ids else {
            write_txn.abort().map_err_str(Error::DatabaseAccess)?;
            return Ok(());
        };

        {
            let mut main = write_txn.open_table(MAIN_TABLE).map_err_str(Error::TableAccess)?;
            for tx_id in &tx_ids {
                let owned = main
                    .get(tx_id)
                    .map_err_str(UnsignedTransactionsTableError::Read)?
                    .is_some_and(|row| &row.value().wallet_id == wallet_id);
                if owned {
                    main.remove(tx_id).map_err_str(UnsignedTransactionsTableError::Save)?;
                }
            }
        }

        write_txn.commit().map_err_str(Error::DatabaseAccess)?;

        Ok(())
    }

    fn get(&self, key: &TxId) -> Result<Option<UnsignedTransactionRecord>, Error> {
        let read_txn = self.db.begin_read().map_err_str(Error::DatabaseAccess)?;

        let table = read_txn.open_table(MAIN_TABLE).map_err_str(Error::TableAccess)?;

        let value = table
            .get(key)
            .map_err_str(UnsignedTransactionsTableError::Read)?
            .map(|value| value.value());

        Ok(value)
    }
}

// MARK: uniffi impls
#[uniffi::export]
impl UnsignedTransactionsTable {
    #[uniffi::method(name = "getTx")]
    pub fn _get_tx(&self, tx_id: Arc<TxId>) -> Option<Arc<UnsignedTransactionRecord>> {
        debug!("getTx: {tx_id:?}");

        // callers only see None, so a read failure must be logged here to stay distinct from a
        // missing record
        match self.get(&tx_id) {
            Ok(record) => record.map(Arc::new),
            Err(error) => {
                error!("unable to read unsigned transaction {tx_id:?}: {error}");
                None
            }
        }
    }

    #[uniffi::method(name = "getTxThrow")]
    pub fn _get_tx_throw(&self, tx_id: Arc<TxId>) -> Result<Arc<UnsignedTransactionRecord>> {
        debug!("getTxThrow: {tx_id:?}");
        self.get(&tx_id)
            .map_err_str(UnsignedTransactionsTableError::Read)?
            .ok_or(UnsignedTransactionsTableError::NoRecordFound)
            .map(Arc::new)
    }
}

#[uniffi::export]
impl UnsignedTransactionRecord {
    #[uniffi::method]
    pub fn wallet_id(&self) -> WalletId {
        self.wallet_id.clone()
    }

    #[uniffi::method]
    pub const fn tx_id(&self) -> TxId {
        self.tx_id
    }

    #[uniffi::method]
    pub fn confirm_details(&self) -> ConfirmDetails {
        self.confirm_details.clone()
    }

    #[uniffi::method]
    pub const fn created_at(&self) -> u64 {
        self.created_at
    }

    /// What the draft replaces when it is a fee bump, for the confirm route its signed
    /// transaction returns to
    #[uniffi::method]
    pub fn fee_bump(&self) -> Option<FeeBumpConfirmContext> {
        self.fee_bump.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::{DraftSave, UnsignedTransactionRecord, UnsignedTransactionsTable};
    use crate::transaction::TxId;
    use cove_types::WalletId;

    fn test_table() -> (tempfile::TempDir, UnsignedTransactionsTable) {
        let tmp = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(redb::Database::create(tmp.path().join("test.redb")).unwrap());
        let write_txn = db.begin_write().unwrap();
        let table = UnsignedTransactionsTable::new(db, &write_txn);
        write_txn.commit().unwrap();

        (tmp, table)
    }

    fn insert(table: &UnsignedTransactionsTable, draft: &mut UnsignedTransactionRecord) {
        let DraftSave::New(id) = table.save_tx(draft.clone()).unwrap() else {
            panic!("draft must be new");
        };
        draft.draft_id = Some(id);
    }

    #[test]
    fn formal_only_the_current_lifetime_can_remove_a_draft() {
        let (_tmp, table) = test_table();
        let mut draft = record(&WalletId::preview_new_random());
        insert(&table, &mut draft);
        let original = draft.draft_id;
        assert_eq!(table.save_tx(draft.clone()).unwrap(), DraftSave::Existing(original));
        table.delete_for_wallet(&draft.wallet_id, &draft.tx_id).unwrap();
        insert(&table, &mut draft);
        assert_ne!(draft.draft_id, original);
        assert!(table.delete_draft(&draft.wallet_id, &draft.tx_id, original).unwrap().is_none());
        assert_eq!(table.get_tx(&draft.tx_id).unwrap(), Some(draft));
    }

    fn record(wallet_id: &WalletId) -> UnsignedTransactionRecord {
        UnsignedTransactionRecord {
            wallet_id: wallet_id.clone(),
            tx_id: TxId::preview_new(),
            confirm_details: cove_types::confirm::confirm_details_preview_new(),
            draft_id: None,
            created_at: 0,
            fee_bump: None,
        }
    }

    #[test]
    fn formal_draft_encodings_preserve_fee_bumps_and_psbts() {
        use crate::database::cbor::Cbor;
        use crate::transaction::{Amount, FeeRate, fee_bump::FeeBumpConfirmContext};
        use cove_types::{psbt::Psbt, redb::Json};
        use redb::Value as _;

        let (_tmp, table) = test_table();
        let wallet = WalletId::preview_new_random();

        for (index, created_at) in [0, 1, u32::MAX.into(), u64::MAX].into_iter().enumerate() {
            let mut draft = record(&wallet);
            draft.created_at = created_at;
            let psbt = &mut draft.confirm_details.psbt;
            psbt.0.unsigned_tx.input[0].previous_output.vout = index.try_into().unwrap();
            draft.tx_id = psbt.tx_id();
            assert_eq!(Psbt::decode(&psbt.0.serialize()).unwrap(), *psbt);
            assert_eq!(TxId::from_bytes(TxId::as_bytes(&draft.tx_id)), draft.tx_id);

            if index > 0 {
                draft.fee_bump = Some(FeeBumpConfirmContext {
                    replaces: TxId::preview_new().into(),
                    previous_fee: Amount::from_sat(500).into(),
                    previous_fee_rate: FeeRate::from_sat_per_vb(2.5).into(),
                    recipient_receives_less: (index > 1).then(|| Amount::ONE_SAT.into()),
                });
            }

            insert(&table, &mut draft);
            type Stored = Json<UnsignedTransactionRecord>;
            assert_eq!(Stored::from_bytes(&Stored::as_bytes(&draft)), draft);
            type Binary = Cbor<UnsignedTransactionRecord>;
            assert_eq!(Binary::from_bytes(&Binary::as_bytes(&draft)), draft);
            assert_eq!(table.get_tx(&draft.tx_id).unwrap().as_ref(), Some(&draft));
        }

        assert_eq!(table.get_by_wallet_id(&wallet).unwrap().len(), 4);
    }

    #[test]
    fn formal_outpoint_and_lock_encodings() {
        use crate::database::{Record, cbor::Cbor, key::OutPointKey, record::Timestamps};
        use bip329::OutputRecord;
        use bitcoin::{OutPoint, Txid, hashes::Hash as _};
        use cove_types::redb::Json;
        use redb::Value as _;

        for fill in [0, 1, 127, 128, 255] {
            for vout in [0, 1, 255, 256, 65_535, 65_536, u32::MAX] {
                let outpoint = OutPoint { txid: Txid::from_byte_array([fill; 32]), vout };
                let key = OutPointKey::from(outpoint);
                let bytes = OutPointKey::as_bytes(&key);
                assert_eq!(bytes.as_slice(), bitcoin::consensus::serialize(&outpoint));
                assert_eq!(OutPointKey::from_bytes(&bytes), key);
                assert_eq!(OutPoint::from(cove_types::OutPoint::from(outpoint)), outpoint);

                for spendable in [None, Some(false), Some(true)] {
                    for label in [None, Some("change 👛".to_owned())] {
                        let row = Record::with_timestamps(
                            OutputRecord { ref_: outpoint, label, spendable },
                            Timestamps::new(0, u64::MAX),
                        );

                        type Stored = Cbor<Record<OutputRecord>>;
                        type Export = Json<Record<OutputRecord>>;
                        assert_eq!(Stored::from_bytes(&Stored::as_bytes(&row)), row);
                        assert_eq!(Export::from_bytes(&Export::as_bytes(&row)), row);
                    }
                }
            }
        }
    }

    #[test]
    fn formal_two_saves_that_observed_absence_keep_only_the_first_owner() {
        let (_tmp, table) = test_table();
        let mut first = record(&WalletId::preview_new_random());
        let second = UnsignedTransactionRecord {
            wallet_id: WalletId::preview_new_random(),
            created_at: 1,
            ..first.clone()
        };

        assert_eq!(table.get_tx(&first.tx_id).unwrap(), None);
        assert_eq!(table.get_tx(&second.tx_id).unwrap(), None);
        insert(&table, &mut first);
        assert!(matches!(
            table.save_tx(second.clone()),
            Err(super::DraftSaveError::WalletConflict)
        ));

        assert_eq!(table.get_by_wallet_id(&first.wallet_id).unwrap(), [first]);
        assert!(table.get_by_wallet_id(&second.wallet_id).unwrap().is_empty());
    }

    #[test]
    fn formal_stale_wallet_index_cannot_remove_another_wallets_draft() {
        let (_tmp, table) = test_table();
        let mut first = record(&WalletId::preview_new_random());
        let other = WalletId::preview_new_random();
        insert(&table, &mut first);
        let write = table.db.begin_write().unwrap();
        write
            .open_table(super::BY_WALLET_TABLE)
            .unwrap()
            .insert(&other, vec![first.tx_id])
            .unwrap();
        write.commit().unwrap();

        table.delete_by_wallet_id(&other).unwrap();
        assert_eq!(table.get_tx(&first.tx_id).unwrap(), Some(first));
        assert!(table.get_by_wallet_id(&other).unwrap().is_empty());
    }

    #[test]
    fn a_draft_saved_before_fee_bumps_existed_loads_as_no_fee_bump() {
        let saved = record(&WalletId::preview_new_random());
        let mut json = serde_json::to_value(&saved).unwrap();
        json.as_object_mut().unwrap().remove("fee_bump").expect("the field is written");
        json.as_object_mut().unwrap().remove("draft_id");

        let loaded: UnsignedTransactionRecord = serde_json::from_value(json).unwrap();

        assert_eq!(loaded.fee_bump, None);
        assert_eq!(loaded.draft_id, None);
        assert_eq!(loaded.confirm_details, saved.confirm_details);
    }

    #[test]
    fn delete_tx_removes_the_record_and_its_wallet_index_entry() {
        let (_tmp, table) = test_table();
        let wallet_id = WalletId::preview_new_random();
        let mut deleted = record(&wallet_id);
        let mut kept = record(&wallet_id);

        insert(&table, &mut deleted);
        insert(&table, &mut kept);

        assert_eq!(table.delete_for_wallet(&wallet_id, &deleted.tx_id).unwrap(), deleted);
        assert_eq!(table.get_by_wallet_id(&wallet_id).unwrap(), vec![kept]);
        assert!(table.delete_for_wallet(&wallet_id, &deleted.tx_id).is_err());
    }

    #[test]
    fn delete_by_wallet_id_removes_only_that_wallets_records() {
        let (_tmp, table) = test_table();
        let deleted = WalletId::preview_new_random();
        let kept = WalletId::preview_new_random();

        let deleted_records = [record(&deleted), record(&deleted)];
        for record in &deleted_records {
            table.save_tx(record.clone()).unwrap();
        }
        let mut kept_record = record(&kept);
        insert(&table, &mut kept_record);

        table.delete_by_wallet_id(&deleted).unwrap();

        assert!(table.get_by_wallet_id(&deleted).unwrap().is_empty());
        for record in &deleted_records {
            assert_eq!(table.get_tx(&record.tx_id).unwrap(), None);
        }
        assert_eq!(table.get_by_wallet_id(&kept).unwrap(), vec![kept_record.clone()]);
        assert_eq!(table.get_tx(&kept_record.tx_id).unwrap(), Some(kept_record));
    }

    #[test]
    fn delete_by_wallet_id_is_a_no_op_for_unknown_wallets() {
        let (_tmp, table) = test_table();
        let kept = WalletId::preview_new_random();
        let mut kept_record = record(&kept);
        insert(&table, &mut kept_record);

        table.delete_by_wallet_id(&WalletId::preview_new_random()).unwrap();

        assert_eq!(table.get_by_wallet_id(&kept).unwrap(), vec![kept_record.clone()]);
        assert_eq!(table.get_tx(&kept_record.tx_id).unwrap(), Some(kept_record));
    }
}
