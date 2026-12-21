pub mod label;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use label::{LabelsTable, accounting::Accounting};
use once_cell::sync::Lazy;
use parking_lot::{Mutex, RwLock};
use redb::{ReadOnlyTable, ReadableTable as _, TableDefinition};
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::{
    network::Network,
    wallet::{WalletAddressType, metadata::WalletId},
};
use cove_common::consts::{WALLET_DATA_DIR, wallet_data_dir_path};
use cove_types::redb::Json;

use crate::manager::wallet_manager::payjoin::PayjoinSessionId;

use ahash::AHashMap as HashMap;
use cove_util::result_ext::ResultExt as _;

#[cfg(debug_assertions)]
use crate::manager::wallet_manager::receive_address::ui_test_refresh_failure;

pub static DATABASE_CONNECTIONS: Lazy<RwLock<HashMap<WalletId, Arc<redb::Database>>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

/// Per-wallet locks so concurrent opens of the same id serialize without blocking other wallets
static DATABASE_OPEN_LOCKS: Lazy<Mutex<HashMap<WalletId, Arc<Mutex<()>>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// Per-wallet gates held while restore cleanup evicts and removes wallet data
static DATABASE_STORAGE_GATES: Lazy<Mutex<HashMap<WalletId, Arc<Mutex<()>>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn database_location(id: &WalletId, location: &Path) -> Result<PathBuf, std::io::Error> {
    let dir = location.join(id.as_str());

    if !dir.exists() {
        std::fs::create_dir_all(&dir)?;
    }

    Ok(dir.join("wallet_data.encrypted.json.redb"))
}

pub(crate) const TABLE: TableDefinition<&'static str, Json<WalletData>> =
    TableDefinition::new("wallet_data.json");

/// Runs `$body` once per table every wallet-data database must contain, binding the table
/// definition to `$table`
///
/// The definitions have different key and value types, so this is a macro instead of a list.
/// Add new tables here so the existence check and creation stay in sync
macro_rules! for_each_required_table {
    ($table:ident => $body:expr) => {{
        {
            let $table = TABLE;
            $body
        }
        {
            let $table = label::ACCOUNTING_TABLE;
            $body
        }
        {
            let $table = label::TXN_TABLE;
            $body
        }
        {
            let $table = label::ADDRESS_TABLE;
            $body
        }
        {
            let $table = label::INPUT_TABLE;
            $body
        }
        {
            let $table = label::OUTPUT_TABLE;
            $body
        }
    }};
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WalletData {
    /// number of addresses scanned
    ScanState(ScanState),
    ReceiveAddressCache(ReceiveAddressCache),
    PayjoinSenderSession(PayjoinSenderSession),
    PayjoinFees(PayjoinFees),
}

#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Enum)]
pub enum WalletDataKey {
    ScanState(WalletAddressType),
    ReceiveAddressCache,
    PayjoinSenderSession,
    PayjoinFees,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, uniffi::Enum)]
pub enum ScanState {
    NotStarted,
    Scanning(ScanningInfo),
    Completed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, uniffi::Record)]
pub struct ScanningInfo {
    pub address_type: WalletAddressType,
    pub count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub struct ReceiveAddressCache {
    pub derivation_index: u32,
    pub first_shown_at_secs: u64,
    pub wallet_id: WalletId,
    pub network: Network,
    pub address_type: WalletAddressType,
}

impl ReceiveAddressCache {
    pub fn with_visible_window_start(mut self, now_secs: u64) -> Self {
        self.first_shown_at_secs = now_secs;
        self
    }
}

/// Consensus-encoded bytes of a bitcoin transaction stored in the database.
///
/// `bitcoin::Transaction` does not implement serde natively; storing the consensus-encoded
/// bytes avoids an orphan-impl problem while keeping the format identical to what is broadcast.
#[derive(
    Debug,
    Clone,
    Serialize,
    Deserialize,
    Eq,
    PartialEq,
    derive_more::From,
    derive_more::Into,
    derive_more::AsRef,
)]
pub struct TransactionBytes(Vec<u8>);

/// Terminal action decided for a payjoin session before the broadcast completes
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub enum PendingAction {
    BroadcastFallback,
    BroadcastProposal { transaction: TransactionBytes },
}

/// Amounts known only while the original and its proposal are available together
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
pub struct PayjoinAmounts {
    /// Recipient amount in the verified original
    #[serde(with = "bitcoin::amount::serde::as_sat")]
    pub requested: bitcoin::Amount,
    /// Fee paid by the sender after any extra change
    #[serde(with = "bitcoin::amount::serde::as_sat")]
    pub sender_fee: bitcoin::Amount,
}

/// Local sender accounting for each broadcast proposal
#[derive(Debug, Clone, Default, Serialize, Deserialize, Eq, PartialEq)]
#[serde(transparent)]
pub struct PayjoinFees(std::collections::BTreeMap<bitcoin::Txid, StoredPayjoinFee>);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
#[serde(untagged)]
enum StoredPayjoinFee {
    Verified(PayjoinAmounts),
    Legacy(u64),
}

/// The verified payment and its exportable transaction facts share one durable write
#[derive(Debug, Clone)]
pub(crate) struct ProposalAccounting {
    pub(crate) amounts: PayjoinAmounts,
    pub(crate) facts: Accounting,
}

/// Event log for an in-flight payjoin sender session, allowing it to survive app restarts
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(from = "StoredPayjoinSenderSession")]
pub struct PayjoinSenderSession {
    /// Identifies the payment in the status the wallet reports for it
    pub session_id: PayjoinSessionId,
    pub events: Vec<String>,
    pub fallback_tx: TransactionBytes,
    pub created_at_secs: Option<u64>,
    pub pending_action: Option<PendingAction>,
    /// The OHTTP relay that carried the session's accepted POST, so a resumed session keeps
    /// sending through it
    ///
    /// Saved in the same write as the event that records the POST as accepted, so it is `None`
    /// only before that or when reading a session from an older build
    pub ohttp_relay: Option<url::Url>,
}

