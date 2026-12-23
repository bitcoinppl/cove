use super::*;
use crate::database::cloud_backup::{CloudBlobConfirmedState, PersistedBackupVerificationState};
use crate::database::wallet_data::wallet_data_storage_gate;
use crate::manager::cloud_backup_manager::CloudBackupFailureReason;
use crate::manager::cloud_backup_manager::DriveAccountSwitchPlatformResult;
use crate::manager::cloud_backup_manager::owner::operation::OperationId;
use crate::manager::cloud_backup_manager::pending::test_support::{
    HeldVerifierPass, hold_verifier_pass,
};
use crate::manager::cloud_backup_manager::wallets::prepare_wallet_backup;
use crate::test_support::loaded_host_wait;
use cove_tokio::FutureTimeoutExt as _;
use futures::FutureExt as _;

#[tokio::test(flavor = "current_thread")]
async fn pending_upload_state_changes_do_not_dismiss_verification_prompt() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 3);

    manager.backup_new_wallet(xpub_only_wallet_metadata());

    supervisor_checkpoint(&manager).await;
    assert_eq!(manager.model_snapshot().root_prompt, CloudBackupRootPrompt::Verification);

    manager.reconcile_pending_upload_verification(PendingUploadVerificationState::Confirming);
    assert_eq!(manager.model_snapshot().root_prompt, CloudBackupRootPrompt::Verification);

    manager.reconcile_pending_upload_verification(
        PendingUploadVerificationState::BlockedOnAuthorization,
    );
    assert_eq!(manager.model_snapshot().root_prompt, CloudBackupRootPrompt::Verification);

    manager.reconcile_pending_upload_verification(PendingUploadVerificationState::Idle);
    let state = manager.model_snapshot();
    assert_eq!(state.root_prompt, CloudBackupRootPrompt::Verification);
    assert!(matches!(
        state.verification_presentation,
        CloudBackupVerificationPresentation::NeedsDecision {
            reason: CloudBackupVerificationReason::BackupChanged,
            ..
        }
    ));

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn verification_prompt_restored_when_pending_upload_idle_hides_persisted_decision() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 3);

    manager.backup_new_wallet(xpub_only_wallet_metadata());

    supervisor_checkpoint(&manager).await;
    manager.reconcile_verification_presentation(CloudBackupVerificationPresentation::Hidden {
        source: Some(CloudBackupVerificationSource::Settings),
    });
    assert_eq!(manager.state.read().snapshot().root_prompt, CloudBackupRootPrompt::None);

    manager.reconcile_pending_upload_verification(PendingUploadVerificationState::Idle);

    let state = manager.model_snapshot();
    assert_eq!(state.root_prompt, CloudBackupRootPrompt::Verification);
    assert!(matches!(
        state.verification_presentation,
        CloudBackupVerificationPresentation::NeedsDecision {
            reason: CloudBackupVerificationReason::BackupChanged,
            ..
        }
    ));

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn dismiss_verification_prompt_hides_pending_decision() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 3);

    manager.backup_new_wallet(xpub_only_wallet_metadata());

    supervisor_checkpoint(&manager).await;
    assert_eq!(manager.model_snapshot().root_prompt, CloudBackupRootPrompt::Verification);

    dispatch_and_wait(&manager, CloudBackupManagerAction::DismissVerificationPrompt).await;

    let state = manager.model_snapshot();
    assert_eq!(state.root_prompt, CloudBackupRootPrompt::None);
    assert!(matches!(
        state.verification_presentation,
        CloudBackupVerificationPresentation::Hidden { .. }
    ));

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn start_verification_with_pending_upload_consumes_prompt_decision() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 3);

    let metadata = xpub_only_wallet_metadata();
    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let record_id = wallet_record_id(metadata.id.as_ref());
    manager.backup_new_wallet(metadata.clone());
    supervisor_checkpoint(&manager).await;
    manager
        .mark_blob_uploaded_pending_confirmation(
            &namespace_id,
            CloudBackupRecordKey::Wallet(metadata.id, record_id),
            "pending-revision".into(),
            cove_util::time::unix_timestamp_secs_or_zero(),
        )
        .unwrap();
    assert_eq!(manager.model_snapshot().root_prompt, CloudBackupRootPrompt::Verification);

    dispatch_and_wait(
        &manager,
        CloudBackupManagerAction::StartVerification(CloudBackupVerificationSource::RootPrompt),
    )
    .await;

    let state = manager.model_snapshot();
    assert_eq!(state.root_prompt, CloudBackupRootPrompt::None);
    assert!(matches!(
        state.verification_presentation,
        CloudBackupVerificationPresentation::BackgroundConfirming(
            CloudBackupVerificationSource::RootPrompt
        )
    ));
    assert_eq!(state.pending_upload_verification, PendingUploadVerificationState::Confirming);

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn pending_upload_verification_blocks_on_cloud_authorization() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = global_manager();
    clear_wallet_upload_runtime_for_test_async(&manager).await;
    configure_enabled_cloud_backup(&manager, globals, 0);

    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    persist_pending_master_key_confirmation(namespace_id.clone(), "pending");
    globals.cloud.set_master_key_backup(namespace_id.clone(), vec![1, 2, 3]);
    globals
        .cloud
        .fail_master_key_download_authorization_required(namespace_id, "authorization required");

    let has_more_pending = verify_pending_uploads_once_for_test_async(&manager).await;

    assert!(has_more_pending);
    assert_eq!(
        manager.model_snapshot().pending_upload_verification,
        PendingUploadVerificationState::BlockedOnAuthorization
    );

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn pending_upload_verification_preserves_newer_dirty_state() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = WalletMetadata::preview_new();
    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    Database::global()
        .cloud_blob_sync_states
        .set(&PersistedCloudBlobSyncState::wallet(
            namespace_id.clone(),
            metadata.id.clone(),
            record_id.clone(),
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
    globals.cloud.set_wallet_backup(namespace_id, record_id.clone(), vec![1, 2, 3]);
    globals.cloud.dirty_wallet_on_next_backup_check(metadata.id.clone());

    let has_more_pending = verify_pending_uploads_once_for_test_async(&manager).await;

    assert!(!has_more_pending);
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&record_id).unwrap(),
        Some(PersistedCloudBlobSyncState { state: PersistedCloudBlobState::Dirty(_), .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn start_verification_dispatch_resumes_pending_upload_verification() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    persist_pending_master_key_confirmation(namespace_id.clone(), "pending");
    manager
        .replace_pending_verification_completion(
            &crate::manager::cloud_backup_manager::owner::lifecycle::test_support::writer(),
            PendingVerificationCompletion::new(
                DeepVerificationReport {
                    master_key_wrapper_repaired: false,
                    local_master_key_repaired: false,
                    credential_recovered: false,
                    wallets_verified: 0,
                    wallet_issues: Default::default(),
                    detail: None,
                },
                namespace_id.clone(),
                vec![PendingVerificationUpload::master_key_wrapper()],
            ),
        )
        .unwrap();
    globals.cloud.set_master_key_backup(namespace_id.clone(), vec![1, 2, 3]);
    globals
        .cloud
        .fail_master_key_download_authorization_required(namespace_id, "authorization required");

    manager.dispatch(CloudBackupManagerAction::StartVerification(
        CloudBackupVerificationSource::Settings,
    ));

    wait_for_test_condition(
        Duration::from_secs(1),
        "expected pending upload verification to pause on authorization",
        || {
            matches!(
                manager.model_snapshot().pending_upload_verification,
                PendingUploadVerificationState::BlockedOnAuthorization
            )
        },
    )
    .await;

    assert!(manager.pending_verification_completion().is_some());
    assert!(!matches!(manager.model_snapshot().verification, VerificationState::Verifying));
}

#[tokio::test(flavor = "current_thread")]
async fn pending_upload_verification_finalizes_awaiting_deep_verify() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let metadata = prepare_deep_verify_with_unsynced_wallet(&manager, globals);
    hold_wallet_upload_confirmation(globals, &metadata).await;
    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());

    let result = deep_verify_for_test(&manager, true).await;

    assert!(matches!(result, DeepVerificationResult::AwaitingUploadConfirmation(_)));
    assert!(manager.pending_verification_completion().is_some());
    assert!(manager.has_pending_cloud_upload_verification());

    globals.cloud.clear_wallet_backup_download_override(&namespace, &record_id);
    let has_more_pending = verify_pending_uploads_once_for_test_async(&manager).await;

    assert!(!has_more_pending);
    assert!(manager.pending_verification_completion().is_none());
    assert_eq!(
        manager.model_snapshot().pending_upload_verification,
        PendingUploadVerificationState::Idle
    );

    match manager.model_snapshot().verification {
        VerificationState::Verified(report) => {
            assert_eq!(report.wallets_verified, 1);
            assert!(report.wallet_issues.is_empty());

            let detail = report.detail.expect("expected verification detail");
            assert_eq!(detail.up_to_date.len(), 1);
            assert!(detail.needs_sync.is_empty());
            assert_eq!(detail.up_to_date[0].record_id, record_id);
        }
        other => {
            panic!("expected verified result after pending upload verification, got {other:?}")
        }
    }

    assert!(!manager.has_pending_cloud_upload_verification());
}

