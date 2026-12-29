//! Killing a replacement or a restore of a backup before each durable write it makes
//!
//! Each sweep runs the real app and kills its process before write 1, 2, 3 and so on until the
//! scenario finishes, then launches a new process on what that kill left. Two things must hold
//! after every kill. The provider still holds a whole backup that the user's passkeys open, judged
//! from the provider's contents alone, as a new device would find it. And the app the user comes
//! back to offers a way to finish that ends on one consistent backup.
//!
//! Each test body runs in child processes; see [`super::run_kill_sweep`]
#![cfg(test)]

use std::collections::BTreeSet;
use std::time::Duration;

use bip39::Mnemonic;
use cove_cspp::backup_data::{
    EncryptedMasterKeyBackup, EncryptedWalletBackup, WalletSecret as CloudWalletSecret,
};
use cove_cspp::master_key::MasterKey;
use cove_cspp::master_key_crypto::decrypt_master_key;
use cove_cspp::wallet_crypto::{decrypt_wallet_backup, encrypt_wallet_entry};
use cove_cspp::{Cspp, MasterKeyPromotionStatus};
use cove_device::keychain::Keychain;

use super::process::child_root;
use super::{
    CloudCall, HarnessCloud, NextAction as N, PasskeyMode, PhaseEnd, SweepPhase, SweptDevice,
    TestApp, UserPasskeys, keychain_namespace, load_detail, open_durable_state, persisted,
    run_case, run_kill_sweep, sweep_durable_writes,
};
use crate::bdk_store::BdkStore;
use crate::database::Database;
use crate::database::cloud_backup::PersistedCloudBackupState;
use crate::database::wallet_data::delete_wallet_data_directory;
use crate::manager::cloud_backup_manager::ops::test_support::{
    MockCloudDurableContents, save_hot_wallet,
};
use crate::manager::cloud_backup_manager::screen::{
    CloudBackupSavedPasskeyControl as Control, CloudBackupSavedPasskeyLifecycle as Paused,
    CloudBackupScreenBody as Body,
};
use crate::manager::cloud_backup_manager::{
    CloudBackupEnableContext, CloudBackupKeychain, CloudBackupManagerAction as Action,
    CloudBackupStore, CloudBackupVerificationSource, VerificationState,
};

/// The seeds the backup exists to keep; losing either is losing money
const SEEDS: [&str; 2] = [
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
    "legal winner thank year wave sausage worth useful legal winner thank yellow",
];

/// How long a newly registered passkey is given before Cove asks the user to confirm it
const PASSKEY_AVAILABILITY_WAIT: Duration = Duration::from_secs(3);

/// How many minutes the uploads a kill interrupted get to be retried and confirmed
const UPLOAD_CONFIRMATION_ROUNDS: usize = 10;

/// Which passkey a replacement of the backup ends up using
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Replacement {
    /// The user picks none of their passkeys, so the app registers one and waits for the user to
    /// confirm it
    RegistersPasskey,
    /// The user picks the passkey of the backup being replaced
    ReusesPasskey,
}

fn seeds() -> BTreeSet<String> {
    SEEDS.map(str::to_owned).into()
}

/// The namespaces a new device could restore every seed from, with nothing but what the provider
/// holds and the passkeys in the user's account
///
/// This opens the files itself instead of asking the app, so an app that misjudges what is
/// recoverable can't make a lost backup look whole
fn whole_backups(contents: &MockCloudDurableContents, passkeys: &[Vec<u8>]) -> BTreeSet<String> {
    contents
        .master_key_backups
        .iter()
        .filter(|(namespace, wrapper)| {
            opened_by_any(wrapper, passkeys)
                .is_some_and(|key| stored_seeds(contents, namespace, &key).is_superset(&seeds()))
        })
        .map(|(namespace, _)| namespace.clone())
        .collect()
}

fn opened_by_any(wrapper: &[u8], passkeys: &[Vec<u8>]) -> Option<MasterKey> {
    let wrapper: EncryptedMasterKeyBackup = serde_json::from_slice(wrapper).ok()?;
    passkeys.iter().find_map(|credential| {
        decrypt_master_key(&wrapper, &UserPasskeys::prf(credential, &wrapper.prf_salt)).ok()
    })
}

fn stored_seeds(
    contents: &MockCloudDurableContents,
    namespace: &str,
    key: &MasterKey,
) -> BTreeSet<String> {
    contents
        .wallet_backups
        .iter()
        .filter(|((stored_in, _), _)| stored_in == namespace)
        .filter_map(|(_, record)| {
            let record: EncryptedWalletBackup = serde_json::from_slice(record).ok()?;
            let entry = decrypt_wallet_backup(&record, &key.critical_data_key()).ok()?;
            match &entry.secret {
                CloudWalletSecret::Mnemonic(words) => Some(words.clone()),
                _ => None,
            }
        })
        .collect()
}

