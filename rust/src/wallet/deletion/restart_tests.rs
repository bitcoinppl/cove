//! Wallet deletion across real process ends
//!
//! Each phase is a separate process on one data root. It starts the app's storage with the
//! production [`bootstrap`](crate::bootstrap::bootstrap), so migrations and startup recovery run
//! as they do on a device. Every wallet is synthetic

mod full_wipe;

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use bip39::Mnemonic;
use bitcoin::hashes::{Hash as _, sha256};
use cove_common::consts::ROOT_DATA_DIR;
use cove_device::keychain::{Keychain, KeychainAccess, KeychainError};
use cove_types::{TxId, WalletId, network::Network};

use super::{
    RegisteredWalletDeletionTarget, WalletDeletionStage, WalletLocation, delete_registered_wallet,
    test_support::{durable_step, take_steps, watch_steps},
};
use crate::{
    app::{AppError, delete_wallet_with_tier},
    bdk_store::{SqliteStoreFile, file_store_data_path, sqlite_auxiliary_path, sqlite_data_path},
    database::{
        Database,
        encrypted_backend::encryption_key,
        global_config::{GlobalConfigKey, SelectedWalletTarget},
        unsigned_transactions::UnsignedTransactionRecord,
        wallet_data::{ScanState, WalletDataDb, wallet_data_directory_path},
    },
    manager::{
        cloud_backup_manager::harness::{HarnessKeychain, PhaseEnd, child_root, run_case},
        import_wallet_manager::import_mnemonic_with_target,
    },
    test_support::{raw_wallet_keychain_entries, shared_mock_keychain},
    wallet::{
        Wallet, WalletAddressType,
        metadata::{WalletMetadata, WalletMode},
    },
    wallet_lifecycle::{
        ShutdownAttemptId, ShutdownDeadlineTier, WalletLifecycleFailure,
        test_support::blocked_deletion,
    },
};

/// Every change one deletion makes that survives a restart, in order
const STEPS: [&str; 16] = [
    "wallet_mnemonic",
    "wallet_mnemonic_encryption_key_and_nonce",
    "wallet_xpub",
    "wallet_public_descriptor",
    "tap_signer_backup",
    "wallet_tap_signer_encryption_key_and_nonce_key_name",
    "Switch Replacement",
    "legacy file store",
    "Migration Output",
    "Migration Backup",
    "Live",
    "wallet data directory",
    "unsigned transactions",
    "wallet selection",
    "metadata row Decoy",
    "metadata row Main",
];

const KEYCHAIN_STEPS: usize = 6;

/// A keychain that marks each deleted entry as a durable step
#[derive(Debug, Clone)]
struct StepKeychain(HarnessKeychain);

impl KeychainAccess for StepKeychain {
    fn save(&self, key: String, value: String) -> Result<(), KeychainError> {
        self.0.save(key, value)
    }

    fn get(&self, key: String) -> Result<Option<String>, KeychainError> {
        self.0.get(key)
    }

    fn delete(&self, key: String) -> bool {
        let deleted = self.0.delete(key.clone());
        if deleted && let Some((_, item)) = key.rsplit_once("::") {
            durable_step(item);
        }

        deleted
    }

    fn delete_all_wallet_items(&self) -> Result<(), KeychainError> {
        self.0.delete_all_wallet_items()
    }
}

/// Runs one phase body inside a freshly launched app
fn launched(body: impl Future<Output = ()>) {
    with_platform(async {
        launch().await;
        body.await;
    });
}

/// Starts the app's storage the way the platforms do
async fn launch() {
    let warning = crate::bootstrap::bootstrap().await.expect("the app starts");
    assert_eq!(warning, None, "startup migrates every wallet store");
}

/// Runs one phase body with the device and keychain in place and the app not started yet
///
/// The test build starts every process with a fixed key and storage marked as set up, which would
/// skip the main database's key check, migration and recovery. This takes both back, so a launch
/// reads the key from the keychain and runs all of startup
fn with_platform(body: impl Future<Output = ()>) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("the phase runtime builds");

    runtime.block_on(async {
        crate::database::encrypted_backend::tests::forget_encryption_key();
        crate::bootstrap::reset_bootstrap_for_restore();
        crate::database::test_support::init_test_database();
        crate::test_support::init_test_device();

        let file = child_root().expect("phases run in a child").join("keychain.json");
        let keychain = HarnessKeychain::load(shared_mock_keychain().clone(), file);
        let _ = Keychain::new(Box::new(StepKeychain(keychain)));

        body.await;
    });
}

