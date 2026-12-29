use super::*;
use crate::manager::cloud_backup_manager::CloudBackupFailureReason;
use crate::manager::cloud_backup_manager::wallets::DownloadedWalletBackup;
use crate::manager::cloud_backup_manager::{
    CLOUD_BACKUP_COMPATIBILITY_MESSAGE, CLOUD_BACKUP_LABELS_WARNING_MESSAGE,
    GENERIC_CLOUD_BACKUP_ERROR_MESSAGE,
};
use crate::test_support::{LoadedHostDeadline, loaded_host_wait, raw_wallet_keychain_entries};
use crate::wallet_identity::{BackupRecoveryMaterial, CoveringWallet, CoveringWallets};
use cove_tokio::FutureTimeoutExt as _;

/// Restores `wallet` in a session that queues no uploads, so the restore's own writes are all
/// the test sees
fn restore_without_upload_queue(
    wallet: &DownloadedWalletBackup,
) -> Result<WalletRestoreOutcome, CloudBackupError> {
    WalletRestoreSession::new(crate::wallet_identity::LocalWalletIdentities::default(), |_| {})
        .restore(wallet)
}

#[tokio::test(flavor = "current_thread")]
async fn restore_downloaded_wallet_does_not_reupload_wallet_or_mutate_backup_counts() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 5);

    let metadata = xpub_only_wallet_metadata();
    let wallet = DownloadedWalletBackup {
        location: cove_cspp::backup_data::WalletRecordLocation::Canonical,
        metadata: metadata.clone(),
        entry: WalletEntry {
            wallet_id: metadata.id.to_string(),
            secret: WalletSecret::WatchOnly,
            metadata: serde_json::to_value(&metadata).unwrap(),
            descriptors: None,
            xpub: Some(sample_xpub(&metadata)),
            wallet_mode: CloudWalletMode::Main,
            labels_zstd_jsonl: None,
            labels_count: 0,
            labels_hash: None,
            labels_uncompressed_size: None,
            content_revision_hash: "test-content-hash".to_string(),
            updated_at: 42,
        },
    };

    restore_without_upload_queue(&wallet).unwrap();

    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 0);
    assert_eq!(Database::global().cloud_backup_state.get().unwrap().wallet_count(), Some(5));
    assert!(Database::global().cloud_blob_sync_states.list().unwrap().is_empty());
    assert!(
        Database::global()
            .wallets()
            .get(&metadata.id, metadata.network, WalletMode::Main)
            .unwrap()
            .is_some()
    );

    // a watch-only backup must never restore as spendable secret material
    assert!(Keychain::global().get_wallet_secret(&metadata.id).unwrap().is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn restore_downloaded_wallet_restores_labels_without_marking_cloud_backup_dirty() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 5);

    let locked_output_ref = "d97bf8892657980426c879e4ab2001f09342f1ab61cfa602741a7715a3d60290:0";
    let labels_jsonl = format!(
        "{}\n{{\"type\":\"output\",\"ref\":\"{locked_output_ref}\",\"spendable\":false}}",
        sample_labels_jsonl()
    );
    let metadata = xpub_only_wallet_metadata();
    let wallet = DownloadedWalletBackup {
        location: cove_cspp::backup_data::WalletRecordLocation::Canonical,
        metadata: metadata.clone(),
        entry: wallet_entry_with_labels(&metadata, Some(&labels_jsonl)),
    };

    let outcome = restore_without_upload_queue(&wallet).unwrap();

    let WalletRestoreOutcome::Restored { labels_warning, .. } = outcome else {
        panic!("expected restored wallet");
    };

    assert!(labels_warning.is_none());
    assert_eq!(globals.cloud.uploaded_wallet_backup_count(), 0);
    assert_eq!(Database::global().cloud_backup_state.get().unwrap().wallet_count(), Some(5));
    assert!(Database::global().cloud_blob_sync_states.list().unwrap().is_empty());

    let exported = LabelManager::try_new(metadata.id.clone()).unwrap().export().await.unwrap();
    assert!(exported.contains("\"label\":\"last txn received\""));
    assert!(exported.contains(&format!("\"ref\":\"{locked_output_ref}\"")));
    assert!(exported.contains("\"spendable\":false"));
}

#[tokio::test(flavor = "current_thread")]
async fn restore_from_local_master_key_propagates_store_read_errors() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let store = Arc::new(MockStore::default());
    let store_handle = MockStoreHandle(store.clone());
    let cspp = cove_cspp::Cspp::new(store_handle);
    let expected = cove_cspp::master_key::MasterKey::generate();
    cspp.save_master_key(&expected).unwrap();
    let key_to_corrupt =
        store.entries.lock().keys().next().cloned().expect("saved master key entry");
    store.entries.lock().insert(key_to_corrupt, "not-a-valid-master-key".into());

    let error =
        match try_restore_from_local_master_key(&CloudStorage::global_explicit_client(), &cspp)
            .await
        {
            Ok(_) => panic!("expected local master key read failure"),
            Err(error) => error,
        };

    assert!(matches!(
        error,
        CloudBackupError::Internal(message)
            if message.starts_with("loading master key from store:")
    ));
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_counts_unsupported_wallet_versions_as_failures() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &[7; 32], &[9; 32]).unwrap();
    globals
        .cloud
        .set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted_master).unwrap());
    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(&master_key).unwrap();

    let supported_wallet = xpub_only_wallet_metadata();
    let unsupported_wallet = xpub_only_wallet_metadata();
    Keychain::global()
        .save_wallet_xpub(&supported_wallet.id, sample_xpub(&supported_wallet).parse().unwrap())
        .unwrap();
    Keychain::global()
        .save_wallet_xpub(&unsupported_wallet.id, sample_xpub(&unsupported_wallet).parse().unwrap())
        .unwrap();

    let supported_record_id =
        cove_cspp::backup_data::wallet_record_id(supported_wallet.id.as_ref());
    let unsupported_record_id =
        cove_cspp::backup_data::wallet_record_id(unsupported_wallet.id.as_ref());
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        supported_record_id.clone(),
        encrypted_remote_wallet_backup_bytes(
            &supported_wallet,
            &master_key,
            "supported-revision",
            2,
        )
        .await,
    );
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        unsupported_record_id.clone(),
        encrypted_remote_wallet_backup_bytes(
            &unsupported_wallet,
            &master_key,
            "unsupported-revision",
            3,
        )
        .await,
    );
    globals.cloud.set_wallet_files(
        namespace,
        vec![
            wallet_filename_from_record_id(&supported_record_id),
            wallet_filename_from_record_id(&unsupported_record_id),
        ],
    );

    let operation = new_restore_operation_for_test(&manager).await;
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();
    assert_eq!(report.wallets_restored, 1);
    assert_eq!(report.wallets_failed, 1);
    assert_eq!(report.failed_wallet_errors.len(), 1);
    assert_eq!(report.failed_wallet_errors[0], CLOUD_BACKUP_COMPATIBILITY_MESSAGE);
    assert_eq!(Database::global().cloud_backup_state.get().unwrap().wallet_count(), Some(1));
    assert!(
        Database::global()
            .wallets()
            .get(&supported_wallet.id, supported_wallet.network, supported_wallet.wallet_mode,)
            .unwrap()
            .is_some()
    );
    assert!(
            Database::global()
                .wallets()
                .get(
                    &unsupported_wallet.id,
                    unsupported_wallet.network,
                    unsupported_wallet.wallet_mode,
                )
                .unwrap()
                .is_none()
        );
}

/// A passkey that opens neither listed backup, then has no credential for the second, leaves
/// Restore to the local master key, which opens the device's own backup
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_falls_back_to_the_local_master_key_when_no_credential_opens_a_backup() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    for salt in [[3; 32], [4; 32]] {
        let remote_master_key = cove_cspp::master_key::MasterKey::generate();
        let encrypted =
            cove_cspp::master_key_crypto::encrypt_master_key(&remote_master_key, &[7; 32], &salt)
                .unwrap();
        globals.cloud.set_master_key_backup(
            remote_master_key.namespace_id(),
            serde_json::to_vec(&encrypted).unwrap(),
        );
    }

    let local_master_key = cove_cspp::master_key::MasterKey::generate();
    let local_namespace = local_master_key.namespace_id();
    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(&local_master_key).unwrap();

    let wallet = xpub_only_wallet_metadata();
    Keychain::global().save_wallet_xpub(&wallet.id, sample_xpub(&wallet).parse().unwrap()).unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(wallet.id.as_ref());
    globals.cloud.set_wallet_backup(
        local_namespace.clone(),
        record_id.clone(),
        encrypted_remote_wallet_backup_bytes(&wallet, &local_master_key, "local-revision", 2).await,
    );
    globals.cloud.set_wallet_files(
        local_namespace.clone(),
        vec![wallet_filename_from_record_id(&record_id)],
    );

    // the discovered passkey opens the first backup it tries, and has no credential for the other
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: vec![1; 32],
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Err(PasskeyError::NoCredentialFound));

    let operation = new_restore_operation_for_test(&manager).await;
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();

    assert_eq!(globals.passkey.authenticate_count(), 1, "the second backup was tried");
    assert_eq!(report.wallets_restored, 1);
    assert_eq!(CloudBackupKeychain::global().namespace_id().unwrap(), Some(local_namespace));
}

