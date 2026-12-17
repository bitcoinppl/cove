use crate::manager::cloud_backup_manager::CloudBackupIntegrityIssue;
use cove_cspp::backup_data::MASTER_KEY_RECORD_ID;

use crate::database::cloud_backup::CloudBlobConfirmedState;

use super::*;

#[tokio::test(flavor = "current_thread")]
async fn failed_blob_states_recover_only_after_last_failed_wallet_upload_recovers() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = global_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let first_wallet = xpub_only_wallet_metadata();
    let second_wallet = xpub_only_wallet_metadata();
    let first_record_id = cove_cspp::backup_data::wallet_record_id(first_wallet.id.as_ref());
    let second_record_id = cove_cspp::backup_data::wallet_record_id(second_wallet.id.as_ref());

    persist_xpub_wallets(vec![first_wallet.clone(), second_wallet.clone()]);
    persist_dirty_blob_state(first_wallet.id.clone());
    persist_dirty_blob_state(second_wallet.id.clone());
    globals.cloud.fail_wallet_backup_upload("upload failed");

    run_wallet_upload_for_test_async(&manager, first_wallet.id.clone()).await;
    run_wallet_upload_for_test_async(&manager, second_wallet.id.clone()).await;

    assert!(matches!(
        manager.compute_sync_health().await,
        CloudSyncHealth::Failed(message) if message == GENERIC_CLOUD_BACKUP_ERROR_MESSAGE
    ));
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&first_record_id).unwrap(),
        Some(PersistedCloudBlobSyncState { state: PersistedCloudBlobState::Failed(_), .. })
    ));
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&second_record_id).unwrap(),
        Some(PersistedCloudBlobSyncState { state: PersistedCloudBlobState::Failed(_), .. })
    ));

    globals.cloud.clear_wallet_backup_upload_failure();

    run_wallet_upload_for_test_async(&manager, first_wallet.id.clone()).await;

    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 1);
    assert!(matches!(
        manager.compute_sync_health().await,
        CloudSyncHealth::Failed(message) if message == GENERIC_CLOUD_BACKUP_ERROR_MESSAGE
    ));
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&first_record_id).unwrap(),
        Some(PersistedCloudBlobSyncState {
            state: PersistedCloudBlobState::UploadedPendingConfirmation(_)
                | PersistedCloudBlobState::Confirmed(_),
            ..
        })
    ));
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&second_record_id).unwrap(),
        Some(PersistedCloudBlobSyncState { state: PersistedCloudBlobState::Failed(_), .. })
    ));

    run_wallet_upload_for_test_async(&manager, second_wallet.id.clone()).await;

    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 2);
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&second_record_id).unwrap(),
        Some(PersistedCloudBlobSyncState {
            state: PersistedCloudBlobState::UploadedPendingConfirmation(_)
                | PersistedCloudBlobState::Confirmed(_),
            ..
        })
    ));
    assert!(
        Database::global()
            .cloud_blob_sync_states
            .list()
            .unwrap()
            .into_iter()
            .all(|state| !matches!(state.state, PersistedCloudBlobState::Failed(_)))
    );

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn corrupt_blob_sync_state_projects_failed_sync_health() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    Database::global()
        .cloud_blob_sync_states
        .set(&PersistedCloudBlobSyncState::corrupted(
            "failed to decode persisted cloud backup blob sync state".into(),
        ))
        .unwrap();

    assert!(matches!(
        manager.compute_sync_health().await,
        CloudSyncHealth::Failed(message) if message == GENERIC_CLOUD_BACKUP_ERROR_MESSAGE
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn sync_health_reports_authorization_required_for_persisted_auth_failures() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = global_manager();
    clear_wallet_upload_runtime_for_test_async(&manager).await;
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata.clone()]);
    persist_failed_blob_state_with_issue(
        metadata.id,
        true,
        Some(CloudStorageIssue::AuthorizationRequired),
    );

    assert_eq!(
        manager.compute_sync_health().await,
        CloudSyncHealth::AuthorizationRequired(
            "Cove couldn't access your cloud backup. Reconnect your cloud account, then try again."
                .into(),
        ),
    );

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

