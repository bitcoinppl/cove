#![allow(dead_code)]

use act_zero::*;
use act_zero_ext::into_actor_result;
use bdk_wallet::chain::bitcoin::Psbt;
use bitcoin::{
    Amount, FeeRate as BdkFeeRate, Script, Transaction as BdkTransaction, consensus, params::Params,
};
use cove_util::result_ext::ResultExt as _;
use eyre::Result;
use payjoin::{
    PjParam,
    persist::{InMemoryPersister, OptionalTransitionOutcome, SessionPersister},
    send::{
        ResponseError,
        v2::{
            CreateRequestError, PollingForProposal, SendSession, Sender as V2Sender, SenderBuilder,
            SessionEvent as PayjoinSessionEvent, SessionOutcome, WithReplyKey, replay_event_log,
        },
    },
    uri::v2::PjParam as V2PjParam,
};
use redb::TableDefinition;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};
use url::Url;

use crate::database::key::OutPointKey;
use crate::{
    database::wallet_data::{
        PayjoinSenderSession, PendingAction, ProposalAccounting, WalletDataDb, WalletDataError,
    },
    wallet_lifecycle::TerminalPayjoinPersistenceAuthority,
};

use super::actor::WalletActor;

mod config;
mod fee_contribution;
pub(crate) mod io;
mod status;
#[cfg(debug_assertions)]
mod ui_test_relay;

pub(crate) use config::PayjoinConfig;
pub use fee_contribution::{PayjoinFeeContribution, PayjoinFeeHelp};
use io::{PayjoinClock, PayjoinIo, PayjoinTransport, TransportFactory};
pub(crate) use status::{PayjoinDeadline, unix_now_secs};
pub use status::{
    PayjoinFeePaid, PayjoinIntent, PayjoinSessionId, PayjoinStatus, PayjoinTransactionKind,
};

#[cfg(test)]
pub(crate) use config::OhttpRelays;

const INPUTS_OFFERED_TABLE: TableDefinition<OutPointKey, u64> =
    TableDefinition::new("payjoin_inputs_offered");

/// Where a wallet keeps its one Payjoin sender session record
///
/// The app keeps it in the wallet's data database. The seam exists so tests can wrap that
/// database and stop a run right after any write, as a crash would
pub(crate) trait PayjoinSessionStore: std::fmt::Debug + Send + Sync {
    /// Shares the wallet’s durable input history across session replacements
    fn input_history(&self) -> &WalletDataDb;

    fn session(&self) -> Result<Option<PayjoinSenderSession>, WalletDataError>;

    fn save(&self, session: PayjoinSenderSession) -> Result<(), WalletDataError>;

    /// Saves the fallback marker under the wallet shutdown capability
    fn save_terminal_fallback(
        &self,
        session: PayjoinSenderSession,
        authority: &TerminalPayjoinPersistenceAuthority,
    ) -> Result<(), WalletDataError>;

    fn save_amounts(
        &self,
        txid: bitcoin::Txid,
        amounts: ProposalAccounting,
    ) -> Result<(), WalletDataError>;

    fn delete(&self) -> Result<(), WalletDataError>;
}

impl PayjoinSessionStore for WalletDataDb {
    fn input_history(&self) -> &WalletDataDb {
        self
    }

    fn session(&self) -> Result<Option<PayjoinSenderSession>, WalletDataError> {
        self.get_payjoin_sender_session()
    }

    fn save(&self, session: PayjoinSenderSession) -> Result<(), WalletDataError> {
        self.set_payjoin_sender_session(session)
    }

    fn save_terminal_fallback(
        &self,
        session: PayjoinSenderSession,
        authority: &TerminalPayjoinPersistenceAuthority,
    ) -> Result<(), WalletDataError> {
        self.set_terminal_payjoin_fallback(session, authority)
    }

    fn save_amounts(
        &self,
        txid: bitcoin::Txid,
        amounts: ProposalAccounting,
    ) -> Result<(), WalletDataError> {
        self.save_payjoin_amounts(txid, amounts)
    }

    fn delete(&self) -> Result<(), WalletDataError> {
        self.delete_payjoin_sender_session()
    }
}

/// Persists payjoin session events to the wallet's database so sessions survive app restarts.
///
/// The wallet actor owns one persister and every reader and writer of the session record goes
/// through it or a clone of it, so `events` serialises every check-then-write on the record,
/// including those of the `PayjoinActor`'s poll tasks
#[derive(Debug, Clone)]
pub(crate) struct PayjoinSessionPersister {
    store: Arc<dyn PayjoinSessionStore>,
    events: Arc<Mutex<EventLog>>,
}

#[derive(Debug)]
enum EventLog {
    Open,
    Closed,
}

/// A saved payment takes precedence over a new payment
#[derive(Debug, thiserror::Error)]
pub(crate) enum CreateSessionError {
    #[error("a payjoin session already exists")]
    Occupied,

    #[error(transparent)]
    Read(#[from] WalletDataError),

    #[error(transparent)]
    Write(WalletDataError),
}

#[derive(Debug)]
pub(crate) struct TerminalTransaction {
    pub(crate) session_id: PayjoinSessionId,
    pub(crate) kind: PayjoinTransactionKind,
    pub(crate) tx: BdkTransaction,
}

/// Why a negotiation stopped before receiving a proposal
#[derive(Debug, Clone, Copy)]
pub(crate) enum FallbackReason {
    Automatic,
    Cancelled,
}

impl PayjoinSessionPersister {
    pub(crate) fn new(db: WalletDataDb) -> Self {
        Self::with_store(Arc::new(db))
    }

    fn with_store(store: Arc<dyn PayjoinSessionStore>) -> Self {
        Self { store, events: Arc::new(Mutex::new(EventLog::Open)) }
    }

    /// Give a new negotiation its own event log so a cancelled poll stays closed
    pub(crate) fn fresh(&self) -> Self {
        Self::with_store(self.store.clone())
    }

    /// The stored session record, if one exists
    pub(crate) fn session(&self) -> Result<Option<PayjoinSenderSession>, WalletDataError> {
        self.store.session()
    }

    /// Save the replayed Original before resuming work that can commit it
    fn restore_original(
        &self,
        mut record: PayjoinSenderSession,
        original: &BdkTransaction,
        decision: &ReplayDecision,
    ) -> Result<(), WalletDataError> {
        let mut events = self
            .events
            .lock()
            .map_err(|_| WalletDataError::Save("session lock poisoned".to_string()))?;

        if record.pending_action.is_some() || self.session()?.as_ref() != Some(&record) {
            return Err(WalletDataError::Save("payjoin session changed during replay".into()));
        }

        record.fallback_tx = consensus::serialize(original).into();
        if matches!(decision, ReplayDecision::Fallback) {
            record.pending_action = Some(PendingAction::BroadcastFallback);
        }

        self.store.save(record)?;

        if matches!(decision, ReplayDecision::Fallback) {
            *events = EventLog::Closed;
        }

        Ok(())
    }

    /// A shutdown cannot commit bytes that differ from the signed Original in the log
    fn payment_for_commit(
        &self,
        record: &PayjoinSenderSession,
    ) -> Result<StoredPayment, WalletDataError> {
        let payment = StoredPayment::try_from(record)
            .map_err_prefix("unreadable payjoin transaction", WalletDataError::Read)?;

        if let StoredPayment::Uncommitted(stored) = &payment
            && let Some(original) = ReplayedOriginal::load(record)
            && original.transaction != *stored
        {
            return Err(WalletDataError::Read(
                "payjoin Original differs from its event log".into(),
            ));
        }

        Ok(payment)
    }

    pub(crate) fn save_amounts(
        &self,
        txid: bitcoin::Txid,
        amounts: ProposalAccounting,
    ) -> Result<(), WalletDataError> {
        self.store.save_amounts(txid, amounts)
    }

    /// Delete the record only after the wallet has saved the settlement
    pub(crate) fn delete_session(&self) -> Result<(), WalletDataError> {
        let mut events = self
            .events
            .lock()
            .map_err(|_| WalletDataError::Save("session lock poisoned".to_string()))?;

        self.store.delete()?;
        *events = EventLog::Closed;
        Ok(())
    }

    /// Return the exact committed terminal transaction for destructive shutdown
    ///
    /// If the session has no terminal commitment, this selects and persists the
    /// fallback under the quiescence capability. An existing proposal commitment
    /// is returned unchanged and can never be replaced by the fallback
    pub(crate) fn terminal_transaction_for_shutdown(
        &self,
        authority: &TerminalPayjoinPersistenceAuthority,
    ) -> Result<Option<TerminalTransaction>, WalletDataError> {
        let _guard = self
            .events
            .lock()
            .map_err(|_| WalletDataError::Save("session lock poisoned".to_string()))?;

        let Some(mut session) = self.store.session()? else {
            return Ok(None);
        };

        // explicit deletion must not publish a guess or depend on repairing lost evidence
        if DamagedOriginal::from_record(&session).is_some() {
            warn!("no safe payjoin Original to broadcast during wallet deletion");
            return Ok(None);
        }

        let payment = self.payment_for_commit(&session)?;

        match payment {
            StoredPayment::Committed(terminal) => Ok(Some(terminal)),

            StoredPayment::Uncommitted(tx) => {
                let session_id = session.session_id.clone();
                session.pending_action = Some(PendingAction::BroadcastFallback);
                self.store.save_terminal_fallback(session, authority)?;

                Ok(Some(TerminalTransaction {
                    session_id,
                    kind: PayjoinTransactionKind::Fallback,
                    tx,
                }))
            }
        }
    }

    /// Stop event writes and commit the fallback unless a proposal already owns the session
    pub(crate) fn set_pending_fallback(&self) -> Result<(), WalletDataError> {
        self.commit_pending_fallback(None)
    }

    /// Retry a failed save only for the original session
    pub(crate) fn retry_fallback(
        &self,
        session_id: &PayjoinSessionId,
    ) -> Result<(), WalletDataError> {
        self.commit_pending_fallback(Some(session_id))
    }