// decrypted backup content that cloud restore rejects must reach restore logs and errors only
// as a failure kind or serde's category and position, since the parsers' own text quotes the
// rejected value
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_keeps_malformed_decrypted_values_out_of_logs() {
    use cove_cspp::backup_data::remote_payload::RemotePayloadMetadata;

    use crate::manager::cloud_backup_manager::wallets::{WalletBackupLookup, WalletBackupReader};
    use crate::test_support::log_capture::LogCapture;

    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &[7; 32], &[9; 32]).unwrap();
    globals
        .cloud
        .set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted_master).unwrap());
    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(&master_key).unwrap();

    let metadata_marker = "private-user-text-in-wallet-metadata";
    let entry_marker = "private-user-text-in-wallet-entry";
    let wallet_id_marker = "private-user-text-in-wallet-id";
    let wallet_name_marker = "private-user-text-in-wallet-name";
    let metadata_id_marker = "private-user-text-in-metadata-id";
    let label_marker = "private-user-text-in-wallet-label";
    let envelope_marker = "private-text-in-backup-envelope";
    let markers = [
        metadata_marker,
        entry_marker,
        wallet_id_marker,
        wallet_name_marker,
        metadata_id_marker,
        label_marker,
        envelope_marker,
    ];

    let mut record_ids = Vec::new();
    let mut upload = |metadata: &WalletMetadata, entry: serde_json::Value| {
        let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
        let remote_metadata = RemotePayloadMetadata {
            wallet_id: Some(metadata.id.to_string()),
            ..RemotePayloadMetadata::default()
        };

        globals.cloud.set_wallet_backup(
            namespace.clone(),
            record_id.clone(),
            encrypted_wallet_backup_bytes_for_json(&entry, &master_key, remote_metadata),
        );
        record_ids.push(record_id.clone());

        record_id
    };

    // the wallet restores, so the restore itself is known to have run, but one of its labels
    // has a type no label can have
    let good_wallet = xpub_only_wallet_metadata();
    let labels = format!(r#"{{"type":"{label_marker}","ref":"x","label":"y"}}"#);
    let entry = wallet_entry_with_labels(&good_wallet, Some(&labels));
    upload(&good_wallet, serde_json::to_value(entry).unwrap());

    // the wallet entry parses, but its metadata has a network no wallet can have
    let wallet = xpub_only_wallet_metadata();
    let mut entry = serde_json::to_value(wallet_entry_with_labels(&wallet, None)).unwrap();
    entry["metadata"]["network"] = serde_json::Value::from(metadata_marker);
    let bad_metadata_record_id = upload(&wallet, entry);

    // the decrypted wallet entry itself fails to parse
    let wallet = xpub_only_wallet_metadata();
    let mut entry = serde_json::to_value(wallet_entry_with_labels(&wallet, None)).unwrap();
    entry["wallet_mode"] = serde_json::Value::from(entry_marker);
    let bad_entry_record_id = upload(&wallet, entry);

    // the decrypted wallet id differs from the one the envelope names
    let wallet = xpub_only_wallet_metadata();
    let mut entry = serde_json::to_value(wallet_entry_with_labels(&wallet, None)).unwrap();
    entry["wallet_id"] = serde_json::Value::from(wallet_id_marker);
    let wallet_id_record_id = upload(&wallet, entry);

    // the envelope agrees with the entry, but the nested metadata names another wallet
    let wallet = xpub_only_wallet_metadata();
    let mut entry = serde_json::to_value(wallet_entry_with_labels(&wallet, None)).unwrap();
    entry["metadata"]["id"] = serde_json::Value::from(metadata_id_marker);
    let mismatched_metadata_id = upload(&wallet, entry);

    // without a fingerprint this invalid xpub cannot be skipped as a duplicate
    let mut wallet = xpub_only_wallet_metadata();
    wallet.master_fingerprint = None;
    let mut entry = serde_json::to_value(wallet_entry_with_labels(&wallet, None)).unwrap();
    entry["metadata"]["name"] = serde_json::Value::from(wallet_name_marker);
    entry["xpub"] = serde_json::Value::from("not-an-xpub");
    upload(&wallet, entry);

    // the encrypted envelope around the backup fails to parse
    let envelope_record_id = cove_cspp::backup_data::wallet_record_id("malformed-envelope");
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        envelope_record_id.clone(),
        serde_json::to_vec(&serde_json::json!({ "version": envelope_marker })).unwrap(),
    );
    record_ids.push(envelope_record_id.clone());

    globals.cloud.set_wallet_files(
        namespace.clone(),
        record_ids.iter().map(String::as_str).map(wallet_filename_from_record_id).collect(),
    );

    let operation = new_restore_operation_for_test(&manager).await;
    let capture = LogCapture::start();
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();
    let logs = capture.text();

    let reader = WalletBackupReader::with_critical_key(
        CloudStorage::global_explicit_client(),
        namespace,
        zeroize::Zeroizing::new(master_key.critical_data_key()),
    );
    let mut errors = Vec::new();
    let malformed_record_ids = [
        &bad_metadata_record_id,
        &bad_entry_record_id,
        &wallet_id_record_id,
        &mismatched_metadata_id,
        &envelope_record_id,
    ];
    for record_id in malformed_record_ids {
        match reader.lookup(record_id).await {
            Ok(WalletBackupLookup::Found(_)) => panic!("malformed wallet backup was read"),
            Ok(_) => panic!("malformed wallet backup was not found"),
            Err(error) => errors.push(error),
        }
    }

    // failure messages never print the logs or errors, which would carry the markers
    for marker in markers {
        assert!(!logs.contains(marker), "restore logs quote decrypted backup content");
        assert!(
            report.failed_wallet_errors.iter().all(|error| !error.contains(marker)),
            "restore report quotes decrypted backup content"
        );

        for error in &errors {
            assert!(!error.to_string().contains(marker), "error text quotes backup content");
            assert!(!format!("{error:?}").contains(marker), "error debug quotes backup content");
        }
    }

    assert_eq!(report.wallets_restored, 1);
    assert_eq!(report.wallets_failed, 6);
    assert_eq!(logs.matches("Failed to download wallet backup").count(), 5, "download logs");
    assert!(logs.contains("wallet metadata does not match the backup identity"));
    assert_eq!(logs.matches("Failed to restore wallet backup").count(), 1, "restore logs");
    assert!(logs.contains("parse wallet metadata: data error"), "metadata cause missing");
    assert!(
        logs.contains("deserialization failed: data error at line 1 column"),
        "wallet entry cause missing"
    );
    assert!(logs.contains("remote payload wallet_id mismatch"), "wallet id cause missing");
    assert!(logs.contains("deserialize wallet: data error"), "envelope cause missing");
    assert!(logs.contains("failed to parse xpub"), "xpub cause missing");
    assert!(logs.contains("Failed to restore labels for restored wallet"), "label warning missing");
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_queues_reupload_when_cloud_upload_confirmation_lags() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &[7; 32], &[9; 32]).unwrap();
    globals
        .cloud
        .set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted_master).unwrap());
    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(&master_key).unwrap();

    let wallet = xpub_only_wallet_metadata();
    Keychain::global().save_wallet_xpub(&wallet.id, sample_xpub(&wallet).parse().unwrap()).unwrap();

    let record_id = wallet_record_id(wallet.id.as_ref());
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        record_id.clone(),
        encrypted_remote_wallet_backup_bytes(&wallet, &master_key, "restored-revision", 1).await,
    );
    globals.cloud.set_wallet_files(namespace, vec![wallet_filename_from_record_id(&record_id)]);
    globals.cloud.set_uploaded_wallets_pending_confirmation(true);

    let operation = new_restore_operation_for_test(&manager).await;
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();

    assert_eq!(report.wallets_restored, 1);
    assert_eq!(
        Database::global().cloud_backup_state.get().unwrap().status(),
        PersistedCloudBackupStatus::Enabled
    );
    let sync_state = Database::global().cloud_blob_sync_states.get(&record_id).unwrap();
    assert!(
        matches!(
            sync_state,
            Some(PersistedCloudBlobSyncState { state: PersistedCloudBlobState::Dirty(_), .. })
        ),
        "unexpected sync state: {sync_state:?}"
    );
    assert_eq!(globals.cloud.wallet_backup_upload_attempt_count(), 0);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_with_one_passkey_restores_wallets_from_all_matching_namespaces() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let prf_key = [7u8; 32];
    let first_master_key = cove_cspp::master_key::MasterKey::generate();
    let second_master_key = cove_cspp::master_key::MasterKey::generate();
    let first_namespace = first_master_key.namespace_id();
    let second_namespace = second_master_key.namespace_id();
    let first_encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&first_master_key, &prf_key, &[9; 32])
            .unwrap();
    let second_encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&second_master_key, &prf_key, &[8; 32])
            .unwrap();

    globals.cloud.set_master_key_backup(
        first_namespace.clone(),
        serde_json::to_vec(&first_encrypted).unwrap(),
    );
    globals.cloud.set_master_key_backup(
        second_namespace.clone(),
        serde_json::to_vec(&second_encrypted).unwrap(),
    );
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Ok(prf_key.to_vec()));

    let first_wallet = xpub_only_wallet_metadata();
    let second_wallet = xpub_only_wallet_metadata();
    let sample_xpub_from_entropy = |metadata: &WalletMetadata, byte| {
        let entropy = [byte; 16];
        let mnemonic = Mnemonic::from_entropy(&entropy).unwrap();

        crate::mnemonic::MnemonicExt::xpub(&mnemonic, metadata.network.into()).to_string()
    };

    Keychain::global()
        .save_wallet_xpub(
            &first_wallet.id,
            sample_xpub_from_entropy(&first_wallet, 1).parse().unwrap(),
        )
        .unwrap();
    Keychain::global()
        .save_wallet_xpub(
            &second_wallet.id,
            sample_xpub_from_entropy(&second_wallet, 2).parse().unwrap(),
        )
        .unwrap();

    let first_record_id = cove_cspp::backup_data::wallet_record_id(first_wallet.id.as_ref());
    let second_record_id = cove_cspp::backup_data::wallet_record_id(second_wallet.id.as_ref());
    globals.cloud.set_wallet_backup(
        first_namespace.clone(),
        first_record_id.clone(),
        encrypted_remote_wallet_backup_bytes(&first_wallet, &first_master_key, "first-revision", 1)
            .await,
    );
    globals.cloud.set_wallet_backup(
        second_namespace.clone(),
        second_record_id.clone(),
        encrypted_remote_wallet_backup_bytes(
            &second_wallet,
            &second_master_key,
            "second-revision",
            1,
        )
        .await,
    );
    globals
        .cloud
        .set_wallet_files(first_namespace, vec![wallet_filename_from_record_id(&first_record_id)]);
    globals.cloud.set_wallet_files(
        second_namespace,
        vec![wallet_filename_from_record_id(&second_record_id)],
    );

    let operation = new_restore_operation_for_test(&manager).await;
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();
    assert_eq!(report.wallets_restored, 2);
    assert_eq!(report.wallets_failed, 0);
    assert!(report.failed_wallet_errors.is_empty(), "{:?}", report.failed_wallet_errors);
    assert_eq!(Database::global().cloud_backup_state.get().unwrap().wallet_count(), Some(2));
    let active_namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    for record_id in [&first_record_id, &second_record_id] {
        let sync_state = Database::global().cloud_blob_sync_states.get(record_id).unwrap().unwrap();
        assert_eq!(sync_state.namespace_id, active_namespace);
        assert!(
            matches!(sync_state.state, PersistedCloudBlobState::Dirty(_)),
            "unexpected sync state: {sync_state:?}"
        );
    }
}

