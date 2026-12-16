//! Pays a real BIP 77 receiver through Cove's Payjoin sender: an in-process directory and OHTTP
//! relays carry the session, a BDK wallet signs for the receiver, and the fake node holds both
//! sides' coins and checks every script of the transaction that is broadcast

use std::{sync::Arc, time::Duration};

use act_zero::call;
use bitcoin::{Amount, FeeRate as BdkFeeRate, Psbt, ScriptBuf, Transaction, Txid};
use cove_fake_node::Protocol;
use cove_types::address::AddressWithNetwork;
use payjoin::receive::v2::{Receiver, UncheckedOriginalPayload};

use super::{
    PayjoinStatus, RustWalletManager, WalletManagerAction, WalletManagerError,
    WalletManagerReconcileMessage as Msg,
    fake_node_tests::{Fixture, ScreenUpdates, fresh_mnemonic, receive_script},
    payjoin::{
        PayjoinConfig, PayjoinIntent, PayjoinSessionId, PayjoinTransactionKind, unix_now_secs,
    },
};
use crate::{
    manager::import_wallet_manager::import_mnemonic_with_target,
    mnemonic::MnemonicExt as _,
    test_support::{
        LoadedHostDeadline,
        fake_node::wait_until,
        loaded_host_wait,
        payjoin::{PayjoinReceiver, PayjoinServices, SilentRelay},
    },
    wallet::{Address, WalletAddressType, metadata::WalletMode},
    wallet_lifecycle::WalletLifecycleFailure,
};

/// How long these sessions wait for the receiver, long enough that no test reaches it
const SESSION_TIMEOUT: Duration = Duration::from_secs(60);

/// A hot wallet pays a receiver's pj URI, the receiver adds its own coin, and the node sees one
/// broadcast: the receiver's signed proposal, after which the sender's session record is gone.
/// The screens are told the session is negotiating until its deadline, then broadcasting and
/// completed with the proposal
#[tokio::test(flavor = "current_thread")]
async fn hot_wallet_pays_a_bip77_receiver_with_a_payjoin() {
    pay_receiver(Launch::Uninterrupted).await;
}

/// The reopened wallet must poll through the local relays before the receiver replies
#[tokio::test(flavor = "current_thread")]
async fn reopened_wallet_completes_a_saved_payjoin_through_local_relays() {
    pay_receiver(Launch::ReopenWhilePolling).await;
}

enum Launch {
    Uninterrupted,
    ReopenWhilePolling,
}

async fn pay_receiver(launch: Launch) {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(2).await;
    let mut payment = PayjoinPayment::start(&mut fx, &services).await;

    let original = payment.receiver_gets_the_original().await;
    if matches!(launch, Launch::ReopenWhilePolling) {
        payment.interrupt_polling().await;

        payment = payment.reopen(&services).await;
        assert_eq!(payment.status().await, payment.negotiating());
    }

    payment.receiver.respond(original).await;

    let completed = payment.until_completed().await;
    let broadcasts = only_broadcast(&fx);
    let payjoin = &broadcasts[0];
    let proposal_txid = payjoin.compute_txid();

    assert_eq!(
        payment.screen.payjoin_statuses(),
        vec![
            payment.negotiating(),
            payment.broadcasting(proposal_txid, PayjoinTransactionKind::Proposal),
            payment.completed(proposal_txid, PayjoinTransactionKind::Proposal),
        ],
        "the screens follow the session from negotiation to the proposal's broadcast"
    );
    assert_eq!(completed, payment.completed(proposal_txid, PayjoinTransactionKind::Proposal));
    assert_eq!(payment.status().await, completed, "a fresh screen reads the completed session");
    payment.assert_session_cleared().await;

    let receiver_coin = payment.receiver.coin_outpoint();
    assert!(
        payjoin.input.iter().any(|input| input.previous_output == receiver_coin),
        "the broadcast is the receiver's proposal, spending the receiver's coin"
    );
    assert!(payjoin.input.len() >= 2, "the proposal spends the sender's and receiver's coins");
    assert!(
        payjoin.output.iter().any(|output| output.script_pubkey == payment.change_script),
        "the proposal keeps the sender's change"
    );
    assert!(
        payjoin
            .input
            .iter()
            .filter(|input| input.previous_output != receiver_coin)
            .all(|input| !input.witness.is_empty()),
        "every sender input is signed"
    );
}

