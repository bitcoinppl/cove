use super::*;
use crate::manager::cloud_backup_manager::cloud_folders::{CloudFolders, WrapperRead};
use crate::manager::cloud_backup_manager::wallets::{Unopened, UnopenedReason};
use crate::manager::onboarding_manager::{
    CloudCheckIssue, CloudCheckOutcome, determine_cloud_check_outcome, inspect_cloud_restore_backup,
};
use cove_cspp::backup_data::MASTER_KEY_RECORD_ID;
use std::sync::atomic::{AtomicBool, Ordering};

#[tokio::test(flavor = "current_thread")]
async fn enable_uses_one_wrapper_download_per_namespace() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);
    seed_master_key_wrapper(globals, &[7; 32], &[9; 32], 1);
    seed_master_key_wrapper(globals, &[8; 32], &[9; 32], 2);

    let preparation = manager
        .prepare_enable(CloudBackupEnableContext::settings_manual(), permit(PermitIntent::Enable))
        .await
        .unwrap();

    assert!(matches!(preparation, CloudBackupEnablePreparation::ExistingPasskeyFailed { .. }));
    assert_eq!(globals.cloud.master_key_download_attempt_count(), 2);
}

/// A passkey saved on another device that hasn't synced here yet leaves discovery with nothing to
/// offer, which says the passkey wasn't found rather than that it opened nothing
#[tokio::test(flavor = "current_thread")]
async fn enable_without_a_passkey_on_this_device_says_it_found_none() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);
    seed_master_key_wrapper(globals, &[7; 32], &[9; 32], 1);
    globals.passkey.set_discover_result(Err(PasskeyError::NoCredentialFound));

    let preparation = manager
        .prepare_enable(CloudBackupEnableContext::settings_manual(), permit(PermitIntent::Enable))
        .await
        .unwrap();

    let CloudBackupEnablePreparation::ExistingPasskeyFailed { error, .. } = preparation else {
        panic!("a device with no passkey should say Enable found none to open the backup");
    };
    assert_eq!(
        error.reader_message(),
        CloudBackupError::from(PasskeyError::NoCredentialFound).reader_message()
    );
    assert_ne!(error.reader_message(), CloudBackupError::PasskeyMismatch.reader_message());
}

/// A namespace folder whose master key wrapper isn't there, as one still syncing or a setup that
/// stopped before its upload leaves it
/// Why the match opened nothing and whether a master key was still uploading, or `None` when it
/// opened a backup or the user declined
fn unopened(outcome: NamespaceMatchOutcome) -> Option<(UnopenedReason, bool)> {
    let NamespaceMatchOutcome::Unopened(Unopened { reason, uploading }) = outcome else {
        return None;
    };
    Some((reason, uploading))
}

/// What a fresh Enable confirms before creating a new backup beside `namespaces`
async fn existing_backup(namespaces: &[String]) -> CloudBackupExistingBackup {
    CloudFolders::read(
        &CloudStorage::global_explicit_client(),
        namespaces,
        WrapperRead::Uploaded,
        &AtomicBool::default(),
    )
    .await
    .unwrap()
    .existing_backup()
}

fn seed_namespace_without_master_key(globals: &TestGlobals) -> String {
    let namespace = cove_cspp::master_key::MasterKey::generate().namespace_id();
    globals.cloud.set_wallet_files(namespace.clone(), Vec::new());
    namespace
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_without_master_key_files_reports_no_backup_files() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let namespaces =
        [seed_namespace_without_master_key(globals), seed_namespace_without_master_key(globals)];
    let matcher = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::Enable),
    );

    let outcome = matcher.match_namespaces(&namespaces).await.unwrap();
    assert_eq!(unopened(outcome), Some((UnopenedReason::NoBackupFiles, false)));
    assert_eq!(globals.passkey.discover_count(), 0, "asked for a passkey with nothing to open");

    let existing = existing_backup(&namespaces).await;
    assert_eq!(existing, CloudBackupExistingBackup::FilesUnavailable);
}

/// Onboarding's backup check reads the listed folders through the classification Enable reads,
/// so the two agree on whether a backup is there, except that onboarding downloads a wrapper
/// whose upload isn't confirmed
#[tokio::test(flavor = "current_thread")]
async fn onboarding_and_enable_read_the_same_folders() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();
    let cloud = CloudStorage::global_explicit_client();
    let onboarding_check = || {
        determine_cloud_check_outcome(|| inspect_cloud_restore_backup(cloud.clone()), |_| async {})
    };

    assert_eq!(onboarding_check().await, CloudCheckOutcome::NoBackupConfirmed);

    // a folder without its master key is files still unavailable to both
    let missing = seed_namespace_without_master_key(globals);
    assert_eq!(
        onboarding_check().await,
        CloudCheckOutcome::Inconclusive(CloudCheckIssue::BackupMetadataPending)
    );
    assert_eq!(
        existing_backup(std::slice::from_ref(&missing)).await,
        CloudBackupExistingBackup::FilesUnavailable
    );

    // onboarding's silent check counts a wrapper it can download whatever its upload state reads,
    // while Enable waits for the upload before offering a passkey for it
    let uploading = seed_master_key_wrapper(globals, &[7; 32], &[9; 32], 1);
    globals.cloud.set_master_key_upload_pending(uploading.clone());
    assert!(matches!(onboarding_check().await, CloudCheckOutcome::BackupFound(_)));
    assert_eq!(
        existing_backup(&[missing.clone(), uploading.clone()]).await,
        CloudBackupExistingBackup::FilesUnavailable
    );

    // a readable wrapper beside them is a backup to both
    let readable = seed_master_key_wrapper(globals, &[8; 32], &[9; 32], 2);
    assert!(matches!(onboarding_check().await, CloudCheckOutcome::BackupFound(_)));
    assert!(matches!(
        existing_backup(&[missing, uploading.clone(), readable]).await,
        CloudBackupExistingBackup::Readable { .. }
    ));

    // the silent check never asks for authorization, so a folder that needs it leaves the others'
    // wrappers a backup to offer
    globals.cloud.fail_master_key_download_authorization_required(uploading, "authorization");
    assert!(matches!(onboarding_check().await, CloudCheckOutcome::BackupFound(_)));
}

#[tokio::test(flavor = "current_thread")]
async fn readable_wrapper_beside_missing_one_is_an_existing_backup() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let missing = seed_namespace_without_master_key(globals);
    let readable = seed_master_key_wrapper(globals, &[7; 32], &[9; 32], 1);

    let existing = existing_backup(&[missing, readable]).await;
    assert!(matches!(existing, CloudBackupExistingBackup::Readable { .. }));
}

