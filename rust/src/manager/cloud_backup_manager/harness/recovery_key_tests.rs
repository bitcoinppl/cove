//! A reinitialize or an enable beside a folder whose key isn't its own ends with a matching key
//! and folder or with what it began from, and leaves that folder in place, wherever it stops
//!
//! Each test body runs in child processes; see [`super::run_case`]
#![cfg(test)]

use std::time::Duration;

use cove_cspp::Cspp;
use cove_cspp::master_key::MasterKey;
use cove_device::cloud_storage::CloudStorageError;
use cove_device::keychain::{Keychain, KeychainAccess};
use cove_device::passkey::{DiscoveredPasskeyResult, PasskeyError};

use super::process::checkpoint;
use super::{
    CloudCall, CloudFault, FakeAccount, NextAction as N, PhaseEnd, TestApp, change_a_wallet,
    finish_wipe, keychain_namespace, load_detail, persisted, run_case, seed_verifiable_master_key,
    verifiable_wrapper,
};
use crate::database::Database;
use crate::database::cloud_backup::PersistedCloudBackupStatus;
use crate::manager::cloud_backup_manager::keychain::{
    CSPP_CREDENTIAL_ID_KEY, CSPP_NAMESPACE_ID_KEY, CSPP_PRF_SALT_KEY, CloudBackupKeychain,
};
use crate::manager::cloud_backup_manager::ops::test_support::{
    FOREIGN_WRAPPER_PRF_KEY, leave_folder_with_another_key, wallet_entry_with_labels,
    xpub_only_wallet_metadata,
};
use crate::manager::cloud_backup_manager::recovery_coverage::{
    CloudBackupRecovery, CloudBackupWalletRecovery,
};
use crate::manager::cloud_backup_manager::screen::{
    CloudBackupActionAvailability, CloudBackupListedRecord, CloudBackupRowControl,
    CloudBackupRowTarget, CloudBackupSavedPasskeyControl as Control, CloudBackupScreenBody,
    CloudBackupSection,
};
use crate::manager::cloud_backup_manager::wallets::prepare_wallet_backup;
use crate::manager::cloud_backup_manager::{
    CloudBackupEnableContext, CloudBackupManagerAction, CloudBackupStore,
    CloudBackupVerificationSource, CloudBackupWalletStatus, CloudOnlyOperation, RecordId,
    VerificationState,
};
use crate::wallet::metadata::WalletId;

const NEW_CREDENTIAL: [u8; 3] = [4, 5, 6];
const PASSKEY_AVAILABILITY_WAIT: Duration = Duration::from_secs(3);

/// Whether the passkey the user picks opens the folder, or none does and one is registered
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Passkey {
    OpensTheFolder,
    None,
}

/// The files of one folder, in a fixed order
type Folder = Vec<(String, Vec<u8>)>;

/// The active key's bytes, then the folder id, credential and salt saved with it
type Saved = (Option<Vec<u8>>, Vec<Option<String>>);

fn folder(app: &TestApp, namespace: &str) -> Folder {
    let contents = app.cloud.inner.durable_contents();
    let wrapper =
        contents.master_key_backups.get(namespace).map(|bytes| ("wrapper".to_owned(), bytes));
    let mut files: Folder = contents
        .wallet_backups
        .iter()
        .filter(|((folder, _), _)| folder == namespace)
        .map(|((_, record), bytes)| (record.clone(), bytes))
        .chain(wrapper)
        .map(|(name, bytes)| (name, bytes.clone()))
        .collect();
    files.sort();
    files
}

fn active_key() -> Option<MasterKey> {
    Cspp::<Keychain>::clear_cached_master_key();
    Cspp::new(Keychain::global().clone()).load_master_key_from_store().expect("read active key")
}

fn saved(app: &TestApp) -> Saved {
    let details = [CSPP_NAMESPACE_ID_KEY, CSPP_CREDENTIAL_ID_KEY, CSPP_PRF_SALT_KEY]
        .map(|name| app.keychain.inner.get(name.into()).expect("the keychain reads"));
    (active_key().map(|key| key.as_bytes().to_vec()), details.to_vec())
}

