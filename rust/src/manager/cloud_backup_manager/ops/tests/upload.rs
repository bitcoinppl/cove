use super::*;
use crate::manager::cloud_backup_manager::model::CloudBackupSyncState;
use crate::manager::cloud_backup_manager::owner::operation::test_support::operation_id;
use crate::manager::cloud_backup_manager::wallets::prepare_wallet_backup;
use crate::manager::cloud_backup_manager::{CloudBackupDetail, CloudBackupWalletItem};

#[test]
fn persist_xpub_wallets_saves_each_wallet_in_its_own_scope() {
    let _guard = test_lock().lock();
    let globals = test_globals();
    globals.reset();

    let first_wallet = xpub_only_wallet_metadata();
    let mut second_wallet = xpub_only_wallet_metadata();
    second_wallet.wallet_mode = WalletMode::Decoy;

    Database::global()
        .wallets()
        .save_all_wallets(first_wallet.network, first_wallet.wallet_mode, Vec::new())
        .unwrap();
    Database::global()
        .wallets()
        .save_all_wallets(second_wallet.network, second_wallet.wallet_mode, Vec::new())
        .unwrap();

    persist_xpub_wallets(vec![first_wallet.clone(), second_wallet.clone()]);

    assert!(
        Database::global()
            .wallets()
            .get(&first_wallet.id, first_wallet.network, first_wallet.wallet_mode)
            .unwrap()
            .is_some()
    );
    assert!(
        Database::global()
            .wallets()
            .get(&second_wallet.id, second_wallet.network, second_wallet.wallet_mode)
            .unwrap()
            .is_some()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn backup_wallets_uploads_when_cloud_backup_is_enabled() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 3);

    let metadata = xpub_only_wallet_metadata();
    let xpub = sample_xpub(&metadata);
    Keychain::global().save_wallet_xpub(&metadata.id, xpub.parse().unwrap()).unwrap();
    let prepared = prepare_wallet_backup(&metadata, metadata.wallet_mode).await.unwrap();

    backup_wallets_for_test(&manager, &[metadata]).await.unwrap();

    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 1);
    assert_eq!(Database::global().cloud_backup_state.get().unwrap().wallet_count(), Some(4));

    // the verifier may confirm the upload before the row is read here
    let row = Database::global().cloud_blob_sync_states.get(&prepared.record_id).unwrap().unwrap();
    let uploaded_revision = match row.state {
        PersistedCloudBlobState::UploadedPendingConfirmation(state) => state.revision_hash,
        PersistedCloudBlobState::Confirmed(state) => state.revision_hash,
        state => panic!("the wallet's upload is not recorded: {state:?}"),
    };
    assert_eq!(uploaded_revision, prepared.revision_hash);
}

#[tokio::test(flavor = "current_thread")]
async fn backup_wallets_persists_partial_uploads_when_later_wallet_fails() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 3);

    let first_wallet = xpub_only_wallet_metadata();
    let mut second_wallet = WalletMetadata::preview_new();
    second_wallet.wallet_type = WalletType::Hot;
    Keychain::global()
        .save_wallet_xpub(&first_wallet.id, sample_xpub(&first_wallet).parse().unwrap())
        .unwrap();

    let error = backup_wallets_for_test(&manager, &[first_wallet.clone(), second_wallet])
        .await
        .unwrap_err();

    let record_id = wallet_record_id(first_wallet.id.as_ref());
    assert!(error.to_string().contains("has no private key"), "{error}");
    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 1);
    assert_eq!(Database::global().cloud_backup_state.get().unwrap().wallet_count(), Some(4));
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&record_id).unwrap(),
        Some(PersistedCloudBlobSyncState {
            state: PersistedCloudBlobState::UploadedPendingConfirmation(_)
                | PersistedCloudBlobState::Confirmed(_),
            ..
        })
    ));
}

/// Turn Off that starts in the middle of a background batch lets the upload in flight finish,
/// pauses the rest of the batch instead of failing it, and then deletes the backup
#[tokio::test(flavor = "current_thread")]
async fn turn_off_mid_batch_pauses_the_rest_of_the_batch() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let first = xpub_only_wallet_metadata();
    let second = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![first.clone(), second.clone()]);
    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    globals.cloud.set_master_key_backup(namespace.clone(), vec![1, 2, 3]);
    let uploads = globals.cloud.wallet_backup_upload_attempt_count();

    let gate = globals.cloud.gate_next_wallet_upload();
    let batching = manager.clone();
    let batch =
        tokio::spawn(async move { backup_wallets_for_test(&batching, &[first, second]).await });
    gate.wait_until_blocked().await;

    review_turn_off(&manager).await;
    confirm_turn_off(&manager).await;
    wait_for_queued_lane_write(&manager).await;
    gate.release();

    // Turn Off may commit before the next upload reaches the lane, which then drops it as
    // stale rather than paused; both are pauses
    let error = batch.await.unwrap().unwrap_err();
    assert!(matches!(error, CloudBackupError::WritesPaused(_)), "{error:?}");
    assert_eq!(globals.cloud.wallet_backup_upload_attempt_count(), uploads + 1);

    wait_for_test_condition(
        Duration::from_secs(5),
        "the disable finishes after the batch's upload",
        || manager.projected_exclusive_operation().is_none(),
    )
    .await;

    assert!(!globals.cloud.has_namespace(&namespace));
    assert_eq!(
        Database::global().cloud_backup_state.get().unwrap().status(),
        PersistedCloudBackupStatus::Disabled
    );
}