/// The passkey a restore saves keeps the hint of where it was created, so a later missing-passkey
/// card on this device can say where to look for it
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_saves_the_passkey_hint_its_backup_carries() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let prf_key = [7u8; 32];
    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let wrapper = master_wrapper_for_test(&master_key, &prf_key, &[9; 32], 1_700_000_000);
    let backup_hint =
        serde_json::from_slice::<cove_cspp::backup_data::EncryptedMasterKeyBackup>(&wrapper)
            .unwrap()
            .passkey_provider_hint
            .expect("the backup carries a hint");

    globals.cloud.set_master_key_backup(namespace.clone(), wrapper);
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Ok(prf_key.to_vec()));

    let wallet = xpub_only_wallet_metadata();
    Keychain::global().save_wallet_xpub(&wallet.id, sample_xpub(&wallet).parse().unwrap()).unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(wallet.id.as_ref());
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        record_id.clone(),
        encrypted_remote_wallet_backup_bytes(&wallet, &master_key, "revision", 1).await,
    );
    globals.cloud.set_wallet_files(namespace, vec![wallet_filename_from_record_id(&record_id)]);

    let operation = new_restore_operation_for_test(&manager).await;
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();

    assert_eq!(report.wallets_restored, 1, "{:?}", report.failed_wallet_errors);
    assert_eq!(
        CloudBackupKeychain::global().provider_hint_for(&[1, 2, 3]).unwrap(),
        Some(backup_hint)
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_native_cancellation_after_match_restores_retained_matches_without_refresh() {
    assert_terminal_native_stop_restores_retained_matches(PasskeyError::NotCompleted).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_terminal_auth_failure_after_match_restores_retained_matches_without_refresh() {
    assert_terminal_native_stop_restores_retained_matches(PasskeyError::RequestFailed {
        operation: PasskeyOperation::AuthenticateAssertion,
        reason: PasskeyFailureReason::InvalidResponse,
    })
    .await;
}

/// The first namespace matches through discovery, then targeted authentication for the second
/// namespace stops with `targeted_auth_error`
async fn assert_terminal_native_stop_restores_retained_matches(targeted_auth_error: PasskeyError) {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let prf_key = [7u8; 32];
    let first_master_key = cove_cspp::master_key::MasterKey::generate();
    let second_master_key = cove_cspp::master_key::MasterKey::generate();
    let first_namespace = first_master_key.namespace_id();
    let second_namespace = second_master_key.namespace_id();
    globals.cloud.set_master_key_backup(
        first_namespace.clone(),
        master_wrapper_for_test(&first_master_key, &prf_key, &[9; 32], 2),
    );
    globals.cloud.set_master_key_backup(
        second_namespace.clone(),
        master_wrapper_for_test(&second_master_key, &prf_key, &[8; 32], 1),
    );
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Err(targeted_auth_error));

    let first_wallet = xpub_only_wallet_metadata();
    let second_wallet = xpub_only_wallet_metadata();
    let sample_xpub_from_entropy = |metadata: &WalletMetadata, byte| {
        let entropy = [byte; 16];
        let mnemonic = Mnemonic::from_entropy(&entropy).unwrap();

        crate::mnemonic::MnemonicExt::xpub(&mnemonic, metadata.network.into()).to_string()
    };
    Keychain::global()
        .save_wallet_xpub(
            &first_wallet.id,
            sample_xpub_from_entropy(&first_wallet, 1).parse().unwrap(),
        )
        .unwrap();
    Keychain::global()
        .save_wallet_xpub(
            &second_wallet.id,
            sample_xpub_from_entropy(&second_wallet, 2).parse().unwrap(),
        )
        .unwrap();
    let first_record_id = wallet_record_id(first_wallet.id.as_ref());
    let second_record_id = wallet_record_id(second_wallet.id.as_ref());
    globals.cloud.set_wallet_backup(
        first_namespace.clone(),
        first_record_id.clone(),
        encrypted_remote_wallet_backup_bytes(&first_wallet, &first_master_key, "first-revision", 1)
            .await,
    );
    globals.cloud.set_wallet_backup(
        second_namespace.clone(),
        second_record_id.clone(),
        encrypted_remote_wallet_backup_bytes(
            &second_wallet,
            &second_master_key,
            "second-revision",
            1,
        )
        .await,
    );
    globals
        .cloud
        .set_wallet_files(first_namespace, vec![wallet_filename_from_record_id(&first_record_id)]);
    globals.cloud.set_wallet_files(
        second_namespace,
        vec![wallet_filename_from_record_id(&second_record_id)],
    );

    let operation = new_restore_operation_for_test(&manager).await;
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();

    assert_eq!(report.wallets_restored, 1);
    assert_eq!(report.wallets_failed, 0);
    assert_eq!(globals.passkey.discover_count(), 1);
    assert_eq!(globals.passkey.authenticate_count(), 1);
    assert_eq!(globals.cloud.list_namespaces_attempt_count(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn restore_cancellation_retains_exclusive_claim_until_native_call_returns() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let discovered_prf_key = [7u8; 32];
    let mismatch_master_key = cove_cspp::master_key::MasterKey::generate();
    let matching_master_key = cove_cspp::master_key::MasterKey::generate();
    let mismatch_namespace = mismatch_master_key.namespace_id();
    let matching_namespace = matching_master_key.namespace_id();
    globals.cloud.set_master_key_backup(
        mismatch_namespace,
        master_wrapper_for_test(&mismatch_master_key, &[8; 32], &[9; 32], 2),
    );
    globals.cloud.set_master_key_backup(
        matching_namespace,
        master_wrapper_for_test(&matching_master_key, &discovered_prf_key, &[8; 32], 1),
    );
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: discovered_prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Ok(discovered_prf_key.to_vec()));
    let native_gate = globals.passkey.gate_next_authenticate();

    let (sender, _receiver) = flume::bounded(100);
    call!(manager.supervisor.start_restore_from_cloud_backup_with_events(sender)).await.unwrap();
    wait_for_test_condition(
        Duration::from_secs(2),
        "targeted restore authentication starts",
        || native_gate.is_started(),
    )
    .await;

    let active_claim = manager.projected_exclusive_operation().expect("restore claim is active");
    assert_eq!(active_claim.operation(), CloudBackupExclusiveOperation::Restore);
    call!(manager.supervisor.cancel_restore()).await.unwrap();
    assert_eq!(manager.projected_exclusive_operation(), Some(active_claim));

    let (retry_sender, retry_receiver) = flume::bounded(1);
    call!(manager.supervisor.start_restore_from_cloud_backup_with_events(retry_sender))
        .await
        .unwrap();
    let retry_event = retry_receiver
        .recv_async()
        .with_timeout(loaded_host_wait(Duration::from_secs(2)))
        .await
        .expect("restore retry response")
        .expect("restore retry event");
    assert!(matches!(
        retry_event,
        CloudBackupRestoreEvent::Failed(CloudBackupFailureReason::RestoreBusy)
    ));

    native_gate.release();
    wait_for_test_condition(Duration::from_secs(2), "cancelled restore releases ownership", || {
        manager.projected_exclusive_operation().is_none()
    })
    .await;
    assert_eq!(globals.passkey.authenticate_count(), 1);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_missing_wallet_listing_fails_closed_without_finalizing_empty_state() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let prf_key = [7u8; 32];
    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &prf_key, &[9; 32]).unwrap();

    globals.cloud.set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted).unwrap());
    globals.cloud.fail_list_wallet_files_for_namespace(
        namespace,
        CloudStorageError::NotFound("wallet files missing".into()),
    );
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Ok(prf_key.to_vec()));

    let operation = new_restore_operation_for_test(&manager).await;
    let error = operation.restore_from_cloud_backup(&manager).await.unwrap_err();

    assert!(error.to_string().contains("wallet files missing"), "{error}");
    assert_eq!(
        Database::global().cloud_backup_state.get().unwrap().status(),
        PersistedCloudBackupStatus::Disabled
    );
    assert_eq!(CloudBackupKeychain::global().namespace_id().unwrap(), None);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_activation_upload_failure_keeps_restore_successful_and_queues_upload() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let wallet = xpub_only_wallet_metadata();
    let record_id = cove_cspp::backup_data::wallet_record_id(wallet.id.as_ref());
    let prf_key = [7u8; 32];
    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &prf_key, &[9; 32]).unwrap();

    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(&master_key).unwrap();
    Keychain::global().save_wallet_xpub(&wallet.id, sample_xpub(&wallet).parse().unwrap()).unwrap();
    globals.cloud.set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted).unwrap());
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        record_id.clone(),
        encrypted_remote_wallet_backup_bytes(&wallet, &master_key, "restore-revision", 1).await,
    );
    globals
        .cloud
        .set_wallet_files(namespace.clone(), vec![wallet_filename_from_record_id(&record_id)]);
    globals.cloud.fail_wallet_backup_upload("activation upload failed");
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Ok(prf_key.to_vec()));

    let (sender, receiver) = flume::bounded(1);
    call!(manager.supervisor.start_restore_from_cloud_backup_with_events(sender)).await.unwrap();

    let report = loop {
        match receiver.recv_async().await.expect("receive restore event") {
            CloudBackupRestoreEvent::Progress(_) => {}
            CloudBackupRestoreEvent::Complete(report) => break report,
            CloudBackupRestoreEvent::Failed(message) => {
                panic!("restore should complete before background upload failure: {message:?}");
            }
            other => panic!("expected restore completion event, got {other:?}"),
        }
    };

    assert_eq!(report.wallets_restored, 1);
    let wait_record_id = record_id.clone();

    // the upload runs on the global runtime in real time, so this waits on the wall clock rather
    // than this test's paused clock, which would skip ahead while the upload is still running
    tokio::task::spawn_blocking(move || {
        let deadline = LoadedHostDeadline::after(Duration::from_secs(5));

        loop {
            let upload_attempted = globals.cloud.wallet_backup_upload_attempt_count() > 0;
            let retryable_failure = matches!(
                Database::global().cloud_blob_sync_states.get(&wait_record_id).unwrap(),
                Some(PersistedCloudBlobSyncState {
                    state: PersistedCloudBlobState::Failed(CloudBlobFailedState {
                        retryable: true,
                        ..
                    }),
                    ..
                })
            );

            if upload_attempted && retryable_failure {
                return;
            }

            assert!(
                !deadline.has_passed(),
                "background reupload should fail after restore and remain queued for retry"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    })
    .await
    .expect("wait for background reupload failure");
    assert_eq!(
        Database::global().cloud_backup_state.get().unwrap().status(),
        PersistedCloudBackupStatus::Enabled
    );
    assert_eq!(CloudBackupKeychain::global().namespace_id().unwrap(), Some(namespace.clone()));
    let sync_state = Database::global().cloud_blob_sync_states.get(&record_id).unwrap().unwrap();
    assert_eq!(sync_state.namespace_id, namespace);
    assert!(
        matches!(
            sync_state.state,
            PersistedCloudBlobState::Failed(CloudBlobFailedState { retryable: true, .. })
        ),
        "unexpected sync state: {sync_state:?}"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn onboarding_restore_is_rejected_while_backup_is_configured() {
    use crate::manager::cloud_backup_manager::admission::{Admission, Rejection};

    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    configure_enabled_cloud_backup(&manager, globals, 7);
    let existing_namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();

    let (sender, receiver) = flume::bounded(1);
    call!(manager.supervisor.start_restore_from_cloud_backup_with_events(sender)).await.unwrap();
    let event = receiver
        .recv_async()
        .with_timeout(loaded_host_wait(Duration::from_secs(2)))
        .await
        .expect("restore rejection response")
        .expect("restore rejection event");

    assert!(matches!(event, CloudBackupRestoreEvent::Failed(_)), "{event:?}");
    let outcome = call!(manager.supervisor.harness_last_outcome()).await.unwrap().unwrap();
    assert_eq!(outcome.admission, Admission::Rejected(Rejection::AlreadyOn));
    assert_eq!(manager.projected_exclusive_operation(), None);
    assert_eq!(globals.passkey.discover_count(), 0);
    assert_eq!(
        Database::global().cloud_backup_state.get().unwrap().status(),
        PersistedCloudBackupStatus::Enabled
    );
    assert_eq!(Database::global().cloud_backup_state.get().unwrap().wallet_count(), Some(7));
    assert_eq!(CloudBackupKeychain::global().namespace_id().unwrap(), Some(existing_namespace));
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_all_duplicate_wallets_activates_namespace_when_persisted_state_is_empty() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);
    let duplicate_wallet = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![duplicate_wallet.clone()]);

    let prf_key = [7u8; 32];
    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &prf_key, &[9; 32]).unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(duplicate_wallet.id.as_ref());
    globals.cloud.set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted).unwrap());
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        record_id.clone(),
        encrypted_wallet_backup_bytes(&duplicate_wallet, &master_key, "duplicate-revision", 1)
            .await,
    );
    globals
        .cloud
        .set_wallet_files(namespace.clone(), vec![wallet_filename_from_record_id(&record_id)]);
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Ok(prf_key.to_vec()));

    let operation = new_restore_operation_for_test(&manager).await;
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();

    assert_eq!(report.wallets_restored, 0);
    assert_eq!(report.wallets_failed, 0);
    assert_eq!(
        Database::global().cloud_backup_state.get().unwrap().status(),
        PersistedCloudBackupStatus::Enabled
    );
    assert_eq!(Database::global().cloud_backup_state.get().unwrap().wallet_count(), Some(1));
    assert_eq!(CloudBackupKeychain::global().namespace_id().unwrap(), Some(namespace.clone()));
    let sync_state = Database::global().cloud_blob_sync_states.get(&record_id).unwrap().unwrap();
    assert_eq!(sync_state.namespace_id, namespace);
    assert!(
        matches!(sync_state.state, PersistedCloudBlobState::Dirty(_)),
        "unexpected sync state: {sync_state:?}"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_duplicate_wallets_with_failures_activates_namespace_and_reports_missing() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);
    let duplicate_wallet = xpub_only_wallet_metadata();
    let missing_wallet = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![duplicate_wallet.clone()]);

    let prf_key = [7u8; 32];
    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &prf_key, &[9; 32]).unwrap();
    let duplicate_record_id =
        cove_cspp::backup_data::wallet_record_id(duplicate_wallet.id.as_ref());
    let missing_record_id = cove_cspp::backup_data::wallet_record_id(missing_wallet.id.as_ref());
    globals.cloud.set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted).unwrap());
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        duplicate_record_id.clone(),
        encrypted_wallet_backup_bytes(&duplicate_wallet, &master_key, "duplicate-revision", 1)
            .await,
    );
    globals.cloud.set_wallet_files(
        namespace.clone(),
        vec![
            wallet_filename_from_record_id(&duplicate_record_id),
            wallet_filename_from_record_id(&missing_record_id),
        ],
    );
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Ok(prf_key.to_vec()));

    let operation = new_restore_operation_for_test(&manager).await;
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();

    assert_eq!(report.wallets_restored, 0);
    assert_eq!(report.wallets_failed, 1);
    assert_eq!(report.failed_wallet_errors[0], CloudBackupError::NoBackupFound.reader_message());
    assert_eq!(
        Database::global().cloud_backup_state.get().unwrap().status(),
        PersistedCloudBackupStatus::Enabled
    );
    assert_eq!(Database::global().cloud_backup_state.get().unwrap().wallet_count(), Some(1));
    assert_eq!(CloudBackupKeychain::global().namespace_id().unwrap(), Some(namespace));
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_empty_namespace_list_returns_no_backup_found() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let operation = new_restore_operation_for_test(&manager).await;
    let error = operation.restore_from_cloud_backup(&manager).await.unwrap_err();

    assert!(matches!(error, CloudBackupError::NoBackupFound));
    assert_eq!(CloudBackupKeychain::global().namespace_id().unwrap(), None);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_distinguishes_passkey_mismatch_from_no_backup_found() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &[7; 32], &[9; 32]).unwrap();
    globals.cloud.set_master_key_backup(namespace, serde_json::to_vec(&encrypted).unwrap());
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: vec![8; 32],
        credential_id: vec![1, 2, 3],
    }));

    let operation = new_restore_operation_for_test(&manager).await;
    let error = operation.restore_from_cloud_backup(&manager).await.unwrap_err();

    assert!(matches!(error, CloudBackupError::PasskeyMismatch));
    assert_eq!(globals.passkey.discover_count(), 1);
    assert_eq!(globals.cloud.list_namespaces_attempt_count(), 6);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_refresh_finds_namespace_that_appears_late() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let prf_key = [7u8; 32];
    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &prf_key, &[9; 32]).unwrap();
    let wallet = xpub_only_wallet_metadata();
    Keychain::global().save_wallet_xpub(&wallet.id, sample_xpub(&wallet).parse().unwrap()).unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(wallet.id.as_ref());
    let encrypted_wallet =
        encrypted_remote_wallet_backup_bytes(&wallet, &master_key, "late-revision", 1).await;
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));

    let first_list = globals.cloud.gate_next_list_namespaces();
    let cloud = globals.cloud.clone();
    let delayed_namespace = namespace.clone();
    let delayed_record_id = record_id.clone();
    tokio::spawn(async move {
        first_list.wait_until_blocked().await;
        cloud.set_master_key_backup(
            delayed_namespace.clone(),
            serde_json::to_vec(&encrypted_master).unwrap(),
        );
        cloud.set_wallet_backup(
            delayed_namespace.clone(),
            delayed_record_id.clone(),
            encrypted_wallet,
        );
        cloud.set_wallet_files(
            delayed_namespace,
            vec![wallet_filename_from_record_id(&delayed_record_id)],
        );
        first_list.release();
    });

    let operation = new_restore_operation_for_test(&manager).await;
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();

    assert_eq!(report.wallets_restored, 1);
    assert_eq!(report.wallets_failed, 0);
    assert_eq!(CloudBackupKeychain::global().namespace_id().unwrap(), Some(namespace));
    assert!(globals.cloud.list_namespaces_attempt_count() >= 5);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_grace_window_accumulates_a_namespace_that_appears_after_the_first_match() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let prf_key = [7u8; 32];
    let first_master_key = cove_cspp::master_key::MasterKey::generate();
    let second_master_key = cove_cspp::master_key::MasterKey::generate();
    let first_namespace = first_master_key.namespace_id();
    let second_namespace = second_master_key.namespace_id();
    let first_encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&first_master_key, &prf_key, &[9; 32])
            .unwrap();
    let second_encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&second_master_key, &prf_key, &[8; 32])
            .unwrap();

    let first_wallet = xpub_only_wallet_metadata();
    let mut second_wallet = xpub_only_wallet_metadata();
    second_wallet.network = crate::network::Network::Testnet;
    Keychain::global()
        .save_wallet_xpub(&first_wallet.id, sample_xpub(&first_wallet).parse().unwrap())
        .unwrap();
    Keychain::global()
        .save_wallet_xpub(&second_wallet.id, sample_xpub(&second_wallet).parse().unwrap())
        .unwrap();
    let first_record_id = wallet_record_id(first_wallet.id.as_ref());
    let second_record_id = wallet_record_id(second_wallet.id.as_ref());
    let first_encrypted_wallet =
        encrypted_remote_wallet_backup_bytes(&first_wallet, &first_master_key, "first-revision", 1)
            .await;
    let second_encrypted_wallet = encrypted_remote_wallet_backup_bytes(
        &second_wallet,
        &second_master_key,
        "second-revision",
        1,
    )
    .await;

    globals.cloud.set_master_key_backup(
        first_namespace.clone(),
        serde_json::to_vec(&first_encrypted_master).unwrap(),
    );
    globals.cloud.set_wallet_backup(
        first_namespace.clone(),
        first_record_id.clone(),
        first_encrypted_wallet,
    );
    globals
        .cloud
        .set_wallet_files(first_namespace, vec![wallet_filename_from_record_id(&first_record_id)]);
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Ok(prf_key.to_vec()));

    let cloud = globals.cloud.clone();
    let delayed_namespace = second_namespace.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        cloud.set_master_key_backup(
            delayed_namespace.clone(),
            serde_json::to_vec(&second_encrypted_master).unwrap(),
        );
        cloud.set_wallet_backup(
            delayed_namespace.clone(),
            second_record_id.clone(),
            second_encrypted_wallet,
        );
        cloud.set_wallet_files(
            delayed_namespace,
            vec![wallet_filename_from_record_id(&second_record_id)],
        );
    });

    let operation = new_restore_operation_for_test(&manager).await;
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();

    assert_eq!(report.wallets_restored, 2);
    assert_eq!(report.wallets_failed, 0);
    assert!(globals.cloud.list_namespaces_attempt_count() >= 5);
    assert_eq!(globals.passkey.discover_count(), 1);
    assert_eq!(globals.passkey.authenticate_count(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn restore_propagates_namespace_authorization_failure_without_retrying() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);
    globals.cloud.fail_list_namespaces_authorization_required("cloud account access was declined");

    let operation = new_restore_operation_for_test(&manager).await;
    let error = operation.restore_from_cloud_backup(&manager).await.unwrap_err();

    assert_eq!(CloudStorageIssue::from(&error), CloudStorageIssue::AuthorizationRequired);
    assert_eq!(globals.cloud.list_namespaces_attempt_count(), 1);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_retries_platform_authorization_discover_failures() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let prf_key = [7u8; 32];
    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &prf_key, &[9; 32]).unwrap();

    globals.cloud.set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted).unwrap());
    globals.passkey.push_discover_result(Err(platform_authorization_failed()));
    globals.passkey.push_discover_result(Err(platform_authorization_failed()));
    globals.passkey.push_discover_result(Err(platform_authorization_failed()));
    globals.passkey.push_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));

    let wallet = xpub_only_wallet_metadata();
    Keychain::global().save_wallet_xpub(&wallet.id, sample_xpub(&wallet).parse().unwrap()).unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(wallet.id.as_ref());
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        record_id.clone(),
        encrypted_remote_wallet_backup_bytes(&wallet, &master_key, "revision", 1).await,
    );
    globals.cloud.set_wallet_files(namespace, vec![wallet_filename_from_record_id(&record_id)]);

    let operation = new_restore_operation_for_test(&manager).await;
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();
    assert_eq!(report.wallets_restored, 1);
    assert_eq!(report.wallets_failed, 0);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_does_not_persist_first_passkey_match_before_restore_work_succeeds() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let prf_key = [7u8; 32];
    let first_master_key = cove_cspp::master_key::MasterKey::generate();
    let second_master_key = cove_cspp::master_key::MasterKey::generate();
    let first_namespace = first_master_key.namespace_id();
    let second_namespace = second_master_key.namespace_id();
    let first_encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&first_master_key, &prf_key, &[9; 32])
            .unwrap();
    let second_encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&second_master_key, &prf_key, &[8; 32])
            .unwrap();

    globals.cloud.set_master_key_backup(
        first_namespace.clone(),
        serde_json::to_vec(&first_encrypted).unwrap(),
    );
    globals.cloud.set_master_key_backup(
        second_namespace.clone(),
        serde_json::to_vec(&second_encrypted).unwrap(),
    );
    globals.cloud.set_wallet_files(first_namespace, vec!["wallet-1.json".into()]);
    globals.cloud.set_wallet_files(second_namespace, vec!["wallet-2.json".into()]);
    globals.cloud.fail_list_wallet_files("list failed");
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Ok(prf_key.to_vec()));

    let operation = new_restore_operation_for_test(&manager).await;
    let error = operation.restore_from_cloud_backup(&manager).await.unwrap_err();

    assert!(error.to_string().contains("list failed"), "{error}");
    assert_eq!(CloudBackupKeychain::global().namespace_id().unwrap(), None);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_authorization_failure_does_not_apply_a_previously_downloaded_wallet() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let prf_key = [7u8; 32];
    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &prf_key, &[9; 32]).unwrap();
    globals
        .cloud
        .set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted_master).unwrap());
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));

    let first_wallet = xpub_only_wallet_metadata();
    let mut second_wallet = xpub_only_wallet_metadata();
    second_wallet.network = crate::network::Network::Testnet;
    Keychain::global()
        .save_wallet_xpub(&first_wallet.id, sample_xpub(&first_wallet).parse().unwrap())
        .unwrap();
    Keychain::global()
        .save_wallet_xpub(&second_wallet.id, sample_xpub(&second_wallet).parse().unwrap())
        .unwrap();
    let first_record_id = wallet_record_id(first_wallet.id.as_ref());
    let second_record_id = wallet_record_id(second_wallet.id.as_ref());
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        first_record_id.clone(),
        encrypted_wallet_backup_bytes(&first_wallet, &master_key, "first-revision", 1).await,
    );
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        second_record_id.clone(),
        encrypted_wallet_backup_bytes(&second_wallet, &master_key, "second-revision", 1).await,
    );
    globals.cloud.set_wallet_files(
        namespace.clone(),
        vec![
            wallet_filename_from_record_id(&first_record_id),
            wallet_filename_from_record_id(&second_record_id),
        ],
    );
    globals.cloud.fail_wallet_backup_download(
        namespace,
        second_record_id,
        CloudStorageError::AuthorizationRequired("cloud account access was declined".into()),
    );

    let operation = new_restore_operation_for_test(&manager).await;
    let error = operation.restore_from_cloud_backup(&manager).await.unwrap_err();

    assert_eq!(CloudStorageIssue::from(&error), CloudStorageIssue::AuthorizationRequired);
    assert!(
        Database::global()
            .wallets()
            .get(&first_wallet.id, first_wallet.network, first_wallet.wallet_mode)
            .unwrap()
            .is_none()
    );
    assert!(
        Database::global()
            .wallets()
            .get(&second_wallet.id, second_wallet.network, second_wallet.wallet_mode)
            .unwrap()
            .is_none()
    );
    assert_eq!(CloudBackupKeychain::global().namespace_id().unwrap(), None);
    assert_eq!(
        Database::global().cloud_backup_state.get().unwrap().status(),
        PersistedCloudBackupStatus::Disabled
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_reports_a_still_syncing_wallet_backup_without_applying_any_wallet() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let prf_key = [7u8; 32];
    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &prf_key, &[9; 32]).unwrap();
    globals
        .cloud
        .set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted_master).unwrap());
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));

    let first_wallet = xpub_only_wallet_metadata();
    let mut second_wallet = xpub_only_wallet_metadata();
    second_wallet.network = crate::network::Network::Testnet;
    Keychain::global()
        .save_wallet_xpub(&first_wallet.id, sample_xpub(&first_wallet).parse().unwrap())
        .unwrap();
    Keychain::global()
        .save_wallet_xpub(&second_wallet.id, sample_xpub(&second_wallet).parse().unwrap())
        .unwrap();
    let first_record_id = wallet_record_id(first_wallet.id.as_ref());
    let second_record_id = wallet_record_id(second_wallet.id.as_ref());
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        first_record_id.clone(),
        encrypted_wallet_backup_bytes(&first_wallet, &master_key, "first-revision", 1).await,
    );
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        second_record_id.clone(),
        encrypted_wallet_backup_bytes(&second_wallet, &master_key, "second-revision", 1).await,
    );
    globals.cloud.set_wallet_files(
        namespace.clone(),
        vec![
            wallet_filename_from_record_id(&first_record_id),
            wallet_filename_from_record_id(&second_record_id),
        ],
    );
    globals.cloud.fail_wallet_backup_download(
        namespace,
        second_record_id.clone(),
        // the provider listed the file but hasn't downloaded it to this device yet
        CloudStorageError::SyncPending(format!("{second_record_id} is still downloading")),
    );

    let operation = new_restore_operation_for_test(&manager).await;
    let error = operation.restore_from_cloud_backup(&manager).await.unwrap_err();

    // a wallet the provider is still syncing is neither missing nor corrupt: the whole restore
    // stops with the keep-cove-open copy instead of reporting that wallet as failed
    assert_eq!(CloudStorageIssue::from(&error), CloudStorageIssue::SyncPending);
    let message = error.reader_message();
    assert_eq!(
        message,
        "Your cloud provider is still loading Cove backup files. Keep Cove open, then try again."
    );
    assert_ne!(message, CloudBackupError::NoBackupFound.reader_message());
    assert_ne!(message, GENERIC_CLOUD_BACKUP_ERROR_MESSAGE);
    assert!(!message.contains(&second_record_id));
    assert!(
        Database::global()
            .wallets()
            .get(&first_wallet.id, first_wallet.network, first_wallet.wallet_mode)
            .unwrap()
            .is_none()
    );
    assert!(
        Database::global()
            .wallets()
            .get(&second_wallet.id, second_wallet.network, second_wallet.wallet_mode)
            .unwrap()
            .is_none()
    );
    assert_eq!(CloudBackupKeychain::global().namespace_id().unwrap(), None);
    assert_eq!(
        Database::global().cloud_backup_state.get().unwrap().status(),
        PersistedCloudBackupStatus::Disabled
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_counts_listed_missing_wallet_backups_as_failures() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &[7; 32], &[9; 32]).unwrap();
    globals
        .cloud
        .set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted_master).unwrap());
    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(&master_key).unwrap();

    let supported_wallet = xpub_only_wallet_metadata();
    let missing_wallet = xpub_only_wallet_metadata();
    Keychain::global()
        .save_wallet_xpub(&supported_wallet.id, sample_xpub(&supported_wallet).parse().unwrap())
        .unwrap();
    let supported_record_id =
        cove_cspp::backup_data::wallet_record_id(supported_wallet.id.as_ref());
    let missing_record_id = cove_cspp::backup_data::wallet_record_id(missing_wallet.id.as_ref());
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        supported_record_id.clone(),
        encrypted_remote_wallet_backup_bytes(
            &supported_wallet,
            &master_key,
            "supported-revision",
            1,
        )
        .await,
    );
    globals.cloud.set_wallet_files(
        namespace,
        vec![
            wallet_filename_from_record_id(&supported_record_id),
            wallet_filename_from_record_id(&missing_record_id),
        ],
    );

    let operation = new_restore_operation_for_test(&manager).await;
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();
    assert_eq!(report.wallets_restored, 1);
    assert_eq!(report.wallets_failed, 1);
    assert_eq!(report.failed_wallet_errors[0], CloudBackupError::NoBackupFound.reader_message());
    assert!(report.labels_failed_wallet_names.is_empty());
    assert_eq!(Database::global().cloud_backup_state.get().unwrap().wallet_count(), Some(1));
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_sanitizes_non_connectivity_wallet_download_errors() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &[7; 32], &[9; 32]).unwrap();
    globals
        .cloud
        .set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted_master).unwrap());
    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(&master_key).unwrap();

    let supported_wallet = xpub_only_wallet_metadata();
    let failed_wallet = xpub_only_wallet_metadata();
    Keychain::global()
        .save_wallet_xpub(&supported_wallet.id, sample_xpub(&supported_wallet).parse().unwrap())
        .unwrap();

    let supported_record_id =
        cove_cspp::backup_data::wallet_record_id(supported_wallet.id.as_ref());
    let failed_record_id = cove_cspp::backup_data::wallet_record_id(failed_wallet.id.as_ref());
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        supported_record_id.clone(),
        encrypted_remote_wallet_backup_bytes(
            &supported_wallet,
            &master_key,
            "supported-revision",
            1,
        )
        .await,
    );
    globals.cloud.fail_wallet_backup_download(
        namespace.clone(),
        failed_record_id.clone(),
        CloudStorageError::DownloadFailed(format!("raw record id {failed_record_id}")),
    );
    globals.cloud.set_wallet_files(
        namespace,
        vec![
            wallet_filename_from_record_id(&supported_record_id),
            wallet_filename_from_record_id(&failed_record_id),
        ],
    );

    let operation = new_restore_operation_for_test(&manager).await;
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();

    assert_eq!(report.wallets_restored, 1);
    assert_eq!(report.wallets_failed, 1);
    assert_eq!(report.failed_wallet_errors, vec![GENERIC_CLOUD_BACKUP_ERROR_MESSAGE]);
    assert!(!report.failed_wallet_errors[0].contains(&failed_record_id));
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_reports_label_warning_without_failing_wallet_restore() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &[7; 32], &[9; 32]).unwrap();
    globals
        .cloud
        .set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted_master).unwrap());
    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(&master_key).unwrap();

    let wallet = xpub_only_wallet_metadata();
    let record_id = cove_cspp::backup_data::wallet_record_id(wallet.id.as_ref());
    let entry = wallet_entry_with_labels(&wallet, Some("{"));
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        record_id.clone(),
        encrypted_wallet_backup_bytes_for_entry(&entry, &master_key, 1),
    );
    globals.cloud.set_wallet_files(namespace, vec![wallet_filename_from_record_id(&record_id)]);

    let operation = new_restore_operation_for_test(&manager).await;
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();
    assert_eq!(report.wallets_restored, 1);
    assert_eq!(report.wallets_failed, 0);
    assert_eq!(report.labels_failed_wallet_names, vec![wallet.name.clone()]);
    assert_eq!(report.labels_failed_errors.len(), 1);
    assert_eq!(report.labels_failed_errors[0], CLOUD_BACKUP_LABELS_WARNING_MESSAGE);
    assert!(
        Database::global()
            .wallets()
            .get(&wallet.id, wallet.network, wallet.wallet_mode)
            .unwrap()
            .is_some()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn restore_cloud_wallet_returns_label_warning_without_failing_restore() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    CloudBackupKeychain::global().save_namespace_id(&namespace).unwrap();
    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(&master_key).unwrap();
    manager
        .persist_cloud_backup_state(
            &persisted_enabled_cloud_backup_state(None),
            "enable cloud backup for restore cloud wallet test",
        )
        .unwrap();

    let wallet = xpub_only_wallet_metadata();
    let record_id = cove_cspp::backup_data::wallet_record_id(wallet.id.as_ref());
    let entry = wallet_entry_with_labels(&wallet, Some("{"));
    globals.cloud.set_wallet_backup(
        namespace,
        record_id.clone(),
        encrypted_wallet_backup_bytes_for_entry(&entry, &master_key, 1),
    );

    let outcome = manager
        .do_restore_cloud_wallet(
            &unowned_writes(&manager, CloudBackupExclusiveOperation::RestoreCloudWallet),
            &record_id,
            permit(PermitIntent::RestoreCloudWallet),
        )
        .await
        .unwrap();

    let WalletRestoreOutcome::Restored { labels_warning, .. } = outcome else {
        panic!("expected restored wallet");
    };

    let warning = labels_warning.expect("expected label warning");
    assert_eq!(warning.wallet_name, wallet.name);
    assert!(
        warning.error.contains("Failed to parse labels")
            || warning.error.contains("failed to parse")
    );
    assert!(
        Database::global()
            .wallets()
            .get(&wallet.id, wallet.network, wallet.wallet_mode)
            .unwrap()
            .is_some()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn restore_all_matches_individual_restore_for_the_same_record() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    CloudBackupKeychain::global().save_namespace_id(&namespace).unwrap();
    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(&master_key).unwrap();
    manager
        .persist_cloud_backup_state(
            &persisted_enabled_cloud_backup_state(None),
            "enable cloud backup for restore equivalence test",
        )
        .unwrap();

    let wallet = xpub_only_wallet_metadata();
    let record_id = cove_cspp::backup_data::wallet_record_id(wallet.id.as_ref());
    let entry = wallet_entry_with_labels(&wallet, Some("{"));
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        record_id.clone(),
        encrypted_wallet_backup_bytes_for_entry(&entry, &master_key, 1),
    );
    globals.cloud.set_wallet_files(namespace, vec![wallet_filename_from_record_id(&record_id)]);

    let individual_outcome = manager
        .do_restore_cloud_wallet(
            &unowned_writes(&manager, CloudBackupExclusiveOperation::RestoreCloudWallet),
            &record_id,
            permit(PermitIntent::RestoreCloudWallet),
        )
        .await
        .unwrap();
    let individual_wallet = Database::global()
        .wallets()
        .get(&wallet.id, wallet.network, wallet.wallet_mode)
        .unwrap()
        .expect("individual restore should persist wallet");

    Database::global()
        .wallets()
        .save_all_wallets(wallet.network, wallet.wallet_mode, Vec::new())
        .unwrap();
    assert!(Keychain::global().delete_wallet_items(&wallet.id));
    crate::wallet::delete_wallet_specific_data(&wallet.id)
        .expect("individual restore artifacts are removed before the batch restore");

    let prepared = manager
        .prepare_restore_all_cloud_wallets(
            &unowned_writes(&manager, CloudBackupExclusiveOperation::RestoreAllCloudWallets),
            vec![frozen_restore_all_wallet(&wallet, CloudBackupWalletStatus::DeletedFromDevice)],
            0,
            permit(PermitIntent::RestoreAll),
        )
        .await
        .unwrap();
    let batch_outcome = prepared.restore_record(&record_id).await.unwrap();
    let batch_wallet = Database::global()
        .wallets()
        .get(&wallet.id, wallet.network, wallet.wallet_mode)
        .unwrap()
        .expect("batch restore should persist wallet");

    assert_eq!(batch_outcome, individual_outcome);
    assert_eq!(batch_wallet, individual_wallet);
}

