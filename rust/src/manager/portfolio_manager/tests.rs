use std::{sync::Arc, time::Duration};

use bdk_wallet::{
    KeychainKind,
    chain::BlockId,
    test_utils::{
        ReceiveTo, insert_checkpoint, insert_tx, receive_output, receive_output_in_latest_block,
    },
};
use bitcoin::{
    Amount, BlockHash, Transaction, TxIn, TxOut, absolute::LockTime, hashes::Hash as _,
    transaction::Version,
};
use cove_tokio::task;
use parking_lot::RwLock;

use super::{
    projection::{PortfolioAmounts, PortfolioFreshness},
    test_support::{pause, traffic},
    *,
};
use crate::{
    database::{
        global_config::GlobalConfigKey,
        portfolio::test_support::{bytes, replace},
        wallet::{WalletMetadataPatch, WalletUserMetadataPatch},
    },
    manager::{
        auth_manager::test_support::{unlocked_default, unlocked_with_dashboard},
        deferred_sender::MessageSender,
        wallet_manager::{WalletScanStatus, WalletSnapshot, actor::WalletActor},
    },
    network::Network,
    test_support::{bip84_keys::random_mnemonic, wallet_target::WalletTargetGuard},
    wallet::{
        Wallet,
        metadata::{WalletMetadata, WalletMode, WalletType},
    },
    wallet_lifecycle::{ShutdownDeadlineTier, WalletLifecycleCoordinator},
};

const WAIT: Duration = Duration::from_secs(10);

fn setup() -> (tokio::sync::MutexGuard<'static, ()>, WalletTargetGuard) {
    let lock = crate::test_support::global_state_test_lock().blocking_lock();
    crate::test_support::ensure_tokio_runtime();
    crate::database::test_support::init_test_database();
    crate::test_support::init_test_keychain();
    let guard = WalletTargetGuard::empty_both_modes(Network::Bitcoin);
    (lock, guard)
}

fn funded(sats: u64) -> Wallet {
    let mut wallet = Wallet::try_new_persisted_from_mnemonic_segwit(
        WalletMetadata::preview_new(),
        random_mnemonic(),
        None,
    )
    .unwrap();

    insert_checkpoint(
        &mut wallet.bdk,
        BlockId { height: 1, hash: BlockHash::from_byte_array([2; 32]) },
    );
    receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(sats));
    wallet.persist().unwrap();
    Database::global().wallets.save_restored_wallet_metadata(wallet.metadata.clone()).unwrap();
    wallet
}

fn ready(manager: &Arc<PortfolioManager>, after: u64) -> (u64, PortfolioView) {
    let manager = manager.clone();
    let mut changes = manager.notifications.clone();
    task::block_on(async move {
        tokio::time::timeout(WAIT, async {
            loop {
                match manager.state() {
                    PortfolioState::Ready { revision, view } if revision > after => {
                        return (revision, view);
                    }
                    PortfolioState::Unavailable | PortfolioState::Cleared => panic!("no portfolio"),
                    _ => changes.changed().await.unwrap(),
                }
            }
        })
        .await
        .unwrap()
    })
}