#[tokio::test(flavor = "current_thread")]
async fn pending_upload_verification_keeps_master_key_wrapper_hash_mismatch_pending() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let expected_master_json = vec![1, 2, 3];
    let expected_revision = master_key_wrapper_revision_hash(&expected_master_json);
    persist_pending_master_key_confirmation(namespace_id.clone(), expected_revision);
    globals.cloud.set_master_key_backup(namespace_id.clone(), vec![4, 5, 6]);
    manager
        .replace_pending_verification_completion(
            &crate::manager::cloud_backup_manager::owner::lifecycle::test_support::writer(),
            PendingVerificationCompletion::new(
                DeepVerificationReport {
                    master_key_wrapper_repaired: false,
                    local_master_key_repaired: false,
                    credential_recovered: false,
                    wallets_verified: 0,
                    wallet_issues: Default::default(),
                    detail: None,
                },
                namespace_id,
                vec![PendingVerificationUpload::master_key_wrapper()],
            ),
        )
        .unwrap();

    let has_more_pending = verify_pending_uploads_once_for_test_async(&manager).await;

    assert!(has_more_pending);
    assert!(manager.pending_verification_completion().is_some());
    assert_eq!(
        manager.model_snapshot().pending_upload_verification,
        PendingUploadVerificationState::Confirming
    );
    assert!(matches!(manager.model_snapshot().verification, VerificationState::Idle));
}

