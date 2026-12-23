//! A reinitialize from a folder whose key isn't its own ends with a matching key and folder or
//! with what it began from, and leaves that folder in place, wherever it stops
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
    keychain_namespace, load_detail, persisted, run_case,
};
use crate::database::Database;
use crate::database::cloud_backup::PersistedCloudBackupStatus;
use crate::manager::cloud_backup_manager::keychain::{
    CSPP_CREDENTIAL_ID_KEY, CSPP_NAMESPACE_ID_KEY, CSPP_PRF_SALT_KEY,
};
use crate::manager::cloud_backup_manager::ops::test_support::{
    FOREIGN_WRAPPER_PRF_KEY, leave_folder_with_another_key, wallet_entry_with_labels,
    xpub_only_wallet_metadata,
};
use crate::manager::cloud_backup_manager::screen::CloudBackupSavedPasskeyControl as Control;
use crate::manager::cloud_backup_manager::wallets::prepare_wallet_backup;
use crate::manager::cloud_backup_manager::{
    CloudBackupManagerAction, CloudBackupStore, VerificationState,
};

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
        assert!(!app.cloud.calls().iter().any(|(id, namespace)| {
            id.kind == CloudCall::DeleteNamespace && namespace.as_deref() == Some(old.as_str())
        }));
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