/// The user cancels while the receiver holds the Original: the wallet broadcasts the Original
/// once as an ordinary payment, and answers other requests while that broadcast is in flight
#[tokio::test(flavor = "current_thread")]
async fn cancelling_a_negotiation_broadcasts_the_original_once() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(2).await;
    let mut payment = PayjoinPayment::start(&mut fx, &services).await;

    // the receiver never answers, so only the cancel can end the wait before the deadline
    let _original = payment.receiver_gets_the_original().await;

    let (gate, rule) = fx.node.on("/tx").hold();
    payment.cancel();

    let original_txid = payment.original_txid();
    let fallback = payment.broadcasting(original_txid, PayjoinTransactionKind::Fallback);
    payment.screen.until("the fallback broadcast to start", |m| is_status(m, &fallback)).await;
    wait_until("the fallback to reach the node", || gate.waiting() == 1).await;

    // the node still holds the broadcast the cancel started, and the wallet answers anyway
    assert_eq!(payment.status().await, fallback, "the wallet answers during the broadcast");
    assert_eq!(gate.waiting(), 1, "the broadcast was still held when the wallet answered");

    drop(rule);
    gate.open();
    let completed = payment.until_completed().await;

    assert_eq!(
        payment.screen.payjoin_statuses(),
        vec![
            payment.negotiating(),
            fallback,
            payment.completed(original_txid, PayjoinTransactionKind::Fallback),
        ],
        "the cancel ends negotiation with the Original's broadcast"
    );
    assert_eq!(completed, payment.completed(original_txid, PayjoinTransactionKind::Fallback));

    let broadcasts = only_broadcast(&fx);
    assert_eq!(broadcasts[0].compute_txid(), original_txid, "the node got the Original");
    payment.assert_session_cleared().await;
}

/// A relaunch while the receiver has the Original resumes the same session: the screens are
/// told it is negotiating again, with the same id and deadline, and it still completes with the
/// receiver's proposal
#[tokio::test(flavor = "current_thread")]
async fn a_resumed_session_reports_its_status_and_completes() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(2).await;
    let mut payment = PayjoinPayment::start(&mut fx, &services).await;

    let original = payment.receiver_gets_the_original().await;
    payment.interrupt_polling().await;
    payment.screen.clear();
    call!(payment.manager.actor.resume_payjoin_session()).await.expect("the wallet actor answers");

    let negotiating = payment.negotiating();
    payment.screen.until("the resumed session's status", |m| is_status(m, &negotiating)).await;
    assert_eq!(payment.status().await, negotiating, "a fresh screen reads the resumed session");

    payment.receiver.respond(original).await;
    payment.until_completed().await;

    let proposal_txid = only_broadcast(&fx)[0].compute_txid();
    assert_ne!(proposal_txid, payment.original_txid(), "the resumed session sent the proposal");
    assert_eq!(
        payment.screen.payjoin_statuses(),
        vec![
            negotiating,
            payment.broadcasting(proposal_txid, PayjoinTransactionKind::Proposal),
            payment.completed(proposal_txid, PayjoinTransactionKind::Proposal),
        ],
        "the resumed session reports the same states a fresh one does"
    );
    payment.assert_session_cleared().await;
}

/// The relay never answers, so the Original's POST is still in flight when the session's
/// deadline passes: the wallet stops waiting at the deadline the screens were told, not when that
/// request gives up, and broadcasts the Original once
#[tokio::test(flavor = "current_thread")]
async fn a_session_falls_back_at_its_deadline_while_a_request_hangs() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(1).await;
    let relay = SilentRelay::start().await;

    // far shorter than the 30 seconds the sender lets its POST run
    let config = relay.sender_config(Duration::from_secs(3));
    let mut payment = PayjoinPayment::start_with(&mut fx, &services, config).await;
    wait_until("the Original's POST to reach the relay", || relay.connections() > 0).await;

    let original_txid = payment.original_txid();
    let fallback = payment.broadcasting(original_txid, PayjoinTransactionKind::Fallback);
    payment.screen.until("the fallback broadcast to start", |m| is_status(m, &fallback)).await;
    let fell_back_at = unix_now_secs();

    let deadline = payment.expires_at_secs;
    assert!(fell_back_at >= deadline, "the wallet waited for the deadline it reported");
    assert!(
        // allow scheduler delays but stay well below the 30 second POST timeout
        fell_back_at <= deadline + 10,
        "the wallet stopped at its deadline {deadline}, not when the POST gave up: {fell_back_at}"
    );

    payment.until_completed().await;
    let broadcasts = only_broadcast(&fx);
    assert_eq!(broadcasts[0].compute_txid(), original_txid, "the node got the Original");
    payment.assert_session_cleared().await;
}