// a row that failed earlier, such as on a full Drive, must not hide that the account it would
// retry on is gone now, or the screen keeps offering Sync Now and Verify that can only fail
#[tokio::test(flavor = "current_thread")]
async fn a_gone_account_outranks_an_older_failed_upload() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = global_manager();
    clear_wallet_upload_runtime_for_test_async(&manager).await;
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata.clone()]);
    persist_failed_blob_state_with_issue(
        metadata.id,
        false,
        Some(CloudStorageIssue::QuotaExceeded),
    );

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    globals.cloud.fail_backup_upload_state(
        namespace.clone(),
        MASTER_KEY_RECORD_ID.into(),
        CloudStorageError::AccountUnavailable("the account was removed".into()),
    );

    let health = manager.compute_sync_health().await;
    globals.cloud.restore_backup_upload_state(namespace, MASTER_KEY_RECORD_ID.into());
    assert!(
        matches!(health, CloudSyncHealth::AccountUnavailable(_)),
        "a gone account reports as such, got {health:?}"
    );

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn sync_health_reports_uploading_for_fresh_pending_master_key_confirmation() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = global_manager();
    clear_wallet_upload_runtime_for_test_async(&manager).await;
    configure_enabled_cloud_backup(&manager, globals, 0);

    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let master_json = vec![1, 2, 3];
    let master_revision = master_key_wrapper_revision_hash(&master_json);
    persist_pending_master_key_confirmation(namespace_id.clone(), master_revision);
    assert_eq!(manager.compute_sync_health().await, CloudSyncHealth::Uploading);

    globals.cloud.set_master_key_backup(namespace_id, master_json);

    let has_more_pending = verify_pending_uploads_once_for_test_async(&manager).await;

    assert!(!has_more_pending);
    assert_eq!(manager.compute_sync_health().await, CloudSyncHealth::AllUploaded);
    assert_eq!(
        manager.model_snapshot().pending_upload_verification,
        PendingUploadVerificationState::Idle
    );
    assert!(matches!(manager.model_snapshot().verification, VerificationState::Idle));

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn sync_health_reports_uploading_for_fresh_pending_master_key_with_local_wallets() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = global_manager();
    clear_wallet_upload_runtime_for_test_async(&manager).await;
    configure_enabled_cloud_backup(&manager, globals, 1);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata]);
    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    persist_pending_master_key_confirmation(namespace_id, "pending");

    assert_eq!(manager.compute_sync_health().await, CloudSyncHealth::Uploading,);

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn force_new_reports_uploading_while_master_key_confirmation_is_pending() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);
    CONNECTIVITY_MANAGER.set_connection_state(true);
    globals.passkey.set_create_result(Ok(vec![1, 2, 3]));
    globals.passkey.set_authenticate_result(Ok(vec![7; 32]));
    let existing_namespace = "fedcba9876543210fedcba9876543210";
    globals.cloud.set_master_key_backup(existing_namespace.into(), vec![1, 2, 3]);
    globals.cloud.set_wallet_files(existing_namespace.into(), vec!["wallet-1.json".into()]);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata]);

    enable_cloud_backup_no_discovery(&manager).await.unwrap();
    enable_cloud_backup_force_new(&manager).await.unwrap();
    confirm_saved_passkey_session(&manager).await;

    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    CloudStorage::global_silent_client()
        .delete_wallet_backup(namespace_id.clone(), cspp_master_key_record_id())
        .await
        .unwrap();
    persist_pending_master_key_confirmation(namespace_id, "pending");

    assert_eq!(manager.compute_sync_health().await, CloudSyncHealth::Uploading,);

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn sync_health_reports_missing_master_key_without_pending_confirmation() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = global_manager();
    clear_wallet_upload_runtime_for_test_async(&manager).await;
    configure_enabled_cloud_backup(&manager, globals, 1);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata]);

    assert_eq!(
        manager.compute_sync_health().await,
        CloudSyncHealth::Failed(SYNC_HEALTH_MISSING_MASTER_KEY_MESSAGE.into()),
    );

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

