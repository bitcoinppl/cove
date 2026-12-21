//! Module for interacting with redb database, to store high level state, and non sensitive data.
//! That will be available across the app, and will be persisted across app launches.

pub mod cbor;
pub mod cloud_backup;
pub mod diagnostics_reports;
pub mod encrypted_backend;
pub mod error;
pub mod global_cache;
pub mod global_config;
pub mod global_flag;
pub mod historical_price;
pub mod key;
pub mod macros;
pub mod migration;
pub(crate) mod portfolio;
pub(crate) mod read_health;
pub mod record;
pub mod unsigned_transactions;
pub mod wallet;
pub mod wallet_data;

use cove_util::result_ext::ResultExt as _;
use std::{path::PathBuf, sync::Arc};

use arc_swap::ArcSwap;
use cloud_backup::{
    CloudBackupStateTable, CloudBlobSyncStateTable, ensure_table_type_compatibility,
};
use diagnostics_reports::DiagnosticsReportsTable;
use global_cache::GlobalCacheTable;
use global_config::{GlobalConfigKey, GlobalConfigTable};
use global_flag::{GlobalFlagKey, GlobalFlagTable};
use historical_price::HistoricalPriceTable;
use uniffi::custom_newtype;
use unsigned_transactions::UnsignedTransactionsTable;
use wallet::WalletsTable;

use once_cell::sync::OnceCell;
use tracing::{error, warn};

use cove_common::consts::ROOT_DATA_DIR;

pub static DATABASE: OnceCell<ArcSwap<Database>> = OnceCell::new();
static DATABASE_LOCATION_OVERRIDE: OnceCell<PathBuf> = OnceCell::new();

pub type Error = error::DatabaseError;
pub type Record<T> = record::Record<T>;

#[derive(Debug, Clone, uniffi::Object)]
pub struct Database {
    pub global_flag: GlobalFlagTable,
    pub global_config: GlobalConfigTable,
    pub global_cache: GlobalCacheTable,
    pub cloud_backup_state: CloudBackupStateTable,
    pub cloud_blob_sync_states: CloudBlobSyncStateTable,
    pub wallets: WalletsTable,
    pub unsigned_transactions: UnsignedTransactionsTable,
    pub historical_prices: HistoricalPriceTable,
    pub diagnostics_reports: DiagnosticsReportsTable,
}

#[uniffi::export]
impl Database {
    #[uniffi::constructor(name = "new")]
    pub fn new() -> Arc<Self> {
        Self::global()
    }

    pub fn wallets(&self) -> WalletsTable {
        self.wallets.clone()
    }

    pub fn global_config(&self) -> GlobalConfigTable {
        self.global_config.clone()
    }

    pub fn global_flag(&self) -> GlobalFlagTable {
        self.global_flag.clone()
    }

    pub fn unsigned_transactions(&self) -> UnsignedTransactionsTable {
        self.unsigned_transactions.clone()
    }

    pub fn historical_prices(&self) -> HistoricalPriceTable {
        self.historical_prices.clone()
    }

    pub fn diagnostics_reports(&self) -> DiagnosticsReportsTable {
        self.diagnostics_reports.clone()
    }
}

