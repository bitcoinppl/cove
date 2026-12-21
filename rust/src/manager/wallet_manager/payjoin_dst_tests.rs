//! Seeded simulation of the real Payjoin actor, including its request futures and durable log

mod effects;
mod peer;

use std::{
    env,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    time::{Duration, Instant},
};

use act_zero::{Addr, call, send};
use bitcoin::{Network, Transaction, Txid};
use futures::{FutureExt as _, executor::LocalPool};
use payjoin::{
    directory::ENCAPSULATED_MESSAGE_BYTES,
    send::v2::{SendSession, SessionOutcome, replay_event_log},
};
use rand::{RngExt as _, SeedableRng as _, rngs::SmallRng, seq::SliceRandom as _};
use url::Url;

use super::payjoin::{
    FallbackReason, OhttpRelays, PayjoinActor, PayjoinConfig, PayjoinDeadline, PayjoinSessionId,
    PayjoinSessionPersister, PayjoinTransactionKind as Kind, SessionResumption,
    TerminalTransaction, build_sender, io::PayjoinClock, resume_session,
    test_support::persister_with_store,
};
use crate::{
    database::wallet_data::{PayjoinSenderSession, WalletDataDb, test_support::isolated_file},
    test_support::payjoin_crash::FlakyStore,
    wallet::metadata::WalletId,
    wallet_lifecycle::test_support::begin_simulated_deletion,
};
use effects::{Clock, Delivery, Pending, connect};
use peer::{Directory, Reply};

const TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Clone, Copy, Debug)]
enum Fault {
    Connection,
    Timeout,
    BadGateway,
    Garbled,
}

#[derive(Clone, Copy, Debug)]
enum Case {
    Immediate,
    Delayed,
    Post(Fault),
    LostPostReply,
    Poll(Fault),
    DirectoryUnavailable,
    InvalidEnvelope,
    Receiver(Reply),
    Expired,
    Gone,
    Silent,
    Offline,
    CancelPost,
    CancelPoll,
    DeadlinePost,
    DeadlinePoll,
    Shutdown,
    CrashPost,
    Restart,
    Removed,
    Elapsed,
    Rollback,
    CrashSuccess,
    FailPostSave,
    FailPollSave,
    FailFallback,
    FailRead,
}

// stratify the rare faults so even a small sweep covers every recovery boundary
const CASES: &[Case] = &[
    Case::Immediate,
    Case::Delayed,
    Case::Post(Fault::Connection),
    Case::Post(Fault::Timeout),
    Case::Post(Fault::BadGateway),
    Case::Post(Fault::Garbled),
    Case::LostPostReply,
    Case::DirectoryUnavailable,
    Case::Poll(Fault::BadGateway),
    Case::Poll(Fault::Timeout),
    Case::Poll(Fault::Garbled),
    Case::Receiver(Reply::Reject),
    Case::Receiver(Reply::Unknown),
    Case::Receiver(Reply::Invalid),
    Case::Expired,
    Case::Gone,
    Case::Silent,
    Case::Offline,
    Case::CancelPost,
    Case::CancelPoll,
    Case::DeadlinePost,
    Case::DeadlinePoll,
    Case::Shutdown,
    Case::CrashPost,
    Case::Restart,
    Case::Removed,
    Case::Elapsed,
    Case::Rollback,
    Case::CrashSuccess,
    Case::FailPostSave,
    Case::FailPollSave,
    Case::FailFallback,
    Case::FailRead,
    Case::InvalidEnvelope,
];

#[derive(Debug, PartialEq)]
struct Outcome {
    kind: Kind,
    txid: Txid,
    posts: Vec<Url>,
    polls: Vec<Url>,
    elapsed: Duration,
}

struct Simulation {
    pool: LocalPool,
    actor: Option<Addr<PayjoinActor>>,
    clock: Arc<Clock>,
    start: Instant,
    deadline: Instant,
    directory: Directory,
    relays: Vec<Url>,
    adopted: Option<Url>,
    posts: Vec<Url>,
    polls: Vec<Url>,
    requests: flume::Receiver<Pending>,
    deliveries: flume::Receiver<Delivery>,
    db: WalletDataDb,
    faults: Arc<FlakyStore>,
    log: PayjoinSessionPersister,
    id: PayjoinSessionId,
    original: Transaction,
    committed: Option<PayjoinSenderSession>,
}

fn config(relays: &[Url]) -> PayjoinConfig {
    let listed = OhttpRelays::new(relays.iter().cloned()).unwrap().in_listed_order();
    PayjoinConfig::new(listed, TIMEOUT)
}