#[tokio::test(flavor = "current_thread")]
async fn restore_all_preparation_reuses_one_session_for_ordered_records() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let prf_key = [7u8; 32];
    let prf_salt = [9u8; 32];
    let credential_id = [1, 2, 3];
    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &prf_key, &prf_salt).unwrap();
    globals
        .cloud
        .set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted_master).unwrap());
    globals.passkey.set_authenticate_result(Ok(prf_key.to_vec()));
    CloudBackupKeychain::global().save_namespace_id(&namespace).unwrap();
    CloudBackupKeychain::global().save_passkey_and_hint(&credential_id, prf_salt, None).unwrap();

    // Restore All is offered only on a listing Cove read in full, which needs the local key
    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(&master_key).unwrap();
    manager
        .persist_cloud_backup_state(
            &persisted_enabled_cloud_backup_state(None),
            "enable cloud backup for prepared restore test",
        )
        .unwrap();

    let first_wallet = xpub_only_wallet_metadata();
    let first_record_id = cove_cspp::backup_data::wallet_record_id(first_wallet.id.as_ref());
    let first_entry = wallet_entry_with_labels(&first_wallet, None);
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        first_record_id.clone(),
        encrypted_wallet_backup_bytes_for_entry(&first_entry, &master_key, 1),
    );

    let mut second_wallet = xpub_only_wallet_metadata();
    second_wallet.network = crate::network::Network::Testnet;
    let second_record_id = cove_cspp::backup_data::wallet_record_id(second_wallet.id.as_ref());
    let second_entry = wallet_entry_with_labels(&second_wallet, Some("{"));
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        second_record_id.clone(),
        encrypted_wallet_backup_bytes_for_entry(&second_entry, &master_key, 1),
    );
    globals.cloud.set_wallet_files(
        namespace.clone(),
        vec![
            wallet_filename_from_record_id(&first_record_id),
            wallet_filename_from_record_id(&second_record_id),
        ],
    );

    // recovering the missing local key needs a running operation to own the keychain save
    let (_claim, writes) = begin_operation_writes_for_test(
        &manager,
        CloudBackupExclusiveOperation::RestoreCloudWallet,
    )
    .await;

    let prepared = manager
        .prepare_restore_all_cloud_wallets(
            &writes,
            vec![
                frozen_restore_all_wallet(
                    &first_wallet,
                    CloudBackupWalletStatus::DeletedFromDevice,
                ),
                frozen_restore_all_wallet(
                    &second_wallet,
                    CloudBackupWalletStatus::DeletedFromDevice,
                ),
            ],
            0,
            permit(PermitIntent::RestoreAll),
        )
        .await
        .unwrap();

    assert_eq!(globals.passkey.authenticate_count(), 0);
    assert_eq!(globals.passkey.discover_count(), 0);
    assert_eq!(globals.cloud.list_wallet_files_attempt_count_for_namespace(&namespace), 1);

    let first_outcome = prepared.restore_record(&first_record_id).await.unwrap();
    assert!(matches!(first_outcome, WalletRestoreOutcome::Restored { labels_warning: None, .. }));

    let second_outcome = prepared.restore_record(&second_record_id).await.unwrap();
    let WalletRestoreOutcome::Restored { labels_warning, .. } = second_outcome else {
        panic!("expected second wallet to restore");
    };

    let warning = labels_warning.expect("expected label warning");
    assert_eq!(warning.wallet_name, second_wallet.name);

    let duplicate_outcome = prepared.restore_record(&second_record_id).await.unwrap();
    assert_eq!(
        duplicate_outcome,
        WalletRestoreOutcome::AlreadyOnDevice {
            covered_by: CoveringWallets::one(
                CoveringWallet { id: second_wallet.id.clone(), name: second_wallet.name.clone() },
                BackupRecoveryMaterial::PublicOnly,
            ),
        }
    );
    assert_eq!(globals.passkey.authenticate_count(), 0);
    assert_eq!(globals.passkey.discover_count(), 0);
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