#[test]
fn asymmetric_transfer_and_overlapping_descriptors_count_each_coin_and_tx_once() {
    let (_lock, _guard) = setup();
    let mut source = funded(50_000);
    let mut destination = funded(5_000);
    let input = source.bdk.list_unspent().next().unwrap().outpoint;
    let address = destination.bdk.next_unused_address(KeychainKind::External);
    let payment = Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn { previous_output: input, ..Default::default() }],
        output: vec![TxOut {
            value: Amount::from_sat(49_000),
            script_pubkey: address.script_pubkey(),
        }],
    };

    let txid = payment.compute_txid();
    insert_tx(&mut destination.bdk, payment.clone());
    let mut copy = source.metadata.clone();
    copy.id = cove_types::WalletId::new();
    copy.wallet_type = WalletType::WatchOnly;
    let overlapping = Projection::extract(&source.bdk);

    let build = |source: &Wallet| {
        PortfolioView::build(
            &[
                (source.metadata.clone(), Some(Projection::extract(&source.bdk))),
                (copy.clone(), Some(overlapping.clone())),
                (destination.metadata.clone(), Some(Projection::extract(&destination.bdk))),
            ],
            5000,
        )
    };

    let before = build(&source);
    assert_eq!(before.summary.visible_total_sats, 54_000);
    assert_eq!(before.summary.visible_balance.untrusted_pending, 49_000);
    assert_eq!(before.activity.len(), 3);
    let transfer = before.activity.iter().find(|entry| entry.txid.0 == txid).unwrap();
    assert_eq!(transfer.sources, [source.id.clone(), copy.id.clone()]);
    assert_eq!(transfer.destinations, [destination.id.clone()]);
    assert_eq!((transfer.owned_inputs_sats, transfer.owned_outputs_sats), (50_000, 49_000));

    insert_tx(&mut source.bdk, payment);
    let after = build(&source);
    assert_eq!(after.summary.visible_total_sats, 54_000);
    assert_eq!(after.activity.iter().filter(|entry| entry.txid.0 == txid).count(), 1);
    assert_eq!(after.activity[0].sources, transfer.sources);
}

#[test]
fn coverage_and_visibility_are_independent_of_spendability() {
    let (_lock, _guard) = setup();
    let mut visible = funded(8_000);
    let mut hidden = funded(99_999);
    visible.metadata.wallet_type = WalletType::Cold;
    visible.metadata.internal.performed_full_scan_at = Some(1);
    visible.metadata.internal.last_scan_finished = Some(Duration::from_secs(1));
    hidden.metadata.sensitive_visible = false;
    let empty = Wallet::preview_new_wallet_with_metadata(WalletMetadata::preview_new());
    let rows = [
        (visible.metadata.clone(), Some(Projection::extract(&visible.bdk))),
        (hidden.metadata.clone(), Some(Projection::extract(&hidden.bdk))),
        (empty.metadata.clone(), Some(Projection::extract(&empty.bdk))),
        (WalletMetadata::preview_new(), None),
    ];

    let view = PortfolioView::build(&rows, 5000);
    assert_eq!(view.summary.visible_total_sats, 8_000);
    assert_eq!(view.summary.hidden_wallets, 1);
    assert_eq!((view.summary.stale_wallets, view.summary.unsynced_wallets), (1, 3));
    assert_eq!(view.wallets[0].wallet_type, WalletType::Cold);
    assert_eq!(view.wallets[1].amounts, PortfolioAmounts::Hidden);
    assert_eq!(view.activity.len(), 1);
    assert_eq!(view.activity[0].owned_outputs_sats, 8_000);
    assert_eq!(
        view.wallets.iter().map(|w| w.freshness).collect::<Vec<_>>(),
        [
            PortfolioFreshness::Stale,
            PortfolioFreshness::Partial,
            PortfolioFreshness::NeverSynced,
            PortfolioFreshness::Unavailable,
        ]
    );
    assert_eq!(PortfolioView::build(&rows, 100).wallets[0].freshness, PortfolioFreshness::Synced);
}

#[test]
fn open_and_closed_reads_do_not_start_watchers_or_node_requests() {
    let (_lock, _guard) = setup();
    let mut wallet = funded(9000);
    receive_output(&mut wallet.bdk, Amount::from_sat(2000), ReceiveTo::Mempool(42));
    wallet.persist().unwrap();
    let (sender, _messages) = flume::unbounded();
    let db =
        crate::database::wallet_data::WalletDataDb::new_or_existing(wallet.id.clone()).unwrap();
    let snapshot = WalletSnapshot { balance: wallet.balance(), transactions: vec![] };
    let mut actor = WalletActor::new_with_db(
        wallet,
        MessageSender::new(sender),
        Arc::new(RwLock::new(WalletScanStatus::Idle)),
        Arc::new(RwLock::new(snapshot)),
        db,
    );

    let before = traffic();
    let manager = unlocked_with_dashboard().portfolio_manager().unwrap();
    let (_, closed) = ready(&manager, 0);
    assert_eq!(closed.summary.visible_total_sats, 11_000);
    assert_eq!(closed.activity.len(), 2);

    // exercise the actor handler directly so normal actor startup cannot launch its node check
    let session = manager.session;
    let projection = task::block_on(async move {
        let (reply, response) = flume::bounded(1);
        actor.portfolio_projection(session, reply).await.unwrap().await.unwrap();
        response.try_recv().unwrap().unwrap()
    });

    let opened = PortfolioView::build(
        &[(Database::global().wallets.all().unwrap().remove(0), Some(projection))],
        100,
    );
    assert_eq!(opened, closed);
    assert_eq!(traffic(), before);
}