/// Imports a wallet whose synthetic seed is `seed` repeated
fn import(seed: u8, network: Network, mode: WalletMode) -> WalletId {
    let mnemonic = Mnemonic::from_entropy(&[seed; 16]).unwrap();
    import_mnemonic_with_target(mnemonic, network, mode).unwrap().id
}

fn import_on_signet(seed: u8) -> WalletId {
    import(seed, Network::Signet, WalletMode::Main)
}

async fn try_delete(id: &WalletId) -> Result<(), AppError> {
    delete_wallet_with_tier(id.clone(), ShutdownDeadlineTier::Initial, None).await
}

async fn delete(id: &WalletId) {
    try_delete(id).await.expect("wallet deletion succeeds");
}

fn signet_wallet_ids() -> Vec<WalletId> {
    let wallets = Database::global().wallets.get_all(Network::Signet, WalletMode::Main).unwrap();
    wallets.into_iter().map(|wallet| wallet.id).collect()
}

/// Names of every file in the data directory that carries the wallet's id
fn files_of(id: &WalletId) -> BTreeSet<String> {
    let id = id.as_str().to_lowercase();

    std::fs::read_dir(&*ROOT_DATA_DIR)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains(&id))
        .collect()
}

/// Writes an unencrypted copy of a wallet's store
fn export_plaintext_store(id: &WalletId, plaintext: &Path) {
    let path = sqlite_data_path(id);
    let key = hex::encode(encryption_key().unwrap());

    let store = rusqlite::Connection::open(&path).unwrap();
    store.pragma_update(None, "key", format!("x'{key}'")).unwrap();
    let export = format!(
        "ATTACH DATABASE '{}' AS plaintext KEY '';
         SELECT sqlcipher_export('plaintext');
         DETACH DATABASE plaintext;",
        plaintext.display()
    );
    store.execute_batch(&export).unwrap();
}

/// Rewrites a wallet's store without encryption, as app versions before SQLCipher left it
fn write_store_before_encryption(id: &WalletId) {
    let path = sqlite_data_path(id);
    let plaintext = path.with_extension("plaintext");
    export_plaintext_store(id, &plaintext);
    std::fs::rename(plaintext, path).unwrap();
}

fn migration_backup(id: &WalletId) -> PathBuf {
    SqliteStoreFile::MigrationBackup.beside(&sqlite_data_path(id))
}

/// The first launch after the update that added encryption keeps the old store as a backup until
/// the next launch, so a wallet deleted in between must take that backup with it
#[test]
fn a_wallet_deleted_after_the_encryption_update_stays_deleted() {
    const TEST: &str =
        concat!(module_path!(), "::a_wallet_deleted_after_the_encryption_update_stays_deleted");

    run_case(TEST, &[PhaseEnd::Exit, PhaseEnd::Exit, PhaseEnd::Exit], |phase| {
        launched(async move {
            let note = ROOT_DATA_DIR.join("deleted-wallet");
            match phase {
                0 => {
                    for seed in [1, 2] {
                        write_store_before_encryption(&import_on_signet(seed));
                    }
                }

                1 => {
                    let [deleted, kept] = signet_wallet_ids().try_into().unwrap();
                    assert!(migration_backup(&deleted).exists(), "the update keeps a backup");
                    std::fs::write(note, deleted.as_str()).unwrap();

                    delete(&deleted).await;

                    assert_eq!(signet_wallet_ids(), vec![kept.clone()]);
                    assert!(migration_backup(&kept).exists(), "the other wallet is untouched");
                }

                _ => {
                    let [kept] = signet_wallet_ids().try_into().unwrap();
                    let deleted = WalletId::from(std::fs::read_to_string(note).unwrap());

                    assert!(!Keychain::global().wallet_items_exist(&deleted));
                    assert_eq!(
                        files_of(&deleted),
                        BTreeSet::new(),
                        "the next launch must not bring a deleted wallet's store back"
                    );
                    assert_eq!(
                        files_of(&kept),
                        BTreeSet::from([format!("bdk_wallet_sqlite_{kept}.db").to_lowercase()])
                    );
                }
            }
        });
    });
}

/// A signet wallet with a row in both modes and an entry in every place a wallet can have one
fn import_doomed(seed: u8) -> WalletId {
    let id = import_on_signet(seed);
    let database = Database::global();
    Keychain::global().save_tap_signer_backup(&id, &[seed]).unwrap();
    add_wallet_data_and_draft(&id);

    let row = database.wallets.get(&id, Network::Signet, WalletMode::Main).unwrap().unwrap();
    let decoy_row = WalletMetadata { wallet_mode: WalletMode::Decoy, ..row };
    database.wallets.save_new_wallet_metadata(decoy_row).unwrap();

    id
}

