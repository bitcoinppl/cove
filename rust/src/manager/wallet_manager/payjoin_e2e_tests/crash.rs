//! Stops the sender's app process right after each durable step of a Payjoin send, relaunches
//! the wallet from what that step left behind, and checks the session still ends with exactly one
//! of the proposal or the Original on the node, its record deleted and new sends allowed (#1004)
//!
//! Each run counts the store writes and node broadcasts of one send, stops the process after the
//! chosen one, kills its wallet actor without the graceful shutdown a quitting app would get, and
//! starts a new actor on the same wallet. The relaunched wallet may also meet one more failure
//! while it recovers, and is then helped along only as a user would help it: by trying to send
//! again, which runs the send gate

use std::{
    collections::BTreeSet,
    fmt,
    str::FromStr as _,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use act_zero::{Addr, AddrLike as _, call};
use bitcoin::{
    Amount, FeeRate as BdkFeeRate, OutPoint, Psbt, Transaction, Txid, consensus::serialize,
};
use cove_device::keychain::WalletSecret;
use cove_fake_node::{Protocol, Scripted};
use cove_tokio::task::spawn_actor;
use cove_types::address::AddressWithNetwork;
use parking_lot::RwLock;

use super::{
    super::{
        Error, ReconcileChannel, SendFlowErrorAlert, WalletActor, WalletScanStatus, WalletSnapshot,
        actor::test_support::drain_wallet_requests,
        payjoin::{
            PayjoinConfig, PayjoinIntent, PayjoinSessionStore, PayjoinTransactionKind,
            TerminalTransaction,
        },
    },
    Fixture, Msg, PayjoinStatus, SESSION_TIMEOUT, ScreenUpdates, fresh_mnemonic,
    fresh_receiver_wallet,
};
use crate::{
    database::wallet_data::WalletDataDb,
    keychain::Keychain,
    manager::{
        import_wallet_manager::import_mnemonic_with_target,
        wallet_manager::live_metadata::LiveWalletMetadata,
    },
    router::UnsignedPaymentMode,
    test_support::{
        loaded_host_wait,
        payjoin::{PayjoinReceiver, PayjoinServices, TestRelay, TestRelayBehavior},
        payjoin_crash::{CrashSwitch, DurableStep, FlakyStore},
    },
    wallet::{
        Address, Wallet, approved_payment::ApprovedPayment, metadata::WalletId,
        metadata::WalletMode,
    },
};

/// The durable steps of a send that nothing stops: four session writes up to the receiver's
/// answer, the terminal intent, the broadcast, then deleting the record
const STEPS_OF_A_SEND: [DurableStep; 8] = [
    DurableStep::StoreWrite,
    DurableStep::StoreWrite,
    DurableStep::StoreWrite,
    DurableStep::StoreWrite,
    DurableStep::StoreWrite,
    DurableStep::BroadcastAccepted,
    DurableStep::BroadcastAnswered,
    DurableStep::StoreWrite,
];

/// How many times the relaunched wallet's user tries to send again before the test gives up
const MAX_SEND_RETRIES: usize = 3;

#[tokio::test(flavor = "current_thread")]
async fn a_crash_at_any_step_of_a_payjoin_sends_one_transaction() {
    crash_at_every_step(Answer::Proposal, RecoveryFault::None).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_crash_at_any_step_of_a_payjoin_survives_signing_being_unavailable_on_relaunch() {
    crash_at_every_step(Answer::Proposal, RecoveryFault::SigningUnavailable).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_crash_at_any_step_of_a_payjoin_survives_a_refused_broadcast_on_relaunch() {
    crash_at_every_step(Answer::Proposal, RecoveryFault::BroadcastRefusedOnce).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_crash_at_any_step_of_a_payjoin_survives_a_failed_write_on_relaunch() {
    crash_at_every_step(Answer::Proposal, RecoveryFault::WriteFailsOnce).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_crash_at_any_step_of_a_rejected_payjoin_sends_the_original_once() {
    crash_at_every_step(Answer::Rejection, RecoveryFault::None).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_crash_at_any_step_of_a_rejected_payjoin_survives_signing_being_unavailable_on_relaunch()
{
    crash_at_every_step(Answer::Rejection, RecoveryFault::SigningUnavailable).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_crash_at_any_step_of_a_rejected_payjoin_survives_a_refused_broadcast_on_relaunch() {
    crash_at_every_step(Answer::Rejection, RecoveryFault::BroadcastRefusedOnce).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_crash_at_any_step_of_a_rejected_payjoin_survives_a_failed_write_on_relaunch() {
    crash_at_every_step(Answer::Rejection, RecoveryFault::WriteFailsOnce).await;
}

/// Runs one send per durable step, stopping after that step, then one send nothing stops
async fn crash_at_every_step(answer: Answer, fault: RecoveryFault) {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let services = PayjoinServices::start(1).await;

    for stop_after in 1..=STEPS_OF_A_SEND.len() + 1 {
        CrashRun { answer, fault, stop_after }.check(&services).await;
    }
}

/// How the receiver answers the Original
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum Answer {
    Proposal,
    Rejection,
}

/// A failure the relaunched wallet meets while it recovers the session
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum RecoveryFault {
    None,
    /// The wallet's secret is unreadable while startup recovers the session, as a locked
    /// keychain right after launch would leave it
    SigningUnavailable,
    /// The node refuses the relaunched wallet's first broadcast
    BroadcastRefusedOnce,
    /// Restart after the first attempt to save a known proposal's amounts fails
    RestartAfterFailedAccounting,
    /// Only the separate copy of the Original is lost after committing a proposal
    DamagedCommittedOriginal,
    /// The relaunched wallet's first write to its session record fails
    WriteFailsOnce,
}

/// One send stopped after its `stop_after`th durable step, past the last step for a send that
/// nothing stops
#[derive(Debug, Clone, Copy)]
struct CrashRun {
    answer: Answer,
    fault: RecoveryFault,
    stop_after: usize,
}

impl fmt::Display for CrashRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { answer, fault, stop_after } = self;
        write!(f, "answer {answer:?}, stopped after step {stop_after}, recovery fault {fault:?}")
    }
}

#[tokio::test(flavor = "current_thread")]
async fn damaged_original_after_polling_deadline_recovers_only_after_a_durable_repair() {
    check_damaged_original(Delivery::Polling).await;
}

#[tokio::test(flavor = "current_thread")]
async fn damaged_original_before_post_reply_recovers_only_after_a_durable_repair() {
    check_damaged_original(Delivery::AwaitingReply).await;
}

#[tokio::test(flavor = "current_thread")]
async fn damaged_original_without_replay_blocks_another_payment_across_restarts() {
    check_damaged_original(Delivery::Unreplayable).await;
}

#[tokio::test(flavor = "current_thread")]
async fn damaged_original_uri_expired() {
    check_damaged_original(Delivery::UriExpired).await;
}

#[tokio::test(flavor = "current_thread")]
async fn damaged_original_pending_fallback() {
    check_damaged_original(Delivery::PendingFallback).await;
}

#[tokio::test(flavor = "current_thread")]
async fn damaged_original_aborted() {
    check_damaged_original(Delivery::Aborted).await;
}

#[tokio::test(flavor = "current_thread")]
async fn damaged_original_success_never_selects_fallback() {
    check_damaged_original(Delivery::Success).await;
}

#[tokio::test(flavor = "current_thread")]
async fn damaged_original_after_failed_shutdown_remains_repairable() {
    check_damaged_original(Delivery::FailedShutdown).await;
}

#[tokio::test(flavor = "current_thread")]
async fn damaged_original_readable_witness_recovers_through_gate() {
    check_damaged_original(Delivery::Witness).await;
}

#[tokio::test(flavor = "current_thread")]
async fn damaged_original_conflicting_txids_keep_the_payment_unresolved() {
    check_damaged_original(Delivery::Conflict).await;
}

enum Delivery {
    Conflict,
    Witness,
    FailedShutdown,
    UriExpired,
    PendingFallback,
    Aborted,
    Success,
    Unreplayable,
    Polling,
    AwaitingReply,
}

async fn check_damaged_original(delivery: Delivery) {
    use super::super::payjoin::{PayjoinSessionPersister, SessionResumption, resume_session};
    use payjoin::send::v2::{SessionEvent, SessionOutcome};

    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let services = PayjoinServices::start(1).await;
    let mut fx = Fixture::signet();
    let id =
        import_mnemonic_with_target(fresh_mnemonic(), fx.network, WalletMode::Main).unwrap().id;
    fx.own(&id);
    let relay = TestRelay::forwarding_to(&services, 0).await;

    if matches!(delivery, Delivery::AwaitingReply) {
        relay.set_behavior(TestRelayBehavior::HoldReply(services.relay_urls()[0].clone()));
    }

    let config = TestRelay::sender_config(&[&relay], SESSION_TIMEOUT);
    let switch = CrashSwitch::after(4);
    let mut first = WalletProcess::launch(&id, config.clone(), |db| switch.store(db));
    first.fund(&fx).await;
    let mut receiver = PayjoinReceiver::start(
        &services,
        fx.node.chain(),
        fresh_receiver_wallet(fx.network),
        Amount::from_sat(50_000),
    )
    .await;

    let psbt = first.pay(&receiver).await;
    let payload = tokio::time::timeout(
        loaded_host_wait(Duration::from_secs(30)),
        receiver.wait_for_original(),
    )
    .await
    .unwrap();
    let signed = payload.extract_tx_to_check_broadcast_suitability();
    assert_eq!(signed.compute_txid(), psbt.unsigned_tx.compute_txid());
    assert!(signed.input.iter().all(|input| !input.witness.is_empty()));

    if !matches!(delivery, Delivery::AwaitingReply) {
        tokio::time::timeout(loaded_host_wait(Duration::from_secs(10)), async {
            while !call!(first.actor.saved_polling_for_test()).await.unwrap() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    } else {
        super::wait_until("the relay to withhold the POST reply", || relay.held() == 1).await;
        assert!(!call!(first.actor.saved_polling_for_test()).await.unwrap());
    }

    if matches!(delivery, Delivery::Success) {
        receiver.respond(payload).await;
        tokio::time::timeout(loaded_host_wait(Duration::from_secs(30)), switch.until_stopped())
            .await
            .unwrap();
    }

    first.kill("after delivery").await;
    drain_wallet_requests(&id).await;
    let db = WalletDataDb::new_or_existing(id.clone()).unwrap();
    let mut saved = db.get_payjoin_sender_session().unwrap().unwrap();
    assert!(saved.pending_action.is_none());
    assert_eq!(saved.ohttp_relay.is_some(), !matches!(delivery, Delivery::AwaitingReply));

    if matches!(delivery, Delivery::Unreplayable) {
        // a posted event without its creation event cannot recover the signed Original
        assert!(saved.events.len() >= 2);
        saved.events.remove(0);
    }

    match delivery {
        Delivery::UriExpired => {
            let mut created: serde_json::Value = serde_json::from_str(&saved.events[0]).unwrap();
            let expiration = created.pointer_mut("/Created/pj_param/expiration").unwrap();
            assert!(expiration.is_number());
            *expiration = serde_json::json!(1_600_000_000);
            saved.events[0] = serde_json::to_string(&created).unwrap();
        }
        Delivery::Aborted => saved
            .events
            .push(serde_json::to_string(&SessionEvent::Closed(SessionOutcome::Aborted)).unwrap()),
        Delivery::PendingFallback => {
            saved.events.push(serde_json::to_string(&SessionEvent::Cancelled()).unwrap())
        }
        Delivery::Success => assert!(matches!(
            serde_json::from_str::<SessionEvent>(saved.events.last().unwrap()),
            Ok(SessionEvent::Closed(SessionOutcome::Success(_)))
        )),
        Delivery::Polling | Delivery::FailedShutdown | Delivery::Witness => {
            saved.created_at_secs = Some(1)
        }
        _ => {}
    }

    saved.fallback_tx = if matches!(delivery, Delivery::Conflict) {
        let mut changed = signed.clone();
        changed.output[0].value -= Amount::from_sat(1);
        assert_ne!(changed.compute_txid(), signed.compute_txid());
        serialize(&changed).into()
    } else if matches!(delivery, Delivery::Witness) {
        let mut changed = signed.clone();
        changed.input[0].witness.push([1]);
        assert_eq!(changed.compute_txid(), signed.compute_txid());
        assert_ne!(changed.compute_wtxid(), signed.compute_wtxid());
        serialize(&changed).into()
    } else {
        vec![0xff].into()
    };

    db.set_payjoin_sender_session(saved.clone()).unwrap();
    let requests = relay.requests();

    let restarts = match delivery {
        Delivery::Unreplayable | Delivery::Conflict => 2,
        _ => 1,
    };

    for restart in 0..restarts {
        let mut reopened = WalletProcess::launch(&id, config.clone(), |db| match delivery {
            Delivery::Unreplayable | Delivery::Conflict => Arc::new(db),
            _ => FlakyStore::failing_once(db),
        });
        let status = call!(reopened.actor.payjoin_status()).await.unwrap();
        assert_eq!(
            status,
            PayjoinStatus::RecoveryRequired { session_id: Some(saved.session_id.clone()) }
        );
        assert!(db.get_payjoin_sender_session().unwrap().as_ref() == Some(&saved));
        reopened
            .screen
            .until("the unresolved warning", |m| {
                matches!(m, Msg::SendFlowError(SendFlowErrorAlert::PayjoinUnresolved))
            })
            .await;
        assert!(fx.node.esplora_broadcast_attempts().is_empty());

        if matches!(delivery, Delivery::Success | Delivery::Witness) {
            let later =
                super::different_payment(&fx, &reopened.actor, &mut reopened.screen, &psbt).await;
            let (gate, rule) = fx.node.on("/tx").hold();
            super::assert_new_send_blocked(&reopened.actor, later).await;
            super::wait_until("the gate to recover the earlier payment", || gate.waiting() == 1)
                .await;
            let restored = db.get_payjoin_sender_session().unwrap().unwrap();
            assert!(restored.fallback_tx.as_ref().as_slice() == serialize(&signed));
            let marker = TerminalTransaction::committed(restored).unwrap();
            let kind = if matches!(delivery, Delivery::Success) {
                assert!(
                    marker
                        .tx
                        .input
                        .iter()
                        .any(|input| input.previous_output == receiver.coin_outpoint())
                );
                PayjoinTransactionKind::Proposal
            } else {
                assert!(serialize(&marker.tx) == serialize(&signed));
                PayjoinTransactionKind::Fallback
            };
            assert_eq!(marker.kind, kind);
            assert_eq!(marker.session_id, saved.session_id);
            drop(rule);
            gate.open();
            reopened.assert_recovered(&fx, marker).await;
            assert_eq!(relay.requests(), requests);
            return;
        }

        if matches!(delivery, Delivery::Unreplayable | Delivery::Conflict) {
            let later =
                super::different_payment(&fx, &reopened.actor, &mut reopened.screen, &psbt).await;
            super::assert_new_send_blocked(&reopened.actor, later).await;

            // neither ordinary close nor deletion preparation may select or discard a damaged copy
            if restart == 0 {
                call!(reopened.actor.shutdown()).await.unwrap();
            } else {
                let (authority, _preparation) =
                    crate::wallet_lifecycle::test_support::begin_wallet_deletion(id.clone());
                call!(reopened.actor.quiesce_for_terminal_shutdown(authority)).await.unwrap();
            }

            assert_eq!(db.get_payjoin_sender_session().unwrap().as_ref(), Some(&saved));
            assert!(fx.node.esplora_broadcast_attempts().is_empty());
        }

        if matches!(delivery, Delivery::FailedShutdown) {
            let (authority, preparation) =
                crate::wallet_lifecycle::test_support::begin_wallet_deletion(id.clone());
            assert!(call!(reopened.actor.quiesce_for_terminal_shutdown(authority)).await.is_err());
            drop(preparation);
            assert!(db.get_payjoin_sender_session().unwrap().as_ref() == Some(&saved));
            assert!(fx.node.esplora_broadcast_attempts().is_empty());
            call!(reopened.actor.resume_after_failed_quiesce()).await.unwrap();
            reopened
                .assert_recovered(
                    &fx,
                    TerminalTransaction {
                        session_id: saved.session_id.clone(),
                        kind: PayjoinTransactionKind::Fallback,
                        tx: signed,
                    },
                )
                .await;
            assert_eq!(relay.requests(), requests);
            return;
        }

        assert_eq!(
            call!(reopened.actor.payjoin_status()).await.unwrap(),
            PayjoinStatus::RecoveryRequired { session_id: Some(saved.session_id.clone()) }
        );
        reopened.kill("after blocked payment").await;
        drain_wallet_requests(&id).await;
        assert!(db.get_payjoin_sender_session().unwrap().as_ref() == Some(&saved));
        assert_eq!(relay.requests(), requests);
        assert!(fx.node.esplora_broadcast_attempts().is_empty());
    }

    if matches!(delivery, Delivery::Unreplayable | Delivery::Conflict) {
        // the receiver still holds a valid payment after both restarts
        let txid = fx.node.chain().broadcast(signed).unwrap();
        assert_eq!(txid, psbt.unsigned_tx.compute_txid());
        fx.node.chain().confirm(txid);
        let mut reopened = WalletProcess::launch(&id, config.clone(), |db| Arc::new(db));
        call!(reopened.actor.wallet_scan_and_notify(true)).await.unwrap();
        reopened.screen.until_scan_settles().await;
        let gate = call!(reopened.actor.check_payjoin_send_gate_for_test()).await.unwrap();

        if matches!(delivery, Delivery::Conflict) {
            assert_eq!(gate, Err(Error::PayjoinRecorded));
            let expected = PayjoinStatus::Completed {
                session_id: saved.session_id.clone(),
                txid: Arc::new(txid.into()),
                kind: PayjoinTransactionKind::Fallback,
                fee_paid: Some(super::super::payjoin::PayjoinFeePaid {
                    total: Arc::new(psbt.fee().unwrap().into()),
                    fee_help: Arc::new(Amount::ZERO.into()),
                }),
            };

            assert_eq!(call!(reopened.actor.payjoin_status()).await.unwrap(), expected);
            assert!(db.get_payjoin_sender_session().unwrap().is_none());
            assert_eq!(
                call!(reopened.actor.check_payjoin_send_gate_for_test()).await.unwrap(),
                Ok(())
            );

            // simulate a restart between saving the confirmed transaction and deleting its record
            reopened.kill("after saving the confirmed Original").await;
            drain_wallet_requests(&id).await;
            db.set_payjoin_sender_session(saved).unwrap();
            let resumed = WalletProcess::launch(&id, config.clone(), |db| Arc::new(db));
            assert_eq!(call!(resumed.actor.payjoin_status()).await.unwrap(), expected);
            assert!(db.get_payjoin_sender_session().unwrap().is_none());
            resumed.kill("after startup settlement").await;
            return;
        } else {
            assert_eq!(gate, Err(Error::PayjoinUnresolved));
            assert_eq!(db.get_payjoin_sender_session().unwrap().as_ref(), Some(&saved));
        }

        reopened.kill("after confirmation").await;
        return;
    }

    // interrupt recovery between the write and dispatch, then reopen from disk
    let SessionResumption::BroadcastFallback { fallback_tx, session_id } = resume_session(
        &PayjoinSessionPersister::new(db.clone()),
        act_zero::WeakAddr::default(),
        &config,
    ) else {
        panic!("replay recovers the signed Original")
    };

    assert_eq!(session_id, saved.session_id);
    assert!(serialize(&fallback_tx) == serialize(&signed));
    let marker =
        db.get_payjoin_sender_session().unwrap().and_then(TerminalTransaction::committed).unwrap();
    assert_eq!(marker.kind, PayjoinTransactionKind::Fallback);
    assert_eq!(marker.session_id, session_id);
    assert!(serialize(&marker.tx) == serialize(&signed));
    assert!(fx.node.esplora_broadcast_attempts().is_empty());

    let next = WalletProcess::launch(&id, config, |db| Arc::new(db));
    next.assert_recovered(&fx, marker).await;
    assert_eq!(relay.requests(), requests);
}

impl CrashRun {
    fn stops(&self) -> bool {
        self.stop_after <= STEPS_OF_A_SEND.len()
    }

    /// The transaction that should reach the node
    fn expected_kind(&self) -> PayjoinTransactionKind {
        match self.answer {
            Answer::Rejection => PayjoinTransactionKind::Fallback,

            // before the sender saves the directory's answer to its POST, a relaunch cannot tell
            // whether the receiver has the Original, and re-posting is not retry-safe
            Answer::Proposal if self.stop_after <= 2 => PayjoinTransactionKind::Fallback,

            // with the proposal received but not yet committed as the transaction to send, a
            // relaunch that cannot save that commitment sends the Original instead, which is
            // safe because the proposal never left the wallet
            Answer::Proposal
                if self.stop_after == 4 && self.fault == RecoveryFault::WriteFailsOnce =>
            {
                PayjoinTransactionKind::Fallback
            }

            Answer::Proposal => PayjoinTransactionKind::Proposal,
        }
    }

    async fn check(self, services: &PayjoinServices) {
        let mut fx = Fixture::signet();
        let wallet =
            import_mnemonic_with_target(fresh_mnemonic(), fx.network, WalletMode::Main).unwrap();
        let id = wallet.id.clone();
        fx.own(&id);

        let relay = TestRelay::forwarding_to(services, 0).await;
        let config = TestRelay::sender_config(&[&relay], SESSION_TIMEOUT);
        let switch = CrashSwitch::after(self.stop_after);
        switch.install_on(&fx.node);

        let mut first = WalletProcess::launch(&id, config.clone(), |db| switch.store(db));
        first.fund(&fx).await;

        let mut receiver = PayjoinReceiver::start(
            services,
            fx.node.chain(),
            fresh_receiver_wallet(fx.network),
            Amount::from_sat(50_000),
        )
        .await;
        let psbt = first.pay(&receiver).await;
        let receiver_coin = receiver.coin_outpoint();

        // the receiver answers whenever the Original reaches it, in either process's lifetime
        let answer = self.answer;
        let receiver_answers = async move {
            let original = receiver.wait_for_original().await;
            match answer {
                Answer::Proposal => drop(receiver.respond(original).await),
                Answer::Rejection => receiver.reject(original).await,
            }

            std::future::pending::<()>().await;
        };

        let recovered = async {
            first.until_stopped(&self, &switch).await;
            first.kill(&self).await;

            // an ordinary reopen shares pending broadcasts, but a new process cannot join one
            drain_wallet_requests(&id).await;
            let committed =
                matches!(self.stop_after, 5 | 6).then(|| self.assert_unanswered_payment(&id, &fx));

            let before = fx.node.esplora_broadcast_attempts().len();
            let prior_requests = fx.node.requests().len();
            fx.node.clear_rules();

            let recovery = Recovery::install(self.fault, &fx, &id, &relay);
            let locked_proposal = self.stop_after == 4
                && self.answer == Answer::Proposal
                && self.fault == RecoveryFault::SigningUnavailable;

            let mut second = WalletProcess::launch(&id, config.clone(), |db| recovery.store(db));
            recovery.after_startup(&id, &second, &relay).await;

            if self.fault == RecoveryFault::RestartAfterFailedAccounting {
                second.until_idle(&self).await;
                assert!(second.session_is_stored().await);
                second.kill(&self).await;
                drain_wallet_requests(&id).await;

                let db = WalletDataDb::new_or_existing(id.clone()).unwrap();
                assert!(db.labels.export_jsonl().unwrap().is_empty());
                assert_eq!(fx.node.chain().broadcasts().len(), 1);
                second = WalletProcess::launch(&id, config, |db| Arc::new(db));
            }

            if locked_proposal {
                let saved = call!(second.actor.payjoin_session_for_test()).await.unwrap().unwrap();
                assert!(saved.pending_action.is_none());
                assert_eq!(
                    call!(second.actor.payjoin_status()).await.unwrap(),
                    PayjoinStatus::RecoveryRequired { session_id: Some(saved.session_id.clone()) }
                );
                let later =
                    super::different_payment(&fx, &second.actor, &mut second.screen, &psbt).await;
                super::assert_new_send_blocked(&second.actor, later).await;
            }

            let retries = second.until_settled(&self).await;

            if locked_proposal {
                assert_eq!(
                    fx.node.esplora_broadcast_attempts().len(),
                    1,
                    "{self}: only the recovered proposal was attempted"
                );
            }

            if !switch.steps().contains(&DurableStep::BroadcastAnswered) {
                let attempts = fx.node.esplora_broadcast_attempts();
                let coin = psbt.unsigned_tx.input[0].previous_output;
                let posts: Vec<_> = attempts[before..]
                    .iter()
                    .filter(|tx| tx.input.iter().any(|input| input.previous_output == coin))
                    .map(Transaction::compute_txid)
                    .collect();
                let txid = *posts.first().unwrap_or_else(|| panic!("{self}: no recovery POST"));

                if let Some(saved) = committed {
                    assert_eq!(txid, saved, "{self}: recovery sends the committed payment");
                }

                if let Recovery::BroadcastRefusedOnce(refused) = &recovery {
                    assert!(refused.load(Ordering::SeqCst), "{self}: recovery meets the refusal");
                    let lookup = format!("/tx/{txid}/raw");
                    let requests = fx.node.requests();
                    let mut recovery = requests[prior_requests..].iter();
                    assert!(recovery.any(|r| r.name == "/tx"));
                    assert!(recovery.any(|r| r.name == lookup), "{self}: check the refused txid");

                    if self.stop_after == 6 {
                        assert_eq!(posts.len(), 1, "{self}: the node already has the payment");
                        assert_eq!(retries, 0, "{self}: the lookup settles the payment");
                    } else {
                        assert!(posts.len() >= 2, "{self}: retry the unknown payment");
                    }
                }
            }

            (second, retries)
        };

        let (second, retries) = tokio::select! {
            () = receiver_answers => unreachable!("the receiver waits once it has answered"),
            recovered = recovered => recovered,
        };

        let sent = self.assert_one_transaction_sent(&fx, &psbt, receiver_coin);
        second.assert_session_finished(&self).await;
        second.kill(&self).await;
        self.assert_wallet_saved(&id, sent, &psbt);

        if self.fault == RecoveryFault::RestartAfterFailedAccounting {
            assert_eq!(fx.node.esplora_broadcast_attempts().len(), 1);
            assert_eq!(retries, 0);
        }

        if matches!(self.fault, RecoveryFault::None | RecoveryFault::DamagedCommittedOriginal) {
            assert_eq!(retries, 0, "{self}: a clean relaunch finishes the session on its own");
        }

        if self.stops() {
            assert!(switch.has_stopped(), "{self}: the send took the step it was stopped after");
        } else {
            assert_eq!(switch.steps(), STEPS_OF_A_SEND, "{self}: the send took every step once");
        }
    }

    /// The node can have accepted the payment before the sender learns the result
    fn assert_unanswered_payment(&self, id: &WalletId, fx: &Fixture) -> Txid {
        let db = WalletDataDb::new_or_existing(id.clone()).expect("the wallet data opens");
        let payment = db
            .session()
            .expect("the session reads")
            .and_then(TerminalTransaction::committed)
            .unwrap_or_else(|| panic!("{self}: the terminal marker survives the stop"));
        assert_eq!(payment.kind, self.expected_kind(), "{self}: the saved payment kind");

        let txid = payment.tx.compute_txid();
        let wallet = Wallet::load_for_test(id.clone()).expect("the wallet loads");
        assert!(wallet.bdk.get_tx(txid).is_none(), "{self}: the old wallet has not settled");
        assert_eq!(
            fx.node.chain().tx(txid).is_some(),
            self.stop_after == 6,
            "{self}: only the stop after acceptance leaves the payment on the node"
        );

        txid
    }

    /// Checks the node got exactly one transaction spending the sender's coin, and that it is
    /// the one this run should end with
    ///
    /// The attempt log includes rejected and replaced transactions from both processes.
    /// A relaunch can retry the same transaction when it cannot know whether the node got it
    ///
    /// A proposal must spend the receiver's coin, so a transaction the sender rebuilt on its own
    /// counts as neither
    fn assert_one_transaction_sent(
        &self,
        fx: &Fixture,
        psbt: &Psbt,
        receiver_coin: OutPoint,
    ) -> Txid {
        let sender_coin = psbt.unsigned_tx.input[0].previous_output;
        let spends: BTreeSet<Txid> = fx
            .node
            .esplora_broadcast_attempts()
            .iter()
            .filter(|tx| tx.input.iter().any(|input| input.previous_output == sender_coin))
            .map(Transaction::compute_txid)
            .collect();

        let [sent] = spends.iter().copied().collect::<Vec<_>>()[..] else {
            panic!("{self}: exactly one transaction spending the sender's coin, got {spends:?}");
        };

        let sent_tx = fx.node.chain().broadcasts().into_iter().find(|tx| tx.compute_txid() == sent);
        let spends_receiver_coin = sent_tx
            .expect("the node keeps the transaction it accepted")
            .input
            .iter()
            .any(|input| input.previous_output == receiver_coin);
        let kind = match (sent == psbt.unsigned_tx.compute_txid(), spends_receiver_coin) {
            (true, _) => PayjoinTransactionKind::Fallback,
            (false, true) => PayjoinTransactionKind::Proposal,
            (false, false) => panic!("{self}: {sent} is neither the Original nor a proposal"),
        };
        assert_eq!(kind, self.expected_kind(), "{self}: the node got the expected transaction");

        sent
    }

    /// Checks the wallet as the next launch would load it has saved the sent transaction and
    /// no longer counts the coin it spent
    fn assert_wallet_saved(&self, id: &WalletId, sent: Txid, psbt: &Psbt) {
        let sender_coin = psbt.unsigned_tx.input[0].previous_output;
        let wallet = Wallet::load_for_test(id.clone()).expect("the wallet loads");
        let db = WalletDataDb::new_or_existing(id.clone()).unwrap();
        let backup = db.labels.export_jsonl().unwrap();

        match self.expected_kind() {
            PayjoinTransactionKind::Proposal => {
                let line: serde_json::Value = serde_json::from_str(&backup).unwrap();
                let fee = psbt.fee().unwrap().to_sat();
                let amounts = db.payjoin_amounts(sent).unwrap().unwrap();
                assert_eq!(amounts.requested, Amount::from_sat(40_000));
                assert_eq!(amounts.sender_fee, Amount::from_sat(fee));
                assert_eq!(line["ref"], sent.to_string());
                assert_eq!(line["protocol"], "payjoin");
                assert_eq!(line["fee_share"], fee);
                assert_eq!(line["value"], -(40_000 + fee as i64));
            }

            PayjoinTransactionKind::Fallback => assert!(backup.is_empty(), "{self}: {backup}"),
        }

        assert!(wallet.bdk.get_tx(sent).is_some(), "{self}: the wallet saved {sent}");
        assert!(
            wallet.bdk.list_unspent().all(|coin| coin.outpoint != sender_coin),
            "{self}: the wallet counts its paid coin as spent"
        );
    }
}

/// A wallet actor standing in for one launch of the app, with no manager or lifecycle
/// registration, so dropping it ends the actor without the shutdown a quitting app runs
struct WalletProcess {
    actor: Addr<WalletActor>,
    screen: ScreenUpdates,
}

impl WalletProcess {
    async fn assert_recovered(mut self, fx: &Fixture, payment: TerminalTransaction) {
        let txid = payment.tx.compute_txid();
        self.screen.until("the recovered payment to settle", |message| {
            matches!(message, Msg::PayjoinStatusChanged(PayjoinStatus::Completed {
                session_id, kind, txid: actual, fee_paid: Some(_)
            }) if session_id == &payment.session_id && *kind == payment.kind && **actual == txid.into())
        }).await;
        assert!(!self.session_is_stored().await);
        assert_eq!(fx.node.esplora_broadcast_attempts().len(), 1);
        assert!(serialize(&fx.node.chain().tx(txid).unwrap().tx) == serialize(&payment.tx));
        self.kill("after recovery").await;
    }

    /// Opens the wallet from its stores, as a launch does, keeping its Payjoin record in the
    /// store `session_store` wraps around the wallet's database
    fn launch(
        id: &WalletId,
        config: PayjoinConfig,
        session_store: impl FnOnce(WalletDataDb) -> Arc<dyn PayjoinSessionStore>,
    ) -> Self {
        let wallet = Wallet::load_for_test(id.clone()).expect("the wallet loads");
        let db = WalletDataDb::new_or_existing(id.clone()).expect("the wallet data opens");
        let store = session_store(db.clone());

        let channel = ReconcileChannel::new(100);
        let screen = ScreenUpdates::listen_to(&channel);
        let metadata = Arc::new(LiveWalletMetadata::new(wallet.metadata.clone()));
        let snapshot = Arc::new(RwLock::new(WalletSnapshot::from_wallet(&wallet)));
        let scan_status = Arc::new(RwLock::new(WalletScanStatus::Idle));
        let actor = WalletActor::new_with_metadata_and_db(
            wallet,
            channel.sender().clone(),
            scan_status,
            snapshot,
            db,
            metadata,
            config,
        )
        .with_payjoin_store_for_test(store);

        Self { actor: spawn_actor(actor), screen }
    }

    /// Gives the wallet a confirmed 100,000 sat coin and waits for its scan to find it
    async fn fund(&mut self, fx: &Fixture) -> OutPoint {
        let info = call!(self.actor.address_at(0)).await.expect("the wallet actor answers");
        let script = bitcoin::Address::from_str(&info.address.to_string())
            .expect("the wallet's address parses")
            .assume_checked()
            .script_pubkey();

        let funding = fx.node.chain().pay(&script, Amount::from_sat(100_000));
        fx.node.chain().confirm(funding);
        call!(self.actor.wallet_scan_and_notify(false)).await.expect("the wallet actor answers");
        self.screen.until_scan_settles().await;
        OutPoint { txid: funding, vout: 0 }
    }

    /// Starts paying the receiver 40,000 sats with Payjoin, returning the Original PSBT
    async fn pay(&self, receiver: &PayjoinReceiver) -> Psbt {
        let uri =
            AddressWithNetwork::try_new(&receiver.pj_uri().to_string()).expect("pj URI parses");
        let endpoint =
            uri.payjoin.as_ref().expect("the URI carries a pj endpoint").endpoint.clone();
        let fee_rate = BdkFeeRate::from_sat_per_vb(2).expect("a valid fee rate");

        let recipient = Address::from(uri.address);
        let psbt = call!(self.actor.build_tx(Amount::from_sat(40_000), recipient, fee_rate))
            .await
            .expect("the wallet actor answers")
            .expect("the payment builds");

        // a stop in the first two steps fails the start, which the relaunch then recovers
        let mode = UnsignedPaymentMode::Payjoin { intent: PayjoinIntent::new(endpoint, None) };
        let _started = call!(
            self.actor.initiate_approved_payment(ApprovedPayment::trusted(psbt.clone()), mode)
        )
        .await
        .expect("the wallet actor answers");

        psbt
    }

    /// Waits for the run's stop, or for a run nothing stops to complete its session
    async fn until_stopped(&mut self, run: &CrashRun, switch: &CrashSwitch) {
        if !run.stops() {
            self.screen
                .until("the session to complete", |message| {
                    matches!(message, Msg::PayjoinStatusChanged(PayjoinStatus::Completed { .. }))
                })
                .await;

            return;
        }

        let wait = loaded_host_wait(Duration::from_secs(30));
        tokio::time::timeout(wait, switch.until_stopped())
            .await
            .unwrap_or_else(|_| panic!("{run}: the send reaches the step it stops after"));
    }

    /// Ends the actor without its shutdown, as the process dying would
    async fn kill(self, run: impl fmt::Display) {
        let terminated = self.actor.termination();
        drop(self);

        let wait = loaded_host_wait(Duration::from_secs(10));
        tokio::time::timeout(wait, terminated).await.unwrap_or_else(|_| {
            panic!("{run}: the killed wallet actor ends once nothing holds it")
        });
    }

    /// Lets the wallet finish the session, trying to send again whenever it goes idle with the
    /// record still stored, as a user would, and returns how many tries that took
    async fn until_settled(&self, run: &CrashRun) -> usize {
        for retries in 0..=MAX_SEND_RETRIES {
            self.until_idle(run).await;
            if let Some(session) = call!(self.actor.payjoin_session_for_test()).await.unwrap() {
                let terminal = TerminalTransaction::committed(session);
                // the gate either cleans up the record or resumes the session, and refuses
                // this send either way
                let result = call!(self.actor.check_payjoin_send_gate_for_test())
                    .await
                    .expect("the wallet actor answers");

                match terminal {
                    None => assert!(
                        matches!(result, Err(Error::PayjoinUnresolved)),
                        "{run}: {result:?}"
                    ),
                    Some(payment) => match result {
                        Err(Error::PayjoinRecorded) => {
                            assert!(
                                !self.session_is_stored().await,
                                "{run}: recorded payment cleared"
                            );
                            assert!(matches!(
                                call!(self.actor.payjoin_status()).await.unwrap(),
                                PayjoinStatus::Completed { session_id, txid, kind, fee_paid: Some(_) }
                                if session_id == payment.session_id && *txid == payment.tx.compute_txid().into() && kind == payment.kind
                            ));
                        }
                        other => assert_eq!(other, Err(Error::PayjoinUnresolved), "{run}"),
                    },
                }
                continue;
            }

            return retries;
        }

        panic!("{run}: the session record outlives {MAX_SEND_RETRIES} tries to send again");
    }

    async fn until_idle(&self, run: &CrashRun) {
        let deadline = tokio::time::Instant::now() + loaded_host_wait(Duration::from_secs(30));
        loop {
            let idle = call!(self.actor.payjoin_phase_is_idle_for_test())
                .await
                .expect("the wallet actor answers");
            if idle {
                return;
            }

            assert!(tokio::time::Instant::now() < deadline, "{run}: the session finishes");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn session_is_stored(&self) -> bool {
        call!(self.actor.payjoin_session_for_test())
            .await
            .expect("the wallet actor answers")
            .is_some()
    }

    async fn assert_session_finished(&self, run: &CrashRun) {
        assert!(!self.session_is_stored().await, "{run}: the session record is deleted");

        let gate = call!(self.actor.check_payjoin_send_gate_for_test())
            .await
            .expect("the wallet actor answers");
        assert!(gate.is_ok(), "{run}: the send gate lets a new payment start: {gate:?}");
    }
}

/// The relaunched wallet's [`RecoveryFault`], in place until the run ends
enum Recovery {
    None,
    WriteFailsOnce,
    SigningUnavailable { secret: WalletSecret, behavior: TestRelayBehavior },
    BroadcastRefusedOnce(Arc<AtomicBool>),
}

impl Recovery {
    fn install(fault: RecoveryFault, fx: &Fixture, id: &WalletId, relay: &TestRelay) -> Self {
        match fault {
            RecoveryFault::None => Self::None,
            RecoveryFault::DamagedCommittedOriginal => {
                let db = WalletDataDb::new_or_existing(id.clone()).unwrap();
                let mut saved = db.session().unwrap().unwrap();
                let payment = TerminalTransaction::committed(saved.clone()).unwrap();

                assert_eq!(payment.kind, PayjoinTransactionKind::Proposal);
                saved.fallback_tx = vec![0xff].into();
                db.set_payjoin_sender_session(saved).unwrap();

                let txid = payment.tx.compute_txid();
                if fx.node.chain().tx(txid).is_some() {
                    fx.node.chain().confirm(txid);
                }

                Self::None
            }

            RecoveryFault::WriteFailsOnce | RecoveryFault::RestartAfterFailedAccounting => {
                Self::WriteFailsOnce
            }

            RecoveryFault::SigningUnavailable => {
                let keychain = Keychain::global();
                let secret = keychain.get_wallet_secret(id).expect("the secret reads");
                let secret = secret.expect("a hot wallet has a secret");
                assert!(keychain.delete_wallet_secret(id), "the secret is hidden");

                // a resumed session must not hear from the receiver before the secret is back,
                // or it could sign a fresh proposal while the secret is still hidden, so only
                // startup's own recovery meets the hidden secret
                let behavior = relay.behavior();
                relay.set_behavior(TestRelayBehavior::Down);

                Self::SigningUnavailable { secret, behavior }
            }

            RecoveryFault::BroadcastRefusedOnce => {
                Self::BroadcastRefusedOnce(refuse_first_broadcast(fx))
            }
        }
    }

    fn store(&self, db: WalletDataDb) -> Arc<dyn PayjoinSessionStore> {
        match self {
            Self::WriteFailsOnce => FlakyStore::failing_once(db),
            _ => Arc::new(db),
        }
    }

    /// Ends a fault that only lasts through startup, once the wallet has answered a message and
    /// so finished its startup resume
    async fn after_startup(&self, id: &WalletId, process: &WalletProcess, relay: &TestRelay) {
        let _status =
            call!(process.actor.payjoin_status()).await.expect("the wallet actor answers");

        if let Self::SigningUnavailable { secret, behavior } = self {
            Keychain::global()
                .save_wallet_secret(id, secret.clone())
                .expect("the secret is restored");
            relay.set_behavior(behavior.clone());
        }
    }
}

/// Makes the node refuse the next broadcast, as a node restarting would
pub(crate) fn refuse_first_broadcast(fx: &Fixture) -> Arc<AtomicBool> {
    let refused = Arc::new(AtomicBool::new(false));
    let observed = refused.clone();
    fx.node.on("").script(move |request| {
        let broadcast = request.protocol == Protocol::Esplora && request.name == "/tx";
        if broadcast && !refused.swap(true, Ordering::SeqCst) {
            return Scripted::Fail { status: 503, message: "the node is restarting".into() };
        }

        Scripted::Serve
    });

    observed
}

#[tokio::test(flavor = "current_thread")]
async fn damaged_original_after_proposal_commit_recovers_before_and_after_confirmation() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let services = PayjoinServices::start(1).await;

    for stop_after in [6, 5] {
        CrashRun {
            answer: Answer::Proposal,
            fault: RecoveryFault::DamagedCommittedOriginal,
            stop_after,
        }
        .check(&services)
        .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn failed_proposal_accounting_restarts_without_another_broadcast() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let services = PayjoinServices::start(1).await;

    // stop at the proposal intent, before the node sees the transaction
    CrashRun {
        answer: Answer::Proposal,
        fault: RecoveryFault::RestartAfterFailedAccounting,
        stop_after: 5,
    }
    .check(&services)
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn reused_payjoin_input_reports_normal_payment_without_contacting_receiver() {
    use super::super::payjoin::PayjoinSessionPersister;

    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let services = PayjoinServices::start(1).await;
    let mut fx = Fixture::signet();
    let id =
        import_mnemonic_with_target(fresh_mnemonic(), fx.network, WalletMode::Main).unwrap().id;
    fx.own(&id);
    let relay = TestRelay::forwarding_to(&services, 0).await;
    let config = TestRelay::sender_config(&[&relay], SESSION_TIMEOUT);
    let mut process = WalletProcess::launch(&id, config, |db| Arc::new(db));
    let input = process.fund(&fx).await;
    let db = WalletDataDb::new_or_existing(id.clone()).unwrap();
    PayjoinSessionPersister::new(db.clone()).record_offered_inputs(&[input]).unwrap();

    let receiver = PayjoinReceiver::start(
        &services,
        fx.node.chain(),
        fresh_receiver_wallet(fx.network),
        Amount::from_sat(50_000),
    )
    .await;

    let requests = relay.requests();
    let payment = process.pay(&receiver).await;
    let expected = payment.unsigned_tx.compute_txid();
    process
        .screen
        .until("the normal payment notice", |msg| {
            matches!(msg, Msg::PayjoinStatusChanged(PayjoinStatus::Completed {
                kind: PayjoinTransactionKind::Fallback, txid, ..
            }) if **txid == expected.into())
        })
        .await;

    assert_eq!(payment.unsigned_tx.input[0].previous_output, input);
    assert_eq!(relay.requests(), requests);
    assert_eq!(super::only_broadcast(&fx)[0].compute_txid(), expected);
    assert!(db.get_payjoin_sender_session().unwrap().is_none());
    assert!(
        !process
            .screen
            .payjoin_statuses()
            .iter()
            .any(|status| matches!(status, PayjoinStatus::Negotiating { .. }))
    );
    process.kill("after the normal payment").await;
}

#[tokio::test(flavor = "current_thread")]
async fn confirmed_original_settles_a_proposal_with_a_damaged_separate_copy() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let services = PayjoinServices::start(2).await;
    let mut payment = super::PayjoinPayment::start(&mut fx, &services).await;
    let original = payment.receiver_gets_the_original().await;
    let refused = refuse_first_broadcast(&fx);
    payment.receiver.respond(original).await;
    let recovery = PayjoinStatus::RecoveryRequired { session_id: Some(payment.session_id.clone()) };
    payment.screen.until("refused proposal", |message| super::is_status(message, &recovery)).await;
    assert!(refused.load(Ordering::SeqCst));
    drain_wallet_requests(&payment.manager.id).await;

    let db = WalletDataDb::new_or_existing(payment.manager.id.clone()).unwrap();
    let mut saved = db.session().unwrap().unwrap();
    let proposal = TerminalTransaction::committed(saved.clone()).unwrap();
    assert_eq!(proposal.kind, PayjoinTransactionKind::Proposal);
    let signed: Transaction = bitcoin::consensus::deserialize(saved.fallback_tx.as_ref()).unwrap();
    saved.fallback_tx = vec![0xff].into();
    db.set_payjoin_sender_session(saved).unwrap();

    // the receiver publishes the signed original instead of the proposal
    let txid = fx.node.chain().broadcast(signed.clone()).unwrap();
    fx.node.chain().confirm(txid);
    payment.manager.force_wallet_scan().await.unwrap();
    payment.screen.until_scan_settles().await;

    let actor = &payment.manager.actor;
    let gate = call!(actor.check_payjoin_send_gate_for_test()).await.unwrap();
    assert_eq!(gate, Err(Error::PayjoinRecorded));
    assert_eq!(
        payment.status().await,
        payment.completed(&signed, PayjoinTransactionKind::Fallback)
    );
    payment.assert_session_cleared().await;
    assert_eq!(call!(actor.check_payjoin_send_gate_for_test()).await.unwrap(), Ok(()));
    assert_eq!(fx.node.esplora_broadcast_attempts(), vec![proposal.tx]);
    assert_eq!(fx.node.chain().broadcasts(), vec![signed]);
}