    fn commit_pending_fallback(
        &self,
        expected: Option<&PayjoinSessionId>,
    ) -> Result<(), WalletDataError> {
        let mut events = self
            .events
            .lock()
            .map_err(|_| WalletDataError::Save("session lock poisoned".to_string()))?;

        // an in-flight poll shares this log and can finish after a failed fallback write
        *events = EventLog::Closed;

        let mut session = self
            .store
            .session()?
            .ok_or_else(|| WalletDataError::Save("no payjoin session record".to_string()))?;

        if expected.is_some_and(|id| id != &session.session_id) {
            return Err(WalletDataError::Save("payjoin session changed before retry".to_string()));
        }

        match self.payment_for_commit(&session)? {
            StoredPayment::Uncommitted(_) => {}

            StoredPayment::Committed(TerminalTransaction {
                kind: PayjoinTransactionKind::Fallback,
                ..
            }) => return Ok(()),

            StoredPayment::Committed(TerminalTransaction {
                kind: PayjoinTransactionKind::Proposal,
                ..
            }) => {
                return Err(WalletDataError::Save(
                    "cannot overwrite BroadcastProposal commitment with BroadcastFallback"
                        .to_string(),
                ));
            }
        }

        session.pending_action = Some(PendingAction::BroadcastFallback);
        self.store.save(session)
    }

    /// Persists the exact consensus-encoded proposal transaction before broadcasting.
    /// Idempotent when called with the same transaction bytes.
    /// Rejects overwriting with a different transaction or any other pending action.
    pub(crate) fn set_pending_proposal(&self, tx: &BdkTransaction) -> Result<(), WalletDataError> {
        let tx_bytes = consensus::serialize(tx);

        let _guard = self
            .events
            .lock()
            .map_err(|_| WalletDataError::Save("session lock poisoned".to_string()))?;

        let mut session = self
            .store
            .session()?
            .ok_or_else(|| WalletDataError::Save("no payjoin session record".to_string()))?;

        match &session.pending_action {
            None => {}

            Some(PendingAction::BroadcastProposal { transaction })
                if transaction.as_ref() == tx_bytes.as_slice() =>
            {
                return Ok(());
            }

            Some(_) => {
                return Err(WalletDataError::Save(
                    "cannot overwrite existing terminal action with BroadcastProposal".to_string(),
                ));
            }
        }

        session.pending_action =
            Some(PendingAction::BroadcastProposal { transaction: tx_bytes.into() });
        self.store.save(session)
    }

    /// Creates a fresh session record; errors if a session record already exists.
    /// The caller must clear any existing record before creating a new one.
    pub(crate) fn create_session(
        &self,
        session_id: PayjoinSessionId,
        fallback_tx: &BdkTransaction,
        created_at_secs: u64,
    ) -> Result<(), CreateSessionError> {
        if self.store.session()?.is_some() {
            return Err(CreateSessionError::Occupied);
        }

        let session = PayjoinSenderSession {
            session_id,
            events: vec![],
            fallback_tx: consensus::serialize(fallback_tx).into(),
            created_at_secs: Some(created_at_secs),
            pending_action: None,
            ohttp_relay: None,
        };
        self.store.save(session).map_err(CreateSessionError::Write)
    }

    /// Returns Err if any outpoint was already offered in a prior payjoin session
    pub(crate) fn check_no_inputs_seen_before(&self, inputs: &[bitcoin::OutPoint]) -> Result<()> {
        let read_txn = self
            .store
            .input_history()
            .db
            .begin_read()
            .map_err(|e| eyre::eyre!("failed to begin read: {e:?}"))?;

        let table = match read_txn.open_table(INPUTS_OFFERED_TABLE) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(()),
            Err(e) => return Err(eyre::eyre!("failed to open inputs_offered table: {e:?}")),
        };

        for outpoint in inputs {
            let key = OutPointKey::from(outpoint);
            if table
                .get(&key)
                .map_err(|e| eyre::eyre!("failed to read inputs_offered: {e:?}"))?
                .is_some()
            {
                return Err(eyre::eyre!(
                    "input {}:{} was already offered in a prior payjoin session",
                    outpoint.txid,
                    outpoint.vout
                ));
            }
        }

        Ok(())
    }

    /// Records outpoints as offered so they are not reused in future payjoin sessions
    ///
    /// Inputs are never cleaned up, even after fallback or cancellation, because a
    /// malicious receiver has already seen them and could probe again on retry
    pub(crate) fn record_offered_inputs(&self, inputs: &[bitcoin::OutPoint]) -> Result<()> {
        let _persistence = (!self.store.input_history().is_in_memory())
            .then(|| {
                crate::wallet_lifecycle::WalletLifecycleCoordinator::global()
                    .begin_persistence_operation(self.store.input_history().id.clone())
            })
            .transpose()?;

        let now = unix_now_secs();

        let write_txn = self
            .store
            .input_history()
            .db
            .begin_write()
            .map_err(|e| eyre::eyre!("failed to begin write: {e:?}"))?;

        {
            let mut table = write_txn
                .open_table(INPUTS_OFFERED_TABLE)
                .map_err(|e| eyre::eyre!("failed to open inputs_offered table: {e:?}"))?;

            for outpoint in inputs {
                let key = OutPointKey::from(outpoint);
                table
                    .insert(&key, now)
                    .map_err(|e| eyre::eyre!("failed to insert offered input: {e:?}"))?;
            }
        }

        write_txn.commit().map_err(|e| eyre::eyre!("failed to commit offered inputs: {e:?}"))?;

        Ok(())
    }

    /// Saves the accepted POST and its relay together under the event log lock
    fn save_event_with_relay(
        &self,
        event: PayjoinSessionEvent,
        relay: Option<&Url>,
    ) -> Result<(), WalletDataError> {
        let events = self
            .events
            .lock()
            .map_err(|_| WalletDataError::Save("session lock poisoned".to_string()))?;

        if matches!(*events, EventLog::Closed) {
            return Err(WalletDataError::Save("Payjoin negotiation stopped".to_string()));
        }

        let mut session = self
            .store
            .session()?
            .ok_or_else(|| WalletDataError::Save("no payjoin session record".to_string()))?;

        // Reject late events once any terminal intent is committed: an in-flight poll
        // response must not overwrite a BroadcastFallback or BroadcastProposal marker.
        // The shared lock makes this check-then-write atomic with set_pending_fallback
        // and set_pending_proposal within the same actor lifetime.
        if session.pending_action.is_some() {
            return Err(WalletDataError::Save(
                "session has a committed terminal action; rejecting late event".to_string(),
            ));
        }

        if let Some(relay) = relay {
            match &session.ohttp_relay {
                None => session.ohttp_relay = Some(relay.clone()),
                Some(saved) if saved == relay => {}
                Some(_) => {
                    return Err(WalletDataError::Save(
                        "payjoin session already uses a different OHTTP relay".to_string(),
                    ));
                }
            }
        }

        let event_json = serde_json::to_string(&event).map_err_str(WalletDataError::Save)?;
        session.events.push(event_json);

        self.store.save(session)
    }
}

/// The receiver can hold a signed Original before the sender commits a terminal action
enum StoredPayment {
    Uncommitted(BdkTransaction),
    Committed(TerminalTransaction),
}

impl TryFrom<&PayjoinSenderSession> for StoredPayment {
    type Error = consensus::encode::Error;

    fn try_from(session: &PayjoinSenderSession) -> Result<Self, Self::Error> {
        let (kind, bytes) = match &session.pending_action {
            None => {
                return consensus::deserialize(session.fallback_tx.as_ref()).map(Self::Uncommitted);
            }

            Some(PendingAction::BroadcastFallback) => {
                (PayjoinTransactionKind::Fallback, &session.fallback_tx)
            }

            Some(PendingAction::BroadcastProposal { transaction }) => {
                (PayjoinTransactionKind::Proposal, transaction)
            }
        };

        let tx = consensus::deserialize(bytes.as_ref())?;
        Ok(Self::Committed(TerminalTransaction {
            session_id: session.session_id.clone(),
            tx,
            kind,
        }))
    }
}

impl TerminalTransaction {
    /// The payment identified by a saved terminal marker
    pub(crate) fn committed(session: PayjoinSenderSession) -> Option<Self> {
        match StoredPayment::try_from(&session).ok()? {
            StoredPayment::Committed(payment) => Some(payment),
            StoredPayment::Uncommitted(_) => None,
        }
    }
}

impl SessionPersister for PayjoinSessionPersister {
    type InternalStorageError = WalletDataError;
    type SessionEvent = PayjoinSessionEvent;

    fn save_event(&self, event: Self::SessionEvent) -> Result<(), Self::InternalStorageError> {
        self.save_event_with_relay(event, None)
    }

    fn load(
        &self,
    ) -> Result<Box<dyn Iterator<Item = Self::SessionEvent>>, Self::InternalStorageError> {
        let session = self
            .store
            .session()?
            .ok_or_else(|| WalletDataError::Read("no payjoin session record".to_string()))?;

        let events = session
            .events
            .iter()
            .map(|event| serde_json::from_str(event))
            .collect::<Result<Vec<_>, _>>()
            .map_err_str(WalletDataError::Read)?;

        Ok(Box::new(events.into_iter()))
    }

    // the record is cleared by the wallet actor after the terminal broadcast, so a crash
    // between the library closing the session and the broadcast can still be resumed
    fn close(&self) -> Result<(), Self::InternalStorageError> {
        Ok(())
    }
}

/// Persists the POST's outcome through `relay`, the relay that carried it
///
/// The event that records the directory accepting the POST also saves `relay` as the
/// session's relay in the same write, so no restart can find a polling session without the
/// relay its POST went through
struct PostPersister<'a> {
    persister: &'a PayjoinSessionPersister,
    relay: &'a Url,
}

impl SessionPersister for PostPersister<'_> {
    type InternalStorageError = WalletDataError;
    type SessionEvent = PayjoinSessionEvent;

    fn save_event(&self, event: Self::SessionEvent) -> Result<(), Self::InternalStorageError> {
        let relay =
            matches!(event, PayjoinSessionEvent::PostedOriginalPsbt()).then_some(self.relay);
        self.persister.save_event_with_relay(event, relay)
    }

    fn load(
        &self,
    ) -> Result<Box<dyn Iterator<Item = Self::SessionEvent>>, Self::InternalStorageError> {
        self.persister.load()
    }

    fn close(&self) -> Result<(), Self::InternalStorageError> {
        self.persister.close()
    }
}