impl Simulation {
    fn start(db: WalletDataDb, seed: u64, expired: bool, rng: &mut SmallRng) -> Self {
        let mut relays =
            ["a", "b", "c"].map(|name| Url::parse(&format!("https://{name}.test")).unwrap());
        relays.shuffle(rng);
        let clock = Arc::new(Clock::new());
        let start = clock.now();
        let created = clock.unix_now_secs();
        let directory = Directory::new(expired);
        let psbt = peer::original(seed);
        let original = psbt.clone().extract_tx().unwrap();
        let id = PayjoinSessionId::generate();
        let faults = FlakyStore::new(db.clone());
        let log = persister_with_store(faults.clone());
        log.create_session(id.clone(), &original, created).unwrap();
        let sender = build_sender(
            psbt,
            &original,
            directory.endpoint(),
            None,
            Network::Signet,
            &log,
            |_| false,
        )
        .unwrap();
        let (io, requests, deliveries) = connect(clock.clone(), id.clone(), original.clone());
        let deadline = PayjoinDeadline::with_clock(Some(created), TIMEOUT, clock.as_ref());
        let actor = PayjoinActor::new(
            io,
            log.clone(),
            config(&relays),
            id.clone(),
            deadline,
            sender,
            original.clone(),
        );
        let pool = LocalPool::new();
        let actor = Addr::new(&pool.spawner(), actor).unwrap();

        let mut sim = Self {
            pool,
            actor: Some(actor),
            clock,
            start,
            deadline: start + TIMEOUT,
            directory,
            relays: relays.to_vec(),
            adopted: None,
            posts: vec![],
            polls: vec![],
            requests,
            deliveries,
            db,
            faults,
            log,
            id,
            original,
            committed: None,
        };
        sim.step();
        sim
    }

    fn record(&self) -> PayjoinSenderSession {
        self.db.get_payjoin_sender_session().unwrap().unwrap()
    }

    // every externally visible effect suspends the actor, including a long poll and its retry
    fn step(&mut self) {
        self.pool.run_until_stalled();
        let record = self.record();
        assert_eq!(record.session_id, self.id);
        assert_eq!(record.ohttp_relay, self.adopted, "incorrect relay adoption");
        assert!(self.clock.now() <= self.deadline, "simulated time limit");
        assert!(self.deliveries.len() <= 1, "duplicate wallet dispatch");
        assert!(self.requests.len() <= 1, "concurrent sender requests");

        if let Some(committed) = &self.committed {
            assert_eq!(record, *committed, "terminal commitment changed");
        } else if record.pending_action.is_some() {
            self.committed = Some(record);
        }

        if self.committed.is_some() {
            assert!(self.requests.is_empty(), "request after commitment");
        }
    }

    fn advance(&mut self, seconds: u64) {
        self.clock.advance(seconds);
        self.step();
    }

    fn deadline(&mut self) {
        let remaining = (self.deadline - self.clock.now()).as_secs();
        self.advance(remaining);
    }

    fn take(&mut self) -> Pending {
        let pending = self.requests.try_recv().expect("sender stalled before expected request");
        let relay = pending.relay();
        match &self.adopted {
            None => {
                assert_eq!(pending.timeout, Duration::from_secs(30));
                assert_eq!(relay, self.relays[self.posts.len()], "unexpected POST retry");
                self.posts.push(relay);
            }

            Some(saved) => {
                assert_eq!(&relay, saved, "poll left the adopted relay");
                assert_eq!(pending.timeout, Duration::from_secs(35), "re-POST after adoption");
                self.polls.push(relay);
            }
        }

        pending
    }

    fn answer(&mut self, status: Option<u16>) {
        let pending = self.take();
        let method = if self.adopted.is_some() { b"GET".as_slice() } else { b"POST" };
        let bytes = self.directory.answer(pending.request, method, status);
        pending.respond.send(Ok(bytes)).unwrap();
        self.step();
    }

    fn accept(&mut self) {
        let pending = self.take();
        self.adopted = Some(pending.relay());
        let bytes = self.directory.answer(pending.request, b"POST", None);
        pending.respond.send(Ok(bytes)).unwrap();
        self.step();
        assert!(matches!(
            replay_event_log(&self.log).unwrap().0,
            SendSession::PollingForProposal(_)
        ));
    }