/// Seeds the v1.3.0 state with one wallet on this device and one only in the cloud, and returns
/// the folder
fn seed_mismatched_folder(app: &mut TestApp) -> String {
    let namespace = FakeAccount::new(1, 0).seed(app);
    load_detail(app);

    let local = CloudBackupStore::global().all_wallets().expect("read the wallets").remove(0);
    let local = app
        .block_on("the local wallet's entry", prepare_wallet_backup(&local, local.wallet_mode))
        .expect("prepare the local wallet")
        .entry;
    let elsewhere = wallet_entry_with_labels(&xpub_only_wallet_metadata(), None);
    let other = leave_folder_with_another_key(&app.cloud.inner, &[local, elsewhere]);
    app.cloud.persist();
    app.keychain.persist();

    assert_ne!(other.namespace_id(), namespace);
    assert_eq!(keychain_namespace().as_deref(), Some(namespace.as_str()));
    namespace
}

fn answer_passkeys(app: &TestApp, passkey: Passkey) {
    let discovered = match passkey {
        Passkey::OpensTheFolder => Ok(DiscoveredPasskeyResult {
            prf_output: FOREIGN_WRAPPER_PRF_KEY.to_vec(),
            credential_id: vec![1, 2, 3],
        }),
        Passkey::None => Err(PasskeyError::NoCredentialFound),
    };
    app.passkey.inner.set_discover_result(discovered);
    app.passkey.inner.set_create_result(Ok(NEW_CREDENTIAL.to_vec()));
    app.passkey.inner.set_authenticate_result(Ok(FOREIGN_WRAPPER_PRF_KEY.to_vec()));
}

/// Runs a reinitialize as far as it goes, confirming the passkey it registers
fn reinitialize(app: &mut TestApp, passkey: Passkey) {
    answer_passkeys(app, passkey);
    app.dispatch(CloudBackupManagerAction::ReinitializeBackup).then_cannot(&[N::Enable]);
    app.advance_clock(PASSKEY_AVAILABILITY_WAIT).then_cannot(&[N::Enable]);
    if app.saved_passkey_confirmation().is_some() {
        app.tap_saved_passkey(Control::Confirm).then_cannot(&[N::Enable]);
    }
    app.advance_clock(Duration::from_secs(60)).then_cannot(&[N::Enable]);
}

fn assert_reinitialized(app: &TestApp, old_namespace: &str) {
    let namespace = keychain_namespace().expect("a configured folder");
    assert_ne!(namespace, old_namespace, "{}", app.describe());
    assert_eq!(active_key().expect("a local key").namespace_id(), namespace);
    assert!(app.cloud.inner.has_namespace(&namespace), "{}", app.describe());
    assert_eq!(persisted().status(), PersistedCloudBackupStatus::Enabled);
    assert!(
        matches!(app.manager().model_snapshot().verification, VerificationState::Verified(_)),
        "{}",
        app.describe()
    );
}

fn assert_never_deleted(app: &TestApp) {
    assert_eq!(app.cloud.count(CloudCall::DeleteNamespace), 0, "{}", app.describe());
    assert_eq!(app.cloud.count(CloudCall::DeleteWallet), 0, "{}", app.describe());
}

/// Nothing deleted the folder, whatever happened to one a killed attempt staged
fn assert_kept(app: &TestApp, old_namespace: &str) {
    assert!(!app.cloud.calls().iter().any(|(id, namespace)| {
        id.kind == CloudCall::DeleteNamespace && namespace.as_deref() == Some(old_namespace)
    }));
}

/// Uses the app the way it runs after a reinitialize: a wallet changes, uploads settle, the
/// details reload, and the app starts again
fn keep_using_the_app(app: &mut TestApp) {
    app.event("a local wallet changed", |app| {
        change_a_wallet(app).expect("a wallet to change");
    })
    .then_cannot(&[N::Enable]);
    app.advance_clock(Duration::from_secs(120)).then_cannot(&[N::Enable]);
    app.relaunch().then_cannot(&[N::Enable]);
    app.advance_clock(Duration::from_secs(120)).then_cannot(&[N::Enable]);
}