/// A `PayjoinSenderSession` as any build saved it, including those before sessions had an id
#[derive(Deserialize)]
struct StoredPayjoinSenderSession {
    #[serde(default)]
    session_id: Option<PayjoinSessionId>,
    events: Vec<String>,
    fallback_tx: TransactionBytes,
    #[serde(default)]
    created_at_secs: Option<u64>,
    #[serde(default)]
    pending_action: Option<PendingAction>,
    #[serde(default)]
    ohttp_relay: Option<url::Url>,
}

impl From<StoredPayjoinSenderSession> for PayjoinSenderSession {
    fn from(stored: StoredPayjoinSenderSession) -> Self {
        let StoredPayjoinSenderSession {
            session_id,
            events,
            fallback_tx,
            created_at_secs,
            pending_action,
            ohttp_relay,
        } = stored;

        // a record without an id is read again on every poll event and terminal write until
        // one is saved, so its id must come out the same each time
        let session_id = session_id
            .unwrap_or_else(|| PayjoinSessionId::for_legacy_session(fallback_tx.as_ref()));

        Self { session_id, events, fallback_tx, created_at_secs, pending_action, ohttp_relay }
    }
}

#[derive(Debug, Clone, uniffi::Object)]
pub struct WalletDataDb {
    pub id: WalletId,
    pub db: Arc<redb::Database>,
    pub labels: LabelsTable,
    storage: WalletDataStorage,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum WalletDataStorage {
    Persistent,
    /// Private to one caller, outside the process wallet registry and lifecycle
    Isolated,
}

#[derive(Debug, thiserror::Error, uniffi::Error)]
#[uniffi::export(Display)]
pub enum WalletDataError {
    #[error(transparent)]
    WalletLifecycle(#[from] crate::wallet_lifecycle::WalletLifecycleFailure),

    #[error("Unable to access database for wallet {id}, error: {error}")]
    DatabaseAccess { id: WalletId, error: String },

    #[error("Unable to access table for wallet {id}, error: {error}")]
    TableAccess { id: WalletId, error: String },

    #[error("Unable to read: {0}")]
    Read(String),

    #[error("Unable to save: {0}")]
    Save(String),

    #[error("Unsupported database version for wallet {id}: {version}")]
    UnsupportedVersion { id: WalletId, version: super::error::UnsupportedDbVersion },
}

pub type Error = WalletDataError;
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl WalletDataDb {
    /// Gets an existing database or creates a new one
    pub fn new_or_existing(id: WalletId) -> Result<Self> {
        Self::new_with_db_location(id, &WALLET_DATA_DIR)
    }

    /// Creates an ephemeral wallet-data database that never touches the wallet-data directory
    pub(crate) fn new_in_memory(id: WalletId) -> Result<Self> {
        let db = redb::Database::builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .map_err(|error| WalletDataError::DatabaseAccess {
                id: id.clone(),
                error: error.to_string(),
            })?;

        Self::new_with_db(id, Arc::new(db), WalletDataStorage::Isolated)
    }

    fn new_with_db_location(id: WalletId, db_location: &Path) -> Result<Self> {
        let _persistence = crate::wallet_lifecycle::WalletLifecycleCoordinator::global()
            .begin_persistence_operation(id.clone())?;
        let storage_gate = wallet_data_storage_gate(&id);
        let _storage_guard = storage_gate.lock();
        let db = get_or_create_database_locked(&id, db_location)?;
        Self::new_with_db(id, db, WalletDataStorage::Persistent)
    }

    fn new_with_db(
        id: WalletId,
        db: Arc<redb::Database>,
        storage: WalletDataStorage,
    ) -> Result<Self> {
        // opening an existing wallet only needs a read, so the write transaction (and its commit)
        // is reserved for first open or when a required table is missing
        let migrated =
            !Self::required_tables_exist(&id, &db)? && Self::create_required_tables(&id, &db)?;

        let labels = LabelsTable::new(id.clone(), db.clone());
        let wallet = Self { id, db, labels, storage };
        if migrated {
            crate::label_manager::LabelManager::new_with_db(wallet.clone())
                .mark_cloud_backup_dirty();
        }

        Ok(wallet)
    }

    fn required_tables_exist(id: &WalletId, db: &redb::Database) -> Result<bool> {
        let read_txn = db
            .begin_read()
            .map_err_str(|error| WalletDataError::DatabaseAccess { id: id.clone(), error })?;

        for_each_required_table!(table => {
            match read_txn.open_table(table) {
                Ok(_) => {}
                Err(redb::TableError::TableDoesNotExist(_)) => return Ok(false),
                Err(e) => {
                    return Err(e).map_err_str(|error| WalletDataError::TableAccess {
                        id: id.clone(),
                        error,
                    });
                }
            }
        });

        Ok(true)
    }

    fn create_required_tables(id: &WalletId, db: &redb::Database) -> Result<bool> {
        let mut migrated = false;
        let write_txn = db
            .begin_write()
            .map_err_str(|error| WalletDataError::DatabaseAccess { id: id.clone(), error })?;

        for_each_required_table!(table => {
            write_txn
                .open_table(table)
                .map_err_str(|error| WalletDataError::TableAccess { id: id.clone(), error })?;
        });

        // migrate the old shares in the same commit that creates the accounting table
        let legacy = write_txn
            .open_table(TABLE)
            .map_err_str(Error::Save)?
            .get(WalletDataKey::PayjoinFees.as_str())
            .map_err_str(Error::Save)?
            .map(|row| row.value());

        if let Some(WalletData::PayjoinFees(fees)) = legacy {
            let mut table =
                write_txn.open_table(label::ACCOUNTING_TABLE).map_err_str(Error::Save)?;

            for (id, entry) in fees.0 {
                let share = match entry {
                    StoredPayjoinFee::Verified(amounts) => amounts.sender_fee.to_sat(),
                    StoredPayjoinFee::Legacy(share) => share,
                };

                // another missing table can trigger setup after full accounting was saved
                let key = cove_types::TxId::from(id);
                if table.get(key).map_err_str(Error::Read)?.is_none() {
                    table
                        .insert(key, Accounting::legacy_payjoin(share))
                        .map_err_str(Error::Save)?;
                    migrated = true;
                }
            }
        }

        write_txn
            .commit()
            .map_err_str(|error| WalletDataError::DatabaseAccess { id: id.clone(), error })?;

        Ok(migrated)
    }

    pub(crate) const fn is_isolated(&self) -> bool {
        matches!(self.storage, WalletDataStorage::Isolated)
    }

    pub fn get_scan_state(&self, address_type: WalletAddressType) -> Result<Option<ScanState>> {
        let key = WalletDataKey::ScanState(address_type);
        let value = self.get(key)?;

        let Some(WalletData::ScanState(scan_state)) = value else {
            return Ok(None);
        };

        Ok(Some(scan_state))
    }

    pub fn set_scan_state(
        &self,
        type_: WalletAddressType,
        scan_state: impl Into<ScanState>,
    ) -> Result<()> {
        let scan_state = scan_state.into();
        debug!("setting scan state for {type_:?}, scan_state: {scan_state:?}");

        let key = WalletDataKey::ScanState(type_);
        let value = WalletData::ScanState(scan_state);

        self.set(key, value)
    }

    pub fn get_receive_address_cache(&self) -> Result<Option<ReceiveAddressCache>> {
        let value = self.get(WalletDataKey::ReceiveAddressCache)?;

        let Some(WalletData::ReceiveAddressCache(cache)) = value else {
            return Ok(None);
        };

        Ok(Some(cache))
    }

    pub fn set_receive_address_cache(&self, cache: ReceiveAddressCache) -> Result<()> {
        #[cfg(debug_assertions)]
        if ui_test_refresh_failure::save_fails() {
            return Err(Error::Save(
                "the UI test seam failed the receive address refresh's save".into(),
            ));
        }

        self.set(WalletDataKey::ReceiveAddressCache, WalletData::ReceiveAddressCache(cache))
    }

    pub fn delete_receive_address_cache(&self) -> Result<()> {
        self.delete(WalletDataKey::ReceiveAddressCache)
    }

    /// Stop the Receive screen from showing the address at `derivation_index` again
    ///
    /// Receive's rotation can hand out the address its screen still has cached, such as when
    /// another wallet takes it for a send, so the cache is dropped when it holds that address
    pub fn forget_cached_receive_address(&self, derivation_index: u32) -> Result<()> {
        let cached = self.get_receive_address_cache()?;
        if cached.is_some_and(|cache| cache.derivation_index == derivation_index) {
            self.delete_receive_address_cache()?;
        }

        Ok(())
    }

    pub fn get_payjoin_sender_session(&self) -> Result<Option<PayjoinSenderSession>> {
        let value = self.get(WalletDataKey::PayjoinSenderSession)?;

        let Some(WalletData::PayjoinSenderSession(session)) = value else {
            return Ok(None);
        };

        Ok(Some(session))
    }

    pub fn set_payjoin_sender_session(&self, session: PayjoinSenderSession) -> Result<()> {
        self.set(WalletDataKey::PayjoinSenderSession, WalletData::PayjoinSenderSession(session))
    }

    /// Persist the terminal fallback marker authorized by wallet quiescence
    pub(crate) fn set_terminal_payjoin_fallback(
        &self,
        session: PayjoinSenderSession,
        authority: &crate::wallet_lifecycle::TerminalPayjoinPersistenceAuthority,
    ) -> Result<()> {
        let _persistence = (!self.is_isolated()).then(|| authority.begin(&self.id)).transpose()?;

        self.set_without_lifecycle(
            WalletDataKey::PayjoinSenderSession,
            WalletData::PayjoinSenderSession(session),
        )
    }

    pub fn delete_payjoin_sender_session(&self) -> Result<()> {
        self.delete(WalletDataKey::PayjoinSenderSession)
    }

    /// Returns the original payment and sender fee for a known proposal
    pub(crate) fn payjoin_amounts(&self, txid: bitcoin::Txid) -> Result<Option<PayjoinAmounts>> {
        Ok(match self.payjoin_fees()?.0.get(&txid) {
            Some(StoredPayjoinFee::Verified(amounts)) => Some(*amounts),
            Some(StoredPayjoinFee::Legacy(_)) | None => None,
        })
    }

    /// Saves both amounts before the session can be cleared
    pub(crate) fn save_payjoin_amounts(
        &self,
        txid: bitcoin::Txid,
        proposal: ProposalAccounting,
    ) -> Result<()> {
        let _persistence = (!self.is_isolated())
            .then(|| {
                crate::wallet_lifecycle::WalletLifecycleCoordinator::global()
                    .begin_persistence_operation(self.id.clone())
            })
            .transpose()?;

        let write = self.db.begin_write().map_err_str(Error::Save)?;
        {
            let mut table = write.open_table(TABLE).map_err_str(Error::Save)?;
            let key = WalletDataKey::PayjoinFees.as_str();
            let mut fees = match table.get(key).map_err_str(Error::Read)?.map(|row| row.value()) {
                Some(WalletData::PayjoinFees(fees)) => fees,
                None => PayjoinFees::default(),
                Some(_) => return Err(Error::Read("invalid Payjoin fee record".into())),
            };

            fees.0.insert(txid, StoredPayjoinFee::Verified(proposal.amounts));
            table.insert(key, WalletData::PayjoinFees(fees)).map_err_str(Error::Save)?;
        }

        write
            .open_table(label::ACCOUNTING_TABLE)
            .map_err_str(Error::Save)?
            .insert(cove_types::TxId::from(txid), proposal.facts)
            .map_err_str(Error::Save)?;
        write.commit().map_err_str(Error::Save)
    }

    fn payjoin_fees(&self) -> Result<PayjoinFees> {
        let value = self.get(WalletDataKey::PayjoinFees)?;

        let Some(WalletData::PayjoinFees(fees)) = value else {
            return Ok(PayjoinFees::default());
        };

        Ok(fees)
    }

    fn get(&self, key: WalletDataKey) -> Result<Option<WalletData>> {
        let table = self.read_table()?;

        let value = table.get(key.as_str()).map_err_str(Error::Read)?.map(|value| value.value());

        Ok(value)
    }

    fn set(&self, key: WalletDataKey, value: WalletData) -> Result<()> {
        let _persistence = (!self.is_isolated())
            .then(|| {
                crate::wallet_lifecycle::WalletLifecycleCoordinator::global()
                    .begin_persistence_operation(self.id.clone())
            })
            .transpose()?;

        self.set_without_lifecycle(key, value)
    }

    fn set_without_lifecycle(&self, key: WalletDataKey, value: WalletData) -> Result<()> {
        let write_txn = self.db.begin_write().map_err(|error| Error::DatabaseAccess {
            id: self.id.clone(),
            error: error.to_string(),
        })?;

        {
            let mut table = write_txn.open_table(TABLE).map_err(|error| Error::TableAccess {
                id: self.id.clone(),
                error: error.to_string(),
            })?;

            table.insert(key.as_str(), value).map_err_str(Error::Save)?;
        }

        write_txn.commit().map_err(|error| Error::DatabaseAccess {
            id: self.id.clone(),
            error: error.to_string(),
        })?;

        Ok(())
    }

    fn delete(&self, key: WalletDataKey) -> Result<()> {
        let _persistence = (!self.is_isolated())
            .then(|| {
                crate::wallet_lifecycle::WalletLifecycleCoordinator::global()
                    .begin_persistence_operation(self.id.clone())
            })
            .transpose()?;
        let write_txn = self.db.begin_write().map_err(|error| Error::DatabaseAccess {
            id: self.id.clone(),
            error: error.to_string(),
        })?;

        {
            let mut table = write_txn.open_table(TABLE).map_err(|error| Error::TableAccess {
                id: self.id.clone(),
                error: error.to_string(),
            })?;

            table.remove(key.as_str()).map_err_str(Error::Save)?;
        }

        write_txn.commit().map_err(|error| Error::DatabaseAccess {
            id: self.id.clone(),
            error: error.to_string(),
        })?;

        Ok(())
    }

    fn read_table<'a>(&self) -> Result<ReadOnlyTable<&'a str, Json<WalletData>>, Error> {
        let read_txn = self.db.begin_read().map_err(|error| Error::DatabaseAccess {
            id: self.id.clone(),
            error: error.to_string(),
        })?;

        let table = read_txn.open_table(TABLE).map_err(|error| Error::TableAccess {
            id: self.id.clone(),
            error: error.to_string(),
        })?;

        Ok(table)
    }
}

fn get_or_create_database_locked(id: &WalletId, location: &Path) -> Result<Arc<redb::Database>> {
    let path = database_location(id, location)
        .map_err(|e| WalletDataError::DatabaseAccess { id: id.clone(), error: e.to_string() })?;

    // fast path when the connection is already registered
    if let Some(db) = DATABASE_CONNECTIONS.read().get(id).cloned() {
        return Ok(db);
    }

    // only serialize opens for this wallet id; other wallets keep opening in parallel
    let open_lock = {
        let mut locks = DATABASE_OPEN_LOCKS.lock();
        locks.entry(id.clone()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
    };
    let _open_guard = open_lock.lock();

    // another caller may have finished opening while we waited
    if let Some(db) = DATABASE_CONNECTIONS.read().get(id).cloned() {
        return Ok(db);
    }

    let db = super::encrypted_backend::open_or_create_database(&path).map_err(|e| match e {
        super::error::DatabaseError::UnsupportedVersion(version) => {
            WalletDataError::UnsupportedVersion { id: id.clone(), version }
        }
        other => WalletDataError::DatabaseAccess { id: id.clone(), error: other.to_string() },
    })?;

    let db = Arc::new(db);
    DATABASE_CONNECTIONS.write().insert(id.clone(), db.clone());

    Ok(db)
}

pub fn delete_database(id: &WalletId) -> Result<(), std::io::Error> {
    delete_database_at_location(id, &WALLET_DATA_DIR)
}

/// Remove the complete wallet-data namespace without creating a missing path
pub(crate) fn delete_wallet_data_directory(id: &WalletId) -> Result<(), std::io::Error> {
    delete_wallet_data_directory_at_location(id, &WALLET_DATA_DIR)
}

pub(crate) fn delete_wallet_data_directory_at_location(
    id: &WalletId,
    location: &Path,
) -> Result<(), std::io::Error> {
    delete_wallet_data_directory_with_sync(id, location, sync_immediate_parent)
}

fn delete_wallet_data_directory_with_sync(
    id: &WalletId,
    location: &Path,
    sync_parent: impl FnOnce(&Path) -> Result<(), std::io::Error>,
) -> Result<(), std::io::Error> {
    let directory = location.join(id.as_str());
    let metadata = match std::fs::symlink_metadata(&directory) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };

    evict_wallet_data_connections(id);
    if let Some(metadata) = metadata {
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            std::fs::remove_dir_all(&directory)?;
        } else {
            std::fs::remove_file(&directory)?;
        }
    }