#[tokio::test(flavor = "current_thread")]
async fn pending_wrapper_beside_missing_one_has_no_backup_files_yet() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let missing = seed_namespace_without_master_key(globals);
    let pending = seed_master_key_wrapper(globals, &[7; 32], &[9; 32], 1);
    globals.cloud.set_uploaded_master_key_pending_confirmation(true);
    let matcher = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::Enable),
    );

    let outcome = matcher.match_namespaces(&[missing.clone(), pending.clone()]).await.unwrap();
    assert_eq!(unopened(outcome), Some((UnopenedReason::NoBackupFiles, true)));

    // a wrapper still uploading gives a passkey nothing to open yet, like a missing one
    let existing = existing_backup(&[missing, pending]).await;
    assert_eq!(existing, CloudBackupExistingBackup::FilesUnavailable);
}

#[tokio::test(flavor = "current_thread")]
async fn enable_without_master_key_files_asks_instead_of_prompting_for_a_passkey() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();

    reset_cloud_backup_test_state(&manager, globals);
    seed_namespace_without_master_key(globals);
    let context = CloudBackupEnableContext::settings_manual();

    let preparation = manager.prepare_enable(context, permit(PermitIntent::Enable)).await.unwrap();
    assert!(matches!(
        preparation,
        CloudBackupEnablePreparation::ExistingBackupFound {
            existing: CloudBackupExistingBackup::FilesUnavailable,
            ..
        }
    ));
    assert_eq!(globals.passkey.discover_count(), 0, "asked for a passkey with nothing to open");

    let preparation = manager.prepare_no_discovery_enable(context).await.unwrap();
    assert!(matches!(
        preparation,
        CloudBackupNoDiscoveryEnablePreparation::ExistingBackupFound {
            existing: CloudBackupExistingBackup::FilesUnavailable,
            ..
        }
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_candidate_loads_are_limited_to_four_concurrent_wrapper_reads() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let mut namespaces = Vec::new();
    for registered_at in 0..8 {
        let namespace = seed_master_key_wrapper(globals, &[7; 32], &[9; 32], registered_at);
        namespaces.push(namespace);
    }

    let gate = globals.cloud.gate_master_key_downloads();
    let matcher = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    );
    let task = tokio::spawn(async move { matcher.match_namespaces(&namespaces).await });

    wait_for_test_condition(Duration::from_secs(1), "four candidate loads start", || {
        globals.cloud.master_key_download_attempt_count() >= 4
    })
    .await;
    assert_eq!(globals.cloud.master_key_download_max_concurrency(), 4);

    globals.cloud.clear_master_key_download_gate();
    for _ in 0..4 {
        gate.release();
    }

    // the test device has no passkey, which ends the match after the loads
    assert_eq!(
        unopened(task.await.unwrap().unwrap()),
        Some((UnopenedReason::NoPasskeyOnDevice, false))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_candidate_cancellation_does_not_start_queued_wrapper_reads() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let mut namespaces = Vec::new();
    for registered_at in 0..8 {
        let namespace = seed_master_key_wrapper(globals, &[7; 32], &[9; 32], registered_at);
        namespaces.push(namespace);
    }

    let gate = globals.cloud.gate_master_key_downloads();
    let matcher = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    );
    let cancellation = Arc::new(AtomicBool::new(false));
    let cancellation_for_task = Arc::clone(&cancellation);
    let task = tokio::spawn(async move {
        matcher
            .start_session_with_cancellation(cancellation_for_task)
            .match_snapshot(&namespaces)
            .await
    });

    wait_for_test_condition(Duration::from_secs(1), "four candidate loads start", || {
        globals.cloud.master_key_download_attempt_count() >= 4
    })
    .await;
    cancellation.store(true, Ordering::Release);
    globals.cloud.clear_master_key_download_gate();
    for _ in 0..4 {
        gate.release();
    }

    assert!(matches!(
        task.await.unwrap().unwrap(),
        NamespaceMatchSnapshotOutcome::OperationCancelled
    ));
    assert_eq!(globals.cloud.master_key_download_attempt_count(), 4);
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_matches_keep_registration_order_after_concurrent_loads() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let prf_key = [7; 32];
    let prf_salt = [9; 32];
    let mut candidates = Vec::new();
    for registered_at in [10, 30, 20] {
        let namespace = seed_master_key_wrapper(globals, &prf_key, &prf_salt, registered_at);
        candidates.push((registered_at, namespace));
    }

    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Ok(prf_key.to_vec()));
    globals.passkey.push_authenticate_result(Ok(prf_key.to_vec()));
    globals.passkey.push_authenticate_result(Ok(prf_key.to_vec()));

    let mut namespaces =
        candidates.iter().map(|(_, namespace)| namespace.clone()).collect::<Vec<_>>();
    namespaces.reverse();
    let outcome = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    )
    .match_namespaces(&namespaces)
    .await
    .unwrap();
    let NamespaceMatchOutcome::Matched(matches) = outcome else {
        panic!("expected all candidates to match");
    };

    let actual =
        matches.into_iter().map(|matched| matched.namespace_id().to_owned()).collect::<Vec<_>>();
    let mut expected = candidates.clone();
    expected.sort_by_key(|(registered_at, _)| std::cmp::Reverse(*registered_at));
    let expected = expected.into_iter().map(|(_, namespace)| namespace).collect::<Vec<_>>();
    assert_eq!(actual, expected);
}

#[tokio::test(flavor = "current_thread")]
async fn pending_and_missing_upload_states_skip_wrapper_downloads() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let pending_namespace = seed_master_key_wrapper(globals, &[7; 32], &[9; 32], 1);
    globals.cloud.set_uploaded_master_key_pending_confirmation(true);
    let missing_namespace = cove_cspp::master_key::MasterKey::generate().namespace_id();

    let outcome = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    )
    .match_namespaces(&[pending_namespace, missing_namespace])
    .await
    .unwrap();

    assert_eq!(unopened(outcome), Some((UnopenedReason::NoBackupFiles, true)));
    assert_eq!(globals.cloud.master_key_download_attempt_count(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn non_missing_discovery_failure_never_registers_enable_passkey() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();
    globals.passkey.set_discover_result(Err(PasskeyError::RequestFailed {
        operation: PasskeyOperation::DiscoverAssertion,
        reason: PasskeyFailureReason::InvalidResponse,
    }));
    globals.passkey.set_create_result(Ok(vec![1, 2, 3]));

    let result =
        PasskeyMaterialAcquirer::new(PasskeyAccess::global(), &permit(PermitIntent::Enable))
            .discover_or_register_for_enable()
            .await;

    assert!(matches!(result, Err(CloudBackupError::Passkey(_))));
    assert_eq!(globals.passkey.discover_count(), 1);
    assert_eq!(globals.passkey.create_count(), 0);
}

/// No passkey on this device is neither a failure nor a cancel, and it isn't a passkey that
/// opened nothing either, since the backup's passkey may still sync here
#[tokio::test(flavor = "current_thread")]
async fn passkey_match_reports_missing_credential_as_no_passkey_on_device() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &[7; 32], &[9; 32]).unwrap();
    globals
        .cloud
        .set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted_master).unwrap());
    globals.passkey.set_discover_result(Err(PasskeyError::NoCredentialFound));

    let outcome = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    )
    .match_namespaces(&[namespace])
    .await
    .unwrap();

    assert_eq!(unopened(outcome), Some((UnopenedReason::NoPasskeyOnDevice, false)));
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_treats_user_cancel_as_user_declined() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();

    // a sheet that never showed ends the match the same way as one the user left
    for error in [
        PasskeyError::NotCompleted,
        PasskeyError::NotReady { operation: PasskeyOperation::DiscoverAssertion },
    ] {
        assert_discovery_stop_is_user_declined(globals, error).await;
    }
}

