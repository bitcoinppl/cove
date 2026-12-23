//! A recovery key on this device must belong to the active Cloud Backup

use super::key_material::wallet_status;
use super::*;
use cove_cspp::backup_data::WalletEntry;
use cove_cspp::master_key::{MasterKey, NamespaceKey};
use cove_cspp::master_key_crypto::{decrypt_master_key, encrypt_master_key};

use crate::database::cloud_backup::CloudBlobConfirmedState;
use crate::manager::cloud_backup_manager::actors::OwnedKeychainWrite;
use crate::manager::cloud_backup_manager::ops::test_support::MockMissingRecordLookup;
use crate::manager::cloud_backup_manager::owner::inventory::{CloudOnlyRecord, CloudOnlyRow};
use crate::manager::cloud_backup_manager::wallets::prepare_wallet_backup;
use crate::manager::cloud_backup_manager::{
    CloudBackupFailureReason, CloudBackupIntegrityIssue, CloudBackupRecoveryCoverage,
    CloudBackupStore,
};
use crate::wallet::metadata::WalletId;

const PRF_KEY: [u8; 32] = FOREIGN_WRAPPER_PRF_KEY;
const PRF_SALT: [u8; 32] = FOREIGN_WRAPPER_PRF_SALT;

/// Every keychain entry a recovery key and its passkey details are kept in
fn saved_key_entries() -> Vec<(String, Option<String>)> {
    [
        "cspp::v1::master_key",
        "cspp::v1::master_key_encryption_key_and_nonce",
        CSPP_CREDENTIAL_ID_KEY,
        CSPP_PRF_SALT_KEY,
        CSPP_NAMESPACE_ID_KEY,
        "cspp::v1::passkey_provider_hint",
    ]
    .into_iter()
    .map(|name| (name.to_owned(), test_globals().keychain.get_entry(name)))
    .collect()
}

fn local_key() -> Option<MasterKey> {
    cove_cspp::Cspp::new(Keychain::global().clone()).load_master_key_from_store().unwrap()
}

fn save_local_key(key: &MasterKey) {
    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(key).unwrap();
}

fn active_folder() -> String {
    CloudBackupKeychain::global().namespace_id().unwrap().unwrap()
}

/// The configured folder, with a passkey saved that isn't the one its wrappers open with, so a
/// saved passkey detail shows
fn configured_backup(manager: &RustCloudBackupManager, globals: &TestGlobals) -> String {
    configure_enabled_cloud_backup(manager, globals, 0);
    CloudBackupKeychain::global().save_passkey_and_hint(&[4, 5, 6], [3; 32], None).unwrap();
    answer_with_the_backup_passkey(globals);

    active_folder()
}

fn answer_with_the_backup_passkey(globals: &TestGlobals) {
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: PRF_KEY.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Ok(PRF_KEY.to_vec()));
}

/// A wrapper as builds before remote metadata wrote it, so nothing in it names its folder
fn put_wrapper(globals: &TestGlobals, namespace: &str, master_key: &MasterKey) {
    let encrypted = encrypt_master_key(master_key, &PRF_KEY, &PRF_SALT).unwrap();
    assert_eq!(encrypted.remote_metadata, Default::default());

    globals
        .cloud
        .set_master_key_backup(namespace.to_owned(), serde_json::to_vec(&encrypted).unwrap());
}

/// Removes what a wallet keeps outside the wallet table, so a restore of it starts clean
fn forget_wallet(id: &WalletId) {
    let _ = crate::wallet::delete_wallet_specific_data(id);
    Keychain::global().delete_wallet_items(id);
}

/// The backup entries of two wallets this device no longer has
async fn entries_of_wallets_left_behind() -> Vec<WalletEntry> {
    let mut entries = Vec::new();
    for name in ["Savings", "Spending"] {
        let wallet = save_hot_wallet(name, random_mnemonic());
        entries.push(prepare_wallet_backup(&wallet, wallet.wallet_mode).await.unwrap().entry);

        forget_wallet(&wallet.id);
        Database::global()
            .wallets()
            .save_all_wallets(wallet.network, wallet.wallet_mode, Vec::new())
            .unwrap();
    }

    entries
}

fn local_wallet_names() -> Vec<String> {
    let mut names: Vec<_> = CloudBackupStore::global()
        .all_wallets()
        .unwrap()
        .into_iter()
        .map(|wallet| wallet.name)
        .collect();
    names.sort();
    names
}