#[tokio::test(flavor = "current_thread")]
async fn pending_upload_verification_does_not_read_locally_staged_master_key_as_remote() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let expected_master_json = vec![1, 2, 3];
    let expected_revision = master_key_wrapper_revision_hash(&expected_master_json);
    persist_pending_master_key_confirmation(namespace_id.clone(), expected_revision.clone());
    globals.cloud.set_master_key_backup(namespace_id, expected_master_json);
    globals.cloud.set_uploaded_master_key_pending_confirmation(true);
    let downloads_before = globals.cloud.master_key_download_attempt_count();

    let has_more_pending = verify_pending_uploads_once_for_test_async(&manager).await;

    assert!(has_more_pending);
    assert_eq!(globals.cloud.master_key_download_attempt_count(), downloads_before);

    globals.cloud.set_uploaded_master_key_pending_confirmation(false);
    let has_more_pending = verify_pending_uploads_once_for_test_async(&manager).await;

    assert!(!has_more_pending);
    assert!(globals.cloud.master_key_download_attempt_count() > downloads_before);
    let confirmed = Database::global()
        .cloud_blob_sync_states
        .get(cove_cspp::backup_data::MASTER_KEY_RECORD_ID)
        .unwrap()
        .expect("confirmed master key sync state");
    assert!(matches!(
        confirmed.state,
        PersistedCloudBlobState::Confirmed(CloudBlobConfirmedState { revision_hash, .. })
            if revision_hash == expected_revision
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn pending_upload_verification_expires_stale_completion() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    manager
        .replace_pending_verification_completion(
            &crate::manager::cloud_backup_manager::owner::lifecycle::test_support::writer(),
            PendingVerificationCompletion::new(
                DeepVerificationReport {
                    master_key_wrapper_repaired: false,
                    local_master_key_repaired: false,
                    credential_recovered: false,
                    wallets_verified: 0,
                    wallet_issues: Default::default(),
                    detail: None,
                },
                namespace_id,
                vec![PendingVerificationUpload::master_key_wrapper()],
            ),
        )
        .unwrap();

    let mut state = RustCloudBackupManager::load_persisted_state();
    match &mut state {
        PersistedCloudBackupState::Configured(configured) => {
            configured
                .pending_verification_completion
                .as_mut()
                .expect("pending verification completion")
                .created_at = Some(0);
        }
        other => panic!("expected configured cloud backup state, got {other:?}"),
    }
    Database::global().cloud_backup_state.set(&state).unwrap();

    finalize_pending_verification_for_test(&manager).await;

    assert!(manager.pending_verification_completion().is_none());
    assert_eq!(
        manager.model_snapshot().pending_upload_verification,
        PendingUploadVerificationState::Idle
    );
    match manager.model_snapshot().verification {
        VerificationState::Failed(DeepVerificationFailure::Retry { reason, .. }) => {
            assert_eq!(reason, CloudBackupFailureReason::ConfirmationExpired);
        }
        other => panic!("expected retry failure for stale completion, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn pending_verification_stays_pending_while_the_master_key_is_unreadable() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    manager
        .replace_pending_verification_completion(
            &crate::manager::cloud_backup_manager::owner::lifecycle::test_support::writer(),
            PendingVerificationCompletion::new(
                DeepVerificationReport {
                    master_key_wrapper_repaired: false,
                    local_master_key_repaired: false,
                    credential_recovered: false,
                    wallets_verified: 0,
                    wallet_issues: Default::default(),
                    detail: None,
                },
                namespace_id,
                Vec::new(),
            ),
        )
        .unwrap();
    let verification_before = manager.model_snapshot().verification;

    globals.keychain.fail_reads_for("cspp::v1::master_key");
    finalize_pending_verification_for_test(&manager).await;
    globals.keychain.clear_read_failures();

    assert!(manager.pending_verification_completion().is_some());
    assert_eq!(manager.model_snapshot().verification, verification_before);

    finalize_pending_verification_for_test(&manager).await;
    assert!(manager.pending_verification_completion().is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn pending_upload_verification_refreshes_sync_health_to_all_uploaded() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);
    let master_revision = seed_verifiable_cloud_master_key(globals);

    // marking the uploads starts the manager's own verifier loop, whose first pass would confirm
    // them against the seeded cloud before the Uploading check, so this test holds the pass
    let verifier_pass =
        crate::manager::cloud_backup_manager::pending::test_support::hold_verifier_pass().await;

    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let metadata = xpub_only_wallet_metadata();
    let record_id = wallet_record_id(metadata.id.as_ref());
    persist_xpub_wallets(vec![metadata.clone()]);
    let master_key = cove_cspp::Cspp::new(Keychain::global().clone())
        .load_master_key_from_store()
        .unwrap()
        .unwrap();
    let prepared = crate::manager::cloud_backup_manager::wallets::prepare_wallet_backup(
        &metadata,
        metadata.wallet_mode,
    )
    .await
    .unwrap();

    globals.cloud.set_wallet_backup(
        namespace_id.clone(),
        record_id.clone(),
        encrypted_wallet_backup_bytes(&metadata, &master_key, &prepared.revision_hash, 1).await,
    );
    globals
        .cloud
        .set_wallet_files(namespace_id.clone(), vec![wallet_filename_from_record_id(&record_id)]);
    persist_pending_master_key_confirmation(namespace_id.clone(), master_revision);
    manager
        .mark_blob_uploaded_pending_confirmation(
            &namespace_id,
            CloudBackupRecordKey::Wallet(metadata.id, record_id.clone()),
            prepared.revision_hash.clone(),
            cove_util::time::unix_timestamp_secs_or_zero(),
        )
        .unwrap();
    manager
        .replace_pending_verification_completion(
            &crate::manager::cloud_backup_manager::owner::lifecycle::test_support::writer(),
            PendingVerificationCompletion::new(
                DeepVerificationReport {
                    master_key_wrapper_repaired: false,
                    local_master_key_repaired: false,
                    credential_recovered: false,
                    wallets_verified: 0,
                    wallet_issues: Default::default(),
                    detail: None,
                },
                namespace_id,
                vec![
                    PendingVerificationUpload::master_key_wrapper(),
                    PendingVerificationUpload::new(record_id, prepared.revision_hash),
                ],
            ),
        )
        .unwrap();

    assert_eq!(manager.compute_sync_health().await, CloudSyncHealth::Uploading,);

    let verification = verifier_pass.verify_once(&manager).await;

    assert_eq!(verification, PendingUploadVerificationState::Idle);
    assert!(manager.pending_verification_completion().is_none());
    assert_eq!(manager.compute_sync_health().await, CloudSyncHealth::AllUploaded,);

    let deadline = LoadedHostDeadline::after(Duration::from_millis(200));
    while !deadline.has_passed() {
        if manager.model_snapshot().sync_health == CloudSyncHealth::AllUploaded {
            break;
        }

        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(manager.model_snapshot().sync_health, CloudSyncHealth::AllUploaded);

    // the manager's loop is waiting for the held pass on the process-wide runtime, so release it
    // and let that loop stop before the test lock lets another test share the upload rows
    drop(verifier_pass);
    wait_for_background_refreshes(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn pending_upload_verification_survives_restart() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let metadata = prepare_deep_verify_with_unsynced_wallet(&manager, globals);
    hold_wallet_upload_confirmation(globals, &metadata).await;
    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());

    let result = deep_verify_for_test(&manager, true).await;

    assert!(matches!(result, DeepVerificationResult::AwaitingUploadConfirmation(_)));
    assert!(manager.pending_verification_completion().is_some());

    shut_down_manager_for_restart(manager).await;
    let restarted_manager = init_manager();

    assert!(restarted_manager.pending_verification_completion().is_some());
    restarted_manager.sync_persisted_state();
    globals.cloud.clear_wallet_backup_download_override(&namespace, &record_id);
    let has_more_pending = verify_pending_uploads_once_for_test_async(&restarted_manager).await;

    assert!(!has_more_pending);
    assert!(restarted_manager.pending_verification_completion().is_none());
    match restarted_manager.model_snapshot().verification {
        VerificationState::Verified(report) => {
            assert_eq!(report.wallets_verified, 1);
            assert!(report.wallet_issues.is_empty());

            let detail = report.detail.expect("expected verification detail");
            assert_eq!(detail.up_to_date.len(), 1);
            assert!(detail.needs_sync.is_empty());
            assert_eq!(detail.up_to_date[0].record_id, record_id);
        }
        other => {
            panic!("expected verified result after restart, got {other:?}")
        }
    }
    assert!(!restarted_manager.has_pending_cloud_upload_verification());
}

// the upload starts the verifier loop, which is the only thing that runs passes in the app. The
// loop reads silently and deep verification doesn't, so holding the next silent read parks the
// loop's pass; the test answers each read and checks the state between passes without running a
// pass itself
#[tokio::test(flavor = "current_thread")]
async fn pending_upload_verification_retries_until_expected_revision_is_readable() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let metadata = prepare_deep_verify_with_unsynced_wallet(&manager, globals);
    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    let master_key = cove_cspp::Cspp::new(Keychain::global().clone())
        .load_master_key_from_store()
        .unwrap()
        .unwrap();
    let current_revision = crate::manager::cloud_backup_manager::wallets::prepare_wallet_backup(
        &metadata,
        metadata.wallet_mode,
    )
    .await
    .unwrap()
    .revision_hash;

    hold_wallet_upload_confirmation(globals, &metadata).await;
    let first_check =
        globals.cloud.gate_next_silent_wallet_backup_download(namespace.clone(), record_id.clone());

    // deep verification finishing while the silent read is held proves it isn't the reader the
    // hold parks
    let result = deep_verify_for_test(&manager, true).await;

    assert!(matches!(result, DeepVerificationResult::AwaitingUploadConfirmation(_)));
    let uploads_after_deep_verify = globals.cloud.wallet_backup_upload_attempt_count();
    wait_until_read_parks(&first_check, "the loop's first pass reads the uploaded wallet").await;

    // the first check reads a stale revision; the loop's next pass parks on its read once the
    // first has persisted
    let second_check =
        globals.cloud.gate_next_silent_wallet_backup_download(namespace.clone(), record_id.clone());
    first_check.release();
    manager.wake_pending_upload_verifier();
    wait_until_read_parks(&second_check, "the loop runs a second pass after a stale read").await;

    assert!(manager.pending_verification_completion().is_some());
    assert!(manager.has_pending_cloud_upload_verification());
    match Database::global().cloud_blob_sync_states.get(&record_id).unwrap() {
        Some(PersistedCloudBlobSyncState {
            state: PersistedCloudBlobState::UploadedPendingConfirmation(pending),
            ..
        }) => assert_eq!(pending.attempt_count, 1, "one stale check, below the re-upload limit"),
        other => panic!("expected the upload still pending confirmation, got {other:?}"),
    }
    assert!(!matches!(
        manager.model_snapshot().verification,
        VerificationState::Verified(_) | VerificationState::Failed(_)
    ));

    globals.cloud.set_wallet_backup_download_override(
        namespace,
        record_id.clone(),
        encrypted_wallet_backup_bytes(&metadata, &master_key, &current_revision, 1).await,
    );
    second_check.release();
    wait_for_background_refreshes(&manager).await;

    // the second check confirmed it, so the limit of 3 checks never sent the wallet up again
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&record_id).unwrap(),
        Some(PersistedCloudBlobSyncState { state: PersistedCloudBlobState::Confirmed(_), .. })
    ));
    assert_eq!(globals.cloud.wallet_backup_upload_attempt_count(), uploads_after_deep_verify);
    assert!(manager.pending_verification_completion().is_none());
    match manager.model_snapshot().verification {
        VerificationState::Verified(report) => {
            assert_eq!(report.wallets_verified, 1);
            assert!(report.wallet_issues.is_empty());
        }
        other => panic!("expected verified result after retry, got {other:?}"),
    }
    assert!(!manager.has_pending_cloud_upload_verification());
}