// Sync Now never uploads the master key wrapper, so the message must name what does fix it: Verify
// rebuilds a wrapper the provider doesn't have, while one iCloud hasn't finished uploading reads
// back from the local copy and only iCloud can finish it
#[tokio::test(flavor = "current_thread")]
async fn the_missing_key_message_says_how_to_fix_each_case() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = global_manager();
    clear_wallet_upload_runtime_for_test_async(&manager).await;
    configure_enabled_cloud_backup(&manager, globals, 1);
    persist_xpub_wallets(vec![xpub_only_wallet_metadata()]);

    let message = |health| match health {
        CloudSyncHealth::Failed(message) => message,
        other => panic!("expected a failed sync health, got {other:?}"),
    };

    let missing = message(manager.compute_sync_health().await);
    assert!(missing.contains("Verify"), "a missing key should point to Verify: {missing}");

    let namespace = manager.current_namespace_id().unwrap();
    globals.cloud.set_master_key_backup(namespace.clone(), b"wrapper".to_vec());
    globals.cloud.set_master_key_upload_pending(namespace);
    let uploading = message(manager.compute_sync_health().await);
    assert!(
        uploading.contains("hasn't finished uploading")
            && uploading.contains("storage isn't full")
            && !uploading.contains("Verify"),
        "a key iCloud is still uploading, or couldn't upload, should say so, not point to Verify: {uploading}"
    );

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn sync_health_reports_missing_master_key_before_pending_wallet_uploads() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = global_manager();
    clear_wallet_upload_runtime_for_test_async(&manager).await;
    configure_enabled_cloud_backup(&manager, globals, 1);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata.clone()]);
    persist_dirty_blob_state(metadata.id);

    assert_eq!(
        manager.compute_sync_health().await,
        CloudSyncHealth::Failed(SYNC_HEALTH_MISSING_MASTER_KEY_MESSAGE.into()),
    );

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn sync_health_respects_master_key_upload_confirmation_grace() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = global_manager();
    clear_wallet_upload_runtime_for_test_async(&manager).await;
    configure_enabled_cloud_backup(&manager, globals, 1);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata]);
    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();

    assert_eq!(
        manager.check_sync_health(Some(&namespace_id)).await.health().clone(),
        CloudSyncHealth::Uploading,
    );

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

// a restore uploads the wrapper and starts the grace, and the queue confirms it within a second,
// so Settings must stop showing Syncing then rather than a minute later
#[tokio::test(flavor = "current_thread")]
async fn a_confirmed_master_key_ends_the_upload_confirmation_grace() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = global_manager();
    clear_wallet_upload_runtime_for_test_async(&manager).await;
    configure_enabled_cloud_backup(&manager, globals, 0);
    upload_active_master_key_wrapper(globals);
    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();

    let wrapper =
        |state| PersistedCloudBlobSyncState::master_key_wrapper(namespace_id.clone(), state);
    Database::global()
        .cloud_blob_sync_states
        .set(&wrapper(PersistedCloudBlobState::UploadedPendingConfirmation(
            CloudBlobUploadedPendingConfirmationState {
                revision_hash: "wrapper".into(),
                uploaded_at: 1,
                attempt_count: 0,
                last_checked_at: None,
            },
        )))
        .unwrap();
    assert_eq!(
        manager.check_sync_health(Some(&namespace_id)).await.health().clone(),
        CloudSyncHealth::Uploading,
        "an unconfirmed wrapper in its grace is still uploading",
    );

    Database::global()
        .cloud_blob_sync_states
        .set(&wrapper(PersistedCloudBlobState::Confirmed(CloudBlobConfirmedState {
            revision_hash: "wrapper".into(),
            confirmed_at: 2,
        })))
        .unwrap();
    assert_eq!(
        manager.check_sync_health(Some(&namespace_id)).await.health().clone(),
        CloudSyncHealth::AllUploaded,
        "a confirmed wrapper should end the grace",
    );

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn validate_metadata_marks_generated_wallet_names_dirty() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = global_manager();
    reset_cloud_backup_test_state(&manager, globals);

    let mut metadata = WalletMetadata::preview_new();
    metadata.name.clear();

    let wallet = Wallet::try_new_persisted_and_selected(
            metadata,
            Mnemonic::parse(
                "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
            )
            .unwrap(),
            None,
        )
        .unwrap();
    let wallet_id = wallet.id();
    let stored_metadata = Database::global()
        .wallets()
        .get(&wallet_id, wallet.network, wallet.metadata.wallet_mode)
        .unwrap()
        .unwrap();
    let expected_name = stored_metadata.master_fingerprint.as_deref().map_or_else(
        || "Unnamed Wallet".to_string(),
        crate::wallet::fingerprint::Fingerprint::as_uppercase,
    );

    enable_cloud_backup_without_reset(&manager, 1);

    let wallet_manager = RustWalletManager::try_new(wallet_id.clone()).unwrap();
    wallet_manager.validate_metadata().await.unwrap();

    let updated_metadata = Database::global()
        .wallets()
        .get(&wallet_id, wallet.network, wallet.metadata.wallet_mode)
        .unwrap()
        .unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(wallet_id.as_ref());

    assert_eq!(updated_metadata.name, expected_name);
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&record_id).unwrap(),
        Some(PersistedCloudBlobSyncState { state: PersistedCloudBlobState::Dirty(_), .. })
    ));

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn sync_and_integrity_skip_pending_upload_candidates() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);

    let mut metadata = WalletMetadata::preview_new();
    metadata.wallet_type = WalletType::WatchOnly;
    Database::global()
        .wallets()
        .save_all_wallets(metadata.network, metadata.wallet_mode, vec![metadata.clone()])
        .unwrap();

    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    Database::global()
        .cloud_blob_sync_states
        .set(&PersistedCloudBlobSyncState::wallet(
            namespace_id,
            metadata.id.clone(),
            record_id,
            PersistedCloudBlobState::UploadedPendingConfirmation(
                CloudBlobUploadedPendingConfirmationState {
                    revision_hash: "rev-1".into(),
                    uploaded_at: 10,
                    attempt_count: 0,
                    last_checked_at: None,
                },
            ),
        ))
        .unwrap();

    manager.do_sync_unsynced_wallets().await.unwrap();

    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 0);
    assert_eq!(Database::global().cloud_backup_state.get().unwrap().wallet_count(), Some(1));

    let warning = manager.verify_backup_integrity_impl().await;

    assert!(warning.contains(&CloudBackupIntegrityIssue::PasskeyCredentialMissing));
    assert!(!warning.contains(&CloudBackupIntegrityIssue::WalletsNotBackedUp));
    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 0);
    assert_eq!(Database::global().cloud_backup_state.get().unwrap().wallet_count(), Some(1));
}