    sync_parent(&directory)
}

fn sync_immediate_parent(directory: &Path) -> Result<(), std::io::Error> {
    let Some(parent) = directory.parent() else {
        return Ok(());
    };
    if !parent.exists() {
        return Ok(());
    }

    std::fs::File::open(parent)?.sync_all()
}

#[cfg(test)]
pub(crate) fn wallet_data_artifact_paths(id: &WalletId) -> Vec<PathBuf> {
    let directory = wallet_data_directory_path(id);
    let mut paths = vec![directory.clone()];

    let Ok(metadata) = std::fs::symlink_metadata(&directory) else {
        return paths;
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return paths;
    }

    let Ok(entries) = std::fs::read_dir(&directory) else {
        return paths;
    };

    paths.extend(entries.filter_map(std::result::Result::ok).map(|entry| entry.path()));
    paths
}

/// Enumerate wallet-data artifacts without following symbolic links
///
/// Restore recovery uses this checked owner API so nested files and directories are cleaned
/// without hiding permission or I/O failures
pub(crate) fn wallet_data_artifact_paths_checked(
    id: &WalletId,
) -> Result<Vec<PathBuf>, std::io::Error> {
    let root_metadata = match std::fs::symlink_metadata(&*WALLET_DATA_DIR) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(vec![wallet_data_directory_path(id)]);
        }
        Err(error) => return Err(error),
    };
    if root_metadata.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "wallet-data root is a symbolic link",
        ));
    }
    if !root_metadata.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "wallet-data root is not a directory",
        ));
    }

    let directory = wallet_data_directory_path(id);
    let metadata = match std::fs::symlink_metadata(&directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(vec![directory]),
        Err(error) => return Err(error),
    };

    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Ok(vec![directory]);
    }

    let mut paths = vec![directory.clone()];
    enumerate_wallet_data_children(&directory, &mut paths)?;
    Ok(paths)
}