/// Waits for a pass to park on the held provider read
async fn wait_until_read_parks(read: &MockCloudDownloadGate, what: &str) {
    read.wait_until_blocked()
        .with_timeout(loaded_host_wait(Duration::from_secs(5)))
        .await
        .unwrap_or_else(|_| panic!("{what}"));
}

#[tokio::test(flavor = "current_thread")]
async fn pending_upload_verification_accepts_newer_revision_after_wallet_changes() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let metadata = prepare_deep_verify_with_unsynced_wallet(&manager, globals);
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    globals.cloud.change_wallet_on_next_upload(metadata.id.clone());

    let result = deep_verify_for_test(&manager, true).await;

    assert!(matches!(result, DeepVerificationResult::AwaitingUploadConfirmation(_)));
    assert!(manager.pending_verification_completion().is_some());
    assert!(manager.has_pending_cloud_upload_verification());

    manager.do_upload_wallet_if_dirty(&metadata.id).await.unwrap();

    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&record_id).unwrap(),
        Some(PersistedCloudBlobSyncState {
            state: PersistedCloudBlobState::UploadedPendingConfirmation(_)
                | PersistedCloudBlobState::Confirmed(_),
            ..
        })
    ));

    let has_more_pending = verify_pending_uploads_once_for_test_async(&manager).await;

    assert!(!has_more_pending);
    assert!(manager.pending_verification_completion().is_none());
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&record_id).unwrap(),
        Some(PersistedCloudBlobSyncState { state: PersistedCloudBlobState::Confirmed(_), .. })
    ));

    match manager.model_snapshot().verification {
        VerificationState::Verified(report) => {
            assert_eq!(report.wallets_verified, 1);
            assert!(report.wallet_issues.is_empty());

            let detail = report.detail.expect("expected verification detail");
            assert_eq!(detail.up_to_date.len(), 1);
            assert!(detail.needs_sync.is_empty());
            assert_eq!(detail.up_to_date[0].record_id, record_id);
        }
        other => panic!("expected verified result after newer upload, got {other:?}"),
    }

    assert!(!manager.has_pending_cloud_upload_verification());
}