/// What the folder holds: its wrapper and each wallet file
fn folder_contents(namespace: &str, entries: &[WalletEntry]) -> Vec<Option<Vec<u8>>> {
    let cloud = &test_globals().cloud;
    std::iter::once(cloud.master_key_backup_bytes(namespace))
        .chain(
            entries.iter().map(|entry| {
                cloud.wallet_backup_bytes(namespace, &wallet_record_id(&entry.wallet_id))
            }),
        )
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn verify_keeps_the_local_key_when_the_cloud_key_belongs_to_another_backup() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let namespace = configured_backup(&manager, globals);
    put_wrapper(globals, &namespace, &MasterKey::generate());
    let before = saved_key_entries();

    let result = deep_verify_for_test(&manager, true).await;

    assert_eq!(saved_key_entries(), before, "verify returned {result:?}");
    assert!(
        matches!(
            result,
            DeepVerificationResult::Failed(DeepVerificationFailure::Retry {
                reason: CloudBackupFailureReason::CannotUnlock,
                ..
            })
        ),
        "the key here still works, so nothing may offer to replace the backup: {result:?}"
    );
    assert_eq!(globals.cloud.uploads().len(), 0);
}

/// With another backup's key in the cloud a new phone can't open what this device uploads, so
/// once Verify finds it no wallet reads as backed up, a new one included, until a Verify opens a
/// wrapper that holds the backup's own key
#[tokio::test(flavor = "current_thread")]
async fn no_wallet_looks_backed_up_beside_another_backups_wrapper() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let namespace = configured_backup(&manager, globals);
    CONNECTIVITY_MANAGER.set_connection_state(true);
    globals.cloud.set_reflect_uploaded_wallets_in_listing(true);
    globals.cloud.set_wallet_files(namespace.clone(), Vec::new());
    let own = local_key().unwrap();
    put_wrapper(globals, &namespace, &own);
    let old = save_hot_wallet("Old", random_mnemonic());
    back_up(&manager, &old).await;
    assert!(matches!(
        deep_verify_for_test(&manager, true).await,
        DeepVerificationResult::Verified(_)
    ));
    assert!(!CloudBackupRecoveryCoverage::load().needs_backup(&old));

    put_wrapper(globals, &namespace, &MasterKey::generate());
    answer_with_the_backup_passkey(globals);
    let wrapper = globals.cloud.master_key_backup_bytes(&namespace);
    let before = saved_key_entries();
    let result = deep_verify_for_test(&manager, true).await;
    assert!(matches!(result, DeepVerificationResult::Failed(_)), "{result:?}");
    let new = save_hot_wallet("New", random_mnemonic());
    back_up(&manager, &new).await;

    let coverage = CloudBackupRecoveryCoverage::load();
    assert!(coverage.needs_backup(&old) && coverage.needs_backup(&new));
    let health = manager.compute_sync_health().await;
    assert!(matches!(health, CloudSyncHealth::Failed(_)), "{health:?}");
    assert_eq!(saved_key_entries(), before);
    assert_eq!(globals.cloud.master_key_backup_bytes(&namespace), wrapper);

    put_wrapper(globals, &namespace, &own);
    answer_with_the_backup_passkey(globals);
    assert!(matches!(
        deep_verify_for_test(&manager, true).await,
        DeepVerificationResult::Verified(_)
    ));
    verify_pending_uploads_once_for_test_async(&manager).await;
    let coverage = CloudBackupRecoveryCoverage::load();
    assert!(!coverage.needs_backup(&old) && !coverage.needs_backup(&new));

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