    fn fail(&mut self, fault: Fault) {
        let pending = self.take();
        let response = match fault {
            Fault::Timeout => {
                self.advance(pending.timeout.as_secs());
                Err(eyre::eyre!("request timed out"))
            }

            Fault::Connection => Err(eyre::eyre!("connection refused")),
            Fault::BadGateway => Err(eyre::eyre!("relay returned status 502")),
            Fault::Garbled => Ok(b"broken OHTTP".to_vec()),
        };

        pending.respond.send(response).unwrap();
        self.step();
    }

    fn retry(&mut self) {
        self.advance(1);
        assert!(self.requests.is_empty(), "poll retried before two seconds");
        self.advance(1);
        assert_eq!(self.requests.len(), 1, "poll retry did not start");
    }

    fn shutdown(&mut self) -> TerminalTransaction {
        let (authority, _guard) = begin_simulated_deletion(self.db.id.clone());
        let actor = self.actor.as_ref().expect("shutdown needs a live actor");
        let result = call!(actor.cancel_and_fallback_for_terminal_shutdown(authority));
        self.step();
        result.now_or_never().expect("shutdown stalled").unwrap().unwrap().unwrap()
    }

    fn cancel(&mut self) {
        let actor = self.actor.as_ref().expect("cancellation needs a live actor");
        send!(actor.cancel_negotiation());
        self.step();
    }

    fn crash(&mut self) -> SessionResumption {
        assert!(self.requests.is_empty(), "unexpected request before restart");
        assert!(self.deliveries.is_empty(), "unexpected wallet message before restart");

        // discarding the entire executor kills even requests whose replies are outstanding
        self.pool = LocalPool::new();
        self.actor = None;
        self.log = self.log.fresh();
        let (io, requests, deliveries) =
            connect(self.clock.clone(), self.id.clone(), self.original.clone());
        self.requests = requests;
        self.deliveries = deliveries;
        let action = resume_session(&self.log, io, &config(&self.relays));
        self.step();
        action
    }

    fn expect_recovered_fallback(&mut self) {
        let SessionResumption::BroadcastFallback { session_id, fallback_tx } = self.crash() else {
            panic!("restart must select fallback without another request");
        };

        assert_eq!(session_id, self.id);
        assert_eq!(fallback_tx, self.original);
        self.log.set_pending_fallback().unwrap();
        self.step();
    }

    fn restart_poll(&mut self, case: Case) {
        let _lost = self.take();
        self.advance(11);

        if matches!(case, Case::Rollback) {
            self.clock.skew(-3600);
            self.deadline = self.clock.now() + TIMEOUT;
        }

        let SessionResumption::Resume(actor) = self.crash() else {
            panic!("live poll was not resumed");
        };

        assert_eq!(actor.deadline().instant(), self.deadline);
        self.actor = Some(Addr::new(&self.pool.spawner(), *actor).unwrap());
        self.step();
    }

    fn deliver(&mut self, expected: Kind, case: Case) {
        match self.deliveries.try_recv().expect("no terminal wallet message") {
            Delivery::Sign(proposal) => {
                assert_eq!(expected, Kind::Proposal);
                assert!(self.committed.is_none());
                let proposal = if matches!(case, Case::CrashSuccess) {
                    let SessionResumption::SignRecoveredProposal {
                        session_id,
                        proposal_psbt,
                        fallback_tx,
                    } = self.crash()
                    else {
                        panic!("closed success must recover the proposal for signing");
                    };
                    assert_eq!(session_id, self.id);
                    assert_eq!(fallback_tx, self.original);
                    assert_eq!(&proposal_psbt, proposal.as_ref());
                    proposal_psbt
                } else {
                    *proposal
                };

                let tx = peer::sign(proposal, &self.original);
                self.log.set_pending_proposal(&tx).unwrap();
                self.step();
                assert_eq!(self.terminal().tx, tx);
            }

            Delivery::Fallback => {
                assert_eq!(expected, Kind::Fallback);
                assert_eq!(self.terminal().tx, self.original, "dispatch before fallback commit");
            }

            Delivery::Unsaved(reason) => {
                assert!(matches!(case, Case::FailFallback));
                assert!(matches!(reason, FallbackReason::Cancelled));
                assert!(self.committed.is_none());
                self.log.retry_fallback(&self.id).unwrap();
                self.step();
            }
        }
    }

    fn terminal(&self) -> TerminalTransaction {
        TerminalTransaction::committed(self.record()).expect("missing terminal commitment")
    }