// send a payjoin HTTP request via reqwest and return the response bytes
async fn http_post(
    client: &reqwest::Client,
    req: payjoin::Request,
    timeout: Duration,
) -> Result<Vec<u8>> {
    // verify the final URL even when polling a relay loaded from a saved session
    #[cfg(debug_assertions)]
    if let Some(relay) = ui_test_relay::TestRelay::configured() {
        assert!(relay.permits(&req.url), "refusing nonlocal Payjoin UI test request");
    }

    let response = client
        .post(&req.url)
        .header("Content-Type", req.content_type)
        .body(req.body)
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| eyre::eyre!("send failed: {e:?}"))?;

    // a redirect is not followed, so it fails the attempt like an error status does
    let status = response.status();
    if !status.is_success() {
        return Err(eyre::eyre!("relay returned status {status}"));
    }

    Ok(response.bytes().await.map_err(|e| eyre::eyre!("body read failed: {e:?}"))?.to_vec())
}

/// Why one relay did not complete a request
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelayFailure {
    /// The request could not be sent or the relay answered with an error status
    Unreachable,
    /// The response was malformed or the poll could not advance
    InvalidResponse,
}

/// Why one relay's attempt at a request ended without a result
enum AttemptError<E> {
    /// The relay failed, and nothing was persisted, so another relay may still complete it
    Relay(RelayFailure, eyre::Report),
    /// The session itself failed, so no other relay can help
    Session(Box<E>),
}

/// Why no relay completed a request
#[derive(Debug)]
enum RelayRoundError<E> {
    /// The receiver's pj expiry has passed, so no relay can carry a request for this session
    SessionExpired,
    /// Every candidate relay failed, the last one as `last_failure`
    AllRelaysFailed { last_failure: RelayFailure, detail: eyre::Report },
    /// The session failed while processing a relay's answer
    Session(Box<E>),
}

// tries each candidate relay in order until one carries the request and its answer passes
// `process_response`, returning that relay with the processed result
async fn send_through_relays<C, T, E>(
    transport: &dyn PayjoinTransport,
    candidates: &[Url],
    timeout: Duration,
    build_request: impl Fn(&str) -> Result<(payjoin::Request, C), CreateRequestError>,
    mut process_response: impl FnMut(&Url, &[u8], C) -> Result<T, AttemptError<E>>,
) -> Result<(Url, T), RelayRoundError<E>> {
    // per-relay failures stay at debug because polls repeat them every tick; callers log
    // the summary returned here
    let mut last_failure = RelayFailure::Unreachable;
    let mut last_err = eyre::eyre!("no OHTTP relays to try");
    for relay in candidates {
        let (req, ctx) = match build_request(relay.as_str()) {
            Ok(pair) => pair,

            // expiry does not depend on the relay, so trying the others cannot help
            Err(e) if e.is_expired() => return Err(RelayRoundError::SessionExpired),

            Err(e) => {
                debug!("payjoin: relay {relay} rejected: {e:?}");
                last_failure = RelayFailure::Unreachable;
                last_err = eyre::eyre!("{e:?}");
                continue;
            }
        };

        let body = match transport.post(req, timeout).await {
            Ok(body) => body,
            Err(e) => {
                debug!("payjoin: relay {relay} request failed: {e:?}");
                last_failure = RelayFailure::Unreachable;
                last_err = e;
                continue;
            }
        };

        match process_response(relay, &body, ctx) {
            Ok(result) => return Ok((relay.clone(), result)),
            Err(AttemptError::Session(e)) => return Err(RelayRoundError::Session(e)),
            Err(AttemptError::Relay(failure, e)) => {
                debug!("payjoin: relay {relay} answer was unusable: {e}");
                last_failure = failure;
                last_err = e;
            }
        }
    }

    Err(RelayRoundError::AllRelaysFailed {
        last_failure,
        detail: eyre::eyre!("{} OHTTP relays failed, last error: {last_err}", candidates.len()),
    })
}

// returns the index of the single external (recipient) output, or Err for batch/self-send PSBTs
//
// ownership comes from the wallet's own scripts, not PSBT output metadata: BDK clears every
// output's bip32_derivation when it finalizes, so a signed PSBT's change looks external
fn recipient_output_index(psbt: &Psbt, is_mine: impl Fn(&Script) -> bool) -> Result<usize> {
    let external: Vec<_> = psbt
        .unsigned_tx
        .output
        .iter()
        .enumerate()
        .filter(|(_, output)| !is_mine(&output.script_pubkey))
        .map(|(i, _)| i)
        .collect();

    match external.as_slice() {
        [idx] => Ok(*idx),
        [] => Err(eyre::eyre!("no recipient output found in PSBT")),
        outputs => Err(eyre::eyre!(
            "payjoin not supported for batch sends ({} external outputs)",
            outputs.len()
        )),
    }
}

/// Builds the v2 sender state machine from a signed PSBT and payjoin endpoint
///
/// `fee_contribution` is what the confirm screen showed the payment offers the receiver, and
/// `is_mine` reports whether an output script belongs to the sending wallet
pub(crate) fn build_sender(
    signed_psbt: Psbt,
    fallback_tx: &BdkTransaction,
    endpoint: String,
    fee_contribution: Option<&PayjoinFeeContribution>,
    network: bitcoin::Network,
    persister: &PayjoinSessionPersister,
    is_mine: impl Fn(&Script) -> bool,
) -> Result<V2Sender<WithReplyKey>> {
    // reject inputs that were already offered to a receiver in a prior session
    let input_outpoints: Vec<bitcoin::OutPoint> =
        signed_psbt.unsigned_tx.input.iter().map(|i| i.previous_output).collect();
    persister.check_no_inputs_seen_before(&input_outpoints)?;

    let pj_param = v2_pj_param(&endpoint)?;

    let idx = recipient_output_index(&signed_psbt, is_mine)?;
    let txout = &signed_psbt.unsigned_tx.output[idx];
    let amount = txout.value;
    let address = bitcoin::Address::from_script(&txout.script_pubkey, Params::from(network))
        .map_err(|e| eyre::eyre!("could not derive address from PSBT output: {e:?}"))?;

    // use the signed tx weight (includes witness bytes) so the fee floor isn't inflated for SegWit
    let fee_rate = signed_psbt
        .fee()
        .ok()
        .and_then(|fee| {
            let wu = fallback_tx.weight().to_wu();
            fee.to_sat()
                .checked_mul(1000)
                .and_then(|sat_per_kwu| sat_per_kwu.checked_div(wu))
                .map(BdkFeeRate::from_sat_per_kwu)
        })
        .unwrap_or(BdkFeeRate::BROADCAST_MIN);

    // the confirm screen showed exactly this offer, so it is passed as is rather than
    // recomputed from the signed transaction. Offering nothing still names a zero amount: with
    // one recipient the receiver already knows which output is the change, and clamping lets a
    // payment without change build with no offer at all
    let (max_fee_contribution, change_index, clamp) = match fee_contribution {
        Some(contribution) => (contribution.max_bdk(), Some(contribution.change_index()), false),
        None => (Amount::ZERO, None, true),
    };

    let send_session = SenderBuilder::from_parts(signed_psbt, &pj_param, &address, Some(amount))
        .always_disable_output_substitution()
        .build_with_additional_fee(max_fee_contribution, change_index, fee_rate, clamp)
        .map_err(|e| eyre::eyre!("failed to build payjoin sender: {e:?}"))?;

    // record after sender construction so a build failure does not burn inputs,
    // but before .save() so a save failure never creates a session with
    // unrecorded inputs; burned inputs on a save failure are harmless
    persister.record_offered_inputs(&input_outpoints)?;

    let sender = send_session
        .save(persister)
        .map_err(|e| eyre::eyre!("failed to persist payjoin session: {e:?}"))?;

    Ok(sender)
}

// parses the receiver's pj endpoint, accepting only BIP77 v2 OHTTP endpoints
fn v2_pj_param(endpoint: &str) -> Result<V2PjParam> {
    let pj_param = PjParam::parse(endpoint)
        .map_err(|e| eyre::eyre!("payjoin endpoint is not a BIP77 v2 endpoint: {e:?}"))?;

    // PjParam is non_exhaustive and only v2 is compiled in, so any other variant is a
    // version this sender cannot pay
    match pj_param {
        PjParam::V2(pj_param) => Ok(pj_param),
        _ => Err(eyre::eyre!("only BIP77 v2 OHTTP payjoin endpoints are supported")),
    }
}

/// An HTTP client on the current route, so the relay and directory see a Tor exit while Tor is on
fn routed_client() -> Result<reqwest::Client, String> {
    let route = crate::tor::current_route().map_err(|error| error.to_string())?;

    #[cfg(debug_assertions)]
    if ui_test_relay::TestRelay::configured().is_some() {
        assert!(!route.is_tor(), "Payjoin UI tests require a direct loopback route");
    }

    // a redirect would disclose the sender's address to another host
    cove_http::new_client_without_redirects(&route).map_err(|error| format!("{error:?}"))
}