/// The whole backups on disk right now, before the app of this phase ran
fn whole_backups_on_disk() -> BTreeSet<String> {
    whole_backups(&HarnessCloud::stored_contents(), UserPasskeys::load().credentials())
}

/// Launches as the platforms do after a kill, and checks the launch asked for no passkey
fn launch() -> TestApp {
    open_durable_state();

    // the app's bootstrap runs this between opening the database and starting Cloud Backup
    crate::backup::recovery::recover_restore_markers().expect("bootstrap recovers the restores");

    let mut app = TestApp::launch_with_passkey(PasskeyMode::FailOnAnyInteractiveCall);
    app.passkey.use_account(UserPasskeys::load());
    app.cloud.list_uploads();

    // both platforms take up uploads left unconfirmed at startup, and iOS then checks the backup,
    // which uploads the wallets it lacks. On Android that upload waits for the user's Sync Now
    app.manager().resume_pending_cloud_upload_verification();
    let manager = app.manager().clone();
    app.block_on("the startup integrity check", async move {
        cove_tokio::task::spawn(async move { manager.verify_backup_integrity().await }).await
    })
    .expect("the integrity check finishes");
    app.quiesce().then_cannot(&[N::RetryLoad, N::ResetOnThisDevice]);
    assert!(app.passkey.interactive_calls().is_empty(), "{}", app.describe());

    app.passkey.set_mode(PasskeyMode::Succeeds);
    app
}

fn pick(app: &TestApp, passkey: Option<Vec<u8>>) {
    app.passkey.account(|account| account.pick(passkey));
}

/// Confirms the passkey the paused work registered
fn confirm_the_new_passkey(app: &mut TestApp) {
    app.tap_saved_passkey(Control::Confirm).then_cannot(&[N::Enable]);
    app.quiesce().then_can(&[N::TurnOff]);
}

/// Runs the platform's own Enable on a device holding every seed, to its confirmed end
fn enable_with_every_seed(app: &mut TestApp) -> String {
    let wallets: Vec<_> = SEEDS
        .iter()
        .enumerate()
        .map(|(nth, words)| {
            save_hot_wallet(&format!("Wallet {nth}"), Mnemonic::parse(*words).expect("a seed"))
        })
        .collect();
    let (network, mode) = (wallets[0].network, wallets[0].wallet_mode);
    Database::global().wallets().save_all_wallets(network, mode, wallets).expect("save wallets");

    app.dispatch(Action::EnableCloudBackup(CloudBackupEnableContext::settings_manual()))
        .then_cannot(&[N::TurnOff]);
    app.advance_clock(PASSKEY_AVAILABILITY_WAIT).then_cannot(&[N::TurnOff]);
    confirm_the_new_passkey(app);

    keychain_namespace().expect("a configured namespace")
}

fn seeded_namespace_file() -> std::path::PathBuf {
    child_root().expect("a harness phase").join("seeded-namespace")
}

fn seed_a_backup() -> TestApp {
    let mut app = launch();
    let namespace = enable_with_every_seed(&mut app);
    std::fs::write(seeded_namespace_file(), &namespace).expect("save the namespace");
    assert_eq!(whole_backups_on_disk(), [namespace].into(), "{}", app.describe());
    assert_consistent(&mut app);
    app
}

/// The backup the seed made, which every replacement here replaces
fn seeded_namespace() -> String {
    std::fs::read_to_string(seeded_namespace_file()).expect("the seeded namespace")
}

/// Everything Cloud Backup stores in different places agrees on one whole backup, and the app's
/// own verification proves it
fn assert_consistent(app: &mut TestApp) {
    let namespace = keychain_namespace().unwrap_or_else(|| panic!("no backup\n{}", app.describe()));
    let keychain = CloudBackupKeychain::global();
    let cspp = Cspp::new(Keychain::global().clone());

    assert!(matches!(persisted(), PersistedCloudBackupState::Configured(_)), "{}", app.describe());
    let active = cspp.load_master_key_from_store().expect("read the key").expect("an active key");
    assert_eq!(active.namespace_id(), namespace, "the active key is another backup's");
    assert_eq!(
        cspp.master_key_promotion_status().expect("read the promotion"),
        MasterKeyPromotionStatus::None
    );
    assert_eq!(keychain.load_pending_enable_journal().expect("read the journal"), None);

    let contents = HarnessCloud::stored_contents();
    let credential = keychain.load_credential_id().expect("read the credential").expect("one");
    let salt = keychain.load_prf_salt().expect("read the salt").expect("one");
    let wrapper = contents.master_key_backups.get(&namespace).expect("the backup's wrapper");
    let wrapper: EncryptedMasterKeyBackup = serde_json::from_slice(wrapper).expect("a wrapper");
    assert_eq!(wrapper.prf_salt, salt, "this device's salt doesn't open its own backup");
    let opened = decrypt_master_key(&wrapper, &UserPasskeys::prf(&credential, &salt))
        .expect("this device's passkey opens its own backup");
    assert_eq!(opened.as_bytes(), active.as_bytes());
    assert_eq!(stored_seeds(&contents, &namespace, &opened), seeds(), "{}", app.describe());
    assert_eq!(seeds_on_device(), seeds(), "{}", app.describe());

    let_uploads_confirm(app);
    pick(app, Some(credential));
    app.dispatch(Action::StartVerification(CloudBackupVerificationSource::CloudBackupDetail))
        .then_cannot(&[N::Enable]);
    app.quiesce().then_can(&[N::TurnOff]);
    assert!(
        matches!(app.manager().model_snapshot().verification, VerificationState::Verified(_)),
        "{}",
        app.describe()
    );
}

