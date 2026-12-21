use std::{
    str::FromStr as _,
    sync::{Arc, Once},
    time::UNIX_EPOCH,
};

use bip39::Mnemonic;
use cove_device::keychain::{Keychain, WalletSecret, WalletXprv};
use keyteleport::{
    DecodedPayload, NumericCode, Payload, ReceiverSession, SenderSession, UnsupportedPayloadKind,
};

use crate::{
    database::Database, manager::deferred_sender::SingleOrMany, wallet::metadata::WalletType,
    wallet_identity::PublicWalletIdentity, wallet_secret::WalletSecretExt as _,
};

use super::*;
use super::{
    model::{Phase, PhaseGeneration, ReceivePhase, SendPhase, StateMachine},
    receive_session::ReceiveScope,
    send::{
        SendWorkflow,
        test_support::{eligible_wallet_by_id, eligible_wallets, is_send_eligible},
    },
};

mod coldcard;
mod round_trip;
mod support;

#[test]
fn action_debug_redacts_receiver_code_and_sender_password() {
    assert_eq!(
        format!("{:?}", Action::EnterReceiverCode("123-456".into())),
        "EnterReceiverCode(****)"
    );
    assert_eq!(
        format!("{:?}", Action::EnterSenderPassword("secret".into())),
        "EnterSenderPassword(****)"
    );
}

impl RustKeyTeleportManager {
    fn current_generation(&self) -> PhaseGeneration {
        self.model.lock().generation
    }

    fn handle_action(&self, action: Action) -> Result<(), KeyTeleportAlert> {
        ManagerController::new(self).handle(action)
    }

    fn ingest(&self, input: KeyTeleportInput) -> Result<(), KeyTeleportAlert> {
        self.handle_action(Action::Ingest(input))
    }

    fn set_phase(&self, phase: Phase) {
        StateMachine::new(self).set_phase(phase);
    }

    fn set_phase_if_current(&self, generation: PhaseGeneration, phase: Phase) -> bool {
        StateMachine::new(self).set_phase_if_current(generation, phase)
    }

    fn start_receive(&self) -> Result<(), KeyTeleportAlert> {
        ReceiveWorkflow::new(self).start()
    }

    fn restart_receive(&self) -> Result<(), KeyTeleportAlert> {
        ReceiveWorkflow::new(self).restart()
    }

    fn end_receive(&self) -> Result<(), KeyTeleportAlert> {
        ReceiveWorkflow::new(self).end()
    }

    fn enter_sender_password(&self, password: &str) -> Result<(), KeyTeleportAlert> {
        ReceiveWorkflow::new(self).enter_password(password)
    }

    fn import_received_wallet(&self) -> Result<(), KeyTeleportAlert> {
        ReceiveWorkflow::new(self).import_wallet()
    }

    fn start_send_from_wallet(&self, wallet_id: WalletId) -> Result<(), KeyTeleportAlert> {
        SendWorkflow::new(self).start_from_wallet(wallet_id)
    }

    fn start_send_with_receiver_packet(
        &self,
        packet: Arc<KeyTeleportReceiverPacket>,
    ) -> Result<(), KeyTeleportAlert> {
        SendWorkflow::new(self).start_with_receiver_packet(packet)
    }

    fn enter_receiver_code(&self, code: &str) -> Result<(), KeyTeleportAlert> {
        SendWorkflow::new(self).enter_receiver_code(code)
    }
}

fn now_secs() -> u64 {
    UNIX_EPOCH.elapsed().unwrap_or_default().as_secs()
}

fn init_globals() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        crate::database::test_support::init_test_database();
        crate::test_support::init_test_keychain();
    });

    crate::test_support::set_fail_keychain_deletes(false);
    crate::test_support::shared_mock_keychain().clear_read_failures();
    Keychain::global().delete_key_teleport_receive_session();
}

struct SendWalletFixture {
    wallet: WalletMetadata,
    original_wallets: Vec<WalletMetadata>,
}

impl SendWalletFixture {
    fn new() -> Self {
        let mnemonic = Mnemonic::from_str(
                "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
            )
            .unwrap();

        Self::with_secret(WalletSecret::Mnemonic(mnemonic))
    }

    fn with_secret(secret: WalletSecret) -> Self {
        let database = Database::global();
        let mut wallet = WalletMetadata::preview_new();
        wallet.network = database.global_config.selected_network();
        wallet.wallet_mode = database.global_config.try_wallet_mode().unwrap();
        wallet.master_fingerprint =
            Some(Arc::new(secret.xpub(wallet.network).fingerprint().into()));
        let original_wallets =
            database.wallets.get_all(wallet.network, wallet.wallet_mode).unwrap_or_default();

        database
            .wallets
            .save_all_wallets(wallet.network, wallet.wallet_mode, vec![wallet.clone()])
            .unwrap();
        let descriptors = secret.clone().into_descriptors(wallet.network, wallet.address_type);
        Keychain::global().save_wallet_xpub(&wallet.id, secret.xpub(wallet.network)).unwrap();
        Keychain::global()
            .save_public_descriptor(
                &wallet.id,
                descriptors.external.extended_descriptor,
                descriptors.internal.extended_descriptor,
            )
            .unwrap();
        Keychain::global().save_wallet_secret(&wallet.id, secret).unwrap();

        Self { wallet, original_wallets }
    }
}

impl Drop for SendWalletFixture {
    fn drop(&mut self) {
        Keychain::global().delete_wallet_items(&self.wallet.id);
        Database::global()
            .wallets
            .save_all_wallets(
                self.wallet.network,
                self.wallet.wallet_mode,
                self.original_wallets.clone(),
            )
            .unwrap();
    }
}

fn receive_request(manager: &RustKeyTeleportManager) -> KeyTeleportReceiveState {
    let KeyTeleportManagerState::ReceiveReady(state) = manager.state() else {
        panic!("expected receive ready")
    };

    state
}

fn sender_transfer(request: &KeyTeleportReceiveState) -> (Arc<KeyTeleportSenderPacket>, String) {
    let sender = SenderSession::new(
        request.packet.as_ref(),
        &NumericCode::from_str(&request.numeric_code).unwrap(),
    )
    .unwrap();
    let mnemonic = Mnemonic::from_str(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        )
        .unwrap();
    let response = sender.send(Payload::mnemonic(mnemonic).unwrap()).unwrap();

    (Arc::new(KeyTeleportSenderPacket::from(response.packet)), response.password.as_display_text())
}

fn sender_packet(request: &KeyTeleportReceiveState) -> Arc<KeyTeleportSenderPacket> {
    sender_transfer(request).0
}

#[test]
fn start_receive_resumes_session_and_restart_replaces_it() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let manager = RustKeyTeleportManager::new();

    manager.clone().dispatch(Action::StartReceive);
    let first = Keychain::global().get_key_teleport_receive_session().unwrap().unwrap();

    manager.clone().dispatch(Action::StartReceive);
    let resumed = Keychain::global().get_key_teleport_receive_session().unwrap().unwrap();
    assert_eq!(*first, *resumed);

    manager.clone().dispatch(Action::RestartReceive);
    let restarted = Keychain::global().get_key_teleport_receive_session().unwrap().unwrap();
    assert_ne!(*resumed, *restarted);
    assert!(matches!(manager.state(), KeyTeleportManagerState::ReceiveReady(_)));
}

