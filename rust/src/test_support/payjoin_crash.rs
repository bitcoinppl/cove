//! Stops a simulated app process right after any durable step of a Payjoin send, so a test can
//! rebuild the wallet from what that step left behind, as a crash and relaunch would (#1004)
//!
//! A run's durable steps are the writes to its Payjoin session store and the broadcasts the fake
//! node accepts. A [`CrashSwitch`] counts them across both, and once the chosen step is done the
//! process is treated as dead: later store writes fail without touching the database, and every
//! later request to the node fails, so the app cannot advance the session after the stop

use std::sync::Arc;

use cove_fake_node::{LoggedRequest, Protocol, RuleHandle, Scripted};
use parking_lot::Mutex;
use tokio::sync::watch;

use crate::{
    database::wallet_data::{
        PayjoinSenderSession, ProposalAccounting, WalletDataDb, WalletDataError,
    },
    manager::wallet_manager::payjoin::{PayjoinSessionStore, TerminalTransaction},
    test_support::fake_node::FakeNode,
    wallet::Wallet,
    wallet_lifecycle::TerminalPayjoinPersistenceAuthority,
};

/// One step of a run that outlives its process
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum DurableStep {
    /// The Payjoin session store committed a write
    StoreWrite,
    /// The node accepted a broadcast, and its answer has not reached the wallet yet
    BroadcastAccepted,
    /// The wallet got the node's answer to a broadcast, and saves the transaction next
    ///
    /// A run stopped here is not over until the wallet has saved the transaction, which shows
    /// through a separate wallet load before the session deletion is refused
    BroadcastAnswered,
}

/// Stops a run right after its `stop_after`th durable step, counting from one
#[derive(Clone)]
pub(crate) struct CrashSwitch(Arc<SwitchState>);

struct SwitchState {
    stop_after: usize,
    steps: Mutex<Vec<DurableStep>>,
    stopped: watch::Sender<bool>,
    refused_writes: watch::Sender<usize>,
}

impl CrashSwitch {
    pub(crate) fn after(stop_after: usize) -> Self {
        Self(Arc::new(SwitchState {
            stop_after,
            steps: Mutex::new(Vec::new()),
            stopped: watch::channel(false).0,
            refused_writes: watch::channel(0).0,
        }))
    }

    /// `db`'s Payjoin session record, whose writes count as steps and fail once stopped
    pub(crate) fn store(&self, db: WalletDataDb) -> Arc<dyn PayjoinSessionStore> {
        Arc::new(CrashingStore { db, switch: self.clone() })
    }

    /// Counts the node's broadcasts as steps, and fails every request once stopped
    ///
    /// The rule matches every request, so drop it with `clear_rules` before the relaunched
    /// wallet uses the node
    pub(crate) fn install_on(&self, node: &FakeNode) -> RuleHandle {
        let switch = self.clone();
        node.on("").script(move |request| switch.node_request(request))
    }

    /// The steps the run took, oldest first
    pub(crate) fn steps(&self) -> Vec<DurableStep> {
        self.0.steps.lock().clone()
    }

    pub(crate) fn has_stopped(&self) -> bool {
        *self.0.stopped.borrow()
    }

    /// Waits until the run has taken its last step before the crash
    pub(crate) async fn until_stopped(&self) {
        let mut stopped = self.0.stopped.subscribe();
        let _ = stopped.wait_for(|stopped| *stopped).await;

        // the wallet saves an answered broadcast after the node's answer arrives, so the
        // process lives on until the write that follows that save
        if self.steps().last() == Some(&DurableStep::BroadcastAnswered) {
            let mut refused_writes = self.0.refused_writes.subscribe();
            let _ = refused_writes.wait_for(|refused| *refused > 0).await;
        }
    }

    /// Records `step`, stopping the process when it is the last one
    fn take_step(&self, steps: &mut Vec<DurableStep>, step: DurableStep) {
        steps.push(step);
        if steps.len() == self.0.stop_after {
            self.0.stopped.send_replace(true);
        }
    }