/// Moves the clock until the provider confirmed every upload the app queued, as a user who comes
/// back later finds it; a Verify before that only joins the confirmation
fn let_uploads_confirm(app: &mut TestApp) {
    for _ in 0..UPLOAD_CONFIRMATION_ROUNDS {
        if !app.manager().has_pending_cloud_upload_verification() {
            return;
        }

        app.advance_clock(Duration::from_secs(60)).then_can(&[N::TurnOff]);
    }

    panic!("the uploads were never confirmed\n{}", app.describe());
}

/// The seeds of the wallets on this device, each wallet exactly once
fn seeds_on_device() -> BTreeSet<String> {
    let wallets = CloudBackupStore::global().all_wallets().expect("read the wallets");
    let seeds: Vec<_> = wallets
        .iter()
        .map(|wallet| {
            let seed = Keychain::global().get_wallet_key(&wallet.id).expect("read the seed");
            seed.unwrap_or_else(|| panic!("{} has no seed", wallet.name)).to_string()
        })
        .collect();
    let distinct: BTreeSet<_> = seeds.iter().cloned().collect();
    assert_eq!(distinct.len(), seeds.len(), "a wallet came back twice: {wallets:#?}");
    distinct
}

/// Starts replacing the configured backup, through the pause when it registers a passkey
fn replace_the_backup(app: &mut TestApp, replacement: Replacement) {
    let first = app.passkey.account(|account| account.credentials().first().cloned());
    match replacement {
        Replacement::RegistersPasskey => pick(app, None),
        Replacement::ReusesPasskey => pick(app, first),
    }

    load_detail(app);
    app.dispatch(Action::ReinitializeBackup).then_cannot(&[N::Enable]);
    app.quiesce().then_cannot(&[N::Enable]);

    if replacement == Replacement::RegistersPasskey {
        assert!(app.saved_passkey_confirmation().is_some(), "no pause\n{}", app.describe());
        confirm_the_new_passkey(app);
    }
}

fn sweep_a_replacement(test: &str, replacement: Replacement) -> Option<Vec<String>> {
    run_kill_sweep(test, SweptDevice::Same, |phase| match phase {
        SweepPhase::Seed => drop(seed_a_backup()),
        SweepPhase::Scenario => {
            let mut app = launch();
            sweep_durable_writes();
            replace_the_backup(&mut app, replacement);
        }

        SweepPhase::Recovery => {
            let replaced = seeded_namespace();
            let whole = whole_backups_on_disk();
            assert!(whole.contains(&replaced), "the kill left only {whole:?}, not {replaced}");

            let mut app = launch();
            let paused = app.saved_passkey_confirmation();
            match app.manager().published_screen().body {
                Body::SavedPasskeyConfirmation(_) => {
                    let lifecycle = paused.expect("the pause on screen").lifecycle;
                    assert_eq!(lifecycle, Paused::Reinitialize, "{}", app.describe());
                    confirm_the_new_passkey(&mut app);
                }

                Body::Configured(_) => {
                    assert_consistent(&mut app);
                    if keychain_namespace().as_ref() == Some(&replaced) {
                        replace_the_backup(&mut app, replacement);
                    }
                }

                body => panic!("the launch after the kill shows {body:#?}\n{}", app.describe()),
            }

            assert_ne!(keychain_namespace(), Some(replaced.clone()), "{}", app.describe());
            assert_consistent(&mut app);

            // the replaced backup is the user's to delete, so nothing here may touch it
            assert!(whole_backups_on_disk().contains(&replaced), "{}", app.describe());
            assert_eq!(app.cloud.count(CloudCall::DeleteNamespace), 0);
            assert_eq!(app.cloud.count(CloudCall::DeleteWallet), 0);
        }
    })
}