/// Uploads `wallet` and confirms what landed
async fn back_up(manager: &Arc<RustCloudBackupManager>, wallet: &WalletMetadata) {
    persist_dirty_blob_state(wallet.id.clone());
    run_wallet_upload_for_test_async(manager, wallet.id.clone()).await;
    verify_pending_uploads_once_for_test_async(manager).await;
    let row = Database::global()
        .cloud_blob_sync_states
        .get(&wallet_record_id(wallet.id.as_ref()))
        .unwrap()
        .unwrap();
    assert!(matches!(row.state, PersistedCloudBlobState::Confirmed(_)), "{row:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn key_recovery_keeps_the_local_key_when_the_cloud_key_belongs_to_another_backup() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let namespace = configured_backup(&manager, globals);
    save_local_key(&MasterKey::generate());
    put_wrapper(globals, &namespace, &MasterKey::generate());
    let before = saved_key_entries();

    let recovered = recover_local_key_for_test(&manager, &namespace).await;

    assert_eq!(saved_key_entries(), before, "recovered {}", recovered.is_ok());
    assert!(matches!(recovered, Err(CloudBackupError::RecoveryRequired(_))));
}

#[tokio::test(flavor = "current_thread")]
async fn a_missing_or_stale_local_key_is_repaired_from_the_backups_own_wrapper() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    for stale in [None, Some(MasterKey::generate())] {
        for verify in [false, true] {
            let namespace = configured_backup(&manager, globals);
            let own = local_key().unwrap();
            put_wrapper(globals, &namespace, &own);
            globals.cloud.set_wallet_files(namespace.clone(), Vec::new());
            let keychain = CloudBackupKeychain::global();
            keychain.delete_master_key().unwrap();
            keychain.save_passkey_and_hint(&[1, 2, 3], [3; 32], None).unwrap();
            if let Some(stale) = &stale {
                save_local_key(stale);
            }

            if verify {
                let result = deep_verify_for_test(&manager, true).await;
                let DeepVerificationResult::Verified(report) = result else {
                    panic!("expected a verified backup, got {result:?}");
                };
                assert!(report.local_master_key_repaired);
            } else {
                recover_local_key_for_test(&manager, &namespace).await.unwrap();
            }

            assert_eq!(local_key().unwrap().as_bytes(), own.as_bytes(), "verify: {verify}");
            assert_eq!(active_folder(), namespace);
            assert_eq!(
                globals.keychain.get_entry(CSPP_CREDENTIAL_ID_KEY),
                Some(hex::encode([1, 2, 3]))
            );
            assert_eq!(globals.keychain.get_entry(CSPP_PRF_SALT_KEY), Some(hex::encode(PRF_SALT)));
        }
    }
}

/// The repair is saved before the wallets are read, so a pass that stops between the two keeps
/// the key and still reports, and records, no verified backup
#[tokio::test(flavor = "current_thread")]
async fn a_saved_repair_is_not_a_verified_backup() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let namespace = configured_backup(&manager, globals);
    let own = local_key().unwrap();
    put_wrapper(globals, &namespace, &own);
    save_local_key(&MasterKey::generate());
    globals.cloud.fail_list_wallet_files("listing failed");

    let result = deep_verify_for_test(&manager, true).await;

    assert_eq!(local_key().unwrap().as_bytes(), own.as_bytes(), "the repair is kept");
    assert!(
        matches!(result, DeepVerificationResult::Failed(DeepVerificationFailure::Retry { .. })),
        "{result:?}"
    );
    assert!(!matches!(manager.model_snapshot().verification, VerificationState::Verified(_)));
    assert_ne!(
        Database::global().cloud_backup_state.get().unwrap().status(),
        PersistedCloudBackupStatus::Enabled,
        "a relaunch must not read the repair as a verified backup"
    );
}