fn add_wallet_data_and_draft(id: &WalletId) {
    let data = WalletDataDb::new_or_existing(id.clone()).unwrap();
    data.set_scan_state(WalletAddressType::NativeSegwit, ScanState::Completed).unwrap();

    let draft = UnsignedTransactionRecord {
        wallet_id: id.clone(),
        tx_id: TxId::preview_new(),
        confirm_details: cove_types::confirm::confirm_details_preview_new(),
        draft_id: None,
        created_at: 0,
        fee_bump: None,
    };
    Database::global().unsigned_transactions.save_tx(draft).unwrap();
}

/// Selects the wallet and leaves the files of an interrupted switch and migration beside its store
///
/// Startup tidies the migration files, so this runs in the launch that deletes the wallet
fn prepare_for_deletion(id: &WalletId, decoy: &WalletId) {
    let config = &Database::global().global_config;
    config.select_wallet(id.clone()).unwrap();
    config.set_decoy_mode().unwrap();
    config.select_wallet(decoy.clone()).unwrap();
    config.set_main_mode().unwrap();

    let store = sqlite_data_path(id);
    export_plaintext_store(id, &migration_backup(id));
    std::fs::write(file_store_data_path(id), "legacy").unwrap();
    for file in [SqliteStoreFile::SwitchReplacement, SqliteStoreFile::MigrationOutput] {
        std::fs::write(file.beside(&store), "unfinished").unwrap();
    }

    for file in [SqliteStoreFile::SwitchReplacement, SqliteStoreFile::MigrationBackup] {
        std::fs::write(sqlite_auxiliary_path(&file.beside(&store), "wal"), "").unwrap();
    }

    assert_eq!(remaining(id), STEPS, "the wallet starts with something for every step to remove");
}

/// The steps whose data the wallet still has
fn remaining(id: &WalletId) -> Vec<&'static str> {
    let database = Database::global();
    let store = sqlite_data_path(id);
    let has_row = |mode| database.wallets.get(id, Network::Signet, mode).unwrap().is_some();
    let selects = |key| {
        database.global_config.get(key).unwrap().is_some_and(|selected| selected == id.as_str())
    };

    let is_left = |step: &str| match step {
        "Switch Replacement" => SqliteStoreFile::SwitchReplacement.beside(&store).exists(),
        "legacy file store" => file_store_data_path(id).exists(),
        "Migration Output" => SqliteStoreFile::MigrationOutput.beside(&store).exists(),
        "Migration Backup" => migration_backup(id).exists(),
        "Live" => store.exists(),
        "wallet data directory" => wallet_data_directory_path(id).exists(),
        "unsigned transactions" => {
            !database.unsigned_transactions.get_by_wallet_id(id).unwrap().is_empty()
        }
        "wallet selection" => {
            selects(GlobalConfigKey::SelectedWalletId)
                || selects(GlobalConfigKey::MainSelectedWalletId)
        }
        "metadata row Decoy" => has_row(WalletMode::Decoy),
        "metadata row Main" => has_row(WalletMode::Main),
        item => shared_mock_keychain().get_entry(&format!("{id}::{item}")).is_some(),
    };

    STEPS.into_iter().filter(|step| is_left(step)).collect()
}

fn assert_gone(id: &WalletId) {
    assert_eq!(remaining(id), Vec::<&str>::new());
    assert_eq!(files_of(id), BTreeSet::new());
}

/// A wallet that no deletion here names
struct Bystander {
    id: WalletId,
    target: SelectedWalletTarget,
}

impl Bystander {
    const SPOTS: [(Network, WalletMode); 3] = [
        (Network::Signet, WalletMode::Main),
        (Network::Signet, WalletMode::Decoy),
        (Network::Bitcoin, WalletMode::Main),
    ];

    fn import_all() -> [Self; 3] {
        let mut seed = 200;
        Self::SPOTS.map(|(network, mode)| {
            seed += 1;
            let id = import(seed, network, mode);
            Keychain::global().save_tap_signer_backup(&id, &[seed]).unwrap();
            add_wallet_data_and_draft(&id);

            Self { id, target: SelectedWalletTarget { network, mode } }
        })
    }