#[test]
fn legacy_receive_session_json_is_migrated_without_changing_the_request() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let receiver = ReceiverSession::from_private_key_bytes([21; 32]).unwrap();
    let scope = ReceiveScope::current().unwrap();
    let legacy = serde_json::json!({
        "private_key_hex": hex::encode(receiver.private_key_bytes()),
        "created_at_secs": now_secs(),
        "network": scope.network,
        "wallet_mode": scope.wallet_mode,
    });

    Keychain::global().save_key_teleport_receive_session(&legacy.to_string()).unwrap();
    let expected_packet = receiver.request().unwrap().packet;
    let manager = RustKeyTeleportManager::new();

    manager.start_receive().unwrap();

    let request = receive_request(&manager);
    assert_eq!(&**request.packet, &expected_packet);
    let migrated = Keychain::global().get_key_teleport_receive_session().unwrap().unwrap();
    let migrated: serde_json::Value = serde_json::from_str(&migrated).unwrap();
    assert!(migrated["session_id"].is_string());
    assert_eq!(migrated["private_key_hex"], legacy["private_key_hex"]);
}

#[test]
fn failed_legacy_receive_session_upgrade_keeps_the_request() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let receiver = ReceiverSession::from_private_key_bytes([22; 32]).unwrap();
    let scope = ReceiveScope::current().unwrap();
    let legacy = serde_json::json!({
        "private_key_hex": hex::encode(receiver.private_key_bytes()),
        "created_at_secs": now_secs(),
        "network": scope.network,
        "wallet_mode": scope.wallet_mode,
    });

    Keychain::global().save_key_teleport_receive_session(&legacy.to_string()).unwrap();
    let expected_packet = receiver.request().unwrap().packet;
    let manager = RustKeyTeleportManager::new();

    // the upgrade saves a new cryptor first, then fails to save the re-encrypted session
    crate::test_support::shared_mock_keychain().fail_save_at(2);
    let failed = manager.handle_action(Action::StartReceive);

    assert!(failed.is_err(), "the failed upgrade still started a receive");
    assert!(matches!(manager.state(), KeyTeleportManagerState::ReceiveError));

    manager.handle_action(Action::StartReceive).unwrap();
    let request = receive_request(&manager);
    assert_eq!(&**request.packet, &expected_packet);
}

#[test]
fn receive_start_queued_across_a_full_wipe_cannot_save_a_session() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let has_session = || Keychain::global().get_key_teleport_receive_session().unwrap().is_some();
    let pre_wipe_manager = RustKeyTeleportManager::new();

    // frontends queue actions on their own threads, so one can reach Rust mid-wipe
    let reset = super::ReceiveSessionReset::begin().unwrap();
    assert!(pre_wipe_manager.start_receive().is_err());
    assert!(RustKeyTeleportManager::new().start_receive().is_err());
    assert!(!has_session());

    reset.commit();
    assert!(pre_wipe_manager.start_receive().is_err());
    assert!(!has_session());

    RustKeyTeleportManager::new().start_receive().unwrap();
    let current = Keychain::global().get_key_teleport_receive_session().unwrap().unwrap();

    // a restart still queued on the old manager must not load, replace, or delete the new session
    assert!(pre_wipe_manager.start_receive().is_err());
    assert!(pre_wipe_manager.restart_receive().is_err());
    assert!(pre_wipe_manager.end_receive().is_err());
    let stored = Keychain::global().get_key_teleport_receive_session().unwrap().unwrap();
    assert_eq!(*stored, *current);
}

#[test]
fn failed_full_wipe_reopens_receive_for_existing_managers() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let manager = RustKeyTeleportManager::new();

    let reset = super::ReceiveSessionReset::begin().unwrap();
    assert!(manager.restart_receive().is_err());

    // a failed wipe drops the reset, and frontends keep their cached manager
    drop(reset);
    manager.restart_receive().unwrap();
    assert!(Keychain::global().get_key_teleport_receive_session().unwrap().is_some());
}

#[test]
fn another_manager_restart_invalidates_the_displayed_receive_request() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let first_manager = RustKeyTeleportManager::new();
    first_manager.start_receive().unwrap();
    let stale_packet = sender_packet(&receive_request(&first_manager));
    let second_manager = RustKeyTeleportManager::new();

    second_manager.restart_receive().unwrap();
    let error = first_manager.ingest(KeyTeleportInput::Sender(stale_packet));

    assert_eq!(error, Err(KeyTeleportAlert::NoActiveReceiveSession));
    assert!(matches!(second_manager.state(), KeyTeleportManagerState::ReceiveReady(_)));
}

#[test]
fn another_manager_end_invalidates_the_displayed_receive_request() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let first_manager = RustKeyTeleportManager::new();
    first_manager.start_receive().unwrap();
    let stale_packet = sender_packet(&receive_request(&first_manager));
    let second_manager = RustKeyTeleportManager::new();

    second_manager.end_receive().unwrap();
    let error = first_manager.ingest(KeyTeleportInput::Sender(stale_packet));

    assert_eq!(error, Err(KeyTeleportAlert::NoActiveReceiveSession));
    assert!(Keychain::global().get_key_teleport_receive_session().unwrap().is_none());
}

#[test]
fn stale_phase_generation_cannot_commit_after_clear_end_or_restart() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let manager = RustKeyTeleportManager::new();

    let before_clear = manager.current_generation();
    manager.handle_action(Action::Clear).unwrap();
    assert!(!manager.set_phase_if_current(before_clear, Phase::Receive(ReceivePhase::Error)));

    manager.start_receive().unwrap();
    let before_end = manager.current_generation();
    manager.end_receive().unwrap();
    assert!(!manager.set_phase_if_current(before_end, Phase::Receive(ReceivePhase::Error)));

    manager.start_receive().unwrap();
    let before_restart = manager.current_generation();
    manager.restart_receive().unwrap();
    assert!(!manager.set_phase_if_current(before_restart, Phase::Receive(ReceivePhase::Error)));
    assert!(matches!(manager.state(), KeyTeleportManagerState::ReceiveReady(_)));
}

#[test]
fn corrupt_receive_session_is_replaced_with_a_usable_request() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    Keychain::global().save_key_teleport_receive_session("{").unwrap();
    let corrupt = Keychain::global().get_key_teleport_receive_session().unwrap().unwrap();
    let manager = RustKeyTeleportManager::new();

    manager.clone().dispatch(Action::StartReceive);

    let replacement = Keychain::global().get_key_teleport_receive_session().unwrap().unwrap();
    assert_ne!(*replacement, *corrupt);
    assert!(matches!(manager.state(), KeyTeleportManagerState::ReceiveReady(_)));
}

#[test]
fn unreadable_receive_session_is_kept_for_retry() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let original_manager = RustKeyTeleportManager::new();
    original_manager.handle_action(Action::StartReceive).unwrap();
    let request = receive_request(&original_manager);
    let stored = Keychain::global().get_key_teleport_receive_session().unwrap().unwrap();

    let keychain = crate::test_support::shared_mock_keychain();
    keychain.fail_reads_for("key_teleport::v1::receive_session");
    let manager = RustKeyTeleportManager::new();
    let unreadable = manager.handle_action(Action::StartReceive);
    keychain.clear_read_failures();

    assert!(
        matches!(unreadable, Err(KeyTeleportAlert::Keychain(_))),
        "an unreadable session must report a keychain error"
    );
    assert!(matches!(manager.state(), KeyTeleportManagerState::ReceiveError));
    let kept = Keychain::global().get_key_teleport_receive_session().unwrap().unwrap();
    assert_eq!(*kept, *stored);

    manager.handle_action(Action::StartReceive).unwrap();
    let resumed = receive_request(&manager);
    assert_eq!(resumed.numeric_code, request.numeric_code);
    assert_eq!(&**resumed.packet, &**request.packet);
}