/// With neither key the backup's own, Verify treats none as good, whatever is left in the cloud
#[tokio::test(flavor = "current_thread")]
async fn verify_trusts_neither_key_when_both_belong_to_other_backups() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    enum Cloud {
        SameOtherKey,
        AThirdKey,
        NoWrapper,
        NoWrapperOrWalletList,
    }
    for cloud in
        [Cloud::SameOtherKey, Cloud::AThirdKey, Cloud::NoWrapper, Cloud::NoWrapperOrWalletList]
    {
        let namespace = configured_backup(&manager, globals);
        save_hot_wallet("Local", random_mnemonic());
        leave_folder_with_another_key(&globals.cloud, &[]);
        match cloud {
            Cloud::SameOtherKey => {}
            Cloud::AThirdKey => put_wrapper(globals, &namespace, &MasterKey::generate()),
            Cloud::NoWrapper => globals.cloud.remove_master_key_backup(&namespace),
            Cloud::NoWrapperOrWalletList => {
                globals.cloud.remove_master_key_backup(&namespace);
                globals.cloud.fail_list_wallet_files("not found");
            }
        }
        let before = saved_key_entries();
        let wrapper = globals.cloud.master_key_backup_bytes(&namespace);

        let result = deep_verify_for_test(&manager, true).await;

        assert!(
            matches!(
                result,
                DeepVerificationResult::Failed(DeepVerificationFailure::ReinitializeBackup { .. })
            ),
            "{result:?}"
        );
        assert_eq!(saved_key_entries(), before);
        assert_eq!(globals.cloud.master_key_backup_bytes(&namespace), wrapper);
        assert!(globals.cloud.uploads().is_empty(), "nothing may be written with another key");
        assert_eq!(globals.passkey.create_count(), 0, "a refused repair asks for no new passkey");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_repair_writes_no_wrapper_for_another_backups_key() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let namespace = configured_backup(&manager, globals);
    save_local_key(&MasterKey::generate());
    globals.passkey.set_create_result(Ok(vec![7, 7, 7]));

    let refused = manager
        .prepare_passkey_wrapper_repair_no_discovery(permit(PermitIntent::RepairPasskey))
        .await;

    assert!(matches!(refused, Err(CloudBackupError::Internal(_))));
    assert_eq!(globals.passkey.create_count(), 0);
    assert!(!globals.cloud.has_master_key_backup(&namespace));
}

/// The one owner of a key save refuses a key of another folder even when its caller doesn't
#[tokio::test(flavor = "current_thread")]
async fn the_write_lane_saves_nothing_with_another_folders_key() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let _ = configured_backup(&manager, globals);
    let before = saved_key_entries();
    let writes = current_background_writes(&manager).await;

    let passkey = || OwnedKeychainWrite::Passkey {
        credential_id: vec![1, 2, 3],
        prf_salt: PRF_SALT,
        provider_hint: None,
    };
    let own = NamespaceKey::from(local_key().unwrap());
    for write in [passkey(), OwnedKeychainWrite::MasterKey] {
        let refused =
            writes.save_keychain(NamespaceKey::from(MasterKey::generate()), vec![write]).await;

        assert!(refused.is_err());
        assert_eq!(saved_key_entries(), before);
    }
    assert!(
        CloudBackupKeychain::global()
            .save_master_key(&NamespaceKey::from(MasterKey::generate()))
            .is_err()
    );
    assert_eq!(saved_key_entries(), before);

    writes.save_keychain(own, vec![passkey(), OwnedKeychainWrite::MasterKey]).await.unwrap();
    assert_eq!(globals.keychain.get_entry(CSPP_CREDENTIAL_ID_KEY), Some(hex::encode([1, 2, 3])));
}

/// A wallet added while the local key belongs to another backup is not uploaded, and no status
/// says it was
#[tokio::test(flavor = "current_thread")]
async fn a_new_wallet_does_not_look_backed_up_beside_another_backups_key() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let namespace = configured_backup(&manager, globals);
    leave_folder_with_another_key(&globals.cloud, &[]);
    let wallet = save_hot_wallet("New", random_mnemonic());
    persist_dirty_blob_state(wallet.id.clone());
    let before = saved_key_entries();

    run_wallet_upload_for_test_async(&manager, wallet.id.clone()).await;

    let record_id = wallet_record_id(wallet.id.as_ref());
    let row = Database::global().cloud_blob_sync_states.get(&record_id).unwrap().unwrap();
    assert!(matches!(row.state, PersistedCloudBlobState::Failed(_)), "{row:?}");
    assert!(!globals.cloud.has_wallet_backup(&namespace, &record_id));
    assert!(CloudBackupRecoveryCoverage::load().needs_backup(&wallet));
    let health = manager.compute_sync_health().await;
    assert!(
        !matches!(health, CloudSyncHealth::AllUploaded | CloudSyncHealth::NoFiles),
        "{health:?}"
    );
    assert_eq!(saved_key_entries(), before);

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