    /// Everything the app stores for the wallet, for comparison across launches
    fn stored(&self) -> String {
        let database = Database::global();
        let SelectedWalletTarget { network, mode } = self.target;
        let store = sha256::Hash::hash(&std::fs::read(sqlite_data_path(&self.id)).unwrap());
        let data = WalletDataDb::new_or_existing(self.id.clone()).unwrap();

        format!(
            "{:?}",
            (
                raw_wallet_keychain_entries(&self.id),
                store,
                files_of(&self.id),
                data.get_scan_state(WalletAddressType::NativeSegwit).unwrap(),
                database.unsigned_transactions.get_by_wallet_id(&self.id).unwrap(),
                database.wallets.get(&self.id, network, mode).unwrap().unwrap(),
            )
        )
    }

    fn assert_loads(&self) {
        let wallet = Wallet::try_load_persisted(self.id.clone(), self.target).unwrap();
        assert_eq!(wallet.id, self.id);
    }
}

/// What earlier launches stored, for the later ones to compare with
#[derive(serde::Serialize, serde::Deserialize)]
struct Notes {
    /// Wallets whose deletion started, oldest first
    deleted: Vec<WalletId>,
    bystanders: Vec<(WalletId, String)>,
}

impl Notes {
    fn path() -> PathBuf {
        ROOT_DATA_DIR.join("deletion-notes.json")
    }

    /// Imports the bystanders and notes what the app stores for them
    fn start() {
        let bystanders =
            Bystander::import_all().map(|wallet| (wallet.id.clone(), wallet.stored())).to_vec();
        Self { deleted: Vec::new(), bystanders }.save();
    }

    fn save(&self) {
        std::fs::write(Self::path(), serde_json::to_vec(self).unwrap()).unwrap();
    }

    fn read() -> Self {
        serde_json::from_slice(&std::fs::read(Self::path()).unwrap()).unwrap()
    }

    fn bystanders(&self) -> impl Iterator<Item = (Bystander, &str)> {
        self.bystanders.iter().zip(Bystander::SPOTS).map(|((id, stored), (network, mode))| {
            let target = SelectedWalletTarget { network, mode };
            (Bystander { id: id.clone(), target }, stored.as_str())
        })
    }

    fn decoy(&self) -> &WalletId {
        &self.bystanders[1].0
    }

    fn assert_bystanders_unchanged(&self) {
        for (wallet, stored) in self.bystanders() {
            assert_eq!(wallet.stored(), stored);
        }

        let config = &Database::global().global_config;
        assert_eq!(
            config.get(GlobalConfigKey::DecoySelectedWalletId).unwrap().as_deref(),
            Some(self.decoy().as_str()),
            "decoy mode keeps its own selection"
        );
    }
}

/// Each launch deletes a wallet and is killed after a later step than the one before, so the next
/// launch finds a deletion that stopped there. That launch must see no more and no less than the
/// steps that never ran, and deleting the wallet again must finish the job
#[test]
fn a_deletion_killed_after_any_step_can_be_finished_after_a_restart() {
    const TEST: &str = concat!(
        module_path!(),
        "::a_deletion_killed_after_any_step_can_be_finished_after_a_restart"
    );

    let kills = STEPS.map(PhaseEnd::KillAt);
    let phases = [&[PhaseEnd::Exit], kills.as_slice(), &[PhaseEnd::Exit]].concat();

    run_case(TEST, &phases, |phase| {
        launched(async move {
            if phase == 0 {
                Notes::start();
                return;
            }

            let mut notes = Notes::read();
            if let Some(killed_at) = phase.checked_sub(2) {
                let interrupted = &notes.deleted[killed_at];

                // startup itself removes migration leftovers beside a store that still works
                let expected = STEPS[killed_at + 1..]
                    .iter()
                    .copied()
                    .filter(|step| !step.starts_with("Migration"))
                    .collect::<Vec<_>>();
                assert_eq!(remaining(interrupted), expected, "after {}", STEPS[killed_at]);

                delete(interrupted).await;
                assert_gone(interrupted);
                notes.assert_bystanders_unchanged();
            }

            let next = import_doomed(phase as u8);
            prepare_for_deletion(&next, notes.decoy());
            notes.deleted.push(next.clone());
            notes.save();

            watch_steps();
            delete(&next).await;

            // only the last launch gets here
            assert_eq!(take_steps(), STEPS, "every step is a place the test killed the app at");
            assert_eq!(notes.deleted.len(), STEPS.len() + 1);
            for id in &notes.deleted {
                assert_gone(id);
                delete(id).await;
            }

            notes.assert_bystanders_unchanged();
            for (wallet, _) in notes.bystanders() {
                wallet.assert_loads();
            }
        });
    });
}