#[test]
fn end_receive_deletes_session_and_returns_to_idle() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let manager = RustKeyTeleportManager::new();

    manager.clone().dispatch(Action::StartReceive);
    manager.clone().dispatch(Action::EndReceive);

    assert!(matches!(manager.state(), KeyTeleportManagerState::Idle));
    assert!(Keychain::global().get_key_teleport_receive_session().unwrap().is_none());
}

#[test]
fn end_receive_propagates_keychain_deletion_failure() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let manager = RustKeyTeleportManager::new();
    manager.start_receive().unwrap();
    crate::test_support::set_fail_keychain_deletes(true);

    let error = manager.end_receive();

    crate::test_support::set_fail_keychain_deletes(false);
    assert!(matches!(error, Err(KeyTeleportAlert::Keychain(_))), "got {error:?}");
    assert!(matches!(manager.state(), KeyTeleportManagerState::ReceiveReady(_)));
    assert!(Keychain::global().get_key_teleport_receive_session().unwrap().is_some());
}

#[test]
fn wrong_sender_password_keeps_receive_session_for_retry() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let manager = RustKeyTeleportManager::new();

    manager.clone().dispatch(Action::StartReceive);
    let request = match manager.state() {
        KeyTeleportManagerState::ReceiveReady(state) => state,
        other => panic!("expected receive ready, got {other:?}"),
    };

    let sender = SenderSession::new(
        request.packet.as_ref(),
        &NumericCode::from_str(&request.numeric_code).unwrap(),
    )
    .unwrap();
    let mnemonic = Mnemonic::from_str(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        )
        .unwrap();
    let response = sender.send(Payload::mnemonic(mnemonic).unwrap()).unwrap();
    let packet = Arc::new(KeyTeleportSenderPacket::from(response.packet));

    manager.clone().dispatch(Action::Ingest(KeyTeleportInput::Sender(packet)));
    manager.clone().dispatch(Action::EnterSenderPassword("AAAAAAAA".to_string()));

    assert!(Keychain::global().get_key_teleport_receive_session().unwrap().is_some());
    assert!(matches!(manager.state(), KeyTeleportManagerState::ReceiveEnterPassword));
}

#[test]
fn displayed_receive_request_is_invalidated_if_authoritative_storage_disappears() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let manager = RustKeyTeleportManager::new();

    manager.clone().dispatch(Action::StartReceive);
    let request = match manager.state() {
        KeyTeleportManagerState::ReceiveReady(state) => state,
        other => panic!("expected receive ready, got {other:?}"),
    };

    let sender = SenderSession::new(
        request.packet.as_ref(),
        &NumericCode::from_str(&request.numeric_code).unwrap(),
    )
    .unwrap();
    let mnemonic = Mnemonic::from_str(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        )
        .unwrap();
    let response = sender.send(Payload::mnemonic(mnemonic).unwrap()).unwrap();
    let packet = KeyTeleportSenderPacket::from(response.packet);

    Keychain::global().delete_key_teleport_receive_session();
    let error = manager.handle_action(Action::Ingest(KeyTeleportInput::Sender(Arc::new(packet))));

    assert_eq!(error, Err(KeyTeleportAlert::NoActiveReceiveSession));
    assert!(matches!(manager.state(), KeyTeleportManagerState::ReceiveReady(_)));
}

#[test]
fn duplicate_receive_import_finishes_and_erases_the_receive_session() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let fixture = SendWalletFixture::new();
    let manager = RustKeyTeleportManager::new();
    manager.clone().dispatch(Action::StartReceive);
    let request = match manager.state() {
        KeyTeleportManagerState::ReceiveReady(state) => state,
        other => panic!("expected receive ready, got {other:?}"),
    };

    let sender = SenderSession::new(
        request.packet.as_ref(),
        &NumericCode::from_str(&request.numeric_code).unwrap(),
    )
    .unwrap();
    let mnemonic = Mnemonic::from_str(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        )
        .unwrap();
    let response = sender.send(Payload::mnemonic(mnemonic).unwrap()).unwrap();
    let password = response.password.clone();

    manager
        .handle_action(Action::Ingest(KeyTeleportInput::Sender(Arc::new(
            KeyTeleportSenderPacket::from(response.packet),
        ))))
        .unwrap();
    manager.enter_sender_password(&password.as_display_text()).unwrap();
    manager.import_received_wallet().unwrap();

    let KeyTeleportManagerState::ReceiveAlreadyImportedWallet(wallet) = manager.state() else {
        panic!("expected already-imported result")
    };

    assert_eq!(wallet.id, fixture.wallet.id);
    assert!(Keychain::global().get_key_teleport_receive_session().unwrap().is_none());
}

#[test]
fn receive_import_refuses_a_changed_network() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let config = &Database::global().global_config;
    let original_network = config.selected_network();
    let changed_network =
        if original_network == Network::Bitcoin { Network::Signet } else { Network::Bitcoin };
    let manager = RustKeyTeleportManager::new();
    manager.start_receive().unwrap();
    let (packet, password) = sender_transfer(&receive_request(&manager));
    manager.ingest(KeyTeleportInput::Sender(packet)).unwrap();
    manager.enter_sender_password(&password).unwrap();
    config.set_selected_network(changed_network).unwrap();

    let error = manager.import_received_wallet();

    config.set_selected_network(original_network).unwrap();
    assert_eq!(error, Err(KeyTeleportAlert::ReceiveSessionScopeChanged));
    assert!(matches!(manager.state(), KeyTeleportManagerState::ReceiveMnemonicReview(_)));
}

#[test]
fn receive_decode_errors_preserve_failure_kind() {
    assert_eq!(
        KeyTeleportAlert::from_receive_decode_error(KeyTeleportError::Checksum),
        KeyTeleportAlert::WrongTeleportPassword,
    );
    assert_eq!(
        KeyTeleportAlert::from_receive_decode_error(KeyTeleportError::UnsupportedPayload(
            UnsupportedPayloadKind::Vault,
        )),
        KeyTeleportAlert::UnsupportedPayload,
    );
    assert_eq!(
        KeyTeleportAlert::from_receive_decode_error(KeyTeleportError::InvalidNotesPayload),
        KeyTeleportAlert::InvalidPayload,
    );
    assert_eq!(
        KeyTeleportAlert::from_receive_decode_error(
            KeyTeleportError::UnsupportedMnemonicWordCount(15),
        ),
        KeyTeleportAlert::InvalidPayload,
    );
    assert_eq!(
        KeyTeleportAlert::from_receive_decode_error(KeyTeleportError::NonMasterXprvPayload),
        KeyTeleportAlert::InvalidPayload,
    );
    assert_eq!(
        KeyTeleportAlert::from_receive_decode_error(KeyTeleportError::NonMainnetXprvPayload),
        KeyTeleportAlert::InvalidPayload,
    );
}