async fn assert_discovery_stop_is_user_declined(globals: &TestGlobals, error: PasskeyError) {
    globals.reset();

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &[7; 32], &[9; 32]).unwrap();
    globals
        .cloud
        .set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted_master).unwrap());
    globals.passkey.set_discover_result(Err(error));

    let outcome = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    )
    .match_namespaces(&[namespace])
    .await
    .unwrap();

    assert!(matches!(outcome, NamespaceMatchOutcome::UserDeclined));
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_propagates_upload_state_authorization_required() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    globals.cloud.fail_backup_upload_state(
        namespace.clone(),
        MASTER_KEY_RECORD_ID.into(),
        CloudStorageError::AuthorizationRequired("reconnect cloud account".into()),
    );

    let result = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    )
    .match_namespaces(&[namespace])
    .await;
    let error = match result {
        Ok(_) => panic!("expected cloud authorization error"),
        Err(error) => error,
    };

    assert!(matches!(
        &error,
        CloudBackupError::CloudStorage(CloudStorageError::AuthorizationRequired(_))
    ));
    assert_eq!(CloudStorageIssue::from(&error), CloudStorageIssue::AuthorizationRequired);
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_propagates_master_wrapper_authorization_required() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    globals.cloud.set_master_key_backup(namespace.clone(), vec![1, 2, 3]);
    globals.cloud.fail_master_key_download_authorization_required(
        namespace.clone(),
        "reconnect cloud account",
    );

    let result = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    )
    .match_namespaces(&[namespace])
    .await;
    let error = match result {
        Ok(_) => panic!("expected cloud authorization error"),
        Err(error) => error,
    };

    assert!(matches!(
        &error,
        CloudBackupError::CloudStorage(CloudStorageError::AuthorizationRequired(_))
    ));
    assert_eq!(CloudStorageIssue::from(&error), CloudStorageIssue::AuthorizationRequired);
}

/// A wrapper whose upload isn't confirmed is reported apart from a cloud that couldn't be read,
/// so Enable can say the files aren't available yet while Restore still waits for them
#[tokio::test(flavor = "current_thread")]
async fn passkey_match_reports_pending_upload_state_as_backup_files_pending() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    globals.cloud.set_master_key_backup(namespace.clone(), vec![1, 2, 3]);
    globals.cloud.set_uploaded_master_key_pending_confirmation(true);

    let outcome = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    )
    .match_namespaces(&[namespace])
    .await
    .unwrap();

    assert_eq!(unopened(outcome), Some((UnopenedReason::NoBackupFiles, true)));
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_keeps_transient_master_wrapper_failure_inconclusive() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    globals.cloud.set_master_key_backup(namespace.clone(), vec![1, 2, 3]);
    globals.cloud.fail_master_key_download_offline(namespace.clone(), "cloud temporarily offline");

    let outcome = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    )
    .match_namespaces(&[namespace])
    .await
    .unwrap();

    assert_eq!(unopened(outcome).map(|(reason, _)| reason), Some(UnopenedReason::Inconclusive));
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_conclusive_mismatch_is_not_masked_by_another_namespace_failure() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let unavailable_master_key = cove_cspp::master_key::MasterKey::generate();
    let unavailable_namespace = unavailable_master_key.namespace_id();
    globals.cloud.fail_backup_upload_state(
        unavailable_namespace.clone(),
        cove_cspp::backup_data::MASTER_KEY_RECORD_ID.into(),
        CloudStorageError::Offline("cloud temporarily offline".into()),
    );

    let mismatched_master_key = cove_cspp::master_key::MasterKey::generate();
    let mismatched_namespace = mismatched_master_key.namespace_id();
    let encrypted_master = cove_cspp::master_key_crypto::encrypt_master_key(
        &mismatched_master_key,
        &[7; 32],
        &[9; 32],
    )
    .unwrap();
    globals.cloud.set_master_key_backup(
        mismatched_namespace.clone(),
        serde_json::to_vec(&encrypted_master).unwrap(),
    );
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: vec![8; 32],
        credential_id: vec![1, 2, 3],
    }));

    let outcome = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    )
    .match_namespaces(&[unavailable_namespace, mismatched_namespace])
    .await
    .unwrap();

    assert_eq!(unopened(outcome), Some((UnopenedReason::PasskeyMismatch, false)));
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_pending_supported_candidate_outweighs_stale_mismatch() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let mismatched_master_key = cove_cspp::master_key::MasterKey::generate();
    let mismatched_namespace = mismatched_master_key.namespace_id();
    let mismatched_encrypted = cove_cspp::master_key_crypto::encrypt_master_key(
        &mismatched_master_key,
        &[7; 32],
        &[9; 32],
    )
    .unwrap();
    globals.cloud.set_master_key_backup(
        mismatched_namespace.clone(),
        serde_json::to_vec(&mismatched_encrypted).unwrap(),
    );
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: vec![8; 32],
        credential_id: vec![1, 2, 3],
    }));
    let matcher = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    );
    let mut session = matcher.start_session();

    let first = session.match_snapshot(std::slice::from_ref(&mismatched_namespace)).await.unwrap();

    assert!(matches!(first, NamespaceMatchSnapshotOutcome::Continue));

    let pending_master_key = cove_cspp::master_key::MasterKey::generate();
    let pending_namespace = pending_master_key.namespace_id();
    globals.cloud.set_master_key_backup(pending_namespace.clone(), vec![1, 2, 3]);
    globals.cloud.set_uploaded_master_key_pending_confirmation(true);

    let refreshed =
        session.match_snapshot(&[mismatched_namespace, pending_namespace]).await.unwrap();

    assert!(matches!(refreshed, NamespaceMatchSnapshotOutcome::Continue));

    // the uploading backup may be the one the passkey opens, which Restore and Recover Other
    // Backups wait for; Enable reports the mismatch the readable backup showed
    assert_eq!(unopened(session.finish()), Some((UnopenedReason::PasskeyMismatch, true)));
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_mixed_supported_and_unsupported_versions_returns_no_match() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let supported_master_key = cove_cspp::master_key::MasterKey::generate();
    let supported_namespace = supported_master_key.namespace_id();
    let unsupported_master_key = cove_cspp::master_key::MasterKey::generate();
    let unsupported_namespace = unsupported_master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&supported_master_key, &[7; 32], &[9; 32])
            .unwrap();
    let mut unsupported_master = cove_cspp::master_key_crypto::encrypt_master_key(
        &unsupported_master_key,
        &[7; 32],
        &[9; 32],
    )
    .unwrap();
    unsupported_master.version = 2;

    globals.cloud.set_master_key_backup(
        supported_namespace.clone(),
        serde_json::to_vec(&encrypted_master).unwrap(),
    );
    globals.cloud.set_master_key_backup(
        unsupported_namespace.clone(),
        serde_json::to_vec(&unsupported_master).unwrap(),
    );
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: vec![8; 32],
        credential_id: vec![1, 2, 3],
    }));

    let outcome = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    )
    .match_namespaces(&[supported_namespace, unsupported_namespace])
    .await
    .unwrap();

    assert_eq!(unopened(outcome), Some((UnopenedReason::PasskeyMismatch, false)));
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_discovery_propagates_unsupported_provider() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted_master =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &[7; 32], &[9; 32]).unwrap();
    globals
        .cloud
        .set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted_master).unwrap());
    globals.passkey.set_discover_result(Err(PasskeyError::PrfUnsupportedProvider));

    let result = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    )
    .match_namespaces(&[namespace])
    .await;
    let error = match result {
        Ok(_) => panic!("expected unsupported passkey provider error"),
        Err(error) => error,
    };

    assert!(matches!(error, CloudBackupError::UnsupportedPasskeyProvider));
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_targeted_auth_propagates_unsupported_provider() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let first_master_key = cove_cspp::master_key::MasterKey::generate();
    let first_namespace = first_master_key.namespace_id();
    let second_master_key = cove_cspp::master_key::MasterKey::generate();
    let second_namespace = second_master_key.namespace_id();
    let first_encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&first_master_key, &[7; 32], &[9; 32])
            .unwrap();
    let second_encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&second_master_key, &[8; 32], &[9; 32])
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
        prf_output: vec![1; 32],
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Err(PasskeyError::PrfUnsupportedProvider));

    let result = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    )
    .match_namespaces(&[first_namespace, second_namespace])
    .await;
    let error = match result {
        Ok(_) => panic!("expected unsupported passkey provider error"),
        Err(error) => error,
    };

    assert!(matches!(error, CloudBackupError::UnsupportedPasskeyProvider));
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_allows_one_credential_to_match_multiple_namespaces() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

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

    let outcome = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    )
    .match_namespaces(&[first_namespace.clone(), second_namespace.clone()])
    .await
    .unwrap();

    let NamespaceMatchOutcome::Matched(matches) = outcome else {
        panic!("expected multiple namespace matches");
    };
    let mut matched_namespaces =
        matches.into_iter().map(|matched| matched.namespace_id().to_owned()).collect::<Vec<_>>();
    let mut expected_namespaces = vec![first_namespace, second_namespace];
    matched_namespaces.sort();
    expected_namespaces.sort();

    assert_eq!(matched_namespaces, expected_namespaces);
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_keeps_earlier_match_after_later_targeted_cancellation() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();

    // a sheet that never showed keeps earlier matches the same way as one the user left
    for error in [
        PasskeyError::NotCompleted,
        PasskeyError::NotReady { operation: PasskeyOperation::AuthenticateAssertion },
    ] {
        assert_targeted_stop_keeps_earlier_match(globals, error).await;
    }
}