// polls the payjoin directory for a receiver proposal; called from begin_poll via send_fut_with
async fn do_poll(
    transport: TransportFactory,
    addr: WeakAddr<PayjoinActor>,
    polling_sender: V2Sender<PollingForProposal>,
    persister: PayjoinSessionPersister,
    relay: Url,
) {
    let client = match transport() {
        Ok(c) => c,
        Err(e) => {
            warn!("payjoin poll: failed to create HTTP client: {e}");
            send!(addr.complete_with_fallback_msg());
            return;
        }
    };

    // polls are long-polling: the directory holds the connection open until a
    // proposal arrives or its own timeout fires, so allow slightly more than
    // the server-side timeout to avoid racing it. Every poll goes through the session's
    // relay alone, even after it fails, since another relay would also learn the sender's IP
    let round = send_through_relays(
        client.as_ref(),
        std::slice::from_ref(&relay),
        Duration::from_secs(35),
        |relay| polling_sender.create_poll_request(relay),
        |_, response, ctx| match polling_sender
            .clone()
            .process_response(response, ctx)
            .save(&persister)
        {
            Ok(outcome) => Ok(outcome),

            // nothing was persisted, so the next poll retries the same polling state
            Err(e) if e.is_transient() => Err(AttemptError::Relay(
                RelayFailure::InvalidResponse,
                eyre::eyre!("transient directory response error"),
            )),

            Err(e) => Err(AttemptError::Session(Box::new(e))),
        },
    )
    .await;

    let error = match round {
        Ok((_, OptionalTransitionOutcome::Progress(proposal_psbt))) => {
            send!(addr.complete_with_success(proposal_psbt));
            return;
        }

        Ok((_, OptionalTransitionOutcome::Stasis(next))) => {
            debug!("payjoin poll: no proposal yet, continuing");
            send!(addr.update_polling_sender(next));
            return;
        }

        Err(RelayRoundError::SessionExpired) => {
            warn!("payjoin poll: receiver's session expired, broadcasting fallback");
            send!(addr.complete_with_fallback_msg());
            return;
        }

        Err(RelayRoundError::AllRelaysFailed { last_failure, detail }) => {
            let failure = match last_failure {
                RelayFailure::Unreachable => PollFailure::RelaysUnreachable,
                RelayFailure::InvalidResponse => PollFailure::InvalidResponse,
            };

            send!(addr.retry_poll_after_failure(failure, detail.to_string()));
            return;
        }

        Err(RelayRoundError::Session(error)) => error,
    };

    // the library has persisted Closed(Aborted), so the session cannot continue
    if error.is_fatal() {
        // receiver-provided data is untrusted: a well-known error's Display can include the
        // receiver's supported_versions list and validation errors can echo bytes of the
        // receiver's PSBT, such as an invalid key, so only the error code or kind is logged
        match error.api_error_ref() {
            Some(ResponseError::WellKnown(well_known)) => {
                let code = well_known.code();
                warn!("payjoin poll: receiver rejected session with code {code}");
            }
            Some(ResponseError::Validation(_)) => {
                warn!("payjoin poll: response failed validation");
            }
            Some(ResponseError::Unrecognized { .. }) => {
                warn!("payjoin poll: receiver rejected session with an unrecognized error");
            }
            Some(_) | None => warn!("payjoin poll: session failed"),
        }

        send!(addr.complete_with_fallback_msg());
        return;
    }

    let (failure, detail) = match error.storage_error_ref() {
        Some(storage) => (PollFailure::Storage, storage.to_string()),
        None => (PollFailure::Other, "unclassified poll error".to_string()),
    };

    send!(addr.retry_poll_after_failure(failure, detail));
}

/// Tracks which phase of the BIP-77 v2 negotiation the actor is currently in
enum PayjoinSession {
    /// Initial POST has not been sent yet; holds the sender state machine ready to POST
    PrePost { sender: V2Sender<WithReplyKey> },
    /// POST request is in flight, so the sender state machine is owned by the request future
    Posting,
    /// POST was accepted by the directory; now polling for the receiver's proposal
    ///
    /// Earlier POST attempts may have reached other relays. After the first accepted POST,
    /// every poll uses its relay so that polling exposes the sender to no additional relays
    Polling { polling_sender: V2Sender<PollingForProposal>, relay: Url },
    /// Session is canceled or terminal; late async completions must be ignored
    Closed,
}

/// Why the last directory poll failed and will be retried
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollFailure {
    RelaysUnreachable,
    InvalidResponse,
    Storage,
    Other,
}

pub(crate) struct PayjoinActor {
    addr: WeakAddr<Self>,
    io: PayjoinIo,
    persister: PayjoinSessionPersister,
    config: PayjoinConfig,
    session_id: PayjoinSessionId,
    deadline: PayjoinDeadline,
    fallback_tx: BdkTransaction,
    session: PayjoinSession,

    /// Controls retry timing and suppresses repeated warnings until the failure changes or clears
    last_poll_failure: Option<PollFailure>,
}

impl PayjoinActor {
    pub(crate) fn new(
        io: impl Into<PayjoinIo>,
        persister: PayjoinSessionPersister,
        config: PayjoinConfig,
        session_id: PayjoinSessionId,
        deadline: PayjoinDeadline,
        sender: V2Sender<WithReplyKey>,
        fallback_tx: BdkTransaction,
    ) -> Self {
        let session = PayjoinSession::PrePost { sender };
        Self::in_session(io.into(), persister, config, session_id, deadline, fallback_tx, session)
    }

    /// Builds the actor for `session`, either a new session about to POST or a replayed one
    /// that was already polling for a proposal
    fn in_session(
        io: PayjoinIo,
        persister: PayjoinSessionPersister,
        config: PayjoinConfig,
        session_id: PayjoinSessionId,
        deadline: PayjoinDeadline,
        fallback_tx: BdkTransaction,
        session: PayjoinSession,
    ) -> Self {
        Self {
            addr: WeakAddr::default(),
            io,
            persister,
            config,
            session_id,
            deadline,
            fallback_tx,
            session,
            last_poll_failure: None,
        }
    }

    pub(crate) fn session_id(&self) -> &PayjoinSessionId {
        &self.session_id
    }

    pub(crate) const fn deadline(&self) -> PayjoinDeadline {
        self.deadline
    }
}

#[async_trait::async_trait]
impl Actor for PayjoinActor {
    async fn started(&mut self, addr: Addr<Self>) -> ActorResult<()> {
        self.addr = addr.downgrade();
        match &self.session {
            PayjoinSession::PrePost { .. } => send!(addr.start_post()),
            PayjoinSession::Polling { .. } => send!(addr.begin_poll()),
            _ => {}
        }

        // a POST or long poll can run well past the deadline, so the deadline the screens
        // count down to ends the wait by itself instead of waiting for that request
        let deadline = self.deadline.instant();
        let clock = self.io.clock.clone();
        self.addr.send_fut_with(move |addr| async move {
            clock.sleep_until(deadline).await;
            send!(addr.deadline_passed());
        });

        Produces::ok(())
    }

    async fn error(&mut self, error: ActorError) -> bool {
        error!("PayjoinActor error: {error:?}");
        self.complete_with_fallback(FallbackReason::Automatic);
        false
    }
}

impl PayjoinActor {
    /// POSTs the signed PSBT to the payjoin directory and transitions to polling
    pub(crate) async fn start_post(&mut self) -> ActorResult<()> {
        let sender = match std::mem::replace(&mut self.session, PayjoinSession::Posting) {
            PayjoinSession::PrePost { sender } => sender,
            PayjoinSession::Closed => {
                self.session = PayjoinSession::Closed;
                self.last_poll_failure = None;
                return Produces::ok(());
            }
            unexpected => {
                self.session = unexpected;
                warn!("payjoin start_post called in unexpected state");
                return Produces::ok(());
            }
        };

        let persister = self.persister.clone();
        let Some(relays) = self.config.relays() else {
            // an unreadable preference must not disclose a request to a public relay
            self.complete_with_fallback(FallbackReason::Automatic);
            return Produces::ok(());
        };

        let candidates = relays.attempt_order();
        let transport = self.io.transport.clone();

        self.addr.send_fut_with(|addr| async move {
            let client = match transport() {
                Ok(c) => c,
                Err(e) => {
                    warn!("payjoin POST: failed to create HTTP client: {e}");
                    send!(addr.complete_with_fallback_msg());
                    return;
                }
            };

            let round = send_through_relays(
                client.as_ref(),
                &candidates,
                Duration::from_secs(30),
                |relay| sender.create_v2_post_request(relay),
                // the relay is saved with the event that records the POST as accepted, so it is
                // adopted only once its answer passes process_response
                |relay, response, ctx| {
                    // a wrong-size reply cannot carry a directory status. A valid frame may
                    // contain a transient directory error, which must not trigger another POST
                    let response: &[u8; payjoin::directory::ENCAPSULATED_MESSAGE_BYTES] =
                        response.try_into().map_err(|_| {
                            AttemptError::Relay(
                                RelayFailure::InvalidResponse,
                                eyre::eyre!("invalid OHTTP response size"),
                            )
                        })?;

                    sender
                        .clone()
                        .process_response(response, ctx)
                        .save(&PostPersister { persister: &persister, relay })
                        .map_err(|error| AttemptError::Session(Box::new(error)))
                },
            )
            .await;

            let (relay, polling_sender) = match round {
                Ok(pair) => pair,
                Err(RelayRoundError::SessionExpired) => {
                    warn!("payjoin POST: receiver's session already expired");
                    send!(addr.complete_with_fallback_msg());
                    return;
                }
                Err(RelayRoundError::AllRelaysFailed { detail, .. }) => {
                    warn!("payjoin POST: all relays failed: {detail}");
                    send!(addr.complete_with_fallback_msg());
                    return;
                }
                // Display, not Debug: a session error can carry the sender state, whose
                // Debug output includes the whole signed Original PSBT
                Err(RelayRoundError::Session(e)) => {
                    warn!("payjoin POST: failed to process response: {e}");
                    send!(addr.complete_with_fallback_msg());
                    return;
                }
            };

            send!(addr.post_succeeded(polling_sender, relay));
        });

        Produces::ok(())
    }

    /// Stores the polling sender and begins polling
    pub(crate) async fn post_succeeded(
        &mut self,
        polling_sender: V2Sender<PollingForProposal>,
        relay: Url,
    ) -> ActorResult<()> {
        if matches!(self.session, PayjoinSession::Closed) {
            return Produces::ok(());
        }

        if !matches!(self.session, PayjoinSession::Posting) {
            warn!("payjoin post_succeeded called in unexpected state");
            return Produces::ok(());
        }

        info!("payjoin: session adopted OHTTP relay {relay}");
        self.session = PayjoinSession::Polling { polling_sender, relay };
        self.begin_next_poll();
        Produces::ok(())
    }

    /// Poll the directory for the receiver's proposal PSBT
    pub(crate) async fn begin_poll(&mut self) -> ActorResult<()> {
        if matches!(self.session, PayjoinSession::Closed) {
            return Produces::ok(());
        }

        // the deadline timer may still be queued behind this poll
        if self.deadline.has_passed(self.io.clock.as_ref()) {
            self.fall_back_at_deadline();
            return Produces::ok(());
        }

        // clone so the original stays in self.session, allowing retry if all relays fail this tick
        let (polling_sender, relay) = match &self.session {
            PayjoinSession::Polling { polling_sender, relay } => {
                (polling_sender.clone(), relay.clone())
            }
            _ => {
                warn!("payjoin begin_poll called in unexpected state");
                return Produces::ok(());
            }
        };

        let persister = self.persister.clone();
        let transport = self.io.transport.clone();
        self.addr.send_fut_with(|addr| do_poll(transport, addr, polling_sender, persister, relay));

        Produces::ok(())
    }

    /// Updates the polling sender on Stasis and continues polling
    pub(crate) async fn update_polling_sender(
        &mut self,
        next: V2Sender<PollingForProposal>,
    ) -> ActorResult<()> {
        if matches!(self.session, PayjoinSession::Closed) {
            return Produces::ok(());
        }

        let PayjoinSession::Polling { polling_sender, .. } = &mut self.session else {
            warn!("payjoin update_polling_sender called in unexpected state");
            return Produces::ok(());
        };

        *polling_sender = next;
        if let Some(failure) = self.last_poll_failure.take() {
            info!("payjoin poll recovered after {failure:?}");
        }

        self.begin_next_poll();
        Produces::ok(())
    }