/// Asserts the sweep killed the scenario around each of these writes, so a scenario that stopped
/// reaching one of its commit points fails instead of passing on fewer kills
fn assert_swept(writes: &[String], expected: &[&str]) {
    let mut rest = writes.iter();
    for write in expected {
        assert!(
            rest.any(|swept| swept == write),
            "no kill before {write:?}, in order, among {writes:#?}"
        );
    }
}

#[test]
fn a_replacement_killed_at_any_write_keeps_the_replaced_backup() {
    let test =
        concat!(module_path!(), "::a_replacement_killed_at_any_write_keeps_the_replaced_backup");
    let Some(writes) = sweep_a_replacement(test, Replacement::RegistersPasskey) else { return };
    assert_swept(&writes, &[STAGING, &["passkey registration"], UPLOAD_AND_PROMOTION].concat());
}

#[test]
fn a_replacement_reusing_the_passkey_killed_at_any_write_keeps_the_replaced_backup() {
    let test = concat!(
        module_path!(),
        "::a_replacement_reusing_the_passkey_killed_at_any_write_keeps_the_replaced_backup"
    );
    let Some(writes) = sweep_a_replacement(test, Replacement::ReusesPasskey) else { return };
    assert_swept(&writes, &[STAGING, UPLOAD_AND_PROMOTION].concat());
}

/// The new key is staged beside the active one before anything leaves the device
const STAGING: &[&str] = &[
    "keychain save cspp::v1::pending_enable_journal",
    "keychain save cspp::v1::staged_master_key_encryption_key_and_nonce",
    "keychain save cspp::v1::staged_master_key",
    "keychain save cspp::v1::pending_enable_journal",
];

/// The new backup is whole at the provider before this device's keys name it, and the record that
/// says so is committed before the journal that could roll it back goes
const UPLOAD_AND_PROMOTION: &[&str] = &[
    "keychain save cspp::v1::pending_enable_journal",
    "cloud UploadMasterKey",
    "cloud UploadWallet",
    "cloud UploadWallet",
    "keychain save cspp::v1::pending_enable_journal",
    "keychain save cspp::v1::master_key_promotion_journal",
    "keychain save cspp::v1::master_key_encryption_key_and_nonce",
    "keychain save cspp::v1::master_key",
    "keychain save cspp::v1::credential_id",
    "keychain save cspp::v1::prf_salt",
    "keychain save cspp::v1::namespace_id",
    "database commit",
    "keychain delete cspp::v1::staged_master_key_encryption_key_and_nonce",
    "keychain delete cspp::v1::staged_master_key",
    "keychain delete cspp::v1::master_key_promotion_journal",
    "keychain delete cspp::v1::pending_enable_journal",
    "database commit",
];

/// What the user taps on the device whose restore was killed
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retry {
    Restore,
    Enable,
}

fn restore(app: &mut TestApp) {
    let first = app.passkey.account(|account| account.credentials().first().cloned());
    pick(app, first);
    app.dispatch(Action::RestoreFromCloudBackup).then_cannot(&[N::TurnOff]);
    app.quiesce().then_cannot(&[N::Enable]);
}

fn sweep_a_restore(test: &str, device: SweptDevice, retry: Retry) -> Option<Vec<String>> {
    run_kill_sweep(test, device, |phase| match phase {
        SweepPhase::Seed => drop(seed_a_backup()),
        SweepPhase::Scenario => {
            let mut app = launch();
            sweep_durable_writes();
            restore(&mut app);
        }

        SweepPhase::Recovery => {
            let whole = whole_backups_on_disk();
            assert_eq!(whole.len(), 1, "the kill left {whole:?}");

            let mut app = launch();
            match (app.manager().published_screen().body, retry) {
                (Body::Configured(_), _) => {}
                (Body::Disabled, Retry::Restore) => restore(&mut app),
                (Body::Disabled, Retry::Enable) => {
                    let first =
                        app.passkey.account(|account| account.credentials().first().cloned());
                    pick(&app, first);
                    let context = CloudBackupEnableContext::settings_manual();
                    app.dispatch(Action::EnableCloudBackup(context)).then_cannot(&[N::RetryLoad]);
                    app.quiesce().then_can(&[N::TurnOff]);
                }

                (body, _) => {
                    panic!("the launch after the kill shows {body:#?}\n{}", app.describe())
                }
            }

            if retry == Retry::Restore {
                assert_consistent(&mut app);
            }
            assert!(whole_backups_on_disk().is_superset(&whole), "{}", app.describe());
            assert_eq!(app.cloud.count(CloudCall::DeleteNamespace), 0);
            assert_eq!(app.cloud.count(CloudCall::DeleteWallet), 0);
        }
    })
}