#[test]
fn sqlite_wins_after_missing_corrupt_or_stale_cache_and_privacy_changes() {
    let (_lock, _guard) = setup();
    let mut wallet = funded(4000);
    let manager = unlocked_with_dashboard().portfolio_manager().unwrap();
    let (_, view) = ready(&manager, 0);
    assert_eq!(view.summary.visible_total_sats, 4000);
    let original = bytes(&wallet.metadata).unwrap();
    let mut other_mode = wallet.metadata.clone();
    other_mode.wallet_mode = WalletMode::Decoy;
    assert_eq!(bytes(&other_mode), None);
    replace(&other_mode, b"other mode");

    drop(PortfolioBarrier::enter());
    replace(&wallet.metadata, b"corrupt");
    let manager = unlocked_with_dashboard().portfolio_manager().unwrap();
    assert_eq!(ready(&manager, 0).1.summary.visible_total_sats, 4000);
    assert_eq!(bytes(&wallet.metadata).unwrap(), original);

    drop(PortfolioBarrier::enter());
    receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(6000));
    wallet.persist().unwrap();
    assert_eq!(bytes(&wallet.metadata).unwrap(), original);
    let manager = unlocked_with_dashboard().portfolio_manager().unwrap();
    let (revision, rebuilt) = ready(&manager, 0);
    assert_eq!(rebuilt.summary.visible_total_sats, 10_000);
    assert_ne!(bytes(&wallet.metadata).unwrap(), original);
    assert_eq!(bytes(&other_mode).unwrap(), b"other mode");

    Database::global()
        .wallets
        .patch_wallet_metadata(
            &wallet.id,
            wallet.network,
            WalletMode::Main,
            WalletMetadataPatch::UserFacing(WalletUserMetadataPatch {
                sensitive_visible: Some(false),
                ..Default::default()
            }),
        )
        .unwrap();
    let (_, hidden) = ready(&manager, revision);
    assert_eq!(hidden.summary.visible_total_sats, 0);
    assert_eq!(hidden.summary.hidden_wallets, 1);
    assert!(hidden.activity.is_empty());
    assert!(
        matches!(manager.changes_since(revision), PortfolioUpdate::Replace(PortfolioState::Ready { view, .. }) if view == hidden)
    );
}

struct Events(flume::Sender<PortfolioReconcileMessage>);

impl PortfolioReconciler for Events {
    fn reconcile(&self, message: PortfolioReconcileMessage) {
        let _ = self.0.send(message);
    }
}