fn enumerate_wallet_data_children(
    directory: &Path,
    paths: &mut Vec<PathBuf>,
) -> Result<(), std::io::Error> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        let is_directory = metadata.is_dir() && !metadata.file_type().is_symlink();
        paths.push(path.clone());

        if is_directory {
            enumerate_wallet_data_children(&path, paths)?;
        }
    }

    Ok(())
}

/// Return the wallet-data directory without opening or creating it
///
/// Restore recovery uses this owner-provided path only after the wallet id has
/// passed restore validation, so inspecting a marker never creates storage
pub(crate) fn wallet_data_directory_path(id: &WalletId) -> PathBuf {
    wallet_data_dir_path().join(id.as_str())
}

/// List wallet-data root entries so restore validation can reject case-folded aliases
pub(crate) fn wallet_data_root_entries() -> Result<Vec<PathBuf>, std::io::Error> {
    let metadata = match std::fs::symlink_metadata(&*WALLET_DATA_DIR) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "wallet-data root is a symbolic link",
        ));
    }
    if !metadata.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "wallet-data root is not a directory",
        ));
    }

    let entries = std::fs::read_dir(&*WALLET_DATA_DIR)?;
    entries.map(|entry| entry.map(|entry| entry.path())).collect()
}

/// Remove one restore-owned wallet-data artifact without opening the database
pub(crate) fn remove_wallet_artifact(path: &Path) -> std::io::Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let result = if metadata.file_type().is_symlink() || !metadata.is_dir() {
        std::fs::remove_file(path)
    } else {
        std::fs::remove_dir(path)
    };

    match result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Drop all cached wallet data connections and open locks