#[tokio::test(flavor = "current_thread")]
async fn backup_new_wallet_marks_verification_required() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 3);

    manager.backup_new_wallet(xpub_only_wallet_metadata());

    supervisor_checkpoint(&manager).await;

    let state = Database::global().cloud_backup_state.get().unwrap();
    assert_eq!(state.status(), PersistedCloudBackupStatus::Unverified);
    assert!(state.last_verification_requested_at().is_some());

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn backup_new_wallet_still_tracks_when_runtime_status_is_error() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 3);

    // the setup's write policy and connectivity change can each start an upload of the new row.
    // Offline, that upload defers before any cloud call, so the row stays Dirty. The wallet is
    // saved first, as a new wallet is, so the upload doesn't drop the row as an orphan's
    CONNECTIVITY_MANAGER.set_connection_state(false);
    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata.clone()]);
    let record_id = wallet_record_id(metadata.id.as_ref());
    let (network, wallet_mode) = (metadata.network, metadata.wallet_mode);
    manager.reconcile_runtime_status(CloudBackupStatus::Error("offline".into()));

    manager.backup_new_wallet(metadata);

    supervisor_checkpoint(&manager).await;

    let state = Database::global().cloud_backup_state.get().unwrap();
    assert_eq!(state.status(), PersistedCloudBackupStatus::Unverified);
    assert!(state.last_verification_requested_at().is_some());
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&record_id).unwrap(),
        Some(PersistedCloudBlobSyncState { state: PersistedCloudBlobState::Dirty(_), .. })
    ));

    // an upload task in flight holds the manager, so releasing it waits for that upload too;
    // otherwise it could reach its offline check after the next test reconnects
    clear_wallet_upload_runtime_for_test_async(&manager).await;
    shut_down_manager_for_restart(manager).await;

    // under cargo test the next test shares this database and reconnects, so a manager that
    // scans it then, such as the process-wide one, must find neither the wallet nor its row
    Database::global().wallets().save_all_wallets(network, wallet_mode, Vec::new()).unwrap();
    Database::global().cloud_blob_sync_states.delete(&record_id).unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn reupload_all_wallets_does_not_create_master_key_for_existing_namespace() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    CloudBackupKeychain::global().save_namespace_id("0123456789abcdef0123456789abcdef").unwrap();

    let manager = init_manager();
    let claim = CloudBackupExclusiveOperationClaim::new(
        CloudBackupExclusiveOperation::RecreateManifest,
        operation_id(1),
    );
    // the recovery check fails before any write reaches the lane, so no operation is begun
    let writes = CloudBackupWriteClient::for_operation(manager.cloud_writes.clone(), claim);
    let error = manager
        .prepare_reupload_all_wallets(writes, permit(PermitIntent::RecreateManifest))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        CloudBackupError::RecoveryRequired(message)
            if message == RECREATE_MANIFEST_RECOVERY_MESSAGE
    ));

    let cspp = cove_cspp::Cspp::new(Keychain::global().clone());
    assert!(cspp.load_master_key_from_store().unwrap().is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn reupload_all_wallets_persists_full_cloud_wallet_count() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata]);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    globals.cloud.set_reflect_uploaded_wallets_in_listing(true);
    globals
        .cloud
        .set_wallet_files(namespace, vec![wallet_filename_from_record_id("cloud-only-record")]);

    run_recreate_manifest(&manager).await;

    assert_eq!(Database::global().cloud_backup_state.get().unwrap().wallet_count(), Some(2));
    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn backup_wallets_does_not_create_master_key_or_upload_when_missing() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let namespace = "0123456789abcdef0123456789abcdef";
    CloudBackupKeychain::global().save_namespace_id(namespace).unwrap();

    let manager = init_manager();
    let mut metadata = WalletMetadata::preview_new();
    metadata.wallet_type = crate::wallet::metadata::WalletType::WatchOnly;

    let error = backup_wallets_for_test(&manager, &[metadata]).await.unwrap_err();

    match error {
        CloudBackupError::RecoveryRequired(message) => {
            assert_eq!(message, "Cloud backup needs verification before wallets can be uploaded");
        }
        error => panic!("expected recovery-required upload error, got {error:?}"),
    }

    let cspp = cove_cspp::Cspp::new(Keychain::global().clone());
    assert!(cspp.load_master_key_from_store().unwrap().is_none());
    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn upload_wallet_if_dirty_does_not_create_master_key_for_existing_namespace() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    reset_cloud_backup_test_state(&manager, globals);

    // backup is on with a namespace but no master key, the state that needs verification
    let namespace = "0123456789abcdef0123456789abcdef";
    CloudBackupKeychain::global().save_namespace_id(namespace).unwrap();
    manager
        .persist_cloud_backup_state(
            &persisted_enabled_cloud_backup_state(Some(1)),
            "set cloud backup enabled for test",
        )
        .unwrap();
    manager.sync_persisted_state();
    supervisor_checkpoint(&manager).await;

    let metadata = xpub_only_wallet_metadata();
    let xpub = sample_xpub(&metadata);
    Keychain::global().save_wallet_xpub(&metadata.id, xpub.parse().unwrap()).unwrap();
    Database::global()
        .wallets()
        .save_all_wallets(metadata.network, metadata.wallet_mode, vec![metadata.clone()])
        .unwrap();

    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    Database::global()
        .cloud_blob_sync_states
        .set(&PersistedCloudBlobSyncState::wallet(
            namespace.into(),
            metadata.id.clone(),
            record_id.clone(),
            PersistedCloudBlobState::Dirty(CloudBlobDirtyState { changed_at: 1 }),
        ))
        .unwrap();

    let error = manager.do_upload_wallet_if_dirty(&metadata.id).await.unwrap_err();

    match error {
        CloudBackupError::RecoveryRequired(message) => {
            assert_eq!(message, "Cloud backup needs verification before wallets can be uploaded");
        }
        error => panic!("expected recovery-required upload error, got {error:?}"),
    }

    let cspp = cove_cspp::Cspp::new(Keychain::global().clone());
    assert!(cspp.load_master_key_from_store().unwrap().is_none());
    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 0);
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&record_id).unwrap(),
        Some(PersistedCloudBlobSyncState {
            state: PersistedCloudBlobState::Failed(CloudBlobFailedState { retryable: false, .. }),
            ..
        })
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn upload_wallet_if_dirty_stays_retryable_when_a_keychain_read_fails() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let metadata = xpub_only_wallet_metadata();
    let xpub = sample_xpub(&metadata);
    Keychain::global().save_wallet_xpub(&metadata.id, xpub.parse().unwrap()).unwrap();
    persist_xpub_wallets(vec![metadata.clone()]);

    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    let xpub_key = format!("{}{}", metadata.id, crate::test_support::WALLET_XPUB_KEY_SUFFIX);

    let unreadable_keys = [
        crate::manager::cloud_backup_manager::keychain::CSPP_NAMESPACE_ID_KEY,
        xpub_key.as_str(),
        "cspp::v1::master_key",
    ];

    for key in unreadable_keys {
        Database::global()
            .cloud_blob_sync_states
            .set(&PersistedCloudBlobSyncState::wallet(
                namespace.clone(),
                metadata.id.clone(),
                record_id.clone(),
                PersistedCloudBlobState::Dirty(CloudBlobDirtyState { changed_at: 1 }),
            ))
            .unwrap();

        globals.keychain.fail_reads_for(key);
        let result = manager.do_upload_wallet_if_dirty(&metadata.id).await;
        globals.keychain.clear_read_failures();

        assert!(result.is_err(), "unreadable {key} still uploaded");
        assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 0, "{key}");
        assert!(
            matches!(
                Database::global().cloud_blob_sync_states.get(&record_id).unwrap(),
                Some(PersistedCloudBlobSyncState {
                    state: PersistedCloudBlobState::Failed(CloudBlobFailedState {
                        retryable: true,
                        ..
                    }),
                    ..
                })
            ),
            "unreadable {key} was recorded as a terminal upload failure"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn wallet_change_is_recorded_while_the_namespace_is_unreadable() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata.clone()]);

    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    let failed = PersistedCloudBlobState::Failed(CloudBlobFailedState {
        revision_hash: None,
        retryable: false,
        issue: None,
        error: "earlier failure".into(),
        failed_at: 1,
    });
    Database::global()
        .cloud_blob_sync_states
        .set(&PersistedCloudBlobSyncState::wallet(
            namespace.clone(),
            metadata.id.clone(),
            record_id.clone(),
            failed,
        ))
        .unwrap();

    globals
        .keychain
        .fail_reads_for(crate::manager::cloud_backup_manager::keychain::CSPP_NAMESPACE_ID_KEY);
    manager.mark_wallet_blob_dirty(metadata.id);
    globals.keychain.clear_read_failures();

    let sync_state = Database::global().cloud_blob_sync_states.get(&record_id).unwrap().unwrap();
    assert_eq!(sync_state.namespace_id, namespace);
    assert!(matches!(sync_state.state, PersistedCloudBlobState::Dirty(_)), "{sync_state:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn deferred_live_wallet_upload_retries_without_restart() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = global_manager();
    clear_wallet_upload_runtime_for_test_async(&manager).await;
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = xpub_only_wallet_metadata();
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    persist_xpub_wallets(vec![metadata.clone()]);
    persist_dirty_blob_state(metadata.id.clone());
    globals.cloud.fail_next_wallet_backup_upload_offline("offline");

    run_wallet_upload_for_test_async(&manager, metadata.id.clone()).await;

    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 0);
    assert_eq!(globals.cloud.wallet_backup_upload_attempt_count(), 1);
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&record_id).unwrap(),
        Some(PersistedCloudBlobSyncState { state: PersistedCloudBlobState::Dirty(_), .. })
    ));

    wait_for_test_condition(
        Duration::from_secs(7),
        "deferred live upload should retry automatically after the backoff",
        || globals.cloud.wallet_backup_upload_attempt_count() >= 2,
    )
    .await;

    wait_for_test_condition(
        Duration::from_secs(1),
        "deferred live upload should eventually reach an uploaded state",
        || {
            matches!(
                Database::global().cloud_blob_sync_states.get(&record_id).unwrap(),
                Some(PersistedCloudBlobSyncState {
                    state: PersistedCloudBlobState::UploadedPendingConfirmation(_)
                        | PersistedCloudBlobState::Confirmed(_),
                    ..
                })
            )
        },
    )
    .await;

    // the wait above is long enough for a failed first retry to upload on the next backoff, so
    // the attempt count is what proves the first retry itself uploaded
    assert_eq!(
        globals.cloud.wallet_backup_upload_attempt_count(),
        2,
        "the first automatic retry should upload the deferred wallet"
    );
    assert!(globals.cloud.uploaded_wallet_backup_count() >= 1);

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn upload_wallet_if_dirty_removes_deleted_wallet_sync_state() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = WalletMetadata::preview_new();
    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    Database::global()
        .cloud_blob_sync_states
        .set(&PersistedCloudBlobSyncState::wallet(
            namespace.clone(),
            metadata.id.clone(),
            record_id.clone(),
            PersistedCloudBlobState::Dirty(CloudBlobDirtyState { changed_at: 1 }),
        ))
        .unwrap();

    manager.do_upload_wallet_if_dirty(&metadata.id).await.unwrap();

    assert!(Database::global().cloud_blob_sync_states.get(&record_id).unwrap().is_none());
    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 0);
    assert_eq!(CloudBackupKeychain::global().namespace_id().unwrap(), Some(namespace));
}