#[test]
fn switch_drains_a_real_closed_read_and_rejects_queued_callbacks_after_return() {
    let (_lock, _guard) = setup();
    let wallet = funded(77_000);
    let (entered, release) = pause(&wallet.id);
    let auth = unlocked_with_dashboard();
    let main = auth.portfolio_manager().unwrap();
    let (send, receive) = flume::unbounded();
    main.listen_for_updates(Box::new(Events(send)));
    entered.recv_timeout(WAIT).unwrap();
    let delayed = receive.recv_timeout(WAIT).unwrap();
    assert_eq!(delayed, PortfolioReconcileMessage::Changed { revision: 0 });
    let switching = auth.clone();
    let switch = std::thread::spawn(move || switching.switch_to_decoy_mode());
    assert_eq!(receive.recv_timeout(WAIT).unwrap(), PortfolioReconcileMessage::Cleared);
    assert!(!switch.is_finished());
    assert!(auth.portfolio_manager().is_none());
    assert_eq!(Database::global().global_config.try_wallet_mode().unwrap(), WalletMode::Main);
    release.send(()).unwrap();
    switch.join().unwrap();
    assert!(bytes(&wallet.metadata).is_none());

    let decoy = auth.portfolio_manager().unwrap();
    let (_, empty) = ready(&decoy, 0);
    assert_eq!(empty.summary.visible_total_sats, 0);
    assert!(empty.wallets.is_empty());
    assert!(Wallet::try_load_persisted(wallet.id.clone(), decoy.session.target).is_err());
    auth.switch_to_main_mode();

    let next = auth.portfolio_manager().unwrap();
    assert_eq!(ready(&next, 0).1.summary.visible_total_sats, 77_000);
    assert_ne!(main.session.generation, next.session.generation);
    assert_eq!(main.changes_since(0), PortfolioUpdate::Replace(PortfolioState::Cleared));
    assert_eq!(decoy.state(), PortfolioState::Cleared);
    assert!(project_open(main.session, &wallet).is_none());

    let config = &Database::global().global_config;
    config.set(GlobalConfigKey::InDecoyMode, "bad".into()).unwrap();
    let state = next.state();
    let denied = auth.portfolio_manager().is_none();
    config.set(GlobalConfigKey::InDecoyMode, "false".into()).unwrap();
    assert!(denied);
    assert_eq!(state, PortfolioState::Cleared);
    assert_eq!(next.state(), PortfolioState::Cleared);
}

#[test]
fn deletion_waits_for_closed_projection_and_removes_the_exact_cache_key() {
    let (_lock, _guard) = setup();
    let wallet = funded(19_000);
    let mut decoy = wallet.metadata.clone();
    decoy.wallet_mode = WalletMode::Decoy;
    replace(&decoy, b"decoy");
    let id = wallet.id.clone();
    let metadata = wallet.metadata.clone();
    drop(wallet);

    let (entered, release) = pause(&id);
    let manager = unlocked_with_dashboard().portfolio_manager().unwrap();
    entered.recv_timeout(WAIT).unwrap();
    assert!(WalletLifecycleCoordinator::global().begin_construction(id.clone()).is_err());

    let (started, start) = flume::bounded(1);
    let deletion = std::thread::spawn(move || {
        task::block_on(async move {
            let delete =
                crate::app::delete_wallet_with_tier(id, ShutdownDeadlineTier::Initial, None);
            tokio::pin!(delete);
            assert!(futures::poll!(&mut delete).is_pending());
            started.send(()).unwrap();
            delete.await.unwrap();
        });
    });
    start.recv_timeout(WAIT).unwrap();
    release.send(()).unwrap();
    deletion.join().unwrap();

    assert_eq!(bytes(&metadata), None);
    assert_eq!(bytes(&decoy).unwrap(), b"decoy");
    let (_, view) = ready(&manager, 0);
    assert_eq!(view.summary.visible_total_sats, 0);
    assert!(view.wallets.is_empty());
}

#[test]
fn full_wipe_revokes_before_the_worker_can_commit() {
    let (_lock, _guard) = setup();
    let wallet = funded(23_000);
    let metadata = wallet.metadata.clone();
    drop(wallet);
    let (entered, release) = pause(&metadata.id);
    let manager = unlocked_with_dashboard().portfolio_manager().unwrap();
    entered.recv_timeout(WAIT).unwrap();
    let (send, receive) = flume::unbounded();
    manager.listen_for_updates(Box::new(Events(send)));
    assert_eq!(
        receive.recv_timeout(WAIT).unwrap(),
        PortfolioReconcileMessage::Changed { revision: 0 }
    );
    let wipe = std::thread::spawn(|| crate::app::FfiApp::global().dangerous_wipe_all_data());
    assert_eq!(receive.recv_timeout(WAIT).unwrap(), PortfolioReconcileMessage::Cleared);
    assert!(!wipe.is_finished());
    assert!(unlocked_with_dashboard().portfolio_manager().is_none());
    release.send(()).unwrap();
    wipe.join().unwrap().unwrap();
    assert_eq!(manager.state(), PortfolioState::Cleared);
    assert_eq!(bytes(&metadata), None);
    assert!(!crate::bdk_store::sqlite_data_path(&metadata.id).exists());
}