#[test]
fn expired_receive_session_is_deleted_and_not_resumed() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let session = ReceiverSession::from_private_key_bytes([3; 32]).unwrap();
    let persisted = serde_json::json!({
        "session_id": hex::encode([1_u8; 16]),
        "private_key_hex": hex::encode(session.private_key_bytes()),
        "created_at_secs": now_secs() - (24 * 60 * 60) - 1,
        "network": Database::global().global_config.selected_network(),
        "wallet_mode": Database::global().global_config.try_wallet_mode().unwrap(),
    });

    Keychain::global().save_key_teleport_receive_session(&persisted.to_string()).unwrap();
    let manager = RustKeyTeleportManager::new();

    let expired = Keychain::global().get_key_teleport_receive_session().unwrap().unwrap();
    manager.clone().dispatch(Action::StartReceive);
    let replacement = Keychain::global().get_key_teleport_receive_session().unwrap().unwrap();

    assert_ne!(replacement, expired);
    assert!(matches!(manager.state(), KeyTeleportManagerState::ReceiveReady(_)));
}

/// What an app shows for a manager: it opens with the manager's snapshot, then replaces its
/// state and alert with each reconcile message in order, as both apps do
#[derive(Debug)]
struct Screen {
    state: KeyTeleportManagerState,
    alert: Option<KeyTeleportAlert>,
}

impl Screen {
    fn open(manager: &RustKeyTeleportManager) -> Self {
        Self { state: manager.state(), alert: None }
    }

    /// Applies every message the manager sent since the last call
    fn apply(&mut self, manager: &RustKeyTeleportManager) {
        while let Ok(message) = manager.reconciler.receiver().try_recv() {
            let messages = match message {
                SingleOrMany::Single(message) => vec![message],
                SingleOrMany::Many(messages) => messages,
            };

            for message in messages {
                match message {
                    Message::UpdateState(state) => self.state = state,
                    Message::SetAlert(alert) => self.alert = Some(alert),
                    Message::ClearAlert => self.alert = None,
                }
            }
        }
    }
}

// regression for #922: a new request must clear the expiry notice it replaces
#[test]
fn restarting_receive_after_expiry_clears_the_expired_session_alert() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let session = ReceiverSession::from_private_key_bytes([4; 32]).unwrap();
    let persisted = serde_json::json!({
        "session_id": hex::encode([2_u8; 16]),
        "private_key_hex": hex::encode(session.private_key_bytes()),
        "created_at_secs": now_secs() - (24 * 60 * 60) - 1,
        "network": Database::global().global_config.selected_network(),
        "wallet_mode": Database::global().global_config.try_wallet_mode().unwrap(),
    });

    Keychain::global().save_key_teleport_receive_session(&persisted.to_string()).unwrap();
    let manager = RustKeyTeleportManager::new();

    let mut screen = Screen::open(&manager);

    manager.clone().dispatch(Action::StartReceive);
    screen.apply(&manager);
    assert_eq!(screen.alert, Some(KeyTeleportAlert::ReceiveSessionExpired));

    manager.clone().dispatch(Action::RestartReceive);
    screen.apply(&manager);

    assert!(matches!(manager.state(), KeyTeleportManagerState::ReceiveReady(_)));
    assert_eq!(screen.alert, None, "the expiry alert outlived the new request");
}

#[test]
fn receive_resume_and_ingest_refuse_a_changed_network() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let config = &Database::global().global_config;
    let original_network = config.selected_network();
    let changed_network =
        if original_network == Network::Bitcoin { Network::Signet } else { Network::Bitcoin };
    let original_manager = RustKeyTeleportManager::new();
    original_manager.start_receive().unwrap();
    let packet = sender_packet(&receive_request(&original_manager));
    config.set_selected_network(changed_network).unwrap();
    let resumed_manager = RustKeyTeleportManager::new();

    let resume_error = resumed_manager.start_receive();
    let ingest_error = original_manager.ingest(KeyTeleportInput::Sender(packet));

    config.set_selected_network(original_network).unwrap();
    assert_eq!(resume_error, Err(KeyTeleportAlert::ReceiveSessionScopeChanged));
    assert_eq!(ingest_error, Err(KeyTeleportAlert::ReceiveSessionScopeChanged));
}

#[test]
fn receive_ingest_refuses_a_changed_wallet_mode() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let config = &Database::global().global_config;
    let original_mode = config.try_wallet_mode().unwrap();
    let manager = RustKeyTeleportManager::new();
    manager.start_receive().unwrap();
    let packet = sender_packet(&receive_request(&manager));
    match original_mode {
        WalletMode::Main => config.set_decoy_mode().unwrap(),
        WalletMode::Decoy => config.set_main_mode().unwrap(),
    };

    let error = manager.ingest(KeyTeleportInput::Sender(packet));

    match original_mode {
        WalletMode::Main => config.set_main_mode().unwrap(),
        WalletMode::Decoy => config.set_decoy_mode().unwrap(),
    };
    assert_eq!(error, Err(KeyTeleportAlert::ReceiveSessionScopeChanged));
}

#[test]
fn ingest_rejects_packets_that_conflict_with_the_active_direction() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let receive_manager = RustKeyTeleportManager::new();
    receive_manager.start_receive().unwrap();
    let other_receiver = ReceiverSession::new().request().unwrap();

    let receive_error = receive_manager.ingest(KeyTeleportInput::Receiver(Arc::new(
        KeyTeleportReceiverPacket::from(other_receiver.packet),
    )));

    let fixture = SendWalletFixture::new();
    let send_manager = RustKeyTeleportManager::new();
    send_manager.start_send_from_wallet(fixture.wallet.id.clone()).unwrap();
    let receiver = ReceiverSession::new();
    let request = receiver.request().unwrap();
    let sender = SenderSession::new(&request.packet, &request.numeric_code).unwrap();
    let mnemonic = Mnemonic::from_str(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        )
        .unwrap();
    let response = sender.send(Payload::mnemonic(mnemonic).unwrap()).unwrap();
    let send_error = send_manager
        .ingest(KeyTeleportInput::Sender(Arc::new(KeyTeleportSenderPacket::from(response.packet))));

    assert_eq!(receive_error, Err(KeyTeleportAlert::ConflictingTransferDirection));
    assert_eq!(send_error, Err(KeyTeleportAlert::ConflictingTransferDirection));
}

#[test]
fn entry_actions_reject_the_opposite_active_direction() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let receive_manager = RustKeyTeleportManager::new();
    receive_manager.start_receive().unwrap();
    let wallet_id = WalletMetadata::preview_new().id;

    let send_error = receive_manager.start_send_from_wallet(wallet_id);

    assert_eq!(send_error, Err(KeyTeleportAlert::ConflictingTransferDirection));
    assert!(matches!(receive_manager.state(), KeyTeleportManagerState::ReceiveReady(_)));

    receive_manager.end_receive().unwrap();
    let fixture = SendWalletFixture::new();
    let send_manager = RustKeyTeleportManager::new();
    send_manager.start_send_from_wallet(fixture.wallet.id.clone()).unwrap();

    let receive_error = send_manager.start_receive();
    let restart_error = send_manager.restart_receive();

    assert_eq!(receive_error, Err(KeyTeleportAlert::ConflictingTransferDirection));
    assert_eq!(restart_error, Err(KeyTeleportAlert::ConflictingTransferDirection));
    assert!(matches!(send_manager.state(), KeyTeleportManagerState::SendAwaitReceiver));
}