/// A copy this device can read only with another backup's key is no proof that the active backup
/// holds the wallet, though the same copy under the backup's own key is
#[tokio::test(flavor = "current_thread")]
async fn a_wallet_under_another_backups_key_does_not_look_backed_up() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let namespace = configured_backup(&manager, globals);
    let own = local_key().unwrap();
    let wallet = save_hot_wallet("Kept", random_mnemonic());
    let entry = prepare_wallet_backup(&wallet, wallet.wallet_mode).await.unwrap().entry;
    let record_id = wallet_record_id(wallet.id.as_ref());

    globals.cloud.set_wallet_backup(
        namespace,
        record_id.clone(),
        encrypted_wallet_backup_bytes_for_entry(&entry, &own, 1),
    );
    assert_eq!(wallet_status(&manager, &record_id).await, CloudBackupWalletStatus::Confirmed);

    leave_folder_with_another_key(&globals.cloud, &[entry]);
    assert_eq!(
        wallet_status(&manager, &record_id).await,
        CloudBackupWalletStatus::RemoteStateUnknown
    );
}

/// An upload v1.3.0 made under another backup's key and left unconfirmed is never confirmed, so
/// the wallet still counts as needing a backup
#[tokio::test(flavor = "current_thread")]
async fn an_upload_under_another_backups_key_is_not_confirmed() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    for matching in [true, false] {
        let namespace = configured_backup(&manager, globals);
        CONNECTIVITY_MANAGER.set_connection_state(true);
        let wallet = save_hot_wallet("Edited", random_mnemonic());
        let entry = prepare_wallet_backup(&wallet, wallet.wallet_mode).await.unwrap().entry;
        let revision_hash = entry.content_revision_hash.clone();
        let record_id = wallet_record_id(wallet.id.as_ref());

        if matching {
            let backup = encrypted_wallet_backup_bytes_for_entry(&entry, &local_key().unwrap(), 1);
            globals.cloud.set_wallet_backup(namespace.clone(), record_id.clone(), backup);
        } else {
            leave_folder_with_another_key(&globals.cloud, &[entry]);
        }
        let uploaded = PersistedCloudBlobState::UploadedPendingConfirmation(
            CloudBlobUploadedPendingConfirmationState {
                revision_hash,
                uploaded_at: cove_util::time::unix_timestamp_secs_or_zero(),
                attempt_count: 0,
                last_checked_at: None,
            },
        );
        Database::global()
            .cloud_blob_sync_states
            .set(&PersistedCloudBlobSyncState::wallet(
                namespace,
                wallet.id.clone(),
                record_id.clone(),
                uploaded,
            ))
            .unwrap();

        verify_pending_uploads_once_for_test_async(&manager).await;

        let state =
            Database::global().cloud_blob_sync_states.get(&record_id).unwrap().unwrap().state;
        assert_eq!(matches!(state, PersistedCloudBlobState::Confirmed(_)), matching, "{state:?}");
        assert_eq!(matches!(state, PersistedCloudBlobState::Failed(_)), !matching, "{state:?}");
        assert_eq!(CloudBackupRecoveryCoverage::load().needs_backup(&wallet), !matching);
        forget_wallet(&wallet.id);
    }
}

/// A backup v1.3.0 left verified under another key stops reading as verified at the next launch
#[tokio::test(flavor = "current_thread")]
async fn the_launch_check_withdraws_a_verification_made_with_another_backups_key() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    for matching in [true, false] {
        let namespace = configured_backup(&manager, globals);
        if matching {
            put_wrapper(globals, &namespace, &local_key().unwrap());
            globals.cloud.set_wallet_files(namespace, Vec::new());
        } else {
            leave_folder_with_another_key(&globals.cloud, &[]);
        }
        let before = saved_key_entries();

        let issues = manager.verify_backup_integrity_impl().await;
        supervisor_checkpoint(&manager).await;

        let status = Database::global().cloud_backup_state.get().unwrap().status();
        assert_eq!(issues.contains(&CloudBackupIntegrityIssue::MasterKeyMissing), !matching);
        assert_eq!(status == PersistedCloudBackupStatus::Enabled, matching, "{status:?}");
        assert_eq!(saved_key_entries(), before);
    }
}