#[tokio::test(flavor = "current_thread")]
async fn upload_wallet_if_dirty_preserves_newer_dirty_state() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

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
            record_id.clone(),
            PersistedCloudBlobState::Dirty(CloudBlobDirtyState { changed_at: 1 }),
        ))
        .unwrap();
    globals.cloud.dirty_wallet_on_next_upload(metadata.id.clone());

    manager.do_upload_wallet_if_dirty(&metadata.id).await.unwrap();

    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 1);
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&record_id).unwrap(),
        Some(PersistedCloudBlobSyncState { state: PersistedCloudBlobState::Dirty(_), .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn upload_wallet_if_dirty_retries_stale_uploading_state() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata.clone()]);
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    persist_uploading_blob_state(metadata.id.clone(), 1);

    manager.do_upload_wallet_if_dirty(&metadata.id).await.unwrap();

    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 1);
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&record_id).unwrap(),
        Some(PersistedCloudBlobSyncState {
            state: PersistedCloudBlobState::UploadedPendingConfirmation(_)
                | PersistedCloudBlobState::Confirmed(_),
            ..
        })
    ));
    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn upload_wallet_if_dirty_recovers_stale_uploading_state_while_offline() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata.clone()]);
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    persist_uploading_blob_state(metadata.id.clone(), 1);
    CONNECTIVITY_MANAGER.set_connection_state(false);

    let error = manager.do_upload_wallet_if_dirty(&metadata.id).await.unwrap_err();

    assert!(matches!(error, CloudBackupError::Deferred(_)));
    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 0);
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&record_id).unwrap(),
        Some(PersistedCloudBlobSyncState { state: PersistedCloudBlobState::Dirty(_), .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn upload_wallet_if_dirty_skips_fresh_uploading_state() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata.clone()]);
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    persist_uploading_blob_state(
        metadata.id.clone(),
        cove_util::time::unix_timestamp_secs_or_zero(),
    );

    manager.do_upload_wallet_if_dirty(&metadata.id).await.unwrap();

    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 0);
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&record_id).unwrap(),
        Some(PersistedCloudBlobSyncState {
            state: PersistedCloudBlobState::Uploading(CloudBlobUploadingState { .. }),
            ..
        })
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn backup_wallets_preserves_newer_dirty_state() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let mut metadata = WalletMetadata::preview_new();
    metadata.wallet_type = WalletType::WatchOnly;
    Database::global()
        .wallets()
        .save_all_wallets(metadata.network, metadata.wallet_mode, vec![metadata.clone()])
        .unwrap();
    globals.cloud.change_wallet_on_next_upload(metadata.id.clone());

    backup_wallets_for_test(&manager, &[metadata.clone()]).await.unwrap();

    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 1);
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&record_id).unwrap(),
        Some(PersistedCloudBlobSyncState { state: PersistedCloudBlobState::Dirty(_), .. })
    ));
}