    /// Logs a poll failure when it differs from the last one, then polls again
    async fn retry_poll_after_failure(
        &mut self,
        failure: PollFailure,
        detail: String,
    ) -> ActorResult<()> {
        if matches!(self.session, PayjoinSession::Closed) {
            return Produces::ok(());
        }

        if self.last_poll_failure != Some(failure) {
            warn!(
                "payjoin poll failed ({failure:?}), retrying until the session deadline: {detail}"
            );
            self.last_poll_failure = Some(failure);
        }

        self.begin_next_poll();
        Produces::ok(())
    }

    fn poll_retry_at(&self, now: Instant) -> Option<Instant> {
        self.last_poll_failure?;
        let deadline = self.deadline.instant();
        Some(deadline.min(now + Duration::from_secs(2)))
    }

    fn begin_next_poll(&mut self) {
        let clock = self.io.clock.clone();
        let retry_at = self.poll_retry_at(clock.now());

        // keep cancellation responsive while waiting and recheck the session in begin_poll
        self.addr.send_fut_with(move |addr| async move {
            if let Some(at) = retry_at.filter(|at| *at > clock.now()) {
                clock.sleep_until(at).await;
            }

            send!(addr.begin_poll());
        });
    }

    /// Broadcast the original once the session's deadline passes, even with a request in flight
    async fn deadline_passed(&mut self) -> ActorResult<()> {
        if matches!(self.session, PayjoinSession::Closed) {
            return Produces::ok(());
        }

        self.fall_back_at_deadline();
        Produces::ok(())
    }

    fn fall_back_at_deadline(&mut self) {
        let last_failure = self.last_poll_failure;
        warn!(
            "payjoin session deadline passed without a proposal, broadcasting fallback, last poll failure: {last_failure:?}"
        );
        self.complete_with_fallback(FallbackReason::Automatic);
    }

    /// Stop waiting for the receiver and hand the original back for broadcast, exactly as
    /// when the deadline passes
    ///
    /// Sent without waiting for an answer, so the wallet actor never waits on this actor or
    /// its network requests. A request still in flight finds the session closed, and its
    /// late event is rejected once the fallback is committed
    pub(crate) async fn cancel_negotiation(&mut self) -> ActorResult<()> {
        info!("payjoin cancellation requested");
        self.complete_with_fallback(FallbackReason::Cancelled);
        Produces::ok(())
    }

    /// Cancel the session and return its committed fallback transaction
    #[into_actor_result]
    pub(crate) async fn cancel_and_fallback(
        &mut self,
    ) -> Result<Option<BdkTransaction>, WalletDataError> {
        self.commit_fallback()
    }

    /// Commit the exact terminal transaction under the wallet shutdown capability
    ///
    /// Return storage failures to the wallet without triggering the actor error handler's
    /// ordinary fallback while deletion still blocks writes
    #[into_actor_result]
    pub(crate) async fn cancel_and_fallback_for_terminal_shutdown(
        &mut self,
        authority: crate::wallet_lifecycle::TerminalPayjoinPersistenceAuthority,
    ) -> Result<Option<TerminalTransaction>, WalletDataError> {
        let terminal_transaction = self.persister.terminal_transaction_for_shutdown(&authority)?;

        if terminal_transaction.is_none() && !matches!(self.session, PayjoinSession::Closed) {
            return Err(WalletDataError::Read(
                "active payjoin session has no persisted recovery data".to_string(),
            ));
        }

        self.close_session();
        Ok(terminal_transaction)
    }

    async fn complete_with_success(&mut self, proposal_psbt: Psbt) -> ActorResult<()> {
        if !self.close_session() {
            return Produces::ok(());
        }

        let session_id = self.session_id.clone();
        let fallback_tx = self.fallback_tx.clone();
        self.io.wallet.success(session_id, proposal_psbt, fallback_tx);
        Produces::ok(())
    }

    async fn complete_with_fallback_msg(&mut self) -> ActorResult<()> {
        self.complete_with_fallback(FallbackReason::Automatic);
        Produces::ok(())
    }

    fn commit_fallback(&mut self) -> Result<Option<BdkTransaction>, WalletDataError> {
        if !self.close_session() {
            return Ok(None);
        }

        // only a durable commitment permits a broadcast, even if a proposal arrives later
        self.persister.set_pending_fallback()?;
        Ok(Some(self.fallback_tx.clone()))
    }

    fn complete_with_fallback(&mut self, reason: FallbackReason) {
        let session_id = self.session_id.clone();
        match self.commit_fallback() {
            Ok(Some(tx)) => self.io.wallet.fallback(session_id, tx),
            Ok(None) => {}

            Err(error) => {
                error!("failed to persist fallback intent, keeping the recovery record: {error}");
                self.io.wallet.fallback_not_saved(session_id, reason);
            }
        }
    }

    fn close_session(&mut self) -> bool {
        if matches!(self.session, PayjoinSession::Closed) {
            return false;
        }

        self.session = PayjoinSession::Closed;
        self.last_poll_failure = None;
        true
    }
}

/// What to do with a persisted payjoin session found on startup
pub(crate) enum SessionResumption {
    /// No session was persisted
    None,
    /// Session is still in flight, spawn this actor to continue it
    Resume(Box<PayjoinActor>),
    /// A BroadcastProposal marker was stored: broadcast this exact consensus-encoded tx
    BroadcastStoredProposal { session_id: PayjoinSessionId, proposal_tx: BdkTransaction },
    /// Session closed with a success outcome but no stored tx: sign the recovered PSBT and
    /// broadcast.  `fallback_tx` is carried so that if persisting the proposal intent fails,
    /// the actor can fall back to the original transaction.  A signing failure retains the
    /// session without selecting the fallback — the user must retry.
    SignRecoveredProposal {
        session_id: PayjoinSessionId,
        proposal_psbt: Psbt,
        fallback_tx: BdkTransaction,
    },
    /// Session ended without a proposal, broadcast the original tx
    BroadcastFallback { session_id: PayjoinSessionId, fallback_tx: BdkTransaction },
    /// Only the wallet can tell whether confirmed spends settled both candidates
    Conflicting { session_id: PayjoinSessionId, candidates: Box<[BdkTransaction; 2]> },
    /// Delivery cannot be ruled out, so retain the session and warn against another payment
    Unresolved,
}

/// Replays a persisted payjoin session from the wallet's database, if one exists
pub(crate) fn resume_session(
    persister: &PayjoinSessionPersister,
    io: impl Into<PayjoinIo>,
    config: &PayjoinConfig,
) -> SessionResumption {
    let record = match persister.session() {
        Ok(Some(record)) => record,
        Ok(None) => return SessionResumption::None,
        Err(error) => {
            error!("failed to read payjoin session record: {error}");
            return SessionResumption::Unresolved;
        }
    };

    // a saved relay outside the test host must not trigger polling or automatic fallback
    #[cfg(debug_assertions)]
    if let Some(saved) = &record.ohttp_relay
        && let Some(test_relay) = ui_test_relay::TestRelay::configured()
        && !test_relay.relays().contains(saved)
    {
        error!("refusing a saved Payjoin relay outside the UI test host");
        return SessionResumption::Unresolved;
    }

    let original = match StoredPayment::try_from(&record) {
        Ok(StoredPayment::Uncommitted(original)) => Some(original),

        Ok(StoredPayment::Committed(payment)) => {
            let TerminalTransaction { session_id, kind, tx } = payment;
            return match kind {
                PayjoinTransactionKind::Fallback => {
                    SessionResumption::BroadcastFallback { session_id, fallback_tx: tx }
                }

                PayjoinTransactionKind::Proposal => {
                    SessionResumption::BroadcastStoredProposal { session_id, proposal_tx: tx }
                }
            };
        }

        Err(_) if record.pending_action.is_some() => return SessionResumption::Unresolved,
        Err(_) => None,
    };

    let io = io.into();
    let (decision, replayed) = match ReplayedOriginal::load(&record) {
        Some(replay) => (
            ReplayDecision::new(replay.session, &record, config, io.clock.as_ref()),
            Some(replay.transaction),
        ),
        None => (ReplayDecision::Fallback, None),
    };

    let session_id = record.session_id.clone();

    let fallback_tx = match (original, replayed) {
        (Some(stored), Some(recovered)) if stored == recovered => stored,

        // a different transaction can spend other coins or pay a different recipient
        (Some(stored), Some(recovered)) if stored.compute_txid() != recovered.compute_txid() => {
            return SessionResumption::Conflicting {
                session_id,
                candidates: Box::new([stored, recovered]),
            };
        }

        (_, Some(recovered)) => {
            if let Err(error) = persister.restore_original(record, &recovered, &decision) {
                error!("failed to save recovered payjoin Original: {error}");
                return SessionResumption::Unresolved;
            }

            recovered
        }

        (Some(stored), None) => stored,
        (None, None) => return SessionResumption::Unresolved,
    };

    match decision {
        ReplayDecision::Fallback => {
            SessionResumption::BroadcastFallback { session_id, fallback_tx }
        }

        ReplayDecision::Sign(proposal_psbt) => {
            SessionResumption::SignRecoveredProposal { session_id, proposal_psbt, fallback_tx }
        }

        ReplayDecision::Poll { sender, relay, deadline } => {
            SessionResumption::Resume(Box::new(PayjoinActor::in_session(
                io,
                persister.clone(),
                config.clone(),
                session_id,
                deadline,
                fallback_tx,
                PayjoinSession::Polling { polling_sender: *sender, relay },
            )))
        }
    }
}

/// Uncommitted payments for which neither copy can safely select a broadcast
pub(crate) enum DamagedOriginal {
    Missing,
    Conflicting(Box<[BdkTransaction; 2]>),
}

impl DamagedOriginal {
    /// A failed repair is retryable, and a terminal marker always takes precedence
    pub(crate) fn from_record(record: &PayjoinSenderSession) -> Option<Self> {
        if record.pending_action.is_some() {
            return None;
        }

        let stored = consensus::deserialize::<BdkTransaction>(record.fallback_tx.as_ref()).ok();
        let replayed = ReplayedOriginal::load(record).map(|original| original.transaction);

        match (stored, replayed) {
            (None, None) => Some(Self::Missing),
            (Some(a), Some(b)) if a.compute_txid() != b.compute_txid() => {
                Some(Self::Conflicting(Box::new([a, b])))
            }

            _ => None,
        }
    }
}