#[test]
fn sender_packet_without_active_receive_session_returns_clear_alert() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let manager = RustKeyTeleportManager::new();
    let receiver = ReceiverSession::from_private_key_bytes([4; 32]).unwrap();
    let request = receiver.request().unwrap();
    let sender = SenderSession::new(&request.packet, &request.numeric_code).unwrap();
    let mnemonic = Mnemonic::from_str(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        )
        .unwrap();
    let response = sender.send(Payload::mnemonic(mnemonic).unwrap()).unwrap();
    let packet = KeyTeleportSenderPacket::from(response.packet);

    let error = manager.handle_action(Action::Ingest(KeyTeleportInput::Sender(Arc::new(packet))));

    assert_eq!(error, Err(KeyTeleportAlert::NoActiveReceiveSession));
}

#[test]
fn sender_packet_resumes_persisted_receive_session_before_route_appears() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let original_manager = RustKeyTeleportManager::new();
    original_manager.clone().dispatch(Action::StartReceive);
    let request = match original_manager.state() {
        KeyTeleportManagerState::ReceiveReady(state) => state,
        other => panic!("expected receive ready, got {other:?}"),
    };

    let sender = SenderSession::new(
        request.packet.as_ref(),
        &NumericCode::from_str(&request.numeric_code).unwrap(),
    )
    .unwrap();
    let mnemonic = Mnemonic::from_str(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        )
        .unwrap();
    let response = sender.send(Payload::mnemonic(mnemonic).unwrap()).unwrap();
    let manager = RustKeyTeleportManager::new();

    manager
        .handle_action(Action::Ingest(KeyTeleportInput::Sender(Arc::new(
            KeyTeleportSenderPacket::from(response.packet),
        ))))
        .unwrap();
    manager.handle_action(Action::StartReceive).unwrap();

    assert!(matches!(manager.state(), KeyTeleportManagerState::ReceiveEnterPassword));
}

#[test]
fn wallet_started_send_keeps_wallet_fixed_while_awaiting_receiver() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let fixture = SendWalletFixture::new();
    let manager = RustKeyTeleportManager::new();

    manager.handle_action(Action::StartSendFromWallet(fixture.wallet.id.clone())).unwrap();

    let KeyTeleportManagerState::SendAwaitReceiver = manager.state() else {
        panic!("expected wallet-fixed send state")
    };

    let model = manager.model.lock();
    let Phase::Send(SendPhase::AwaitReceiver { wallet }) = &model.phase else {
        panic!("expected wallet-fixed private phase")
    };

    assert_eq!(wallet, &fixture.wallet);
}

#[test]
fn receiver_started_send_requires_wallet_choice() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let fixture = SendWalletFixture::new();
    let manager = RustKeyTeleportManager::new();
    let receiver = ReceiverSession::from_private_key_bytes([10; 32]).unwrap();
    let request = receiver.request().unwrap();

    manager
        .start_send_with_receiver_packet(Arc::new(KeyTeleportReceiverPacket::from(request.packet)))
        .unwrap();

    let KeyTeleportManagerState::SendChooseWallet(state) = manager.state() else {
        panic!("expected wallet choice state")
    };

    assert_eq!(state.eligible_wallets, vec![fixture.wallet.clone()]);
}

#[test]
fn receiver_code_reaches_send_ready_for_mnemonic() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let fixture = SendWalletFixture::new();
    let manager = RustKeyTeleportManager::new();
    let receiver = ReceiverSession::from_private_key_bytes([11; 32]).unwrap();
    let request = receiver.request().unwrap();

    manager.start_send_from_wallet(fixture.wallet.id.clone()).unwrap();
    manager
        .start_send_with_receiver_packet(Arc::new(KeyTeleportReceiverPacket::from(request.packet)))
        .unwrap();
    manager.enter_receiver_code(request.numeric_code.as_str()).unwrap();

    let model = manager.model.lock();
    let Phase::Send(SendPhase::Ready(ready)) = &model.phase else { panic!("expected send ready") };
    assert_eq!(ready.selected_wallet, fixture.wallet);
    assert!(matches!(
        receiver.decode(ready.packet.as_ref(), &ready.password.0).unwrap(),
        DecodedPayload::Mnemonic(_)
    ));
}

#[test]
fn fixed_wallet_send_ignores_other_wallets_with_unreadable_secrets() {
    use cove_cspp::CsppStore as _;

    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let fixture = SendWalletFixture::new();
    let database = Database::global();
    let network = fixture.wallet.network;
    let mode = fixture.wallet.wallet_mode;

    let mut corrupt = WalletMetadata::preview_new();
    corrupt.network = network;
    corrupt.wallet_mode = mode;
    database
        .wallets
        .save_all_wallets(network, mode, vec![fixture.wallet.clone(), corrupt.clone()])
        .unwrap();
    Keychain::global()
        .save(format!("{}::wallet_mnemonic", corrupt.id), "garbage-secret".to_string())
        .unwrap();
    Keychain::global()
        .save(
            format!("{}::wallet_mnemonic_encryption_key_and_nonce", corrupt.id),
            "garbage-cryptor".to_string(),
        )
        .unwrap();

    assert_eq!(eligible_wallets().unwrap(), vec![fixture.wallet.clone()]);
    assert_eq!(eligible_wallet_by_id(&fixture.wallet.id).unwrap(), fixture.wallet);

    let manager = RustKeyTeleportManager::new();
    let request = ReceiverSession::from_private_key_bytes([21; 32]).unwrap().request().unwrap();
    manager.start_send_from_wallet(fixture.wallet.id.clone()).unwrap();

    manager
        .start_send_with_receiver_packet(Arc::new(KeyTeleportReceiverPacket::from(request.packet)))
        .unwrap();

    let KeyTeleportManagerState::SendEnterCode(state) = manager.state() else {
        panic!("expected receiver code entry")
    };

    assert_eq!(state.selected_wallet, fixture.wallet);
    assert_eq!(
        eligible_wallet_by_id(&WalletMetadata::preview_new().id),
        Err(KeyTeleportAlert::IneligibleWallet)
    );

    assert!(Keychain::global().delete_wallet_items(&corrupt.id));
}

#[test]
fn end_receive_during_send_ready_preserves_receive_session_and_send_state() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let fixture = SendWalletFixture::new();
    let receive_manager = RustKeyTeleportManager::new();
    receive_manager.start_receive().unwrap();
    assert!(Keychain::global().get_key_teleport_receive_session().unwrap().is_some());

    let manager = RustKeyTeleportManager::new();
    let receiver = ReceiverSession::from_private_key_bytes([14; 32]).unwrap();
    let request = receiver.request().unwrap();
    manager.start_send_from_wallet(fixture.wallet.id.clone()).unwrap();
    manager
        .start_send_with_receiver_packet(Arc::new(KeyTeleportReceiverPacket::from(request.packet)))
        .unwrap();
    manager.enter_receiver_code(request.numeric_code.as_str()).unwrap();
    assert!(matches!(manager.state(), KeyTeleportManagerState::SendReady(_)));

    assert_eq!(
        manager.handle_action(Action::EndReceive),
        Err(KeyTeleportAlert::ConflictingTransferDirection)
    );
    assert_eq!(
        manager.handle_action(Action::FinishReview),
        Err(KeyTeleportAlert::ConflictingTransferDirection)
    );
    assert!(matches!(manager.state(), KeyTeleportManagerState::SendReady(_)));
    assert!(Keychain::global().get_key_teleport_receive_session().unwrap().is_some());
}