// the load-time origin repair changes a field of the backup revision, so a wallet whose backup is
// already confirmed must be uploaded again with the repaired origin. A hot wallet whose key is
// missing locally is marked too: the write lane, not this mark, keeps its cloud key
#[tokio::test(flavor = "current_thread")]
async fn repairing_a_wallet_origin_on_load_marks_its_confirmed_backup_dirty() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);
    crate::app::reconcile::test_support::init_noop_updater();

    // offline keeps the dirty mark in place instead of starting an upload
    CONNECTIVITY_MANAGER.set_connection_state(false);

    let database = Database::global();
    database.global_config.set_selected_network(crate::network::Network::Bitcoin).unwrap();
    database.global_config.set_main_mode().unwrap();

    let with_key = load_origin_less_wallet_with_confirmed_backup(true);
    let without_key = load_origin_less_wallet_with_confirmed_backup(false);
    CONNECTIVITY_MANAGER.set_connection_state(true);

    for (loaded_origin, expected_origin, sync_state) in [with_key, without_key] {
        assert_eq!(loaded_origin, expected_origin);
        assert!(
            matches!(
                sync_state,
                Some(PersistedCloudBlobSyncState { state: PersistedCloudBlobState::Dirty(_), .. })
            ),
            "{sync_state:?}"
        );
    }
}