/// A confirmation v1.3.0 left pending for uploads under another key can't finish as verified
#[tokio::test(flavor = "current_thread")]
async fn a_pending_confirmation_is_not_verified_with_another_backups_key() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    for matching in [true, false] {
        let namespace = configured_backup(&manager, globals);
        if matching {
            put_wrapper(globals, &namespace, &local_key().unwrap());
        } else {
            leave_folder_with_another_key(&globals.cloud, &[]);
        }

        let wrapper = globals.cloud.master_key_backup_bytes(&namespace).unwrap();
        Database::global()
            .cloud_blob_sync_states
            .set(&PersistedCloudBlobSyncState::master_key_wrapper(
                namespace.clone(),
                PersistedCloudBlobState::Confirmed(CloudBlobConfirmedState {
                    revision_hash: master_key_wrapper_revision_hash(&wrapper),
                    confirmed_at: 20,
                }),
            ))
            .unwrap();
        let completion = PendingVerificationCompletion::new(
            DeepVerificationReport {
                master_key_wrapper_repaired: true,
                local_master_key_repaired: false,
                credential_recovered: false,
                wallets_verified: 0,
                wallet_issues: Default::default(),
                detail: None,
            },
            namespace,
            vec![PendingVerificationUpload::master_key_wrapper()],
        );
        let mut state = Database::global().cloud_backup_state.get().unwrap();
        assert!(state.replace_pending_verification_completion(completion.clone()));
        Database::global().cloud_backup_state.set(&state).unwrap();
        manager
            .activate_persisted_pending_verification_completion_for_source(
                completion,
                CloudBackupVerificationSource::Settings,
            )
            .unwrap();

        finalize_pending_verification_for_test(&manager).await;

        let verification = manager.model_snapshot().verification;
        assert_eq!(
            matches!(verification, VerificationState::Verified(_)),
            matching,
            "{verification:?}"
        );
        if !matching {
            assert!(
                matches!(
                    verification,
                    VerificationState::Failed(DeepVerificationFailure::Retry {
                        reason: CloudBackupFailureReason::MissingLocalKey,
                        ..
                    })
                ),
                "{verification:?}"
            );
        }
    }
}

/// A new phone gets every readable wallet out of a folder whose key isn't its own, and nothing
/// else: no key, folder id or passkey, and Cloud Backup stays off. Turning it on then makes a
/// new folder its key does derive and leaves the old one as it was
#[tokio::test(flavor = "current_thread")]
async fn a_new_phone_restores_a_mismatched_folder_and_leaves_backup_off() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let namespace = configured_backup(&manager, globals);
    let entries = entries_of_wallets_left_behind().await;
    leave_folder_with_another_key(&globals.cloud, &entries);
    let folder = folder_contents(&namespace, &entries);

    let cloud = globals.cloud.durable_contents();
    reset_cloud_backup_test_state(&manager, globals);
    CONNECTIVITY_MANAGER.set_connection_state(true);
    globals.cloud.restore_durable_contents(cloud);
    answer_with_the_backup_passkey(globals);
    let before = saved_key_entries();
    assert!(before.iter().all(|(_, value)| value.is_none()), "a new phone holds no key");

    let report = restore_like_onboarding(&manager).await;

    assert_eq!((report.wallets_restored, report.wallets_failed), (2, 0), "{report:?}");
    assert!(report.restored_without_backup, "the user is told Cloud Backup is off");
    assert_eq!(local_wallet_names(), ["Savings", "Spending"]);
    assert_eq!(saved_key_entries(), before);
    assert_eq!(
        Database::global().cloud_backup_state.get().unwrap(),
        PersistedCloudBackupState::Disabled
    );
    assert_eq!(manager.current_status(), CloudBackupStatus::Disabled);
    assert_eq!(folder_contents(&namespace, &entries), folder);
    assert!(globals.cloud.uploads().is_empty());

    answer_with_the_backup_passkey(globals);
    globals.passkey.push_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: PRF_KEY.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    run_enable_operation(
        &manager,
        TestEnableOperation::Enable(CloudBackupEnableContext::settings_manual()),
    )
    .await
    .unwrap();

    let new_folder = active_folder();
    assert_ne!(new_folder, namespace);
    assert_eq!(local_key().unwrap().namespace_id(), new_folder);
    let wrapper = globals.cloud.master_key_backup_bytes(&new_folder).expect("a new wrapper");
    let wrapped = decrypt_master_key(&serde_json::from_slice(&wrapper).unwrap(), &PRF_KEY).unwrap();
    assert_eq!(wrapped.namespace_id(), new_folder);
    for entry in &entries {
        let record_id = wallet_record_id(&entry.wallet_id);
        assert!(globals.cloud.has_wallet_backup(&new_folder, &record_id));
    }
    assert_eq!(folder_contents(&namespace, &entries), folder, "the old folder stays");
    assert_eq!(globals.cloud.delete_namespace_attempt_count(), 0);
}

