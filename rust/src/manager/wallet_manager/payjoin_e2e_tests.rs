//! Pays a real BIP 77 receiver through Cove's Payjoin sender: an in-process directory and OHTTP
//! relays carry the session, a BDK wallet signs for the receiver, and the fake node holds both
//! sides' coins and checks every script of the transaction that is broadcast

use std::{sync::Arc, time::Duration};

use act_zero::call;
use bitcoin::{Amount, FeeRate as BdkFeeRate, Psbt, ScriptBuf, Transaction, Txid};
use cove_fake_node::Protocol;
use cove_types::{address::AddressWithNetwork, confirm::ConfirmDetails};
use payjoin::receive::v2::{Receiver, UncheckedOriginalPayload};
use url::Url;

use super::{
    PayjoinStatus, RustWalletManager, WalletManagerAction, WalletManagerError,
    WalletManagerReconcileMessage as Msg,
    fake_node_tests::{Fixture, ScreenUpdates, fresh_mnemonic, receive_script},
    payjoin::{
        OhttpRelays, PayjoinConfig, PayjoinFeeContribution, PayjoinFeeHelp, PayjoinFeePaid,
        PayjoinIntent, PayjoinSessionId, PayjoinTransactionKind, unix_now_secs,
    },
};
use crate::{
    manager::import_wallet_manager::import_mnemonic_with_target,
    mnemonic::MnemonicExt as _,
    network::Network,
    router::UnsignedPaymentMode,
    test_support::{
        LoadedHostDeadline,
        fake_node::{unreachable_url, wait_until},
        loaded_host_wait,
        payjoin::{PayjoinReceiver, PayjoinServices, SilentRelay, TestRelay, TestRelayBehavior},
    },
    wallet::{Address, WalletAddressType, approved_payment::ApprovedPayment, metadata::WalletMode},
    wallet_lifecycle::WalletLifecycleFailure,
};

mod crash;
mod send_flow;

/// How long these sessions wait for the receiver, long enough that no test reaches it
const SESSION_TIMEOUT: Duration = Duration::from_secs(60);

/// The exported constructor must retain the UI test relay before startup or a new send
#[cfg(debug_assertions)]
#[tokio::test(flavor = "current_thread")]
async fn app_wallet_keeps_only_the_ui_test_payjoin_relay() {
    use crate::database::wallet_data::{PayjoinSenderSession, WalletDataDb};
    use std::{env, process::Command};

    const RELAY: &str = "http://127.0.0.1:39012";
    const CHILD: &str = "COVE_TEST_CHECK_APP_RELAY";

    // isolate the app launch environment from concurrent tests without changing this process
    if env::var_os(CHILD).is_none() {
        let output = Command::new(env::current_exe().unwrap())
            .arg("app_wallet_keeps_only_the_ui_test_payjoin_relay")
            .env(CHILD, "1")
            .env("COVE_UI_TEST_PAYJOIN_REQUIRED", "1")
            .env("COVE_UI_TEST_PAYJOIN_RELAY", RELAY)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}");
        return;
    }

    let mut fx = Fixture::signet();
    let wallet =
        import_mnemonic_with_target(fresh_mnemonic(), fx.network, WalletMode::Main).unwrap();
    fx.own(&wallet.id);
    let manager = RustWalletManager::try_new(wallet.id.clone()).unwrap();
    let relays = call!(manager.actor.payjoin_relays_for_test()).await.unwrap();
    assert_eq!(relays, [Url::parse(RELAY).unwrap()]);

    // a saved relay outside this run must not lead to either a poll or a fallback
    let db = WalletDataDb::new_or_existing(wallet.id.clone()).unwrap();
    let session_id = PayjoinSessionId::generate();
    let original = Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![],
        output: vec![],
    };
    let record = PayjoinSenderSession {
        session_id: session_id.clone(),
        events: vec![],
        fallback_tx: bitcoin::consensus::serialize(&original).into(),
        created_at_secs: Some(unix_now_secs()),
        pending_action: None,
        ohttp_relay: Some(Url::parse("https://relay.example").unwrap()),
    };
    db.set_payjoin_sender_session(record.clone()).unwrap();

    let reopened = reopen_wallet(manager, RustWalletManager::try_new).await;
    let relays = call!(reopened.actor.payjoin_relays_for_test()).await.unwrap();
    assert_eq!(relays, [Url::parse(RELAY).unwrap()]);
    assert_eq!(
        reopened.payjoin_status().await.unwrap(),
        PayjoinStatus::RecoveryRequired { session_id: Some(session_id) }
    );
    assert_eq!(db.get_payjoin_sender_session().unwrap().unwrap(), record);
    assert!(!fx.node.requests().iter().any(|request| request.name == "/tx"));
}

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

