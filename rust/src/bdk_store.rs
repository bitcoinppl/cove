use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::str::FromStr as _;

use bdk_file_store::Store as FileStore;
use bdk_wallet::{KeychainKind, Wallet, descriptor::ExtendedDescriptor};
use bitcoin::Network;
use eyre::{Context as _, ContextCompat as _, Result};
use strum::IntoEnumIterator as _;
use tracing::{info, warn};

use crate::{
    app::reconcile::{AppStateReconcileMessage, Updater},
    database::{Database, global_config::SelectedWalletTarget},
    wallet::{
        addressing::PublishedAddressChains,
        metadata::{StoreType, WalletId},
    },
};
use cove_common::consts::ROOT_DATA_DIR;

pub struct BdkStore {
    id: WalletId,
    network: Network,
    pub conn: bdk_wallet::rusqlite::Connection,
    storage: BdkStoreStorage,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum BdkStoreStorage {
    Persistent,
    InMemory,
}

impl BdkStore {
    /// Open the persistent BDK wallet store for a real wallet
    pub fn try_new(id: &WalletId, target: SelectedWalletTarget) -> Result<Self> {
        let _operation = crate::wallet_lifecycle::WalletLifecycleCoordinator::global()
            .begin_persistence_operation(id.clone())
            .map_err(|error| eyre::eyre!(error))?;
        Self::try_new_with_persistence_operation(id, target, &_operation)
    }

    /// Open a persistent BDK wallet store while the caller retains its persistence permit
    pub(crate) fn try_new_with_persistence_operation(
        id: &WalletId,
        target: SelectedWalletTarget,
        _operation: &crate::wallet_lifecycle::WalletPersistenceOperation,
    ) -> Result<Self> {
        crate::bootstrap::ensure_storage_bootstrapped()
            .map_err(|e| eyre::eyre!("storage bootstrap failed: {e}"))?;

        let sqlite_data_path = sqlite_data_path(id);
        let conn = open_persistent_connection(&sqlite_data_path)?;

        let mut me = Self {
            id: id.clone(),
            network: target.network.into(),
            conn,
            storage: BdkStoreStorage::Persistent,
        };

        if let Err(e) = me.check_and_migrate_from_file_store(target.mode) {
            tracing::error!("{id} failed to migrate from file store: {e:?}");
            return Err(e);
        }

        Ok(me)
    }

    /// Read one consistent BDK snapshot without migrations, store creation or keychain repair
    pub(crate) fn portfolio_changeset(
        id: &WalletId,
        _operation: &crate::wallet_lifecycle::WalletPersistenceOperation,
    ) -> Result<bdk_wallet::ChangeSet> {
        crate::bootstrap::ensure_storage_bootstrapped()
            .map_err(|e| eyre::eyre!("storage bootstrap failed: {e}"))?;

        let mut conn = open_read_only(&sqlite_data_path(id))?;
        let transaction = conn.transaction()?;
        Ok(bdk_wallet::ChangeSet::from_sqlite(&transaction)?)
    }