/// The wrapper is written back in place, then this device's keys name the backup, then the record
const ACTIVATION: &[&str] = &[
    "cloud UploadMasterKey",
    "keychain save cspp::v1::credential_id",
    "keychain save cspp::v1::prf_salt",
    "keychain save cspp::v1::namespace_id",
    "keychain save cspp::v1::master_key_encryption_key_and_nonce",
    "keychain save cspp::v1::master_key",
    "database commit",
    "cloud UploadWallet",
    "cloud UploadWallet",
    "database commit",
];

/// A device without the wallets saves each one, seed first, before the backup becomes its own
const WALLET: &[&str] = &["keychain save wallet_mnemonic", "database commit", "database commit"];

#[test]
fn a_restore_killed_at_any_write_can_be_restored_again() {
    let test = concat!(module_path!(), "::a_restore_killed_at_any_write_can_be_restored_again");
    let Some(writes) = sweep_a_restore(test, SweptDevice::New, Retry::Restore) else { return };
    assert_swept(&writes, &[WALLET, WALLET, ACTIVATION].concat());
}

#[test]
fn a_restore_on_a_reinstalled_app_killed_at_any_write_can_be_restored_again() {
    let test = concat!(
        module_path!(),
        "::a_restore_on_a_reinstalled_app_killed_at_any_write_can_be_restored_again"
    );
    let Some(writes) = sweep_a_restore(test, SweptDevice::Reinstalled, Retry::Restore) else {
        return;
    };
    assert_swept(&writes, ACTIVATION);
}

#[test]
fn enable_after_a_restore_killed_at_any_write_keeps_the_backup() {
    let test =
        concat!(module_path!(), "::enable_after_a_restore_killed_at_any_write_keeps_the_backup");
    let Some(writes) = sweep_a_restore(test, SweptDevice::New, Retry::Enable) else { return };
    assert_swept(&writes, &[WALLET, WALLET, ACTIVATION].concat());
}

/// Leaves a current backup of the first wallet beside the replaced one, which alone still holds
/// the second
fn seed_a_backup_to_merge() {
    let mut app = seed_a_backup();
    let replaced = seeded_namespace();

    let wallets = CloudBackupStore::global().all_wallets().expect("read the wallets");
    let (kept, gone): (Vec<_>, Vec<_>) =
        wallets.into_iter().partition(|wallet| wallet.name == "Wallet 0");
    let (network, mode) = (kept[0].network, kept[0].wallet_mode);
    Database::global().wallets().save_all_wallets(network, mode, kept).expect("save the wallets");
    assert!(Keychain::global().delete_wallet_items(&gone[0].id));

    replace_the_backup(&mut app, Replacement::ReusesPasskey);
    let_uploads_confirm(&mut app);

    // the replacement may open the data of a wallet the replaced backup still lists
    delete_wallet_data_directory(&gone[0].id).expect("delete the wallet's data");
    BdkStore::delete_wallet_stores(&gone[0].id).expect("delete the wallet's store");

    assert_ne!(keychain_namespace(), Some(replaced.clone()), "{}", app.describe());
    assert_eq!(whole_backups_on_disk(), [replaced].into(), "{}", app.describe());
}

fn merge_the_other_backup(app: &mut TestApp) {
    let first = app.passkey.account(|account| account.credentials().first().cloned());
    pick(app, first);
    load_detail(app);
    app.dispatch(Action::RecoverOtherBackups).then_can(&[N::TurnOff]);
    app.quiesce().then_can(&[N::TurnOff]);
    let_uploads_confirm(app);
}

/// Recover Other Backups is the one flow here that deletes a backup by itself, so the last copy
/// of the second wallet moves from the deleted backup to the current one
#[test]
fn a_merge_killed_at_any_write_keeps_every_wallet_recoverable() {
    let test =
        concat!(module_path!(), "::a_merge_killed_at_any_write_keeps_every_wallet_recoverable");
    let writes = run_kill_sweep(test, SweptDevice::Same, |phase| match phase {
        SweepPhase::Seed => seed_a_backup_to_merge(),
        SweepPhase::Scenario => {
            let mut app = launch();
            sweep_durable_writes();
            merge_the_other_backup(&mut app);
        }

        SweepPhase::Recovery => {
            assert!(!whole_backups_on_disk().is_empty(), "no backup holds every wallet");

            let mut app = launch();
            let_uploads_confirm(&mut app);
            let replaced = seeded_namespace();
            if HarnessCloud::stored_contents().master_key_backups.contains_key(&replaced) {
                merge_the_other_backup(&mut app);
            }

            let active = keychain_namespace().expect("the current backup");
            assert_eq!(whole_backups_on_disk(), [active].into(), "{}", app.describe());
            assert_consistent(&mut app);
        }
    });
    let Some(writes) = writes else { return };
    assert_swept(&writes, MERGE);
}

const MERGE: &[&str] = &[
    "keychain save wallet_mnemonic",
    "database commit",
    "cloud UploadWallet",
    "database commit",
    "cloud DeleteNamespace",
    "database commit",
];