pub fn clear_database_connections() {
    DATABASE_CONNECTIONS.write().clear();
    DATABASE_OPEN_LOCKS.lock().clear();
}

/// Return the shared per-wallet gate used by database opens and restore cleanup
pub(crate) fn wallet_data_storage_gate(id: &WalletId) -> Arc<Mutex<()>> {
    let mut gates = DATABASE_STORAGE_GATES.lock();
    gates.entry(id.clone()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
}

/// Evict cached wallet-data connections before restore cleanup
pub(crate) fn evict_wallet_data_connections(id: &WalletId) {
    DATABASE_CONNECTIONS.write().remove(id);
    DATABASE_OPEN_LOCKS.lock().remove(id);
}

fn delete_database_at_location(id: &WalletId, location: &Path) -> Result<(), std::io::Error> {
    let storage_gate = wallet_data_storage_gate(id);
    let _storage_guard = storage_gate.lock();
    DATABASE_CONNECTIONS.write().remove(id);
    DATABASE_OPEN_LOCKS.lock().remove(id);

    // a wallet that never opened its wallet-data database has nothing to delete,
    // and deletion must still converge when the file is already gone
    match std::fs::remove_file(database_location(id, location)?) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

impl WalletDataKey {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::ScanState(WalletAddressType::NativeSegwit) => "scan_state_native_segwit",
            Self::ScanState(WalletAddressType::WrappedSegwit) => "scan_state_wrapped_segwit",
            Self::ScanState(WalletAddressType::Legacy) => "scan_state_legacy",
            Self::ReceiveAddressCache => "receive_address_cache",
            Self::PayjoinSenderSession => "payjoin_sender_session",
            Self::PayjoinFees => "payjoin_fees",
        }
    }
}

impl ScanningInfo {
    pub const fn new(address_type: WalletAddressType) -> Self {
        Self { address_type, count: 0 }
    }
}