fn frozen_restore_all_wallet(
    metadata: &WalletMetadata,
    sync_status: CloudBackupWalletStatus,
) -> crate::manager::cloud_backup_manager::CloudBackupWalletItem {
    crate::manager::cloud_backup_manager::CloudBackupWalletItem {
        name: metadata.name.clone(),
        network: Some(metadata.network),
        wallet_mode: Some(metadata.wallet_mode),
        wallet_type: Some(metadata.wallet_type),
        fingerprint: metadata
            .master_fingerprint
            .as_ref()
            .map(|fingerprint| fingerprint.as_uppercase()),
        label_count: None,
        backup_updated_at: None,
        sync_status,
        restore_failure: None,
        record_id: cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref()),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn restore_all_preparation_intersects_authoritative_rows_in_frozen_order() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    CloudBackupKeychain::global().save_namespace_id(&namespace).unwrap();
    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(&master_key).unwrap();
    manager
        .persist_cloud_backup_state(
            &persisted_enabled_cloud_backup_state(None),
            "enable cloud backup for restore all intersection test",
        )
        .unwrap();

    let first_wallet = xpub_only_wallet_metadata();
    let mut second_wallet = xpub_only_wallet_metadata();
    second_wallet.network = crate::network::Network::Testnet;
    let mut newly_appeared_wallet = xpub_only_wallet_metadata();
    newly_appeared_wallet.network = crate::network::Network::Signet;
    let mut unsupported_wallet = xpub_only_wallet_metadata();
    unsupported_wallet.network = crate::network::Network::Testnet4;
    let stale_wallet = WalletMetadata::preview_new();

    let authoritative_wallets = [
        (&first_wallet, 1),
        (&second_wallet, 1),
        (&newly_appeared_wallet, 1),
        (&unsupported_wallet, 3),
    ];
    for (wallet, version) in authoritative_wallets {
        let record_id = cove_cspp::backup_data::wallet_record_id(wallet.id.as_ref());
        let entry = wallet_entry_with_labels(wallet, None);
        globals.cloud.set_wallet_backup(
            namespace.clone(),
            record_id,
            encrypted_wallet_backup_bytes_for_entry(&entry, &master_key, version),
        );
    }
    globals.cloud.set_wallet_files(
        namespace.clone(),
        authoritative_wallets
            .iter()
            .map(|(wallet, _)| {
                wallet_filename_from_record_id(&cove_cspp::backup_data::wallet_record_id(
                    wallet.id.as_ref(),
                ))
            })
            .collect(),
    );

    let frozen_wallets = vec![
        frozen_restore_all_wallet(&second_wallet, CloudBackupWalletStatus::DeletedFromDevice),
        frozen_restore_all_wallet(&unsupported_wallet, CloudBackupWalletStatus::UnsupportedVersion),
        frozen_restore_all_wallet(&stale_wallet, CloudBackupWalletStatus::DeletedFromDevice),
        frozen_restore_all_wallet(&first_wallet, CloudBackupWalletStatus::DeletedFromDevice),
    ];
    let prepared = manager
        .prepare_restore_all_cloud_wallets(
            &unowned_writes(&manager, CloudBackupExclusiveOperation::RestoreAllCloudWallets),
            frozen_wallets,
            0,
            permit(PermitIntent::RestoreAll),
        )
        .await
        .unwrap();

    assert_eq!(globals.cloud.list_wallet_files_attempt_count_for_namespace(&namespace), 1);

    let authoritative_record_ids = prepared
        .authoritative_fetch()
        .rows
        .iter()
        .map(|row| row.record_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(authoritative_record_ids.len(), 4);
    assert!(authoritative_record_ids.contains(
        &cove_cspp::backup_data::wallet_record_id(newly_appeared_wallet.id.as_ref()).as_str()
    ));

    let ordered_record_ids =
        prepared.ordered_queue().iter().map(|wallet| wallet.record_id.as_str()).collect::<Vec<_>>();
    assert_eq!(
        ordered_record_ids,
        vec![
            cove_cspp::backup_data::wallet_record_id(second_wallet.id.as_ref()),
            cove_cspp::backup_data::wallet_record_id(first_wallet.id.as_ref()),
        ]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn restore_all_preparation_propagates_wallet_authorization_failure() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    configure_enabled_cloud_backup(&manager, globals, 0);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let wallet = xpub_only_wallet_metadata();
    let record_id = cove_cspp::backup_data::wallet_record_id(wallet.id.as_ref());
    globals
        .cloud
        .set_wallet_files(namespace.clone(), vec![wallet_filename_from_record_id(&record_id)]);
    globals.cloud.fail_wallet_backup_download(
        namespace,
        record_id,
        CloudStorageError::AuthorizationRequired("cloud account access was declined".into()),
    );

    let result = manager
        .prepare_restore_all_cloud_wallets(
            &unowned_writes(&manager, CloudBackupExclusiveOperation::RestoreAllCloudWallets),
            vec![frozen_restore_all_wallet(&wallet, CloudBackupWalletStatus::DeletedFromDevice)],
            0,
            permit(PermitIntent::RestoreAll),
        )
        .await;
    let error = match result {
        Ok(_) => panic!("expected authorization failure"),
        Err(error) => error,
    };

    assert_eq!(CloudStorageIssue::from(&error), CloudStorageIssue::AuthorizationRequired);
}

#[tokio::test(flavor = "current_thread")]
async fn restore_all_preparation_avoids_authentication_for_empty_intersection() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let namespace = cove_cspp::master_key::MasterKey::generate().namespace_id();
    CloudBackupKeychain::global().save_namespace_id(&namespace).unwrap();
    manager
        .persist_cloud_backup_state(
            &persisted_enabled_cloud_backup_state(None),
            "enable cloud backup for empty restore all test",
        )
        .unwrap();
    globals.cloud.set_wallet_files(namespace.clone(), Vec::new());

    let frozen_wallet = xpub_only_wallet_metadata();
    let prepared = manager
        .prepare_restore_all_cloud_wallets(
            &unowned_writes(&manager, CloudBackupExclusiveOperation::RestoreAllCloudWallets),
            vec![frozen_restore_all_wallet(
                &frozen_wallet,
                CloudBackupWalletStatus::DeletedFromDevice,
            )],
            0,
            permit(PermitIntent::RestoreAll),
        )
        .await
        .unwrap();

    assert!(prepared.authoritative_fetch().rows.is_empty());
    assert!(prepared.ordered_queue().is_empty());
    assert_eq!(globals.passkey.authenticate_count(), 0);
    assert_eq!(globals.passkey.discover_count(), 0);
    assert_eq!(globals.cloud.list_wallet_files_attempt_count_for_namespace(&namespace), 1);
    assert!(prepared.restore_record("not-eligible").await.is_err());
    assert_eq!(globals.passkey.authenticate_count(), 0);
    assert_eq!(globals.passkey.discover_count(), 0);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_fails_when_all_wallet_backups_are_unsupported() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &[7; 32], &[9; 32]).unwrap();
    globals
        .cloud
        .set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted_master).unwrap());
    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(&master_key).unwrap();

    let wallet = xpub_only_wallet_metadata();
    Keychain::global().save_wallet_xpub(&wallet.id, sample_xpub(&wallet).parse().unwrap()).unwrap();

    let record_id = cove_cspp::backup_data::wallet_record_id(wallet.id.as_ref());
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        record_id.clone(),
        encrypted_wallet_backup_bytes(&wallet, &master_key, "unsupported-revision", 3).await,
    );
    globals.cloud.set_wallet_files(namespace, vec![wallet_filename_from_record_id(&record_id)]);

    let operation = new_restore_operation_for_test(&manager).await;
    let error = operation.restore_from_cloud_backup(&manager).await.unwrap_err();

    assert!(matches!(
        error,
        CloudBackupError::Internal(message) if message == "all wallets failed to restore"
    ));

    assert_eq!(
        Database::global().cloud_backup_state.get().unwrap().status(),
        PersistedCloudBackupStatus::Disabled
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_fails_when_all_listed_wallet_backups_are_missing() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &[7; 32], &[9; 32]).unwrap();
    globals
        .cloud
        .set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted_master).unwrap());
    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(&master_key).unwrap();

    let missing_wallet = xpub_only_wallet_metadata();
    let missing_record_id = cove_cspp::backup_data::wallet_record_id(missing_wallet.id.as_ref());
    globals
        .cloud
        .set_wallet_files(namespace, vec![wallet_filename_from_record_id(&missing_record_id)]);

    let operation = new_restore_operation_for_test(&manager).await;
    let error = operation.restore_from_cloud_backup(&manager).await.unwrap_err();

    assert!(matches!(
        error,
        CloudBackupError::Internal(message) if message == "all wallets failed to restore"
    ));

    assert_eq!(
        Database::global().cloud_backup_state.get().unwrap().status(),
        PersistedCloudBackupStatus::Disabled
    );
}