    /// Read a wallet's descriptors and last revealed indexes without changing its store
    ///
    /// The store is opened read-only and only the wallet and last-revealed tables are read.
    /// Those tables are in every schema version Cove has written, so a store that has not been
    /// migrated to the current BDK schema still reads, and no store is created, migrated, or
    /// given new pragmas. SQLite may still create its `-wal` and `-shm` companion files, which
    /// hold no wallet data and which wallet deletion removes. Returns `None` when the wallet has
    /// no store, and an error when it still has only a legacy file store, which migrates on open
    pub(crate) fn read_address_chains(
        id: &WalletId,
        _operation: &crate::wallet_lifecycle::WalletPersistenceOperation,
    ) -> Result<Option<PublishedAddressChains>> {
        use bdk_wallet::chain::{
            DescriptorExt as _, DescriptorId, Impl, keychain_txout::ChangeSet as IndexChangeSet,
        };
        use bdk_wallet::rusqlite::{Transaction, TransactionBehavior};

        crate::bootstrap::ensure_storage_bootstrapped()
            .map_err(|e| eyre::eyre!("storage bootstrap failed: {e}"))?;

        // a path that cannot be checked is an error rather than a missing store, so the wallet is
        // reported unchecked instead of searched from the keychain's shorter window
        let sqlite_data_path = sqlite_data_path(id);
        if !sqlite_data_path.try_exists().context("unable to check for the wallet store")? {
            return no_sqlite_store(id);
        }

        let conn = open_read_only(&sqlite_data_path)?;

        // one snapshot for both tables; the transaction only reads, and dropping it rolls back
        let transaction = Transaction::new_unchecked(&conn, TransactionBehavior::Deferred)?;

        let (external, internal): (String, String) = transaction
            .query_row(
                &format!(
                    "SELECT descriptor, change_descriptor FROM {}",
                    bdk_wallet::ChangeSet::WALLET_TABLE_NAME
                ),
                [],
                |row| Ok((row.get("descriptor")?, row.get("change_descriptor")?)),
            )
            .context("unable to read the wallet descriptors")?;

        // the parser quotes the text it rejects, and these errors reach logs
        let external = ExtendedDescriptor::from_str(&external)
            .map_err(|_| eyre::eyre!("stored receive descriptor is invalid"))?;
        let internal = ExtendedDescriptor::from_str(&internal)
            .map_err(|_| eyre::eyre!("stored change descriptor is invalid"))?;

        let mut statement = transaction.prepare(&format!(
            "SELECT descriptor_id, last_revealed FROM {}",
            IndexChangeSet::LAST_REVEALED_TABLE_NAME
        ))?;
        let last_revealed = statement
            .query_map([], |row| {
                let Impl(descriptor_id): Impl<DescriptorId> = row.get("descriptor_id")?;
                Ok((descriptor_id, row.get::<_, u32>("last_revealed")?))
            })?
            .collect::<std::result::Result<std::collections::HashMap<_, _>, _>>()
            .context("unable to read the last revealed indexes")?;

        Ok(Some(PublishedAddressChains {
            last_revealed_external: last_revealed.get(&external.descriptor_id()).copied(),
            last_revealed_internal: last_revealed.get(&internal.descriptor_id()).copied(),
            external,
            internal,
        }))
    }

    /// Open an in-memory BDK wallet store for ephemeral wallet views
    pub fn in_memory(id: &WalletId, network: impl Into<Network>) -> Result<Self> {
        let network = network.into();
        let conn = bdk_wallet::rusqlite::Connection::open_in_memory()
            .context("unable to open in-memory rusqlite connection")?;

        Ok(Self { id: id.clone(), network, conn, storage: BdkStoreStorage::InMemory })
    }

    pub(crate) const fn is_in_memory(&self) -> bool {
        matches!(self.storage, BdkStoreStorage::InMemory)
    }