#[test]
fn address_switch_cannot_open_a_closed_store_mid_read_and_invalidates_previous_outputs() {
    use crate::{
        database::wallet::WalletAddressTypePatch,
        wallet::{WalletAddressType, metadata::DiscoveryState},
    };
    let (_lock, _guard) = setup();
    let mut wallet = funded(45_000);
    let (entered, release) = pause(&wallet.id);
    let manager = unlocked_with_dashboard().portfolio_manager().unwrap();
    entered.recv_timeout(WAIT).unwrap();
    let coordinator = WalletLifecycleCoordinator::global();
    assert!(matches!(
        coordinator.begin_construction(wallet.id.clone()),
        Err(crate::wallet_lifecycle::WalletLifecycleFailure::ConstructionInProgress { .. })
    ));
    release.send(()).unwrap();
    let (revision, view) = ready(&manager, 0);
    assert_eq!(view.summary.visible_total_sats, 45_000);
    let previous = bytes(&wallet.metadata).unwrap();

    {
        let _permit = coordinator.begin_construction(wallet.id.clone()).unwrap();
        cove_device::keychain::Keychain::global()
            .save_wallet_key(&wallet.id, random_mnemonic())
            .unwrap();
        let address_type = WalletAddressType::WrappedSegwit;
        let changed = wallet.switch_private_wallet_to_new_address_type(address_type).unwrap();
        let patch = WalletMetadataPatch::AddressType(WalletAddressTypePatch {
            address_type,
            discovery_state: DiscoveryState::ChoseAdressType,
            origin: changed.metadata.origin,
            master_fingerprint: changed.metadata.master_fingerprint,
        });

        Database::global()
            .wallets
            .patch_wallet_metadata(&wallet.id, wallet.network, WalletMode::Main, patch)
            .unwrap();
        assert!(bytes(&wallet.metadata).is_none());
    }

    drop(PortfolioBarrier::enter());
    let manager = unlocked_with_dashboard().portfolio_manager().unwrap();
    let (_, view) = ready(&manager, 0);
    assert!(revision > 0);
    assert_eq!(view.summary.visible_total_sats, 0);
    assert_eq!(view.wallets[0].freshness, PortfolioFreshness::NeverSynced);
    assert_ne!(bytes(&wallet.metadata).unwrap(), previous);
}

#[test]
fn disabled_release_never_opens_the_portfolio_or_touches_cached_rows() {
    let (_lock, _guard) = setup();
    let auth = unlocked_default();
    let enabled = crate::feature_flags::unified_dashboard_enabled();
    let before = GATE.lock().generation;
    let mut wallet = funded(12_345);
    assert_eq!(auth.portfolio_manager().is_some(), enabled);
    if enabled {
        drop(PortfolioBarrier::enter());
        return;
    }

    assert!(hooks().is_none());
    assert_eq!(bytes(&wallet.metadata), None);
    replace(&wallet.metadata, b"previous build");
    receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(2000));
    wallet.persist().unwrap();
    let db = Database::global();
    db.wallets.replace_wallet_metadata(wallet.metadata.clone()).unwrap();
    auth.switch_to_decoy_mode();
    assert!(auth.portfolio_manager().is_none());
    auth.switch_to_main_mode();
    db.wallets.delete(&wallet.id).unwrap();

    assert_eq!(bytes(&wallet.metadata).unwrap(), b"previous build");
    let gate = GATE.lock();
    assert_eq!(gate.generation, before);
    assert!(gate.active.is_none());
    assert_eq!(gate.readers, 0);
}