async fn assert_targeted_stop_keeps_earlier_match(globals: &TestGlobals, error: PasskeyError) {
    globals.reset();

    let prf_key = [7u8; 32];
    let mut candidates = [
        cove_cspp::master_key::MasterKey::generate(),
        cove_cspp::master_key::MasterKey::generate(),
    ]
    .map(|master_key| (master_key.namespace_id(), master_key));
    candidates.sort_by(|left, right| left.0.cmp(&right.0));
    let [(matched_namespace, matched_master_key), (cancelled_namespace, cancelled_master_key)] =
        &candidates;
    let matched_encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(matched_master_key, &prf_key, &[9; 32])
            .unwrap();
    let cancelled_encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(cancelled_master_key, &prf_key, &[8; 32])
            .unwrap();

    globals.cloud.set_master_key_backup(
        matched_namespace.clone(),
        serde_json::to_vec(&matched_encrypted).unwrap(),
    );
    globals.cloud.set_master_key_backup(
        cancelled_namespace.clone(),
        serde_json::to_vec(&cancelled_encrypted).unwrap(),
    );
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Err(error));

    let outcome = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    )
    .match_namespaces(&[matched_namespace.clone(), cancelled_namespace.clone()])
    .await
    .unwrap();

    let NamespaceMatchOutcome::Matched(matches) = outcome else {
        panic!("expected the earlier namespace match");
    };
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].namespace_id(), matched_namespace);
    assert_eq!(globals.passkey.discover_count(), 1);
    assert_eq!(globals.passkey.authenticate_count(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_session_authenticates_new_namespace_after_discovery_refresh() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let selected_prf_key = [7u8; 32];
    let old_master_key = cove_cspp::master_key::MasterKey::generate();
    let new_master_key = cove_cspp::master_key::MasterKey::generate();
    let old_namespace = old_master_key.namespace_id();
    let new_namespace = new_master_key.namespace_id();
    let old_encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&old_master_key, &[8; 32], &[1; 32])
            .unwrap();
    let new_encrypted = cove_cspp::master_key_crypto::encrypt_master_key(
        &new_master_key,
        &selected_prf_key,
        &[2; 32],
    )
    .unwrap();
    globals
        .cloud
        .set_master_key_backup(old_namespace.clone(), serde_json::to_vec(&old_encrypted).unwrap());
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: selected_prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));

    let matcher = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    );
    let mut session = matcher.start_session();
    let first = session.match_snapshot(std::slice::from_ref(&old_namespace)).await.unwrap();

    assert!(matches!(first, NamespaceMatchSnapshotOutcome::Continue));
    assert_eq!(globals.passkey.discover_count(), 1);
    assert_eq!(globals.passkey.authenticate_count(), 0);

    globals
        .cloud
        .set_master_key_backup(new_namespace.clone(), serde_json::to_vec(&new_encrypted).unwrap());
    globals.passkey.set_authenticate_result(Ok(selected_prf_key.to_vec()));

    let refreshed = session.match_snapshot(&[old_namespace, new_namespace.clone()]).await.unwrap();
    let NamespaceMatchSnapshotOutcome::Matched(matches) = refreshed else {
        panic!("expected refreshed namespace to match");
    };

    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].namespace_id(), new_namespace);
    assert_eq!(globals.passkey.discover_count(), 1);
    assert_eq!(globals.passkey.authenticate_count(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_session_refreshes_changed_wrapper_and_preserves_auth_parameters() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let selected_prf_key = [7u8; 32];
    let old_master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = old_master_key.namespace_id();
    globals.cloud.set_master_key_backup(
        namespace.clone(),
        master_wrapper_for_test(&old_master_key, &[8; 32], &[1; 32], 1),
    );
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: selected_prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));

    let matcher = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    );
    let mut session = matcher.start_session();
    let first = session.match_snapshot(std::slice::from_ref(&namespace)).await.unwrap();
    assert!(matches!(first, NamespaceMatchSnapshotOutcome::Continue));

    globals.cloud.set_master_key_backup(
        namespace.clone(),
        master_wrapper_for_test(&old_master_key, &selected_prf_key, &[2; 32], 2),
    );
    globals.passkey.set_authenticate_result(Ok(selected_prf_key.to_vec()));

    let refreshed = session.match_snapshot(std::slice::from_ref(&namespace)).await.unwrap();
    let NamespaceMatchSnapshotOutcome::Matched(matches) = refreshed else {
        panic!("expected changed wrapper to match after refresh");
    };

    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].namespace_id(), namespace);
    assert_eq!(globals.passkey.authenticate_count(), 1);
    assert_eq!(
        globals.passkey.authenticated_requests(),
        vec![MockPasskeyAuthenticationRequest {
            rp_id: "covebitcoinwallet.com".into(),
            credential_id: vec![1, 2, 3],
            prf_salt: vec![2; 32],
            challenge_len: 32,
        }]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_session_retries_targeted_auth_failure_before_presentation() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let selected_prf_key = [7u8; 32];
    let stale_master_key = cove_cspp::master_key::MasterKey::generate();
    let current_master_key = cove_cspp::master_key::MasterKey::generate();
    let stale_namespace = stale_master_key.namespace_id();
    let current_namespace = current_master_key.namespace_id();
    let stale_encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&stale_master_key, &[8; 32], &[1; 32])
            .unwrap();
    let current_encrypted = cove_cspp::master_key_crypto::encrypt_master_key(
        &current_master_key,
        &selected_prf_key,
        &[2; 32],
    )
    .unwrap();
    globals.cloud.set_master_key_backup(
        stale_namespace.clone(),
        serde_json::to_vec(&stale_encrypted).unwrap(),
    );
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: selected_prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    let matcher = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    );
    let mut session = matcher.start_session();
    let first = session.match_snapshot(std::slice::from_ref(&stale_namespace)).await.unwrap();
    assert!(matches!(first, NamespaceMatchSnapshotOutcome::Continue));

    globals.cloud.set_master_key_backup(
        current_namespace.clone(),
        serde_json::to_vec(&current_encrypted).unwrap(),
    );
    globals.passkey.set_authenticate_result(Ok(selected_prf_key.to_vec()));
    globals.passkey.push_authenticate_result(Err(PasskeyError::RequestFailed {
        operation: PasskeyOperation::AuthenticateAssertion,
        reason: PasskeyFailureReason::PlatformAuthorizationFailed,
    }));

    let failed = session
        .match_snapshot(&[stale_namespace.clone(), current_namespace.clone()])
        .await
        .unwrap();
    assert!(matches!(failed, NamespaceMatchSnapshotOutcome::Continue));

    let retried =
        session.match_snapshot(&[stale_namespace, current_namespace.clone()]).await.unwrap();
    let NamespaceMatchSnapshotOutcome::Matched(matches) = retried else {
        panic!("expected targeted authentication retry to match");
    };

    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].namespace_id(), current_namespace);
    assert_eq!(globals.passkey.authenticate_count(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_session_does_not_retry_targeted_auth_failure_after_presentation() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let selected_prf_key = [7u8; 32];
    let stale_master_key = cove_cspp::master_key::MasterKey::generate();
    let current_master_key = cove_cspp::master_key::MasterKey::generate();
    let stale_namespace = stale_master_key.namespace_id();
    let current_namespace = current_master_key.namespace_id();
    let stale_encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&stale_master_key, &[8; 32], &[1; 32])
            .unwrap();
    let current_encrypted = cove_cspp::master_key_crypto::encrypt_master_key(
        &current_master_key,
        &selected_prf_key,
        &[2; 32],
    )
    .unwrap();
    globals.cloud.set_master_key_backup(
        stale_namespace.clone(),
        serde_json::to_vec(&stale_encrypted).unwrap(),
    );
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: selected_prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    let matcher = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    );
    let mut session = matcher.start_session();
    let first = session.match_snapshot(std::slice::from_ref(&stale_namespace)).await.unwrap();
    assert!(matches!(first, NamespaceMatchSnapshotOutcome::Continue));

    globals.cloud.set_master_key_backup(
        current_namespace.clone(),
        serde_json::to_vec(&current_encrypted).unwrap(),
    );
    globals.passkey.set_authenticate_result(Ok(selected_prf_key.to_vec()));
    globals.passkey.push_authenticate_result(Err(PasskeyError::RequestFailed {
        operation: PasskeyOperation::AuthenticateAssertion,
        reason: PasskeyFailureReason::PlatformAuthorizationFailedAfterPresentation,
    }));

    let failed = session
        .match_snapshot(&[stale_namespace.clone(), current_namespace.clone()])
        .await
        .unwrap();
    let NamespaceMatchSnapshotOutcome::AuthenticationFailed { matches, .. } = failed else {
        panic!("expected terminal authentication failure");
    };
    assert!(matches.is_empty());

    let unchanged = session.match_snapshot(&[stale_namespace, current_namespace]).await.unwrap();

    assert!(matches!(unchanged, NamespaceMatchSnapshotOutcome::Continue));
    assert_eq!(globals.passkey.authenticate_count(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_stops_after_terminal_targeted_auth_failure() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let discovered_prf_key = [8u8; 32];
    let mut candidates = Vec::new();
    for (registered_at, wrapper_prf_key) in
        [(3, [7u8; 32]), (2, discovered_prf_key), (1, discovered_prf_key)]
    {
        let namespace = seed_master_key_wrapper(globals, &wrapper_prf_key, &[9; 32], registered_at);
        candidates.push(namespace);
    }

    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: discovered_prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Ok(discovered_prf_key.to_vec()));
    globals.passkey.push_authenticate_result(Err(PasskeyError::RequestFailed {
        operation: PasskeyOperation::AuthenticateAssertion,
        reason: PasskeyFailureReason::InvalidResponse,
    }));

    let result = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    )
    .match_namespaces(&candidates)
    .await;
    let Err(error) = result else {
        panic!("terminal native failure must remain a passkey failure");
    };

    assert!(matches!(error, CloudBackupError::Passkey(_)));
    assert_eq!(globals.passkey.authenticate_count(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_keeps_earlier_matches_after_terminal_targeted_auth_failure() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let discovered_prf_key = [8u8; 32];
    let mut candidates = Vec::new();
    for registered_at in [3, 2, 1] {
        let namespace =
            seed_master_key_wrapper(globals, &discovered_prf_key, &[9; 32], registered_at);
        candidates.push(namespace);
    }

    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: discovered_prf_key.to_vec(),
        credential_id: vec![1, 2, 3],
    }));
    globals.passkey.set_authenticate_result(Ok(discovered_prf_key.to_vec()));
    globals.passkey.push_authenticate_result(Err(PasskeyError::RequestFailed {
        operation: PasskeyOperation::AuthenticateAssertion,
        reason: PasskeyFailureReason::InvalidResponse,
    }));

    let outcome = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    )
    .match_namespaces(&candidates)
    .await
    .unwrap();
    let NamespaceMatchOutcome::Matched(matches) = outcome else {
        panic!("the namespace matched before the failure must stay restorable");
    };

    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].namespace_id(), candidates[0]);
    assert_eq!(globals.passkey.authenticate_count(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_match_session_does_not_prompt_for_unchanged_wrapper() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();

    let master_key = cove_cspp::master_key::MasterKey::generate();
    let namespace = master_key.namespace_id();
    let encrypted =
        cove_cspp::master_key_crypto::encrypt_master_key(&master_key, &[8; 32], &[1; 32]).unwrap();
    globals.cloud.set_master_key_backup(namespace.clone(), serde_json::to_vec(&encrypted).unwrap());
    globals.passkey.set_discover_result(Ok(DiscoveredPasskeyResult {
        prf_output: vec![7; 32],
        credential_id: vec![1, 2, 3],
    }));

    let matcher = NamespacePasskeyMatcher::new(
        &CloudStorage::global_explicit_client(),
        PasskeyAccess::global(),
        &permit(PermitIntent::RecoverOtherBackups),
    );
    let mut session = matcher.start_session();

    let first = session.match_snapshot(std::slice::from_ref(&namespace)).await.unwrap();
    let unchanged = session.match_snapshot(std::slice::from_ref(&namespace)).await.unwrap();

    assert!(matches!(first, NamespaceMatchSnapshotOutcome::Continue));
    assert!(matches!(unchanged, NamespaceMatchSnapshotOutcome::Continue));
    assert_eq!(globals.passkey.discover_count(), 1);
    assert_eq!(globals.passkey.authenticate_count(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn wrapper_repair_discovery_propagates_unsupported_provider() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    globals.reset();
    globals.passkey.set_discover_result(Err(PasskeyError::PrfUnsupportedProvider));

    let acquirer =
        PasskeyMaterialAcquirer::new(PasskeyAccess::global(), &permit(PermitIntent::Enable));
    let discovery_result = acquirer.discover_or_create_for_wrapper_repair().await;
    let error = match discovery_result {
        Ok(_) => panic!("expected unsupported passkey provider error"),
        Err(error) => error,
    };

    assert!(matches!(error, CloudBackupError::UnsupportedPasskeyProvider));
}

#[test]
fn save_passkey_rolls_back_on_second_save_failure() {
    let _guard = test_lock().lock();
    let globals = test_globals();
    globals.reset();
    globals.keychain.set_entries(vec![
        (CSPP_CREDENTIAL_ID_KEY, "old_credential"),
        (CSPP_PRF_SALT_KEY, "old_salt"),
    ]);
    globals.keychain.fail_save_at(2);

    let error =
        CloudBackupKeychain::global().save_passkey_and_hint(&[1, 2, 3], [7; 32], None).unwrap_err();

    assert!(matches!(
        error,
        CloudBackupKeychainError::Keychain(cove_device::keychain::KeychainError::Save)
    ));
    assert_eq!(
        globals.keychain.get_entry(CSPP_CREDENTIAL_ID_KEY).as_deref(),
        Some("old_credential")
    );
    assert_eq!(globals.keychain.get_entry(CSPP_PRF_SALT_KEY).as_deref(), Some("old_salt"));
}

#[test]
fn save_passkey_and_namespace_rolls_back_on_third_save_failure() {
    let _guard = test_lock().lock();
    let globals = test_globals();
    globals.reset();
    globals.keychain.set_entries(vec![
        (CSPP_CREDENTIAL_ID_KEY, "old_credential"),
        (CSPP_PRF_SALT_KEY, "old_salt"),
        (CSPP_NAMESPACE_ID_KEY, "old_namespace"),
    ]);
    globals.keychain.fail_save_at(3);

    let error = CloudBackupKeychain::global()
        .save_passkey_and_namespace(&[1, 2, 3], [9; 32], "new_namespace")
        .unwrap_err();

    assert!(matches!(
        error,
        CloudBackupKeychainError::Keychain(cove_device::keychain::KeychainError::Save)
    ));
    assert_eq!(
        globals.keychain.get_entry(CSPP_CREDENTIAL_ID_KEY).as_deref(),
        Some("old_credential")
    );
    assert_eq!(globals.keychain.get_entry(CSPP_PRF_SALT_KEY).as_deref(), Some("old_salt"));
    assert_eq!(globals.keychain.get_entry(CSPP_NAMESPACE_ID_KEY).as_deref(), Some("old_namespace"));
}

#[test]
fn load_credential_id_returns_none_for_invalid_hex_and_decodes_valid_hex() {
    let _guard = test_lock().lock();
    let globals = test_globals();
    globals.reset();
    globals.keychain.set_entries(vec![(CSPP_CREDENTIAL_ID_KEY, "not-hex")]);

    assert!(CloudBackupKeychain::global().load_credential_id().unwrap().is_none());

    let credential_id = vec![1, 2, 3, 254, 255];
    let credential_hex = hex::encode(&credential_id);
    globals.keychain.set_entries(vec![(CSPP_CREDENTIAL_ID_KEY, &credential_hex)]);

    assert_eq!(CloudBackupKeychain::global().load_credential_id().unwrap(), Some(credential_id));
}

#[test]
fn pending_enable_journal_roundtrips_without_prf_output() {
    let _guard = test_lock().lock();
    let globals = test_globals();
    globals.reset();
    globals.keychain.set_entries(vec![
        (CSPP_CREDENTIAL_ID_KEY, "prior-credential"),
        (CSPP_PRF_SALT_KEY, "prior-salt"),
        (CSPP_NAMESPACE_ID_KEY, "prior-namespace"),
    ]);

    let cloud_keychain = CloudBackupKeychain::global();
    let mut journal = staged_pending_enable_journal(
        CloudBackupEnableContext::settings_manual(),
        "fresh-namespace".into(),
        PendingEnableNamespaceOwnership::FreshOwned,
        cloud_keychain.snapshot_passkey_metadata().unwrap(),
    );
    assert!(journal.register_passkey(PendingEnablePasskeyMetadata {
        credential_id: vec![1, 2, 3],
        prf_salt: [9; 32],
        provider_hint: None,
    }));
    assert!(journal.mark_remote_writes_started());

    cloud_keychain.save_pending_enable_journal(&journal).unwrap();

    let encoded = globals.keychain.get_entry(CSPP_PENDING_ENABLE_JOURNAL_KEY).unwrap();
    assert!(!encoded.contains("prf_key"));
    assert_eq!(cloud_keychain.load_pending_enable_journal().unwrap(), Some(journal));
}

#[test]
fn pending_enable_journal_rejects_unknown_version() {
    let _guard = test_lock().lock();
    let globals = test_globals();
    globals.reset();

    let cloud_keychain = CloudBackupKeychain::global();
    let journal = staged_pending_enable_journal(
        CloudBackupEnableContext::settings_manual(),
        "fresh-namespace".into(),
        PendingEnableNamespaceOwnership::FreshOwned,
        cloud_keychain.snapshot_passkey_metadata().unwrap(),
    );
    let mut value = serde_json::to_value(journal).unwrap();
    value["version"] = serde_json::json!(99);
    globals.keychain.set_entries(vec![(
        CSPP_PENDING_ENABLE_JOURNAL_KEY,
        &serde_json::to_string(&value).unwrap(),
    )]);

    assert!(matches!(
        cloud_keychain.load_pending_enable_journal(),
        Err(CloudBackupKeychainError::UnsupportedPendingEnableVersion(99))
    ));
}

#[test]
fn pending_enable_journal_rejects_out_of_order_or_conflicting_transitions() {
    let _guard = test_lock().lock();
    let globals = test_globals();
    globals.reset();

    let mut journal = staged_pending_enable_journal(
        CloudBackupEnableContext::settings_manual(),
        "fresh-namespace".into(),
        PendingEnableNamespaceOwnership::FreshOwned,
        CloudBackupKeychain::global().snapshot_passkey_metadata().unwrap(),
    );
    let passkey = PendingEnablePasskeyMetadata {
        credential_id: vec![1, 2, 3],
        prf_salt: [9; 32],
        provider_hint: None,
    };

    assert!(!journal.mark_remote_writes_started());
    assert!(!journal.mark_local_promotion_started());
    assert!(journal.register_passkey(passkey.clone()));
    assert!(!journal.register_passkey(PendingEnablePasskeyMetadata {
        credential_id: vec![4, 5, 6],
        ..passkey
    }));
    assert!(journal.mark_remote_writes_started());
    assert!(journal.mark_remote_writes_started());
    assert!(journal.mark_local_promotion_started());
    assert!(journal.mark_local_promotion_started());
    assert!(journal.roll_back_local_promotion());
    assert!(journal.roll_back_local_promotion());
}

#[test]
fn pending_enable_metadata_snapshot_restores_exact_prior_values() {
    let _guard = test_lock().lock();
    let globals = test_globals();
    globals.reset();
    globals.keychain.set_entries(vec![
        (CSPP_CREDENTIAL_ID_KEY, "prior-credential"),
        (CSPP_NAMESPACE_ID_KEY, "prior-namespace"),
    ]);

    let cloud_keychain = CloudBackupKeychain::global();
    let snapshot = cloud_keychain.snapshot_passkey_metadata().unwrap();
    cloud_keychain.save_passkey_and_namespace(&[1, 2, 3], [9; 32], "fresh-namespace").unwrap();

    cloud_keychain.restore_passkey_metadata(&snapshot).unwrap();

    assert_eq!(
        globals.keychain.get_entry(CSPP_CREDENTIAL_ID_KEY).as_deref(),
        Some("prior-credential")
    );
    assert!(globals.keychain.get_entry(CSPP_PRF_SALT_KEY).is_none());
    assert_eq!(
        globals.keychain.get_entry(CSPP_NAMESPACE_ID_KEY).as_deref(),
        Some("prior-namespace")
    );
}

#[test]
fn clear_local_state_treats_empty_keychain_as_success() {
    let _guard = test_lock().lock();
    let globals = test_globals();
    globals.reset();

    CloudBackupKeychain::global().clear_local_state_for_test().unwrap();
    assert!(CloudBackupKeychain::global().namespace_id().unwrap().is_none());
}

#[test]
fn clear_local_state_removes_master_key_and_passkey_metadata() {
    let _guard = test_lock().lock();
    let globals = test_globals();
    globals.reset();

    let keychain = Keychain::global();
    let cloud_keychain = CloudBackupKeychain::global();
    let cspp = cove_cspp::Cspp::new(keychain.clone());
    let master_key = cove_cspp::master_key::MasterKey::generate();
    cspp.save_master_key(&master_key).unwrap();
    cloud_keychain.save_passkey_and_namespace(&[1, 2, 3], [4; 32], "test-namespace").unwrap();
    cloud_keychain
        .save_pending_enable_journal(&staged_pending_enable_journal(
            CloudBackupEnableContext::settings_manual(),
            "pending-namespace".into(),
            PendingEnableNamespaceOwnership::FreshOwned,
            cloud_keychain.snapshot_passkey_metadata().unwrap(),
        ))
        .unwrap();

    assert!(cspp.load_master_key_from_store().unwrap().is_some());
    assert!(keychain.get(CSPP_CREDENTIAL_ID_KEY.into()).unwrap().is_some());
    assert!(keychain.get(CSPP_PRF_SALT_KEY.into()).unwrap().is_some());
    assert!(keychain.get(CSPP_NAMESPACE_ID_KEY.into()).unwrap().is_some());
    assert!(keychain.get(CSPP_PENDING_ENABLE_JOURNAL_KEY.into()).unwrap().is_some());

    cloud_keychain.clear_local_state_for_test().unwrap();

    assert!(cspp.load_master_key_from_store().unwrap().is_none());
    assert!(keychain.get(CSPP_CREDENTIAL_ID_KEY.into()).unwrap().is_none());
    assert!(keychain.get(CSPP_PRF_SALT_KEY.into()).unwrap().is_none());
    assert!(keychain.get(CSPP_NAMESPACE_ID_KEY.into()).unwrap().is_none());
    assert!(keychain.get(CSPP_PENDING_ENABLE_JOURNAL_KEY.into()).unwrap().is_none());
}

#[test]
fn clear_local_state_attempts_passkey_metadata_after_master_key_delete_failure() {
    let _guard = test_lock().lock();
    let globals = test_globals();
    globals.reset();

    let keychain = Keychain::global();
    let cloud_keychain = CloudBackupKeychain::global();
    let cspp = cove_cspp::Cspp::new(keychain.clone());
    let master_key = cove_cspp::master_key::MasterKey::generate();
    cspp.save_master_key(&master_key).unwrap();
    cloud_keychain.save_passkey_and_namespace(&[1, 2, 3], [4; 32], "test-namespace").unwrap();

    globals.keychain.fail_delete_at(1);

    let error = cloud_keychain.clear_local_state_for_test().unwrap_err();

    assert!(matches!(
        error,
        CloudBackupKeychainError::Keychain(cove_device::keychain::KeychainError::Delete)
    ));
    assert!(keychain.get(CSPP_CREDENTIAL_ID_KEY.into()).unwrap().is_none());
    assert!(keychain.get(CSPP_PRF_SALT_KEY.into()).unwrap().is_none());
    assert!(keychain.get(CSPP_NAMESPACE_ID_KEY.into()).unwrap().is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_repair_finalization_keeps_existing_count_when_wallet_refresh_fails() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 2);

    Database::global()
        .cloud_backup_state
        .set(&persisted_passkey_missing_cloud_backup_state(Some(7)))
        .unwrap();
    manager.sync_persisted_state();
    globals.cloud.fail_list_wallet_files("timed out");

    let finalization = manager.prepare_passkey_repair_finalization().await.unwrap();
    manager
        .apply_passkey_repair_finalization(
            &crate::manager::cloud_backup_manager::owner::lifecycle::test_support::writer(),
            finalization,
        )
        .unwrap();

    let state = Database::global().cloud_backup_state.get().unwrap();
    assert_eq!(state.status(), PersistedCloudBackupStatus::Enabled);
    assert_eq!(state.wallet_count(), Some(7));
    assert_eq!(manager.model_snapshot().status, CloudBackupStatus::Enabled);
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_repair_finalization_keeps_existing_count_when_wallet_listing_is_missing() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 2);

    Database::global()
        .cloud_backup_state
        .set(&persisted_passkey_missing_cloud_backup_state(Some(7)))
        .unwrap();
    manager.sync_persisted_state();
    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    globals.cloud.fail_list_wallet_files_for_namespace(
        namespace,
        CloudStorageError::NotFound("wallet files missing".into()),
    );

    let finalization = manager.prepare_passkey_repair_finalization().await.unwrap();
    manager
        .apply_passkey_repair_finalization(
            &crate::manager::cloud_backup_manager::owner::lifecycle::test_support::writer(),
            finalization,
        )
        .unwrap();

    let state = Database::global().cloud_backup_state.get().unwrap();
    assert_eq!(state.status(), PersistedCloudBackupStatus::Enabled);
    assert_eq!(state.wallet_count(), Some(7));
    assert_eq!(manager.model_snapshot().status, CloudBackupStatus::Enabled);
}

#[tokio::test(flavor = "current_thread")]
async fn wrapper_repair_refreshes_missing_master_key_sync_health_to_uploading() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);

    let metadata = xpub_only_wallet_metadata();
    persist_xpub_wallets(vec![metadata]);
    globals.passkey.set_create_result(Ok(vec![1, 2, 3]));
    globals.passkey.set_authenticate_result(Ok(vec![7; 32]));

    // the provider still uploading the new wrapper keeps it unconfirmed, since a confirmed
    // wrapper ends the upload grace and the wallet this test never uploaded would then show
    globals.cloud.set_uploaded_master_key_pending_confirmation(true);
    manager.observe_sync_health(SyncHealthCheck::master_key_unconfirmed(
        manager.current_namespace_id().unwrap(),
        MasterKeyIssue::Missing,
    ));

    run_repair_passkey_operation(&manager, true).await;

    let deadline = LoadedHostDeadline::after(Duration::from_millis(200));
    while !deadline.has_passed() {
        if manager.model_snapshot().sync_health == CloudSyncHealth::Uploading {
            break;
        }

        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(manager.model_snapshot().sync_health, CloudSyncHealth::Uploading);

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn wrapper_repair_fails_closed_when_wallet_listing_is_missing() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    globals.cloud.fail_list_wallet_files_for_namespace(
        namespace,
        CloudStorageError::NotFound("wallet files missing".into()),
    );

    let error = manager
        .prepare_passkey_wrapper_repair_no_discovery(permit(PermitIntent::RepairPasskey))
        .await
        .unwrap_err();

    assert!(error.to_string().contains("wallet files missing"), "{error}");
}

// a wallet entry that decrypts with the local key but fails to parse leaves the key proof
// inconclusive, and the proof summary keeps only serde's category and position
#[tokio::test(flavor = "current_thread")]
async fn wrapper_repair_keeps_malformed_decrypted_values_out_of_logs() {
    use crate::test_support::log_capture::LogCapture;

    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    let master_key = cove_cspp::Cspp::new(Keychain::global().clone())
        .load_master_key_from_store()
        .unwrap()
        .unwrap();

    let marker = "private-user-text-in-wallet-entry";
    let wallet = xpub_only_wallet_metadata();
    let record_id = wallet_record_id(wallet.id.as_ref());
    let mut entry = serde_json::to_value(wallet_entry_with_labels(&wallet, None)).unwrap();
    entry["wallet_mode"] = serde_json::Value::from(marker);
    globals.cloud.set_wallet_backup(
        namespace.clone(),
        record_id.clone(),
        encrypted_wallet_backup_bytes_for_json(&entry, &master_key, Default::default()),
    );
    globals.cloud.set_wallet_files(namespace, vec![wallet_filename_from_record_id(&record_id)]);

    let capture = LogCapture::start();
    let error = manager
        .prepare_passkey_wrapper_repair_no_discovery(permit(PermitIntent::RepairPasskey))
        .await
        .unwrap_err();
    let logs = capture.text();

    // failure messages never print the logs or the error, which would carry the marker
    assert!(!logs.contains(marker), "key proof logs quote decrypted backup content");
    assert!(!error.to_string().contains(marker), "error text quotes decrypted backup content");
    assert!(logs.contains("decrypt_failed=1"), "key proof summary missing");
    assert!(
        logs.contains("first_error=deserialization failed: data error at line 1 column"),
        "key proof cause missing"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn wrapper_repair_reports_failure_after_upload_when_passkey_persistence_fails() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 0);

    let namespace = CloudBackupKeychain::global().namespace_id().unwrap().unwrap();
    globals.passkey.set_create_result(Ok(vec![1, 2, 3]));
    globals.passkey.set_authenticate_result(Ok(vec![7; 32]));
    globals.keychain.fail_save_at(1);

    run_repair_passkey_operation(&manager, true).await;

    assert!(globals.cloud.has_master_key_backup(&namespace));
    assert_eq!(CloudBackupKeychain::global().load_credential_id().unwrap(), None);
    assert_eq!(CloudBackupKeychain::global().load_prf_salt().unwrap(), None);
}

/// A passkey a repair creates keeps the hint of where it was created, both on this device and
/// in the wrapper the repair uploaded, so reusing it later names the same provider
#[tokio::test(flavor = "current_thread")]
async fn a_repaired_passkeys_provider_hint_is_saved_with_it() {
    let _guard = async_test_lock().lock().await;
    let globals = test_globals();
    let manager = init_manager();
    configure_enabled_cloud_backup(&manager, globals, 1);
    let namespace = manager.current_namespace_id().unwrap();

    persist_xpub_wallets(vec![xpub_only_wallet_metadata()]);
    globals.passkey.set_create_result(Ok(vec![1, 2, 3]));
    globals.passkey.set_authenticate_result(Ok(vec![7; 32]));

    run_repair_passkey_operation(&manager, true).await;

    let saved = CloudBackupKeychain::global()
        .known_provider_hint(&[1, 2, 3])
        .expect("the repair saves the new passkey's hint with it");
    let wrapper: cove_cspp::backup_data::EncryptedMasterKeyBackup =
        serde_json::from_slice(&globals.cloud.master_key_backup_bytes(&namespace).unwrap())
            .unwrap();
    assert_eq!(wrapper.passkey_provider_hint, Some(saved));

    clear_wallet_upload_runtime_for_test_async(&manager).await;
}