/// A refusal cannot tell the sender whether the receiver spent its own coin or the Original
#[tokio::test(flavor = "current_thread")]
async fn unseen_receiver_spend_keeps_the_committed_proposal() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(2).await;
    let mut payment = PayjoinPayment::start(&mut fx, &services).await;
    let original = payment.receiver_gets_the_original().await;
    let recipient =
        fresh_receiver_wallet(fx.network).peek_address(bdk_wallet::KeychainKind::External, 0);
    let chain = fx.node.chain();
    let spent = payment.receiver.spend_coin(chain, recipient.script_pubkey());
    assert_eq!(chain.spender_of(&payment.receiver.coin_outpoint()), Some(spent));
    payment.manager.force_wallet_scan().await.unwrap();
    payment.screen.until_scan_settles().await;
    let actor = payment.manager.actor.clone();
    let transactions = call!(actor.transactions()).await.unwrap();
    assert!(!transactions.is_empty());
    assert!(transactions.iter().all(|tx| tx.id().0 != spent));

    payment.receiver.respond(original).await;
    payment
        .screen
        .until("the unresolved payment warning", |m| {
            matches!(m, Msg::SendFlowError(super::SendFlowErrorAlert::PayjoinUnresolved))
        })
        .await;
    let recovery = PayjoinStatus::RecoveryRequired { session_id: Some(payment.session_id.clone()) };
    assert_eq!(payment.status().await, recovery);
    let saved = call!(actor.payjoin_session_for_test()).await.unwrap().unwrap();
    let terminal = super::payjoin::TerminalTransaction::committed(saved.clone()).unwrap();
    assert_eq!(terminal.kind, PayjoinTransactionKind::Proposal);
    assert_eq!(terminal.session_id, payment.session_id);
    assert_ne!(terminal.tx.compute_txid(), payment.original_txid());
    assert_eq!(fx.node.esplora_broadcast_attempts(), vec![terminal.tx.clone()]);

    let result = call!(actor.check_payjoin_send_gate_for_test()).await.unwrap();
    assert_eq!(result, Err(WalletManagerError::PayjoinUnresolved));
    wait_until("the committed proposal retry", || fx.node.esplora_broadcast_attempts().len() >= 2)
        .await;
    let deadline = LoadedHostDeadline::after(Duration::from_secs(10));
    while payment.status().await != recovery {
        assert!(!deadline.has_passed(), "the refused retry finishes");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(call!(actor.payjoin_session_for_test()).await.unwrap(), Some(saved));
    assert_eq!(fx.node.esplora_broadcast_attempts(), vec![terminal.tx.clone(), terminal.tx]);
    assert_eq!(
        chain.broadcasts().iter().map(Transaction::compute_txid).collect::<Vec<_>>(),
        vec![spent]
    );
}

/// A separate confirmed coin makes the second payment spendable even if the first one succeeds
async fn different_payment(
    fx: &Fixture,
    actor: &act_zero::Addr<super::WalletActor>,
    screen: &mut ScreenUpdates,
    original: &Psbt,
) -> Psbt {
    use std::str::FromStr as _;

    let info = call!(actor.address_at(1)).await.unwrap();
    let script = bitcoin::Address::from_str(&info.address.to_string())
        .unwrap()
        .assume_checked()
        .script_pubkey();
    let amount = Amount::from_sat(80_000);
    let txid = fx.node.chain().pay(&script, amount);
    fx.node.chain().confirm(txid);
    call!(actor.wallet_scan_and_notify(true)).await.unwrap();
    screen.until_scan_settles().await;

    let coin = bitcoin::OutPoint { txid, vout: 0 };
    let recipient = fresh_receiver_wallet(fx.network)
        .peek_address(bdk_wallet::KeychainKind::External, 0)
        .address;
    let rate = BdkFeeRate::from_sat_per_vb(2).unwrap();
    let later = call!(actor.build_manual_tx(vec![coin], amount, Address::from(recipient), rate))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(later.unsigned_tx.input.len(), 1);
    assert_eq!(later.unsigned_tx.input[0].previous_output, coin);
    assert!(original.unsigned_tx.input.iter().all(|input| input.previous_output != coin));
    later
}

async fn assert_new_send_blocked(actor: &act_zero::Addr<super::WalletActor>, later: Psbt) {
    let result = call!(actor.initiate_approved_payment(
        ApprovedPayment::trusted(later),
        crate::router::UnsignedPaymentMode::Standard
    ))
    .await
    .unwrap();
    assert_eq!(result, Err(WalletManagerError::PayjoinUnresolved));
}