#[test]
fn a_rename_only_changes_the_sidebar_and_network_changes_revoke_the_manager() {
    let (_lock, _guard) = setup();
    let wallet = funded(21_000);
    let auth = unlocked_with_dashboard();
    let manager = auth.portfolio_manager().unwrap();
    let (revision, initial) = ready(&manager, 0);
    assert_eq!(initial.summary.visible_total_sats, 21_000);
    assert_eq!(manager.changes_since(revision), PortfolioUpdate::Unchanged);
    Database::global()
        .wallets
        .patch_wallet_metadata(
            &wallet.id,
            wallet.network,
            WalletMode::Main,
            WalletMetadataPatch::UserFacing(WalletUserMetadataPatch {
                name: Some("Savings".into()),
                ..Default::default()
            }),
        )
        .unwrap();

    let (next, view) = ready(&manager, revision);
    assert_eq!(view.wallets[0].name, "Savings");
    assert_eq!(
        manager.changes_since(revision),
        PortfolioUpdate::Changed {
            revision: next,
            summary: None,
            wallets: Some(view.wallets),
            activity: None,
        }
    );
    Database::global().global_config.set_selected_network(Network::Signet).unwrap();
    assert_eq!(manager.state(), PortfolioState::Cleared);
}

#[test]
fn cached_balance_matches_all_four_bdk_categories_at_the_same_tip() {
    use crate::{bdk_store::BdkStore, database::portfolio::PortfolioKey};
    use bdk_wallet::{chain::ConfirmationBlockTime, test_utils::receive_output_to_address};

    let (_lock, _guard) = setup();
    let mut wallet = funded(10_000);
    let change = wallet.bdk.next_unused_address(KeychainKind::Internal).address;
    receive_output_to_address(
        &mut wallet.bdk,
        change,
        Amount::from_sat(2000),
        ReceiveTo::Mempool(55),
    );
    receive_output(&mut wallet.bdk, Amount::from_sat(3000), ReceiveTo::Mempool(56));
    let receive = wallet.bdk.next_unused_address(KeychainKind::External);
    let coinbase = Transaction {
        version: Version::ONE,
        lock_time: LockTime::ZERO,
        input: vec![TxIn::default()],
        output: vec![TxOut {
            value: Amount::from_sat(4000),
            script_pubkey: receive.script_pubkey(),
        }],
    };

    let txid = coinbase.compute_txid();
    let block_id = wallet.bdk.latest_checkpoint().block_id();
    // coinbase transactions never enter the mempool
    let confirmation = ConfirmationBlockTime { block_id, confirmation_time: 100 };
    let mut update = bdk_wallet::Update::default();
    update.tx_update.txs.push(Arc::new(coinbase));
    update.tx_update.anchors.insert((confirmation, txid));
    wallet.bdk.apply_update(update).unwrap();
    wallet.persist().unwrap();

    let manager = unlocked_with_dashboard().portfolio_manager().unwrap();
    let (_, view) = ready(&manager, 0);
    let totals = &view.summary.visible_balance;
    assert_eq!(
        (totals.confirmed, totals.trusted_pending, totals.untrusted_pending, totals.immature),
        (10_000, 2000, 3000, 4000)
    );
    assert_eq!(view.summary.visible_total_sats, wallet.bdk.balance().total().to_sat());

    let operation = WalletLifecycleCoordinator::global()
        .begin_persistence_operation(wallet.id.clone())
        .unwrap();
    let changes = BdkStore::portfolio_changeset(&wallet.id, &operation).unwrap();
    let key = PortfolioKey::new(wallet.metadata.target(), &wallet.id);
    let revision = key.fingerprint(&changes).unwrap();
    let cached =
        key.read(&Database::global().wallets, revision).expect("unchanged snapshot hits the cache");
    let recovered = PortfolioView::build(&[(wallet.metadata.clone(), Some(cached))], 6000);
    assert_eq!(recovered, view);
}