/// Deletes the wallet, expecting it to fail at `stage` and to keep both rows
async fn delete_fails_at(id: &WalletId, stage: WalletDeletionStage) {
    let error = try_delete(id).await.expect_err("a failed step is not a success");
    let AppError::WalletDeletion(failure) = error else { panic!("unexpected error: {error}") };

    assert_eq!((failure.wallet_id, failure.stage), (id.clone(), stage));
    assert!(
        remaining(id).ends_with(&["metadata row Decoy", "metadata row Main"]),
        "the wallet stays listed, so it can be deleted again"
    );
}

/// A step that fails without a restart reports its stage, and the same call later succeeds
#[test]
fn a_failed_deletion_names_its_stage_and_can_be_retried() {
    const TEST: &str =
        concat!(module_path!(), "::a_failed_deletion_names_its_stage_and_can_be_retried");

    run_case(TEST, &[PhaseEnd::Exit; 4], |phase| {
        launched(async move {
            if phase == 0 {
                Notes::start();
                return;
            }

            let notes = Notes::read();
            let mut seeds = 1..;
            let doomed = || {
                let id = import_doomed(seeds.next().unwrap());
                prepare_for_deletion(&id, notes.decoy());
                id
            };

            match phase {
                1 => refused_and_incomplete_deletions(doomed).await,
                2 => failed_keychain_deletions(doomed).await,
                _ => failed_file_deletions(doomed).await,
            }

            notes.assert_bystanders_unchanged();
        });
    });
}

async fn refused_and_incomplete_deletions(mut doomed: impl FnMut() -> WalletId) {
    let id = doomed();

    // an attempt from before a restart is unknown, one for another wallet names the wrong wallet,
    // and each tier needs its own kind of request, so none of these may delete anything
    let stale = ShutdownAttemptId { value: "earlier launch".into() };
    let other = blocked_deletion(WalletId::preview_new_random());
    let own = blocked_deletion(id.clone());
    for (tier, attempt) in [
        (ShutdownDeadlineTier::Retry, Some(stale)),
        (ShutdownDeadlineTier::Retry, Some(other)),
        (ShutdownDeadlineTier::Retry, None),
        (ShutdownDeadlineTier::Initial, Some(own.clone())),
    ] {
        let refused = delete_wallet_with_tier(id.clone(), tier, attempt).await;
        assert!(
            matches!(
                refused,
                Err(AppError::WalletLifecycle(WalletLifecycleFailure::CoordinatorBusy))
            ),
            "{refused:?}"
        );
        assert_eq!(remaining(&id), STEPS);
    }

    delete_wallet_with_tier(id.clone(), ShutdownDeadlineTier::Retry, Some(own)).await.unwrap();
    assert_gone(&id);

    // a row that vanished after the inventory was read is not a finished deletion
    let id = doomed();
    let missing = WalletLocation { network: Network::Testnet, wallet_mode: WalletMode::Main };
    let target = RegisteredWalletDeletionTarget { wallet_id: id.clone(), locations: vec![missing] };
    let failure = delete_registered_wallet(&target).unwrap_err();
    assert_eq!(failure.stage, WalletDeletionStage::Metadata);
    assert_eq!(remaining(&id), ["metadata row Decoy", "metadata row Main"]);

    delete(&id).await;
    assert_gone(&id);
}

async fn failed_keychain_deletions(mut doomed: impl FnMut() -> WalletId) {
    for (index, entry) in STEPS[..KEYCHAIN_STEPS].iter().enumerate() {
        let id = doomed();
        shared_mock_keychain().fail_delete_at(index + 1);
        delete_fails_at(&id, WalletDeletionStage::Keychain).await;
        assert!(remaining(&id).contains(entry), "the entry is still there");
        assert!(remaining(&id).contains(&"Live"), "secrets go before the store");

        delete(&id).await;
        assert_gone(&id);
    }
}

async fn failed_file_deletions(mut doomed: impl FnMut() -> WalletId) {
    for (file, stage) in [
        (SqliteStoreFile::SwitchReplacement, WalletDeletionStage::AddressSwitchStore),
        (SqliteStoreFile::MigrationOutput, WalletDeletionStage::BdkArtifacts),
        (SqliteStoreFile::MigrationBackup, WalletDeletionStage::BdkArtifacts),
    ] {
        let id = doomed();

        // a directory in the place of a file cannot be removed as a file
        let path = file.beside(&sqlite_data_path(&id));
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();

        delete_fails_at(&id, stage).await;
        assert!(remaining(&id).contains(&"Live"), "the live store goes last");

        std::fs::remove_dir(&path).unwrap();
        delete(&id).await;
        assert_gone(&id);
    }
}