impl From<ScanningInfo> for ScanState {
    fn from(info: ScanningInfo) -> Self {
        Self::Scanning(info)
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// Open a private file without registering a process wallet
    pub(crate) fn isolated_file(id: WalletId, path: &Path) -> WalletDataDb {
        let db = redb::Database::create(path).expect("open isolated wallet data");
        WalletDataDb::new_with_db(id, Arc::new(db), WalletDataStorage::Isolated).unwrap()
    }

    pub(crate) fn new_test_wallet_data_db(id: WalletId) -> (WalletDataDb, tempfile::TempDir) {
        clear_wallet_registry_entry(&id);
        let tmp = tempfile::tempdir().expect("failed to create temp dir");
        let db =
            WalletDataDb::new_with_db_location(id, tmp.path()).expect("failed to create test db");
        (db, tmp)
    }

    pub(crate) fn clear_wallet_registry_entry(id: &WalletId) {
        DATABASE_CONNECTIONS.write().remove(id);
        DATABASE_OPEN_LOCKS.lock().remove(id);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        sync::{Barrier, mpsc},
        time::Duration,
    };

    use super::*;

    #[test]
    fn deleting_missing_wallet_data_does_not_create_its_directory() {
        let wallet_id = WalletId::preview_new_random();
        let directory = wallet_data_directory_path(&wallet_id);
        assert!(!directory.exists());

        delete_wallet_data_directory(&wallet_id).expect("missing wallet data is idempotent");

        assert!(!directory.exists());
    }

    #[test]
    fn retry_after_parent_sync_failure_syncs_parent_when_wallet_path_is_absent() {
        let tmp = tempfile::tempdir().expect("failed to create temp dir");
        let wallet_id = WalletId::preview_new_random();
        let directory = tmp.path().join(wallet_id.as_str());
        std::fs::create_dir(&directory).expect("wallet directory is created");

        let first = delete_wallet_data_directory_with_sync(&wallet_id, tmp.path(), |_| {
            Err(std::io::Error::other("injected parent sync failure"))
        });
        assert!(first.is_err());
        assert!(!directory.exists(), "the first attempt removes the wallet directory");

        let sync_calls = Cell::new(0);
        delete_wallet_data_directory_with_sync(&wallet_id, tmp.path(), |requested_directory| {
            assert_eq!(requested_directory, directory);
            sync_calls.set(sync_calls.get() + 1);
            Ok(())
        })
        .expect("retry syncs the deletion even though the wallet path is absent");

        assert_eq!(sync_calls.get(), 1);
    }

    #[test]
    fn concurrent_new_or_existing_calls_share_one_database_handle() {
        let wallet_id = WalletId::preview_new_random();
        test_support::clear_wallet_registry_entry(&wallet_id);
        let tmp = tempfile::tempdir().expect("failed to create temp dir");
        let location = Arc::new(tmp.path().to_path_buf());
        let barrier = Arc::new(Barrier::new(16));

        let handles = (0..16)
            .map(|_| {
                let wallet_id = wallet_id.clone();
                let location = Arc::clone(&location);
                let barrier = Arc::clone(&barrier);

                std::thread::spawn(move || {
                    barrier.wait();
                    WalletDataDb::new_with_db_location(wallet_id, location.as_ref().as_path())
                })
            })
            .collect::<Vec<_>>();

        let databases = handles
            .into_iter()
            .map(|handle| handle.join().expect("wallet data open thread should not panic"))
            .collect::<Result<Vec<_>>>()
            .expect("all concurrent wallet data opens should succeed");

        assert!(databases.windows(2).all(|pair| Arc::ptr_eq(&pair[0].db, &pair[1].db)));

        test_support::clear_wallet_registry_entry(&wallet_id);
    }

    #[test]
    fn concurrent_opens_for_different_wallets_succeed_independently() {
        let wallet_ids = (0..8).map(|_| WalletId::preview_new_random()).collect::<Vec<_>>();
        for wallet_id in &wallet_ids {
            test_support::clear_wallet_registry_entry(wallet_id);
        }

        let tmp = tempfile::tempdir().expect("failed to create temp dir");
        let location = Arc::new(tmp.path().to_path_buf());
        let barrier = Arc::new(Barrier::new(wallet_ids.len()));

        let handles = wallet_ids
            .iter()
            .cloned()
            .map(|wallet_id| {
                let location = Arc::clone(&location);
                let barrier = Arc::clone(&barrier);

                std::thread::spawn(move || {
                    barrier.wait();
                    WalletDataDb::new_with_db_location(wallet_id, location.as_ref().as_path())
                })
            })
            .collect::<Vec<_>>();

        let databases = handles
            .into_iter()
            .map(|handle| handle.join().expect("wallet data open thread should not panic"))
            .collect::<Result<Vec<_>>>()
            .expect("all concurrent independent wallet data opens should succeed");

        for left in 0..databases.len() {
            for right in (left + 1)..databases.len() {
                assert!(!Arc::ptr_eq(&databases[left].db, &databases[right].db));
            }
        }

        for wallet_id in &wallet_ids {
            test_support::clear_wallet_registry_entry(wallet_id);
        }
    }

    #[test]
    fn storage_gate_blocks_database_open_until_cleanup_releases_it() {
        let wallet_id = WalletId::preview_new_random();
        test_support::clear_wallet_registry_entry(&wallet_id);
        let tmp = tempfile::tempdir().expect("failed to create temp dir");
        let gate = wallet_data_storage_gate(&wallet_id);
        let gate_guard = gate.lock();
        let barrier = Arc::new(Barrier::new(2));
        let (sender, receiver) = mpsc::channel();
        let location = tmp.path().to_path_buf();
        let thread_wallet_id = wallet_id.clone();
        let thread_barrier = Arc::clone(&barrier);

        let handle = std::thread::spawn(move || {
            thread_barrier.wait();
            let result = WalletDataDb::new_with_db_location(thread_wallet_id, &location);
            sender.send(result.is_ok()).expect("open result receiver should exist");
        });

        barrier.wait();
        assert!(receiver.recv_timeout(Duration::from_millis(100)).is_err());
        drop(gate_guard);

        assert!(
            receiver
                .recv_timeout(crate::test_support::loaded_host_wait(Duration::from_secs(2)))
                .unwrap()
        );
        handle.join().expect("wallet data open thread should not panic");
        test_support::clear_wallet_registry_entry(&wallet_id);
    }

    #[test]
    fn opening_a_wallet_without_accounting_keeps_its_labels() {
        let id = WalletId::preview_new_random();
        let (db, dir) = test_support::new_test_wallet_data_db(id.clone());
        let original = r#"{"type":"tx","ref":"f91d0a8a78462bc59398f2c5d7a84fcff491c26ba54c4833478b202796c8aafd","label":"Lunch"}"#;
        db.labels
            .insert_imported_labels(bip329::Labels::try_from_str_with_metadata(original).unwrap())
            .unwrap();

        // reproduce the previous schema with a real transaction label
        let write = db.db.begin_write().unwrap();
        assert!(write.delete_table(label::ACCOUNTING_TABLE).unwrap());
        write.commit().unwrap();
        test_support::clear_wallet_registry_entry(&id);
        drop(db);

        let reopened = WalletDataDb::new_with_db_location(id, dir.path()).unwrap();
        assert_eq!(reopened.labels.export_jsonl().unwrap(), original);
    }

    #[test]
    fn receive_address_cache_round_trips() {
        let wallet_id = WalletId::preview_new_random();
        let (db, _tmp) = test_support::new_test_wallet_data_db(wallet_id.clone());
        let cache = ReceiveAddressCache {
            derivation_index: 7,
            first_shown_at_secs: 1_700_000_000,
            wallet_id,
            network: Network::Signet,
            address_type: WalletAddressType::NativeSegwit,
        };

        db.set_receive_address_cache(cache.clone()).unwrap();

        assert_eq!(db.get_receive_address_cache().unwrap(), Some(cache));
    }

    #[test]
    fn delete_receive_address_cache_clears_cache() {
        let wallet_id = WalletId::preview_new_random();
        let (db, _tmp) = test_support::new_test_wallet_data_db(wallet_id.clone());
        let cache = ReceiveAddressCache {
            derivation_index: 7,
            first_shown_at_secs: 1_700_000_000,
            wallet_id,
            network: Network::Signet,
            address_type: WalletAddressType::NativeSegwit,
        };

        db.set_receive_address_cache(cache).unwrap();
        db.delete_receive_address_cache().unwrap();

        assert_eq!(db.get_receive_address_cache().unwrap(), None);
    }

    #[test]
    fn delete_missing_receive_address_cache_succeeds() {
        let wallet_id = WalletId::preview_new_random();
        let (db, _tmp) = test_support::new_test_wallet_data_db(wallet_id);

        db.delete_receive_address_cache().unwrap();

        assert_eq!(db.get_receive_address_cache().unwrap(), None);
    }

    #[test]
    fn payjoin_sender_session_round_trips() {
        let wallet_id = WalletId::preview_new_random();
        let (db, _tmp) = test_support::new_test_wallet_data_db(wallet_id);
        let session = PayjoinSenderSession {
            session_id: PayjoinSessionId::generate(),
            events: vec![r#"{"PostedOriginalPsbt":[]}"#.to_string()],
            fallback_tx: vec![0x02, 0x00, 0x00, 0x00].into(),
            created_at_secs: None,
            pending_action: None,
            ohttp_relay: Some(url::Url::parse("https://relay.example.com").unwrap()),
        };

        db.set_payjoin_sender_session(session.clone()).unwrap();

        assert_eq!(db.get_payjoin_sender_session().unwrap(), Some(session));
    }

    /// A session saved before sessions had an id still reads, keeps its fields, and gets an id
    /// that the next save keeps
    #[test]
    fn payjoin_sender_session_without_an_id_reads_with_a_stable_one() {
        let wallet_id = WalletId::preview_new_random();
        let (db, _tmp) = test_support::new_test_wallet_data_db(wallet_id);

        // the exact JSON the earlier record shape serialized to
        let legacy = |fallback_tx: &str| {
            let json = format!(
                r#"{{"PayjoinSenderSession":{{"events":["{{\"PostedOriginalPsbt\":[]}}"],"fallback_tx":{fallback_tx},"created_at_secs":1700000000,"pending_action":"BroadcastFallback"}}}}"#
            );
            let WalletData::PayjoinSenderSession(session) =
                serde_json::from_str::<WalletData>(&json).expect("the earlier record shape reads")
            else {
                panic!("the record reads as a payjoin session");
            };

            session
        };

        let session = legacy("[2,0,0,0]");
        assert_eq!(session.events, vec![r#"{"PostedOriginalPsbt":[]}"#.to_string()]);
        assert_eq!(session.fallback_tx, vec![0x02, 0x00, 0x00, 0x00].into());
        assert_eq!(session.created_at_secs, Some(1_700_000_000));
        assert_eq!(session.pending_action, Some(PendingAction::BroadcastFallback));

        // every read before the id is saved names the same payment, and another payment differs
        assert_eq!(legacy("[2,0,0,0]").session_id, session.session_id, "a re-read keeps the id");
        assert_ne!(legacy("[1,0,0,0]").session_id, session.session_id, "ids differ per payment");

        db.set_payjoin_sender_session(session.clone()).unwrap();
        let saved = db.get_payjoin_sender_session().unwrap().expect("the session is saved");
        assert_eq!(saved, session, "the saved record reads back with its id");
    }

    #[test]
    fn payjoin_sender_session_without_a_relay_still_reads() {
        // the shape records had before sessions saved their adopted OHTTP relay
        let json = r#"{"PayjoinSenderSession":{"session_id":"123456789012345678901","events":[],"fallback_tx":[2,0,0,0],"created_at_secs":7,"pending_action":"BroadcastFallback"}}"#;

        let WalletData::PayjoinSenderSession(session) =
            serde_json::from_str::<WalletData>(json).unwrap()
        else {
            panic!("expected a payjoin sender session");
        };

        assert_eq!(
            session,
            PayjoinSenderSession {
                session_id: serde_json::from_str(r#""123456789012345678901""#).unwrap(),
                events: vec![],
                fallback_tx: vec![0x02, 0x00, 0x00, 0x00].into(),
                created_at_secs: Some(7),
                pending_action: Some(PendingAction::BroadcastFallback),
                ohttp_relay: None,
            }
        );
    }

    #[test]
    fn delete_payjoin_sender_session_clears_session() {
        let wallet_id = WalletId::preview_new_random();
        let (db, _tmp) = test_support::new_test_wallet_data_db(wallet_id);
        let session = PayjoinSenderSession {
            session_id: PayjoinSessionId::generate(),
            events: vec![r#"{"Closed":"Failure"}"#.to_string()],
            fallback_tx: vec![0x02, 0x00, 0x00, 0x00].into(),
            created_at_secs: None,
            pending_action: None,
            ohttp_relay: None,
        };

        db.set_payjoin_sender_session(session).unwrap();
        db.delete_payjoin_sender_session().unwrap();

        assert_eq!(db.get_payjoin_sender_session().unwrap(), None);
    }

    fn proposal(requested: u64, fee: u64) -> ProposalAccounting {
        let amounts = amounts(requested, fee);
        let facts = Accounting::payjoin(None, -((requested + fee) as i64), amounts.sender_fee);
        ProposalAccounting { amounts, facts }
    }

    fn amounts(requested: u64, fee: u64) -> PayjoinAmounts {
        PayjoinAmounts {
            requested: bitcoin::Amount::from_sat(requested),
            sender_fee: bitcoin::Amount::from_sat(fee),
        }
    }

    #[test]
    fn payjoin_zero_fee_survives_reopen() {
        use bitcoin::hashes::Hash as _;

        let id = WalletId::preview_new_random();
        let txid = bitcoin::Txid::from_byte_array([42; 32]);
        let tmp = tempfile::tempdir().unwrap();
        {
            let db = WalletDataDb::new_with_db_location(id.clone(), tmp.path()).unwrap();
            db.save_payjoin_amounts(txid, proposal(40_000, 0)).unwrap();
            WalletDataDb::create_required_tables(&id, &db.db).unwrap();
            let saved: serde_json::Value =
                serde_json::from_str(&db.labels.export_jsonl().unwrap()).unwrap();
            assert_eq!(saved["value"], -40_000);
        }

        test_support::clear_wallet_registry_entry(&id);
        let reopened = WalletDataDb::new_with_db_location(id, tmp.path()).unwrap();
        assert_eq!(reopened.payjoin_amounts(txid).unwrap(), Some(amounts(40_000, 0)));
    }

    /// Each proposal keeps its own fee, and a later save does not drop an earlier one
    #[test]
    fn payjoin_fees_are_kept_per_transaction() {
        use bitcoin::hashes::Hash as _;

        let wallet_id = WalletId::preview_new_random();
        let (db, _tmp) = test_support::new_test_wallet_data_db(wallet_id);
        let first = bitcoin::Txid::from_byte_array([1; 32]);
        let second = bitcoin::Txid::from_byte_array([2; 32]);
        let unknown = bitcoin::Txid::from_byte_array([3; 32]);

        db.save_payjoin_amounts(first, proposal(40_000, 2_090)).unwrap();
        db.save_payjoin_amounts(second, proposal(30_000, 1_410)).unwrap();

        assert_eq!(db.payjoin_amounts(first).unwrap(), Some(amounts(40_000, 2_090)));
        assert_eq!(db.payjoin_amounts(second).unwrap(), Some(amounts(30_000, 1_410)));
        assert_eq!(db.payjoin_amounts(unknown).unwrap(), None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn legacy_payjoin_fees_become_backup_records_when_opened() {
        use bitcoin::hashes::Hash as _;
        use label::accounting::WalletFee;

        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        crate::test_support::ensure_tokio_runtime();
        crate::test_support::init_test_keychain();

        let id = WalletId::preview_new_random();
        let (db, dir) = test_support::new_test_wallet_data_db(id.clone());
        let first = bitcoin::Txid::from_byte_array([1; 32]);
        let second = bitcoin::Txid::from_byte_array([2; 32]);
        let fees = PayjoinFees(
            [
                (first, StoredPayjoinFee::Legacy(2090)),
                (second, StoredPayjoinFee::Verified(amounts(40_000, 0))),
            ]
            .into(),
        );

        db.set(WalletDataKey::PayjoinFees, WalletData::PayjoinFees(fees)).unwrap();
        let write = db.db.begin_write().unwrap();
        assert!(write.delete_table(label::ACCOUNTING_TABLE).unwrap());
        write.commit().unwrap();
        test_support::clear_wallet_registry_entry(&id);
        drop(db);

        let db = WalletDataDb::new_with_db_location(id, dir.path()).unwrap();
        assert_eq!(db.payjoin_amounts(first).unwrap(), None);
        assert_eq!(db.payjoin_amounts(second).unwrap(), Some(amounts(40_000, 0)));
        assert_eq!(
            db.labels.wallet_fee(first).unwrap(),
            WalletFee::Share(bitcoin::Amount::from_sat(2090))
        );
        assert_eq!(db.labels.wallet_fee(second).unwrap(), WalletFee::Share(bitcoin::Amount::ZERO));
        let backup = db.labels.export_jsonl().unwrap();
        assert_eq!(backup.matches(r#""protocol":"payjoin""#).count(), 2);
        assert!(backup.contains(r#""fee_share":2090"#));
        assert!(backup.contains(r#""fee_share":0"#));
    }

    #[test]
    fn delete_missing_payjoin_sender_session_succeeds() {
        let wallet_id = WalletId::preview_new_random();
        let (db, _tmp) = test_support::new_test_wallet_data_db(wallet_id);

        db.delete_payjoin_sender_session().unwrap();

        assert_eq!(db.get_payjoin_sender_session().unwrap(), None);
    }
}