#[tokio::test(flavor = "current_thread")]
async fn a_new_coin_cannot_bypass_negotiation_or_a_held_broadcast() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(2).await;
    let mut payment = PayjoinPayment::start(&mut fx, &services).await;
    let original = payment.receiver_gets_the_original().await;
    payment.until_sender_is_polling().await;
    let actor = payment.manager.actor.clone();
    let later = different_payment(&fx, &actor, &mut payment.screen, &payment.psbt).await;
    assert_new_send_blocked(&actor, later.clone()).await;
    assert_eq!(payment.status().await, payment.negotiating());
    assert!(fx.node.esplora_broadcast_attempts().is_empty());

    let (gate, rule) = fx.node.on("/tx").hold();
    payment.receiver.respond(original).await;
    wait_until("the proposal to reach the node", || gate.waiting() == 1).await;
    let saved = call!(actor.payjoin_session_for_test()).await.unwrap().unwrap();
    let terminal = super::payjoin::TerminalTransaction::committed(saved.clone()).unwrap();
    assert_eq!(terminal.kind, PayjoinTransactionKind::Proposal);
    assert_eq!(terminal.session_id, payment.session_id);
    assert_new_send_blocked(&actor, later).await;
    assert_eq!(call!(actor.payjoin_session_for_test()).await.unwrap(), Some(saved));
    assert_eq!(gate.waiting(), 1);
    drop(rule);
    gate.open();

    assert_eq!(payment.until_completed().await, payment.completed(&terminal.tx, terminal.kind));
    assert_eq!(fx.node.esplora_broadcast_attempts(), vec![terminal.tx]);
    payment.assert_session_cleared().await;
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
    let proposal = payjoin.clone();
    let proposal_txid = payjoin.compute_txid();
    let debit = sender_debit(&payment.psbt, payjoin, Some(&payment.change_script));
    assert_eq!(debit, payment.fee_contribution.as_ref().unwrap().max_spending_amount().0);

    assert_eq!(
        payment.screen.payjoin_statuses(),
        vec![
            payment.negotiating(),
            payment.broadcasting(proposal_txid, PayjoinTransactionKind::Proposal),
            payment.completed(&proposal, PayjoinTransactionKind::Proposal),
        ],
        "the screens follow the session from negotiation to the proposal's broadcast"
    );
    assert_eq!(completed, payment.completed(&proposal, PayjoinTransactionKind::Proposal));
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

    // the receiver's coin costs more than the Original's fee rate covers, so it takes the
    // whole offer: one P2WPKH input at 2 sat/vB
    let offered = payment.fee_contribution.clone().expect("a payment with change offers a fee");
    assert_eq!(offered.max().as_sats(), 136, "one 68 vB input at 2 sat/vB");
    assert_eq!(
        payment.change_in(&proposal),
        payment.change_in(&payment.original()) - offered.max().0,
        "the receiver took exactly the offer from the change, and nothing else"
    );

    let original_fee = payment.details.fee_total.as_sats();
    let PayjoinStatus::Completed { fee_paid: Some(fee_paid), .. } = &completed else {
        panic!("the completed status carries the fee paid: {completed:?}");
    };
    assert_eq!(fee_paid.total.as_sats(), original_fee + 136, "the Original's fee plus the offer");
    assert_eq!(fee_paid.fee_help.as_sats(), 136);

    // the proposal's own fee also includes the receiver's share, which details must not show
    let (fee, sent) = payment.shown_fee_and_sent(proposal_txid).await;
    assert_eq!(fee, Some(original_fee + 136), "details show the fee this wallet paid");
    assert_eq!(sent, Some(40_000), "details show the amount the receiver asked for");
}

/// With fee help off, the payment offers the receiver nothing: the receiver pays for its own
/// coin from its own output, and the wallet pays exactly the fee the confirm screen showed
#[tokio::test(flavor = "current_thread")]
async fn without_fee_help_the_wallet_pays_only_the_original_fee() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(2).await;
    let config = services.sender_config(SESSION_TIMEOUT);
    let mut payment =
        PayjoinPayment::start_offering(&mut fx, &services, config, PayjoinFeeHelp::DontHelp).await;
    assert!(payment.fee_contribution.is_none(), "fee help off offers nothing");

    let original = payment.receiver_gets_the_original().await;
    payment.receiver.respond(original).await;
    let completed = payment.until_completed().await;

    let proposal = only_broadcast(&fx)[0].clone();
    assert_ne!(proposal.compute_txid(), payment.original_txid(), "the receiver joined");
    assert_eq!(
        payment.change_in(&proposal),
        payment.change_in(&payment.original()),
        "the receiver took nothing from the change"
    );

    let original_fee = payment.details.fee_total.as_sats();
    assert_eq!(completed, payment.completed(&proposal, PayjoinTransactionKind::Proposal));
    let PayjoinStatus::Completed { fee_paid: Some(fee_paid), .. } = &completed else {
        panic!("the completed status carries the fee paid: {completed:?}");
    };
    assert_eq!(fee_paid.total.as_sats(), original_fee, "exactly the confirm screen's fee");
    assert_eq!(fee_paid.fee_help.as_sats(), 0);

    let (fee, sent) = payment.shown_fee_and_sent(proposal.compute_txid()).await;
    assert_eq!(fee, Some(original_fee));
    assert_eq!(sent, Some(40_000));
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
            payment.completed(&payment.original(), PayjoinTransactionKind::Fallback),
        ],
        "the cancel ends negotiation with the Original's broadcast"
    );
    assert_eq!(completed, payment.completed(&payment.original(), PayjoinTransactionKind::Fallback));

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

    let proposal = only_broadcast(&fx)[0].clone();
    let proposal_txid = proposal.compute_txid();
    assert_ne!(proposal_txid, payment.original_txid(), "the resumed session sent the proposal");
    assert_eq!(
        payment.screen.payjoin_statuses(),
        vec![
            negotiating,
            payment.broadcasting(proposal_txid, PayjoinTransactionKind::Proposal),
            payment.completed(&proposal, PayjoinTransactionKind::Proposal),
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
    let proposal = broadcasts[0].clone();
    assert_ne!(proposal.compute_txid(), payment.original_txid(), "the node got the proposal");
    assert_eq!(
        completed,
        payment.completed(&proposal, PayjoinTransactionKind::Proposal),
        "the session completed with the proposal it was broadcasting"
    );
    assert_eq!(
        payment.screen.payjoin_statuses(),
        vec![completed],
        "the cancel after completion only reported the status"
    );
}

/// The receiver checks the Original and rejects it with a well-known error: the sender
/// broadcasts the Original once, reports the session completed with it, and is free to send
/// again
#[tokio::test(flavor = "current_thread")]
async fn a_rejecting_receiver_gets_the_original_once() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(2).await;
    let mut payment = PayjoinPayment::start(&mut fx, &services).await;

    let original = payment.receiver_gets_the_original().await;
    payment.receiver.reject(original).await;

    let completed = payment.until_completed().await;
    let original_txid = payment.original_txid();
    assert_eq!(
        payment.screen.payjoin_statuses(),
        vec![
            payment.negotiating(),
            payment.broadcasting(original_txid, PayjoinTransactionKind::Fallback),
            payment.completed(&payment.original(), PayjoinTransactionKind::Fallback),
        ],
        "the rejection ends negotiation with the Original's broadcast"
    );
    assert_eq!(completed, payment.completed(&payment.original(), PayjoinTransactionKind::Fallback));

    let broadcasts = only_broadcast(&fx);
    assert_eq!(broadcasts[0].compute_txid(), original_txid, "the node got the Original");
    let debit = sender_debit(&payment.psbt, &broadcasts[0], Some(&payment.change_script));
    assert_eq!(debit, Amount::from_sat(40_000) + payment.psbt.fee().unwrap());
    payment.assert_session_cleared().await;
    payment.assert_send_gate_open().await;
}