/// Beside a folder with its own key, a mismatched folder's wallets are restored too, and only the
/// folder with its own key becomes this device's backup, however many wallets each holds
#[tokio::test(flavor = "current_thread")]
async fn a_restore_activates_only_a_folder_with_its_own_key() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let mismatched = configured_backup(&manager, globals);
    let entries = entries_of_wallets_left_behind().await;
    leave_folder_with_another_key(&globals.cloud, &entries);

    let own = MasterKey::generate();
    let own_folder = own.namespace_id();
    let extra = save_hot_wallet("Third", random_mnemonic());
    let extra_entry = prepare_wallet_backup(&extra, extra.wallet_mode).await.unwrap().entry;
    forget_wallet(&extra.id);
    let record_id = wallet_record_id(&extra_entry.wallet_id);
    put_wrapper(globals, &own_folder, &own);
    globals.cloud.set_wallet_backup(
        own_folder.clone(),
        record_id.clone(),
        encrypted_wallet_backup_bytes_for_entry(&extra_entry, &own, 1),
    );
    globals.cloud.set_wallet_files(
        own_folder.clone(),
        vec![cove_cspp::backup_data::wallet_filename_from_record_id(&record_id)],
    );

    let folder = folder_contents(&mismatched, &entries);
    let cloud = globals.cloud.durable_contents();
    for enable in [false, true] {
        reset_cloud_backup_test_state(&manager, globals);
        for wallet_id in
            entries.iter().map(|entry| &entry.wallet_id).chain([&extra_entry.wallet_id])
        {
            forget_wallet(&WalletId::from(wallet_id.clone()));
        }
        CONNECTIVITY_MANAGER.set_connection_state(true);
        globals.cloud.restore_durable_contents(cloud.clone());

        // without this, cleanup can't prove a merged wallet and keeps every folder anyway
        globals.cloud.set_reflect_uploaded_wallets_in_listing(true);
        answer_with_the_backup_passkey(globals);

        if enable {
            run_enable_operation(
                &manager,
                TestEnableOperation::Enable(CloudBackupEnableContext::settings_manual()),
            )
            .await
            .unwrap();
        } else {
            let report = restore_like_onboarding(&manager).await;
            assert_eq!((report.wallets_restored, report.wallets_failed), (3, 0), "{report:?}");
            assert!(!report.restored_without_backup);
        }

        assert_eq!(local_wallet_names(), ["Savings", "Spending", "Third"], "enable: {enable}");
        assert_eq!(active_folder(), own_folder, "enable: {enable}");
        assert_eq!(local_key().unwrap().as_bytes(), own.as_bytes());

        // merging the folder's wallets is no reason to delete it, even once every one of them
        // is confirmed in the folder that became this device's backup
        settle_cleanup(&manager).await;
        verify_pending_uploads_once_for_test_async(&manager).await;
        let state = Database::global().cloud_backup_state.get().unwrap();
        assert!(state.pending_source_deletes().is_empty(), "{state:?}");
        assert_eq!(folder_contents(&mismatched, &entries), folder, "enable: {enable}");
        assert_eq!(globals.cloud.delete_namespace_attempt_count(), 0);
        clear_wallet_upload_runtime_for_test_async(&manager).await;
    }
}

async fn settle_cleanup(manager: &RustCloudBackupManager) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !call!(manager.supervisor.cleanup_idle_for_test()).await.expect("cleanup idle") {
        assert!(tokio::time::Instant::now() < deadline, "cleanup should finish");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A wallet that can't be read doesn't hide that the restored ones have no Cloud Backup
#[tokio::test(flavor = "current_thread")]
async fn a_partial_restore_of_a_mismatched_folder_still_reports_backup_off() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let namespace = configured_backup(&manager, globals);
    let entries = entries_of_wallets_left_behind().await;
    leave_folder_with_another_key(&globals.cloud, &entries);
    let unreadable = wallet_record_id(&entries[1].wallet_id);
    globals.cloud.set_wallet_backup(namespace, unreadable, b"not a backup".to_vec());

    let cloud = globals.cloud.durable_contents();
    reset_cloud_backup_test_state(&manager, globals);
    CONNECTIVITY_MANAGER.set_connection_state(true);
    globals.cloud.restore_durable_contents(cloud);
    answer_with_the_backup_passkey(globals);

    let report = restore_like_onboarding(&manager).await;

    assert_eq!((report.wallets_restored, report.wallets_failed), (1, 1), "{report:?}");
    assert!(report.restored_without_backup);
    assert!(saved_key_entries().iter().all(|(_, value)| value.is_none()));
}