/// The sweeps rest on [`whole_backups`], so this shows it sees each way a backup can stop being
/// one a new device could restore
#[test]
fn a_backup_missing_any_part_is_not_whole() {
    let test = concat!(module_path!(), "::a_backup_missing_any_part_is_not_whole");
    run_case(test, &[PhaseEnd::Exit], |_| {
        drop(seed_a_backup());
        let namespace = seeded_namespace();
        let passkeys = UserPasskeys::load().credentials().to_vec();
        let whole = HarnessCloud::stored_contents();
        assert_eq!(whole_backups(&whole, &passkeys), [namespace].into());

        assert_eq!(whole_backups(&whole, &[]), BTreeSet::new(), "opened without a passkey");
        assert_eq!(whole_backups(&whole, &[vec![9; 16]]), BTreeSet::new(), "opened by another");

        let mut no_wrapper = whole.clone();
        no_wrapper.master_key_backups.clear();
        assert_eq!(whole_backups(&no_wrapper, &passkeys), BTreeSet::new());

        for lost in 0..SEEDS.len() {
            let mut a_wallet_short = whole.clone();
            a_wallet_short.wallet_backups.remove(lost);
            assert_eq!(whole_backups(&a_wallet_short, &passkeys), BTreeSet::new());
        }
    });
}

#[test]
fn startup_waits_for_the_current_wrapper_even_under_another_passkey() {
    use super::app::{bounded_block_on, startup_providers};
    use crate::manager::cloud_backup_manager::catastrophic_recovery::{
        CatastrophicRecoveryError, reset_local_data_for_cloud_restore,
    };
    use cove_cspp::backup_data::MASTER_KEY_RECORD_ID;
    use cove_device::cloud_storage::{CloudBackupUploadStatus, CloudStorage};

    let test = concat!(
        module_path!(),
        "::startup_waits_for_the_current_wrapper_even_under_another_passkey"
    );
    run_case(test, &[PhaseEnd::Exit, PhaseEnd::Exit], |phase| {
        if phase == 0 {
            let mut app = seed_a_backup();
            replace_the_backup(&mut app, Replacement::RegistersPasskey);
            let_uploads_confirm(&mut app);
            return;
        }

        let (cloud, passkey) = startup_providers();
        let active = keychain_namespace().unwrap();
        assert_ne!(active, seeded_namespace());
        let mut account = UserPasskeys::load();
        assert_eq!(account.credentials().len(), 2);
        account.pick(account.credentials().first().cloned());
        passkey.use_account(account);
        cloud.list_uploads();
        cloud.inner.set_legacy_wrapper_uploaded(active.clone());
        cloud.inner.set_master_key_upload_pending(active.clone());

        let client = CloudStorage::global_explicit_client();
        let any_copy = bounded_block_on(
            "legacy wrapper",
            client.is_backup_uploaded(active.clone(), MASTER_KEY_RECORD_ID.to_owned()),
        );
        assert_eq!(any_copy.unwrap(), CloudBackupUploadStatus::Uploaded);

        let attempt = || bounded_block_on("startup restore", reset_local_data_for_cloud_restore());
        assert!(matches!(attempt(), Err(CatastrophicRecoveryError::BackupNotVerified)));
        assert_eq!(keychain_namespace().as_deref(), Some(active.as_str()));
        assert_eq!(seeds_on_device(), seeds());
        assert_eq!(cloud.count(CloudCall::DownloadWallet), 0);

        cloud.inner.finish_master_key_upload(&active);
        attempt().expect("the other passkey now gives a definite mismatch");
        assert_eq!(cloud.count(CloudCall::DownloadWallet), 2);
        assert_eq!(keychain_namespace(), None);
    });
}