/// The listed relays return 502, redirect, give a malformed answer or refuse the connection.
/// The wallet skips the redirect target and sends the Original before the deadline
#[tokio::test(flavor = "current_thread")]
async fn every_relay_refusing_the_post_sends_the_original_at_once() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(1).await;
    let client = services.http_client();
    let down = TestRelay::start(TestRelayBehavior::Down, client.clone()).await;
    let garbled = TestRelay::start(TestRelayBehavior::Garbled, client.clone()).await;
    let unlisted = TestRelay::forwarding_to(&services, 0).await;
    let redirecting =
        TestRelay::start(TestRelayBehavior::Redirect(unlisted.url().clone()), client).await;
    let unreachable = Url::parse(&unreachable_url()).expect("a valid URL");

    let relays =
        [down.url().clone(), redirecting.url().clone(), garbled.url().clone(), unreachable];
    let relays = OhttpRelays::loopback_for_test(relays)
        .expect("loopback relays are allowed in tests")
        .in_listed_order();
    let config = PayjoinConfig::new(relays, SESSION_TIMEOUT);
    let mut payment = PayjoinPayment::start_with(&mut fx, &services, config).await;

    let completed = payment.until_completed().await;
    let original_txid = payment.original_txid();
    assert!(
        unix_now_secs() < payment.expires_at_secs,
        "the Original went out without waiting for the session's deadline"
    );
    assert_eq!(
        payment.screen.payjoin_statuses(),
        vec![
            payment.negotiating(),
            payment.broadcasting(original_txid, PayjoinTransactionKind::Fallback),
            payment.completed(&payment.original(), PayjoinTransactionKind::Fallback),
        ],
        "the failed POST ends negotiation with the Original's broadcast"
    );
    assert_eq!(completed, payment.completed(&payment.original(), PayjoinTransactionKind::Fallback));

    assert_eq!(down.requests(), 1, "the relay that answered 502 was tried once");
    assert_eq!(redirecting.requests(), 1, "the redirecting relay was tried once");
    assert_eq!(garbled.requests(), 1, "the third relay returned one malformed response");
    assert_eq!(unlisted.requests(), 0, "the redirect to an unlisted relay was not followed");

    let broadcasts = only_broadcast(&fx);
    assert_eq!(broadcasts[0].compute_txid(), original_txid, "the node got the Original");
    payment.assert_session_cleared().await;
    payment.assert_send_gate_open().await;
}