impl Database {
    /// Replace the database file with a fresh one that keeps only completed onboarding
    ///
    /// Only the lifecycle coordinator's full wipe may call this. Returns whether onboarding
    /// stays complete in the fresh database, so callers report the committed value
    pub(crate) fn dangerous_reset_all_data(&self) -> Result<bool, error::DatabaseError> {
        let completed_onboarding = self.global_flag.get(GlobalFlagKey::CompletedOnboarding)?;

        match std::fs::remove_file(database_location()) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error::DatabaseError::DatabaseAccess(format!(
                    "unable to delete database cove_main: {error}"
                )));
            }
        }

        if let Err(error) = cove_common::logging::capture::clear_default_logs_dir() {
            error!("unable to clear diagnostics logs during data reset: {error}");
        }

        let db = Self::init_with_completed_onboarding(completed_onboarding)?;
        DATABASE.get().expect("database not initialized").swap(Arc::new(db));

        Ok(completed_onboarding)
    }

    pub fn global() -> Arc<Self> {
        Self::try_global().expect("failed to initialize main database")
    }

    pub(crate) fn initialize_for_bootstrap() -> Result<(), error::DatabaseError> {
        Self::try_global().map(drop)
    }

    fn try_global() -> Result<Arc<Self>, error::DatabaseError> {
        let db = DATABASE.get_or_try_init(|| {
            let db = Self::init()?;

            Ok::<_, error::DatabaseError>(ArcSwap::new(Arc::new(db)))
        })?;

        let db = db.load();

        Ok(Arc::clone(&db))
    }

    /// Re-open the database file and swap the global handle
    ///
    /// Used by worst-case recovery paths that need to surface errors instead of panicking
    pub fn try_reinit() -> Result<(), error::DatabaseError> {
        let Some(arc_swap) = DATABASE.get() else {
            return Ok(());
        };

        let db = Self::init()?;
        arc_swap.swap(Arc::new(db));
        Ok(())
    }

    fn init() -> Result<Self, error::DatabaseError> {
        Self::init_with_completed_onboarding(false)
    }

    fn init_with_completed_onboarding(
        completed_onboarding: bool,
    ) -> Result<Self, error::DatabaseError> {
        crate::bootstrap::ensure_storage_bootstrapped()
            .map_err_str(error::DatabaseError::BootstrapFailed)?;

        let main_db = get_or_create_main_database()?;
        let main_db_arc = Arc::new(main_db);

        let write_txn = main_db_arc.begin_write()?;
        ensure_table_type_compatibility(&write_txn)?;

        let wallets = WalletsTable::new(main_db_arc.clone(), &write_txn);
        let global_flag = GlobalFlagTable::new(main_db_arc.clone(), &write_txn);
        let global_config = GlobalConfigTable::new(main_db_arc.clone(), &write_txn);
        let global_cache = GlobalCacheTable::new(main_db_arc.clone(), &write_txn);
        let cloud_backup_state = CloudBackupStateTable::new(main_db_arc.clone(), &write_txn);
        let cloud_blob_sync_states = CloudBlobSyncStateTable::new(main_db_arc.clone(), &write_txn);
        let unsigned_transactions = UnsignedTransactionsTable::new(main_db_arc.clone(), &write_txn);
        let historical_prices = HistoricalPriceTable::new(main_db_arc.clone(), &write_txn);
        let diagnostics_reports = DiagnosticsReportsTable::new(main_db_arc, &write_txn);

        if completed_onboarding {
            global_flag.set_onboarding_complete_in_transaction(&write_txn)?;
        }

        write_txn.commit()?;

        let database = Self {
            global_flag,
            global_config,
            global_cache,
            cloud_backup_state,
            cloud_blob_sync_states,
            wallets,
            unsigned_transactions,
            historical_prices,
            diagnostics_reports,
        };

        database.backfill_onboarding_complete_from_legacy_state();

        Ok(database)
    }

    fn backfill_onboarding_complete_from_legacy_state(&self) {
        let has_any_wallets = match self.wallets.has_any_wallets() {
            Ok(has_any_wallets) => has_any_wallets,
            Err(error) => {
                warn!("failed to inspect wallets while backfilling onboarding flag: {error}");
                return;
            }
        };

        let has_persisted_onboarding_progress = match self
            .global_config
            .get(GlobalConfigKey::OnboardingProgress)
        {
            Ok(progress) => progress.is_some(),
            Err(error) => {
                warn!(
                    "failed to inspect onboarding progress while backfilling onboarding flag: {error}"
                );
                return;
            }
        };

        self.global_flag.backfill_onboarding_complete_from_legacy_state(
            has_any_wallets,
            has_persisted_onboarding_progress,
        );
    }
}

fn get_or_create_main_database() -> Result<redb::Database, error::DatabaseError> {
    encrypted_backend::open_or_create_database(&database_location())
}