impl PayjoinSenderSession {
    /// Recover the payment terms without changing the committed broadcast
    pub(crate) fn original_for_settlement(&self) -> Option<BdkTransaction> {
        consensus::deserialize(self.fallback_tx.as_ref())
            .ok()
            .or_else(|| ReplayedOriginal::load(self).map(|original| original.transaction))
    }
}

/// A replayable session includes its signed Original, even when URI expiry ends the session
struct ReplayedOriginal {
    transaction: BdkTransaction,
    session: Option<SendSession>,
}

impl ReplayedOriginal {
    fn load(record: &PayjoinSenderSession) -> Option<Self> {
        // use the same snapshot for both copies so a second read failure cannot look like data loss
        let events = InMemoryPersister::<PayjoinSessionEvent>::default();
        for event in &record.events {
            events.save_event(serde_json::from_str(event).ok()?).ok()?;
        }

        match replay_event_log(&events) {
            Ok((session, history)) => {
                Some(Self { transaction: history.fallback_tx(), session: Some(session) })
            }

            // never log replay errors because they can include the signed Original
            Err(error) => {
                Some(Self { transaction: error.expiry_fallback_tx()?.clone(), session: None })
            }
        }
    }
}

enum ReplayDecision {
    Fallback,
    Sign(Psbt),
    Poll { sender: Box<V2Sender<PollingForProposal>>, relay: Url, deadline: PayjoinDeadline },
}