/// Every relay goes down after the POST, so each poll fails. The session keeps polling only
/// the relay that carried its POST, never moves to another, and sends the Original once at the
/// deadline the screens were told
#[tokio::test(flavor = "current_thread")]
async fn every_relay_going_down_while_polling_sends_the_original_at_the_deadline() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(2).await;
    let adopted = TestRelay::forwarding_to(&services, 0).await;
    let other = TestRelay::forwarding_to(&services, 1).await;

    let session_timeout = Duration::from_secs(8);
    let config = TestRelay::sender_config(&[&adopted, &other], session_timeout);
    let mut payment = PayjoinPayment::start_with(&mut fx, &services, config).await;
    let _original = payment.receiver_gets_the_original().await;
    payment.until_sender_is_polling().await;

    adopted.set_behavior(TestRelayBehavior::Down);
    other.set_behavior(TestRelayBehavior::Down);
    let before_outage = adopted.requests();
    assert!(unix_now_secs() < payment.expires_at_secs, "the outage began before the deadline");

    // timed when the fallback starts, since completing it adds the broadcast and wallet save
    let original_txid = payment.original_txid();
    let fallback = payment.broadcasting(original_txid, PayjoinTransactionKind::Fallback);
    payment.screen.until("the fallback broadcast to start", |m| is_status(m, &fallback)).await;
    let fell_back_at = unix_now_secs();
    let deadline = payment.expires_at_secs;
    assert!(fell_back_at >= deadline, "the wallet waited for the deadline it reported");
    assert!(
        fell_back_at <= deadline + 10,
        "the wallet stopped at its deadline {deadline}, not later: {fell_back_at}"
    );

    let completed = payment.until_completed().await;
    assert_eq!(
        payment.screen.payjoin_statuses(),
        vec![
            payment.negotiating(),
            payment.broadcasting(original_txid, PayjoinTransactionKind::Fallback),
            payment.completed(&payment.original(), PayjoinTransactionKind::Fallback),
        ],
        "the outage ends negotiation with the Original's broadcast at the deadline"
    );
    assert_eq!(completed, payment.completed(&payment.original(), PayjoinTransactionKind::Fallback));

    assert!(
        adopted.requests() > before_outage,
        "the session kept polling the relay that carried its POST during the outage"
    );
    assert_eq!(other.requests(), 0, "the session never moved to another relay");

    let broadcasts = only_broadcast(&fx);
    assert_eq!(broadcasts[0].compute_txid(), original_txid, "the node got the Original");
    payment.assert_session_cleared().await;
    payment.assert_send_gate_open().await;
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

    /// The payment as the confirm screen showed it, before any Payjoin
    details: ConfirmDetails,

    /// What the payment offered the receiver toward its coin's fee
    fee_contribution: Option<Arc<PayjoinFeeContribution>>,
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
        Self::start_offering(fx, services, config, PayjoinFeeHelp::UpToOneInput).await
    }

    /// Starts the payment as `start_with` does, offering the receiver what `fee_help` allows
    async fn start_offering(
        fx: &mut Fixture,
        services: &PayjoinServices,
        config: PayjoinConfig,
        fee_help: PayjoinFeeHelp,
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

        let receiver = PayjoinReceiver::start(
            services,
            fx.node.chain(),
            fresh_receiver_wallet(fx.network),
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

        // the offer is fixed with the confirm screen's details, as the send flow does
        let details = call!(manager.actor.get_confirm_details(psbt.clone(), fee_rate))
            .await
            .expect("the wallet actor answers")
            .expect("the confirm details build");
        let fee_contribution =
            call!(manager.actor.payjoin_fee_contribution(Arc::new(details.clone()), fee_help))
                .await
                .expect("the wallet actor answers");

        let intent = PayjoinIntent::new(endpoint, fee_contribution);
        let fee_contribution = intent.fee_contribution.clone();
        let session_id = intent.session_id.clone();
        let started_secs = unix_now_secs();
        let mode = UnsignedPaymentMode::Payjoin { intent };
        call!(
            manager.actor.initiate_approved_payment(ApprovedPayment::trusted(psbt.clone()), mode)
        )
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

        Self {
            manager,
            screen,
            receiver,
            psbt,
            change_script,
            session_id,
            expires_at_secs,
            details,
            fee_contribution,
        }
    }

    /// The Original as built, which has the same txid and outputs as the signed one
    fn original(&self) -> Transaction {
        self.psbt.unsigned_tx.clone()
    }

    /// The change `tx` pays back to the wallet
    fn change_in(&self, tx: &Transaction) -> Amount {
        tx.output
            .iter()
            .find(|output| output.script_pubkey == self.change_script)
            .expect("the transaction pays the wallet's change")
            .value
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

    /// Waits until the sender has saved the directory's answer to its POST
    ///
    /// The directory hands the receiver the Original as soon as it stores the POST, a moment
    /// before the sender saves that answer, and a relaunch inside that gap falls back by design
    /// because re-posting is not retry-safe
    async fn until_sender_is_polling(&self) {
        let deadline = LoadedHostDeadline::after(Duration::from_secs(10));

        while !call!(self.manager.actor.saved_polling_for_test()).await.unwrap() {
            assert!(!deadline.has_passed(), "the sender saves the POST's answer");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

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

        let recovery =
            PayjoinStatus::RecoveryRequired { session_id: Some(self.session_id.clone()) };
        assert_eq!(self.status().await, recovery);
        assert_eq!(self.screen.payjoin_statuses(), vec![self.negotiating(), recovery]);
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

    /// Checks a new payment passes the send gate, which a stored session record would block
    async fn assert_send_gate_open(&self) {
        let gate = call!(self.manager.actor.check_payjoin_send_gate_for_test())
            .await
            .expect("the wallet actor answers");
        assert!(gate.is_ok(), "the send gate lets a new payment start: {gate:?}");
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

    /// The completed status for broadcasting `tx`, whose fee is the Original's plus whatever
    /// the receiver took from the change, worked out from the outputs alone
    fn completed(&self, tx: &Transaction, kind: PayjoinTransactionKind) -> PayjoinStatus {
        let fee_help = self.change_in(&self.original()) - self.change_in(tx);
        let total = self.details.fee_total.0 + fee_help;

        PayjoinStatus::Completed {
            session_id: self.session_id.clone(),
            txid: Arc::new(tx.compute_txid().into()),
            kind,
            fee_paid: Some(PayjoinFeePaid {
                total: Arc::new(total.into()),
                fee_help: Arc::new(fee_help.into()),
            }),
        }
    }

    /// The fee the wallet's transaction details show for `txid`, and the amount they show sent
    async fn shown_fee_and_sent(&self, txid: Txid) -> (Option<u64>, Option<u64>) {
        let presentation = call!(self.manager.actor.transaction_details(txid.into()))
            .await
            .expect("the wallet actor answers");
        let details = presentation.details();

        (details.fee.map(|fee| fee.as_sats()), details.sent_sans_fee().map(|sent| sent.as_sats()))
    }
}

/// A wallet for the receiver's side, which nobody has used
fn fresh_receiver_wallet(network: Network) -> bdk_wallet::Wallet {
    fresh_mnemonic()
        .into_descriptors(None, network, WalletAddressType::NativeSegwit)
        .into_create_params()
        .network(network.into())
        .create_wallet_no_persist()
        .expect("the receiver wallet opens")
}

fn is_status(message: &Msg, status: &PayjoinStatus) -> bool {
    matches!(message, Msg::PayjoinStatusChanged(seen) if seen == status)
}

/// The fixture wallet owns one 100,000 sat coin and only its original change script
fn sender_debit(original: &Psbt, sent: &Transaction, change: Option<&ScriptBuf>) -> Amount {
    assert_eq!(original.unsigned_tx.input.len(), 1);
    let coin = original.unsigned_tx.input[0].previous_output;
    assert_eq!(sent.input.iter().filter(|input| input.previous_output == coin).count(), 1);
    let funded = original.inputs[0].witness_utxo.as_ref().unwrap().value;
    assert_eq!(funded, Amount::from_sat(100_000));
    let returned: Amount = sent
        .output
        .iter()
        .filter(|output| Some(&output.script_pubkey) == change)
        .map(|output| output.value)
        .sum();
    funded - returned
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
            payment.completed(&payment.original(), PayjoinTransactionKind::Fallback)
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
    let later =
        different_payment(&fx, &payment.manager.actor, &mut payment.screen, &payment.psbt).await;
    assert_new_send_blocked(&payment.manager.actor, later).await;
    let completed = payment.until_completed().await;
    let txid = payment.original_txid();
    assert_eq!(completed, payment.completed(&payment.original(), PayjoinTransactionKind::Fallback));
    assert_eq!(only_broadcast(&fx)[0].compute_txid(), txid);
    assert_eq!(fx.node.esplora_broadcast_attempts().len(), 1);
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
    payment.until_sender_is_polling().await;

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
    assert_eq!(completed, payment.completed(&payment.original(), PayjoinTransactionKind::Fallback));
    assert_eq!(only_broadcast(&fx)[0].compute_txid(), txid);
    payment.assert_session_cleared().await;
}

/// Reopens a stopped wallet with the local relays installed before recovery starts
pub(crate) async fn reopen_with_config(
    manager: RustWalletManager,
    config: PayjoinConfig,
) -> RustWalletManager {
    reopen_wallet(manager, |id| RustWalletManager::try_new_with_payjoin_config(id, config.clone()))
        .await
}

async fn reopen_wallet(
    manager: RustWalletManager,
    open: impl Fn(crate::wallet::metadata::WalletId) -> Result<RustWalletManager, WalletManagerError>,
) -> RustWalletManager {
    let id = manager.id.clone();
    drop(manager);

    // the coordinator releases the registration after the wallet actor stops
    let deadline = LoadedHostDeadline::after(Duration::from_secs(5));
    loop {
        match open(id.clone()) {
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

#[tokio::test(flavor = "current_thread")]
async fn failed_ordinary_close_preserves_fallback_while_polling() {
    use crate::wallet_lifecycle::test_support::{
        TerminalShutdownFailure, terminal_wallet_shutdown,
    };

    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(1).await;
    let mut payment = PayjoinPayment::start(&mut fx, &services).await;
    let original = payment.receiver_gets_the_original().await;
    payment.until_sender_is_polling().await;
    let actor = payment.manager.actor.clone();
    let saved = call!(actor.payjoin_session_for_test()).await.unwrap().unwrap();
    let (_authority, preparation) =
        crate::wallet_lifecycle::test_support::begin_wallet_deletion(payment.manager.id.clone());

    let deadline = tokio::time::Instant::now() + loaded_host_wait(Duration::from_secs(10));
    let result = terminal_wallet_shutdown(None, actor.clone(), deadline).await;
    assert!(matches!(result, Err(TerminalShutdownFailure::Quiesce(_))));
    drop(preparation);

    assert_eq!(call!(actor.payjoin_session_for_test()).await.unwrap(), Some(saved));
    assert!(!fx.node.requests().iter().any(|r| r.name == "/tx"));

    // the proposal arrives after the failed close and cannot replace the fallback
    payment.receiver.respond(original).await;
    let (gate, _rule) = fx.node.on("/tx").hold();
    call!(actor.resume_after_failed_quiesce()).await.unwrap();
    let txid = payment.original_txid();
    let status = payment.status().await;
    assert_eq!(status, payment.broadcasting(txid, PayjoinTransactionKind::Fallback));

    gate.open();
    assert_eq!(
        payment.until_completed().await,
        payment.completed(&payment.original(), PayjoinTransactionKind::Fallback)
    );

    assert_eq!(only_broadcast(&fx)[0].compute_txid(), txid);
    payment.assert_session_cleared().await;
}
#[tokio::test(flavor = "current_thread")]
async fn same_session_retry_after_refused_fallback() {
    retry_refused_fallback(Retry::Payjoin).await;
}

#[tokio::test(flavor = "current_thread")]
async fn switched_off_retry_after_refused_fallback() {
    retry_refused_fallback(Retry::SwitchedOff).await;
}

#[tokio::test(flavor = "current_thread")]
async fn different_standard_payment_after_refused_fallback() {
    retry_refused_fallback(Retry::DifferentPayment).await;
}

enum Retry {
    Payjoin,
    SwitchedOff,
    DifferentPayment,
}

async fn retry_refused_fallback(retry: Retry) {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(2).await;
    let mut payment = PayjoinPayment::start(&mut fx, &services).await;
    let original = payment.receiver_gets_the_original().await;
    let endpoint = AddressWithNetwork::try_new(&payment.receiver.pj_uri().to_string())
        .unwrap()
        .payjoin
        .unwrap()
        .endpoint;
    let intent = PayjoinIntent {
        session_id: payment.session_id.clone(),
        endpoint: endpoint.clone(),
        fee_contribution: None,
    };
    let mode = UnsignedPaymentMode::Payjoin { intent };
    let other = UnsignedPaymentMode::Payjoin { intent: PayjoinIntent::new(endpoint, None) };
    let actor = &payment.manager.actor;
    let matching =
        call!(actor.initiate_approved_payment(
            ApprovedPayment::trusted(payment.psbt.clone()),
            mode.clone()
        ))
        .await
        .unwrap();
    assert_eq!(matching, Err(WalletManagerError::PayjoinCurrentUnresolved));
    let unrelated = call!(
        actor.initiate_approved_payment(ApprovedPayment::trusted(payment.psbt.clone()), other)
    )
    .await
    .unwrap();
    assert_eq!(unrelated, Err(WalletManagerError::PayjoinUnresolved));
    assert_eq!(payment.status().await, payment.negotiating());
    assert!(fx.node.esplora_broadcast_attempts().is_empty());

    let refused = crash::refuse_first_broadcast(&fx);
    payment.receiver.reject(original).await;
    let recovery = PayjoinStatus::RecoveryRequired { session_id: Some(payment.session_id.clone()) };
    payment.screen.until("retained fallback", |message| is_status(message, &recovery)).await;
    assert!(refused.load(std::sync::atomic::Ordering::SeqCst));
    assert!(fx.node.chain().broadcasts().is_empty());
    super::actor::test_support::drain_wallet_requests(&payment.manager.id).await;
    let (psbt, retry_mode, expected) = match retry {
        Retry::Payjoin => {
            (payment.psbt.clone(), mode.clone(), WalletManagerError::PayjoinCurrentUnresolved)
        }
        Retry::SwitchedOff => (
            payment.psbt.clone(),
            UnsignedPaymentMode::StandardForPayjoin { session_id: payment.session_id.clone() },
            WalletManagerError::PayjoinCurrentUnresolved,
        ),
        Retry::DifferentPayment => (
            different_payment(&fx, actor, &mut payment.screen, &payment.psbt).await,
            UnsignedPaymentMode::Standard,
            WalletManagerError::PayjoinUnresolved,
        ),
    };

    let outcome = call!(
        payment.manager.actor.initiate_approved_payment(ApprovedPayment::trusted(psbt), retry_mode)
    )
    .await
    .unwrap();
    let completed = payment.until_completed().await;
    assert_eq!(completed, payment.completed(&payment.original(), PayjoinTransactionKind::Fallback));
    let attempts = fx.node.esplora_broadcast_attempts();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0], attempts[1]);
    assert_eq!(fx.node.chain().broadcasts().len(), 1);
    payment.assert_session_cleared().await;
    assert_eq!(outcome, Err(expected));

    if !matches!(retry, Retry::Payjoin) {
        return;
    }

    let recorded = call!(
        payment
            .manager
            .actor
            .initiate_approved_payment(ApprovedPayment::trusted(payment.psbt.clone()), mode)
    )
    .await
    .unwrap();
    assert_eq!(recorded, Err(WalletManagerError::PayjoinCurrentRecorded));
    assert_eq!(fx.node.esplora_broadcast_attempts(), attempts);
    assert_eq!(payment.status().await, completed);

    // a successful retry must not silence a different payment on the same wallet
    payment.screen.clear();
    fx.node.clear_rules();
    let mut receiver = PayjoinReceiver::start(
        &services,
        fx.node.chain(),
        fresh_receiver_wallet(fx.network),
        Amount::from_sat(50_000),
    )
    .await;
    let uri = AddressWithNetwork::try_new(&receiver.pj_uri().to_string()).unwrap();
    let recipient = crate::wallet::Address::from(uri.address);
    let next = PayjoinIntent::new(uri.payjoin.unwrap().endpoint, None);
    let recovery = PayjoinStatus::RecoveryRequired { session_id: Some(next.session_id.clone()) };
    let rate = BdkFeeRate::from_sat_per_vb(2).unwrap();
    let psbt = call!(payment.manager.actor.build_tx(Amount::from_sat(10_000), recipient, rate))
        .await
        .unwrap()
        .unwrap();
    let mode = UnsignedPaymentMode::Payjoin { intent: next };
    call!(payment.manager.actor.initiate_approved_payment(ApprovedPayment::trusted(psbt), mode))
        .await
        .unwrap()
        .unwrap();
    let original = receiver.wait_for_original().await;
    crash::refuse_first_broadcast(&fx);
    receiver.reject(original).await;
    payment.screen.until("next payment refusal", |message| is_status(message, &recovery)).await;
    assert_eq!(payment.screen.unresolved_warnings(), 1);
    let attempts = fx.node.esplora_broadcast_attempts();
    assert_eq!(attempts.len(), 3);
    assert_ne!(attempts[2].compute_txid(), payment.original_txid());
    assert_eq!(fx.node.chain().broadcasts().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn payjoin_fallback_stays_on_wallet_network() {
    use crate::{database::Database, test_support::fake_node::FakeNode};
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(2).await;
    let mut payment = PayjoinPayment::start(&mut fx, &services).await;
    let original = payment.receiver_gets_the_original().await;
    let config = &Database::global().global_config;
    let previous = config.selected_node_for_network(Network::Bitcoin);
    let other = FakeNode::start(bitcoin::Network::Bitcoin);
    other.select_esplora();
    config.set_selected_network(Network::Bitcoin).unwrap();
    payment.receiver.reject(original).await;
    payment
        .screen
        .until("fallback result", |message| {
            matches!(
                message,
                Msg::PayjoinStatusChanged(
                    PayjoinStatus::Completed { .. } | PayjoinStatus::RecoveryRequired { .. }
                )
            )
        })
        .await;
    config.set_selected_network(fx.network).unwrap();
    config.set_selected_node(&previous).unwrap();
    assert_eq!(
        (fx.node.esplora_broadcast_attempts().len(), other.esplora_broadcast_attempts().len()),
        (1, 0)
    );
    assert_eq!(only_broadcast(&fx)[0].compute_txid(), payment.original_txid());
    assert_eq!(
        payment.status().await,
        payment.completed(&payment.original(), PayjoinTransactionKind::Fallback)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn payjoin_repeated_refusal_warns_once_per_attempt() {
    use super::actor::test_support::drain_wallet_requests;

    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(2).await;
    let mut payment = PayjoinPayment::start(&mut fx, &services).await;
    let original = payment.receiver_gets_the_original().await;
    let endpoint = AddressWithNetwork::try_new(&payment.receiver.pj_uri().to_string())
        .unwrap()
        .payjoin
        .unwrap()
        .endpoint;
    let intent =
        PayjoinIntent { session_id: payment.session_id.clone(), endpoint, fee_contribution: None };
    let mode = UnsignedPaymentMode::Payjoin { intent };
    let recovery = PayjoinStatus::RecoveryRequired { session_id: Some(payment.session_id.clone()) };
    fx.node.on("").script(|request| {
        use cove_fake_node::Scripted;
        if request.protocol == Protocol::Esplora && request.name == "/tx" {
            return Scripted::Fail { status: 503, message: "node unavailable".into() };
        }
        Scripted::Serve
    });
    payment.receiver.reject(original).await;
    payment.screen.until("initial refusal", |m| is_status(m, &recovery)).await;
    assert_eq!(payment.screen.unresolved_warnings(), 1);
    payment.screen.clear();
    drain_wallet_requests(&payment.manager.id).await;

    let result = call!(
        payment
            .manager
            .actor
            .initiate_approved_payment(ApprovedPayment::trusted(payment.psbt.clone()), mode)
    )
    .await
    .unwrap();
    assert_eq!(result, Err(WalletManagerError::PayjoinCurrentUnresolved));
    payment.screen.until("gate refusal", |m| is_status(m, &recovery)).await;
    let repeated = payment.screen.unresolved_warnings();
    payment.screen.clear();
    drain_wallet_requests(&payment.manager.id).await;

    call!(payment.manager.actor.resume_payjoin_session()).await.unwrap();
    payment.screen.until("background refusal", |m| is_status(m, &recovery)).await;
    let attempts = fx.node.esplora_broadcast_attempts();
    assert_eq!(attempts.len(), 3);
    assert!(attempts.iter().all(|tx| tx == &attempts[0]));
    assert!(fx.node.chain().broadcasts().is_empty());
    assert_eq!((1 + repeated, payment.screen.unresolved_warnings()), (1, 1));
}

#[tokio::test(flavor = "current_thread")]
async fn credited_payjoin_keeps_requested_amount_and_wallet_debit_after_reopen() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(2).await;
    let mut payment = PayjoinPayment::start(&mut fx, &services).await;
    let original = payment.receiver_gets_the_original().await;
    let credit = bitcoin::TxOut {
        value: Amount::from_sat(1_000),
        script_pubkey: receive_script(&payment.manager, 0).await,
    };
    payment.receiver.respond_with_credit(original, Some(credit.clone())).await;

    let PayjoinStatus::Completed {
        kind: PayjoinTransactionKind::Proposal,
        fee_paid: Some(paid),
        ..
    } = payment.until_completed().await
    else {
        panic!("expected a completed proposal")
    };
    assert_eq!(paid.total.as_sats(), 0);
    assert_eq!(paid.fee_help.as_sats(), 0);
    let tx = only_broadcast(&fx).pop().unwrap();
    assert_eq!(tx.output.last(), Some(&credit));
    let original = &payment.psbt.unsigned_tx.output;
    assert_eq!(tx.output.len(), original.len() + 1);

    for (signed, built) in tx.output.iter().zip(original) {
        assert_eq!(signed.script_pubkey, built.script_pubkey);
    }

    assert!(tx.input.iter().all(|input| !input.witness.is_empty()));
    assert!(tx.input.iter().any(|i| i.previous_output == payment.receiver.coin_outpoint()));
    let debit = sender_debit(&payment.psbt, &tx, Some(&payment.change_script)) - credit.value;
    assert_eq!(debit, Amount::from_sat(39_417));
    payment.assert_session_cleared().await;

    for reopen in [false, true] {
        if reopen {
            payment.manager =
                reopen_with_config(payment.manager, services.sender_config(SESSION_TIMEOUT)).await;
        }

        let id = tx.compute_txid();
        let presentation =
            call!(payment.manager.actor.transaction_details(id.into())).await.unwrap();
        let details = presentation.details();
        assert_eq!(details.amount().as_sats(), 39_417);
        assert_eq!(details.sent_sans_fee().unwrap().as_sats(), 40_000);
        assert_eq!(details.fee.unwrap().as_sats(), 0);
        payment.assert_send_gate_open().await;
        assert_eq!(only_broadcast(&fx), vec![tx.clone()]);
    }
}