/// Once the proposal is broadcasting, cancelling cannot send anything else: the wallet reports
/// the status it already has, both mid-broadcast and after the session completed
#[tokio::test(flavor = "current_thread")]
async fn cancelling_after_the_broadcast_starts_changes_nothing() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(2).await;
    let mut payment = PayjoinPayment::start(&mut fx, &services).await;

    let original = payment.receiver_gets_the_original().await;
    let (gate, rule) = fx.node.on("/tx").hold();
    payment.receiver.respond(original).await;
    wait_until("the proposal to reach the node", || gate.waiting() == 1).await;

    let proposal_txid = fx.node.chain().broadcasts().first().map(Transaction::compute_txid);
    assert_eq!(proposal_txid, None, "the held proposal has not been accepted yet");

    let broadcasting = payment.status().await;
    assert!(
        matches!(
            broadcasting,
            PayjoinStatus::Broadcasting { kind: PayjoinTransactionKind::Proposal, .. }
        ),
        "the proposal is broadcasting: {broadcasting:?}"
    );

    payment.screen.clear();
    payment.cancel();
    payment.screen.until("the cancel's report", |m| is_status(m, &broadcasting)).await;
    assert_eq!(payment.status().await, broadcasting, "the cancel left the broadcast alone");

    drop(rule);
    gate.open();
    let completed = payment.until_completed().await;

    payment.screen.clear();
    payment.cancel();
    payment.screen.until("the cancel's report", |m| is_status(m, &completed)).await;
    assert_eq!(payment.status().await, completed, "the cancel left the completed session alone");

    let broadcasts = only_broadcast(&fx);
    let proposal_txid = broadcasts[0].compute_txid();
    assert_ne!(proposal_txid, payment.original_txid(), "the node got the proposal");
    assert_eq!(
        completed,
        payment.completed(proposal_txid, PayjoinTransactionKind::Proposal),
        "the session completed with the proposal it was broadcasting"
    );
    assert_eq!(
        payment.screen.payjoin_statuses(),
        vec![completed],
        "the cancel after completion only reported the status"
    );
}

/// A funded hot wallet paying a receiver that has opened a session, with its Payjoin started
struct PayjoinPayment {
    manager: RustWalletManager,
    screen: ScreenUpdates,
    receiver: PayjoinReceiver,
    psbt: Psbt,
    change_script: ScriptBuf,
    session_id: PayjoinSessionId,
    expires_at_secs: u64,
}

impl PayjoinPayment {
    /// Funds a new wallet, opens a receiver session and starts paying it 40,000 sats of a
    /// 100,000 sat coin, waiting for the screens to be told the session is negotiating
    async fn start(fx: &mut Fixture, services: &PayjoinServices) -> Self {
        Self::start_with(fx, services, services.sender_config(SESSION_TIMEOUT)).await
    }