/// Loads a hot wallet whose stored row lacks an origin and whose backup is confirmed, returning
/// the loaded origin, the origin its build derived, and the backup's sync state after the load
fn load_origin_less_wallet_with_confirmed_backup(
    keep_secret: bool,
) -> (Option<String>, Option<String>, Option<PersistedCloudBlobSyncState>) {
    use crate::database::cloud_backup::CloudBlobConfirmedState;
    use crate::wallet::{Wallet, metadata::WalletMetadata};

    let database = Database::global();
    let mnemonic = Mnemonic::parse_normalized(
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
    )
    .unwrap();
    let wallet = Wallet::try_new_persisted_from_mnemonic_segwit(
        WalletMetadata::preview_new(),
        mnemonic.clone(),
        None,
    )
    .unwrap();
    let id = wallet.id.clone();
    let expected_origin = wallet.metadata.origin.clone();
    assert!(expected_origin.is_some(), "a mnemonic wallet build derives an origin");

    if keep_secret {
        Keychain::global()
            .save_wallet_secret(&id, cove_device::keychain::WalletSecret::Mnemonic(mnemonic))
            .unwrap();
    } else {
        Keychain::global().delete_wallet_secret(&id);
    }

    let mut origin_less = wallet.metadata.clone();
    origin_less.origin = None;
    database.wallets.save_new_wallet_metadata(origin_less).unwrap();
    drop(wallet);

    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let record_id = wallet_record_id(id.as_ref());
    let confirmed = PersistedCloudBlobSyncState::wallet(
        namespace_id,
        id.clone(),
        record_id.clone(),
        PersistedCloudBlobState::Confirmed(CloudBlobConfirmedState {
            revision_hash: "uploaded-without-origin".into(),
            confirmed_at: 1,
        }),
    );
    database.cloud_blob_sync_states.set(&confirmed).unwrap();

    let loaded = Wallet::load_for_test(id.clone());
    let loaded_origin = loaded.as_ref().ok().and_then(|wallet| wallet.metadata.origin.clone());
    let sync_state = database.cloud_blob_sync_states.get(&record_id).unwrap();

    drop(loaded);
    crate::wallet::test_support::remove_wallet(&id);

    (loaded_origin, expected_origin, sync_state)
}

// an address-type switch interrupted before its metadata commit is healed on the next load, and
// the healed address type and origin must reach a backup that was already confirmed. A hot
// wallet whose key is missing locally is marked too: the write lane, not this mark, keeps its
// cloud key
#[tokio::test(flavor = "current_thread")]
async fn healing_an_interrupted_wrapped_segwit_switch_marks_its_confirmed_backup_dirty() {
    use crate::wallet::WalletAddressType;

    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);
    crate::app::reconcile::test_support::init_noop_updater();

    // offline keeps the dirty mark in place instead of starting an upload
    CONNECTIVITY_MANAGER.set_connection_state(false);

    let database = Database::global();
    database.global_config.set_selected_network(crate::network::Network::Bitcoin).unwrap();
    database.global_config.set_main_mode().unwrap();

    let with_key = heal_interrupted_wrapped_segwit_switch_with_confirmed_backup(true);
    let without_key = heal_interrupted_wrapped_segwit_switch_with_confirmed_backup(false);
    CONNECTIVITY_MANAGER.set_connection_state(true);

    for (stored, sync_state) in [with_key, without_key] {
        assert_eq!(stored.address_type, WalletAddressType::WrappedSegwit);
        assert_eq!(stored.origin.as_deref(), Some("sh(wpkh([73c5da0a/49'/0'/0']))"));
        assert!(
            matches!(
                sync_state,
                Some(PersistedCloudBlobSyncState { state: PersistedCloudBlobState::Dirty(_), .. })
            ),
            "{sync_state:?}"
        );
    }
}