#[tokio::test(flavor = "current_thread")]
async fn integrity_does_not_retry_sync_after_auto_backup_failure() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    CloudBackupKeychain::global()
        .save_passkey_and_namespace(&[1, 2, 3, 4], [9; 32], &namespace)
        .unwrap();

    let mut metadata = WalletMetadata::preview_new();
    metadata.wallet_type = WalletType::WatchOnly;
    Database::global()
        .wallets()
        .save_all_wallets(metadata.network, metadata.wallet_mode, vec![metadata])
        .unwrap();
    globals.cloud.fail_wallet_backup_upload("offline");

    let warning = manager.verify_backup_integrity_impl().await;

    assert!(warning.contains(&CloudBackupIntegrityIssue::WalletsNotBackedUp));
    assert_eq!(globals.cloud.wallet_backup_upload_attempt_count(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn integrity_warns_when_background_wallet_list_fails() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    CloudBackupKeychain::global()
        .save_passkey_and_namespace(&[1, 2, 3, 4], [9; 32], &namespace)
        .unwrap();
    globals.cloud.fail_list_wallet_files_non_interactive("offline");

    let warning = manager.verify_backup_integrity_impl().await;

    assert!(warning.contains(&CloudBackupIntegrityIssue::RemoteWalletListUnreadable));
    globals.cloud.clear_list_wallet_files_non_interactive_failure();
}

#[tokio::test(flavor = "current_thread")]
async fn integrity_skips_without_downgrade_when_a_local_key_is_unreadable() {
    use crate::manager::cloud_backup_manager::keychain::{
        CSPP_CREDENTIAL_ID_KEY, CSPP_NAMESPACE_ID_KEY,
    };

    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    for key in [CSPP_NAMESPACE_ID_KEY, CSPP_CREDENTIAL_ID_KEY] {
        globals.keychain.fail_reads_for(key);
        let warning = manager.verify_backup_integrity_impl().await;
        globals.keychain.clear_read_failures();

        assert!(warning.is_empty(), "unreadable {key} was reported as missing");
        assert_eq!(manager.state.read().status(), CloudBackupStatus::Enabled, "{key}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn refresh_cloud_backup_detail_uses_interactive_wallet_listing() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata.clone()]);

    let keychain = Keychain::global();
    let namespace = CloudBackupKeychain::new(keychain.clone()).namespace_id().unwrap().unwrap();
    CloudBackupKeychain::new(keychain.clone())
        .save_passkey_and_namespace(&[1, 2, 3, 4], [9; 32], &namespace)
        .unwrap();
    let master_key =
        cove_cspp::Cspp::new(keychain.clone()).load_master_key_from_store().unwrap().unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        record_id.clone(),
        encrypted_wallet_backup_bytes(&metadata, &master_key, "interactive-revision", 1).await,
    );
    globals.cloud.set_wallet_files(namespace, vec![wallet_filename_from_record_id(&record_id)]);
    globals.cloud.fail_list_wallet_files_non_interactive("offline");

    let Some(CloudBackupDetailResult::SuccessWithAuthority { listed, .. }) =
        manager.refresh_cloud_backup_detail(current_config(&manager).await).await
    else {
        panic!("expected cloud backup detail");
    };
    let detail = listed.detail;

    assert_eq!(1, detail.up_to_date.len() + detail.needs_sync.len());
    let listed_record_id = detail
        .up_to_date
        .first()
        .map(|wallet| wallet.record_id.clone())
        .or_else(|| detail.needs_sync.first().map(|wallet| wallet.record_id.clone()))
        .expect("expected listed wallet");
    assert_eq!(listed_record_id, record_id);
    globals.cloud.clear_list_wallet_files_non_interactive_failure();
}

#[tokio::test(flavor = "current_thread")]
async fn refresh_cloud_backup_detail_returns_access_error_when_wallet_listing_is_missing() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    globals.cloud.fail_list_wallet_files_for_namespace(
        namespace,
        CloudStorageError::NotFound("wallet files missing".into()),
    );

    let Some(CloudBackupDetailResult::AccessError(error)) =
        manager.refresh_cloud_backup_detail(current_config(&manager).await).await
    else {
        panic!("expected cloud backup detail access error");
    };

    assert!(error.to_string().contains("wallet files missing"), "{error}");
}

#[tokio::test(flavor = "current_thread")]
async fn incomplete_inventory_snapshot_is_provisional_and_final_failure_remains_incomplete() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);

    let metadata = xpub_only_wallet_metadata();
    let record_id = wallet_record_id(metadata.id.as_ref());
    persist_xpub_wallets(vec![metadata]);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    globals.cloud.set_wallet_files_snapshot(namespace.clone(), Vec::new(), false);
    let initial_download_attempts = globals.cloud.wallet_backup_download_attempt_count();

    let Some(CloudBackupDetailInventorySnapshotResult::Success(snapshot)) = manager
        .load_cloud_backup_detail_inventory_snapshot(CloudStorage::global_explicit_client())
        .await
    else {
        panic!("expected incomplete inventory snapshot");
    };

    assert!(snapshot.authority.is_none());
    let provisional = snapshot.provisional_detail.as_ref().expect("expected provisional detail");
    let wallet = provisional
        .up_to_date
        .iter()
        .chain(&provisional.needs_sync)
        .find(|wallet| wallet.record_id == record_id)
        .expect("expected local wallet in provisional detail");
    assert_eq!(wallet.sync_status, CloudBackupWalletStatus::RemoteStateUnknown);
    assert_eq!(globals.cloud.wallet_backup_download_attempt_count(), initial_download_attempts);

    globals.cloud.fail_list_wallet_files("metadata timed out");
    let Some(CloudBackupDetailSnapshotCompletion::Final(CloudBackupDetailResult::AccessError(
        error,
    ))) = manager
        .complete_cloud_backup_detail_inventory_snapshot(
            snapshot,
            current_config(&manager).await,
            CloudStorage::global_explicit_client(),
        )
        .await
    else {
        panic!("expected authoritative inventory failure");
    };

    assert!(error.to_string().contains("metadata timed out"), "{error}");
}