#[test]
fn startup_restore_requires_a_conclusive_answer_for_both_folders() {
    use super::CloudFault;
    use super::app::{bounded_block_on, startup_providers};
    use crate::manager::cloud_backup_manager::catastrophic_recovery::{
        CatastrophicRecoveryError, reset_local_data_for_cloud_restore,
    };
    use cove_device::cloud_storage::CloudStorageError;

    let test =
        concat!(module_path!(), "::startup_restore_requires_a_conclusive_answer_for_both_folders");
    run_case(test, &[PhaseEnd::Exit, PhaseEnd::Exit], |phase| {
        if phase == 0 {
            seed_a_backup_to_merge();
            return;
        }

        let (cloud, passkey) = startup_providers();
        let active = keychain_namespace().unwrap();
        let local = seeds_on_device();
        assert_eq!(local.len(), 1);
        let mut account = UserPasskeys::load();
        account.pick(account.credentials().first().cloned());
        passkey.use_account(account);
        cloud.list_uploads();

        let attempt = || bounded_block_on("startup restore", reset_local_data_for_cloud_restore());
        let refused = || {
            assert!(matches!(attempt(), Err(CatastrophicRecoveryError::BackupNotVerified)));
            assert_eq!(keychain_namespace().as_deref(), Some(active.as_str()));
            assert_eq!(seeds_on_device(), local);
            assert_eq!(cloud.count(CloudCall::DownloadWallet), 0);
        };

        cloud.inner.set_master_key_upload_pending(active.clone());
        refused();
        cloud.inner.finish_master_key_upload(&active);

        cloud.script_next(
            CloudCall::DownloadMasterKey,
            CloudFault::Fail(CloudStorageError::Offline("interrupted".into())),
        );
        refused();
        assert!(cloud.pending_scripts().is_empty());

        passkey.set_mode(PasskeyMode::TargetedPresentationFailure);
        refused();
        passkey.set_mode(PasskeyMode::Succeeds);
        attempt().expect("both folders can be read again");
        assert_eq!(cloud.count(CloudCall::DownloadWallet), 3);
        assert_eq!(keychain_namespace(), None);
    });
}

#[test]
fn startup_restore_requires_every_wallet_before_cleanup() {
    use super::app::{bounded_block_on, startup_providers};
    use super::{CallId, CloudFault};
    use crate::manager::cloud_backup_manager::catastrophic_recovery::{
        CatastrophicRecoveryError, reset_local_data_for_cloud_restore,
    };
    use cove_device::cloud_storage::CloudStorageError;

    let test = concat!(module_path!(), "::startup_restore_requires_every_wallet_before_cleanup");
    run_case(test, &[PhaseEnd::Exit, PhaseEnd::Exit], |phase| {
        if phase == 0 {
            drop(seed_a_backup());
            return;
        }

        let (cloud, passkey) = startup_providers();
        let namespace = seeded_namespace();
        let mut account = UserPasskeys::load();
        account.pick(account.credentials().first().cloned());
        passkey.use_account(account);
        cloud.list_uploads();

        let attempt = || bounded_block_on("startup restore", reset_local_data_for_cloud_restore());
        let refused = || {
            assert!(matches!(attempt(), Err(CatastrophicRecoveryError::BackupNotVerified)));
            assert_eq!(keychain_namespace().as_deref(), Some(namespace.as_str()));
            assert_eq!(seeds_on_device(), seeds());
            assert_eq!(cloud.count(CloudCall::DeleteNamespace), 0);
        };

        passkey.set_mode(PasskeyMode::NotCompleted);
        refused();
        assert_eq!(cloud.count(CloudCall::DownloadWallet), 0);

        passkey.set_mode(PasskeyMode::Succeeds);
        cloud.inner.set_master_key_upload_pending(namespace.clone());
        refused();
        assert_eq!(cloud.count(CloudCall::DownloadWallet), 0);
        cloud.inner.finish_master_key_upload(&namespace);

        cloud.script(
            CallId::new(CloudCall::DownloadWallet, 2),
            CloudFault::Fail(CloudStorageError::Offline("interrupted".into())),
        );
        refused();
        assert_eq!(cloud.count(CloudCall::DownloadWallet), 2);
        assert!(cloud.pending_scripts().is_empty());

        let contents = cloud.inner.durable_contents();
        let ((folder, record), bytes) = &contents.wallet_backups[0];
        cloud.inner.set_wallet_backup(folder.clone(), record.clone(), vec![0]);
        refused();

        // this file opens, but the normal import cannot decompress its labels
        let wrapper = &contents.master_key_backups[folder];
        let key = opened_by_any(wrapper, UserPasskeys::load().credentials()).unwrap();
        let encrypted = serde_json::from_slice(bytes).unwrap();
        let mut entry = decrypt_wallet_backup(&encrypted, &key.critical_data_key()).unwrap();
        entry.labels_zstd_jsonl = Some(vec![1, 2, 3]);
        let unreadable = encrypt_wallet_entry(&entry, &key.critical_data_key()).unwrap();
        cloud.inner.set_wallet_backup(
            folder.clone(),
            record.clone(),
            serde_json::to_vec(&unreadable).unwrap(),
        );
        refused();

        cloud.inner.restore_durable_contents(contents);
        cloud.script_next(CloudCall::ListWalletFiles, CloudFault::Listing(Vec::new()));
        refused();

        // the authoritative listing works even when iCloud has no locally visible files
        cloud.inner.set_wallet_files_snapshot(namespace.clone(), Vec::new(), false);
        attempt().expect("the complete backup opens before reset");
        assert_eq!(keychain_namespace(), None);
        assert_eq!(whole_backups_on_disk(), [namespace].into());
    });
}