    fn node_request(&self, request: &LoggedRequest) -> Scripted {
        let mut steps = self.0.steps.lock();
        if self.has_stopped() {
            return Scripted::Fail { status: 503, message: "the app process stopped".into() };
        }

        // only a broadcast POST has the bare `/tx` path, a lookup adds the txid
        if request.protocol != Protocol::Esplora || request.name != "/tx" {
            return Scripted::Serve;
        }

        self.take_step(&mut steps, DurableStep::BroadcastAccepted);
        if self.has_stopped() {
            return Scripted::ServeThenDisconnect;
        }

        self.take_step(&mut steps, DurableStep::BroadcastAnswered);
        Scripted::Serve
    }

    fn write(
        &self,
        write: impl FnOnce() -> Result<(), WalletDataError>,
    ) -> Result<(), WalletDataError> {
        let mut steps = self.0.steps.lock();
        if self.has_stopped() {
            self.0.refused_writes.send_modify(|refused| *refused += 1);
            return Err(WalletDataError::Save("the app process stopped".into()));
        }

        write()?;
        self.take_step(&mut steps, DurableStep::StoreWrite);
        Ok(())
    }
}

/// A wallet's Payjoin session record whose writes are steps of a [`CrashSwitch`]
#[derive(Debug)]
struct CrashingStore {
    db: WalletDataDb,
    switch: CrashSwitch,
}

impl std::fmt::Debug for CrashSwitch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CrashSwitch").field("stop_after", &self.0.stop_after).finish()
    }
}

impl PayjoinSessionStore for CrashingStore {
    fn input_history(&self) -> &WalletDataDb {
        &self.db
    }

    fn session(&self) -> Result<Option<PayjoinSenderSession>, WalletDataError> {
        PayjoinSessionStore::session(&self.db)
    }

    fn save(&self, session: PayjoinSenderSession) -> Result<(), WalletDataError> {
        self.switch.write(|| PayjoinSessionStore::save(&self.db, session))
    }

    fn save_terminal_fallback(
        &self,
        session: PayjoinSenderSession,
        authority: &TerminalPayjoinPersistenceAuthority,
    ) -> Result<(), WalletDataError> {
        self.switch
            .write(|| PayjoinSessionStore::save_terminal_fallback(&self.db, session, authority))
    }

    fn save_amounts(
        &self,
        txid: bitcoin::Txid,
        amounts: ProposalAccounting,
    ) -> Result<(), WalletDataError> {
        self.db.save_payjoin_amounts(txid, amounts)
    }