#[tokio::test(flavor = "current_thread")]
async fn unreadable_hot_wallet_keychain_items_stop_identity_collection() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    reset_cloud_backup_test_state(&manager, globals);

    let wallet = hot_wallet_with_surviving_keychain_items();
    Database::global()
        .wallets()
        .save_all_wallets(wallet.network, wallet.wallet_mode, vec![wallet.clone()])
        .unwrap();
    let mnemonic_key = format!("{}{}", wallet.id, crate::test_support::WALLET_MNEMONIC_KEY_SUFFIX);
    let descriptor_key = format!("{}::wallet_public_descriptor", wallet.id);

    // an unreadable secret must not turn the wallet into one that cannot sign
    globals.keychain.fail_reads_for(mnemonic_key.as_str());
    let unreadable_secret = crate::wallet_identity::collect_existing_wallet_identities();
    globals.keychain.clear_read_failures();
    assert!(unreadable_secret.is_err(), "unreadable secret was treated as missing");

    // without a secret, unreadable descriptors must not narrow the match to the wallet ID
    assert!(Keychain::global().delete_wallet_secret(&wallet.id));
    globals.keychain.fail_reads_for(descriptor_key.as_str());
    let unreadable_descriptors = crate::wallet_identity::collect_existing_wallet_identities();
    globals.keychain.clear_read_failures();
    assert!(unreadable_descriptors.is_err(), "unreadable descriptors fell back to the wallet ID");

    assert!(crate::wallet_identity::collect_existing_wallet_identities().is_ok());
}