#[tokio::test(flavor = "current_thread")]
async fn pending_upload_verification_marks_invalid_wallet_json_failed() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let metadata = prepare_deep_verify_with_unsynced_wallet(&manager, globals);
    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());

    hold_wallet_upload_confirmation(globals, &metadata).await;
    let result = deep_verify_for_test(&manager, true).await;

    assert!(matches!(result, DeepVerificationResult::AwaitingUploadConfirmation(_)));
    globals.cloud.clear_wallet_backup_download_override(&namespace, &record_id);
    globals.cloud.set_wallet_backup(namespace, record_id.clone(), b"{".to_vec());

    let has_more_pending = verify_pending_uploads_once_for_test_async(&manager).await;

    assert!(!has_more_pending);
    assert!(manager.pending_verification_completion().is_none());

    match manager.model_snapshot().verification {
        VerificationState::NeedsAttention(report) => {
            assert_eq!(report.wallets_verified, 0);
            assert_eq!(report.wallet_issues.unreadable, 1);
            assert_eq!(report.wallet_issues.unsupported, 0);
        }
        other => {
            panic!("expected needs-attention result after pending verification, got {other:?}")
        }
    }

    assert!(!manager.has_pending_cloud_upload_verification());
}

#[tokio::test(flavor = "current_thread")]
async fn pending_upload_verification_marks_terminal_live_upload_failures_failed() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let metadata = xpub_only_wallet_metadata();
    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());
    persist_xpub_wallets(vec![metadata.clone()]);
    Database::global()
        .cloud_blob_sync_states
        .set(&PersistedCloudBlobSyncState::wallet(
            namespace_id.clone(),
            metadata.id,
            record_id.clone(),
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
    globals.cloud.set_wallet_backup(namespace_id, record_id.clone(), b"{".to_vec());

    let has_more_pending = verify_pending_uploads_once_for_test_async(&manager).await;

    assert!(!has_more_pending);
    assert!(!manager.has_pending_cloud_upload_verification());
    assert!(matches!(
        Database::global().cloud_blob_sync_states.get(&record_id).unwrap(),
        Some(PersistedCloudBlobSyncState {
            state: PersistedCloudBlobState::Failed(CloudBlobFailedState { retryable: false, .. }),
            ..
        })
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn terminally_failed_pending_upload_finishes_verification_without_waiting_for_ttl() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    let metadata = prepare_deep_verify_with_unsynced_wallet(&manager, globals);
    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let record_id = cove_cspp::backup_data::wallet_record_id(metadata.id.as_ref());

    hold_wallet_upload_confirmation(globals, &metadata).await;
    let result = deep_verify_for_test(&manager, true).await;

    assert!(matches!(result, DeepVerificationResult::AwaitingUploadConfirmation(_)));
    assert!(manager.pending_verification_completion().is_some());

    globals.cloud.clear_wallet_backup_download_override(&namespace_id, &record_id);
    CloudStorage::global_silent_client()
        .delete_wallet_backup(namespace_id.clone(), record_id.clone())
        .await
        .unwrap();
    Database::global()
        .cloud_blob_sync_states
        .set(&PersistedCloudBlobSyncState::wallet(
            namespace_id,
            metadata.id,
            record_id.clone(),
            PersistedCloudBlobState::Failed(CloudBlobFailedState {
                revision_hash: Some("rev-1".into()),
                retryable: false,
                error: "terminal upload failure".into(),
                issue: None,
                failed_at: 10,
            }),
        ))
        .unwrap();

    let has_more_pending = verify_pending_uploads_once_for_test_async(&manager).await;

    assert!(!has_more_pending);
    assert!(manager.pending_verification_completion().is_none());
    assert!(!manager.has_pending_cloud_upload_verification());
    match manager.model_snapshot().verification {
        VerificationState::Failed(DeepVerificationFailure::Retry { reason, .. }) => {
            assert_eq!(reason, CloudBackupFailureReason::UploadNotConfirmed);
        }
        other => panic!("expected terminal upload verification failure, got {other:?}"),
    }
}

/// A recovered Enable with nothing to upload settles its confirmation inside the supervisor's
/// handler. That handler never waits on the provider only because the read stays local while the
/// Enable runs: the confirmation has no uploads to check, and its detail refresh skips the
/// provider until the lifecycle leaves Enabling
#[tokio::test(flavor = "current_thread")]
async fn empty_confirmation_reads_no_provider_while_an_enable_runs() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    manager
        .replace_pending_verification_completion(
            &crate::manager::cloud_backup_manager::owner::lifecycle::test_support::writer(),
            PendingVerificationCompletion::new(
                DeepVerificationReport {
                    master_key_wrapper_repaired: false,
                    local_master_key_repaired: false,
                    credential_recovered: false,
                    wallets_verified: 0,
                    wallet_issues: Default::default(),
                    detail: None,
                },
                namespace_id,
                Vec::new(),
            ),
        )
        .unwrap();
    let enable = CloudBackupExclusiveOperationClaim::new(
        CloudBackupExclusiveOperation::Enable,
        OperationId::next(),
    );
    manager.project_exclusive_operation_started(enable);
    let basis = call!(manager.supervisor.evidence_basis_for_confirmation()).await.unwrap();
    let listings = globals.cloud.list_wallet_files_attempt_count();

    let settlement =
        manager.ready_pending_verification_settlement(basis).await.expect("ready settlement");

    assert!(matches!(settlement.result, DeepVerificationResult::Verified(_)));
    assert_eq!(
        globals.cloud.list_wallet_files_attempt_count(),
        listings,
        "the read listed the provider while the Enable ran"
    );
}

/// An upload confirmation read before a wallet change no longer covers the wallet set, so the
/// settle is dropped: the backup stays required to verify and the marker stays for a new read
#[tokio::test(flavor = "current_thread")]
async fn pending_upload_settle_read_before_a_wallet_change_is_dropped() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    manager
        .replace_pending_verification_completion(
            &crate::manager::cloud_backup_manager::owner::lifecycle::test_support::writer(),
            PendingVerificationCompletion::new(
                DeepVerificationReport {
                    master_key_wrapper_repaired: false,
                    local_master_key_repaired: false,
                    credential_recovered: false,
                    wallets_verified: 0,
                    wallet_issues: Default::default(),
                    detail: None,
                },
                namespace_id,
                Vec::new(),
            ),
        )
        .unwrap();

    let basis = call!(manager.supervisor.evidence_basis_for_confirmation()).await.unwrap();
    let settlement =
        manager.ready_pending_verification_settlement(basis).await.expect("ready settlement");

    // the wallet set changes while the confirmation is on its way to the supervisor
    call!(manager.supervisor.require_verification_after_wallet_change(1)).await.unwrap();
    call!(manager.supervisor.settle_pending_verification(settlement)).await.unwrap();

    let PersistedCloudBackupState::Configured(configured) =
        RustCloudBackupManager::load_persisted_state()
    else {
        panic!("expected configured cloud backup state");
    };
    assert!(
        matches!(configured.verification, PersistedBackupVerificationState::Required { .. }),
        "the stale settle verified the changed wallet set: {:?}",
        configured.verification
    );
    assert!(manager.pending_verification_completion().is_some());
}

/// An upload confirmation read before the configuration changed was read from a backup that may
/// no longer be the one configured, such as the same namespace on another Drive account, so the
/// settle is dropped even though the wallet set and the marker are unchanged
#[tokio::test(flavor = "current_thread")]
async fn pending_upload_settle_read_before_a_configuration_change_is_dropped() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    // this test is the verifier pass whose settle goes stale, so it holds the pass the manager's
    // own loop would otherwise run; that loop's settle under the newer configuration is valid
    let _verifier_pass =
        crate::manager::cloud_backup_manager::pending::test_support::hold_verifier_pass().await;
    let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    manager
        .replace_pending_verification_completion(
            &crate::manager::cloud_backup_manager::owner::lifecycle::test_support::writer(),
            PendingVerificationCompletion::new(
                DeepVerificationReport {
                    master_key_wrapper_repaired: false,
                    local_master_key_repaired: false,
                    credential_recovered: false,
                    wallets_verified: 0,
                    wallet_issues: Default::default(),
                    detail: None,
                },
                namespace_id,
                Vec::new(),
            ),
        )
        .unwrap();

    let basis = call!(manager.supervisor.evidence_basis_for_confirmation()).await.unwrap();
    let settlement =
        manager.ready_pending_verification_settlement(basis).await.expect("ready settlement");

    // a Drive account switch starts and rolls back while the confirmation is on its way to the
    // supervisor, which moves the configuration on twice and keeps the marker
    let transition_id = super::account_switch::start_drive_account_switch(&manager).await;
    manager
        .drive_account_switch_platform_result_handled(
            DriveAccountSwitchPlatformResult::AccountUnchanged(transition_id),
        )
        .await;
    manager
        .drive_account_switch_platform_result_handled(DriveAccountSwitchPlatformResult::RolledBack(
            transition_id,
        ))
        .await;
    let marker = manager.pending_verification_completion();
    assert_eq!(marker.as_ref(), Some(&settlement.completion), "the switch replaced the marker");

    call!(manager.supervisor.settle_pending_verification(settlement)).await.unwrap();

    let PersistedCloudBackupState::Configured(configured) =
        RustCloudBackupManager::load_persisted_state()
    else {
        panic!("expected configured cloud backup state");
    };
    assert!(
        !matches!(configured.verification, PersistedBackupVerificationState::Verified { .. }),
        "a settle read under the older configuration verified this one: {:?}",
        configured.verification
    );
    assert!(manager.pending_verification_completion().is_some());
}