#[tokio::test(flavor = "current_thread")]
async fn complete_inventory_snapshot_avoids_relisting_current_namespace() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    globals.cloud.set_wallet_files_snapshot(namespace, Vec::new(), true);
    let initial_list_attempts = globals.cloud.list_wallet_files_attempt_count();
    let initial_snapshot_attempts = globals.cloud.list_wallet_files_snapshot_attempt_count();

    let Some(CloudBackupDetailInventorySnapshotResult::Success(snapshot)) = manager
        .load_cloud_backup_detail_inventory_snapshot(CloudStorage::global_explicit_client())
        .await
    else {
        panic!("expected complete inventory snapshot");
    };

    assert_eq!(snapshot.authority, Some(CloudBackupInventoryAuthority::ProviderConfirmed));
    assert!(snapshot.provisional_detail.is_none());

    let Some(CloudBackupDetailSnapshotCompletion::Final(
        CloudBackupDetailResult::SuccessWithAuthority {
            authority: CloudBackupInventoryAuthority::ProviderConfirmed,
            ..
        },
    )) = manager
        .complete_cloud_backup_detail_inventory_snapshot(
            snapshot,
            current_config(&manager).await,
            CloudStorage::global_explicit_client(),
        )
        .await
    else {
        panic!("expected complete cloud backup detail");
    };

    assert_eq!(globals.cloud.list_wallet_files_attempt_count(), initial_list_attempts);
    assert_eq!(
        globals.cloud.list_wallet_files_snapshot_attempt_count(),
        initial_snapshot_attempts + 1
    );
}