    /// Starts the payment as `start` does, sending through `config`'s relays and timeout
    async fn start_with(
        fx: &mut Fixture,
        services: &PayjoinServices,
        config: PayjoinConfig,
    ) -> Self {
        let wallet =
            import_mnemonic_with_target(fresh_mnemonic(), fx.network, WalletMode::Main).unwrap();
        let timeout = config.session_timeout().as_secs();
        let (manager, mut screen) = fx.open_with_payjoin_config(wallet.id.clone(), config);
        let funding =
            fx.node.chain().pay(&receive_script(&manager, 0).await, Amount::from_sat(100_000));
        fx.node.chain().confirm(funding);
        manager.start_wallet_scan().await.expect("the scan starts");
        screen.until_scan_settles().await;

        let receiver_wallet = fresh_mnemonic()
            .into_descriptors(None, fx.network, WalletAddressType::NativeSegwit)
            .into_create_params()
            .network(fx.network.into())
            .create_wallet_no_persist()
            .expect("the receiver wallet opens");
        let receiver = PayjoinReceiver::start(
            services,
            fx.node.chain(),
            receiver_wallet,
            Amount::from_sat(50_000),
        )
        .await;

        // the URI goes through the same parser the send screen uses
        let uri =
            AddressWithNetwork::try_new(&receiver.pj_uri().to_string()).expect("pj URI parses");
        let endpoint =
            uri.payjoin.as_ref().expect("the URI carries a pj endpoint").endpoint.clone();

        // pay part of the coin, so the Original has a change output that signing strips of its
        // derivation paths and the sender must still recognise as its own
        let recipient = Address::from(uri.address);
        let recipient_script = recipient.script_pubkey();
        let fee_rate = BdkFeeRate::from_sat_per_vb(2).expect("a valid fee rate");
        let psbt = call!(manager.actor.build_tx(Amount::from_sat(40_000), recipient, fee_rate))
            .await
            .expect("the wallet actor answers")
            .expect("the payment builds");
        let change_script = psbt
            .unsigned_tx
            .output
            .iter()
            .map(|output| output.script_pubkey.clone())
            .find(|script| *script != recipient_script)
            .expect("the payment has a change output");
        assert_eq!(psbt.unsigned_tx.output.len(), 2, "the payment has a recipient and change");

        let intent = PayjoinIntent::new(endpoint);
        let session_id = intent.session_id.clone();
        let started_secs = unix_now_secs();
        call!(manager.actor.start_payjoin_payment_for_test(psbt.clone(), intent))
            .await
            .expect("the wallet actor answers")
            .expect("the Payjoin session starts");
        let finished_secs = unix_now_secs();

        let found = screen
            .until("the session to start negotiating", |message| {
                matches!(message, Msg::PayjoinStatusChanged(PayjoinStatus::Negotiating { .. }))
            })
            .await;
        let PayjoinStatus::Negotiating { session_id: reported_id, expires_at_secs } =
            screen.payjoin_statuses()[0].clone()
        else {
            unreachable!("message {found} is a negotiating status");
        };

        assert_eq!(reported_id, session_id, "the status names the session the screen started");
        assert!(
            (started_secs + timeout..=finished_secs + timeout).contains(&expires_at_secs),
            "the deadline is the session timeout after the session started"
        );

        Self { manager, screen, receiver, psbt, change_script, session_id, expires_at_secs }
    }

    async fn reopen(mut self, services: &PayjoinServices) -> Self {
        self.manager =
            reopen_with_config(self.manager, services.sender_config(SESSION_TIMEOUT)).await;
        self.screen = ScreenUpdates::listen(&self.manager);
        self
    }

    /// The txid of the payment as built, which signing does not change for segwit inputs
    fn original_txid(&self) -> Txid {
        self.psbt.unsigned_tx.compute_txid()
    }

    async fn receiver_gets_the_original(&mut self) -> Receiver<UncheckedOriginalPayload> {
        tokio::time::timeout(
            loaded_host_wait(Duration::from_secs(30)),
            self.receiver.wait_for_original(),
        )
        .await
        .expect("the sender posts its Original PSBT")
    }