impl ReplayDecision {
    fn new(
        session: Option<SendSession>,
        record: &PayjoinSenderSession,
        config: &PayjoinConfig,
        clock: &dyn PayjoinClock,
    ) -> Self {
        match session {
            Some(SendSession::Closed(SessionOutcome::Success(proposal))) => Self::Sign(proposal),

            Some(SendSession::PollingForProposal(sender)) => {
                let deadline = PayjoinDeadline::with_clock(
                    record.created_at_secs,
                    config.session_timeout(),
                    clock,
                );

                // never move a live negotiation to a different relay
                match &record.ohttp_relay {
                    Some(relay)
                        if !deadline.has_passed(clock)
                            && config.relays().is_some_and(|relays| relays.contains(relay)) =>
                    {
                        Self::Poll { sender: Box::new(sender), relay: relay.clone(), deadline }
                    }

                    _ => Self::Fallback,
                }
            }

            // a lost POST reply does not make it safe to post again
            None
            | Some(
                SendSession::WithReplyKey(_)
                | SendSession::PendingFallback(_)
                | SendSession::Closed(SessionOutcome::Aborted),
            ) => Self::Fallback,
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// Whether a restart will poll for a proposal instead of falling back before the post
    pub(crate) fn session_is_polling(persister: &PayjoinSessionPersister) -> bool {
        matches!(replay_event_log(persister), Ok((SendSession::PollingForProposal(_), _)))
    }

    pub(crate) fn terminal_actor(
        persister: PayjoinSessionPersister,
        fallback_tx: BdkTransaction,
    ) -> PayjoinActor {
        let deadline = PayjoinDeadline::for_session(None, Duration::from_secs(60));

        PayjoinActor {
            addr: WeakAddr::default(),
            io: WeakAddr::default().into(),
            persister,
            config: PayjoinConfig::default(),
            session_id: PayjoinSessionId::generate(),
            deadline,
            fallback_tx,
            session: PayjoinSession::Posting,
            last_poll_failure: None,
        }
    }

    /// A persister over `store` in place of the wallet's database
    pub(crate) fn persister_with_store(
        store: Arc<dyn PayjoinSessionStore>,
    ) -> PayjoinSessionPersister {
        PayjoinSessionPersister::with_store(store)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{database::wallet_data::test_support, wallet::metadata::WalletId};
    use bitcoin::{Amount, ScriptBuf, Transaction, TxOut, hashes::Hash as _, transaction::Version};

    // in-memory storage skips the process-global lifecycle coordinator, so these
    // persister tests cannot race with wipe-phase tests in the same cargo test process
    fn new_test_persister() -> (PayjoinSessionPersister, WalletDataDb) {
        let db = WalletDataDb::new_in_memory(WalletId::preview_new_random())
            .expect("in-memory payjoin test db");
        (PayjoinSessionPersister::new(db.clone()), db)
    }

    // persistent storage goes through begin_persistence_operation; callers must
    // hold global_state_test_lock so wipe-phase tests cannot observe CoordinatorBusy
    fn new_persistent_test_persister() -> (PayjoinSessionPersister, WalletDataDb, tempfile::TempDir)
    {
        let (db, tmp) = test_support::new_test_wallet_data_db(WalletId::preview_new_random());
        (PayjoinSessionPersister::new(db.clone()), db, tmp)
    }

    fn test_outpoint(txid_byte: u8, vout: u32) -> bitcoin::OutPoint {
        bitcoin::OutPoint { txid: bitcoin::Txid::from_byte_array([txid_byte; 32]), vout }
    }

    fn test_fallback_tx() -> BdkTransaction {
        BdkTransaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![],
            output: vec![],
        }
    }

    // builds a PSBT whose outputs each pay a distinct script, and returns the wallet's scripts
    fn make_psbt(output_is_mine: &[bool]) -> (Psbt, Vec<ScriptBuf>) {
        let outputs = (0u8..)
            .zip(output_is_mine)
            .map(|(index, is_mine)| (ScriptBuf::from_bytes(vec![index]), *is_mine))
            .collect::<Vec<_>>();

        let unsigned_tx = Transaction {
            version: Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![],
            output: outputs
                .iter()
                .map(|(script, _)| TxOut {
                    value: Amount::from_sat(50_000),
                    script_pubkey: script.clone(),
                })
                .collect(),
        };

        let owned =
            outputs.into_iter().filter_map(|(script, is_mine)| is_mine.then_some(script)).collect();

        (Psbt::from_unsigned_tx(unsigned_tx).expect("valid tx"), owned)
    }

    fn empty_transaction() -> Transaction {
        Transaction {
            version: Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![],
            output: vec![],
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_cancel_stops_late_success_when_the_fallback_write_fails() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::test_support::ensure_tokio_runtime();
        let (persister, db, _tmp) = new_persistent_test_persister();
        let mut actor = terminal_test_actor(persister.clone());
        persister
            .create_session(actor.session_id.clone(), &actor.fallback_tx, unix_now_secs())
            .unwrap();
        let saved = db.get_payjoin_sender_session().unwrap().unwrap();

        // deletion blocks ordinary writes until the preparation is released
        let (_authority, preparation) =
            crate::wallet_lifecycle::test_support::begin_wallet_deletion(db.id.clone());
        actor.cancel_negotiation().await.unwrap();
        drop(preparation);

        let stopped = matches!(actor.session, PayjoinSession::Closed);
        let relay = Url::parse("https://relay.example.com").unwrap();
        let late_post = PostPersister { persister: &persister, relay: &relay }
            .save_event(PayjoinSessionEvent::PostedOriginalPsbt());

        let (proposal, _) = make_psbt(&[false, true]);
        let late_event = persister
            .save_event(PayjoinSessionEvent::Closed(SessionOutcome::Success(proposal.clone())));
        actor.complete_with_success(proposal).await.unwrap();

        assert!(stopped, "cancel must close the session before the late proposal");
        assert!(late_post.is_err(), "the late POST cannot save its relay after cancellation");
        assert!(late_event.is_err(), "the late poll cannot change recovery data");
        assert_eq!(db.get_payjoin_sender_session().unwrap(), Some(saved));
    }

    fn terminal_test_actor(persister: PayjoinSessionPersister) -> PayjoinActor {
        super::test_support::terminal_actor(persister, empty_transaction())
    }

    async fn assert_terminal_preparation_persists_fallback(full_wipe: bool) {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::test_support::ensure_tokio_runtime();

        let (persister, db, _tmp) = new_persistent_test_persister();
        persister
            .create_session(PayjoinSessionId::generate(), &test_fallback_tx(), unix_now_secs())
            .expect("payjoin session is persisted");
        let wallet_id = db.id.clone();
        let actor = cove_tokio::task::spawn_actor(terminal_test_actor(persister));
        let (authority, preparation) = if full_wipe {
            crate::wallet_lifecycle::test_support::begin_full_wipe(wallet_id)
        } else {
            crate::wallet_lifecycle::test_support::begin_wallet_deletion(wallet_id)
        };

        call!(actor.cancel_and_fallback_for_terminal_shutdown(authority))
            .await
            .expect("the Payjoin actor answers")
            .expect("terminal Payjoin actor persists fallback across its actor task");

        let session = db.get_payjoin_sender_session().unwrap().unwrap();
        assert_eq!(session.pending_action, Some(PendingAction::BroadcastFallback));
        drop(preparation);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn terminal_payjoin_actor_persists_fallback_during_wallet_deletion() {
        assert_terminal_preparation_persists_fallback(false).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn terminal_payjoin_actor_persists_fallback_during_full_wipe() {
        assert_terminal_preparation_persists_fallback(true).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn terminal_shutdown_preserves_exact_proposal_commitment() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::test_support::ensure_tokio_runtime();

        let (persister, db, _tmp) = new_persistent_test_persister();
        let fallback = test_fallback_tx();
        let proposal = BdkTransaction {
            version: Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![],
            output: vec![TxOut {
                value: Amount::from_sat(1),
                script_pubkey: bitcoin::ScriptBuf::new(),
            }],
        };
        persister.create_session(PayjoinSessionId::generate(), &fallback, unix_now_secs()).unwrap();
        persister.set_pending_proposal(&proposal).unwrap();
        let (authority, preparation) =
            crate::wallet_lifecycle::test_support::begin_wallet_deletion(db.id.clone());

        let terminal = persister
            .terminal_transaction_for_shutdown(&authority)
            .expect("stored proposal remains readable")
            .expect("terminal transaction is present");

        assert_eq!(terminal.kind, PayjoinTransactionKind::Proposal);
        assert_eq!(terminal.tx, proposal);
        assert!(matches!(
            db.get_payjoin_sender_session().unwrap().unwrap().pending_action,
            Some(PendingAction::BroadcastProposal { transaction })
                if transaction.as_ref().as_slice() == consensus::serialize(&proposal)
        ));
        drop(preparation);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn terminal_payjoin_persistence_failure_keeps_session_retryable() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::test_support::ensure_tokio_runtime();

        let (persister, db, _tmp) = new_persistent_test_persister();
        let actor = cove_tokio::task::spawn_actor(terminal_test_actor(persister.clone()));
        let (authority, preparation) =
            crate::wallet_lifecycle::test_support::begin_wallet_deletion(db.id.clone());

        assert!(
            matches!(
                call!(actor.cancel_and_fallback_for_terminal_shutdown(authority)).await,
                Ok(Err(WalletDataError::Read(_)))
            ),
            "missing recovery data must fail quiescence"
        );
        assert!(db.get_payjoin_sender_session().unwrap().is_none());
        drop(preparation);

        persister
            .create_session(PayjoinSessionId::generate(), &test_fallback_tx(), unix_now_secs())
            .expect("recovery data is restored");
        call!(actor.cancel_and_fallback())
            .await
            .expect("the retained Payjoin actor answers")
            .expect("the fallback write succeeds after persistence recovers");

        let session = db.get_payjoin_sender_session().unwrap().unwrap();
        assert_eq!(session.pending_action, Some(PendingAction::BroadcastFallback));
    }

    #[tokio::test]
    async fn failed_polls_back_off_once_without_passing_the_session_deadline() {
        let (persister, _db) = new_test_persister();
        let mut actor = terminal_test_actor(persister);
        let now = Instant::now();

        assert_eq!(actor.poll_retry_at(now), None);

        for failure in [
            PollFailure::RelaysUnreachable,
            PollFailure::InvalidResponse,
            PollFailure::Storage,
            PollFailure::Storage,
            PollFailure::Other,
        ] {
            actor.retry_poll_after_failure(failure, String::new()).await.unwrap();
            assert_eq!(actor.poll_retry_at(now), Some(now + Duration::from_secs(2)));
        }

        let deadline = actor.deadline.instant();
        assert_eq!(actor.poll_retry_at(deadline - Duration::from_millis(250)), Some(deadline));
        assert_eq!(actor.poll_retry_at(deadline), Some(deadline));

        actor.close_session();
        assert_eq!(actor.poll_retry_at(now), None);
    }

    #[test]
    fn test_close_session_is_idempotent() {
        let (persister, _db) = new_test_persister();
        let mut actor = super::test_support::terminal_actor(persister, empty_transaction());

        assert!(actor.close_session());
        assert!(matches!(actor.session, PayjoinSession::Closed));
        assert!(!actor.close_session());
    }

    #[test]
    fn test_recipient_output_index_accepts_single_recipient() {
        // the change output carries no PSBT metadata, as after BDK finalizes a signed PSBT
        let (psbt, owned) = make_psbt(&[true, false]);
        let index = recipient_output_index(&psbt, |script| owned.iter().any(|own| own == script));
        assert_eq!(index.unwrap(), 1);
    }

    #[test]
    fn test_recipient_output_index_rejects_batch_send() {
        let (psbt, owned) = make_psbt(&[false, false, true]);
        let err = recipient_output_index(&psbt, |script| owned.iter().any(|own| own == script))
            .unwrap_err();
        assert!(err.to_string().contains("batch"), "expected 'batch' in error, got: {err}");
    }

    #[test]
    fn test_recipient_output_index_rejects_no_recipient() {
        let (psbt, owned) = make_psbt(&[true]);
        let err = recipient_output_index(&psbt, |script| owned.iter().any(|own| own == script))
            .unwrap_err();
        assert!(err.to_string().contains("recipient"), "expected 'recipient' in error, got: {err}");
    }

    // valid BIP77 v2 endpoint from the payjoin crate's session test vectors, in the form
    // cove_types stores it after parsing a pj= URI
    const V2_ENDPOINT: &str = "https://payjo.in/TXJCGKTKXLUUZ#EX1C4UC6ES-OH1QYPM5JXYNS754Y4R45QWE336QFX6ZR8DQGVQCULVZTV20TFVEYDMFQC-RK1Q0DJS3VVDXWQQTLQ8022QGXSX7ML9PHZ6EDSF6AKEWQG758JPS2EV";

    #[test]
    fn v2_pj_param_accepts_a_bip77_endpoint() {
        let pj_param = v2_pj_param(V2_ENDPOINT).expect("v2 endpoint parses");

        assert_eq!(PjParam::V2(pj_param).endpoint(), V2_ENDPOINT);
    }

    #[test]
    fn v2_pj_param_rejects_a_bip78_endpoint() {
        assert!(v2_pj_param("https://example.com/payjoin").is_err());
    }

    #[test]
    fn v2_pj_param_rejects_a_stripped_fragment() {
        let (without_fragment, _) = V2_ENDPOINT.split_once('#').unwrap();

        assert!(v2_pj_param(without_fragment).is_err());
    }

    #[test]
    fn accepted_post_saves_its_relay_with_the_event() {
        let (persister, db) = new_test_persister();
        persister
            .create_session(PayjoinSessionId::generate(), &test_fallback_tx(), unix_now_secs())
            .unwrap();
        let relay = Url::parse("https://relay.example.com").unwrap();
        let post = PostPersister { persister: &persister, relay: &relay };

        post.save_event(PayjoinSessionEvent::PostedOriginalPsbt()).unwrap();

        let session = db.get_payjoin_sender_session().unwrap().unwrap();
        assert_eq!(session.events.len(), 1);
        assert_eq!(session.ohttp_relay, Some(relay));
    }

    #[test]
    fn aborted_post_does_not_save_its_relay() {
        let (persister, db) = new_test_persister();
        persister
            .create_session(PayjoinSessionId::generate(), &test_fallback_tx(), unix_now_secs())
            .unwrap();
        let relay = Url::parse("https://relay.example.com").unwrap();
        let post = PostPersister { persister: &persister, relay: &relay };

        post.save_event(PayjoinSessionEvent::Closed(SessionOutcome::Aborted)).unwrap();

        let session = db.get_payjoin_sender_session().unwrap().unwrap();
        assert_eq!(session.events.len(), 1);
        assert_eq!(session.ohttp_relay, None);
    }

    #[test]
    fn a_saved_relay_is_never_replaced() {
        let (persister, db) = new_test_persister();
        persister
            .create_session(PayjoinSessionId::generate(), &test_fallback_tx(), unix_now_secs())
            .unwrap();
        let first = Url::parse("https://first.example.com").unwrap();
        let second = Url::parse("https://second.example.com").unwrap();
        PostPersister { persister: &persister, relay: &first }
            .save_event(PayjoinSessionEvent::PostedOriginalPsbt())
            .unwrap();

        let result = PostPersister { persister: &persister, relay: &second }
            .save_event(PayjoinSessionEvent::PostedOriginalPsbt());

        assert!(result.is_err(), "a second relay must not replace the saved one");
        let session = db.get_payjoin_sender_session().unwrap().unwrap();
        assert_eq!(session.events.len(), 1, "the rejected event is not appended");
        assert_eq!(session.ohttp_relay, Some(first));
    }

    #[test]
    fn save_event_requires_a_session_record() {
        let (persister, _db) = new_test_persister();

        let result = persister.save_event(PayjoinSessionEvent::PostedOriginalPsbt());

        assert!(result.is_err());
    }

    #[test]
    fn events_round_trip_in_order() {
        let (persister, _db) = new_test_persister();
        persister
            .create_session(PayjoinSessionId::generate(), &test_fallback_tx(), unix_now_secs())
            .unwrap();

        persister.save_event(PayjoinSessionEvent::PostedOriginalPsbt()).unwrap();
        persister.save_event(PayjoinSessionEvent::Closed(SessionOutcome::Aborted)).unwrap();

        let events: Vec<_> = persister.load().unwrap().collect();
        assert_eq!(
            events,
            vec![
                PayjoinSessionEvent::PostedOriginalPsbt(),
                PayjoinSessionEvent::Closed(SessionOutcome::Aborted)
            ]
        );
    }

    #[test]
    fn create_session_rejects_when_session_exists() {
        let (persister, _db) = new_test_persister();
        persister
            .create_session(PayjoinSessionId::generate(), &test_fallback_tx(), unix_now_secs())
            .unwrap();
        persister.save_event(PayjoinSessionEvent::PostedOriginalPsbt()).unwrap();

        let result = persister.create_session(
            PayjoinSessionId::generate(),
            &test_fallback_tx(),
            unix_now_secs(),
        );

        assert!(matches!(result, Err(super::CreateSessionError::Occupied)));
        assert_eq!(persister.load().unwrap().count(), 1, "existing session must be unchanged");
    }

    #[test]
    fn close_keeps_the_session_record() {
        let (persister, _db) = new_test_persister();
        persister
            .create_session(PayjoinSessionId::generate(), &test_fallback_tx(), unix_now_secs())
            .unwrap();
        persister.save_event(PayjoinSessionEvent::PostedOriginalPsbt()).unwrap();

        persister.close().unwrap();

        assert_eq!(persister.load().unwrap().count(), 1);
    }

    #[test]
    fn resume_with_no_record_is_none() {
        let (_persister, db) = new_test_persister();

        let resumption = resume_session(
            &PayjoinSessionPersister::new(db),
            WeakAddr::default(),
            &PayjoinConfig::default(),
        );

        assert!(matches!(resumption, SessionResumption::None));
    }

    #[test]
    fn resume_with_unreplayable_log_broadcasts_stored_fallback() {
        let (persister, db) = new_test_persister();
        let tx = test_fallback_tx();
        persister.create_session(PayjoinSessionId::generate(), &tx, unix_now_secs()).unwrap();
        // a log that does not start with a Created event cannot be replayed
        persister.save_event(PayjoinSessionEvent::PostedOriginalPsbt()).unwrap();

        let resumption = resume_session(
            &PayjoinSessionPersister::new(db),
            WeakAddr::default(),
            &PayjoinConfig::default(),
        );

        match resumption {
            SessionResumption::BroadcastFallback { fallback_tx, .. } => assert_eq!(fallback_tx, tx),
            _ => panic!("expected BroadcastFallback"),
        }
    }

    #[test]
    fn save_event_rejected_after_set_pending_fallback() {
        let (persister, _db) = new_test_persister();
        persister
            .create_session(PayjoinSessionId::generate(), &test_fallback_tx(), unix_now_secs())
            .unwrap();
        persister.set_pending_fallback().unwrap();

        let result = persister.save_event(PayjoinSessionEvent::PostedOriginalPsbt());

        assert!(result.is_err(), "save_event must be rejected after fallback is committed");
    }

    #[test]
    fn a_new_payment_accepts_events_only_from_its_own_negotiation() {
        let (previous, _db) = new_test_persister();
        let tx = test_fallback_tx();
        previous.create_session(PayjoinSessionId::generate(), &tx, unix_now_secs()).unwrap();
        let poll = previous.clone();
        previous.set_pending_fallback().unwrap();
        previous.delete_session().unwrap();

        let next = previous.fresh();
        let id = PayjoinSessionId::generate();
        next.create_session(id.clone(), &tx, unix_now_secs()).unwrap();
        assert!(poll.save_event(PayjoinSessionEvent::PostedOriginalPsbt()).is_err());
        next.save_event(PayjoinSessionEvent::PostedOriginalPsbt()).unwrap();

        let saved = next.session().unwrap().unwrap();
        assert_eq!(saved.session_id, id);
        assert_eq!(saved.events.len(), 1);
    }

    #[test]
    fn resume_prioritises_pending_fallback_over_event_log() {
        let (_persister, db) = new_test_persister();
        let tx = test_fallback_tx();
        let session = PayjoinSenderSession {
            session_id: PayjoinSessionId::generate(),
            events: vec!["irrelevant_event".to_string()],
            fallback_tx: consensus::serialize(&tx).into(),
            created_at_secs: None,
            pending_action: Some(PendingAction::BroadcastFallback),
            ohttp_relay: None,
        };
        db.set_payjoin_sender_session(session).unwrap();

        let resumption = resume_session(
            &PayjoinSessionPersister::new(db),
            WeakAddr::default(),
            &PayjoinConfig::default(),
        );

        match resumption {
            SessionResumption::BroadcastFallback { fallback_tx, .. } => assert_eq!(fallback_tx, tx),
            _ => panic!("expected BroadcastFallback"),
        }
    }

    #[test]
    fn set_pending_fallback_rejects_overwrite_of_proposal() {
        let (persister, _db) = new_test_persister();
        let tx = empty_transaction();
        persister
            .create_session(PayjoinSessionId::generate(), &test_fallback_tx(), unix_now_secs())
            .unwrap();
        persister.set_pending_proposal(&tx).unwrap();

        let result = persister.set_pending_fallback();

        assert!(result.is_err(), "BroadcastFallback must not overwrite BroadcastProposal");
    }

    #[test]
    fn set_pending_proposal_rejects_overwrite_with_different_tx() {
        let (persister, _db) = new_test_persister();
        let tx_a = empty_transaction();
        let mut tx_b = empty_transaction();
        tx_b.version = Version::ONE;
        persister
            .create_session(PayjoinSessionId::generate(), &test_fallback_tx(), unix_now_secs())
            .unwrap();
        persister.set_pending_proposal(&tx_a).unwrap();

        let result = persister.set_pending_proposal(&tx_b);

        assert!(result.is_err(), "BroadcastProposal must not be overwritten with a different tx");
    }

    #[test]
    fn set_pending_proposal_is_idempotent() {
        let (persister, db) = new_test_persister();
        let tx = empty_transaction();
        persister
            .create_session(PayjoinSessionId::generate(), &test_fallback_tx(), unix_now_secs())
            .unwrap();
        persister.set_pending_proposal(&tx).unwrap();

        // calling again with the same tx must succeed
        persister.set_pending_proposal(&tx).unwrap();

        let session = db.get_payjoin_sender_session().unwrap().unwrap();
        assert!(
            matches!(session.pending_action, Some(PendingAction::BroadcastProposal { .. })),
            "action must still be BroadcastProposal after idempotent call"
        );
    }

    #[test]
    fn resume_with_proposal_marker_returns_broadcast_stored_proposal() {
        let (_persister, db) = new_test_persister();
        let tx = empty_transaction();
        let session = PayjoinSenderSession {
            session_id: PayjoinSessionId::generate(),
            events: vec![],
            fallback_tx: consensus::serialize(&test_fallback_tx()).into(),
            created_at_secs: None,
            pending_action: Some(PendingAction::BroadcastProposal {
                transaction: consensus::serialize(&tx).into(),
            }),
            ohttp_relay: None,
        };
        db.set_payjoin_sender_session(session).unwrap();

        let resumption = resume_session(
            &PayjoinSessionPersister::new(db),
            WeakAddr::default(),
            &PayjoinConfig::default(),
        );

        match resumption {
            SessionResumption::BroadcastStoredProposal { proposal_tx, .. } => {
                assert_eq!(proposal_tx, tx)
            }
            _ => panic!("expected BroadcastStoredProposal"),
        }
    }

    #[test]
    fn resume_with_corrupt_proposal_retains_record_and_reports_error() {
        let (_persister, db) = new_test_persister();
        let session = PayjoinSenderSession {
            session_id: PayjoinSessionId::generate(),
            events: vec![],
            fallback_tx: consensus::serialize(&test_fallback_tx()).into(),
            created_at_secs: None,
            pending_action: Some(PendingAction::BroadcastProposal {
                transaction: vec![0xff].into(),
            }),
            ohttp_relay: None,
        };
        db.set_payjoin_sender_session(session).unwrap();

        let resumption = resume_session(
            &PayjoinSessionPersister::new(db.clone()),
            WeakAddr::default(),
            &PayjoinConfig::default(),
        );

        assert!(
            matches!(resumption, SessionResumption::Unresolved),
            "corrupt proposal must remain unresolved"
        );
        // record must be retained so a human can investigate before retrying
        assert!(
            db.get_payjoin_sender_session().unwrap().is_some(),
            "session record must not be deleted when proposal bytes are corrupt"
        );
    }

    #[test]
    fn resume_with_corrupt_unmarked_fallback_retains_the_record() {
        let (_persister, db) = new_test_persister();
        let session = PayjoinSenderSession {
            session_id: PayjoinSessionId::generate(),
            events: vec![],
            fallback_tx: vec![0xff].into(),
            created_at_secs: None,
            pending_action: None,
            ohttp_relay: None,
        };
        db.set_payjoin_sender_session(session.clone()).unwrap();

        let resumption = resume_session(
            &PayjoinSessionPersister::new(db.clone()),
            WeakAddr::default(),
            &PayjoinConfig::default(),
        );

        assert!(
            matches!(resumption, SessionResumption::Unresolved),
            "corrupt fallback with no marker must surface an error"
        );
        assert_eq!(
            db.get_payjoin_sender_session().unwrap(),
            Some(session),
            "the receiver can hold the Original even without a terminal marker"
        );
    }

    #[test]
    fn resume_with_corrupt_committed_fallback_retains_the_record() {
        let (_persister, db) = new_test_persister();
        let session = PayjoinSenderSession {
            session_id: PayjoinSessionId::generate(),
            events: vec![],
            fallback_tx: vec![0xff].into(),
            created_at_secs: None,
            pending_action: Some(PendingAction::BroadcastFallback), // marker written before crash
            ohttp_relay: None,
        };
        db.set_payjoin_sender_session(session).unwrap();

        let resumption = resume_session(
            &PayjoinSessionPersister::new(db.clone()),
            WeakAddr::default(),
            &PayjoinConfig::default(),
        );

        assert!(
            matches!(resumption, SessionResumption::Unresolved),
            "corrupt committed fallback must surface an error"
        );
        assert!(
            db.get_payjoin_sender_session().unwrap().is_some(),
            "record must be retained when broadcast outcome is unknown"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sender_setup_rejects_reuse_but_does_not_reserve_inputs_on_build_failure() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let (persister, _db, _tmp) = new_persistent_test_persister();
        let input = test_outpoint(0xab, 1);
        let mut tx = empty_transaction();
        tx.input.push(bitcoin::TxIn { previous_output: input, ..Default::default() });
        tx.output.push(TxOut {
            value: Amount::from_sat(50_000),
            script_pubkey: ScriptBuf::new_p2wpkh(&bitcoin::WPubkeyHash::from_byte_array([1; 20])),
        });

        // missing prevout data makes the sender builder fail for an otherwise fresh input
        let psbt = Psbt::from_unsigned_tx(tx.clone()).unwrap();
        let setup_error = || {
            build_sender(
                psbt.clone(),
                &tx,
                V2_ENDPOINT.to_owned(),
                None,
                bitcoin::Network::Signet,
                &persister,
                |_| false,
            )
            .expect_err("sender setup must fail")
            .to_string()
        };

        let error = setup_error();
        assert!(error.contains("failed to build payjoin sender"), "{error}");
        persister.check_no_inputs_seen_before(&[input]).unwrap();
        persister.record_offered_inputs(&[input]).unwrap();

        let error = setup_error();
        assert!(error.contains("already offered in a prior payjoin session"), "{error}");
    }

    #[test]
    fn inputs_offered_check_passes_for_fresh_inputs() {
        let (persister, _db) = new_test_persister();
        let inputs = vec![test_outpoint(0xaa, 0), test_outpoint(0xbb, 1)];

        let result = persister.check_no_inputs_seen_before(&inputs);
        assert!(result.is_ok());
    }

    #[test]
    fn inputs_offered_check_rejects_previously_seen_input() {
        let (persister, _db) = new_test_persister();
        let inputs = vec![test_outpoint(0xaa, 0), test_outpoint(0xbb, 1)];

        persister.record_offered_inputs(&inputs).expect("record succeeds");

        let fresh = vec![test_outpoint(0xcc, 0)];
        assert!(persister.check_no_inputs_seen_before(&fresh).is_ok());

        let reused = vec![test_outpoint(0xcc, 0), test_outpoint(0xaa, 0)];
        assert!(persister.check_no_inputs_seen_before(&reused).is_err());
    }

    #[test]
    fn record_offered_inputs_persists_across_sessions() {
        let (persister, db) = new_test_persister();
        let inputs = vec![test_outpoint(0xdd, 2)];

        persister.record_offered_inputs(&inputs).expect("record succeeds");

        let new_persister = PayjoinSessionPersister::new(db);
        assert!(new_persister.check_no_inputs_seen_before(&inputs).is_err());

        let fresh = vec![test_outpoint(0xee, 0)];
        assert!(new_persister.check_no_inputs_seen_before(&fresh).is_ok());
    }
}