    // check if we have a file store
    // if we do, migrate to the new SQLite store
    fn check_and_migrate_from_file_store(
        &mut self,
        mode: crate::wallet::metadata::WalletMode,
    ) -> Result<bool> {
        let id = &self.id;
        let network = self.network;

        if !file_store_data_path(id).exists() {
            return Ok(false);
        }

        // get the metadata for the wallet
        let cove_network =
            cove_types::Network::try_from(self.network).map_err(|e| eyre::eyre!(e))?;

        let Some(mut metadata) = Database::global()
            .wallets()
            .get(id, cove_network, mode)
            .context("unable to get metadata for wallet")?
        else {
            // if not metdata found this is a new wallet so we can just return
            return Ok(false);
        };

        if metadata.internal.store_type == StoreType::Sqlite {
            return Ok(false);
        }

        warn!("{id} migrating wallet from file store");
        let (mut file_store_db, _changeset) = FileStore::<bdk_wallet::ChangeSet>::load(
            id.to_string().as_bytes(),
            file_store_data_path(id),
        )
        .context("failed to open file store")?;

        let file_store_wallet = Wallet::load()
            .load_wallet(&mut file_store_db)
            .context("failed to load wallet")?
            .context("no wallet found")?;

        let external_descriptor = file_store_wallet.public_descriptor(KeychainKind::External);
        let change_descriptor = file_store_wallet.public_descriptor(KeychainKind::Internal);

        let mut persisted_wallet =
            Wallet::create(external_descriptor.clone(), change_descriptor.clone())
                .network(network)
                .create_wallet(&mut self.conn)
                .context("failed to create wallet")?;

        persisted_wallet.persist(&mut self.conn).context("failed to persist wallet")?;

        // reset metadata scanning state to default so we force a full scan
        metadata.internal.last_scan_finished = None;
        metadata.internal.last_height_fetched = None;
        metadata.internal.performed_full_scan_at = None;
        metadata.internal.store_type = StoreType::Sqlite;

        Database::global()
            .wallets()
            .replace_wallet_metadata(metadata)
            .context("unable to save updated metadata")?;

        Updater::send_update(AppStateReconcileMessage::DatabaseUpdated);

        std::fs::remove_file(file_store_data_path(id)).context("unable to delete filestore")?;
        info!("completed migrating from file store to sqlite store");

        Ok(true)
    }

    pub fn delete_wallet_stores(wallet_id: &WalletId) -> Result<()> {
        Self::delete_address_switch_store(wallet_id)?;
        Self::delete_wallet_store_artifacts(wallet_id)
    }

    pub(crate) fn delete_address_switch_store(wallet_id: &WalletId) -> Result<()> {
        SqliteStoreFile::SwitchReplacement.delete(wallet_id)
    }

    pub(crate) fn delete_wallet_store_artifacts(wallet_id: &WalletId) -> Result<()> {
        Self::remove_wallet_artifact(&file_store_data_path(wallet_id))
            .context("unable to delete filestore")?;

        #[cfg(test)]
        crate::wallet::deletion::test_support::durable_step("legacy file store");

        // startup recovery turns a migration backup into the live store once the live store is
        // gone, so the backup goes first and an interrupted deletion is never undone
        SqliteStoreFile::MigrationOutput.delete(wallet_id)?;
        SqliteStoreFile::MigrationBackup.delete(wallet_id)?;
        SqliteStoreFile::Live.delete(wallet_id)
    }

    /// Build a replacement persistent store at a temporary path
    ///
    /// `create` receives the temporary connection and must create the new BDK
    /// wallet in it. The live store is untouched until
    /// [`PreparedStoreReplacement::activate`] publishes the file atomically
    pub(crate) fn prepare_replacement(
        id: &WalletId,
        create: impl FnOnce(&mut bdk_wallet::rusqlite::Connection) -> Result<()>,
    ) -> Result<PreparedStoreReplacement> {
        let _operation = crate::wallet_lifecycle::WalletLifecycleCoordinator::global()
            .begin_persistence_operation(id.clone())
            .map_err(|error| eyre::eyre!(error))?;

        crate::bootstrap::ensure_storage_bootstrapped()
            .map_err(|e| eyre::eyre!("storage bootstrap failed: {e}"))?;

        let final_path = sqlite_data_path(id);
        let temporary_path = replacement_store_path(&final_path);
        Self::remove_wallet_artifact(&temporary_path)
            .context("unable to remove stale replacement store")?;

        remove_sqlite_auxiliary_files(&temporary_path)
            .context("unable to remove stale replacement sqlite auxiliary files")?;

        let prepared = PreparedStoreReplacement {
            temporary_path,
            final_path,
            legacy_store_path: file_store_data_path(id),
        };

        let build = || -> Result<()> {
            let mut conn = open_persistent_connection(&prepared.temporary_path)?;
            create(&mut conn)?;
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .context("unable to checkpoint replacement store")?;

            drop(conn);
            sync_path(&prepared.temporary_path).context("unable to sync replacement store")?;
            Ok(())
        };

        if let Err(error) = build() {
            prepared.discard();
            return Err(error);
        }

        Ok(prepared)
    }