// quarantined because shared-process cargo test runs can count background cloud listings
// from other managers; fails intermittently on Cloud Backup stack CI (#1159)
#[tokio::test(flavor = "current_thread")]
#[ignore = "quarantined until 2027-01-21: https://github.com/bitcoinppl/cove/issues/1159"]
async fn complete_local_snapshot_matching_known_count_avoids_metadata_relisting() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata.clone()]);

    let keychain = Keychain::global();
    let namespace = CloudBackupKeychain::new(keychain.clone()).namespace_id().unwrap().unwrap();
    CloudBackupKeychain::new(keychain.clone())
        .save_passkey_and_namespace(&[1, 2, 3, 4], [9; 32], &namespace)
        .unwrap();
    let master_key =
        cove_cspp::Cspp::new(keychain.clone()).load_master_key_from_store().unwrap().unwrap();
    let record_id = wallet_record_id(metadata.id.as_ref());
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        record_id.clone(),
        encrypted_wallet_backup_bytes(&metadata, &master_key, "snapshot-revision", 1).await,
    );
    globals.cloud.set_wallet_files_snapshot(
        namespace.clone(),
        vec![wallet_filename_from_record_id(&record_id)],
        false,
    );
    globals.cloud.set_wallet_files(namespace, vec![wallet_filename_from_record_id(&record_id)]);

    let Some(CloudBackupDetailInventorySnapshotResult::Success(snapshot)) = manager
        .load_cloud_backup_detail_inventory_snapshot(CloudStorage::global_explicit_client())
        .await
    else {
        panic!("expected local inventory snapshot");
    };

    assert_eq!(
        snapshot.authority,
        Some(CloudBackupInventoryAuthority::LocalSnapshotMatchesKnownCount)
    );
    assert!(snapshot.provisional_detail.is_none());

    let initial_list_attempts = globals.cloud.list_wallet_files_attempt_count();
    globals.cloud.fail_list_wallet_files("metadata query should not run");
    let Some(CloudBackupDetailSnapshotCompletion::TrustedLocal { listed, confirmation }) = manager
        .complete_cloud_backup_detail_inventory_snapshot(
            snapshot,
            current_config(&manager).await,
            CloudStorage::global_explicit_client(),
        )
        .await
    else {
        panic!("expected detail from the trusted local snapshot");
    };
    let detail = listed.detail;

    assert_eq!(detail.up_to_date.len() + detail.needs_sync.len(), 1);
    assert_eq!(globals.cloud.list_wallet_files_attempt_count(), initial_list_attempts);

    globals.cloud.clear_list_wallet_files_error();
    let Some(CloudBackupDetailResult::SuccessWithAuthority {
        authority: CloudBackupInventoryAuthority::ProviderConfirmed,
        ..
    }) = manager
        .confirm_cloud_backup_detail_inventory(
            confirmation,
            current_config(&manager).await,
            CloudStorage::global_explicit_client(),
        )
        .await
    else {
        panic!("expected provider-confirmed cloud backup detail");
    };

    assert_eq!(globals.cloud.list_wallet_files_attempt_count(), initial_list_attempts + 1);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_confirmation_rejects_a_changed_namespace() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);

    let Some(CloudBackupDetailResult::AccessError(error)) = manager
        .confirm_cloud_backup_detail_inventory(
            CloudBackupDetailProviderConfirmation { namespace: "different-namespace".into() },
            current_config(&manager).await,
            CloudStorage::global_explicit_client(),
        )
        .await
    else {
        panic!("expected namespace mismatch error");
    };

    assert!(
        error.to_string().contains("namespace changed during inventory confirmation"),
        "{error}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn authoritative_failure_retains_provisional_rows_in_failed_state() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);

    let metadata = xpub_only_wallet_metadata();
    let record_id = wallet_record_id(metadata.id.as_ref());
    persist_xpub_wallets(vec![metadata]);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    globals.cloud.set_wallet_files_snapshot(namespace, Vec::new(), false);
    globals.cloud.fail_list_wallet_files("metadata timed out");

    call!(manager.supervisor.start_refresh_detail()).await.unwrap();

    wait_for_test_condition(Duration::from_secs(1), "expected failed retained inventory", || {
        matches!(
            manager.test_inventory(),
            ref configured
                if matches!(configured.detail, CloudBackupDetailState::Failed {
                    retained: Some(_),
                    ..
                })
        )
    })
    .await;

    let configured = manager.test_inventory();

    let CloudBackupDetailState::Failed { retained: Some(retained), .. } = configured.detail else {
        panic!("expected failed inventory with provisional rows");
    };

    let wallet = retained
        .detail
        .up_to_date
        .iter()
        .chain(&retained.detail.needs_sync)
        .find(|wallet| wallet.record_id == record_id)
        .expect("expected provisional wallet row");

    assert_eq!(wallet.sync_status, CloudBackupWalletStatus::RemoteStateUnknown);
}