#[test]
fn receiver_code_reaches_send_ready_for_xprv_stash() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let xprv = bdk_wallet::bitcoin::bip32::Xpriv::new_master(
        bdk_wallet::bitcoin::Network::Bitcoin,
        &[13; 32],
    )
    .unwrap();
    let fixture = SendWalletFixture::with_secret(WalletSecret::try_from(xprv).unwrap());
    let manager = RustKeyTeleportManager::new();
    let receiver = ReceiverSession::from_private_key_bytes([12; 32]).unwrap();
    let request = receiver.request().unwrap();

    manager.start_send_from_wallet(fixture.wallet.id.clone()).unwrap();
    manager
        .start_send_with_receiver_packet(Arc::new(KeyTeleportReceiverPacket::from(request.packet)))
        .unwrap();
    manager.enter_receiver_code(request.numeric_code.as_str()).unwrap();

    let model = manager.model.lock();
    let Phase::Send(SendPhase::Ready(ready)) = &model.phase else { panic!("expected send ready") };
    assert_eq!(ready.selected_wallet, fixture.wallet);
    let DecodedPayload::Xprv(decoded) =
        receiver.decode(ready.packet.as_ref(), &ready.password.0).unwrap()
    else {
        panic!("expected xprv")
    };

    assert_eq!(decoded.expose_string(), xprv.to_string());
}

#[test]
fn receiver_code_sends_a_testnet_encoded_master_key() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let config = &Database::global().global_config;
    let original_network = config.selected_network();
    config.set_selected_network(Network::Signet).unwrap();

    // Cove stores a master key in its wallet's network form, so a Signet wallet holds a tprv
    let tprv = bdk_wallet::bitcoin::bip32::Xpriv::new_master(
        bdk_wallet::bitcoin::Network::Signet,
        &[14; 32],
    )
    .unwrap();
    let stored = WalletXprv::parse(tprv.to_string()).unwrap();
    assert!(stored.expose().starts_with("tprv"));

    let fixture = SendWalletFixture::with_secret(WalletSecret::Xpriv(stored));
    let manager = RustKeyTeleportManager::new();
    let receiver = ReceiverSession::from_private_key_bytes([14; 32]).unwrap();
    let request = receiver.request().unwrap();
    manager.start_send_from_wallet(fixture.wallet.id.clone()).unwrap();
    manager
        .start_send_with_receiver_packet(Arc::new(KeyTeleportReceiverPacket::from(request.packet)))
        .unwrap();

    let result = manager.enter_receiver_code(request.numeric_code.as_str());
    let ready = match manager.state() {
        KeyTeleportManagerState::SendReady(ready) => Some(ready),
        _ => None,
    };

    config.set_selected_network(original_network).unwrap();
    assert_eq!(result, Ok(()));

    let ready = ready.expect("expected send ready");
    let DecodedPayload::Xprv(decoded) =
        receiver.decode(ready.packet.as_ref(), &ready.password.0).unwrap()
    else {
        panic!("expected xprv")
    };

    // the receiver rebuilds the same Signet wallet from the transferred key material
    let decoded = WalletXprv::parse(decoded.expose_string()).unwrap();
    let address_type = ready.selected_wallet.address_type;
    let sent = WalletSecret::Xpriv(WalletXprv::try_from(tprv).unwrap())
        .into_descriptors(Network::Signet, address_type);
    let received = WalletSecret::Xpriv(decoded).into_descriptors(Network::Signet, address_type);

    assert_eq!(
        PublicWalletIdentity::from_descriptors(&received),
        PublicWalletIdentity::from_descriptors(&sent)
    );
}

#[test]
fn receiver_code_revalidates_the_wallet_before_reading_its_secret() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let fixture = SendWalletFixture::new();
    let manager = RustKeyTeleportManager::new();
    let receiver = ReceiverSession::from_private_key_bytes([22; 32]).unwrap();
    let request = receiver.request().unwrap();
    manager.start_send_from_wallet(fixture.wallet.id.clone()).unwrap();
    manager
        .start_send_with_receiver_packet(Arc::new(KeyTeleportReceiverPacket::from(request.packet)))
        .unwrap();
    Database::global()
        .wallets
        .save_all_wallets(fixture.wallet.network, fixture.wallet.wallet_mode, Vec::new())
        .unwrap();

    let error = manager.enter_receiver_code(request.numeric_code.as_str());

    assert_eq!(error, Err(KeyTeleportAlert::IneligibleWallet));
    assert!(matches!(manager.state(), KeyTeleportManagerState::SendEnterCode(_)));
}

#[test]
fn receiver_code_rejects_a_replaced_wallet_secret() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let fixture = SendWalletFixture::new();
    let manager = RustKeyTeleportManager::new();
    let receiver = ReceiverSession::from_private_key_bytes([23; 32]).unwrap();
    let request = receiver.request().unwrap();
    manager.start_send_from_wallet(fixture.wallet.id.clone()).unwrap();
    manager
        .start_send_with_receiver_packet(Arc::new(KeyTeleportReceiverPacket::from(request.packet)))
        .unwrap();
    let before = manager.state();
    let replacement = Mnemonic::from_entropy(&[1_u8; 16]).unwrap();
    Keychain::global().delete_wallet_secret(&fixture.wallet.id);
    Keychain::global()
        .save_wallet_secret(&fixture.wallet.id, WalletSecret::Mnemonic(replacement))
        .unwrap();

    let error = manager.enter_receiver_code(request.numeric_code.as_str());

    assert_eq!(error, Err(KeyTeleportAlert::IneligibleWallet));
    assert_eq!(manager.state(), before);
}

#[test]
fn wrong_receiver_code_keeps_pending_send_for_retry() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let manager = RustKeyTeleportManager::new();
    let receiver = ReceiverSession::from_private_key_bytes([6; 32]).unwrap();
    let request = receiver.request().unwrap();
    let wrong_code = (0..100)
        .map(|value| format!("{value:08}"))
        .find(|code| {
            code != request.numeric_code.as_str()
                && SenderSession::new(&request.packet, &NumericCode::from_str(code).unwrap())
                    .is_err()
        })
        .expect("test fixture should have at least one invalid wrong code");
    let wallet = WalletMetadata::preview_new();
    let packet = Arc::new(KeyTeleportReceiverPacket::from(request.packet));
    manager.set_phase(Phase::Send(SendPhase::EnterCode { packet, wallet }));

    let error = manager.enter_receiver_code(&wrong_code);

    assert_eq!(error, Err(KeyTeleportAlert::WrongReceiverCode));
    assert!(matches!(&manager.model.lock().phase, Phase::Send(SendPhase::EnterCode { .. })));
}

#[test]
fn send_eligibility_requires_hot_wallet_with_keychain_secret() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let mut hot_wallet = WalletMetadata::preview_new();
    let mnemonic = Mnemonic::from_str(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        )
        .unwrap();

    assert!(!is_send_eligible(&hot_wallet).unwrap());

    Keychain::global().save_wallet_key(&hot_wallet.id, mnemonic).unwrap();
    assert!(is_send_eligible(&hot_wallet).unwrap());

    let unsupported_mnemonic = Mnemonic::from_entropy(&[0_u8; 20]).unwrap();
    Keychain::global().delete_wallet_secret(&hot_wallet.id);
    Keychain::global().save_wallet_key(&hot_wallet.id, unsupported_mnemonic).unwrap();
    assert!(!is_send_eligible(&hot_wallet).unwrap());

    let xpriv = bdk_wallet::bitcoin::bip32::Xpriv::new_master(
        bdk_wallet::bitcoin::Network::Bitcoin,
        &[9; 32],
    )
    .unwrap();
    Keychain::global().delete_wallet_secret(&hot_wallet.id);
    Keychain::global()
        .save_wallet_secret(&hot_wallet.id, WalletSecret::try_from(xpriv).unwrap())
        .unwrap();
    assert!(is_send_eligible(&hot_wallet).unwrap());

    hot_wallet.wallet_type = WalletType::Cold;
    assert!(!is_send_eligible(&hot_wallet).unwrap());

    Keychain::global().delete_wallet_items(&hot_wallet.id);
}