/// A wallet whose upload the stored completion names and no row does, as an Enable stopped
/// between the two leaves it
struct InterruptedUpload {
    manager: Arc<RustCloudBackupManager>,
    wallet: WalletMetadata,
    record_id: String,
    revision: String,
    namespace_id: String,
    // the manager's own verifier would record the upload beside the test
    _verifier: HeldVerifierPass,
}

impl InterruptedUpload {
    async fn new(globals: &TestGlobals) -> Self {
        let verifier = hold_verifier_pass().await;
        let manager = init_manager();
        configure_enabled_cloud_backup(&manager, globals, 1);

        let wallet = xpub_only_wallet_metadata();
        persist_xpub_wallets(vec![wallet.clone()]);
        let prepared = prepare_wallet_backup(&wallet, wallet.wallet_mode).await.unwrap();
        let namespace_id = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();

        let interrupted = Self {
            manager,
            wallet,
            record_id: prepared.record_id,
            revision: prepared.revision_hash,
            namespace_id,
            _verifier: verifier,
        };
        interrupted.wait_for_uploads_to(&interrupted.namespace_id);

        assert_eq!(interrupted.row(), None);
        interrupted
    }

    /// Stores the completion of a backup in `namespace_id` that uploaded the wallet
    fn wait_for_uploads_to(&self, namespace_id: &str) {
        let report = DeepVerificationReport {
            master_key_wrapper_repaired: false,
            local_master_key_repaired: false,
            credential_recovered: false,
            wallets_verified: 0,
            wallet_issues: Default::default(),
            detail: None,
        };
        let upload = PendingVerificationUpload::new(self.record_id.clone(), self.revision.clone());

        self.manager
            .replace_pending_verification_completion(
                &crate::manager::cloud_backup_manager::owner::lifecycle::test_support::writer(),
                PendingVerificationCompletion::new(report, namespace_id.to_owned(), vec![upload]),
            )
            .unwrap();
    }