fn reinitialize_leaves_the_folder(app: &mut TestApp, passkey: Passkey) {
    let old = seed_mismatched_folder(app);
    let before = folder(app, &old);
    assert_eq!(before.len(), 3, "a wrapper and two wallets");

    reinitialize(app, passkey);
    assert_reinitialized(app, &old);
    keep_using_the_app(app);

    assert_reinitialized_key_only(app, &old);
    assert_eq!(folder(app, &old), before);
    assert_never_deleted(app);
}

/// The key and folder still match, whatever a later launch did to the verification
fn assert_reinitialized_key_only(app: &TestApp, old_namespace: &str) {
    let namespace = keychain_namespace().expect("a configured folder");
    assert_ne!(namespace, old_namespace, "{}", app.describe());
    assert_eq!(active_key().expect("a local key").namespace_id(), namespace);
}

#[test]
fn a_reinitialize_with_a_new_passkey_leaves_the_mismatched_folder() {
    let test =
        concat!(module_path!(), "::a_reinitialize_with_a_new_passkey_leaves_the_mismatched_folder");
    run_case(test, &[PhaseEnd::Exit], |_| {
        reinitialize_leaves_the_folder(&mut TestApp::launch(), Passkey::None);
    });
}

#[test]
fn a_reinitialize_with_the_folders_passkey_leaves_the_mismatched_folder() {
    let test = concat!(
        module_path!(),
        "::a_reinitialize_with_the_folders_passkey_leaves_the_mismatched_folder"
    );
    run_case(test, &[PhaseEnd::Exit], |_| {
        reinitialize_leaves_the_folder(&mut TestApp::launch(), Passkey::OpensTheFolder);
    });
}

/// The step that made the v1.3.0 state: an upload that fails after the new key was made. The
/// device keeps the key and folder it began with, the folder its files, and the retry finishes
#[test]
fn a_failed_reinitialize_upload_keeps_the_prior_key_and_folder() {
    let test =
        concat!(module_path!(), "::a_failed_reinitialize_upload_keeps_the_prior_key_and_folder");
    run_case(test, &[PhaseEnd::Exit], |_| {
        let mut app = TestApp::launch();
        let old = seed_mismatched_folder(&mut app);
        let before = folder(&app, &old);
        let prior = saved(&app);

        for call in [CloudCall::UploadMasterKey, CloudCall::UploadWallet] {
            let failure = CloudStorageError::UploadFailed("upload failed".into());
            app.cloud.script_next(call, CloudFault::Fail(failure));
            reinitialize(&mut app, Passkey::None);
            assert!(app.cloud.pending_scripts().is_empty(), "no {call:?} ran\n{}", app.describe());

            assert_eq!(saved(&app), prior, "{call:?}\n{}", app.describe());
            assert_eq!(folder(&app, &old), before);

            app.dispatch(CloudBackupManagerAction::DiscardPendingEnableCloudBackup)
                .then_cannot(&[N::Enable]);
            assert_eq!(saved(&app), prior, "{call:?}\n{}", app.describe());
        }

        reinitialize(&mut app, Passkey::None);
        assert_reinitialized(&app, &old);
        assert_eq!(folder(&app, &old), before);
    });
}

/// Where a kill stops a reinitialize
#[derive(Debug, Clone, Copy)]
enum Stop {
    /// Around a cloud call
    Cloud(CloudCall, Side),
    /// As the finished configuration is saved, after the local key was promoted
    SavingTheConfiguration,
}

#[derive(Debug, Clone, Copy)]
enum Side {
    Before,
    After,
}

const KILL: &str = "reinitialize-stopped";

fn script_kill(app: &TestApp, stop: Stop, old_namespace: &str) {
    match stop {
        Stop::Cloud(call, Side::Before) => {
            app.cloud.script_next(call, CloudFault::KillBefore(KILL));
        }
        Stop::Cloud(call, Side::After) => {
            app.cloud.script_next(call, CloudFault::KillAfter(KILL));
        }
        Stop::SavingTheConfiguration => {
            let old_namespace = old_namespace.to_owned();
            Database::global().cloud_backup_state.fail_next_write_where(move |state| {
                let saves_new = state
                    .pending_verification_completion()
                    .is_some_and(|completion| completion.namespace_id() != old_namespace);
                if saves_new {
                    checkpoint(KILL);
                }

                false
            });
        }
    }
}