#[test]
fn receiver_code_outside_the_digit_alphabet_is_rejected_then_correct_code_succeeds() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let fixture = SendWalletFixture::new();
    let manager = RustKeyTeleportManager::new();
    let receiver = ReceiverSession::from_private_key_bytes([31; 32]).unwrap();
    let request = receiver.request().unwrap();

    manager.start_send_from_wallet(fixture.wallet.id.clone()).unwrap();
    manager
        .start_send_with_receiver_packet(Arc::new(KeyTeleportReceiverPacket::from(request.packet)))
        .unwrap();

    // letters, wrong lengths, and non-ascii digits must never reach the protocol
    for bad_code in
        ["ABCDEFGH", "1234567", "123456789", "1234-567", "1234567a", "１２３４５６７８", ""]
    {
        assert_eq!(
            manager.enter_receiver_code(bad_code),
            Err(KeyTeleportAlert::WrongReceiverCode),
            "{bad_code:?} should be rejected"
        );
        assert!(matches!(manager.state(), KeyTeleportManagerState::SendEnterCode(_)));
    }

    // the displayed grouping (a space in the middle) is accepted
    let digits = request.numeric_code.as_str();
    manager.enter_receiver_code(&format!("{} {}", &digits[..4], &digits[4..])).unwrap();

    let KeyTeleportManagerState::SendReady(ready) = manager.state() else {
        panic!("expected send ready after the correct code")
    };
    assert_eq!(ready.selected_wallet, fixture.wallet);
}

#[test]
fn sender_password_outside_the_alphabet_is_rejected_then_correct_password_succeeds() {
    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let manager = RustKeyTeleportManager::new();
    manager.start_receive().unwrap();
    let (packet, password) = sender_transfer(&receive_request(&manager));

    manager.ingest(KeyTeleportInput::Sender(packet)).unwrap();

    // '9' and '$' are outside the base32 alphabet, and the length checks apply after
    // normalization. Each input is derived from the real password, so it only fails for the
    // reason under test, and the message names the case instead of echoing the password
    let rejected = [
        ("non-base32 digit", format!("{}9", &password[..7])),
        ("symbol", format!("{}$", &password[..7])),
        ("too short", password[..3].to_string()),
        ("too long", format!("{password}{}", &password[..4])),
        ("empty", String::new()),
    ];

    for (case, bad_password) in rejected {
        assert_eq!(
            manager.enter_sender_password(&bad_password),
            Err(KeyTeleportAlert::WrongTeleportPassword),
            "{case} should be rejected"
        );
        assert!(matches!(manager.state(), KeyTeleportManagerState::ReceiveEnterPassword));
        assert!(Keychain::global().get_key_teleport_receive_session().unwrap().is_some());
    }

    manager.enter_sender_password(&password.to_lowercase()).unwrap();

    let KeyTeleportManagerState::ReceiveMnemonicReview(review) = manager.state() else {
        panic!("expected mnemonic review after the correct password")
    };
    assert_eq!(review.word_count, 12);
}

#[test]
fn send_start_reports_distinct_alerts_for_no_eligible_ineligible_and_unreadable_wallets() {
    use cove_cspp::CsppStore as _;

    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();

    // the fixture restores the original wallet list on drop
    let fixture = SendWalletFixture::new();
    let database = Database::global();
    let (network, mode) = (fixture.wallet.network, fixture.wallet.wallet_mode);

    let mut cold = WalletMetadata::preview_new();
    cold.network = network;
    cold.wallet_mode = mode;
    cold.wallet_type = WalletType::Cold;

    let mut unreadable = WalletMetadata::preview_new();
    unreadable.network = network;
    unreadable.wallet_mode = mode;

    database
        .wallets
        .save_all_wallets(network, mode, vec![cold.clone(), unreadable.clone()])
        .unwrap();
    Keychain::global()
        .save(format!("{}::wallet_mnemonic", unreadable.id), "garbage-secret".to_string())
        .unwrap();
    Keychain::global()
        .save(
            format!("{}::wallet_mnemonic_encryption_key_and_nonce", unreadable.id),
            "garbage-cryptor".to_string(),
        )
        .unwrap();

    let manager = RustKeyTeleportManager::new();
    let request = ReceiverSession::from_private_key_bytes([41; 32]).unwrap().request().unwrap();
    let packet = Arc::new(KeyTeleportReceiverPacket::from(request.packet));

    assert_eq!(
        manager.start_send_with_receiver_packet(packet),
        Err(KeyTeleportAlert::NoEligibleWallets)
    );
    assert_eq!(manager.start_send_from_wallet(cold.id), Err(KeyTeleportAlert::IneligibleWallet));
    assert!(matches!(
        manager.start_send_from_wallet(unreadable.id.clone()),
        Err(KeyTeleportAlert::Keychain(_))
    ));
    assert_eq!(manager.state(), KeyTeleportManagerState::Idle);

    assert!(Keychain::global().delete_wallet_items(&unreadable.id));
}

// regression for #988: a key received over KeyTeleport is stored in the receiving wallet's form,
// and sending it on re-encodes it for the wire, so the next receiver gets the key the sender had
#[test]
fn received_xprv_is_stored_in_the_wallet_network_form_and_sent_on_as_an_xprv() {
    use bdk_wallet::bitcoin::bip32::Xpriv;

    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    crate::test_support::ensure_tokio_runtime();
    let config = &Database::global().global_config;
    let original_network = config.selected_network();
    config.set_selected_network(Network::Signet).unwrap();

    let xprv = Xpriv::new_master(bdk_wallet::bitcoin::Network::Bitcoin, &[17; 32]).unwrap();
    let receive_manager = RustKeyTeleportManager::new();
    receive_manager.start_receive().unwrap();
    let request = receive_request(&receive_manager);
    let sender = SenderSession::new(
        request.packet.as_ref(),
        &NumericCode::from_str(&request.numeric_code).unwrap(),
    )
    .unwrap();
    let response = sender.send(Payload::xprv(xprv.to_string()).unwrap()).unwrap();

    receive_manager
        .ingest(KeyTeleportInput::Sender(Arc::new(KeyTeleportSenderPacket::from(response.packet))))
        .unwrap();
    receive_manager.enter_sender_password(&response.password.as_display_text()).unwrap();
    let imported = receive_manager.import_received_wallet();
    let state = receive_manager.state();

    let KeyTeleportManagerState::ReceiveImportedWallet(wallet) = state else {
        config.set_selected_network(original_network).unwrap();

        // the received key flows into both values, so the message prints neither
        panic!("expected a new imported wallet, import succeeded: {}", imported.is_ok())
    };

    let stored = Keychain::global().get_wallet_secret(&wallet.id).unwrap().unwrap();
    let stored = stored.as_xprv().unwrap().to_xpriv();

    let send_manager = RustKeyTeleportManager::new();
    let receiver = ReceiverSession::from_private_key_bytes([18; 32]).unwrap();
    let next_request = receiver.request().unwrap();
    send_manager.start_send_from_wallet(wallet.id.clone()).unwrap();
    send_manager
        .start_send_with_receiver_packet(Arc::new(KeyTeleportReceiverPacket::from(
            next_request.packet,
        )))
        .unwrap();
    send_manager.enter_receiver_code(next_request.numeric_code.as_str()).unwrap();

    let sent = {
        let model = send_manager.model.lock();
        let Phase::Send(SendPhase::Ready(ready)) = &model.phase else {
            panic!("expected send ready")
        };

        receiver.decode(ready.packet.as_ref(), &ready.password.0).unwrap()
    };

    crate::wallet::test_support::remove_wallet(&wallet.id);
    config.set_selected_network(original_network).unwrap();

    assert_eq!(wallet.network, Network::Signet);
    assert_eq!(stored.network, bdk_wallet::bitcoin::NetworkKind::Test);
    assert_eq!(stored.private_key, xprv.private_key);
    assert_eq!(stored.chain_code, xprv.chain_code);

    let DecodedPayload::Xprv(sent) = sent else { panic!("expected xprv") };
    assert_eq!(sent.expose_string(), xprv.to_string());
}