    fn row(&self) -> Option<PersistedCloudBlobSyncState> {
        Database::global().cloud_blob_sync_states.get(&self.record_id).unwrap()
    }

    fn row_in(
        &self,
        namespace_id: &str,
        state: PersistedCloudBlobState,
    ) -> PersistedCloudBlobSyncState {
        PersistedCloudBlobSyncState::wallet(
            namespace_id.to_owned(),
            self.wallet.id.clone(),
            self.record_id.clone(),
            state,
        )
    }

    fn dirty_row(&self, changed_at: u64) -> PersistedCloudBlobSyncState {
        self.row_in(
            &self.namespace_id,
            PersistedCloudBlobState::Dirty(CloudBlobDirtyState { changed_at }),
        )
    }

    /// Records a change to the wallet at second 7, as editing it does
    fn change_wallet(&self) {
        Database::global()
            .cloud_blob_sync_states
            .record_wallet_change(self.namespace_id.clone(), self.wallet.id.clone(), 7)
            .unwrap();
    }

    /// Runs `landing` while the wallet is being read to record its upload
    async fn record_while(&self, landing: impl FnOnce()) {
        self.while_reading_wallet(self.manager.record_uploads_missing_blob_rows(), landing).await;
    }

    /// Runs `landing` once `work` has started to read the wallet, then lets `work` finish
    async fn while_reading_wallet<T>(
        &self,
        work: impl Future<Output = T>,
        landing: impl FnOnce(),
    ) -> T {
        tokio::pin!(work);

        {
            // the wallet's labels open on another thread, which can finish before the first poll
            // looks unless it is held here
            let gate = wallet_data_storage_gate(&self.wallet.id);
            let _reading = gate.lock();

            assert!(work.as_mut().now_or_never().is_none());
            landing();
        }

        work.await
    }
}