fn a_killed_reinitialize(test: &str, stop: Stop) {
    run_case(test, &[PhaseEnd::KillAt(KILL), PhaseEnd::Exit], |phase| {
        let mut app = TestApp::launch();
        if phase == 0 {
            let old = seed_mismatched_folder(&mut app);
            let bytes = serde_json::to_vec(&(&old, folder(&app, &old), saved(&app))).unwrap();
            std::fs::write(before_file(), bytes).expect("keep what the kill is compared with");

            script_kill(&app, stop, &old);
            reinitialize(&mut app, Passkey::None);
            panic!("the reinitialize wasn't stopped at {stop:?}\n{}", app.describe());
        }

        let bytes = std::fs::read(before_file()).expect("what the kill is compared with");
        let (old, before, prior): (String, Folder, Saved) = serde_json::from_slice(&bytes).unwrap();

        // what the launch recovery and the uploads it resumes settle on
        app.current().then_cannot(&[N::Enable]);
        app.advance_clock(Duration::from_secs(120)).then_cannot(&[N::Enable]);
        let (key, details) = saved(&app);
        let namespace = keychain_namespace().expect("a configured folder");
        if namespace == old {
            assert_eq!((key, details), prior, "{}", app.describe());
        } else {
            assert_reinitialized_key_only(&app, &old);
        }
        assert_eq!(folder(&app, &old), before, "{}", app.describe());

        // whichever it is, the user gets to a matching key and folder
        if namespace == old {
            app.dispatch(CloudBackupManagerAction::DiscardPendingEnableCloudBackup)
                .then_cannot(&[N::Enable]);
            load_detail(&mut app);
            reinitialize(&mut app, Passkey::None);
        }
        assert_reinitialized_key_only(&app, &old);
        assert_eq!(folder(&app, &old), before, "{}", app.describe());
        assert_kept(&app, &old);
    });
}

fn before_file() -> std::path::PathBuf {
    super::process::child_root().expect("a phase's data root").join("before-the-kill.json")
}

macro_rules! killed_reinitializes {
    ($($name:ident => $stop:expr;)*) => {
        $(
            #[test]
            fn $name() {
                a_killed_reinitialize(concat!(module_path!(), "::", stringify!($name)), $stop);
            }
        )*
    };
}

killed_reinitializes! {
    a_reinitialize_killed_before_its_wrapper_upload_makes_no_mismatch =>
        Stop::Cloud(CloudCall::UploadMasterKey, Side::Before);
    a_reinitialize_killed_after_its_wrapper_upload_makes_no_mismatch =>
        Stop::Cloud(CloudCall::UploadMasterKey, Side::After);
    a_reinitialize_killed_before_its_wallet_upload_makes_no_mismatch =>
        Stop::Cloud(CloudCall::UploadWallet, Side::Before);
    a_reinitialize_killed_after_its_wallet_upload_makes_no_mismatch =>
        Stop::Cloud(CloudCall::UploadWallet, Side::After);
    a_reinitialize_killed_saving_its_configuration_makes_no_mismatch =>
        Stop::SavingTheConfiguration;
}

/// Makes this device a new phone on the same cloud account: nothing Cove saved is left
fn become_a_new_phone(app: &mut TestApp) {
    let wallets = wallet_ids();
    let manager = app.manager().clone();
    let permit = app
        .block_on("the reset to be ready", async move { manager.prepare_local_reset().await })
        .expect("reset permit");
    app.event("the wipe completes", |app| finish_wipe(app, permit)).then_can(&[N::Enable]);
    for wallet in wallets {
        let _ = crate::wallet::delete_wallet_specific_data(&wallet);
        Keychain::global().delete_wallet_items(&wallet);
    }

    assert!(wallet_ids().is_empty());
    assert_eq!(saved(app), (None, vec![None; 3]));
}