#[test]
fn wipe_pin_rechecks_the_full_inventory_before_deleting_any_key() {
    use crate::app::{AppError, FfiApp};
    use crate::manager::auth_manager::{RustAuthManager, UnlockPin};
    use crate::wallet::metadata::WalletMode;

    let test =
        concat!(module_path!(), "::wipe_pin_rechecks_the_full_inventory_before_deleting_any_key");
    run_case(test, &[PhaseEnd::Exit], |_| {
        let app = TestApp::launch();
        let auth = RustAuthManager::new();
        auth.set_pin("111111".into()).unwrap();
        let mut covered = save_hot_wallet("covered", Mnemonic::parse(SEEDS[0]).unwrap());
        covered.verified = true;
        let wallets = Database::global().wallets();
        wallets
            .save_all_wallets(covered.network, covered.wallet_mode, vec![covered.clone()])
            .unwrap();
        auth.set_wipe_data_pin("333333".into()).unwrap();

        let mut later = save_hot_wallet("later", Mnemonic::parse(SEEDS[1]).unwrap());
        later.wallet_mode = WalletMode::Decoy;
        wallets
            .save_all_wallets(covered.network, covered.wallet_mode, vec![covered.clone()])
            .unwrap();
        wallets.save_all_wallets(later.network, later.wallet_mode, vec![later.clone()]).unwrap();

        assert_eq!(auth.resolve_unlock_pin("333333".into()), UnlockPin::WipeData);
        let Err(AppError::WalletInventory(failure)) = FfiApp::global().dangerous_wipe_all_data()
        else {
            panic!("an uncovered wallet must stop the wipe");
        };

        assert_eq!(failure.network, None);
        assert_eq!(failure.wallet_mode, None);
        assert_eq!(failure.source_detail, "Unable to complete the request");
        assert_eq!(wallets.complete_inventory().unwrap().len(), 2);
        for wallet in [covered, later] {
            assert!(Keychain::global().get_wallet_key(&wallet.id).unwrap().is_some());
        }

        assert_eq!(app.cloud.count(CloudCall::DeleteNamespace), 0);
        assert!(auth.is_wipe_data_pin_enabled());
    });
}

#[test]
fn interrupted_merge_restores_on_a_new_device_before_the_staged_upload_lands() {
    use super::process::run_device_case;
    use super::{CloudFault, checkpoint};
    use PhaseEnd::{Exit, KillAt};
    use SweptDevice::{New, Same};

    let test = concat!(
        module_path!(),
        "::interrupted_merge_restores_on_a_new_device_before_the_staged_upload_lands"
    );
    let phases = [
        (Same, Exit),
        (Same, KillAt("staged")),
        (New, Exit),
        (Same, KillAt("deleted")),
        (New, Exit),
        (Same, Exit),
    ];

    run_device_case(test, phases, |phase| match phase {
        0 => seed_a_backup_to_merge(),

        1 => {
            let mut app = launch();
            let first = app.passkey.account(|account| account.credentials().first().cloned());
            pick(&app, first);
            load_detail(&mut app);
            app.cloud.stage_next_wallet();
            app.dispatch(Action::RecoverOtherBackups).then_can(&[N::TurnOff]);
            app.advance_clock(Duration::from_secs(60)).then_can(&[N::TurnOff]);
            assert!(app.cloud.staged_wallet().is_some());
            assert_eq!(app.cloud.count(CloudCall::DeleteNamespace), 0);
            assert_eq!(whole_backups_on_disk(), [seeded_namespace()].into());
            checkpoint("staged");
        }

        2 | 4 => {
            assert_eq!(whole_backups_on_disk().len(), 1);
            let mut app = launch();
            assert!(app.cloud.staged_wallet().is_none());
            assert_eq!(keychain_namespace(), None);
            assert!(seeds_on_device().is_empty());
            restore(&mut app);
            assert_eq!(seeds_on_device(), seeds());
        }

        3 => {
            let mut app = launch();
            assert_eq!(app.cloud.count(CloudCall::DeleteNamespace), 0);
            let staged = app.cloud.staged_wallet().expect("the same device retained the upload");
            app.cloud.promote(&staged);
            assert_eq!(whole_backups_on_disk().len(), 2);
            app.cloud.script_next(CloudCall::DeleteNamespace, CloudFault::KillAfter("deleted"));
            app.manager().resume_pending_cloud_upload_verification();
            app.quiesce().then_can(&[N::TurnOff]);
            panic!("the provider never received the delete");
        }

        5 => {
            let mut app = launch();
            let active = keychain_namespace().unwrap();
            assert_consistent(&mut app);
            assert_eq!(whole_backups_on_disk(), [active].into());
            assert!(
                !HarnessCloud::stored_contents()
                    .master_key_backups
                    .contains_key(&seeded_namespace())
            );
        }

        _ => unreachable!(),
    });
}