/// Leaves a native segwit wallet with a confirmed backup mid-switch to wrapped segwit, then loads
/// it, returning the healed row and the backup's sync state after the load
fn heal_interrupted_wrapped_segwit_switch_with_confirmed_backup(
    keep_secret: bool,
) -> (crate::wallet::metadata::WalletMetadata, Option<PersistedCloudBlobSyncState>) {
    use crate::database::cloud_backup::CloudBlobConfirmedState;
    use crate::wallet::{Wallet, WalletAddressType, metadata::WalletMetadata};

    let database = Database::global();
    let mnemonic = Mnemonic::parse_normalized(
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
    )
    .unwrap();
    let mut wallet = Wallet::try_new_persisted_from_mnemonic_segwit(
        WalletMetadata::preview_new(),
        mnemonic.clone(),
        None,
    )
    .unwrap();
    let id = wallet.id.clone();
    Keychain::global()
        .save_wallet_secret(&id, cove_device::keychain::WalletSecret::Mnemonic(mnemonic))
        .unwrap();
    database.wallets.save_new_wallet_metadata(wallet.metadata.clone()).unwrap();

    // publishing the replacement store without the metadata commit is what an interruption leaves
    wallet.switch_private_wallet_to_new_address_type(WalletAddressType::WrappedSegwit).unwrap();
    drop(wallet);

    if !keep_secret {
        Keychain::global().delete_wallet_secret(&id);
    }

    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let record_id = wallet_record_id(id.as_ref());
    let confirmed = PersistedCloudBlobSyncState::wallet(
        namespace_id,
        id.clone(),
        record_id.clone(),
        PersistedCloudBlobState::Confirmed(CloudBlobConfirmedState {
            revision_hash: "uploaded-as-native-segwit".into(),
            confirmed_at: 1,
        }),
    );
    database.cloud_blob_sync_states.set(&confirmed).unwrap();

    let loaded = Wallet::load_for_test(id.clone()).map(|_| ()).map_err(|e| e.to_string());
    let stored = database
        .wallets
        .get(&id, crate::network::Network::Bitcoin, crate::wallet::metadata::WalletMode::Main)
        .unwrap();
    let sync_state = database.cloud_blob_sync_states.get(&record_id).unwrap();

    crate::wallet::test_support::remove_wallet(&id);

    loaded.expect("the wallet reloads from the replacement store");
    (stored.expect("the wallet row exists"), sync_state)
}

/// A Turn Off in progress pauses ordinary uploads: the dirty wallet stays Dirty with no retry
/// timer, and once the pause ends the lane's wake uploads it, with the change made meanwhile
#[tokio::test(flavor = "current_thread")]
async fn paused_upload_stays_dirty_and_the_lane_wake_uploads_it_once() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = xpub_only_wallet_metadata();
    let record_id = wallet_record_id(metadata.id.as_ref());
    persist_xpub_wallets(vec![metadata.clone()]);
    persist_dirty_blob_state(metadata.id.clone());
    let attempts_before = globals.cloud.wallet_backup_upload_attempt_count();

    // a Turn Off holds the configured body, so the lane pauses ordinary writes behind it
    let (claim, _writes) =
        begin_operation_writes_for_test(&manager, CloudBackupExclusiveOperation::Disable).await;
    call!(manager.supervisor.run_wallet_upload_inline_for_test(metadata.id.clone())).await.unwrap();
    mutate_wallet_and_persist_dirty(metadata.id.clone());

    let blob_state = || Database::global().cloud_blob_sync_states.get(&record_id).unwrap();
    assert_eq!(globals.cloud.wallet_backup_upload_attempt_count(), attempts_before);
    assert!(matches!(
        blob_state(),
        Some(PersistedCloudBlobSyncState { state: PersistedCloudBlobState::Dirty(_), .. })
    ));
    assert_eq!(
        call!(manager.supervisor.wallet_upload_retry_count_for_test(metadata.id.clone()))
            .await
            .unwrap(),
        0,
        "a pause arms no retry timer"
    );

    finish_operation_for_test(&manager, claim).await;

    wait_for_test_condition(
        Duration::from_secs(5),
        "the lane wakes the scheduler once ordinary writes run again",
        || {
            matches!(
                blob_state(),
                Some(PersistedCloudBlobSyncState {
                    state: PersistedCloudBlobState::UploadedPendingConfirmation(_)
                        | PersistedCloudBlobState::Confirmed(_),
                    ..
                })
            )
        },
    )
    .await;

    // the paused attempt and the change made meanwhile coalesce into one remote upload
    assert_eq!(globals.cloud.wallet_backup_upload_attempt_count(), attempts_before + 1);
    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

/// A sync whose upload meets a pause ends idle, not failed: pausing is not failing, and the
/// wallet it didn't reach stays unsynced for the next sync
#[tokio::test(flavor = "current_thread")]
async fn sync_paused_by_a_turn_off_ends_idle_not_failed() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata.clone()]);
    let attempts_before = globals.cloud.wallet_backup_upload_attempt_count();

    // the sync was admitted before the Turn Off; its upload reaches the lane after the Turn Off
    // holds the configured body, so the lane answers paused
    let (claim, _writes) =
        begin_operation_writes_for_test(&manager, CloudBackupExclusiveOperation::Disable).await;
    call!(manager.supervisor.start_sync_operation()).await.unwrap();

    let sync_state = || manager.state.read().configured_state().map(|configured| configured.sync);
    wait_for_test_condition(Duration::from_secs(5), "the sync request ends", || {
        sync_state() != Some(CloudBackupSyncState::Syncing)
    })
    .await;

    assert_eq!(sync_state(), Some(CloudBackupSyncState::Idle));
    assert_eq!(globals.cloud.wallet_backup_upload_attempt_count(), attempts_before);

    finish_operation_for_test(&manager, claim).await;
    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