/// The unsigned PSBT from the BIP 174 test vectors, as text someone might paste
const BIP174_UNSIGNED_PSBT_BASE64: &str = "cHNidP8BAJoCAAAAAljoeiG1ba8MI76OcHBFbDNvfLqlyHV5JPVFiHuyq911AAAAAAD/////g40EJ9DsZQpoqka7CwmK6kQiwHGyyng1Kgd5WdB86h0BAAAAAP////8CcKrwCAAAAAAWABTYXCtx0AYLCcmIauuBXlCZHdoSTQDh9QUAAAAAFgAUAK6pouXw+HaliN9VRuh0LR2HAI8AAAAAAAAAAAA=";

/// What pasted text became once both apps routed it into the KeyTeleport sender
#[derive(Debug, PartialEq, Eq)]
enum SenderPaste {
    /// A receiver request, handed to the manager
    Ingested,
    /// Parsed as some other format, which the apps reject without calling the manager
    OtherFormat,
    /// Failed to parse, which the apps also reject
    Unparsed(crate::multi_format::MultiFormatError),
}

/// Routes text the way both apps route a paste into the KeyTeleport sender: parse it, then
/// hand only a receiver request to the manager
fn paste_into_sender(manager: &RustKeyTeleportManager, text: &str) -> SenderPaste {
    use crate::multi_format::MultiFormat;

    match MultiFormat::try_from_string(text) {
        Ok(MultiFormat::KeyTeleportReceiver(packet)) => {
            manager.ingest(KeyTeleportInput::Receiver(packet)).expect("receiver request ingests");
            SenderPaste::Ingested
        }

        Ok(_) => SenderPaste::OtherFormat,
        Err(error) => SenderPaste::Unparsed(error),
    }
}

#[test]
fn sender_rejects_psbt_text_without_reading_or_importing_a_secret() {
    use base64::{Engine as _, prelude::BASE64_STANDARD};
    use bdk_wallet::bitcoin::Network as BitcoinNetwork;
    use keyteleport::{Packet, PsbtPacket};

    use crate::{
        multi_format::MultiFormatError,
        test_support::hardware_signing::{SIGNER_MNEMONIC, TestSigner, external_address},
    };

    let _guard = crate::test_support::global_state_test_lock().blocking_lock();
    init_globals();
    let fixture = SendWalletFixture::new();
    let manager = RustKeyTeleportManager::new();
    let database = Database::global();
    let wallets_before =
        database.wallets.get_all(fixture.wallet.network, fixture.wallet.wallet_mode).unwrap();

    manager.start_send_from_wallet(fixture.wallet.id.clone()).unwrap();
    crate::test_support::shared_mock_keychain().record_reads();

    let unsigned = BASE64_STANDARD.decode(BIP174_UNSIGNED_PSBT_BASE64).unwrap();
    let signed = TestSigner::new(SIGNER_MNEMONIC, BitcoinNetwork::Signet)
        .signed_spend_of_its_own_funds(&external_address(BitcoinNetwork::Signet))
        .serialize();

    let packet = Packet::Psbt(PsbtPacket::new(unsigned.clone()));

    let pastes = [
        (
            "unsigned base64",
            BIP174_UNSIGNED_PSBT_BASE64.to_string(),
            SenderPaste::Unparsed(MultiFormatError::PsbtNotSigned),
        ),
        (
            "unsigned hex",
            hex::encode(&unsigned),
            SenderPaste::Unparsed(MultiFormatError::PsbtNotSigned),
        ),
        ("signed base64", BASE64_STANDARD.encode(&signed), SenderPaste::OtherFormat),
        (
            "KeyTeleport PSBT packet",
            packet.to_bbqr_part().unwrap(),
            SenderPaste::Unparsed(MultiFormatError::KeyTeleportPsbtNotSupported),
        ),
        (
            "KeyTeleport PSBT link",
            packet.to_url().unwrap(),
            SenderPaste::Unparsed(MultiFormatError::KeyTeleportPsbtNotSupported),
        ),
    ];

    for (label, text, expected) in pastes {
        assert_eq!(paste_into_sender(&manager, &text), expected, "{label}");

        // text handed straight to the manager is refused too, so its state below is the state
        // after it saw the PSBT and not only after the apps filtered it out
        let ingested = manager
            .ingest(KeyTeleportInput::MultiFormat(crate::multi_format::StringOrData::String(text)));

        assert!(
            matches!(
                ingested,
                Err(KeyTeleportAlert::UnsupportedPsbt | KeyTeleportAlert::ParseFailed)
            ),
            "{label}: the sender did not refuse PSBT text"
        );

        // the sender keeps waiting for the receiver's request with its wallet fixed, and never
        // reaches the step that reads and encrypts the wallet secret
        let model = manager.model.lock();
        let Phase::Send(SendPhase::AwaitReceiver { wallet }) = &model.phase else {
            panic!("{label}: the sender left the receiver request step")
        };

        assert_eq!(wallet, &fixture.wallet, "{label}");
    }

    // no key of the wallet being sent, its secret included, was read while refusing the pastes
    let wallet_key_prefix = fixture.wallet.id.to_string();
    let wallet_reads: Vec<_> = crate::test_support::shared_mock_keychain()
        .take_recorded_reads()
        .into_iter()
        .filter(|key| key.starts_with(&wallet_key_prefix))
        .collect();

    assert_eq!(wallet_reads, Vec::<String>::new(), "refusing PSBT text read the wallet's keys");

    // nothing was imported, and no receive session was started on this device
    assert_eq!(
        database.wallets.get_all(fixture.wallet.network, fixture.wallet.wallet_mode).unwrap(),
        wallets_before
    );

    assert_eq!(Keychain::global().get_key_teleport_receive_session().unwrap(), None);

    // the sender is still usable: the receiver's real request moves it on to the code step
    let receiver = ReceiverSession::from_private_key_bytes([12; 32]).unwrap();
    let request = receiver.request().unwrap();
    let request = KeyTeleportReceiverPacket::from(request.packet).bbqr_part().unwrap();

    assert_eq!(paste_into_sender(&manager, &request), SenderPaste::Ingested);
    assert!(matches!(manager.state(), KeyTeleportManagerState::SendEnterCode(_)));
}