#[tokio::test(flavor = "current_thread")]
async fn an_interrupted_upload_is_recorded_from_its_completion() {
    let _guard = async_test_lock().lock().await;
    let upload = InterruptedUpload::new(test_globals()).await;

    upload.record_while(|| {}).await;

    let row = upload.row().expect("the upload is recorded");
    assert_eq!(row.namespace_id, upload.namespace_id);
    assert!(matches!(
        row.state,
        PersistedCloudBlobState::UploadedPendingConfirmation(state)
            if state.revision_hash == upload.revision
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn recording_an_interrupted_upload_keeps_a_change_made_meanwhile() {
    let _guard = async_test_lock().lock().await;
    let upload = InterruptedUpload::new(test_globals()).await;

    upload.record_while(|| upload.change_wallet()).await;

    assert_eq!(upload.row(), Some(upload.dirty_row(7)));
}

#[tokio::test(flavor = "current_thread")]
async fn recording_an_interrupted_upload_keeps_a_newer_backups_row() {
    let _guard = async_test_lock().lock().await;
    let upload = InterruptedUpload::new(test_globals()).await;
    let uploaded = upload.row_in(
        "newer-namespace",
        PersistedCloudBlobState::UploadedPendingConfirmation(
            CloudBlobUploadedPendingConfirmationState {
                revision_hash: upload.revision.clone(),
                uploaded_at: 7,
                attempt_count: 0,
                last_checked_at: None,
            },
        ),
    );

    // the newer backup commits its completion first, so its row may still be missing
    upload.record_while(|| upload.wait_for_uploads_to("newer-namespace")).await;
    assert_eq!(upload.row(), None);

    upload.wait_for_uploads_to(&upload.namespace_id);
    upload.record_while(|| Database::global().cloud_blob_sync_states.set(&uploaded).unwrap()).await;
    assert_eq!(upload.row(), Some(uploaded));
}

#[tokio::test(flavor = "current_thread")]
async fn recording_an_interrupted_upload_stops_at_a_turn_off() {
    let _guard = async_test_lock().lock().await;
    let upload = InterruptedUpload::new(test_globals()).await;
    let state = &Database::global().cloud_backup_state;
    let PersistedCloudBackupState::Configured(configured) = state.get().unwrap() else {
        panic!("Cloud Backup is configured");
    };

    // the record of a Turn Off in progress still carries the completion
    let disabling =
        PersistedCloudBackupState::disabling_transition(PersistedDisablingCloudBackup {
            previous_configured: configured.clone(),
            namespace_id: upload.namespace_id.clone(),
            disposition: PersistedDisableDisposition::DeleteRemote,
            disable_generation: 1,
            delete_started_at: None,
            try_again_failed: false,
            other_namespace_ids: Default::default(),
            started_at: 1,
            last_error: None,
            retry_after: None,
        });
    assert!(disabling.pending_verification_completion().is_some());
    upload.record_while(|| state.set(&disabling).unwrap()).await;
    assert_eq!(upload.row(), None);

    state.set(&PersistedCloudBackupState::Configured(configured)).unwrap();
    upload.record_while(|| state.set(&PersistedCloudBackupState::Disabled).unwrap()).await;
    assert_eq!(upload.row(), None);
}

/// The rows of a finished Enable are marked beside wallet changes too
#[tokio::test(flavor = "current_thread")]
async fn marking_a_wallet_uploaded_keeps_a_change_made_meanwhile() {
    let _guard = async_test_lock().lock().await;
    let upload = InterruptedUpload::new(test_globals()).await;
    let table = &Database::global().cloud_blob_sync_states;
    let confirmed = upload.row_in(
        &upload.namespace_id,
        PersistedCloudBlobState::Confirmed(CloudBlobConfirmedState {
            revision_hash: upload.revision.clone(),
            confirmed_at: 1,
        }),
    );

    // a second change in the same second still writes a row of its own
    let changed_before = upload.dirty_row(7);
    for (before, changed_at) in [(None, 7), (Some(confirmed), 7), (Some(changed_before), 8)] {
        table.delete(&upload.record_id).unwrap();
        if let Some(before) = &before {
            table.set(before).unwrap();
        }

        let marking = upload.manager.mark_wallet_uploaded_pending_confirmation_if_revision_current(
            &upload.namespace_id,
            upload.wallet.id.clone(),
            upload.record_id.clone(),
            upload.revision.clone(),
            1,
        );
        upload.while_reading_wallet(marking, || upload.change_wallet()).await.unwrap();

        let changed = upload.dirty_row(changed_at);
        assert_eq!(upload.row(), Some(changed), "the row before was {before:?}");
    }
}