    pub(crate) fn wallet_store_artifact_paths(wallet_id: &WalletId) -> [PathBuf; 5] {
        let sqlite_data_path = sqlite_data_path(wallet_id);

        [
            file_store_data_path(wallet_id),
            sqlite_data_path.clone(),
            sqlite_auxiliary_path(&sqlite_data_path, "wal"),
            sqlite_auxiliary_path(&sqlite_data_path, "shm"),
            sqlite_data_path.with_extension("db-journal"),
        ]
    }

    /// Remove one restore-owned BDK artifact without touching other wallets
    pub(crate) fn remove_wallet_artifact(path: &Path) -> std::io::Result<()> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// A fully built replacement store waiting to be published over the live one
pub(crate) struct PreparedStoreReplacement {
    temporary_path: PathBuf,
    final_path: PathBuf,
    legacy_store_path: PathBuf,
}

/// Result of publishing a prepared wallet store
pub(crate) enum StoreReplacementActivation {
    /// The atomic rename did not occur and the old store remains authoritative
    NotPublished(eyre::Report),
    /// The rename occurred; a later durability sync may still have failed
    Published { durability_error: Option<eyre::Report> },
}

impl PreparedStoreReplacement {
    /// Atomically publish the replacement over the previous store
    ///
    /// The caller must close the previous store's connection first so its WAL
    /// is checkpointed. A crash before the rename leaves the old store; a crash
    /// after it leaves the new one — never a missing or partial store
    pub(crate) fn activate(self) -> StoreReplacementActivation {
        self.activate_with_sync(sync_path)
    }

    fn activate_with_sync(
        self,
        mut sync: impl FnMut(&Path) -> std::io::Result<()>,
    ) -> StoreReplacementActivation {
        let publish = || -> Result<()> {
            // a stale legacy filestore would shadow the sqlite store at the next load
            BdkStore::remove_wallet_artifact(&self.legacy_store_path)
                .context("unable to remove legacy wallet filestore")?;

            // aux files of the old database must not pair with the replacement
            remove_sqlite_auxiliary_files(&self.final_path)
                .context("unable to remove old sqlite auxiliary files")?;

            std::fs::rename(&self.temporary_path, &self.final_path)
                .context("unable to publish replacement wallet store")?;
            Ok(())
        };

        if let Err(error) = publish() {
            return StoreReplacementActivation::NotPublished(error);
        }

        let durability_error = sync(&self.final_path)
            .context("unable to sync published wallet store")
            .and_then(|()| {
                if let Some(parent) = self.final_path.parent() {
                    sync(parent).context("unable to sync wallet store directory")?;
                }

                Ok(())
            })
            .err();

        StoreReplacementActivation::Published { durability_error }
    }

    /// Remove the temporary store after a failed preparation
    fn discard(&self) {
        let _ = BdkStore::remove_wallet_artifact(&self.temporary_path);
        let _ = remove_sqlite_auxiliary_files(&self.temporary_path);
    }
}

fn replacement_store_path(final_path: &Path) -> PathBuf {
    SqliteStoreFile::SwitchReplacement.beside(final_path)
}

/// Every SQLite database a wallet's BDK store can leave in the data directory
///
/// Deletion, the full wipe and the encryption migration all name these files through this type,
/// so a file one of them writes is never unknown to the others
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::EnumIter, strum::IntoStaticStr)]
#[strum(serialize_all = "title_case")]
pub(crate) enum SqliteStoreFile {
    /// Unpublished store of an address-type switch
    SwitchReplacement,
    /// Unpublished encrypted copy written by the encryption migration
    MigrationOutput,
    /// Unencrypted store the encryption migration keeps until the next launch
    MigrationBackup,
    /// The store the wallet opens
    Live,
}

const SQLITE_AUXILIARY_SUFFIXES: [&str; 3] = ["wal", "shm", "journal"];