fn wallet_ids() -> Vec<WalletId> {
    let mut wallets: Vec<_> = CloudBackupStore::global()
        .all_wallets()
        .expect("read the wallets")
        .into_iter()
        .map(|wallet| wallet.id)
        .collect();
    wallets.sort();
    wallets
}

fn restore(app: &mut TestApp) {
    answer_passkeys(app, Passkey::OpensTheFolder);
    app.dispatch(CloudBackupManagerAction::RestoreFromCloudBackup)
        .then_cannot(&[N::ConfirmDisable]);
    app.quiesce().then_cannot(&[N::ConfirmDisable]);
}

/// Runs an enable as far as it goes with the passkey the folder was made with
fn enable(app: &mut TestApp, passkey: Passkey) {
    answer_passkeys(app, passkey);
    let context = CloudBackupEnableContext::settings_manual();
    app.dispatch(CloudBackupManagerAction::EnableCloudBackup(context))
        .then_cannot(&[N::ConfirmDisable]);
    app.advance_clock(PASSKEY_AVAILABILITY_WAIT).then_cannot(&[N::ConfirmDisable]);
    if app.saved_passkey_confirmation().is_some() {
        app.tap_saved_passkey(Control::Confirm).then_cannot(&[N::ConfirmDisable]);
    }
    app.advance_clock(Duration::from_secs(60)).then_cannot(&[N::ConfirmDisable]);
}

/// A new phone restores the folder's wallets and Cloud Backup stays off; turning it on, killed at
/// `stop`, relaunched and finished, leaves this device and the next new phone with a matching
/// folder that holds every wallet, and the first folder as it was
fn an_enable_after_a_restore(test: &str, stop: Stop) {
    run_case(test, &[PhaseEnd::KillAt(KILL), PhaseEnd::Exit], |phase| {
        let mut app = TestApp::launch();
        app.cloud.inner.set_reflect_uploaded_wallets_in_listing(true);
        if phase == 0 {
            let old = seed_mismatched_folder(&mut app);
            let before = folder(&app, &old);
            become_a_new_phone(&mut app);
            restore(&mut app);
            assert_eq!(wallet_ids().len(), 2, "{}", app.describe());
            assert_eq!(saved(&app), (None, vec![None; 3]), "{}", app.describe());
            assert_eq!(persisted().status(), PersistedCloudBackupStatus::Disabled);

            let bytes = serde_json::to_vec(&(&old, before)).unwrap();
            std::fs::write(before_file(), bytes).expect("keep what the kill is compared with");
            script_kill(&app, stop, &old);
            enable(&mut app, Passkey::OpensTheFolder);
            panic!("the enable wasn't stopped at {stop:?}\n{}", app.describe());
        }

        let bytes = std::fs::read(before_file()).expect("what the kill is compared with");
        let (old, before): (String, Folder) = serde_json::from_slice(&bytes).unwrap();
        app.current().then_cannot(&[N::ConfirmDisable]);
        app.advance_clock(Duration::from_secs(120)).then_cannot(&[N::ConfirmDisable]);

        // the kill left Cloud Backup off with no key, or on with its own folder
        match keychain_namespace() {
            None => assert_eq!(active_key().map(|key| key.namespace_id()), None),
            Some(_) => assert_reinitialized_key_only(&app, &old),
        }
        assert_eq!(folder(&app, &old), before, "{}", app.describe());

        if keychain_namespace().is_none() {
            app.dispatch(CloudBackupManagerAction::DiscardPendingEnableCloudBackup)
                .then_can(&[N::Enable]);
            enable(&mut app, Passkey::OpensTheFolder);
        }
        assert_reinitialized_key_only(&app, &old);
        keep_using_the_app(&mut app);
        let new = keychain_namespace().expect("a configured folder");
        assert_eq!(folder(&app, &new).len(), 3, "a wrapper and both wallets\n{}", app.describe());
        assert_eq!(folder(&app, &old), before, "{}", app.describe());

        // the old folder still opens with the same passkey, and only the new one is adopted
        let wallets = wallet_ids();
        become_a_new_phone(&mut app);
        restore(&mut app);
        assert_eq!(wallet_ids(), wallets, "{}", app.describe());
        assert_eq!(keychain_namespace(), Some(new), "{}", app.describe());
        assert_reinitialized_key_only(&app, &old);
        assert_eq!(folder(&app, &old), before, "{}", app.describe());
        assert_kept(&app, &old);
    });
}