#[tokio::test(flavor = "current_thread")]
async fn integrity_preserves_unsupported_remote_wallet_backups() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata.clone()]);

    let keychain = Keychain::global();
    let namespace = CloudBackupKeychain::new(keychain.clone()).namespace_id().unwrap().unwrap();
    CloudBackupKeychain::new(keychain.clone())
        .save_passkey_and_namespace(&[1, 2, 3, 4], [9; 32], &namespace)
        .unwrap();
    let master_key =
        cove_cspp::Cspp::new(keychain.clone()).load_master_key_from_store().unwrap().unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        record_id.clone(),
        encrypted_wallet_backup_bytes(&metadata, &master_key, "unsupported-revision", 3).await,
    );
    globals.cloud.set_wallet_files(namespace, vec![wallet_filename_from_record_id(&record_id)]);

    let warning = manager.verify_backup_integrity_impl().await;

    assert!(warning.is_empty());
    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 0);

    let detail = manager.model_snapshot().detail.expect("expected cloud backup detail");
    assert_eq!(detail.needs_sync.len(), 1);
    assert_eq!(detail.needs_sync[0].record_id, record_id);
    assert_eq!(detail.needs_sync[0].sync_status, CloudBackupWalletStatus::UnsupportedVersion);
}

#[tokio::test(flavor = "current_thread")]
async fn refresh_cloud_backup_detail_marks_listed_wallet_unknown_when_master_key_is_missing() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    reset_cloud_backup_test_state(&manager, globals);

    let metadata = xpub_only_wallet_metadata();

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let keychain = Keychain::global();
    CloudBackupKeychain::new(keychain.clone()).save_namespace_id(&namespace).unwrap();
    cove_cspp::Cspp::new(keychain.clone()).save_master_key(&master_key).unwrap();
    manager
        .persist_cloud_backup_state(
            &persisted_enabled_cloud_backup_state(Some(1)),
            "set cloud backup enabled for test",
        )
        .unwrap();
    manager.sync_persisted_state();

    persist_xpub_wallets(vec![metadata.clone()]);

    let record_id = wallet_record_id(metadata.id.as_ref());
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        record_id.clone(),
        encrypted_wallet_backup_bytes(&metadata, &master_key, "rev-1", 1).await,
    );
    globals.cloud.set_wallet_files(namespace, vec![wallet_filename_from_record_id(&record_id)]);

    let cspp = cove_cspp::Cspp::new(keychain.clone());
    cspp.delete_master_key();
    cove_cspp::Cspp::<Keychain>::clear_cached_master_key();

    let Some(CloudBackupDetailResult::SuccessWithAuthority { listed, .. }) =
        manager.refresh_cloud_backup_detail(current_config(&manager).await).await
    else {
        panic!("expected cloud backup detail");
    };
    let detail = listed.detail;

    assert_eq!(detail.needs_sync.len(), 1);
    assert_eq!(detail.needs_sync[0].record_id, record_id);
    assert_eq!(detail.needs_sync[0].sync_status, CloudBackupWalletStatus::RemoteStateUnknown);
}