pub(crate) fn database_location() -> PathBuf {
    DATABASE_LOCATION_OVERRIDE
        .get()
        .cloned()
        .unwrap_or_else(|| ROOT_DATA_DIR.join("cove.encrypted.db"))
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    use std::time::Duration;

    use cove_types::Network;

    use super::*;
    use crate::wallet::metadata::{WalletMetadata, WalletMode};

    const TEST_DATA_DIR_PREFIX: &str = "cove-test-";
    const STALE_TEST_DATA_DIR_AGE: Duration = Duration::from_secs(60 * 60);

    static TEST_ROOT: OnceLock<PathBuf> = OnceLock::new();

    // held for the process lifetime so another run's sweep can tell the root is still in use
    static TEST_ROOT_LOCK: OnceLock<std::fs::File> = OnceLock::new();

    /// Install the process test root before any test can touch the real data directory
    ///
    /// `ROOT_DATA_DIR` resolves lazily and cannot be redirected afterwards, so a test
    /// that reached it before `init_test_database` pinned the whole process to
    /// `~/.data`, and `delete_database` then removed the developer's real wallet data
    #[ctor::ctor(unsafe)]
    fn install_process_test_root() {
        process_test_data_dir();
    }

    /// Remove the process test root on normal exit; the stale sweep covers killed processes
    #[dtor::dtor(unsafe)]
    fn remove_process_test_root() {
        // a borrowed root belongs to the parent harness process, which resumes on it
        if borrowed_test_root().is_some() {
            return;
        }

        if let Some(root) = TEST_ROOT.get() {
            let _ = std::fs::remove_dir_all(root);
        }
    }

    pub(crate) fn init_test_database() {
        let root = process_test_data_dir();
        crate::app::reconcile::test_support::init_noop_updater();
        let _ = DATABASE_LOCATION_OVERRIDE.set(root.join("cove.encrypted.db"));
    }

    /// Restores the exact Payjoin choice, including an unset or unrecognized value
    pub(crate) struct RestorePayjoinFeeHelp(Option<String>);

    impl RestorePayjoinFeeHelp {
        /// Capture under the global test lock before changing fee help
        pub(crate) fn capture() -> Self {
            let config = &Database::global().global_config;
            Self(config.get(global_config::GlobalConfigKey::PayjoinFeeHelp).unwrap())
        }
    }

    impl Drop for RestorePayjoinFeeHelp {
        fn drop(&mut self) {
            let config = &Database::global().global_config;
            let key = global_config::GlobalConfigKey::PayjoinFeeHelp;
            match self.0.take() {
                Some(value) => config.set(key, value),
                None => config.delete(key),
            }
            .expect("restore the previous Payjoin fee help choice");
        }
    }

    /// Restores the selected network and wallet mode when dropped
    ///
    /// Tests that switch networks or modes bind one after the global-state lock guard, so the
    /// process-global config is restored before the lock is released, even when the test panics
    pub(crate) struct RestoreWalletTarget(global_config::SelectedWalletTarget);

    impl RestoreWalletTarget {
        /// Captures the currently selected network and wallet mode
        pub(crate) fn capture() -> Self {
            Self(Database::global().global_config.wallet_target().unwrap())
        }
    }

    impl Drop for RestoreWalletTarget {
        fn drop(&mut self) {
            let config = &Database::global().global_config;
            let global_config::SelectedWalletTarget { network, mode } = self.0;
            let _ = config.set_selected_network(network);
            let _ = match mode {
                crate::wallet::metadata::WalletMode::Main => config.set_main_mode(),
                crate::wallet::metadata::WalletMode::Decoy => config.set_decoy_mode(),
            };
        }
    }

    /// Restores the wallet target, every wallet selection and both signet wallet lists a test
    /// changes, and removes the data of signet wallets the test created
    ///
    /// Hold it after the global-state lock so it restores before the lock is released, even when
    /// the test panics
    pub(crate) struct RestoreSignetWallets {
        target: Option<RestoreWalletTarget>,
        selections: Vec<(global_config::GlobalConfigKey, Option<String>)>,
        lists: Vec<(WalletMode, Vec<WalletMetadata>)>,
    }

    impl RestoreSignetWallets {
        /// Captures the current state, then starts from empty signet wallet lists in main mode
        /// with no wallet selected
        pub(crate) fn empty() -> Self {
            use global_config::GlobalConfigKey;

            init_test_database();

            let config = &Database::global().global_config;
            let selections = [
                GlobalConfigKey::SelectedWalletId,
                GlobalConfigKey::MainSelectedWalletId,
                GlobalConfigKey::DecoySelectedWalletId,
            ]
            .into_iter()
            .map(|key| (key, config.get(key).expect("the selection reads")))
            .collect();

            let lists =
                Self::MODES.into_iter().map(|mode| (mode, Self::signet_wallets(mode))).collect();

            let restore = Self { target: Some(RestoreWalletTarget::capture()), selections, lists };

            config.set_selected_network(Network::Signet).unwrap();
            config.set_main_mode().unwrap();
            config.clear_selected_wallet().unwrap();

            // each mode keeps its own saved selection, which a later mode switch would bring back
            for key in
                [GlobalConfigKey::MainSelectedWalletId, GlobalConfigKey::DecoySelectedWalletId]
            {
                config.delete(key).unwrap();
            }

            for mode in Self::MODES {
                let _ = Database::global().wallets.save_all_wallets(Network::Signet, mode, vec![]);
            }

            restore
        }

        const MODES: [WalletMode; 2] = [WalletMode::Main, WalletMode::Decoy];

        fn signet_wallets(mode: WalletMode) -> Vec<WalletMetadata> {
            Database::global().wallets.get_all(Network::Signet, mode).unwrap_or_default()
        }
    }

    impl Drop for RestoreSignetWallets {
        fn drop(&mut self) {
            for (mode, original) in self.lists.drain(..) {
                for created in Self::signet_wallets(mode) {
                    if !original.iter().any(|wallet| wallet.id == created.id) {
                        crate::wallet::test_support::remove_wallet(&created.id);
                    }
                }

                let _ =
                    Database::global().wallets.save_all_wallets(Network::Signet, mode, original);
            }

            // a mode switch moves selection keys, so restore the target before the selections
            drop(self.target.take());

            let config = &Database::global().global_config;
            for (key, value) in self.selections.drain(..) {
                let _ = match value {
                    Some(value) => config.set(key, value),
                    None => config.delete(key),
                };
            }
        }
    }

    pub(crate) fn delete_database() {
        init_test_database();
        let root = process_test_data_dir();
        let db_path = database_location();
        let wallet_data_dir = cove_common::consts::wallet_data_dir_path();
        assert!(
            db_path.starts_with(root) && wallet_data_dir.starts_with(root),
            "test cleanup must stay inside the process test root {root:?}"
        );

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_dir_all(&wallet_data_dir);

        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).expect("failed to recreate test dir");
        }

        std::fs::create_dir_all(wallet_data_dir).expect("failed to recreate wallet data test dir");
    }

    /// Env var naming a data root owned by a parent harness process
    pub(crate) const BORROWED_TEST_ROOT_ENV: &str = "COVE_TEST_DATA_ROOT";

    /// A fresh data root for one harness case, inside this process's test root
    pub(crate) fn harness_case_root(test_name: &str) -> PathBuf {
        let parent = process_test_data_dir().join("harness");
        std::fs::create_dir_all(&parent).expect("create harness case parent");

        tempfile::Builder::new()
            .prefix(&test_name.replace("::", "-"))
            .tempdir_in(parent)
            .expect("create harness case root")
            .keep()
    }

    fn borrowed_test_root() -> Option<PathBuf> {
        std::env::var_os(BORROWED_TEST_ROOT_ENV).map(PathBuf::from)
    }

    fn process_test_data_dir() -> &'static PathBuf {
        TEST_ROOT.get_or_init(|| {
            // a harness child process reopens its parent's database, keychain and cloud files
            if let Some(path) = borrowed_test_root() {
                cove_common::consts::set_root_data_dir(path.clone())
                    .expect("borrowed test root must be installed before any data access");

                return path;
            }

            let parent = std::env::temp_dir();
            sweep_stale_test_data_dirs(&parent);

            let tempdir = tempfile::Builder::new()
                .prefix(TEST_DATA_DIR_PREFIX)
                .tempdir()
                .expect("failed to create test data directory");

            // keep the directory for the process lifetime; Drop would delete it too early
            let path = tempdir.keep();

            // locking the directory itself keeps the lock out of the root's contents and needs no
            // cleanup; flock works on read-only directory handles
            let lock = std::fs::File::open(&path).expect("failed to open test root");
            lock.lock().expect("failed to lock test root");
            let _ = TEST_ROOT_LOCK.set(lock);

            cove_common::consts::set_root_data_dir(path.clone())
                .expect("test root must be installed before any data directory access");
            assert_eq!(
                *cove_common::consts::ROOT_DATA_DIR,
                path,
                "data directory resolved before the test root was installed"
            );
            path
        })
    }

    fn sweep_stale_test_data_dirs(parent: &Path) {
        let Ok(entries) = std::fs::read_dir(parent) else {
            return;
        };

        let now = std::time::SystemTime::now();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };

            if !name.starts_with(TEST_DATA_DIR_PREFIX) {
                continue;
            }

            let Ok(metadata) = entry.metadata() else {
                continue;
            };

            if !metadata.is_dir() {
                continue;
            }

            let Ok(modified) = metadata.modified() else {
                continue;
            };

            let Ok(age) = now.duration_since(modified) else {
                continue;
            };

            // nextest runs binaries in parallel, so only remove dirs older than one hour
            if age <= STALE_TEST_DATA_DIR_AGE {
                continue;
            }

            // a run that still holds its lock is alive however long it has been running
            let root = entry.path();
            if let Ok(lock) = std::fs::File::open(&root)
                && lock.try_lock().is_err()
            {
                continue;
            }

            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn test_database_lives_under_temp_dir_not_home_data() {
        init_test_database();
        let path = database_location();
        let temp = std::env::temp_dir();

        assert!(path.starts_with(&temp), "test database {path:?} must be under {temp:?}");

        let root = &*cove_common::consts::ROOT_DATA_DIR;
        let wallet_data = cove_common::consts::wallet_data_dir_path();
        assert!(root.starts_with(&temp), "root data dir {root:?} must be under {temp:?}");
        assert!(
            wallet_data.starts_with(root),
            "wallet data {wallet_data:?} must be under {root:?}"
        );
    }
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum InsertOrUpdate {
    Insert(Timestamp),
    Update(Timestamp),
}

#[derive(Debug, Clone, Copy, derive_more::From, derive_more::AsRef, derive_more::Into)]
pub struct Timestamp(u64);
custom_newtype!(Timestamp, u64);