    fn finish(mut self, expected: Kind) -> Outcome {
        let terminal = self.terminal();
        assert_eq!(terminal.kind, expected);
        assert_eq!(terminal.session_id, self.id);
        let elapsed = self.clock.now() - self.start;

        if expected == Kind::Fallback {
            assert_eq!(terminal.tx, self.original);
        } else {
            assert!(
                self.log.set_pending_fallback().is_err(),
                "fallback overwrote committed proposal"
            );
            self.step();
        }

        if self.actor.is_some() {
            self.cancel();
            self.deadline();
            let shutdown = self.shutdown();
            assert_eq!(shutdown.kind, expected);
            assert_eq!(shutdown.tx, terminal.tx);
        }

        assert!(self.deliveries.is_empty(), "second terminal wallet dispatch");
        assert!(self.requests.is_empty());
        match self.crash() {
            SessionResumption::BroadcastStoredProposal { session_id, proposal_tx } => {
                assert_eq!(expected, Kind::Proposal);
                assert_eq!(session_id, self.id);
                assert_eq!(proposal_tx, terminal.tx);
            }

            SessionResumption::BroadcastFallback { session_id, fallback_tx } => {
                assert_eq!(expected, Kind::Fallback);
                assert_eq!(session_id, self.id);
                assert_eq!(fallback_tx, self.original);
            }

            _ => panic!("restart lost the terminal payment"),
        }

        self.log.delete_session().unwrap();
        Outcome {
            kind: expected,
            txid: terminal.tx.compute_txid(),
            posts: self.posts,
            polls: self.polls,
            elapsed,
        }
    }
}