/// The key this device holds beside a folder whose wrapper holds another backup's key
#[derive(Debug, Clone, Copy)]
enum LocalKey {
    Missing,
    OpensNothing,
}

/// Seeds a mismatched folder with one wallet that no key here opens and that Verify has already
/// failed to reach, and returns the folder and that wallet's Restore, which its row offers
fn offer_restore_of_an_unchecked_wallet(
    app: &mut TestApp,
    local_key: LocalKey,
) -> (String, CloudBackupRowTarget) {
    let folder = seed_mismatched_folder(app);
    match local_key {
        LocalKey::Missing => {
            CloudBackupKeychain::global().delete_master_key().expect("delete the local key")
        }
        LocalKey::OpensNothing => Cspp::new(Keychain::global().clone())
            .save_master_key(&MasterKey::generate())
            .expect("save another local key"),
    }
    app.keychain.persist();
    app.relaunch().then_cannot(&[N::Enable]);
    load_detail(app);
    answer_passkeys(app, Passkey::OpensTheFolder);
    verify(app);
    load_detail(app);

    let rows = app.manager().inventory.read().cloud_only().loaded_rows().map(<[_]>::to_vec);
    let [row] = rows.as_deref().expect("the rows loaded") else {
        panic!("expected one wallet that is only in the cloud: {rows:?}")
    };
    assert_eq!(row.listed_record(), CloudBackupListedRecord::Unchecked);

    let restore = CloudBackupRowTarget {
        record_id: RecordId::from(row.record_id.clone()),
        control: CloudBackupRowControl::Restore,
    };
    assert_restore_offered(app, &restore);

    (folder, restore)
}

fn assert_restore_offered(app: &TestApp, restore: &CloudBackupRowTarget) {
    let offered = app.manager().published_screen().find_row_action(restore).cloned();
    assert_eq!(
        offered.map(|action| action.availability),
        Some(CloudBackupActionAvailability::Available),
        "{}",
        app.describe()
    );
}

fn restore_row(app: &mut TestApp, restore: &CloudBackupRowTarget) {
    answer_passkeys(app, Passkey::OpensTheFolder);
    app.dispatch(CloudBackupManagerAction::RestoreCloudWallet(restore.record_id.clone()))
        .then_cannot(&[N::Enable]);
    app.advance_clock(Duration::from_secs(60)).then_cannot(&[N::Enable]);
}

/// The failure the published screen shows for the wallets that aren't on this device
fn shown_row_failure(app: &TestApp) -> Option<String> {
    let CloudBackupScreenBody::Configured(configured) = app.manager().published_screen().body
    else {
        panic!("expected a configured backup: {}", app.describe())
    };

    configured.sections.into_iter().find_map(|section| match section {
        CloudBackupSection::NotOnDevice(section) => match section.operation {
            CloudOnlyOperation::Failed { error } => Some(error),
            _ => None,
        },
        _ => None,
    })
}

/// A wallet no key here opens is listed as Unchecked. Verify saves nothing from the folder's
/// wrapper, so the row itself has to offer Restore, and a restore changes no key and no file
fn an_unchecked_wallet_restores_from_its_row(app: &mut TestApp, local_key: LocalKey) {
    let (old, restore) = offer_restore_of_an_unchecked_wallet(app, local_key);
    let before = (saved(app), folder(app, &old));
    let wallets = wallet_ids();

    restore_row(app, &restore);

    assert_eq!(wallet_ids().len(), wallets.len() + 1, "{}", app.describe());
    assert_eq!((saved(app), folder(app, &old)), before);
    assert!(!is_verified(app), "{}", app.describe());
}