/// A paused or deferred upload puts back only the row it wrote. A reset waits for the write lane,
/// not for the upload's code after the lane answers, so a reset's removal or a newer upload's
/// row can land first, and it wins over the upload's late Dirty write
#[tokio::test(flavor = "current_thread")]
async fn a_late_dirty_write_keeps_a_removed_or_newer_row() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = xpub_only_wallet_metadata();
    let record_id = wallet_record_id(metadata.id.as_ref());
    persist_dirty_blob_state(metadata.id);

    let table = &Database::global().cloud_blob_sync_states;
    let dirty = table.get(&record_id).unwrap().unwrap();
    let uploading = |revision_hash: &str, started_at| {
        dirty.with_state(PersistedCloudBlobState::Uploading(CloudBlobUploadingState {
            revision_hash: revision_hash.into(),
            started_at,
        }))
    };

    let paused_upload = uploading("old", 1);
    table.set(&paused_upload).unwrap();

    // a reset removed the row while the upload waited on the lane
    table.delete(&record_id).unwrap();
    assert!(!manager.mark_blob_dirty_if_current(&paused_upload).unwrap());
    assert_eq!(table.get(&record_id).unwrap(), None);

    // a newer upload for the same wallet wrote its own row
    let newer_upload = uploading("new", 2);
    table.set(&newer_upload).unwrap();
    assert!(!manager.mark_blob_dirty_if_current(&paused_upload).unwrap());
    assert_eq!(table.get(&record_id).unwrap(), Some(newer_upload.clone()));

    // the newer upload's own row still goes back to Dirty
    assert!(manager.mark_blob_dirty_if_current(&newer_upload).unwrap());
    assert!(matches!(
        table.get(&record_id).unwrap(),
        Some(PersistedCloudBlobSyncState { state: PersistedCloudBlobState::Dirty(_), .. })
    ));
}

/// The status each wallet the detail lists as needing a sync shows, by record id
fn needs_sync_statuses(manager: &RustCloudBackupManager) -> Vec<(String, CloudBackupWalletStatus)> {
    let detail = manager.model_snapshot().detail.expect("expected a loaded detail");

    detail.needs_sync.into_iter().map(|wallet| (wallet.record_id, wallet.sync_status)).collect()
}

fn needs_sync_wallet(
    record_id: &str,
    sync_status: CloudBackupWalletStatus,
) -> CloudBackupWalletItem {
    CloudBackupWalletItem {
        name: record_id.into(),
        network: None,
        wallet_mode: None,
        wallet_type: None,
        fingerprint: None,
        label_count: None,
        backup_updated_at: None,
        sync_status,
        restore_failure: None,
        record_id: record_id.into(),
    }
}