#[tokio::test(flavor = "current_thread")]
async fn sync_skips_wallets_with_unknown_remote_truth() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);

    let metadata = xpub_only_wallet_metadata();
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    persist_xpub_wallets(vec![metadata]);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    globals
        .cloud
        .set_wallet_files(namespace.clone(), vec![wallet_filename_from_record_id(&record_id)]);
    globals.cloud.set_wallet_backup(namespace, record_id, b"{".to_vec());

    manager.do_sync_unsynced_wallets().await.unwrap();

    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn integrity_refreshes_detail_after_auto_backup_success() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = xpub_only_wallet_metadata();
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    persist_xpub_wallets(vec![metadata]);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    CloudBackupKeychain::global()
        .save_passkey_and_namespace(&[1, 2, 3, 4], [9; 32], &namespace)
        .unwrap();
    globals.cloud.set_reflect_uploaded_wallets_in_listing(true);

    let warning = manager.verify_backup_integrity_impl().await;

    assert!(warning.is_empty());
    let detail = manager.model_snapshot().detail.expect("expected cloud backup detail");
    assert_eq!(detail.up_to_date.len(), 1);
    assert!(detail.needs_sync.is_empty());
    assert_eq!(detail.up_to_date[0].record_id, record_id);
    assert_eq!(detail.up_to_date[0].sync_status, CloudBackupWalletStatus::Confirmed);
    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn integrity_auto_backup_does_not_query_other_backup_namespaces() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata]);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    CloudBackupKeychain::global()
        .save_passkey_and_namespace(&[1, 2, 3, 4], [9; 32], &namespace)
        .unwrap();
    globals.cloud.fail_list_namespaces("offline while listing namespaces");
    let namespace_list_attempts = globals.cloud.list_namespaces_attempt_count();

    let warning = manager.verify_backup_integrity_impl().await;

    assert!(warning.is_empty());
    assert_eq!(globals.cloud.wallet_backup_upload_attempt_count(), 1);
    manager.model_snapshot().detail.expect("expected cloud backup detail");
    assert_eq!(globals.cloud.list_namespaces_attempt_count(), namespace_list_attempts);
    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn integrity_does_not_retry_sync_after_auto_backup_success_when_listing_stays_empty() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata]);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    CloudBackupKeychain::global()
        .save_passkey_and_namespace(&[1, 2, 3, 4], [9; 32], &namespace)
        .unwrap();

    let warning = manager.verify_backup_integrity_impl().await;

    assert!(warning.is_empty());
    assert_eq!(globals.cloud.wallet_backup_upload_attempt_count(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn integrity_refreshes_detail_after_auto_backup_failure() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = xpub_only_wallet_metadata();
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    persist_xpub_wallets(vec![metadata]);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    CloudBackupKeychain::global()
        .save_passkey_and_namespace(&[1, 2, 3, 4], [9; 32], &namespace)
        .unwrap();
    globals.cloud.fail_wallet_backup_upload("offline");

    let warning = manager.verify_backup_integrity_impl().await;

    assert!(warning.contains(&CloudBackupIntegrityIssue::WalletsNotBackedUp));
    let detail = manager.model_snapshot().detail.expect("expected cloud backup detail");
    assert_eq!(detail.needs_sync.len(), 1);
    assert_eq!(detail.needs_sync[0].record_id, record_id);
    assert_eq!(detail.needs_sync[0].sync_status, CloudBackupWalletStatus::Dirty);
}

#[tokio::test(flavor = "current_thread")]
async fn sync_now_offline_uploads_nothing_then_uploads_after_reconnect() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = xpub_only_wallet_metadata();
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    persist_xpub_wallets(vec![metadata]);
    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();

    CONNECTIVITY_MANAGER.set_connection_state(false);
    manager.do_sync_unsynced_wallets().await.unwrap_err();
    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 0);

    CONNECTIVITY_MANAGER.set_connection_state(true);
    manager.do_sync_unsynced_wallets().await.unwrap();

    assert!(globals.cloud.has_wallet_backup(&namespace, &record_id));
    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 1);
    assert_eq!(globals.passkey.create_count(), 0);
    assert_eq!(globals.passkey.authenticate_count(), 0);
    assert_eq!(globals.passkey.discover_count(), 0);
}