/// Before reinitializing, the user can still restore the wallets only the mismatched folder
/// holds, with the key here or the one in its wrapper, and neither is saved
#[tokio::test(flavor = "current_thread")]
async fn cloud_only_wallets_of_a_mismatched_folder_restore_without_saving_a_key() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    enum Reads {
        BothKeys,
        LocalKey(MockMissingRecordLookup),
        CloudKey,
    }
    for reads in [
        Reads::BothKeys,
        Reads::LocalKey(MockMissingRecordLookup::NotFound),
        Reads::LocalKey(MockMissingRecordLookup::SyncPending),
        Reads::CloudKey,
    ] {
        let namespace = configured_backup(&manager, globals);
        CONNECTIVITY_MANAGER.set_connection_state(true);
        let entries = entries_of_wallets_left_behind().await;
        leave_folder_with_another_key(&globals.cloud, &entries);
        match reads {
            Reads::BothKeys => {}
            // the wrapper is gone, which each platform reports its own way
            Reads::LocalKey(lookup) => {
                globals.cloud.remove_master_key_backup(&namespace);
                globals.cloud.set_explicit_missing_record_lookup(lookup);
            }
            Reads::CloudKey => save_local_key(&MasterKey::generate()),
        }
        let before = saved_key_entries();

        let fetch = manager.do_fetch_cloud_only_wallets(0).await.unwrap();
        for CloudOnlyRow { record_id, record } in &fetch.rows {
            // a key of another backup that can't open a record must not offer its deletion
            match reads {
                Reads::CloudKey => assert_eq!(record, &CloudOnlyRecord::Unchecked, "{record_id}"),
                Reads::BothKeys | Reads::LocalKey(_) => {
                    assert!(matches!(record, CloudOnlyRecord::NotOnDevice(_)), "{record:?}")
                }
            }
        }
        assert_eq!(fetch.rows.len(), 2);

        let writes = current_background_writes(&manager).await;
        for entry in &entries {
            answer_with_the_backup_passkey(globals);
            manager
                .do_restore_cloud_wallet(
                    &writes,
                    &wallet_record_id(&entry.wallet_id),
                    permit(PermitIntent::RestoreCloudWallet),
                )
                .await
                .unwrap();
        }

        assert_eq!(local_wallet_names(), ["Savings", "Spending"]);
        assert_eq!(saved_key_entries(), before);
        assert!(
            CloudBackupStore::global()
                .all_wallets()
                .unwrap()
                .iter()
                .all(|wallet| CloudBackupRecoveryCoverage::load().needs_backup(wallet)),
            "a wallet read with another backup's key is not backed up by this one"
        );
        for entry in &entries {
            forget_wallet(&WalletId::from(entry.wallet_id.clone()));
        }
    }
}

/// When neither the wrapper nor the key here can open a wallet, the user is told what stopped the
/// wrapper, since a later try may still open it
#[tokio::test(flavor = "current_thread")]
async fn a_wallet_no_key_opens_reports_why_the_wrapper_was_not_read() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let namespace = configured_backup(&manager, globals);
    CONNECTIVITY_MANAGER.set_connection_state(true);
    let entries = entries_of_wallets_left_behind().await;
    leave_folder_with_another_key(&globals.cloud, &entries);
    save_local_key(&MasterKey::generate());
    globals.cloud.remove_master_key_backup(&namespace);
    globals.cloud.set_explicit_missing_record_lookup(MockMissingRecordLookup::SyncPending);
    let before = saved_key_entries();

    let restored = manager
        .do_restore_cloud_wallet(
            &current_background_writes(&manager).await,
            &wallet_record_id(&entries[0].wallet_id),
            permit(PermitIntent::RestoreCloudWallet),
        )
        .await;

    let Err(error) = restored else { panic!("no key here opens the wallet") };
    assert_eq!(CloudStorageIssue::from(&error), CloudStorageIssue::SyncPending, "{error:?}");
    assert_eq!(saved_key_entries(), before);
}