fn run(db: &WalletDataDb, seed: u64, case: Case) -> Outcome {
    let mut rng = SmallRng::seed_from_u64(seed);
    let mut sim = Simulation::start(db.clone(), seed, matches!(case, Case::Expired), &mut rng);
    let receiver_index = rng.random_range(0..2);

    match case {
        Case::Expired => {
            assert!(sim.requests.is_empty());
            sim.deliver(Kind::Fallback, case);
            return sim.finish(Kind::Fallback);
        }

        Case::CrashPost => {
            let pending = sim.take();
            sim.directory.answer(pending.request, b"POST", None);
            assert!(matches!(replay_event_log(&sim.log).unwrap().0, SendSession::WithReplyKey(_)));
            sim.expect_recovered_fallback();
            assert!(pending.respond.is_canceled());
            return sim.finish(Kind::Fallback);
        }

        Case::CancelPost | Case::DeadlinePost => {
            let pending = sim.take();
            let bytes = sim.directory.answer(pending.request, b"POST", None);
            if matches!(case, Case::CancelPost) {
                sim.cancel();
            } else {
                sim.deadline();
            }

            sim.deliver(Kind::Fallback, case);
            pending.respond.send(Ok(bytes)).unwrap();
            sim.step();
            return sim.finish(Kind::Fallback);
        }

        Case::DirectoryUnavailable | Case::FailPostSave | Case::InvalidEnvelope => {
            match case {
                Case::DirectoryUnavailable => sim.answer(Some(503)),
                Case::FailPostSave => {
                    sim.faults.fail_next_write();
                    sim.answer(None);
                    assert_eq!(sim.record().events.len(), 1);
                }

                _ => {
                    let pending = sim.take();
                    pending.respond.send(Ok(vec![0; ENCAPSULATED_MESSAGE_BYTES])).unwrap();
                    sim.step();
                }
            }

            assert_eq!(sim.posts.len(), 1);
            sim.deliver(Kind::Fallback, case);
            return sim.finish(Kind::Fallback);
        }

        Case::LostPostReply => {
            let pending = sim.take();
            sim.directory.answer(pending.request, b"POST", None);
            let error = eyre::eyre!("relay dropped the accepted POST reply");
            pending.respond.send(Err(error)).unwrap();
            sim.step();
        }

        Case::Post(fault) => sim.fail(fault),
        Case::Restart | Case::Rollback | Case::Removed => sim.fail(Fault::Garbled),
        Case::Immediate => {}
        _ => {
            for _ in 0..rng.random_range(0..=2) {
                sim.fail(if rng.random_bool(0.5) { Fault::Connection } else { Fault::BadGateway });
            }
        }
    }

    sim.accept();
    match case {
        Case::Restart | Case::Rollback => sim.restart_poll(case),
        Case::Removed | Case::Elapsed | Case::FailRead => {
            let _held = sim.take();
            match case {
                Case::Removed => sim.relays.retain(|relay| Some(relay) != sim.adopted.as_ref()),
                Case::Elapsed => sim.clock.skew(3600),
                _ => {
                    sim.log = persister_with_store(FlakyStore::failing_read_once(sim.db.clone()));
                    assert!(matches!(sim.crash(), SessionResumption::Unresolved));
                    assert!(sim.committed.is_none());
                    sim.clock.skew(3600);
                }
            }

            sim.expect_recovered_fallback();
            return sim.finish(Kind::Fallback);
        }

        Case::Poll(fault) => {
            sim.fail(fault);
            sim.retry();
        }

        Case::Offline => {
            for _ in 0..3 {
                sim.fail(Fault::BadGateway);
                sim.retry();
            }
            sim.fail(Fault::Connection);
            sim.deadline();
            sim.deliver(Kind::Fallback, case);
            return sim.finish(Kind::Fallback);
        }

        Case::Gone => {
            sim.answer(None);
            sim.answer(Some(410));
            sim.deliver(Kind::Fallback, case);
            return sim.finish(Kind::Fallback);
        }

        Case::Silent => {
            for _ in 0..3 {
                sim.advance(25);
                sim.answer(None);
            }
            let _held = sim.take();
            sim.deadline();
            sim.deliver(Kind::Fallback, case);
            return sim.finish(Kind::Fallback);
        }

        Case::Delayed => {
            for _ in 0..rng.random_range(1..=4) {
                sim.advance(rng.random_range(1..=10));
                sim.answer(None);
            }
        }

        _ => {}
    }

    let reply = if let Case::Receiver(reply) = case { reply } else { Reply::Proposal };
    sim.directory.respond(reply, receiver_index);

    match case {
        Case::CancelPoll | Case::DeadlinePoll | Case::Shutdown | Case::FailFallback => {
            let pending = sim.take();
            let bytes = sim.directory.answer(pending.request, b"GET", None);
            match case {
                Case::DeadlinePoll => sim.deadline(),
                Case::Shutdown => {
                    let terminal = sim.shutdown();
                    assert_eq!(terminal.kind, Kind::Fallback);
                    assert_eq!(terminal.tx, sim.original);
                }

                Case::FailFallback => {
                    sim.faults.fail_next_write();
                    sim.cancel();
                }

                _ => sim.cancel(),
            }

            let before = sim.record();
            pending.respond.send(Ok(bytes)).unwrap();
            sim.step();
            assert_eq!(sim.record(), before, "late proposal changed the log");
            if !matches!(case, Case::Shutdown) {
                sim.deliver(Kind::Fallback, case);
            }

            return sim.finish(Kind::Fallback);
        }

        Case::FailPollSave => {
            sim.faults.fail_next_write();
            sim.answer(None);
            assert_eq!(sim.record().events.len(), 2);
            sim.retry();
        }

        _ => {}
    }

    sim.answer(None);
    let expected = if matches!(reply, Reply::Proposal) {
        Kind::Proposal
    } else {
        assert!(matches!(
            replay_event_log(&sim.log).unwrap().0,
            SendSession::Closed(SessionOutcome::Aborted)
        ));
        Kind::Fallback
    };
    sim.deliver(expected, case);
    sim.finish(expected)
}

#[test]
fn seeded_sender() {
    let seeds: Box<dyn Iterator<Item = u64>> = match env::var("PAYJOIN_DST_SEED") {
        Ok(value) => Box::new(std::iter::once(value.parse().expect("numeric PAYJOIN_DST_SEED"))),
        Err(_) => {
            let count = env::var("PAYJOIN_DST_SEEDS")
                .map_or(64, |v| v.parse().expect("numeric PAYJOIN_DST_SEEDS"));
            assert!(count > 0, "at least one seed is required");
            Box::new(0..count)
        }
    };

    let dir = tempfile::tempdir().unwrap();
    let wallets = ["first", "replay"]
        .map(|name| isolated_file(WalletId::preview_new_random(), &dir.path().join(name)));

    for seed in seeds {
        let case = CASES[(seed % CASES.len() as u64) as usize];
        let result = catch_unwind(AssertUnwindSafe(|| {
            let [first, replay] = wallets.each_ref().map(|db| run(db, seed, case));
            assert_eq!(first, replay, "nondeterministic terminal payment or relay trace");
        }));

        if let Err(error) = result {
            eprintln!(
                "seed {seed} ({case:?}): PAYJOIN_DST_SEED={seed} cargo test --offline --locked --lib payjoin_dst -- --nocapture"
            );
            std::panic::resume_unwind(error);
        }
    }
}