    /// Stops the sender once it has saved the directory's answer to its POST
    ///
    /// The directory hands the receiver the Original as soon as it stores the POST, a moment
    /// before the sender saves that answer, and a relaunch inside that gap falls back by design
    /// because re-posting is not retry-safe
    async fn interrupt_polling(&self) {
        let deadline = LoadedHostDeadline::after(Duration::from_secs(30));
        loop {
            let polling = call!(self.manager.actor.interrupt_polling_for_test())
                .await
                .expect("the wallet actor answers");
            if polling {
                return;
            }

            assert!(!deadline.has_passed(), "the sender saves the POST's answer");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn fail_fallback_save(&mut self, fx: &Fixture) {
        let actor = self.manager.actor.clone();
        let saved = call!(actor.payjoin_session_for_test()).await.unwrap().unwrap();
        let (_authority, preparation) =
            crate::wallet_lifecycle::test_support::begin_wallet_deletion(self.manager.id.clone());

        call!(actor.cancel_payjoin(self.session_id.clone())).await.unwrap();
        self.screen
            .until("the recovery error", |msg| {
                matches!(
                    msg,
                    Msg::SendFlowError(super::SendFlowErrorAlert::PayjoinCancellationNotSaved)
                )
            })
            .await;
        drop(preparation);

        assert_eq!(self.status().await, PayjoinStatus::Idle);
        assert_eq!(self.screen.payjoin_statuses(), vec![self.negotiating(), PayjoinStatus::Idle]);
        assert_eq!(call!(actor.payjoin_session_for_test()).await.unwrap(), Some(saved));
        assert!(!fx.node.requests().iter().any(|request| request.name == "/tx"));
    }

    fn cancel(&self) {
        let cancel = WalletManagerAction::CancelPayjoin(self.session_id.clone());
        self.manager.dispatch(cancel).expect("the cancel is dispatched");
    }

    async fn status(&self) -> PayjoinStatus {
        self.manager.payjoin_status().await.expect("the wallet actor answers")
    }

    /// Waits for the screens to be told the session completed, returning that status
    async fn until_completed(&mut self) -> PayjoinStatus {
        self.screen
            .until("the session to complete", |message| {
                matches!(message, Msg::PayjoinStatusChanged(PayjoinStatus::Completed { .. }))
            })
            .await;

        self.screen.payjoin_statuses().pop().expect("the completed status was seen")
    }

    async fn assert_session_cleared(&self) {
        let session = call!(self.manager.actor.payjoin_session_for_test())
            .await
            .expect("the wallet actor answers");
        assert!(session.is_none(), "the session record is deleted after the broadcast");
    }

    fn negotiating(&self) -> PayjoinStatus {
        PayjoinStatus::Negotiating {
            session_id: self.session_id.clone(),
            expires_at_secs: self.expires_at_secs,
        }
    }

    fn broadcasting(&self, txid: Txid, kind: PayjoinTransactionKind) -> PayjoinStatus {
        PayjoinStatus::Broadcasting {
            session_id: self.session_id.clone(),
            txid: Arc::new(txid.into()),
            kind,
        }
    }

    fn completed(&self, txid: Txid, kind: PayjoinTransactionKind) -> PayjoinStatus {
        PayjoinStatus::Completed {
            session_id: self.session_id.clone(),
            txid: Arc::new(txid.into()),
            kind,
        }
    }
}

fn is_status(message: &Msg, status: &PayjoinStatus) -> bool {
    matches!(message, Msg::PayjoinStatusChanged(seen) if seen == status)
}

/// The one transaction the node accepted, checking the wallet sent exactly one broadcast
///
/// The chain keeps each txid once, so a repeated send of the same transaction shows only in the
/// request log, where only a broadcast's POST has the bare `/tx` path
fn only_broadcast(fx: &Fixture) -> Vec<Transaction> {
    let broadcast_requests = fx
        .node
        .requests()
        .into_iter()
        .filter(|request| request.protocol == Protocol::Esplora && request.name == "/tx")
        .count();
    assert_eq!(broadcast_requests, 1, "the wallet sent exactly one broadcast");

    // the fake node records a broadcast only after every input's script verifies
    let broadcasts = fx.node.chain().broadcasts();
    assert_eq!(broadcasts.len(), 1, "the node accepted exactly one transaction");

    broadcasts
}

#[tokio::test(flavor = "current_thread")]
async fn payjoin_shutdown_ordinary_reports_fallback() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(2).await;
    let mut payment = PayjoinPayment::start(&mut fx, &services).await;
    let _original = payment.receiver_gets_the_original().await;
    let txid = payment.original_txid();
    let fallback = payment.broadcasting(txid, PayjoinTransactionKind::Fallback);

    call!(payment.manager.actor.shutdown()).await.expect("the wallet shuts down");
    payment.screen.until("the shutdown fallback", |msg| is_status(msg, &fallback)).await;

    assert_eq!(only_broadcast(&fx)[0].compute_txid(), txid);
    assert_eq!(payment.screen.payjoin_statuses(), vec![payment.negotiating(), fallback]);
}

#[tokio::test(flavor = "current_thread")]
async fn payjoin_shutdown_failed_deletion_reports_fallback() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(2).await;
    let mut payment = PayjoinPayment::start(&mut fx, &services).await;
    let _original = payment.receiver_gets_the_original().await;
    let txid = payment.original_txid();
    let (authority, preparation) =
        crate::wallet_lifecycle::test_support::begin_wallet_deletion(payment.manager.id.clone());