/// A hot wallet whose keychain items survived an app reinstall that removed the database
fn hot_wallet_with_surviving_keychain_items() -> WalletMetadata {
    use crate::wallet_secret::WalletSecretExt as _;

    let mut metadata = WalletMetadata::preview_new();
    metadata.wallet_type = WalletType::Hot;

    // a seed of its own, so this wallet cannot be mistaken for the xpub-only fixture
    let mnemonic =
        bip39::Mnemonic::parse("zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo wrong").unwrap();
    let secret = cove_device::keychain::WalletSecret::Mnemonic(mnemonic);
    let xpub = secret.xpub(metadata.network);
    let descriptors = secret.clone().into_descriptors(metadata.network, metadata.address_type);
    let keychain = Keychain::global();

    // the identity set treats two wallets with one fingerprint as duplicates
    metadata.master_fingerprint =
        Some(Arc::new(crate::wallet::fingerprint::Fingerprint::from(xpub.fingerprint())));
    keychain.save_wallet_xpub(&metadata.id, xpub).unwrap();
    keychain
        .save_public_descriptor(
            &metadata.id,
            descriptors.external.extended_descriptor.clone(),
            descriptors.internal.extended_descriptor,
        )
        .unwrap();
    keychain.save_wallet_secret(&metadata.id, secret).unwrap();

    metadata
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_after_reinstall_adopts_surviving_keychain_items() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &[7; 32], &[9; 32]).unwrap();
    globals
        .cloud
        .set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted_master).unwrap());
    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(&master_key).unwrap();

    let hot_wallet = hot_wallet_with_surviving_keychain_items();
    let xpub_wallet = xpub_only_wallet_metadata();
    Keychain::global()
        .save_wallet_xpub(&xpub_wallet.id, sample_xpub(&xpub_wallet).parse().unwrap())
        .unwrap();

    let mut wallet_files = Vec::new();
    for wallet in [&hot_wallet, &xpub_wallet] {
        let record_id = cove_cspp::backup_data::wallet_record_id(wallet.id.as_ref());
        // this fixture keeps the keychain items, which is what a reinstall leaves behind
        globals.cloud.set_wallet_backup(
            namespace.clone(),
            record_id.clone(),
            encrypted_reinstalled_wallet_backup_bytes(wallet, &master_key, "reinstall-revision", 2)
                .await,
        );
        wallet_files.push(wallet_filename_from_record_id(&record_id));
    }
    globals.cloud.set_wallet_files(namespace, wallet_files);

    let before =
        [raw_wallet_keychain_entries(&hot_wallet.id), raw_wallet_keychain_entries(&xpub_wallet.id)];

    let operation = new_restore_operation_for_test(&manager).await;
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();

    assert_eq!(
        (report.wallets_restored, report.wallets_failed, report.failed_wallet_errors.clone()),
        (2, 0, Vec::new())
    );
    assert_eq!(
        [raw_wallet_keychain_entries(&hot_wallet.id), raw_wallet_keychain_entries(&xpub_wallet.id),],
        before
    );
    for wallet in [&hot_wallet, &xpub_wallet] {
        assert!(
            Database::global()
                .wallets()
                .get(&wallet.id, wallet.network, wallet.wallet_mode)
                .unwrap()
                .is_some()
        );
    }

    // a restore only starts while backup is off, so the second run finds the wallets the first
    // one restored already on the device
    Database::global().cloud_backup_state.set(&PersistedCloudBackupState::Disabled).unwrap();
    let second_operation = new_restore_operation_for_test(&manager).await;
    let second_report = second_operation.restore_from_cloud_backup(&manager).await.unwrap();

    assert_eq!(second_report.wallets_restored, 0);
    assert_eq!(second_report.wallets_failed, 0);
}