    fn delete(&self) -> Result<(), WalletDataError> {
        // read from a separate connection before even a refused delete can run
        let session = self.session()?.expect("the first process still owns its session");
        let terminal = TerminalTransaction::committed(session).expect("a saved payment marker");
        let wallet = Wallet::load_for_test(self.db.id.clone()).expect("the wallet loads");
        let txid = terminal.tx.compute_txid();
        assert!(wallet.bdk.get_tx(txid).is_some(), "disk missing {txid} before session deletion");

        self.switch.write(|| PayjoinSessionStore::delete(&self.db))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum StoreFault {
    Read,
    Write,
    Delete,
}

/// Fail one read or write without touching the stored payment
#[derive(Debug)]
pub(crate) struct FlakyStore {
    db: WalletDataDb,
    fault: Mutex<Option<StoreFault>>,
}

impl FlakyStore {
    pub(crate) fn new(db: WalletDataDb) -> Arc<Self> {
        Arc::new(Self { db, fault: Mutex::new(None) })
    }

    pub(crate) fn fail_next_write(&self) {
        assert!(self.fault.lock().replace(StoreFault::Write).is_none());
    }

    pub(crate) fn failing_delete_once(db: WalletDataDb) -> Arc<Self> {
        Arc::new(Self { db, fault: Mutex::new(Some(StoreFault::Delete)) })
    }

    pub(crate) fn failing_read_once(db: WalletDataDb) -> Arc<Self> {
        Arc::new(Self { db, fault: Mutex::new(Some(StoreFault::Read)) })
    }

    pub(crate) fn failing_once(db: WalletDataDb) -> Arc<Self> {
        Arc::new(Self { db, fault: Mutex::new(Some(StoreFault::Write)) })
    }

    fn write(
        &self,
        write: impl FnOnce() -> Result<(), WalletDataError>,
    ) -> Result<(), WalletDataError> {
        if self.fault.lock().take_if(|fault| *fault == StoreFault::Write).is_some() {
            return Err(WalletDataError::Save("the store failed this write once".into()));
        }

        write()
    }
}

impl PayjoinSessionStore for FlakyStore {
    fn input_history(&self) -> &WalletDataDb {
        &self.db
    }

    fn session(&self) -> Result<Option<PayjoinSenderSession>, WalletDataError> {
        if self.fault.lock().take_if(|fault| *fault == StoreFault::Read).is_some() {
            return Err(WalletDataError::Read("the store failed this read once".into()));
        }

        PayjoinSessionStore::session(&self.db)
    }

    fn save(&self, session: PayjoinSenderSession) -> Result<(), WalletDataError> {
        self.write(|| PayjoinSessionStore::save(&self.db, session))
    }

    fn save_terminal_fallback(
        &self,
        session: PayjoinSenderSession,
        authority: &TerminalPayjoinPersistenceAuthority,
    ) -> Result<(), WalletDataError> {
        self.write(|| PayjoinSessionStore::save_terminal_fallback(&self.db, session, authority))
    }

    fn save_amounts(
        &self,
        txid: bitcoin::Txid,
        amounts: ProposalAccounting,
    ) -> Result<(), WalletDataError> {
        self.write(|| self.db.save_payjoin_amounts(txid, amounts))
    }

    fn delete(&self) -> Result<(), WalletDataError> {
        if self.fault.lock().take_if(|fault| *fault == StoreFault::Delete).is_some() {
            return Err(WalletDataError::Save("the store refused deletion".into()));
        }

        self.write(|| PayjoinSessionStore::delete(&self.db))
    }
}

#[derive(Debug)]
pub(crate) struct HoldAfterMarker(
    pub WalletDataDb,
    pub std::sync::mpsc::Sender<crate::wallet_lifecycle::test_support::TerminalPreparation>,
);

impl PayjoinSessionStore for HoldAfterMarker {
    fn input_history(&self) -> &WalletDataDb {
        &self.0
    }

    fn session(&self) -> Result<Option<PayjoinSenderSession>, WalletDataError> {
        PayjoinSessionStore::session(&self.0)
    }

    fn save(&self, session: PayjoinSenderSession) -> Result<(), WalletDataError> {
        let marker = matches!(
            session.pending_action,
            Some(crate::database::wallet_data::PendingAction::BroadcastFallback)
        );
        PayjoinSessionStore::save(&self.0, session)?;
        if marker {
            let (_, permit) =
                crate::wallet_lifecycle::test_support::begin_wallet_deletion(self.0.id.clone());
            assert!(self.1.send(permit).is_ok());
        }
        Ok(())
    }

    fn save_terminal_fallback(
        &self,
        session: PayjoinSenderSession,
        authority: &TerminalPayjoinPersistenceAuthority,
    ) -> Result<(), WalletDataError> {
        PayjoinSessionStore::save_terminal_fallback(&self.0, session, authority)
    }

    fn save_amounts(
        &self,
        txid: bitcoin::Txid,
        amounts: ProposalAccounting,
    ) -> Result<(), WalletDataError> {
        self.0.save_payjoin_amounts(txid, amounts)
    }

    fn delete(&self) -> Result<(), WalletDataError> {
        PayjoinSessionStore::delete(&self.0)
    }
}