// a failed upload's persisted state reaches the detail without a refresh, and a refresh that read
// an upload before it failed doesn't show it as running again, while a retry that started since
// keeps its own status
#[tokio::test(flavor = "current_thread")]
async fn failed_uploads_show_on_the_detail_without_a_refresh() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 2);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let failed_wallet = xpub_only_wallet_metadata();
    let retried_wallet = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![failed_wallet.clone(), retried_wallet.clone()]);

    let failed_record = wallet_record_id(failed_wallet.id.as_ref());
    let retried_record = wallet_record_id(retried_wallet.id.as_ref());
    let uploading = |wallet: &WalletMetadata, record_id: &str| {
        PersistedCloudBlobSyncState::wallet(
            namespace.clone(),
            wallet.id.clone(),
            record_id.to_string(),
            PersistedCloudBlobState::Uploading(CloudBlobUploadingState {
                revision_hash: "attempt".into(),
                started_at: cove_util::time::unix_timestamp_secs_or_zero(),
            }),
        )
    };
    let failed_uploading = uploading(&failed_wallet, &failed_record);
    let retried_uploading = uploading(&retried_wallet, &retried_record);
    let table = &Database::global().cloud_blob_sync_states;
    table.set(&failed_uploading).unwrap();
    table.set(&retried_uploading).unwrap();

    // the refresh read both uploads running; one failed before it landed, and the other failed
    // and is uploading again on a retry
    manager
        .mark_blob_failed_if_current(&failed_uploading, None, false, None, "quota".into())
        .unwrap();
    let stale_detail = CloudBackupDetail {
        last_sync: None,
        up_to_date: Vec::new(),
        needs_sync: vec![
            needs_sync_wallet(&failed_record, CloudBackupWalletStatus::Uploading),
            needs_sync_wallet(&retried_record, CloudBackupWalletStatus::Uploading),
        ],
    };
    manager.apply_detail_outcome(
        manager.inventory_scope(),
        CloudBackupDetailOutcome::RefreshedWithAuthority {
            listed: crate::manager::cloud_backup_manager::CloudBackupListedDetail {
                detail: stale_detail,
                cloud_only_record_ids: Default::default(),
                own_secrets: Default::default(),
            },
            authority: CloudBackupInventoryAuthority::ProviderConfirmed,
        },
    );

    assert_eq!(
        needs_sync_statuses(&manager),
        vec![
            (failed_record.clone(), CloudBackupWalletStatus::Failed),
            (retried_record.clone(), CloudBackupWalletStatus::Uploading),
        ]
    );

    // the retry fails too, with the detail open and no refresh running
    manager
        .mark_blob_failed_if_current(&retried_uploading, None, false, None, "quota".into())
        .unwrap();

    assert!(
        needs_sync_statuses(&manager)
            .iter()
            .all(|(_, status)| *status == CloudBackupWalletStatus::Failed),
        "both failures should show on the detail"
    );

    // a late notice from an older write shows the row as it is now, not as that write left it
    let finished = PersistedCloudBlobSyncState::wallet(
        namespace.clone(),
        failed_wallet.id.clone(),
        failed_record.clone(),
        PersistedCloudBlobState::UploadedPendingConfirmation(
            CloudBlobUploadedPendingConfirmationState {
                revision_hash: "attempt".into(),
                uploaded_at: 1,
                attempt_count: 0,
                last_checked_at: None,
            },
        ),
    );
    manager.show_upload_state(&finished);

    assert_eq!(needs_sync_statuses(&manager)[0].1, CloudBackupWalletStatus::Failed);

    // a later retry succeeds, so the row leaves Failed without a refresh
    let retry = uploading(&failed_wallet, &failed_record);
    table.set(&retry).unwrap();
    let uploaded = manager
        .mark_blob_uploaded_pending_confirmation_if_current(&retry, &namespace, "retry".into(), 1)
        .unwrap();

    assert!(uploaded);
    assert_eq!(
        needs_sync_statuses(&manager),
        vec![
            (failed_record, CloudBackupWalletStatus::UploadedPendingConfirmation),
            (retried_record, CloudBackupWalletStatus::Failed),
        ]
    );
}

// a confirmation that lands while the open detail still shows Failed moves the row to Up to Date
// without a refresh — including when show_upload_state re-reads Confirmed after a race with the
// verifier (#1192)
#[tokio::test(flavor = "current_thread")]
async fn confirmed_uploads_leave_needs_sync_on_the_detail_without_a_refresh() {
    use crate::database::cloud_backup::CloudBlobConfirmedState;

    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 2);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let wallet = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![wallet.clone()]);
    let record_id = wallet_record_id(wallet.id.as_ref());

    let uploading = PersistedCloudBlobSyncState::wallet(
        namespace.clone(),
        wallet.id.clone(),
        record_id.clone(),
        PersistedCloudBlobState::Uploading(CloudBlobUploadingState {
            revision_hash: "attempt".into(),
            started_at: cove_util::time::unix_timestamp_secs_or_zero(),
        }),
    );
    Database::global().cloud_blob_sync_states.set(&uploading).unwrap();

    manager.mark_blob_failed_if_current(&uploading, None, true, None, "offline".into()).unwrap();

    manager.apply_detail_outcome(
        manager.inventory_scope(),
        CloudBackupDetailOutcome::RefreshedWithAuthority {
            listed: crate::manager::cloud_backup_manager::CloudBackupListedDetail {
                detail: CloudBackupDetail {
                    last_sync: None,
                    up_to_date: Vec::new(),
                    needs_sync: vec![needs_sync_wallet(
                        &record_id,
                        CloudBackupWalletStatus::Failed,
                    )],
                },
                cloud_only_record_ids: Default::default(),
                own_secrets: Default::default(),
            },
            authority: CloudBackupInventoryAuthority::ProviderConfirmed,
        },
    );

    assert_eq!(
        needs_sync_statuses(&manager),
        vec![(record_id.clone(), CloudBackupWalletStatus::Failed)]
    );

    // the verifier confirms before (or instead of) an upload notice; the detail must catch up
    let confirmed = PersistedCloudBlobSyncState::wallet(
        namespace,
        wallet.id.clone(),
        record_id.clone(),
        PersistedCloudBlobState::Confirmed(CloudBlobConfirmedState {
            revision_hash: "landed".into(),
            confirmed_at: 1,
        }),
    );
    Database::global().cloud_blob_sync_states.set(&confirmed).unwrap();
    manager.show_upload_state(&confirmed);

    assert!(
        needs_sync_statuses(&manager).is_empty(),
        "confirmation must clear the Failed row from Needs Sync"
    );
    let detail = manager.model_snapshot().detail.expect("expected a loaded detail");
    assert_eq!(
        detail
            .up_to_date
            .into_iter()
            .map(|wallet| (wallet.record_id, wallet.sync_status))
            .collect::<Vec<_>>(),
        vec![(record_id, CloudBackupWalletStatus::Confirmed)]
    );
}