/// Stores a master key for a new namespace, locally and in the fake cloud, as a backup made on
/// this device before a reinstall would have
fn seed_restorable_namespace(globals: &TestGlobals) -> cove_cspp::master_key::MasterKey {
    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &[7; 32], &[9; 32]).unwrap();
    globals.cloud.set_master_key_backup(namespace, serde_json::to_vec(&encrypted_master).unwrap());
    cove_cspp::Cspp::new(Keychain::global().clone()).save_master_key(&master_key).unwrap();

    master_key
}

/// Uploads `wallet`'s backup to the fake cloud, then removes its local data the way a reinstall
/// does, leaving only its keychain items
async fn back_up_then_reinstall(
    globals: &TestGlobals,
    master_key: &cove_cspp::master_key::MasterKey,
    wallet: &WalletMetadata,
) {
    let namespace = master_key.namespace_id();
    let record_id = cove_cspp::backup_data::wallet_record_id(wallet.id.as_ref());
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        record_id.clone(),
        encrypted_reinstalled_wallet_backup_bytes(wallet, master_key, "reinstall-revision", 2)
            .await,
    );
    globals.cloud.set_wallet_files(namespace, vec![wallet_filename_from_record_id(&record_id)]);
}

// the reported failure: a wallet imported from its descriptor stores the descriptor's account
// xpub and keeps it once its seed is added, so after a reinstall a restore that compared it to
// the master xpub refused the wallet on every retry
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_after_reinstall_brings_back_a_wallet_whose_seed_was_added_after_import() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    reset_cloud_backup_test_state(&manager, globals);
    let master_key = seed_restorable_namespace(globals);

    let network = crate::network::Network::Signet;
    Database::global().global_config.set_selected_network(network).unwrap();
    let mnemonic =
        bip39::Mnemonic::parse("zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo wrong").unwrap();
    let export = crate::wallet::test_support::public_descriptor_export(&mnemonic, network);
    let imported = crate::wallet::Wallet::try_new_persisted_from_xpub(export).unwrap().metadata;
    let upgraded = crate::manager::import_wallet_manager::import_mnemonic_with_target(
        mnemonic,
        network,
        imported.wallet_mode,
    )
    .unwrap();
    assert_eq!((upgraded.id.clone(), upgraded.wallet_type), (imported.id.clone(), WalletType::Hot));

    back_up_then_reinstall(globals, &master_key, &upgraded).await;
    Database::global().wallets.delete(&upgraded.id).unwrap();
    let before = raw_wallet_keychain_entries(&upgraded.id);

    let operation = new_restore_operation_for_test(&manager).await;
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();

    assert_eq!(
        (report.wallets_restored, report.wallets_failed, report.failed_wallet_errors),
        (1, 0, Vec::new())
    );
    assert_eq!(raw_wallet_keychain_entries(&upgraded.id), before);
    let restored = Database::global()
        .wallets()
        .get(&upgraded.id, network, upgraded.wallet_mode)
        .unwrap()
        .expect("the wallet comes back under its own id");
    assert_eq!(restored.wallet_type, WalletType::Hot);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_moves_a_wallet_beside_keychain_data_it_cannot_adopt() {
    use crate::mnemonic::MnemonicExt as _;

    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    reset_cloud_backup_test_state(&manager, globals);
    let master_key = seed_restorable_namespace(globals);

    let wallet = xpub_only_wallet_metadata();
    Keychain::global().save_wallet_xpub(&wallet.id, sample_xpub(&wallet).parse().unwrap()).unwrap();
    back_up_then_reinstall(globals, &master_key, &wallet).await;

    // the surviving keychain xpub belongs to another seed, so it cannot be adopted
    let unrelated_xpub =
        bip39::Mnemonic::parse("zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo wrong")
            .unwrap()
            .xpub(wallet.network.into());
    Keychain::global().save_wallet_xpub(&wallet.id, unrelated_xpub).unwrap();
    let before = raw_wallet_keychain_entries(&wallet.id);

    let operation = new_restore_operation_for_test(&manager).await;
    let report = operation.restore_from_cloud_backup(&manager).await.unwrap();

    assert_eq!((report.wallets_restored, report.wallets_failed), (1, 0));
    assert_eq!(raw_wallet_keychain_entries(&wallet.id), before);

    let wallets = Database::global().wallets().get_all(wallet.network, wallet.wallet_mode).unwrap();
    let [restored] = wallets.as_slice() else {
        panic!("expected exactly the restored wallet, found {wallets:?}");
    };
    assert_ne!(restored.id, wallet.id);
    assert_eq!(
        Keychain::global().get_wallet_xpub(&restored.id).unwrap().map(|xpub| xpub.to_string()),
        Some(sample_xpub(&wallet))
    );

    // the backup's record describes the old wallet id, so the restored wallet uploads its own
    let restored_row = Database::global()
        .cloud_blob_sync_states
        .get(&cove_cspp::backup_data::wallet_record_id(restored.id.as_ref()))
        .unwrap();
    assert!(
        matches!(&restored_row, Some(row) if row.is_dirty()),
        "restored wallet should be queued for upload, found {restored_row:?}"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_reports_an_unreadable_keychain_when_every_wallet_hits_it() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    reset_cloud_backup_test_state(&manager, globals);
    let master_key = seed_restorable_namespace(globals);

    let wallet = xpub_only_wallet_metadata();
    Keychain::global().save_wallet_xpub(&wallet.id, sample_xpub(&wallet).parse().unwrap()).unwrap();
    back_up_then_reinstall(globals, &master_key, &wallet).await;
    let before = raw_wallet_keychain_entries(&wallet.id);

    // a locked device cannot read the keychain, so nothing may be written until it can
    let xpub_key = format!("{}{}", wallet.id, crate::test_support::WALLET_XPUB_KEY_SUFFIX);
    globals.keychain.fail_reads_for(xpub_key.as_str());
    let operation = new_restore_operation_for_test(&manager).await;
    let error = operation.restore_from_cloud_backup(&manager).await.unwrap_err();
    globals.keychain.clear_read_failures();

    assert!(matches!(error, CloudBackupError::LocalKeychainUnavailable));
    assert_eq!(raw_wallet_keychain_entries(&wallet.id), before);
    assert_eq!(
        Database::global().cloud_backup_state.get().unwrap().status(),
        PersistedCloudBackupStatus::Disabled
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_current_upload_can_be_read_only_under_its_stored_record_id() {
    use crate::manager::cloud_backup_manager::wallets::{
        PreparedWalletBackup, WalletBackupReadError, WalletBackupReader, WalletUpload,
    };

    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    reset_cloud_backup_test_state(&manager, globals);

    let key = cove_cspp::master_key::MasterKey::generate();
    let namespace = key.namespace_id();
    let critical_key = zeroize::Zeroizing::new(key.critical_data_key());
    let metadata = xpub_only_wallet_metadata();
    let entry = wallet_entry_with_labels(&metadata, None);
    let prepared = PreparedWalletBackup {
        record_id: wallet_record_id(metadata.id.as_ref()),
        revision_hash: entry.content_revision_hash.clone(),
        metadata,
        entry,
    };

    let upload = WalletUpload::encrypt(&prepared, &namespace, &critical_key).unwrap();
    let (canonical, bytes) = upload.into_parts();
    let renamed = wallet_record_id("other");
    globals.cloud.set_wallet_backup(namespace.clone(), canonical.clone(), bytes.clone());
    globals.cloud.set_wallet_backup(namespace.clone(), renamed.clone(), bytes);
    let reader = WalletBackupReader::with_critical_key(
        CloudStorage::global_explicit_client(),
        namespace,
        critical_key,
    );

    assert_eq!(reader.download(&canonical).await.unwrap().metadata.id, prepared.metadata.id);
    assert!(matches!(reader.read(&renamed).await, Err(WalletBackupReadError::Parse(_))));
}

#[tokio::test(flavor = "current_thread")]
async fn a_renamed_record_restores_but_only_its_own_location_confirms() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    for renamed in [true, false] {
        configure_enabled_cloud_backup(&manager, globals, 0);
        let key = cove_cspp::Cspp::new(Keychain::global().clone())
            .load_master_key_from_store()
            .unwrap()
            .unwrap();
        let namespace = key.namespace_id();
        let wallet = xpub_only_wallet_metadata();
        let canonical = wallet_record_id(wallet.id.as_ref());
        let downloaded = if renamed { wallet_record_id("other") } else { canonical.clone() };
        let entry = wallet_entry_with_labels(&wallet, None);
        globals.cloud.set_wallet_backup(
            namespace,
            downloaded.clone(),
            encrypted_wallet_backup_bytes_for_entry(&entry, &key, 1),
        );

        let outcome = manager
            .do_restore_cloud_wallet(
                &unowned_writes(&manager, CloudBackupExclusiveOperation::RestoreCloudWallet),
                &downloaded,
                permit(PermitIntent::RestoreCloudWallet),
            )
            .await
            .unwrap();
        assert!(matches!(outcome, WalletRestoreOutcome::Restored { .. }));
        let row = Database::global().cloud_blob_sync_states.get(&canonical).unwrap().unwrap();

        if renamed {
            assert!(row.is_dirty(), "{row:?}");
        } else {
            assert!(matches!(row.state, PersistedCloudBlobState::Confirmed(_)));
        }
    }
}