impl SqliteStoreFile {
    const fn extension(self) -> &'static str {
        match self {
            Self::SwitchReplacement => "db.switch-tmp",
            Self::MigrationOutput => "db.enc.tmp",
            Self::MigrationBackup => "db.bak",
            Self::Live => "db",
        }
    }

    /// The path of this file for the wallet whose live store is `live_path`
    pub(crate) fn beside(self, live_path: &Path) -> PathBuf {
        live_path.with_extension(self.extension())
    }

    /// The part of `name` before this file's extension, if `name` is this kind of file
    pub(crate) fn strip_from(self, name: &str) -> Option<&str> {
        name.strip_suffix(self.extension())?.strip_suffix('.')
    }

    fn delete(self, wallet_id: &WalletId) -> Result<()> {
        let path = self.beside(&sqlite_data_path(wallet_id));
        let name: &str = self.into();

        BdkStore::remove_wallet_artifact(&path)
            .with_context(|| format!("unable to delete sqlite store file: {name}"))?;
        remove_sqlite_auxiliary_files(&path)
            .with_context(|| format!("unable to delete sqlite auxiliary files: {name}"))?;

        #[cfg(test)]
        crate::wallet::deletion::test_support::durable_step(name);

        Ok(())
    }
}

/// The wallet a file in the data directory belongs to, or `None` for a file that is not a BDK
/// wallet store
///
/// A name that starts like a wallet store but matches no known file is an error, so cleanup
/// stops instead of leaving wallet data behind
pub(crate) fn wallet_store_file_owner(name: &str) -> std::io::Result<Option<&str>> {
    let (wallet_id, is_sqlite) = match name.strip_prefix(SQLITE_STORE_PREFIX) {
        Some(rest) => (rest, true),
        None => match name.strip_prefix(FILE_STORE_PREFIX) {
            Some(rest) => (rest, false),
            None => return Ok(None),
        },
    };

    let owner = if is_sqlite {
        // the rollback journal, WAL and shared memory files sit beside each database
        let database = SQLITE_AUXILIARY_SUFFIXES
            .iter()
            .find_map(|suffix| wallet_id.strip_suffix(suffix)?.strip_suffix('-'))
            .unwrap_or(wallet_id);

        SqliteStoreFile::iter().find_map(|file| file.strip_from(database))
    } else {
        wallet_id.strip_suffix(".db")
    };

    owner.map(Some).ok_or_else(|| {
        std::io::Error::new(
            ErrorKind::InvalidData,
            format!("unrecognized wallet artifact name: {name}"),
        )
    })
}

fn sync_path(path: &Path) -> std::io::Result<()> {
    std::fs::File::open(path)?.sync_all()
}

/// Synchronize the directory that owns every BDK wallet artifact
pub(crate) fn sync_wallet_store_directory() -> std::io::Result<()> {
    sync_path(&ROOT_DATA_DIR)
}

fn open_read_only(path: &Path) -> Result<bdk_wallet::rusqlite::Connection> {
    use bdk_wallet::rusqlite::{Connection, OpenFlags};

    let is_plaintext = crate::database::migration::is_plaintext_sqlite(path);
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .context("unable to open the wallet store read-only")?;

    if !is_plaintext {
        apply_encryption_key(&conn)?;
    }

    Ok(conn)
}

fn open_persistent_connection(sqlite_data_path: &Path) -> Result<bdk_wallet::rusqlite::Connection> {
    // detect plaintext before opening so we can skip the encryption key
    // (plaintext DBs remain when migration fails — they still work unencrypted)
    let is_existing_plaintext = sqlite_data_path.exists()
        && crate::database::migration::is_plaintext_sqlite(sqlite_data_path);

    let conn = bdk_wallet::rusqlite::Connection::open(sqlite_data_path)
        .context("unable to open rusqlite connection")?;

    if !is_existing_plaintext {
        apply_encryption_key(&conn)?;
    }

    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        conn.pragma_update(None, "fullfsync", 1)?;
    }

    // in pages (4096 bytes) 2000 pages = 8MB
    conn.pragma_update(None, "cache_size", 2000)?;

    Ok(conn)
}