    call!(payment.manager.actor.quiesce_for_terminal_shutdown(authority)).await.unwrap();
    call!(payment.manager.actor.resume_after_failed_quiesce()).await.unwrap();
    drop(preparation);
    payment.until_completed().await;

    assert_eq!(only_broadcast(&fx)[0].compute_txid(), txid);
    payment.assert_session_cleared().await;
    assert_eq!(
        payment.screen.payjoin_statuses(),
        vec![
            payment.negotiating(),
            payment.broadcasting(txid, PayjoinTransactionKind::Fallback),
            payment.completed(txid, PayjoinTransactionKind::Fallback)
        ]
    );
}

/// A failed cancellation write stops the negotiation without sending an uncommitted payment
#[tokio::test(flavor = "current_thread")]
async fn cancellation_without_a_durable_fallback_retains_the_original_for_recovery() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(1).await;
    let relay = SilentRelay::start().await;
    let config = relay.sender_config(SESSION_TIMEOUT);
    let mut payment = PayjoinPayment::start_with(&mut fx, &services, config).await;
    wait_until("the original POST to reach the relay", || relay.connections() > 0).await;

    payment.fail_fallback_save(&fx).await;
    // the saved pre-polling session now recovers through its original transaction
    call!(payment.manager.actor.resume_payjoin_session()).await.unwrap();
    let completed = payment.until_completed().await;
    let txid = payment.original_txid();
    assert_eq!(completed, payment.completed(txid, PayjoinTransactionKind::Fallback));
    assert_eq!(only_broadcast(&fx)[0].compute_txid(), txid);
    payment.assert_session_cleared().await;
}

#[tokio::test(flavor = "current_thread")]
async fn failed_cancel_during_polling_retries_the_original() {
    retry_failed_cancel(Launch::Uninterrupted).await;
}

#[tokio::test(flavor = "current_thread")]
async fn failed_cancel_during_polling_saves_the_original_on_close() {
    retry_failed_cancel(Launch::ReopenWhilePolling).await;
}

async fn retry_failed_cancel(launch: Launch) {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(2).await;
    let mut payment = PayjoinPayment::start(&mut fx, &services).await;
    let original = payment.receiver_gets_the_original().await;
    let deadline = LoadedHostDeadline::after(Duration::from_secs(10));

    while !call!(payment.manager.actor.saved_polling_for_test()).await.unwrap() {
        assert!(!deadline.has_passed(), "the sender saves the POST's answer");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    payment.fail_fallback_save(&fx).await;
    payment.receiver.respond(original).await;
    let (gate, rule) = fx.node.on("/tx").hold();

    match launch {
        Launch::Uninterrupted => {
            call!(payment.manager.actor.resume_payjoin_session()).await.unwrap();
        }
        Launch::ReopenWhilePolling => payment = payment.reopen(&services).await,
    }

    wait_until("the fallback to reach the node", || gate.waiting() == 1).await;
    let txid = payment.original_txid();
    assert_eq!(
        payment.status().await,
        payment.broadcasting(txid, PayjoinTransactionKind::Fallback)
    );
    drop(rule);
    gate.open();

    let completed = payment.until_completed().await;
    assert_eq!(completed, payment.completed(txid, PayjoinTransactionKind::Fallback));
    assert_eq!(only_broadcast(&fx)[0].compute_txid(), txid);
    payment.assert_session_cleared().await;
}

/// Reopens a stopped wallet with the local relays installed before recovery starts
pub(crate) async fn reopen_with_config(
    manager: RustWalletManager,
    config: PayjoinConfig,
) -> RustWalletManager {
    let id = manager.id.clone();
    drop(manager);

    // the coordinator releases the registration after the wallet actor stops
    let deadline = LoadedHostDeadline::after(Duration::from_secs(5));
    loop {
        match RustWalletManager::try_new_with_payjoin_config(id.clone(), config.clone()) {
            Err(WalletManagerError::WalletLifecycle(WalletLifecycleFailure::ManagerClosing {
                ..
            })) => {
                assert!(!deadline.has_passed(), "the original manager finishes closing");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            result => break result.expect("the wallet reopens"),
        }
    }
}