/// An Unchecked row can't keep a restore's failure the way a named wallet's row does, so the
/// section says why the restore stopped, until the next try
#[test]
fn a_failed_restore_of_an_unchecked_wallet_says_why_until_a_retry() {
    let test =
        concat!(module_path!(), "::a_failed_restore_of_an_unchecked_wallet_says_why_until_a_retry");
    run_case(test, &[PhaseEnd::Exit], |_| {
        let mut app = TestApp::launch();
        let (_, restore) = offer_restore_of_an_unchecked_wallet(&mut app, LocalKey::Missing);
        let wallets = wallet_ids();
        assert_eq!(shown_row_failure(&app), None, "{}", app.describe());

        app.cloud.script_next(
            CloudCall::DownloadMasterKey,
            CloudFault::Fail(CloudStorageError::SyncPending("scripted".into())),
        );
        restore_row(&mut app, &restore);

        assert_eq!(wallet_ids(), wallets, "{}", app.describe());
        assert_eq!(
            shown_row_failure(&app).as_deref(),
            Some(
                "Your cloud provider is still loading Cove backup files. Keep Cove open, then \
                 try again."
            ),
            "{}",
            app.describe()
        );
        assert_restore_offered(&app, &restore);

        restore_row(&mut app, &restore);
        assert_eq!(wallet_ids().len(), wallets.len() + 1, "{}", app.describe());
        assert_eq!(shown_row_failure(&app), None, "{}", app.describe());
    });
}

#[test]
fn a_wallet_restores_from_its_row_without_a_local_key() {
    let test = concat!(module_path!(), "::a_wallet_restores_from_its_row_without_a_local_key");
    run_case(test, &[PhaseEnd::Exit], |_| {
        an_unchecked_wallet_restores_from_its_row(&mut TestApp::launch(), LocalKey::Missing);
    });
}

#[test]
fn a_wallet_restores_from_its_row_beside_a_key_that_opens_nothing() {
    let test =
        concat!(module_path!(), "::a_wallet_restores_from_its_row_beside_a_key_that_opens_nothing");
    run_case(test, &[PhaseEnd::Exit], |_| {
        an_unchecked_wallet_restores_from_its_row(&mut TestApp::launch(), LocalKey::OpensNothing);
    });
}

macro_rules! killed_enables {
    ($($name:ident => $stop:expr;)*) => {
        $(
            #[test]
            fn $name() {
                an_enable_after_a_restore(concat!(module_path!(), "::", stringify!($name)), $stop);
            }
        )*
    };
}

killed_enables! {
    an_enable_after_a_restore_killed_before_its_wrapper_upload_makes_no_mismatch =>
        Stop::Cloud(CloudCall::UploadMasterKey, Side::Before);
    an_enable_after_a_restore_killed_after_its_wrapper_upload_makes_no_mismatch =>
        Stop::Cloud(CloudCall::UploadMasterKey, Side::After);
    an_enable_after_a_restore_killed_before_its_wallet_upload_makes_no_mismatch =>
        Stop::Cloud(CloudCall::UploadWallet, Side::Before);
    an_enable_after_a_restore_killed_after_its_wallet_upload_makes_no_mismatch =>
        Stop::Cloud(CloudCall::UploadWallet, Side::After);
    an_enable_after_a_restore_killed_saving_its_configuration_makes_no_mismatch =>
        Stop::SavingTheConfiguration;
}

fn verify(app: &mut TestApp) {
    let source = CloudBackupVerificationSource::CloudBackupDetail;
    app.dispatch(CloudBackupManagerAction::StartVerification(source)).then_cannot(&[N::Enable]);
    app.advance_clock(Duration::from_secs(60)).then_cannot(&[N::Enable]);
}

fn is_verified(app: &TestApp) -> bool {
    matches!(app.manager().model_snapshot().verification, VerificationState::Verified(_))
}