fn apply_encryption_key(conn: &bdk_wallet::rusqlite::Connection) -> Result<()> {
    let key =
        crate::database::encrypted_backend::encryption_key().expect("encryption key must be set");
    conn.pragma_update(None, "key", format!("x'{}'", hex::encode(key)))?;

    Ok(())
}

fn remove_sqlite_auxiliary_files(db_path: &Path) -> std::io::Result<()> {
    for suffix in SQLITE_AUXILIARY_SUFFIXES {
        let aux_path = sqlite_auxiliary_path(db_path, suffix);
        match std::fs::remove_file(&aux_path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }

    Ok(())
}

pub(crate) fn sqlite_auxiliary_path(db_path: &Path, suffix: &str) -> PathBuf {
    if let Some(ext) = db_path.extension() {
        let mut ext_string = ext.to_os_string();
        ext_string.push("-");
        ext_string.push(suffix);
        db_path.with_extension(ext_string)
    } else {
        let mut name = db_path.as_os_str().to_os_string();
        name.push("-");
        name.push(suffix);
        PathBuf::from(name)
    }
}

/// The result for a wallet with no SQLite store
///
/// A wallet not opened since the upgrade from the file store still has its revealed addresses
/// there, so it fails rather than being searched from the keychain's shorter window. Reading the
/// file store would need a writable handle, and migrating it belongs to opening the wallet
fn no_sqlite_store(id: &WalletId) -> Result<Option<PublishedAddressChains>> {
    if file_store_data_path(id).try_exists().context("unable to check for a legacy wallet store")? {
        eyre::bail!("wallet store has not been migrated from the file store");
    }

    Ok(None)
}

/// Starts the name of every legacy file store, and of every SQLite store
pub(crate) const FILE_STORE_PREFIX: &str = "bdk_wallet_";
pub(crate) const SQLITE_STORE_PREFIX: &str = "bdk_wallet_sqlite_";

pub(crate) fn file_store_data_path(wallet_id: &WalletId) -> PathBuf {
    let db = format!("{FILE_STORE_PREFIX}{}.db", wallet_id.as_str().to_lowercase());
    ROOT_DATA_DIR.join(db)
}

pub(crate) fn sqlite_data_path(wallet_id: &WalletId) -> PathBuf {
    let db = format!("{SQLITE_STORE_PREFIX}{}.db", wallet_id.as_str().to_lowercase());
    ROOT_DATA_DIR.join(db)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replacement_in(directory: &Path) -> PreparedStoreReplacement {
        PreparedStoreReplacement {
            temporary_path: directory.join("wallet.db.switch-tmp"),
            final_path: directory.join("wallet.db"),
            legacy_store_path: directory.join("legacy.db"),
        }
    }

    // Arti needs a newer rusqlite than released BDK allowed, which also moved the bundled
    // SQLCipher from 4.5.3 to 4.10. The fixture is a wallet store written by bdk_wallet 3.0.0 on
    // rusqlite 0.31 with SQLCipher 4.5.3, the versions shipped before Tor support, keyed the way
    // `open_persistent_connection` keys stores. It holds a confirmed receive and an unconfirmed one
    // whose last-seen time needs more than 32 bits, so both timestamp columns are read back
    #[test]
    fn wallet_store_from_sqlcipher_4_5_3_loads_and_keeps_working() {
        use bdk_wallet::{
            KeychainKind, Wallet, bitcoin::Amount, test_utils::get_test_wpkh_and_change_desc,
        };

        let fixture = include_bytes!("../test/data/sqlcipher_4_5_3_wallet.sqlite");
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("wallet.db");
        std::fs::write(&path, fixture).expect("fixture is written");

        let open = || {
            let conn = bdk_wallet::rusqlite::Connection::open(&path).expect("store opens");
            conn.pragma_update(None, "key", format!("x'{}'", "c0".repeat(32)))
                .expect("store is keyed");
            conn
        };

        let (descriptor, change) = get_test_wpkh_and_change_desc();
        let mut conn = open();
        let mut wallet = Wallet::load()
            .descriptor(KeychainKind::External, Some(descriptor))
            .descriptor(KeychainKind::Internal, Some(change))
            .load_wallet(&mut conn)
            .expect("store loads")
            .expect("store holds a wallet");

        let balance = wallet.balance();
        assert_eq!(balance.confirmed, Amount::from_sat(50_000));
        assert_eq!(balance.untrusted_pending, Amount::from_sat(7_000));
        assert_eq!(wallet.derivation_index(KeychainKind::External), Some(4));

        let unconfirmed = wallet
            .transactions()
            .find(|tx| !tx.chain_position.is_confirmed())
            .expect("unconfirmed transaction is kept");
        let bdk_wallet::chain::ChainPosition::Unconfirmed { last_seen, .. } =
            unconfirmed.chain_position
        else {
            unreachable!("filtered to unconfirmed")
        };
        assert_eq!(last_seen, Some(4_102_444_800));

        // the new SQLCipher writes to the old store, and the write reads back
        let _ = wallet.reveal_next_address(KeychainKind::External);
        wallet.persist(&mut conn).expect("store takes writes");
        drop(conn);

        let mut conn = open();
        let reloaded =
            Wallet::load().load_wallet(&mut conn).expect("store reloads").expect("wallet");
        assert_eq!(reloaded.derivation_index(KeychainKind::External), Some(5));
    }

    #[test]
    fn pre_publish_failure_keeps_the_old_store_authoritative() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let replacement = replacement_in(directory.path());
        std::fs::write(&replacement.final_path, b"old").expect("old store is written");

        let outcome = replacement.activate_with_sync(|_| Ok(()));

        assert!(matches!(outcome, StoreReplacementActivation::NotPublished(_)));
        assert_eq!(std::fs::read(directory.path().join("wallet.db")).unwrap(), b"old");
    }

    #[test]
    fn file_sync_failure_after_rename_reports_published_store() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let replacement = replacement_in(directory.path());
        std::fs::write(&replacement.final_path, b"old").expect("old store is written");
        std::fs::write(&replacement.temporary_path, b"new").expect("new store is written");

        let outcome = replacement
            .activate_with_sync(|_| Err(std::io::Error::other("injected file sync failure")));

        assert!(matches!(
            outcome,
            StoreReplacementActivation::Published { durability_error: Some(_) }
        ));
        assert_eq!(std::fs::read(directory.path().join("wallet.db")).unwrap(), b"new");
    }

    #[test]
    fn parent_sync_failure_after_rename_reports_published_store() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let replacement = replacement_in(directory.path());
        std::fs::write(&replacement.final_path, b"old").expect("old store is written");
        std::fs::write(&replacement.temporary_path, b"new").expect("new store is written");
        let mut sync_count = 0;

        let outcome = replacement.activate_with_sync(|_| {
            sync_count += 1;
            if sync_count == 1 {
                Ok(())
            } else {
                Err(std::io::Error::other("injected parent sync failure"))
            }
        });

        assert!(matches!(
            outcome,
            StoreReplacementActivation::Published { durability_error: Some(_) }
        ));
        assert_eq!(std::fs::read(directory.path().join("wallet.db")).unwrap(), b"new");
    }

    #[test]
    fn sqlite_auxiliary_cleanup_removes_rollback_journal() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let store = directory.path().join("wallet.db");
        let journal = sqlite_auxiliary_path(&store, "journal");
        std::fs::write(&journal, b"journal").expect("journal is written");

        remove_sqlite_auxiliary_files(&store).expect("auxiliary cleanup succeeds");

        assert!(!journal.exists());
    }

    #[cfg(unix)]
    #[test]
    fn wallet_artifact_cleanup_removes_broken_symbolic_link() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().expect("temporary directory");
        let link = directory.path().join("wallet.db");
        symlink(directory.path().join("missing.db"), &link).expect("symbolic link is created");

        BdkStore::remove_wallet_artifact(&link).expect("broken symbolic link is removed");

        assert!(std::fs::symlink_metadata(link).is_err());
    }
}