/// Whether anything Cove shows says the device's wallets are backed up: each wallet's recovery
/// and its row in the details
fn says_backed_up(app: &TestApp) -> (bool, bool) {
    let recovery = CloudBackupRecovery::load();
    let recoverable = wallet_ids()
        .into_iter()
        .any(|wallet| recovery.wallet(wallet) == CloudBackupWalletRecovery::Confirmed);
    let snapshot = app.manager().model_snapshot();
    let detail = snapshot.detail.as_ref().expect("the details loaded");
    let row = detail
        .up_to_date
        .iter()
        .chain(&detail.needs_sync)
        .any(|wallet| wallet.sync_status == CloudBackupWalletStatus::Confirmed);

    (recoverable, row)
}

/// The folder's wrapper holds another backup's key while this device holds the folder's own
///
/// Verify changes neither key nor wrapper and no wallet counts as backed up from then on, a
/// changed one included. Turning Cloud Backup off and on is the way out: it deletes the folder,
/// wrapper and all, keeps the wallets here, and uploads them to a folder with its own key
#[test]
fn turning_off_and_on_leaves_a_folder_with_another_backups_wrapper() {
    let test = concat!(
        module_path!(),
        "::turning_off_and_on_leaves_a_folder_with_another_backups_wrapper"
    );
    run_case(test, &[PhaseEnd::Exit], |_| {
        let mut app = TestApp::launch();
        app.cloud.inner.set_reflect_uploaded_wallets_in_listing(true);
        let old = FakeAccount::new(2, 0).seed(&app);
        seed_verifiable_master_key(&app, &old);
        load_detail(&mut app);
        verify(&mut app);
        assert!(is_verified(&app), "{}", app.describe());
        app.event("a local wallet changed", |app| {
            change_a_wallet(app).expect("a wallet to change");
        })
        .then_cannot(&[N::Enable]);
        app.advance_clock(Duration::from_secs(120)).then_cannot(&[N::Enable]);
        load_detail(&mut app);
        assert_eq!(says_backed_up(&app), (true, true), "{}", app.describe());

        let wrapper = verifiable_wrapper(&MasterKey::generate());
        app.cloud.inner.set_master_key_backup(old.clone(), wrapper.clone());
        app.cloud.persist();
        let before = saved(&app);
        for _ in 0..2 {
            verify(&mut app);
            let verification = app.manager().model_snapshot().verification;
            assert!(matches!(verification, VerificationState::Failed(_)), "{}", app.describe());
            assert_eq!(says_backed_up(&app), (false, false), "{}", app.describe());

            app.event("a local wallet changed", |app| {
                change_a_wallet(app).expect("a wallet to change");
            })
            .then_cannot(&[N::Enable]);
            app.advance_clock(Duration::from_secs(120)).then_cannot(&[N::Enable]);
            app.relaunch().then_cannot(&[N::Enable]);
            load_detail(&mut app);
            assert_eq!(says_backed_up(&app), (false, false), "{}", app.describe());
            assert!(!is_verified(&app), "{}", app.describe());
            assert_eq!(saved(&app), before);
            assert_eq!(app.cloud.inner.master_key_backup_bytes(&old), Some(wrapper.clone()));
        }

        let wallets = wallet_ids();
        app.dispatch(CloudBackupManagerAction::DisableCloudBackup).then_can(&[N::ConfirmDisable]);
        app.confirm_turn_off().then_can(&[N::Enable]);
        assert_eq!(wallet_ids(), wallets, "turning off keeps the wallets here");
        assert_eq!(folder(&app, &old), vec![], "turning off deletes the folder");

        enable(&mut app, Passkey::None);
        assert_reinitialized(&app, &old);
        app.advance_clock(Duration::from_secs(120)).then_cannot(&[N::Enable]);
        load_detail(&mut app);
        assert_eq!(wallet_ids(), wallets);
        assert_eq!(says_backed_up(&app), (true, true), "{}", app.describe());
        let new = keychain_namespace().expect("a configured folder");
        assert_eq!(folder(&app, &new).len(), 3, "a wrapper and both wallets");

        become_a_new_phone(&mut app);
        restore(&mut app);
        assert_eq!(wallet_ids(), wallets, "{}", app.describe());
        assert_eq!(keychain_namespace(), Some(new));
    });
}
