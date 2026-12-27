use crate::{
    database::{
        Database,
        wallet::{
            WalletAddressTypePatch, WalletInternalMetadataPatch, WalletMetadataPatch,
            WalletUserMetadataPatch,
        },
        wallet_data::{WalletDataDb, WalletDataError, label::SpendabilityChange},
    },
    historical_price_service::HistoricalPriceService,
    label_manager::LabelManager,
    manager::cloud_backup_manager::CLOUD_BACKUP_MANAGER,
    manager::wallet_manager::{
        Error, SendFlowErrorAlert, TransactionLockState, WalletLedgerState, WalletManagerAction,
        WalletScanPhase, WalletScanStatus, WalletSnapshot, receive_address::ReceiveAddressSession,
    },
    node::client::{Error as NodeError, NodeClient},
    receive_address_watcher::ReceiveAddressWatcher,
    transaction::{
        ConfirmedTransaction, Transaction, TransactionDetailsPresentation, TxId,
        pending_send::PendingSendContext,
    },
    transaction_watcher::TransactionWatcher,
    wallet::{
        AddressTypeSwitchMetadata, Wallet, WalletAddressType, balance::Balance,
        metadata::WalletMetadata,
    },
};
pub(crate) mod fee_bump;
mod graph;
mod node;
mod payjoin_broadcast;
mod pending_send;
mod receive_address;
mod scan;
mod transaction_confirmation;
mod transactions;
pub(crate) use transactions::ManualFeeError;

use super::payjoin::{
    FallbackReason, PayjoinActor, PayjoinConfig, PayjoinDeadline, PayjoinFeePaid, PayjoinSessionId,
    PayjoinSessionPersister, PayjoinStatus, PayjoinTransactionKind, SessionResumption,
    TerminalTransaction, resume_session,
};
use crate::manager::deferred_sender::MessageSender;
use act_zero::*;
use act_zero_ext::into_actor_result;
use ahash::HashMap;
use bdk_wallet::{
    KeychainKind, LocalOutput,
    chain::{ChainPosition, spk_client::FullScanResponse},
    tx_builder::TxBuilder,
};
use bitcoin::{
    Amount, OutPoint, Transaction as BdkTransaction, Txid, constants::COINBASE_MATURITY,
};
use cove_bdk_progressive_scan::ScanUpdate;
use cove_spend::output::{Output, unlocked_balance};
use cove_tokio::AbortableTask;
use cove_tokio::task::spawn_actor;
use cove_util::result_ext::ResultExt as _;
use eyre::Result;
use parking_lot::RwLock;
use rand::RngExt as _;
use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};
use tracing::{debug, error, warn};

use self::graph::ActorWallet;
use self::scan::{
    EMPTY_WALLET_SCAN_PROGRESS_DELAY, FullScanType, PreparedProgressiveScan,
    RETURNING_WALLET_SCAN_PROGRESS_DELAY, RunningScan, ScanProgressStart, ScanRequestOrder,
    WalletScanActor, WalletScanEvent, WalletScanEventKind, should_update_full_scan_metadata,
};
use super::{WalletManagerReconcileMessage, live_metadata::LiveWalletMetadata};

#[derive(Debug)]
pub(crate) struct WalletActor {
    pub addr: WeakAddr<Self>,
    pub reconciler: MessageSender<WalletManagerReconcileMessage>,
    pub wallet: ActorWallet,
    node_client: Option<NodeClient>,

    pub db: WalletDataDb,
    pub state: ActorState,
    pub metadata: Arc<LiveWalletMetadata>,
    pub receive_address: ReceiveAddressSession,
    pub scan_status: Arc<RwLock<WalletScanStatus>>,
    pub wallet_snapshot: Arc<RwLock<WalletSnapshot>>,

    seed: u64,
    transaction_watchers: HashMap<Txid, Addr<TransactionWatcher>>,
    quiesced_transaction_watchers: HashSet<Txid>,
    targeted_transaction_scans: transaction_confirmation::TargetedTransactionScans,
    receive_address_watcher: Option<Addr<ReceiveAddressWatcher>>,
    receive_address_refresh_timer: Option<AbortableTask<()>>,

    /// When the list rebuilds next because a pending send's status changes with time alone
    pending_send_refresh_at: Option<u64>,
    scan_actor: Option<Addr<WalletScanActor>>,
    scan_generation: WalletScanGeneration,
    pending_broadcasts: std::collections::VecDeque<bdk_wallet::Update>,
    payjoin_phase: PayjoinPhase,

    /// Relays and timeout every Payjoin session this wallet starts or resumes runs with
    payjoin_config: PayjoinConfig,

    /// The single owner of the wallet's Payjoin session record, shared with the negotiating
    /// child so every read-check-write on the record takes the same lock
    payjoin_store: PayjoinSessionPersister,

    // cached values, source of truth is the redb database saved with wallet metadata
    last_scan_finished: Option<Duration>,
    last_height_fetched: Option<(Duration, usize)>,
    height_refreshes_in_flight: HashMap<node::NodeRefreshKey, node::HeightRefreshInFlight>,

    /// A node failure came while built-in Tor was connecting, so the wallet waits for Tor and
    /// tries again before telling the user
    node_failure_awaits_tor: bool,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(crate) enum ActorState {
    Initial,
    PerformingIncrementalScan,
    PerformingFullScan(FullScanType),

    SyncScanComplete,
    IncrementalScanComplete,

    FullScanComplete(FullScanType),

    FailedFullScan(FullScanType),
    FailedIncrementalScan,
    FailedSyncScan,
}

/// The wallet actor's single owner for an in-progress Payjoin send
///
/// The persisted session record survives restarts, while this phase says whether this actor
/// already owns that record. Startup recovery, the send gate and late negotiation results all
/// check it, so one session can never dispatch a second negotiation or terminal broadcast.
/// The status the send screens show is derived from it, see `PayjoinPhase::status`
#[derive(Debug, Default)]
enum PayjoinPhase {
    /// No Payjoin work is running, a stored session record may still need recovery
    #[default]
    Idle,

    /// Negotiation stopped but the saved log still describes a live session
    UnsavedFallback { session_id: PayjoinSessionId, reason: FallbackReason },

    /// A child actor is negotiating with the receiver
    Negotiating(PayjoinNegotiation),

    /// The committed terminal transaction is being broadcast and applied to the wallet
    Broadcasting(PayjoinBroadcast),

    /// A confirmed conflict needs a wallet write permit before recovery can settle it
    WaitingForWrites(PayjoinSessionId),

    /// Recheck the saved record after the write hold without exposing a temporary idle status
    RetryingCleanup(PayjoinSessionId),

    /// Hold the same broadcast and any result while deletion is pending
    Quiesced { broadcast: PayjoinBroadcast, completed: Option<Box<Result<BdkTransaction, Error>>> },

    /// The last session's terminal transaction was broadcast and its record cleared; no
    /// Payjoin work is running
    Completed(PayjoinCompletion),
}

#[derive(Debug)]
struct PayjoinNegotiation {
    session_id: PayjoinSessionId,
    deadline: PayjoinDeadline,
    actor: Addr<PayjoinActor>,
    shutdown: Option<Produces<Result<Option<TerminalTransaction>, WalletDataError>>>,
}

impl From<FallbackReason> for SendFlowErrorAlert {
    fn from(reason: FallbackReason) -> Self {
        match reason {
            FallbackReason::Automatic => Self::RecoveryStateNotSaved,
            FallbackReason::Cancelled => Self::PayjoinCancellationNotSaved,
        }
    }
}

impl PayjoinNegotiation {
    /// Keep the reply with the negotiation if the wallet's shutdown future is cancelled
    async fn shutdown_result(&mut self) -> Result<Option<TerminalTransaction>, String> {
        let Some(reply) = &mut self.shutdown else {
            return Ok(None);
        };

        let result = reply.await;
        self.shutdown = None;
        result.map_err(|error| error.to_string())?.map_err(|error| error.to_string())
    }
}

/// Only the gate that scheduled this broadcast has already reported its uncertainty
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefusalWarning {
    Wallet,
    SendGate,
}

#[derive(Debug, Clone)]
struct PayjoinBroadcast {
    session_id: PayjoinSessionId,
    txid: Txid,
    kind: PayjoinTransactionKind,
    refusal_warning: RefusalWarning,
}

impl PayjoinBroadcast {
    fn new(session_id: PayjoinSessionId, txid: Txid, kind: PayjoinTransactionKind) -> Self {
        Self { session_id, txid, kind, refusal_warning: RefusalWarning::Wallet }
    }
}

/// A session's broadcast terminal transaction and what it cost the wallet in fees
#[derive(Debug, Clone)]
struct PayjoinCompletion {
    broadcast: PayjoinBroadcast,
    fee_paid: Option<PayjoinFeePaid>,
}

impl PayjoinPhase {
    fn session_id(&self) -> Option<&PayjoinSessionId> {
        match self {
            Self::Idle => None,
            Self::WaitingForWrites(id)
            | Self::RetryingCleanup(id)
            | Self::UnsavedFallback { session_id: id, .. } => Some(id),
            Self::Negotiating(negotiation) => Some(&negotiation.session_id),
            Self::Broadcasting(payment)
            | Self::Quiesced { broadcast: payment, .. }
            | Self::Completed(PayjoinCompletion { broadcast: payment, .. }) => {
                Some(&payment.session_id)
            }
        }
    }

    /// Whether no Payjoin work is running, so a new session or a stored record's recovery
    /// may start
    const fn is_idle(&self) -> bool {
        matches!(self, Self::Idle | Self::Completed(_))
    }

    fn status(&self, store: &PayjoinSessionPersister) -> PayjoinStatus {
        match self {
            Self::Idle => match store.session() {
                Ok(None) => PayjoinStatus::NoPendingRecord,
                Ok(Some(record)) => {
                    PayjoinStatus::RecoveryRequired { session_id: Some(record.session_id) }
                }
                Err(error) => {
                    warn!("failed to read payjoin recovery status: {error}");
                    PayjoinStatus::RecoveryRequired { session_id: None }
                }
            },

            Self::WaitingForWrites(session_id) | Self::RetryingCleanup(session_id) => {
                PayjoinStatus::Settling { session_id: session_id.clone() }
            }

            Self::UnsavedFallback { session_id, .. } => {
                PayjoinStatus::RecoveryRequired { session_id: Some(session_id.clone()) }
            }

            Self::Negotiating(negotiation) => PayjoinStatus::Negotiating {
                session_id: negotiation.session_id.clone(),
                expires_at_secs: negotiation.deadline.expires_at_secs(),
            },

            Self::Broadcasting(broadcast) | Self::Quiesced { broadcast, .. } => {
                PayjoinStatus::Broadcasting {
                    session_id: broadcast.session_id.clone(),
                    txid: Arc::new(broadcast.txid.into()),
                    kind: broadcast.kind,
                }
            }

            Self::Completed(PayjoinCompletion { broadcast, fee_paid }) => {
                PayjoinStatus::Completed {
                    session_id: broadcast.session_id.clone(),
                    txid: Arc::new(broadcast.txid.into()),
                    kind: broadcast.kind,
                    fee_paid: fee_paid.clone(),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq)]
pub(crate) struct WalletScanGeneration(u64);

impl WalletScanGeneration {
    const INITIAL: Self = Self(0);

    const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

#[async_trait::async_trait]
impl Actor for WalletActor {
    async fn started(&mut self, addr: Addr<Self>) -> ActorResult<()> {
        self.addr = addr.downgrade();
        self.spawn_scan_actor();
        self.watch_cached_medium();
        send!(addr.check_node_connection());

        // resume before handling any message, a queued resume would let a screen's first
        // status read run first and report no Payjoin while a stored session is pending
        self.resume_payjoin_session().await?;
        Produces::ok(())
    }

    async fn error(&mut self, error: ActorError) -> bool {
        error!("WalletActor Error: {error:?}");
        let error_string = error.to_string();

        // an error occurred, that wasn't a wallet error, send unknown error
        let Some(error) = error.downcast::<Error>().ok().map(|e| *e) else {
            warn!("Unknown wallet actor error: {error_string}");
            self.send(WalletManagerReconcileMessage::UnknownError);
            return false;
        };

        match error {
            Error::NodeConnectionFailed(error_string) => {
                self.report_node_connection_failed(error_string);
            }

            Error::SigningError(_) | Error::BroadcastError(_) | Error::PayjoinSessionError(_) => {
                self.send(WalletManagerReconcileMessage::SendFlowError(
                    SendFlowErrorAlert::SignAndBroadcast,
                ));
            }

            Error::GetConfirmDetailsError(_) => {
                warn!("Unable to get confirm details: {error}");
                self.send(WalletManagerReconcileMessage::SendFlowError(
                    SendFlowErrorAlert::ConfirmDetails,
                ));
            }

            _ => {
                self.send(WalletManagerReconcileMessage::WalletError(error));
            }
        }

        false
    }
}

impl WalletActor {
    pub async fn dispatch_metadata_action(
        &mut self,
        action: WalletManagerAction,
    ) -> ActorResult<()> {
        let Some(patch) = self.metadata_patch_for_action(action) else {
            return Produces::ok(());
        };

        if let Err(error) = self.apply_metadata_patch(patch) {
            self.send(WalletManagerReconcileMessage::WalletError(error));
        }

        Produces::ok(())
    }

    pub async fn set_wallet_type(
        &mut self,
        wallet_type: crate::wallet::metadata::WalletType,
    ) -> ActorResult<Result<(), Error>> {
        let result = self.apply_metadata_patch(WalletMetadataPatch::WalletType(wallet_type));
        if let Err(error) = &result {
            self.send(WalletManagerReconcileMessage::WalletError(error.clone()));
        }

        Produces::ok(result)
    }

    pub async fn validate_metadata(&mut self) -> ActorResult<Result<(), Error>> {
        if !self.wallet.metadata.name.trim().is_empty() {
            return Produces::ok(Ok(()));
        }

        let name = self.wallet.metadata.master_fingerprint.as_deref().map_or_else(
            || "Unnamed Wallet".to_string(),
            crate::wallet::fingerprint::Fingerprint::as_uppercase,
        );

        let result =
            self.apply_metadata_patch(WalletMetadataPatch::UserFacing(WalletUserMetadataPatch {
                name: Some(name),
                ..Default::default()
            }));
        if let Err(error) = &result {
            self.send(WalletManagerReconcileMessage::WalletError(error.clone()));
        }

        Produces::ok(result)
    }

    pub async fn mark_wallet_as_verified(&mut self) -> ActorResult<Result<(), Error>> {
        let result = self.apply_metadata_patch(WalletMetadataPatch::Verified(true));
        if let Err(error) = &result {
            self.send(WalletManagerReconcileMessage::WalletError(error.clone()));
        }

        Produces::ok(result)
    }

    pub async fn update_discovery_state(
        &mut self,
        discovery_state: crate::wallet::metadata::DiscoveryState,
    ) -> ActorResult<Result<(), Error>> {
        let result =
            self.apply_metadata_patch(WalletMetadataPatch::DiscoveryState(discovery_state));
        if let Err(error) = &result {
            self.send(WalletManagerReconcileMessage::WalletError(error.clone()));
        }

        Produces::ok(result)
    }

    fn metadata_patch_for_action(
        &self,
        action: WalletManagerAction,
    ) -> Option<WalletMetadataPatch> {
        let metadata = &self.wallet.metadata;

        let patch = match action {
            WalletManagerAction::UpdateName(name) => {
                WalletMetadataPatch::UserFacing(WalletUserMetadataPatch {
                    name: Some(name),
                    ..Default::default()
                })
            }
            WalletManagerAction::UpdateColor(color) => {
                WalletMetadataPatch::UserFacing(WalletUserMetadataPatch {
                    color: Some(color),
                    ..Default::default()
                })
            }
            WalletManagerAction::UpdateUnit(unit) => {
                WalletMetadataPatch::UserFacing(WalletUserMetadataPatch {
                    selected_unit: Some(unit),
                    ..Default::default()
                })
            }
            WalletManagerAction::UpdateFiatOrBtc(fiat_or_btc) => {
                WalletMetadataPatch::UserFacing(WalletUserMetadataPatch {
                    fiat_or_btc: Some(fiat_or_btc),
                    ..Default::default()
                })
            }
            WalletManagerAction::ToggleSensitiveVisibility => {
                WalletMetadataPatch::UserFacing(WalletUserMetadataPatch {
                    sensitive_visible: Some(!metadata.sensitive_visible),
                    ..Default::default()
                })
            }
            WalletManagerAction::ToggleDetailsExpanded => {
                WalletMetadataPatch::UserFacing(WalletUserMetadataPatch {
                    details_expanded: Some(!metadata.details_expanded),
                    ..Default::default()
                })
            }
            WalletManagerAction::ToggleFiatOrBtc => {
                WalletMetadataPatch::UserFacing(WalletUserMetadataPatch {
                    fiat_or_btc: Some(match metadata.fiat_or_btc {
                        crate::wallet::metadata::FiatOrBtc::Btc => {
                            crate::wallet::metadata::FiatOrBtc::Fiat
                        }
                        crate::wallet::metadata::FiatOrBtc::Fiat => {
                            crate::wallet::metadata::FiatOrBtc::Btc
                        }
                    }),
                    ..Default::default()
                })
            }
            WalletManagerAction::ToggleFiatBtcPrimarySecondary => {
                const ORDER: &[(crate::wallet::metadata::FiatOrBtc, crate::transaction::Unit); 4] =
                    &[
                        (crate::wallet::metadata::FiatOrBtc::Btc, crate::transaction::Unit::Btc),
                        (crate::wallet::metadata::FiatOrBtc::Fiat, crate::transaction::Unit::Btc),
                        (crate::wallet::metadata::FiatOrBtc::Btc, crate::transaction::Unit::Sat),
                        (crate::wallet::metadata::FiatOrBtc::Fiat, crate::transaction::Unit::Sat),
                    ];
                let current = (metadata.fiat_or_btc, metadata.selected_unit);
                let current_index = ORDER.iter().position(|option| option == &current)?;
                let (fiat_or_btc, selected_unit) = ORDER[(current_index + 1) % ORDER.len()];

                WalletMetadataPatch::UserFacing(WalletUserMetadataPatch {
                    fiat_or_btc: Some(fiat_or_btc),
                    selected_unit: Some(selected_unit),
                    ..Default::default()
                })
            }
            WalletManagerAction::ToggleShowLabels => {
                WalletMetadataPatch::UserFacing(WalletUserMetadataPatch {
                    show_labels: Some(!metadata.show_labels),
                    ..Default::default()
                })
            }
            WalletManagerAction::SelectCurrentWalletAddressType => {
                WalletMetadataPatch::DiscoveryState(
                    crate::wallet::metadata::DiscoveryState::ChoseAdressType,
                )
            }
            WalletManagerAction::OpenReceiveAddress
            | WalletManagerAction::CreateNewReceiveAddress
            | WalletManagerAction::CloseReceiveAddress(_)
            | WalletManagerAction::CancelPayjoin(_) => return None,
        };

        Some(patch)
    }

    fn apply_metadata_patch(&mut self, patch: WalletMetadataPatch) -> Result<(), Error> {
        let before = self.wallet.metadata.clone();

        let after = if self.wallet.uses_persistent_storage() {
            let result = Database::global()
                .wallets
                .patch_wallet_metadata(
                    &self.wallet.id,
                    self.wallet.network,
                    self.wallet.metadata.wallet_mode,
                    patch,
                )
                .map_err_str(Error::UnknownError)?;
            result.after
        } else {
            let mut after = before.clone();
            patch.apply_to(&mut after);
            after
        };

        self.wallet.metadata = after.clone();
        self.metadata.replace(after.clone());
        self.send_metadata_changed(&before, &after);

        if self.wallet.uses_persistent_storage() {
            CLOUD_BACKUP_MANAGER.handle_wallet_metadata_update(&before, &after);
        }

        Ok(())
    }

    fn send_metadata_changed(&self, before: &WalletMetadata, after: &WalletMetadata) {
        if before == after {
            return;
        }

        // the actor is the sole metadata writer, so a full snapshot over the ordered
        // reconcile channel cannot clobber a concurrent update and self-corrects the UI
        self.send(WalletManagerReconcileMessage::WalletMetadataChanged(Box::new(after.clone())));

        let ledger_state_changed = before.address_type != after.address_type
            || before.discovery_state != after.discovery_state
            || before.internal.performed_full_scan_at != after.internal.performed_full_scan_at;
        if ledger_state_changed {
            self.send_ledger_state(self.scan_status.read().clone());
        }
    }

    pub(crate) fn new_with_metadata(
        wallet: Wallet,
        reconciler: MessageSender<WalletManagerReconcileMessage>,
        scan_status: Arc<RwLock<WalletScanStatus>>,
        wallet_snapshot: Arc<RwLock<WalletSnapshot>>,
        metadata: Arc<LiveWalletMetadata>,
        payjoin_config: PayjoinConfig,
    ) -> Result<Self, crate::database::wallet_data::WalletDataError> {
        let db = WalletDataDb::new_or_existing(wallet.id.clone())?;

        Ok(Self::new_with_metadata_and_db(
            wallet,
            reconciler,
            scan_status,
            wallet_snapshot,
            db,
            metadata,
            payjoin_config,
        ))
    }

    pub(crate) fn new_with_metadata_and_db(
        mut wallet: Wallet,
        reconciler: MessageSender<WalletManagerReconcileMessage>,
        scan_status: Arc<RwLock<WalletScanStatus>>,
        wallet_snapshot: Arc<RwLock<WalletSnapshot>>,
        db: WalletDataDb,
        metadata: Arc<LiveWalletMetadata>,
        payjoin_config: PayjoinConfig,
    ) -> Self {
        let seed = rand::rng().random();
        wallet.metadata = metadata.read().clone();

        Self {
            addr: Default::default(),
            reconciler,
            seed,
            wallet: wallet.into(),
            node_client: None,
            last_scan_finished: None,
            last_height_fetched: None,
            height_refreshes_in_flight: HashMap::default(),
            node_failure_awaits_tor: false,
            state: ActorState::Initial,
            metadata,
            receive_address: ReceiveAddressSession::default(),
            scan_status,
            wallet_snapshot,
            transaction_watchers: HashMap::default(),
            quiesced_transaction_watchers: HashSet::default(),
            targeted_transaction_scans: Default::default(),
            receive_address_watcher: None,
            receive_address_refresh_timer: None,
            pending_send_refresh_at: None,
            scan_actor: None,
            scan_generation: WalletScanGeneration::INITIAL,
            pending_broadcasts: Default::default(),
            payjoin_phase: PayjoinPhase::default(),
            payjoin_config,
            payjoin_store: PayjoinSessionPersister::new(db.clone()),
            db,
        }
    }

    pub async fn balance(&mut self) -> ActorResult<Balance> {
        let balance = self.wallet.balance();
        Produces::ok(balance)
    }

    /// Resumes a persisted payjoin session from a previous app run, if one exists
    pub async fn resume_payjoin_session(&mut self) -> ActorResult<()> {
        if let Err(error) = self.save_stopped_payjoin() {
            error!("payjoin fallback is still unsaved: {error}");
            return Produces::ok(());
        }

        // a running negotiation or terminal broadcast already owns the stored record
        if !self.payjoin_phase.is_idle() {
            return Produces::ok(());
        }

        self.resume_stored_payjoin().await;
        Produces::ok(())
    }

    /// Recheck the stored commitment and current chain after a cancelled deletion
    pub(crate) async fn retry_payjoin_cleanup(
        &mut self,
        session_id: PayjoinSessionId,
    ) -> ActorResult<()> {
        if matches!(&self.payjoin_phase, PayjoinPhase::WaitingForWrites(id) if *id == session_id) {
            self.set_payjoin_phase(PayjoinPhase::RetryingCleanup(session_id));
            self.resume_stored_payjoin().await;

            // an absent or unreadable record started no work to take over the status
            if matches!(self.payjoin_phase, PayjoinPhase::RetryingCleanup(_)) {
                self.set_payjoin_phase(PayjoinPhase::Idle);
            }
        }

        Produces::ok(())
    }

    async fn resume_stored_payjoin(&mut self) {
        // start terminal work in this handler, a queued message would leave the phase idle
        // and let a second resume dispatch the same session again
        match resume_session(&self.payjoin_store, self.addr.clone(), &self.payjoin_config) {
            SessionResumption::None => {}

            SessionResumption::Resume(actor) => self.spawn_payjoin_actor(*actor),

            SessionResumption::BroadcastStoredProposal { session_id, proposal_tx } => {
                let kind = PayjoinTransactionKind::Proposal;
                self.start_payjoin_terminal_broadcast(session_id, proposal_tx, kind);
            }

            SessionResumption::SignRecoveredProposal { session_id, proposal_psbt, fallback_tx } => {
                self.recover_payjoin_success(session_id, proposal_psbt, fallback_tx).await;
            }

            SessionResumption::BroadcastFallback { session_id, fallback_tx } => {
                self.start_payjoin_fallback_broadcast(session_id, fallback_tx);
            }

            SessionResumption::Conflicting { session_id, candidates } => {
                if let Err(error) = self.settle_conflicting_originals(session_id, &candidates) {
                    let alert = match error {
                        Error::PayjoinInputsSpent => SendFlowErrorAlert::PayjoinInputsSpent,
                        _ => SendFlowErrorAlert::PayjoinUnresolved,
                    };

                    self.send(WalletManagerReconcileMessage::SendFlowError(alert));
                }
            }

            SessionResumption::Unresolved => self.send(
                WalletManagerReconcileMessage::SendFlowError(SendFlowErrorAlert::PayjoinUnresolved),
            ),
        }
    }

    /// Never replay a stopped negotiation while its fallback still needs saving
    fn save_stopped_payjoin(&mut self) -> Result<(), WalletDataError> {
        let PayjoinPhase::UnsavedFallback { session_id, reason } = &self.payjoin_phase else {
            return Ok(());
        };

        if let Err(error) = self.payjoin_store.retry_fallback(session_id) {
            self.send(WalletManagerReconcileMessage::SendFlowError((*reason).into()));
            return Err(error);
        }

        self.set_payjoin_phase(PayjoinPhase::Idle);
        Ok(())
    }

    /// Release a stopped negotiation while retaining its recovery record
    pub async fn payjoin_fallback_not_saved(
        &mut self,
        session_id: PayjoinSessionId,
        reason: FallbackReason,
    ) -> ActorResult<()> {
        if let PayjoinPhase::Negotiating(negotiation) = &self.payjoin_phase
            && negotiation.session_id == session_id
        {
            self.set_payjoin_phase(PayjoinPhase::UnsavedFallback { session_id, reason });
            self.send(WalletManagerReconcileMessage::SendFlowError(reason.into()));
        }

        Produces::ok(())
    }

    fn report_payjoin_error(&self, msg: String) {
        self.send(WalletManagerReconcileMessage::WalletError(Error::PayjoinSessionError(msg)));
    }

    /// The Payjoin status for a screen's initial snapshot, later changes arrive as
    /// `PayjoinStatusChanged`
    pub async fn payjoin_status(&mut self) -> ActorResult<PayjoinStatus> {
        Produces::ok(self.payjoin_phase.status(&self.payjoin_store))
    }

    /// Stop waiting for the receiver and broadcast the original now
    ///
    /// The receiver may already hold the signed original, so the payment itself cannot be
    /// aborted. The negotiating child commits the fallback and hands it back exactly as when
    /// its deadline passes, and this handler returns without waiting for it. Any other
    /// phase, or another session's id, only reports the current status
    ///
    /// A proposal the child accepted before the cancel reached it is still broadcast: the
    /// receiver has signed it, it pays the same amount, and the status names which one went out
    pub async fn cancel_payjoin(&mut self, session_id: PayjoinSessionId) -> ActorResult<()> {
        match &self.payjoin_phase {
            PayjoinPhase::Negotiating(negotiation) if negotiation.session_id == session_id => {
                send!(negotiation.actor.cancel_negotiation());
            }

            _ => {
                debug!("payjoin cancel for {session_id} has no negotiation to stop");
                self.publish_payjoin_status();
            }
        }

        Produces::ok(())
    }

    /// Move to `phase`, telling the screens when the status they show changes
    fn set_payjoin_phase(&mut self, phase: PayjoinPhase) {
        let previous = std::mem::replace(&mut self.payjoin_phase, phase);
        if matches!(previous, PayjoinPhase::Idle)
            && matches!(self.payjoin_phase, PayjoinPhase::Idle)
        {
            return;
        }

        let status = self.payjoin_phase.status(&self.payjoin_store);
        if matches!(previous, PayjoinPhase::Idle) || status != previous.status(&self.payjoin_store)
        {
            self.send(WalletManagerReconcileMessage::PayjoinStatusChanged(status));
        }
    }

    fn publish_payjoin_status(&self) {
        let status = self.payjoin_phase.status(&self.payjoin_store);
        self.send(WalletManagerReconcileMessage::PayjoinStatusChanged(status));
    }

    #[into_actor_result]
    pub async fn unlocked_trusted_spendable_balance(&mut self) -> Result<Amount, Error> {
        self.unlocked_trusted_spendable_balance_inner()
    }

    /// Read the live graph without starting transaction watchers or pending-send timers
    pub(crate) async fn portfolio_projection(
        &mut self,
        session: crate::manager::portfolio_manager::PortfolioSession,
        inventory: WalletMetadata,
        reply: flume::Sender<Option<crate::manager::portfolio_manager::Projection>>,
    ) -> ActorResult<()> {
        if !reply.is_disconnected() {
            let projection =
                crate::manager::portfolio_manager::project_open(session, &self.wallet, &inventory);
            let _ = reply.try_send(projection);
        }

        Produces::ok(())
    }

    #[act_zero_ext::into_actor_result]
    pub async fn transactions(&mut self) -> Vec<Transaction> {
        let pending_send = PendingSendContext::current(self.fee_bump_wallet());
        let transactions =
            Transaction::all_from_wallet(&self.wallet.bdk, Some(&self.db.labels), &pending_send);

        for tx in &transactions {
            if let Transaction::Unconfirmed(unconfirmed) = tx {
                send!(self.addr.start_transaction_watcher(unconfirmed.txid.0));
            }
        }

        let next_change = pending_send.next_change_at(&transactions);
        self.schedule_pending_send_refresh(next_change, pending_send.now());

        transactions
    }

    pub async fn wallet_scan_and_notify(&mut self, force_scan: bool) -> ActorResult<()> {
        self.wallet_scan_and_notify_with_node_check(force_scan, true).await
    }

    async fn wallet_scan_and_notify_with_node_check(
        &mut self,
        force_scan: bool,
        check_node: bool,
    ) -> ActorResult<()> {
        use WalletManagerReconcileMessage as Msg;
        debug!("wallet_scan_and_notify");

        let scan_progress_start = {
            let initial_balance =
                self.balance().await?.await.map_err_str(Error::WalletBalanceError)?;

            self.send(Msg::WalletBalanceChanged(initial_balance.into()));

            let initial_transactions =
                self.transactions().await?.await.map_err_str(Error::TransactionsRetrievalError)?;

            let progress_start = wallet_scan_progress_start(
                self.completed_initial_scan(),
                initial_transactions.is_empty(),
            );

            self.send(Msg::AvailableTransactions(initial_transactions));

            progress_start
        };

        // start the wallet scan in a background task
        self.start_wallet_scan_in_task(force_scan, scan_progress_start, check_node)
            .await?
            .await
            .map_err_str(Error::WalletScanError)?;

        Produces::ok(())
    }

    pub async fn start_wallet_scan_in_task(
        &mut self,
        force_scan: bool,
        progress_start: ScanProgressStart,
        check_node: bool,
    ) -> ActorResult<()> {
        debug!("start_wallet_scan");

        let completed_initial_scan = self.completed_initial_scan();

        if completed_initial_scan && should_skip_recent_scan(self.last_scan_finished(), force_scan)
        {
            debug!("skipping wallet scan, last scan was less than 15 seconds ago");
            self.send_scan_status(WalletScanStatus::Idle);
            return Produces::ok(());
        }

        if check_node {
            self.start_wallet_scan_after_node_connection(force_scan, progress_start);
            return Produces::ok(());
        }

        // perform that scanning in a background task
        let addr = self.addr.clone();
        match initial_scan_route(completed_initial_scan) {
            InitialScanRoute::Full => send!(addr.perform_full_scan()),
            InitialScanRoute::Incremental => send!(addr.perform_incremental_scan(progress_start)),
        }

        Produces::ok(())
    }

    fn start_wallet_scan_after_node_connection(
        &mut self,
        force_scan: bool,
        progress_start: ScanProgressStart,
    ) {
        let connection = self.deferred_node_connection();

        self.addr.send_fut_with(|addr| async move {
            if matches!(connection.await, Ok(Ok(()))) {
                send!(addr.start_wallet_scan_in_task(force_scan, progress_start, false));
            }
        });
    }

    pub async fn switch_private_wallet_to_new_address_type(
        &mut self,
        address_type: WalletAddressType,
    ) -> ActorResult<Result<(), Error>> {
        debug!("actor switch private wallet");

        let connection = self.deferred_node_connection();
        let (reply, receiver) = futures::channel::oneshot::channel();

        self.addr.send_fut_with(|addr| async move {
            let result = match connection.await {
                Ok(Ok(())) => call!(addr.apply_private_wallet_address_type_switch(address_type))
                    .await
                    .unwrap_or(Err(Error::ActorNotFound)),
                Ok(Err(error)) => Err(error),
                Err(_) => Err(Error::ActorNotFound),
            };

            let _ = reply.send(Produces::Value(result));
        });

        Ok(Produces::Deferred(receiver))
    }

    async fn apply_private_wallet_address_type_switch(
        &mut self,
        address_type: WalletAddressType,
    ) -> ActorResult<Result<(), Error>> {
        let result = self.apply_private_wallet_address_type_switch_inner(address_type).await;

        Produces::ok(result)
    }

    async fn apply_private_wallet_address_type_switch_inner(
        &mut self,
        address_type: WalletAddressType,
    ) -> Result<(), Error> {
        self.flush_broadcasts().map_err_str(Error::BroadcastError)?;
        let previous_metadata = self.wallet.metadata.clone();
        let switch_outcome = self.wallet.switch_private_wallet_to_new_address_type(address_type)?;
        self.finish_address_type_switch(switch_outcome, address_type, previous_metadata).await
    }

    pub async fn switch_descriptor_to_new_address_type(
        &mut self,
        descriptors: pubport::descriptor::Descriptors,
        address_type: WalletAddressType,
    ) -> ActorResult<Result<(), Error>> {
        debug!("actor switch pubkey descriptor wallet");

        let connection = self.deferred_node_connection();
        let (reply, receiver) = futures::channel::oneshot::channel();

        self.addr.send_fut_with(|addr| async move {
            let result = match connection.await {
                Ok(Ok(())) => {
                    call!(addr.apply_descriptor_address_type_switch(descriptors, address_type))
                        .await
                        .unwrap_or(Err(Error::ActorNotFound))
                }
                Ok(Err(error)) => Err(error),
                Err(_) => Err(Error::ActorNotFound),
            };

            let _ = reply.send(Produces::Value(result));
        });

        Ok(Produces::Deferred(receiver))
    }

    async fn apply_descriptor_address_type_switch(
        &mut self,
        descriptors: pubport::descriptor::Descriptors,
        address_type: WalletAddressType,
    ) -> ActorResult<Result<(), Error>> {
        let result =
            self.apply_descriptor_address_type_switch_inner(descriptors, address_type).await;

        Produces::ok(result)
    }

    async fn apply_descriptor_address_type_switch_inner(
        &mut self,
        descriptors: pubport::descriptor::Descriptors,
        address_type: WalletAddressType,
    ) -> Result<(), Error> {
        self.flush_broadcasts().map_err_str(Error::BroadcastError)?;
        let previous_metadata = self.wallet.metadata.clone();
        let switch_outcome =
            self.wallet.switch_descriptor_to_new_address_type(descriptors, address_type)?;
        self.finish_address_type_switch(switch_outcome, address_type, previous_metadata).await
    }

    async fn finish_address_type_switch(
        &mut self,
        switch_outcome: crate::wallet::AddressTypeSwitchOutcome,
        address_type: WalletAddressType,
        previous_metadata: WalletMetadata,
    ) -> Result<(), Error> {
        let patch = WalletMetadataPatch::AddressType(address_type_patch(
            address_type,
            switch_outcome.metadata,
            &previous_metadata,
        ));
        let mut target_metadata = previous_metadata.clone();
        patch.apply_to(&mut target_metadata);

        // publication already committed, so every live metadata owner must move forward
        self.wallet.metadata = target_metadata.clone();
        self.metadata.replace(target_metadata.clone());
        self.send_metadata_changed(&previous_metadata, &target_metadata);

        let mut failures = Vec::new();
        if let Some(source_detail) = switch_outcome.durability_error {
            failures.push(super::AddressTypeSwitchRecoveryFailure {
                stage: super::AddressTypeSwitchRecoveryStage::Durability,
                source_detail,
            });
        }
        if let Some(source_detail) = switch_outcome.store_reload_error {
            failures.push(super::AddressTypeSwitchRecoveryFailure {
                stage: super::AddressTypeSwitchRecoveryStage::StoreReload,
                source_detail,
            });
        }

        if switch_outcome.persistence.requires_metadata_commit() {
            match Database::global().wallets.replace_wallet_metadata(target_metadata.clone()) {
                Ok(_) => CLOUD_BACKUP_MANAGER
                    .handle_wallet_metadata_update(&previous_metadata, &target_metadata),
                Err(error) => failures.push(super::AddressTypeSwitchRecoveryFailure {
                    stage: super::AddressTypeSwitchRecoveryStage::Metadata,
                    source_detail: error.to_string(),
                }),
            }
        }

        if let Err(error) = self.restart_scan_after_address_type_switch().await {
            self.reset_scan_lifecycle_for_address_type_switch();
            failures.push(super::AddressTypeSwitchRecoveryFailure {
                stage: super::AddressTypeSwitchRecoveryStage::ScanRestart,
                source_detail: error.to_string(),
            });
        }

        if failures.is_empty() {
            return Ok(());
        }

        for failure in &failures {
            error!(
                "address type switch to {address_type} committed but {:?} recovery failed: {}",
                failure.stage, failure.source_detail
            );
        }

        Err(Error::AddressTypeSwitchCommittedWithRecoveryPending { address_type, failures })
    }

    #[into_actor_result]
    pub async fn txns_with_prices(&mut self) -> Result<Vec<(ConfirmedTransaction, Option<f32>)>> {
        let network = self.wallet.network;
        let fiat_currency = Database::global().global_config.selected_fiat_currency();

        let confirmed_transactions = self
            .do_transactions()
            .await
            .into_iter()
            .filter_map(|tx| match tx {
                Transaction::Confirmed(confirmed) => Some(confirmed),
                Transaction::Unconfirmed(_) => None,
            })
            .map(Arc::unwrap_or_clone)
            .collect::<Vec<_>>();

        let historical_prices_service = HistoricalPriceService::new();
        let txns_with_prices = historical_prices_service
            .get_prices_for_transactions(network, fiat_currency, confirmed_transactions)
            .await
            .map_err_str(Error::GetHistoricalPricesError)?;

        Ok(txns_with_prices)
    }

    pub async fn transaction_details(
        &mut self,
        tx_id: TxId,
    ) -> ActorResult<TransactionDetailsPresentation> {
        Produces::ok(self.transaction_details_presentation_for_tx_id(tx_id)?)
    }

    #[into_actor_result]
    pub(crate) async fn change_transaction_lock(
        &mut self,
        tx_id: TxId,
        change: SpendabilityChange,
    ) -> Result<TransactionLockState, Error> {
        let outpoints = self.current_wallet_unspent_outpoints_for_txid(tx_id.0);
        if outpoints.is_empty() {
            return Ok(TransactionLockState::None);
        }

        let spendable = self
            .db
            .labels
            .change_spendability(&outpoints, change)
            .map_err_str(Error::OutputLabelsError)?;
        LabelManager::new_with_db(self.db.clone()).mark_cloud_backup_dirty();

        Ok(if spendable { TransactionLockState::Unlocked } else { TransactionLockState::Locked })
    }

    #[into_actor_result]
    pub async fn transaction_lock_state(
        &mut self,
        tx_id: TxId,
    ) -> Result<TransactionLockState, Error> {
        let outpoints = self.current_wallet_unspent_outpoints_for_txid(tx_id.0);
        let state = self.lock_state_for_outpoints(&outpoints)?;

        Ok(state)
    }

    pub async fn shutdown(&mut self) -> ActorResult<()> {
        self.quiesce(None).await
    }

    /// Stop every child that can read or write persistent wallet state
    pub(crate) async fn quiesce_for_terminal_shutdown(
        &mut self,
        authority: crate::wallet_lifecycle::TerminalPayjoinPersistenceAuthority,
    ) -> ActorResult<()> {
        self.quiesce(Some(authority)).await
    }

    async fn quiesce(
        &mut self,
        terminal_payjoin_authority: Option<
            crate::wallet_lifecycle::TerminalPayjoinPersistenceAuthority,
        >,
    ) -> ActorResult<()> {
        debug!("shutdown wallet actor");
        let scan_generation = self.advance_scan_generation();
        let mut first_error = None;

        if let Some(scan_actor) = self.scan_actor.take()
            && let Err(error) = call!(scan_actor.shutdown(scan_generation)).await
        {
            first_error.get_or_insert_with(|| error.to_string());
            self.scan_actor = Some(scan_actor);
        }

        if let Some(watcher) = self.receive_address_watcher.take()
            && let Err(error) = call!(watcher.stop_watching()).await
        {
            first_error.get_or_insert_with(|| error.to_string());
            self.receive_address_watcher = Some(watcher);
        }
        self.stop_receive_address_refresh_timer();
        match terminal_payjoin_authority {
            Some(authority) => {
                let terminal = if let PayjoinPhase::Negotiating(negotiation) =
                    &mut self.payjoin_phase
                {
                    negotiation.shutdown.get_or_insert_with(|| {
                        call!(
                            negotiation.actor.cancel_and_fallback_for_terminal_shutdown(authority)
                        )
                    });
                    negotiation.shutdown_result().await
                } else if self.payjoin_phase.is_idle()
                    || matches!(self.payjoin_phase, PayjoinPhase::UnsavedFallback { .. })
                {
                    self.payjoin_store
                        .terminal_transaction_for_shutdown(&authority)
                        .map_err(|error| error.to_string())
                } else {
                    Ok(None)
                };

                match terminal {
                    Ok(Some(transaction)) => {
                        // keep node latency outside the destructive shutdown deadline
                        self.start_payjoin_terminal_broadcast(
                            transaction.session_id,
                            transaction.tx,
                            transaction.kind,
                        );
                    }

                    Ok(None) => {}
                    Err(error) => {
                        first_error.get_or_insert(error);
                    }
                }

                if let PayjoinPhase::Broadcasting(broadcast) = &self.payjoin_phase {
                    self.payjoin_phase =
                        PayjoinPhase::Quiesced { broadcast: broadcast.clone(), completed: None };
                }
            }

            None => {
                if let Err(error) = self.save_stopped_payjoin() {
                    first_error.get_or_insert_with(|| error.to_string());
                }

                if let PayjoinPhase::Negotiating(negotiation) = &self.payjoin_phase {
                    let actor = negotiation.actor.clone();
                    let session_id = negotiation.session_id.clone();

                    match call!(actor.cancel_and_fallback()).await {
                        Ok(Ok(Some(fallback))) => {
                            self.set_payjoin_phase(PayjoinPhase::Broadcasting(
                                PayjoinBroadcast::new(
                                    session_id,
                                    fallback.compute_txid(),
                                    PayjoinTransactionKind::Fallback,
                                ),
                            ));

                            if let Err(error) =
                                self.broadcast_payjoin_terminal_for_shutdown(fallback).await
                            {
                                self.set_payjoin_phase(PayjoinPhase::Idle);
                                first_error.get_or_insert_with(|| error.to_string());
                            }
                        }

                        Ok(Ok(None)) => {}

                        Ok(Err(error)) => {
                            // the child has stopped accepting replies even though the write failed
                            self.set_payjoin_phase(PayjoinPhase::UnsavedFallback {
                                session_id,
                                reason: FallbackReason::Automatic,
                            });

                            first_error.get_or_insert_with(|| error.to_string());
                        }

                        Err(error) => {
                            self.set_payjoin_phase(PayjoinPhase::Idle);
                            first_error.get_or_insert_with(|| error.to_string());
                        }
                    }
                }
            }
        }
        self.state = ActorState::Initial;
        self.quiesce_transaction_watchers(&mut first_error).await;

        self.send_scan_idle_status();

        if let Some(error) = first_error {
            return Err(error.into());
        }

        Produces::ok(())
    }

    async fn quiesce_transaction_watchers(&mut self, first_error: &mut Option<String>) {
        let transaction_watcher_ids = self.transaction_watchers.keys().copied().collect::<Vec<_>>();

        for tx_id in transaction_watcher_ids {
            let watcher = self
                .transaction_watchers
                .get(&tx_id)
                .expect("active watcher remains actor-owned")
                .clone();

            match call!(watcher.stop_watching()).await {
                Ok(()) => {
                    self.transaction_watchers.remove(&tx_id);
                    self.quiesced_transaction_watchers.insert(tx_id);
                }
                Err(error) => {
                    first_error.get_or_insert_with(|| error.to_string());
                }
            }
        }
    }

    /// Restore child services after a destructive request fails before termination
    pub(crate) async fn resume_after_failed_quiesce(&mut self) -> ActorResult<()> {
        if self.scan_actor.is_none() {
            self.spawn_scan_actor();
        }

        if let PayjoinPhase::Negotiating(negotiation) = &mut self.payjoin_phase {
            match negotiation.shutdown_result().await {
                Ok(Some(transaction)) => self.start_payjoin_terminal_broadcast(
                    transaction.session_id,
                    transaction.tx,
                    transaction.kind,
                ),
                Ok(None) => {}
                Err(error) => self.report_payjoin_error(error),
            }
        } else if let PayjoinPhase::Quiesced { broadcast, completed } = &mut self.payjoin_phase {
            let txid = broadcast.txid;
            let result = completed.take();
            self.payjoin_phase = PayjoinPhase::Broadcasting(broadcast.clone());

            if let Some(result) = result {
                self.finish_payjoin_broadcast(txid, *result).await?;
            }
        } else {
            self.resume_payjoin_session().await?;
        }

        self.resume_receive_address_services();
        self.resume_transaction_watchers().await?;

        send!(self.addr.check_node_connection());
        Produces::ok(())
    }

    async fn resume_transaction_watchers(&mut self) -> ActorResult<()> {
        let retained_watcher_ids = self.transaction_watchers.keys().copied().collect::<Vec<_>>();
        for tx_id in retained_watcher_ids {
            let watcher = self
                .transaction_watchers
                .get(&tx_id)
                .expect("retained watcher remains actor-owned")
                .clone();

            if !matches!(call!(watcher.is_watching()).await, Ok(true)) {
                self.transaction_watchers.remove(&tx_id);
                self.quiesced_transaction_watchers.insert(tx_id);
            }
        }

        let transaction_watcher_ids =
            self.quiesced_transaction_watchers.iter().copied().collect::<Vec<_>>();

        for tx_id in transaction_watcher_ids {
            self.start_transaction_watcher(tx_id).await?;
            self.quiesced_transaction_watchers.remove(&tx_id);
        }

        Produces::ok(())
    }

    async fn perform_full_scan(&mut self) -> ActorResult<()> {
        if !matches!(self.state, ActorState::Initial | ActorState::FailedFullScan(_)) {
            debug!("already performing scanning or scanned skipping ({:?})", self.state);

            return Produces::ok(());
        }

        debug!("starting full scan");
        let scan_actor = self.scan_actor();
        send!(scan_actor.start_full_scan(self.scan_generation, ScanProgressStart::Immediate));

        Produces::ok(())
    }

    fn lock_state_for_outpoints(
        &self,
        outpoints: &[OutPoint],
    ) -> Result<TransactionLockState, Error> {
        if outpoints.is_empty() {
            return Ok(TransactionLockState::None);
        }

        let locked_outpoints =
            self.db.labels.locked_output_outpoints().map_err_str(Error::OutputLabelsError)?;
        Ok(lock_state_for_outpoints(outpoints, &locked_outpoints))
    }

    fn unlocked_trusted_spendable_balance_inner(&self) -> Result<Amount, Error> {
        let spendable = self.wallet.balance().0.trusted_spendable();
        let locked_outpoints =
            self.db.labels.locked_output_outpoints().map_err_str(Error::OutputLabelsError)?;

        let chain_tip_height = self.wallet.bdk.local_chain().tip().height();
        let locked_amount = self
            .wallet
            .bdk
            .list_unspent()
            .filter(|output| locked_outpoints.contains(&output.outpoint))
            .filter(|output| {
                let is_coinbase = self
                    .wallet
                    .bdk
                    .get_tx(output.outpoint.txid)
                    .is_some_and(|tx| tx.tx_node.tx.is_coinbase());

                trusted_spendable_output(output, is_coinbase, chain_tip_height)
            })
            .fold(Amount::ZERO, |total, output| total + output.txout.value);

        Ok(unlocked_spendable_amount(spendable, locked_amount))
    }

    fn locked_output_outpoints(&self) -> Result<Vec<OutPoint>, Error> {
        let outpoints = self
            .db
            .labels
            .locked_output_outpoints()
            .map_err_str(Error::OutputLabelsError)?
            .into_iter()
            .collect();

        Ok(outpoints)
    }

    fn automatic_spend_policy(&self) -> Result<SpendPolicy, Error> {
        let locked_outpoints = self.locked_output_outpoints()?;

        Ok(SpendPolicy::from_wallet_outputs(self.wallet.bdk.list_unspent(), locked_outpoints))
    }

    fn reject_locked_outpoints(&self, outpoints: &[OutPoint]) -> Result<(), Error> {
        let locked_outpoints =
            self.db.labels.locked_output_outpoints().map_err_str(Error::OutputLabelsError)?;

        reject_locked_selected_outpoints(outpoints, &locked_outpoints)
    }

    /// Perform a full scan with a user-supplied gap limit to recover missed addresses.
    pub async fn perform_rescan_full_scan(&mut self, gap_limit: u32) -> ActorResult<()> {
        debug!("perform_rescan_full_scan with gap_limit={gap_limit}");

        let connection = self.deferred_node_connection();
        self.addr.send_fut_with(|addr| async move {
            if matches!(connection.await, Ok(Ok(()))) {
                send!(addr.start_rescan_full_scan_after_node_connection(gap_limit));
            }
        });

        Produces::ok(())
    }

    async fn start_rescan_full_scan_after_node_connection(
        &mut self,
        gap_limit: u32,
    ) -> ActorResult<()> {
        let scan_actor = self.scan_actor();
        send!(scan_actor.start_rescan(gap_limit, self.scan_generation));

        Produces::ok(())
    }

    async fn prepare_progressive_scan(
        &mut self,
        request_order: ScanRequestOrder,
        generation: WalletScanGeneration,
    ) -> ActorResult<Option<PreparedProgressiveScan>> {
        if !should_accept_wallet_scan_generation(self.scan_generation, generation) {
            debug!("skipping stale progressive scan preparation for generation {generation:?}");
            return Produces::ok(None);
        }

        let node_client = self.node_client()?.clone();

        let full_scan_request = match request_order {
            ScanRequestOrder::Standard => self.wallet.bdk.start_full_scan().build(),
            ScanRequestOrder::ReceivePriority => self.wallet.start_receive_prioritized_full_scan(),
        };

        let graph = self.wallet.bdk.tx_graph().clone();
        let last_revealed_indices = self.wallet.bdk.spk_index().last_revealed_indices();

        Produces::ok(Some(PreparedProgressiveScan {
            node_client,
            graph,
            full_scan_request,
            last_revealed_indices,
        }))
    }

    async fn perform_incremental_scan(
        &mut self,
        progress_start: ScanProgressStart,
    ) -> ActorResult<()> {
        debug!("starting incremental scan");

        let scan_actor = self.scan_actor();
        send!(scan_actor.start_incremental_scan(self.scan_generation, progress_start));

        Produces::ok(())
    }

    async fn handle_wallet_scan_event(&mut self, event: WalletScanEvent) -> ActorResult<()> {
        if !should_accept_wallet_scan_generation(self.scan_generation, event.generation()) {
            debug!(
                "dropping stale wallet scan event for generation {:?}; current generation {:?}",
                event.generation(),
                self.scan_generation
            );
            return Produces::ok(());
        }

        match event.into_kind() {
            WalletScanEventKind::FullScanStarted(scan_type) => {
                self.state = ActorState::PerformingFullScan(scan_type);
                self.send_initial_scan_active_ledger_state(scan_type.phase());
            }
            WalletScanEventKind::IncrementalScanStarted => {
                self.state = ActorState::PerformingIncrementalScan;
                self.send_initial_scan_active_ledger_state(WalletScanPhase::Incremental);
            }
            WalletScanEventKind::FullScanPrepareFailed(scan_type) => {
                self.state =
                    state_after_full_scan_prepare_failed(scan_type, self.completed_initial_scan());
            }
            WalletScanEventKind::IncrementalScanPrepareFailed => {
                self.state = ActorState::FailedIncrementalScan;
            }
            WalletScanEventKind::StatusChanged(status) => {
                self.send_scan_status_for_lifecycle_event(status);
            }
            WalletScanEventKind::PartialUpdate(scan_update) => {
                self.handle_progressive_scan_update(scan_update);
            }
            WalletScanEventKind::FlushUi => {
                self.flush_progressive_scan_ui().await;
            }
            WalletScanEventKind::FullScanFinished { scan_type, result } => {
                self.handle_full_scan_complete(result, scan_type).await?;
            }
            WalletScanEventKind::IncrementalScanFinished { result } => {
                self.handle_incremental_scan_complete(result).await?;
            }
        }

        Produces::ok(())
    }

    fn handle_progressive_scan_update(&mut self, scan_update: ScanUpdate<KeychainKind>) {
        if let Err(error) = self.apply_progressive_scan_update(scan_update) {
            error!("Failed to apply progressive scan update: {error}");
            self.send(WalletManagerReconcileMessage::WalletError(Error::WalletScanError(format!(
                "failed to apply progressive scan update: {error}"
            ))));
        }
    }

    fn apply_progressive_scan_update(
        &mut self,
        scan_update: ScanUpdate<KeychainKind>,
    ) -> Result<()> {
        if scan_update.is_empty() {
            return Ok(());
        }

        self.apply_scan_update(progressive_scan_update_response(scan_update))
    }

    fn apply_scan_update(&mut self, update: impl Into<bdk_wallet::Update>) -> Result<()> {
        self.flush_broadcasts()?;
        self.commit_graph_update(update.into(), ActorWallet::persist)
    }

    fn flush_broadcasts(&mut self) -> Result<()> {
        while let Some(update) = self.pending_broadcasts.front().cloned() {
            self.commit_graph_update(update, ActorWallet::persist)?;
            self.pending_broadcasts.pop_front();
        }

        Ok(())
    }

    async fn flush_progressive_scan_ui(&mut self) {
        let balance = self.wallet.balance();
        self.send(WalletManagerReconcileMessage::WalletBalanceChanged(balance.into()));

        let transactions = self.do_transactions().await;
        self.send(WalletManagerReconcileMessage::UpdatedTransactions(transactions));
    }

    /// Runs a scan stopped by a route change again on the new route
    ///
    /// The restart waits until a route is available, since turning Tor on blocks connections
    /// briefly, and then reconnects so the node client is rebuilt on the new route
    fn rescan_after_route_change(&mut self, error: &NodeError, scan: RunningScan) {
        if !error.is_route_changed() {
            return;
        }

        debug!("scan stopped because the route changed, scanning again on the new route");
        self.addr.send_fut_with(|addr| async move {
            crate::tor::usable_route().await;

            match scan {
                RunningScan::Full(FullScanType::Rescan(gap_limit)) => {
                    send!(addr.perform_rescan_full_scan(gap_limit));
                }

                RunningScan::Full(FullScanType::Full) | RunningScan::Incremental => {
                    send!(addr.start_wallet_scan_in_task(true, ScanProgressStart::Immediate, true));
                }
            }
        });
    }

    async fn handle_full_scan_complete(
        &mut self,
        full_scan_result: Result<FullScanResponse<KeychainKind>, NodeError>,
        full_scan_type: FullScanType,
    ) -> ActorResult<()> {
        debug!("applying full scan result for {full_scan_type:?}");

        match full_scan_result {
            Ok(full_scan_result) => {
                self.apply_scan_update(full_scan_result)?;
            }
            Err(error) => {
                self.state = ActorState::FailedFullScan(full_scan_type);
                self.send_scan_idle_status();
                self.rescan_after_route_change(&error, RunningScan::Full(full_scan_type));
                return Err(error.into());
            }
        }

        let metadata_result = if full_scan_updates_initial_metadata(full_scan_type) {
            let now = jiff::Timestamp::now().as_second() as u64;
            self.record_full_scan_performed(now)
        } else {
            Ok(())
        }
        .and_then(|()| self.save_last_scan_finished());

        if let Err(error) = metadata_result {
            self.state = ActorState::FailedFullScan(full_scan_type);
            self.send_scan_idle_status();
            return Err(error.into());
        }

        self.notify_scan_complete().await?;

        self.state = ActorState::FullScanComplete(full_scan_type);
        self.send_scan_idle_status();

        Produces::ok(())
    }

    async fn handle_incremental_scan_complete(
        &mut self,
        scan_result: Result<FullScanResponse<KeychainKind>, NodeError>,
    ) -> ActorResult<()> {
        let sync_result = match scan_result {
            Ok(sync_result) => sync_result,
            Err(error) => {
                self.state = ActorState::FailedIncrementalScan;
                self.send_scan_idle_status();
                self.rescan_after_route_change(&error, RunningScan::Incremental);
                return Err(error.into());
            }
        };

        self.apply_scan_update(sync_result)?;
        if let Err(error) = self.save_last_scan_finished() {
            self.state = ActorState::FailedIncrementalScan;
            self.send_scan_idle_status();
            return Err(error.into());
        }

        self.notify_scan_complete().await?;
        self.state = ActorState::IncrementalScanComplete;
        self.send_scan_idle_status();

        Produces::ok(())
    }

    /// Mark the wallet as scanned
    /// Notify the frontend that the wallet scan is complete
    /// Ssend the wallet balance and transaction
    async fn notify_scan_complete(&mut self) -> ActorResult<()> {
        use WalletManagerReconcileMessage as Msg;

        // reload the wallet from the file storage
        self.reload_wallet();
        self.update_visible_receive_address_payment_status(None);

        // get and send wallet balance
        let balance = self.balance().await?.await.map_err_str(Error::WalletBalanceError)?;

        debug!("sending wallet balance: {balance:?}");
        self.send(Msg::WalletBalanceChanged(balance.into()));

        // get and send transactions
        let transactions: Vec<Transaction> =
            self.transactions().await?.await.map_err_str(Error::TransactionsRetrievalError)?;

        self.send(Msg::ScanComplete(transactions));
        self.prune_settled_unsigned_transactions();

        Produces::ok(())
    }

    // reload the persisted wallet from the local file storage, for some reason
    // the balance is not updated after the second full scan if I don't reload
    // the wallet from the file storage
    fn reload_wallet(&mut self) {
        if !self.wallet.uses_persistent_storage() {
            return;
        }

        match Wallet::try_load_persisted(self.wallet.id.clone(), self.wallet.metadata.target()) {
            Ok(mut wallet) => {
                wallet.retain_change_reservations(&self.wallet);
                // the actor owns metadata; reloading BDK state must not replace it with a stale row
                wallet.metadata = self.wallet.metadata.clone();
                self.wallet = wallet.into();
            }
            Err(error) => error!("failed to reload wallet: {error:?}"),
        }
    }

    fn last_scan_finished(&mut self) -> Option<Duration> {
        if let Some(last_scan_finished) = self.last_scan_finished {
            return Some(last_scan_finished);
        }

        let last_scan_finished = self.wallet.metadata.internal.last_scan_finished;
        self.last_scan_finished = last_scan_finished;

        last_scan_finished
    }

    fn save_last_scan_finished(&mut self) -> Result<(), Error> {
        let now = UNIX_EPOCH.elapsed().unwrap_or_default();

        self.apply_metadata_patch(WalletMetadataPatch::Internal(WalletInternalMetadataPatch {
            last_scan_finished: Some(now),
            ..Default::default()
        }))?;
        self.last_scan_finished = Some(now);

        Ok(())
    }

    fn record_full_scan_performed(&mut self, completed_at: u64) -> Result<(), Error> {
        self.apply_metadata_patch(WalletMetadataPatch::Internal(WalletInternalMetadataPatch {
            performed_full_scan_at: Some(completed_at),
            ..Default::default()
        }))?;

        Ok(())
    }

    fn completed_initial_scan(&self) -> bool {
        self.wallet.metadata.internal.performed_full_scan_at.is_some()
    }

    fn ensure_ledger_ready_for_spend(&self) -> Result<(), Error> {
        if !self.pending_broadcasts.is_empty() {
            return Err(Error::BroadcastError(
                "a broadcast wallet update is pending, sync before spending".into(),
            ));
        }

        ledger_ready_for_spend(self.completed_initial_scan())
    }
}

fn address_type_patch(
    address_type: WalletAddressType,
    switch_metadata: AddressTypeSwitchMetadata,
    previous_metadata: &WalletMetadata,
) -> WalletAddressTypePatch {
    WalletAddressTypePatch {
        address_type,
        discovery_state: crate::wallet::metadata::DiscoveryState::ChoseAdressType,
        origin: switch_metadata.origin.or_else(|| previous_metadata.origin.clone()),
        master_fingerprint: switch_metadata
            .master_fingerprint
            .or_else(|| previous_metadata.master_fingerprint.clone()),
    }
}

fn elapsed_secs_since(earlier: Duration) -> u64 {
    let now = UNIX_EPOCH.elapsed().unwrap_or(earlier);
    now.saturating_sub(earlier).as_secs()
}

fn progressive_scan_update_response(
    scan_update: ScanUpdate<KeychainKind>,
) -> FullScanResponse<KeychainKind> {
    FullScanResponse {
        chain_update: scan_update.chain_update,
        tx_update: scan_update.tx_update,
        last_active_indices: scan_update.last_active_indices,
    }
}

fn state_after_full_scan_prepare_failed(
    scan_type: FullScanType,
    completed_initial_scan: bool,
) -> ActorState {
    if !completed_initial_scan {
        return ActorState::Initial;
    }

    ActorState::FailedFullScan(scan_type)
}

fn reset_scan_lifecycle_state_for_address_type_switch(state: &mut ActorState) {
    *state = ActorState::Initial;
}

fn wallet_scan_progress_start(
    completed_initial_scan: bool,
    cached_transactions_empty: bool,
) -> ScanProgressStart {
    if !completed_initial_scan {
        return ScanProgressStart::Immediate;
    }

    if cached_transactions_empty {
        return ScanProgressStart::Delayed(EMPTY_WALLET_SCAN_PROGRESS_DELAY);
    }

    ScanProgressStart::Delayed(RETURNING_WALLET_SCAN_PROGRESS_DELAY)
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum InitialScanRoute {
    Full,
    Incremental,
}

fn initial_scan_route(completed_initial_scan: bool) -> InitialScanRoute {
    if completed_initial_scan {
        return InitialScanRoute::Incremental;
    }

    InitialScanRoute::Full
}

fn should_skip_recent_scan(last_scan_finished: Option<Duration>, force_scan: bool) -> bool {
    if force_scan {
        return false;
    }

    last_scan_finished.is_some_and(|last_scan| elapsed_secs_since(last_scan) < 15)
}

const fn full_scan_updates_initial_metadata(full_scan_type: FullScanType) -> bool {
    should_update_full_scan_metadata(full_scan_type)
}

fn should_accept_wallet_scan_generation(
    current_generation: WalletScanGeneration,
    event_generation: WalletScanGeneration,
) -> bool {
    current_generation == event_generation
}

fn ledger_ready_for_spend(completed_initial_scan: bool) -> Result<(), Error> {
    if completed_initial_scan {
        return Ok(());
    }

    Err(Error::InitialScanIncomplete)
}

impl WalletActor {
    fn send(&self, msg: WalletManagerReconcileMessage) {
        match &msg {
            WalletManagerReconcileMessage::WalletBalanceChanged(balance) => {
                self.wallet_snapshot.write().balance = balance.as_ref().clone();
            }
            WalletManagerReconcileMessage::AvailableTransactions(transactions)
            | WalletManagerReconcileMessage::ScanComplete(transactions)
            | WalletManagerReconcileMessage::UpdatedTransactions(transactions) => {
                self.wallet_snapshot.write().transactions = transactions.clone();
            }
            _ => {}
        }

        if self.reconciler.send_checked(msg).is_err() {
            warn!("wallet manager reconciler dropped");
        }
    }

    fn send_scan_status(&self, status: WalletScanStatus) {
        *self.scan_status.write() = status.clone();

        self.send_ledger_state(status.clone());
        self.send(WalletManagerReconcileMessage::WalletScanStatusChanged(status));
    }

    fn send_scan_status_for_lifecycle_event(&self, status: WalletScanStatus) {
        if status == WalletScanStatus::Idle {
            self.send_scan_idle_status();
            return;
        }

        self.send_scan_status(status);
    }

    fn send_scan_idle_status(&self) {
        self.send_initial_scan_idle_ledger_state();
        self.send_scan_status(WalletScanStatus::Idle);
    }

    fn send_initial_scan_active_ledger_state(&self, phase: WalletScanPhase) {
        if self.completed_initial_scan() {
            return;
        }

        self.send_ledger_state(WalletScanStatus::ScanningPendingProgress(phase));
    }

    fn send_initial_scan_idle_ledger_state(&self) {
        if self.completed_initial_scan() {
            return;
        }

        self.send_ledger_state(WalletScanStatus::Idle);
    }

    fn send_ledger_state(&self, status: WalletScanStatus) {
        let state =
            WalletLedgerState::from_metadata_and_scan_status(&self.wallet.metadata, &status);
        self.send(WalletManagerReconcileMessage::LedgerStateChanged(state));
    }

    fn reset_scan_lifecycle_for_address_type_switch(&mut self) {
        let scan_generation = self.advance_scan_generation();

        if let Some(scan_actor) = &self.scan_actor {
            send!(scan_actor.shutdown(scan_generation));
        }

        reset_scan_lifecycle_state_for_address_type_switch(&mut self.state);
        self.last_scan_finished = None;
        self.last_height_fetched = None;
        self.send_scan_idle_status();
    }

    async fn restart_scan_after_address_type_switch(&mut self) -> ActorResult<()> {
        self.reset_scan_lifecycle_for_address_type_switch();

        // cached WalletManager instances do not rerun the UI scan trigger after route reset
        self.wallet_scan_and_notify_with_node_check(true, false).await?.await?;

        Produces::ok(())
    }

    fn advance_scan_generation(&mut self) -> WalletScanGeneration {
        self.scan_generation = self.scan_generation.next();
        self.targeted_transaction_scans.clear();
        self.scan_generation
    }

    fn scan_actor(&mut self) -> Addr<WalletScanActor> {
        if let Some(scan_actor) = &self.scan_actor {
            return scan_actor.clone();
        }

        self.spawn_scan_actor()
    }

    fn spawn_scan_actor(&mut self) -> Addr<WalletScanActor> {
        let scan_actor = spawn_actor(WalletScanActor::new(self.addr.clone()));
        self.watch_scan_actor_termination(scan_actor.clone());
        self.scan_actor = Some(scan_actor.clone());
        scan_actor
    }

    fn watch_scan_actor_termination(&self, scan_actor: Addr<WalletScanActor>) {
        let addr = self.addr.clone();
        self.addr.send_fut(async move {
            scan_actor.termination().await;
            send!(addr.clear_scan_actor_if_stopped(scan_actor));
        });
    }

    async fn clear_scan_actor_if_stopped(&mut self, stopped_scan_actor: Addr<WalletScanActor>) {
        if self.scan_actor.as_ref().is_some_and(|scan_actor| scan_actor == &stopped_scan_actor) {
            self.scan_actor = None;
        }
    }
}

impl Drop for WalletActor {
    fn drop(&mut self) {
        let _ = self.reconciler.send_checked(
            WalletManagerReconcileMessage::WalletScanStatusChanged(WalletScanStatus::Idle),
        );

        debug!("[DROP] Wallet Actor for {}", self.wallet.id);
    }
}

fn trusted_spendable_output(
    output: &LocalOutput,
    is_coinbase: bool,
    chain_tip_height: u32,
) -> bool {
    const _: () = assert!(COINBASE_MATURITY == cove_spend::output::COINBASE_MATURITY);
    let category = match output.chain_position {
        ChainPosition::Confirmed { anchor, .. } if is_coinbase => {
            Output::Coinbase { height: Some(anchor.block_id.height), tip: chain_tip_height }
        }
        ChainPosition::Confirmed { .. } => Output::Confirmed,
        ChainPosition::Unconfirmed { .. } if is_coinbase => {
            Output::Coinbase { height: None, tip: chain_tip_height }
        }
        ChainPosition::Unconfirmed { .. } => {
            Output::Unconfirmed { internal: output.keychain == KeychainKind::Internal }
        }
    };

    category.trusted()
}

fn unlocked_spendable_amount(spendable: Amount, locked_amount: Amount) -> Amount {
    Amount::from_sat(unlocked_balance(spendable.to_sat(), locked_amount.to_sat()))
}

fn lock_state_for_outpoints(
    outpoints: &[OutPoint],
    locked_outpoints: &HashSet<OutPoint>,
) -> TransactionLockState {
    if outpoints.is_empty() {
        return TransactionLockState::None;
    }

    let locked_count =
        outpoints.iter().filter(|outpoint| locked_outpoints.contains(outpoint)).count();

    match locked_count {
        0 => TransactionLockState::Unlocked,
        count if count == outpoints.len() => TransactionLockState::Locked,
        _ => TransactionLockState::Mixed,
    }
}

fn current_wallet_unspent_outpoints_for_txid(
    outputs: impl IntoIterator<Item = LocalOutput>,
    txid: Txid,
) -> Vec<OutPoint> {
    outputs
        .into_iter()
        .filter(|output| output.outpoint.txid == txid)
        .map(|output| output.outpoint)
        .collect()
}

fn selected_outpoints_include_locked(
    outpoints: &[OutPoint],
    locked_outpoints: &std::collections::HashSet<OutPoint>,
) -> bool {
    outpoints.iter().any(|outpoint| locked_outpoints.contains(outpoint))
}

fn reject_locked_selected_outpoints(
    outpoints: &[OutPoint],
    locked_outpoints: &std::collections::HashSet<OutPoint>,
) -> Result<(), Error> {
    if selected_outpoints_include_locked(outpoints, locked_outpoints) {
        return Err(Error::LockedOutputsSelected);
    }

    Ok(())
}

#[cfg(test)]
fn exclude_locked_outpoints<Cs>(
    tx_builder: &mut TxBuilder<'_, Cs>,
    locked_outpoints: Vec<OutPoint>,
) {
    tx_builder.unspendable(locked_outpoints);
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct SpendPolicy {
    unspendable: HashSet<OutPoint>,
}

impl SpendPolicy {
    fn from_wallet_outputs(
        outputs: impl IntoIterator<Item = LocalOutput>,
        locked_outpoints: impl IntoIterator<Item = OutPoint>,
    ) -> Self {
        let mut unspendable: HashSet<_> = locked_outpoints.into_iter().collect();

        // bdk checks maturity against the height used to build the transaction
        for output in outputs {
            if matches!(output.chain_position, ChainPosition::Unconfirmed { .. }) {
                let category =
                    Output::Unconfirmed { internal: output.keychain == KeychainKind::Internal };
                if !category.is_spendable(unspendable.contains(&output.outpoint)) {
                    unspendable.insert(output.outpoint);
                }
            }
        }

        Self { unspendable }
    }

    /// The same policy with `outpoints` spendable, for inputs a replacement must keep
    fn allowing(mut self, outpoints: &[OutPoint]) -> Self {
        for outpoint in outpoints {
            self.unspendable.remove(outpoint);
        }

        self
    }

    fn apply<Cs>(&self, tx_builder: &mut TxBuilder<'_, Cs>) {
        tx_builder.unspendable(self.unspendable.iter().copied().collect());
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    pub(crate) use super::payjoin_broadcast::test_support::drain_wallet_requests;
    use std::sync::Arc;

    use parking_lot::RwLock;

    use crate::{
        database::wallet_data::WalletDataDb,
        manager::{
            deferred_sender::MessageSender,
            wallet_manager::{WalletManagerReconcileMessage, WalletScanStatus, WalletSnapshot},
        },
        wallet::Wallet,
    };

    use super::WalletActor;

    impl WalletActor {
        pub(crate) fn new_with_db(
            wallet: Wallet,
            reconciler: MessageSender<WalletManagerReconcileMessage>,
            scan_status: Arc<RwLock<WalletScanStatus>>,
            wallet_snapshot: Arc<RwLock<WalletSnapshot>>,
            db: WalletDataDb,
        ) -> Self {
            let metadata = Arc::new(super::LiveWalletMetadata::new(wallet.metadata.clone()));

            Self::new_with_metadata_and_db(
                wallet,
                reconciler,
                scan_status,
                wallet_snapshot,
                db,
                metadata,
                super::PayjoinConfig::for_app(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        manager::wallet_manager::payjoin::{
            PayjoinIntent, PayjoinSessionId, PayjoinStatus, PayjoinTransactionKind, unix_now_secs,
        },
        router::UnsignedPaymentMode,
    };
    use act_zero::{runtimes::tokio::spawn_actor, *};
    use bdk_wallet::{
        KeychainKind, LocalOutput,
        chain::{BlockId, ChainPosition, ConfirmationBlockTime},
        miniscript::descriptor::DescriptorType,
        test_utils::{
            ReceiveTo, get_funded_wallet_wpkh, insert_checkpoint, receive_output,
            receive_output_in_latest_block, receive_output_to_address,
        },
    };
    use bip39::Mnemonic;
    use bitcoin::{
        Address as BdkAddress, Amount, BlockHash, Network, OutPoint, ScriptBuf,
        Transaction as BdkTransaction, TxIn, TxOut, Txid, absolute::LockTime, hashes::Hash as _,
        transaction::Version,
    };
    use cove_device::keychain::Keychain;
    use cove_tokio::FutureTimeoutExt as _;
    use cove_types::{
        fees::{FeeRateOption, FeeRateOptions, FeeSpeed},
        network::Network as CoveNetwork,
    };
    use parking_lot::RwLock;
    use std::{
        collections::HashSet,
        str::FromStr as _,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, UNIX_EPOCH},
    };
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpListener,
        sync::{Notify, oneshot},
        task::JoinHandle,
    };

    mod fake_node_scan;

    use crate::{
        database::wallet::WalletMetadataPatch,
        test_support::socks_proxy::{PROXY_ONLY_HOST, TorTest, closed_proxy_address},
        wallet::metadata::WalletMetadata,
    };

    use super::{
        ActorState, EMPTY_WALLET_SCAN_PROGRESS_DELAY, FullScanType, InitialScanRoute,
        RETURNING_WALLET_SCAN_PROGRESS_DELAY, ScanProgressStart, address_type_patch,
        full_scan_updates_initial_metadata, initial_scan_route, ledger_ready_for_spend,
        reset_scan_lifecycle_state_for_address_type_switch, should_accept_wallet_scan_generation,
        should_skip_recent_scan, trusted_spendable_output, wallet_scan_progress_start,
    };
    use crate::{
        database::wallet_data::{
            PayjoinAmounts, WalletDataDb,
            label::test_support::wallet_data_db_with_mismatched_output_table,
            test_support::new_test_wallet_data_db,
        },
        manager::{
            deferred_sender::MessageSender,
            wallet_manager::{
                TransactionLockState, WalletManagerReconcileMessage, WalletScanStatus,
                WalletSnapshot,
            },
        },
        node::Node,
        transaction_watcher::TransactionWatcherEvent,
        wallet::{
            Address, Wallet, WalletAddressType,
            approved_payment::{ApprovedPayment, SignedPayment},
            metadata::{WalletId, WalletType},
        },
    };

    type SingleOrMany =
        crate::manager::deferred_sender::SingleOrMany<WalletManagerReconcileMessage>;

    const TEST_MNEMONIC: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    struct LockedActorFixture {
        actor: super::WalletActor,
        locked: OutPoint,
        unlocked: OutPoint,
        _tmp: tempfile::TempDir,
    }

    struct TestEsploraNode {
        broadcast_requests: Arc<AtomicUsize>,
        requests: Arc<AtomicUsize>,
        height_requests: Arc<AtomicUsize>,
        transaction_requests: Arc<AtomicUsize>,
        server: JoinHandle<()>,
    }

    struct BroadcastEsploraNode {
        broadcast_requests: Arc<AtomicUsize>,
        server: JoinHandle<()>,
    }

    struct PendingBroadcastEsploraNode {
        broadcast_requests: Arc<AtomicUsize>,
        release: tokio::sync::watch::Sender<bool>,
        server: JoinHandle<()>,
    }

    async fn actor_value<T>(result: ActorResult<T>) -> T {
        result
            .expect("actor method should not fail")
            .await
            .expect("actor method should produce a value")
    }

    impl super::WalletActor {
        async fn in_memory_wallet_metadata(&mut self) -> ActorResult<WalletMetadata> {
            Produces::ok(self.wallet.metadata.clone())
        }

        async fn set_test_wallet_data_db(&mut self, db: WalletDataDb) -> act_zero::ActorResult<()> {
            self.use_test_wallet_data_db(db);

            act_zero::Produces::ok(())
        }

        /// Points the actor and its Payjoin session record at `db`
        fn use_test_wallet_data_db(&mut self, db: WalletDataDb) {
            self.payjoin_store =
                crate::manager::wallet_manager::payjoin::PayjoinSessionPersister::new(db.clone());
            self.db = db;
        }

        async fn set_last_height_fetched_for_test(
            &mut self,
            age: Duration,
            block_height: usize,
        ) -> ActorResult<()> {
            let now = UNIX_EPOCH.elapsed().unwrap_or_default();
            self.last_height_fetched = Some((now.saturating_sub(age), block_height));

            Produces::ok(())
        }

        async fn payjoin_result_held_for_test(&mut self) -> ActorResult<bool> {
            Produces::ok(matches!(
                self.payjoin_phase,
                super::PayjoinPhase::Quiesced { completed: Some(_), .. }
            ))
        }

        pub(crate) async fn payjoin_phase_is_idle_for_test(&mut self) -> ActorResult<bool> {
            Produces::ok(self.payjoin_phase.is_idle())
        }

        pub(crate) async fn payjoin_relays_for_test(&mut self) -> ActorResult<Vec<url::Url>> {
            Produces::ok(self.payjoin_config.relays().expect("test relay settings").attempt_order())
        }

        async fn cached_height_for_test(&mut self) -> ActorResult<Option<usize>> {
            Produces::ok(self.last_height_fetched().map(|(_, block_height)| block_height))
        }

        async fn actor_state_for_test(&mut self) -> ActorResult<ActorState> {
            Produces::ok(self.state)
        }

        async fn transaction_watcher_for_test(
            &mut self,
            tx_id: Txid,
        ) -> ActorResult<Option<Addr<crate::transaction_watcher::TransactionWatcher>>> {
            Produces::ok(self.transaction_watchers.get(&tx_id).cloned())
        }

        async fn finish_published_address_switch_with_reload_failure_for_test(
            &mut self,
            address_type: WalletAddressType,
        ) -> ActorResult<Result<(), crate::manager::wallet_manager::Error>> {
            let previous_metadata = self.wallet.metadata.clone();
            self.wallet.use_in_memory_placeholder_for_test();
            let outcome = crate::wallet::AddressTypeSwitchOutcome {
                metadata: crate::wallet::AddressTypeSwitchMetadata::default(),
                persistence: crate::wallet::AddressTypeSwitchPersistence::PublishedPersistent,
                durability_error: None,
                store_reload_error: Some("injected reload failure".to_string()),
            };
            let result =
                self.finish_address_type_switch(outcome, address_type, previous_metadata).await;

            Produces::ok(result)
        }

        async fn address_switch_metadata_owners_for_test(
            &mut self,
        ) -> ActorResult<(WalletMetadata, WalletMetadata, bool)> {
            Produces::ok((
                self.wallet.metadata.clone(),
                self.metadata.read().clone(),
                self.wallet.uses_persistent_storage(),
            ))
        }
    }

    fn local_output_with_outpoint(
        keychain: KeychainKind,
        chain_position: ChainPosition<ConfirmationBlockTime>,
        outpoint: OutPoint,
    ) -> LocalOutput {
        LocalOutput {
            outpoint,
            txout: TxOut { value: Amount::from_sat(1_000), script_pubkey: ScriptBuf::new() },
            keychain,
            is_spent: false,
            derivation_index: 0,
            chain_position,
        }
    }

    fn local_output(
        keychain: KeychainKind,
        chain_position: ChainPosition<ConfirmationBlockTime>,
    ) -> LocalOutput {
        local_output_with_outpoint(keychain, chain_position, OutPoint::null())
    }

    fn confirmed_position() -> ChainPosition<ConfirmationBlockTime> {
        ChainPosition::Confirmed {
            anchor: ConfirmationBlockTime {
                block_id: BlockId { height: 1, hash: BlockHash::all_zeros() },
                confirmation_time: 1,
            },
            transitively: None,
        }
    }

    fn unconfirmed_position() -> ChainPosition<ConfirmationBlockTime> {
        ChainPosition::Unconfirmed { first_seen: Some(1), last_seen: Some(1) }
    }

    fn outpoint(vout: u32) -> OutPoint {
        OutPoint { txid: Txid::from_byte_array([1; 32]), vout }
    }

    fn regtest_address() -> BdkAddress {
        "bcrt1q3qtze4ys45tgdvguj66zrk4fu6hq3a3v9pfly5"
            .parse::<BdkAddress<_>>()
            .expect("address parses")
            .require_network(Network::Regtest)
            .expect("address is regtest")
    }

    fn test_broadcast_transaction() -> BdkTransaction {
        BdkTransaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: Vec::new(),
            output: Vec::new(),
        }
    }

    fn test_scan_status() -> Arc<RwLock<WalletScanStatus>> {
        Arc::new(RwLock::new(WalletScanStatus::Idle))
    }

    fn test_wallet_snapshot(wallet: &Wallet) -> Arc<RwLock<WalletSnapshot>> {
        Arc::new(RwLock::new(WalletSnapshot::from_wallet(wallet)))
    }

    fn new_test_wallet_actor(
        wallet: Wallet,
        sender: flume::Sender<SingleOrMany>,
    ) -> super::WalletActor {
        crate::test_support::ensure_tokio_runtime();

        let wallet_snapshot = test_wallet_snapshot(&wallet);
        let metadata = Arc::new(super::LiveWalletMetadata::new(wallet.metadata.clone()));

        super::WalletActor::new_with_metadata(
            wallet,
            MessageSender::new(sender),
            test_scan_status(),
            wallet_snapshot,
            metadata,
            super::PayjoinConfig::for_app(),
        )
        .expect("actor is created")
    }

    fn test_keychain() -> &'static Keychain {
        crate::test_support::init_test_keychain();
        Keychain::global()
    }

    fn test_mnemonic() -> Mnemonic {
        Mnemonic::from_str(TEST_MNEMONIC).expect("test mnemonic is valid")
    }

    fn descriptor_pair_for_address_type(
        address_type: WalletAddressType,
    ) -> pubport::descriptor::Descriptors {
        let xpub = "xpub6CiKnWv7PPyyeb4kCwK4fidKqVjPfD9TP6MiXnzBVGZYNanNdY3mMvywcrdDc6wK82jyBSd95vsk26QujnJWPrSaPfYeyW7NyX37HHGtfQM";
        let descriptor = match address_type {
            WalletAddressType::NativeSegwit => {
                format!("wpkh([817e7be0/84h/0h/0h]{xpub}/<0;1>/*)")
            }
            WalletAddressType::WrappedSegwit => {
                format!("sh(wpkh([817e7be0/49h/0h/0h]{xpub}/<0;1>/*))")
            }
            WalletAddressType::Legacy => {
                format!("pkh([817e7be0/44h/0h/0h]{xpub}/<0;1>/*)")
            }
        };

        pubport::descriptor::Descriptors::try_from_line(&descriptor)
            .expect("descriptor pair parses")
    }

    fn spawn_test_wallet_actor(
        wallet: Wallet,
    ) -> (Addr<super::WalletActor>, flume::Receiver<SingleOrMany>) {
        let (sender, receiver) = flume::bounded(100);
        let actor = new_test_wallet_actor(wallet, sender);
        let addr = spawn_actor(actor);

        (addr, receiver)
    }

    fn persisted_preview_wallet(metadata: WalletMetadata) -> Wallet {
        crate::test_support::ensure_tokio_runtime();
        test_keychain();

        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);
        let wallet =
            Wallet::try_new_persisted_from_mnemonic_segwit(metadata, test_mnemonic(), None)
                .expect("test wallet is persisted");
        crate::database::Database::global()
            .wallets
            .save_new_wallet_metadata(wallet.metadata.clone())
            .expect("wallet metadata is persisted");

        wallet
    }

    fn persisted_wallet_metadata(metadata: &WalletMetadata) -> WalletMetadata {
        crate::database::Database::global()
            .wallets
            .get(&metadata.id, metadata.network, metadata.wallet_mode)
            .expect("wallet metadata loads")
            .expect("wallet metadata exists")
    }

    fn contains_wallet_scan_started(batch: &SingleOrMany) -> bool {
        match batch {
            SingleOrMany::Single(message) => wallet_scan_started(message),
            SingleOrMany::Many(messages) => messages.iter().any(wallet_scan_started),
        }
    }

    fn contains_node_connection_failed(batch: &SingleOrMany) -> bool {
        match batch {
            SingleOrMany::Single(message) => node_connection_failed(message),
            SingleOrMany::Many(messages) => messages.iter().any(node_connection_failed),
        }
    }

    fn wallet_scan_started(message: &WalletManagerReconcileMessage) -> bool {
        matches!(
            message,
            WalletManagerReconcileMessage::WalletScanStatusChanged(
                WalletScanStatus::Scanning(_) | WalletScanStatus::ScanningPendingProgress(_)
            )
        )
    }

    fn node_connection_failed(message: &WalletManagerReconcileMessage) -> bool {
        matches!(message, WalletManagerReconcileMessage::NodeConnectionFailed)
    }

    async fn wait_for_wallet_scan_started(receiver: &flume::Receiver<SingleOrMany>) {
        async {
            loop {
                let batch = receiver.recv_async().await.expect("reconcile message is emitted");

                if contains_wallet_scan_started(&batch) {
                    return;
                }
            }
        }
        .with_timeout(crate::test_support::loaded_host_wait(Duration::from_secs(5)))
        .await
        .expect("address-type switch restarts wallet scan");
    }

    async fn wait_for_transaction_details_update(
        receiver: &flume::Receiver<SingleOrMany>,
    ) -> Arc<crate::transaction::TransactionDetailsPresentation> {
        async {
            loop {
                let batch = receiver.recv_async().await.expect("reconcile message is emitted");
                let presentation = match batch {
                    SingleOrMany::Single(
                        WalletManagerReconcileMessage::TransactionDetailsUpdated(presentation),
                    ) => Some(presentation),
                    SingleOrMany::Many(messages) => {
                        messages.into_iter().find_map(|message| match message {
                            WalletManagerReconcileMessage::TransactionDetailsUpdated(
                                presentation,
                            ) => Some(presentation),
                            _ => None,
                        })
                    }
                    _ => None,
                };

                if let Some(presentation) = presentation {
                    return presentation;
                }
            }
        }
        .with_timeout(crate::test_support::loaded_host_wait(Duration::from_secs(2)))
        .await
        .expect("transaction details update is reconciled")
    }

    fn drain_reconcile_messages(receiver: &flume::Receiver<SingleOrMany>) {
        while receiver.try_recv().is_ok() {}
    }

    fn address_type_switch_test_lock() -> &'static tokio::sync::Mutex<()> {
        crate::test_support::global_state_test_lock()
    }

    fn set_unreachable_bitcoin_esplora_node() {
        set_unreachable_bitcoin_esplora_node_at("http://127.0.0.1:1");
    }

    /// A node off the local network, so its connections go through Tor whenever Tor is on
    fn set_unreachable_tor_routed_esplora_node() {
        set_unreachable_bitcoin_esplora_node_at(&format!("http://{PROXY_ONLY_HOST}:1"));
    }

    fn set_unreachable_bitcoin_esplora_node_at(url: &str) {
        let node = Node::new_esplora(
            "unreachable test node".to_string(),
            url.to_string(),
            CoveNetwork::Bitcoin,
        );

        crate::database::Database::global()
            .global_config
            .set_selected_node(&node)
            .expect("unreachable node config is saved");
    }

    fn set_invalid_bitcoin_electrum_node() {
        let node = Node::new_electrum(
            "invalid test node".to_string(),
            "invalid://".to_string(),
            CoveNetwork::Bitcoin,
        );

        crate::database::Database::global()
            .global_config
            .set_selected_node(&node)
            .expect("invalid node config is saved");
    }

    async fn set_test_bitcoin_esplora_node() -> JoinHandle<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("test esplora server binds");
        let address = listener.local_addr().expect("test esplora server has address");
        let node = Node::new_esplora(
            "test esplora node".to_string(),
            format!("http://{address}"),
            CoveNetwork::Bitcoin,
        );

        crate::database::Database::global()
            .global_config
            .set_selected_node(&node)
            .expect("test node config is saved");

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { return };
                tokio::spawn(async move {
                    let mut request = [0; 1024];
                    let _ = stream.read(&mut request).await;
                    let response = concat!(
                        "HTTP/1.1 200 OK\r\n",
                        "Content-Length: 1\r\n",
                        "Content-Type: text/plain\r\n",
                        "Connection: close\r\n",
                        "\r\n",
                        "1",
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        })
    }

    async fn set_height_esplora_node(block_height: usize, delay: Duration) -> TestEsploraNode {
        set_height_sequence_esplora_node(vec![block_height], delay).await
    }

    async fn set_height_sequence_esplora_node(
        block_heights: Vec<usize>,
        delay: Duration,
    ) -> TestEsploraNode {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("test esplora server binds");
        let address = listener.local_addr().expect("test esplora server has address");
        let node = Node::new_esplora(
            "height test esplora node".to_string(),
            format!("http://{address}"),
            CoveNetwork::Bitcoin,
        );

        crate::database::Database::global()
            .global_config
            .set_selected_node(&node)
            .expect("test node config is saved");

        let broadcast_requests = Arc::new(AtomicUsize::new(0));
        let broadcast_counter = broadcast_requests.clone();
        let requests = Arc::new(AtomicUsize::new(0));
        let request_counter = requests.clone();
        let height_requests = Arc::new(AtomicUsize::new(0));
        let height_request_counter = height_requests.clone();
        let transaction_requests = Arc::new(AtomicUsize::new(0));
        let transaction_request_counter = transaction_requests.clone();
        let block_heights = Arc::new(block_heights);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { return };
                let request_counter = request_counter.clone();
                let broadcast_counter = broadcast_counter.clone();
                let height_request_counter = height_request_counter.clone();
                let transaction_request_counter = transaction_request_counter.clone();
                let block_heights = block_heights.clone();
                tokio::spawn(async move {
                    let mut request = [0; 1024];
                    let bytes_read = stream.read(&mut request).await.unwrap_or_default();
                    request_counter.fetch_add(1, Ordering::SeqCst);

                    let request = String::from_utf8_lossy(&request[..bytes_read]).into_owned();
                    if request.starts_with("POST /tx ") {
                        broadcast_counter.fetch_add(1, Ordering::SeqCst);
                    }
                    let height_index = request
                        .starts_with("GET /blocks/tip/height ")
                        .then(|| height_request_counter.fetch_add(1, Ordering::SeqCst));
                    if request.starts_with("GET /tx/") {
                        transaction_request_counter.fetch_add(1, Ordering::SeqCst);
                    }

                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }

                    let body = if request.starts_with("GET /blocks/tip/height ") {
                        let index = height_index.expect("height requests have an index");
                        block_heights
                            .get(index)
                            .or_else(|| block_heights.last())
                            .copied()
                            .unwrap_or_default()
                            .to_string()
                    } else if request.starts_with("GET /block-height/") {
                        "0000000000000000000000000000000000000000000000000000000000000001"
                            .to_string()
                    } else {
                        "1".to_string()
                    };

                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });

        TestEsploraNode {
            broadcast_requests,
            requests,
            height_requests,
            transaction_requests,
            server,
        }
    }

    async fn wait_for_height_request_count(server: &TestEsploraNode, count: usize) {
        async {
            loop {
                if server.height_requests.load(Ordering::SeqCst) >= count {
                    return;
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        .with_timeout(crate::test_support::loaded_host_wait(Duration::from_secs(2)))
        .await
        .expect("height request count is reached");
    }

    async fn wait_for_persisted_height(metadata: &WalletMetadata, block_height: u64) {
        async {
            loop {
                let persisted = persisted_wallet_metadata(metadata)
                    .internal
                    .last_height_fetched
                    .map(|height| height.block_height);
                let global_cache = crate::database::Database::global()
                    .global_cache
                    .get_block_height(metadata.network)
                    .expect("global block height cache loads")
                    .map(|height| height.block_height);

                if persisted == Some(block_height) && global_cache == Some(block_height) {
                    return;
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        .with_timeout(crate::test_support::loaded_host_wait(Duration::from_secs(2)))
        .await
        .expect("height refresh persists");
    }

    async fn set_broadcast_esplora_node(broadcast_status: u16) -> BroadcastEsploraNode {
        set_broadcast_esplora_node_for(CoveNetwork::Bitcoin, broadcast_status).await
    }

    async fn set_broadcast_esplora_node_for(
        network: CoveNetwork,
        broadcast_status: u16,
    ) -> BroadcastEsploraNode {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("test esplora server binds");
        let address = listener.local_addr().expect("test esplora server has address");
        let node = Node::new_esplora(
            "broadcast test esplora node".to_string(),
            format!("http://{address}"),
            network,
        );

        crate::database::Database::global()
            .global_config
            .set_selected_node(&node)
            .expect("test node config is saved");

        let broadcast_requests = Arc::new(AtomicUsize::new(0));
        let broadcast_counter = broadcast_requests.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { return };
                let broadcast_counter = broadcast_counter.clone();
                tokio::spawn(async move {
                    let mut request = [0; 8192];
                    let bytes_read = stream.read(&mut request).await.unwrap_or_default();
                    let request = String::from_utf8_lossy(&request[..bytes_read]);

                    let body = if request.starts_with("POST /tx ") {
                        broadcast_counter.fetch_add(1, Ordering::SeqCst);
                        "broadcast"
                    } else {
                        "1"
                    };

                    let status =
                        if request.starts_with("POST /tx ") { broadcast_status } else { 200 };
                    let reason = if status == 200 { "OK" } else { "Internal Server Error" };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });

        BroadcastEsploraNode { broadcast_requests, server }
    }

    async fn set_pending_broadcast_esplora_node() -> PendingBroadcastEsploraNode {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("test esplora server binds");
        let address = listener.local_addr().expect("test esplora server has address");
        let node = Node::new_esplora(
            "pending broadcast test esplora node".to_string(),
            format!("http://{address}"),
            CoveNetwork::Bitcoin,
        );

        crate::database::Database::global()
            .global_config
            .set_selected_node(&node)
            .expect("test node config is saved");

        let broadcast_requests = Arc::new(AtomicUsize::new(0));
        let broadcast_counter = broadcast_requests.clone();
        let (release, release_request) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { return };
                let broadcast_counter = broadcast_counter.clone();
                let release_request = release_request.clone();
                tokio::spawn(async move {
                    let mut request = [0; 8192];
                    let bytes_read = stream.read(&mut request).await.unwrap_or_default();
                    let request = String::from_utf8_lossy(&request[..bytes_read]);
                    let is_broadcast = request.starts_with("POST /tx ");
                    if is_broadcast {
                        broadcast_counter.fetch_add(1, Ordering::SeqCst);
                        let mut release_request = release_request.clone();
                        while !*release_request.borrow() {
                            if release_request.changed().await.is_err() {
                                return;
                            }
                        }
                    }

                    let body = if is_broadcast { "broadcast" } else { "1" };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });

        PendingBroadcastEsploraNode { broadcast_requests, release, server }
    }

    async fn wait_for_broadcast_request_count(broadcast_requests: &Arc<AtomicUsize>, count: usize) {
        async {
            loop {
                if broadcast_requests.load(Ordering::SeqCst) >= count {
                    return;
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        .with_timeout(crate::test_support::loaded_host_wait(Duration::from_secs(2)))
        .await
        .expect("broadcast request count is reached");
    }

    /// Wait until the actor has applied its Payjoin broadcast result and is idle again
    async fn wait_for_payjoin_idle(addr: &Addr<super::WalletActor>) -> bool {
        let deadline = crate::test_support::LoadedHostDeadline::after(Duration::from_secs(2));
        loop {
            let idle = call!(addr.payjoin_phase_is_idle_for_test()).await.expect("actor responds");
            if idle || deadline.has_passed() {
                return idle;
            }

            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn restore_default_bitcoin_node() {
        let node = Node::default(CoveNetwork::Bitcoin);

        crate::database::Database::global()
            .global_config
            .set_selected_node(&node)
            .expect("default node config is saved");
    }

    fn mark_wallet_ledger_ready(wallet: &mut Wallet) {
        wallet.metadata.internal.performed_full_scan_at = Some(1);
    }

    fn locked_actor_fixture() -> LockedActorFixture {
        crate::database::test_support::init_test_database();
        crate::test_support::init_test_keychain();

        let mut wallet = Wallet::preview_new_wallet();
        mark_wallet_ledger_ready(&mut wallet);
        insert_checkpoint(
            &mut wallet.bdk,
            BlockId { height: 1, hash: BlockHash::from_byte_array([2; 32]) },
        );
        let locked = receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(76_000));
        let unlocked = receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(80_000));

        let (sender, _receiver) = flume::bounded(10);
        let mut actor = new_test_wallet_actor(wallet, sender);
        let (db, tmp) = new_test_wallet_data_db(actor.wallet.id.clone());
        db.labels.set_output_spendability_for_outpoints([locked], false).expect("output is locked");
        actor.use_test_wallet_data_db(db);

        LockedActorFixture { actor, locked, unlocked, _tmp: tmp }
    }

    fn lock_output(actor: &super::WalletActor, outpoint: OutPoint) {
        actor
            .db
            .labels
            .set_output_spendability_for_outpoints([outpoint], false)
            .expect("output is locked");
    }

    fn spent_outpoints(psbt: &bdk_wallet::bitcoin::Psbt) -> HashSet<OutPoint> {
        psbt.unsigned_tx.input.iter().map(|input| input.previous_output).collect()
    }

    fn one_sat_vbyte_fee_rate() -> bitcoin::FeeRate {
        bitcoin::FeeRate::from_sat_per_vb(1).expect("fee rate")
    }

    fn high_sat_vbyte_fee_rate() -> bitcoin::FeeRate {
        bitcoin::FeeRate::from_sat_per_vb(100).expect("fee rate")
    }

    fn one_sat_fee_options() -> FeeRateOptions {
        FeeRateOptions {
            fast: FeeRateOption::new(FeeSpeed::Fast, 1.0),
            medium: FeeRateOption::new(FeeSpeed::Medium, 1.0),
            slow: FeeRateOption::new(FeeSpeed::Slow, 1.0),
        }
    }

    #[test]
    fn trusted_spendable_output_matches_bdk_balance_categories() {
        let confirmed_external = local_output(KeychainKind::External, confirmed_position());
        let unconfirmed_internal = local_output(KeychainKind::Internal, unconfirmed_position());
        let unconfirmed_external = local_output(KeychainKind::External, unconfirmed_position());

        assert!(trusted_spendable_output(&confirmed_external, false, 1));
        assert!(trusted_spendable_output(&unconfirmed_internal, false, 1));
        assert!(!trusted_spendable_output(&unconfirmed_external, false, 1));
    }

    #[test]
    fn trusted_spendable_output_excludes_immature_coinbase_outputs() {
        let confirmed_external = local_output(KeychainKind::External, confirmed_position());

        assert!(!trusted_spendable_output(&confirmed_external, true, 99));
        assert!(trusted_spendable_output(&confirmed_external, true, 100));
    }

    #[test]
    fn unlocked_spendable_amount_saturates_when_locked_amount_exceeds_spendable() {
        assert_eq!(
            super::unlocked_spendable_amount(Amount::from_sat(10_000), Amount::from_sat(4_000)),
            Amount::from_sat(6_000)
        );
        assert_eq!(
            super::unlocked_spendable_amount(Amount::from_sat(10_000), Amount::from_sat(10_000)),
            Amount::ZERO
        );
        assert_eq!(
            super::unlocked_spendable_amount(Amount::from_sat(10_000), Amount::from_sat(12_000)),
            Amount::ZERO
        );
    }

    #[test]
    fn unlocked_trusted_spendable_balance_subtracts_locked_bdk_spendable_outputs() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::database::test_support::init_test_database();

        let mut wallet = Wallet::preview_new_wallet();
        insert_checkpoint(
            &mut wallet.bdk,
            BlockId { height: 1, hash: BlockHash::from_byte_array([2; 32]) },
        );
        let locked_confirmed =
            receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(76_000));
        let locked_untrusted_pending =
            receive_output(&mut wallet.bdk, Amount::from_sat(20_000), ReceiveTo::Mempool(1));
        let internal_address = wallet.bdk.next_unused_address(KeychainKind::Internal).address;
        let locked_trusted_pending = receive_output_to_address(
            &mut wallet.bdk,
            internal_address,
            Amount::from_sat(30_000),
            ReceiveTo::Mempool(2),
        );
        let _unlocked_confirmed =
            receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(80_000));

        let (sender, _receiver) = flume::bounded(10);
        let mut actor = new_test_wallet_actor(wallet, sender);
        let (db, _tmp) = new_test_wallet_data_db(actor.wallet.id.clone());
        actor.use_test_wallet_data_db(db);

        lock_output(&actor, locked_confirmed);
        lock_output(&actor, locked_untrusted_pending);
        lock_output(&actor, locked_trusted_pending);

        let bdk_spendable = actor.wallet.balance().0.trusted_spendable();
        let expected_locked_spendable = Amount::from_sat(76_000 + 30_000);
        let expected = bdk_spendable - expected_locked_spendable;

        assert_eq!(actor.unlocked_trusted_spendable_balance_inner().unwrap(), expected);
    }

    #[test]
    fn unlocked_trusted_spendable_balance_propagates_lock_state_read_errors() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::database::test_support::init_test_database();

        let wallet = Wallet::preview_new_wallet();
        let (sender, _receiver) = flume::bounded(10);
        let mut actor = new_test_wallet_actor(wallet, sender);
        let (db, _tmp) = wallet_data_db_with_mismatched_output_table(actor.wallet.id.clone());
        actor.use_test_wallet_data_db(db);

        let error = actor
            .unlocked_trusted_spendable_balance_inner()
            .expect_err("lock-state read errors must block spendable balance calculation");

        assert!(matches!(error, super::Error::OutputLabelsError(_)));
    }

    #[test]
    fn lock_state_for_outpoints_returns_none_without_relevant_outputs() {
        assert_eq!(
            super::lock_state_for_outpoints(&[], &HashSet::new()),
            TransactionLockState::None
        );
    }

    #[test]
    fn lock_state_for_outpoints_returns_unlocked_when_no_outputs_are_locked() {
        let outpoints = [outpoint(0), outpoint(1)];

        assert_eq!(
            super::lock_state_for_outpoints(&outpoints, &HashSet::new()),
            TransactionLockState::Unlocked
        );
    }

    #[test]
    fn lock_state_for_outpoints_returns_locked_when_all_outputs_are_locked() {
        let outpoints = [outpoint(0), outpoint(1)];
        let locked = HashSet::from(outpoints);

        assert_eq!(
            super::lock_state_for_outpoints(&outpoints, &locked),
            TransactionLockState::Locked
        );
    }

    #[test]
    fn lock_state_for_outpoints_returns_mixed_when_some_outputs_are_locked() {
        let outpoints = [outpoint(0), outpoint(1)];
        let locked = HashSet::from([outpoint(1)]);

        assert_eq!(
            super::lock_state_for_outpoints(&outpoints, &locked),
            TransactionLockState::Mixed
        );
    }

    #[test]
    fn current_wallet_unspent_outpoints_for_txid_ignores_other_transactions() {
        let matching = outpoint(0);
        let other = OutPoint { txid: Txid::from_byte_array([2; 32]), vout: 0 };
        let outputs = [
            local_output_with_outpoint(KeychainKind::External, confirmed_position(), matching),
            local_output_with_outpoint(KeychainKind::External, confirmed_position(), other),
        ];

        assert_eq!(
            super::current_wallet_unspent_outpoints_for_txid(outputs, matching.txid),
            vec![matching]
        );
    }

    #[test]
    fn selected_outpoints_include_locked_detects_locked_manual_selection() {
        let selected = [outpoint(0), outpoint(1)];
        let locked = HashSet::from([outpoint(1), outpoint(2)]);

        assert!(super::selected_outpoints_include_locked(&selected, &locked));
        assert!(!super::selected_outpoints_include_locked(&selected, &HashSet::new()));
    }

    #[test]
    fn automatic_builder_excludes_locked_outpoints_from_psbt_inputs() {
        let (mut wallet, initial_txid) = get_funded_wallet_wpkh();
        let locked = OutPoint { txid: initial_txid, vout: 0 };
        let unlocked = receive_output_in_latest_block(&mut wallet, Amount::from_sat(80_000));
        let address = regtest_address();

        let mut tx_builder = wallet.build_tx();
        super::exclude_locked_outpoints(&mut tx_builder, vec![locked]);
        tx_builder.add_recipient(address.script_pubkey(), Amount::from_sat(40_000));
        tx_builder.fee_absolute(Amount::from_sat(500));

        let psbt = tx_builder.finish().expect("unlocked output can fund transaction");
        let spent_outpoints = psbt
            .unsigned_tx
            .input
            .iter()
            .map(|input| input.previous_output)
            .collect::<HashSet<_>>();

        assert!(!spent_outpoints.contains(&locked));
        assert!(spent_outpoints.contains(&unlocked));
    }

    #[test]
    fn automatic_spend_policy_excludes_unconfirmed_external_outputs_but_keeps_internal_outputs() {
        let (mut wallet, initial_txid) = get_funded_wallet_wpkh();
        let external = receive_output(&mut wallet, Amount::from_sat(80_000), ReceiveTo::Mempool(1));
        let internal_address = wallet.next_unused_address(KeychainKind::Internal).address;
        let internal = receive_output_to_address(
            &mut wallet,
            internal_address,
            Amount::from_sat(80_000),
            ReceiveTo::Mempool(2),
        );
        let policy = super::SpendPolicy::from_wallet_outputs(
            wallet.list_unspent(),
            [OutPoint { txid: initial_txid, vout: 0 }],
        );

        let mut tx_builder = wallet.build_tx();
        policy.apply(&mut tx_builder);
        tx_builder.add_recipient(regtest_address().script_pubkey(), Amount::from_sat(40_000));
        tx_builder.fee_absolute(Amount::from_sat(500));

        let psbt = tx_builder.finish().expect("trusted internal output can fund transaction");
        let spent_outpoints = spent_outpoints(&psbt);

        assert!(!spent_outpoints.contains(&external));
        assert!(spent_outpoints.contains(&internal));
    }

    #[test]
    fn automatic_spend_policy_leaves_immature_coinbase_filtering_to_bdk() {
        let (desc, change_desc) = bdk_wallet::test_utils::get_test_wpkh_and_change_desc();
        let mut wallet = bdk_wallet::Wallet::create(desc, change_desc)
            .network(Network::Regtest)
            .create_wallet_no_persist()
            .expect("wallet is created");
        let confirmation_height = 5;
        insert_checkpoint(
            &mut wallet,
            BlockId { height: confirmation_height, hash: BlockHash::all_zeros() },
        );

        let coinbase = BdkTransaction {
            version: Version::ONE,
            lock_time: LockTime::ZERO,
            input: vec![TxIn { previous_output: OutPoint::null(), ..Default::default() }],
            output: vec![TxOut {
                script_pubkey: wallet.next_unused_address(KeychainKind::External).script_pubkey(),
                value: Amount::from_sat(25_000),
            }],
        };
        let coinbase_txid = coinbase.compute_txid();
        let confirmation = ConfirmationBlockTime {
            block_id: BlockId { height: confirmation_height, hash: BlockHash::all_zeros() },
            confirmation_time: 30_000,
        };
        let mut tx_update = bdk_wallet::chain::TxUpdate::default();
        tx_update.txs = vec![Arc::new(coinbase)];
        tx_update.anchors = [(confirmation, coinbase_txid)].into();
        wallet
            .apply_update(bdk_wallet::Update { tx_update, ..Default::default() })
            .expect("confirmed coinbase update applies without a mempool timestamp");

        let policy = super::SpendPolicy::from_wallet_outputs(wallet.list_unspent(), []);
        let mut tx_builder = wallet.build_tx();
        policy.apply(&mut tx_builder);
        tx_builder
            .add_recipient(regtest_address().script_pubkey(), Amount::from_sat(10_000))
            .current_height(confirmation_height);

        assert!(matches!(
            tx_builder.finish(),
            Err(bdk_wallet::error::CreateTxError::CoinSelection(
                bdk_wallet::coin_selection::InsufficientFunds { available: Amount::ZERO, .. }
            ))
        ));
    }

    #[test]
    fn drain_builder_excludes_locked_outpoints_from_psbt_inputs() {
        let (mut wallet, initial_txid) = get_funded_wallet_wpkh();
        let locked = OutPoint { txid: initial_txid, vout: 0 };
        let unlocked = receive_output_in_latest_block(&mut wallet, Amount::from_sat(80_000));
        let address = regtest_address();

        let mut tx_builder = wallet.build_tx();
        super::exclude_locked_outpoints(&mut tx_builder, vec![locked]);
        tx_builder.drain_wallet().drain_to(address.script_pubkey());
        tx_builder.fee_absolute(Amount::from_sat(500));

        let psbt = tx_builder.finish().expect("unlocked output can fund drain transaction");
        let spent_outpoints = psbt
            .unsigned_tx
            .input
            .iter()
            .map(|input| input.previous_output)
            .collect::<HashSet<_>>();

        assert!(!spent_outpoints.contains(&locked));
        assert!(spent_outpoints.contains(&unlocked));
    }

    #[test]
    fn manual_builder_rejects_locked_outpoints_before_bdk_can_override_unspendable() {
        let selected = [outpoint(0)];
        let locked = HashSet::from(selected);
        let error = super::reject_locked_selected_outpoints(&selected, &locked)
            .expect_err("locked manual selection must be rejected");

        assert!(matches!(error, super::Error::LockedOutputsSelected));
    }

    #[test]
    fn db_locked_outputs_feed_builder_guards() {
        let (mut wallet, initial_txid) = get_funded_wallet_wpkh();
        let locked = OutPoint { txid: initial_txid, vout: 0 };
        let unlocked = receive_output_in_latest_block(&mut wallet, Amount::from_sat(80_000));
        let (wallet_db, _tmp) = new_test_wallet_data_db(WalletId::preview_new_random());

        wallet_db
            .labels
            .set_output_spendability_for_outpoints([locked], false)
            .expect("output is locked");

        let locked_outpoints =
            wallet_db.labels.locked_output_outpoints().expect("locked outpoints load");
        let address = regtest_address();
        let mut tx_builder = wallet.build_tx();
        super::exclude_locked_outpoints(
            &mut tx_builder,
            locked_outpoints.iter().copied().collect(),
        );
        tx_builder.add_recipient(address.script_pubkey(), Amount::from_sat(40_000));
        tx_builder.fee_absolute(Amount::from_sat(500));

        let psbt = tx_builder.finish().expect("unlocked output can fund transaction");
        let spent_outpoints = psbt
            .unsigned_tx
            .input
            .iter()
            .map(|input| input.previous_output)
            .collect::<HashSet<_>>();

        assert!(!spent_outpoints.contains(&locked));
        assert!(spent_outpoints.contains(&unlocked));

        let error = super::reject_locked_selected_outpoints(&[locked], &locked_outpoints)
            .expect_err("manual locked output selection is rejected");

        assert!(matches!(error, super::Error::LockedOutputsSelected));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn formal_psbt_conservation_for_change_dust_and_drain() {
        use cove_types::{fees::FeeRate, psbt::Psbt};

        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;
        let address = Address::preview_new();

        let check = |raw: bitcoin::Psbt, outputs| {
            let psbt = Psbt::from(raw);
            let tx = &psbt.unsigned_tx;
            assert_eq!(tx.input.len(), 1);
            assert_eq!(tx.input[0].previous_output, fixture.unlocked);
            assert_eq!(tx.output.len(), outputs);
            assert_eq!(psbt.utxos()[0].1.value.to_sat(), 80_000);
            let total: u128 = tx.output.iter().map(|out| u128::from(out.value.to_sat())).sum();
            let fee = psbt.fee().unwrap().as_sats();
            assert!(fee > 0);
            assert_eq!(total + u128::from(fee), 80_000);
            assert_eq!(Psbt::decode(&psbt.0.serialize()).unwrap(), psbt);
            let bytes = bitcoin::consensus::serialize(tx);
            assert_eq!(bitcoin::consensus::deserialize::<BdkTransaction>(&bytes).unwrap(), *tx);
            fee
        };

        for rate in [1.0, 1.004, 2.5, 25.0, 100.0] {
            let rate = FeeRate::from_sat_per_vb(rate);
            let drain = actor.build_ephemeral_drain_tx(address.clone(), rate).await;
            let drain_fee = check(actor_value(drain).await.unwrap(), 1);

            for (sats, outputs) in [(40_000, 2), (80_000 - drain_fee - 1, 1)] {
                let result =
                    actor.build_ephemeral_tx(Amount::from_sat(sats), address.clone(), rate).await;
                let psbt = actor_value(result).await.unwrap();
                assert_eq!(psbt.unsigned_tx.output[0].value.to_sat(), sats);
                let fee = check(psbt, outputs);
                if outputs == 1 {
                    assert_eq!(fee, drain_fee + 1);
                }
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn formal_manual_max_counts_repeated_outpoints_once() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;
        let mut expected = None;

        for copies in [1, 2, 3] {
            let result = actor
                .build_manual_ephemeral_tx(
                    vec![fixture.unlocked; copies],
                    Amount::from_sat(80_000),
                    Address::preview_new(),
                    one_sat_vbyte_fee_rate(),
                )
                .await;

            let psbt = actor_value(result).await.unwrap();
            assert_eq!(psbt.unsigned_tx.input.len(), 1);
            assert_eq!(psbt.unsigned_tx.input[0].previous_output, fixture.unlocked);
            let amount = psbt.unsigned_tx.output[0].value;
            assert_eq!(amount + psbt.fee().unwrap(), Amount::from_sat(80_000));
            assert_eq!(amount, *expected.get_or_insert(amount));
        }
    }

    fn persistent_actor() -> (super::WalletActor, OutPoint) {
        crate::database::test_support::init_test_database();
        let mut wallet = persisted_preview_wallet(WalletMetadata::preview_new());
        mark_wallet_ledger_ready(&mut wallet);
        insert_checkpoint(
            &mut wallet.bdk,
            BlockId { height: 1, hash: BlockHash::from_byte_array([2; 32]) },
        );
        let coin = receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(80_000));
        wallet.persist().unwrap();
        let (sender, _) = flume::bounded(10);
        (new_test_wallet_actor(wallet, sender), coin)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn formal_reload_retains_change_while_a_draft_is_being_built() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let (mut actor, _) = persistent_actor();
        let id = actor.wallet.id.clone();
        let tx = actor
            .build_tx(Amount::from_sat(40_000), Address::preview_new(), one_sat_vbyte_fee_rate())
            .await;
        let psbt = actor_value(tx).await.unwrap();

        // a scan finishes between construction and registration in the drafts table
        actor.wallet.persist().unwrap();
        actor.reload_wallet();
        let next =
            actor.wallet.bdk.next_unused_address(KeychainKind::Internal).address.script_pubkey();
        assert!(psbt.unsigned_tx.output.iter().all(|output| output.script_pubkey != next));
        drop(actor);
        crate::wallet::test_support::remove_wallet(&id);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn formal_replacement_lock_is_durable_at_the_graph_commit() {
        use crate::database::wallet_data::test_support::clear_wallet_registry_entry;
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let (mut actor, coin) = persistent_actor();
        let id = actor.wallet.id.clone();
        let mut payment = payment(&actor, coin, 75_000);
        actor.persist_broadcast(&payment, 1).unwrap();
        let inserted = crate::label_manager::LabelManager::new_with_db(actor.db.clone())
            .label_transaction_if_unlabeled(payment.compute_txid().into(), "Rent".into())
            .unwrap();

        assert!(inserted);
        lock_output(&actor, OutPoint { txid: payment.compute_txid(), vout: 0 });
        payment.output[0].value = Amount::from_sat(70_000);
        let replacement = OutPoint { txid: payment.compute_txid(), vout: 0 };

        // stop immediately after the real SQLite commit, before any later handover could run
        let result = actor.commit_graph_update(seen(payment.clone(), 2), |wallet| {
            wallet.persist()?;
            Err(crate::wallet::WalletError::PersistError("interrupted after commit".into()))
        });
        assert_eq!(
            result.unwrap_err().downcast::<crate::wallet::WalletError>().unwrap().to_string(),
            crate::wallet::WalletError::PersistError("interrupted after commit".into()).to_string()
        );
        drop(actor);
        clear_wallet_registry_entry(&id);

        let wallet = Wallet::load_for_test(id.clone()).unwrap();
        let (sender, _) = flume::bounded(10);
        let mut actor = new_test_wallet_actor(wallet, sender);
        assert!(actor.wallet.bdk.get_utxo(replacement).is_some());
        assert!(actor.transactions_replaced_by(&payment).iter().all(|old| !old.listed));
        assert!(actor.db.labels.locked_output_outpoints().unwrap().contains(&replacement));
        let inherited = actor.db.labels.get_txn_label_record(replacement.txid).unwrap();
        assert_eq!(inherited.and_then(|record| record.item.label).as_deref(), Some("Rent"));

        // disconnect the confirmation while the replacement remains in the mempool
        let tip = actor.wallet.bdk.local_chain().tip();
        let block = BlockId { height: 2, hash: BlockHash::from_byte_array([3; 32]) };
        let mut confirmed = bdk_wallet::Update {
            chain: Some(tip.clone().push(block).unwrap()),
            ..Default::default()
        };
        let anchor = ConfirmationBlockTime { block_id: block, confirmation_time: 3 };
        confirmed.tx_update.anchors.insert((anchor, replacement.txid));

        actor.apply_scan_update(confirmed).unwrap();
        assert!(actor.wallet.bdk.get_tx(replacement.txid).unwrap().chain_position.is_confirmed());

        let fork = BlockId { height: 2, hash: BlockHash::from_byte_array([4; 32]) };
        let mut disconnected =
            bdk_wallet::Update { chain: Some(tip.push(fork).unwrap()), ..Default::default() };

        disconnected.tx_update.seen_ats.insert((replacement.txid, 4));
        disconnected.tx_update.txs.push(Arc::new(payment));
        actor.apply_scan_update(disconnected).unwrap();
        let current = actor.wallet.bdk.get_tx(replacement.txid).unwrap();
        assert!(matches!(current.chain_position, ChainPosition::Unconfirmed { .. }));
        assert_eq!(
            actor.lock_state_for_outpoints(&[replacement]).unwrap(),
            TransactionLockState::Locked
        );
        drop(actor);
        crate::wallet::test_support::remove_wallet(&id);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn formal_stale_receive_response_cannot_update_graph() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;
        let request = actor.receive_address.next_request_id();
        let payment = payment(&actor, fixture.unlocked, 75_000);
        let id = payment.compute_txid();
        let response = || bdk_wallet::chain::spk_client::SyncResponse {
            tx_update: seen(payment.clone(), 1).tx_update,
            ..Default::default()
        };
        actor.receive_address.next_request_id();
        let generation = actor.scan_generation;
        actor_value(
            actor.handle_receive_address_sync_result(generation, request, 0, Ok(response())).await,
        )
        .await;
        assert!(actor.wallet.bdk.tx_graph().get_tx(id).is_none());

        let current = actor.receive_address.next_request_id();
        actor.advance_scan_generation();
        actor_value(
            actor.handle_receive_address_sync_result(generation, current, 0, Ok(response())).await,
        )
        .await;
        assert!(actor.wallet.bdk.tx_graph().get_tx(id).is_none());
    }

    fn payment(actor: &super::WalletActor, coin: OutPoint, sats: u64) -> BdkTransaction {
        let script_pubkey = actor.wallet.bdk.get_utxo(coin).unwrap().txout.script_pubkey;
        BdkTransaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn { previous_output: coin, ..Default::default() }],
            output: vec![TxOut { value: Amount::from_sat(sats), script_pubkey }],
        }
    }

    fn seen(tx: BdkTransaction, time: u64) -> bdk_wallet::Update {
        let mut update = bdk_wallet::Update::default();
        update.tx_update.seen_ats.insert((tx.compute_txid(), time));
        update.tx_update.txs.push(Arc::new(tx));
        update
    }

    #[tokio::test(flavor = "current_thread")]
    async fn formal_ordinary_scan_batches_skip_replacement_previews_even_with_an_old_conflict() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;
        let first = payment(&actor, fixture.unlocked, 75_000);
        let replacement = payment(&actor, fixture.unlocked, 70_000);
        let mut receipt = payment(&actor, fixture.locked, 60_000);

        for height in 2..=5 {
            if height == 4 {
                actor.apply_scan_update(seen(first.clone(), 1)).unwrap();
                let bump = seen(replacement.clone(), 2);
                assert!(actor.wallet.replacement_preview(&bump).unwrap().is_some());
                actor.apply_scan_update(bump).unwrap();
            }

            receipt.input[0].previous_output =
                OutPoint::new(Txid::from_byte_array([7; 32]), height);
            let id = receipt.compute_txid();
            let mut update = seen(receipt.clone(), 3);
            let block = BlockId { height, hash: BlockHash::from_byte_array([3; 32]) };
            let tip = actor.wallet.bdk.local_chain().tip().push(block).unwrap();
            update.chain = Some(tip.clone());
            let anchor = ConfirmationBlockTime { block_id: block, confirmation_time: 4 };
            update.tx_update.anchors.insert((anchor, id));

            let mut chain = actor.wallet.bdk.local_chain().clone();
            let _ = chain.apply_update(tip).unwrap();
            assert!(actor.prepare_replacements(&update, &chain).unwrap().is_empty());
            assert!(actor.wallet.replacement_preview(&update).unwrap().is_none());
            actor.apply_scan_update(update).unwrap();
            assert!(actor.wallet.bdk.get_tx(id).unwrap().chain_position.is_confirmed());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn formal_tip_extension_promotes_a_known_replacement_through_its_child() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;
        let first = payment(&actor, fixture.unlocked, 75_000);
        let replacement = payment(&actor, fixture.unlocked, 70_000);
        let original = OutPoint::new(first.compute_txid(), 0);
        let destination = OutPoint::new(replacement.compute_txid(), 0);
        let mut child = payment(&actor, fixture.unlocked, 65_000);
        child.input[0].previous_output = destination;
        let block = BlockId { height: 2, hash: BlockHash::from_byte_array([3; 32]) };
        let anchor = ConfirmationBlockTime { block_id: block, confirmation_time: 4 };

        // the child is anchored outside the current chain and arrives before its parent
        let mut batch = seen(first, 3);
        batch.tx_update.anchors.insert((anchor, child.compute_txid()));
        batch.tx_update.txs.extend([Arc::new(child), Arc::new(replacement)]);
        assert!(actor.wallet.replacement_preview(&batch).unwrap().is_some());
        actor.apply_scan_update(batch).unwrap();
        assert!(actor.wallet.bdk.get_utxo(original).is_some());
        lock_output(&actor, original);
        crate::label_manager::LabelManager::new_with_db(actor.db.clone())
            .label_transaction_if_unlabeled(original.txid.into(), "Rent".into())
            .unwrap();

        let tip = actor.wallet.bdk.local_chain().tip().push(block).unwrap();
        let extension = bdk_wallet::Update { chain: Some(tip), ..Default::default() };
        assert!(actor.wallet.replacement_preview(&extension).unwrap().is_some());
        actor.apply_scan_update(extension).unwrap();

        assert!(actor.wallet.bdk.get_tx(destination.txid).unwrap().chain_position.is_confirmed());
        assert!(actor.db.labels.locked_output_outpoints().unwrap().contains(&destination));
        let label = actor.db.labels.get_txn_label_record(destination.txid).unwrap();
        assert_eq!(label.and_then(|record| record.item.label).as_deref(), Some("Rent"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn formal_observation_only_updates_follow_conflicts_after_a_failed_save() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;
        let first = payment(&actor, fixture.unlocked, 75_000);
        let other = payment(&actor, fixture.unlocked, 70_000);
        let original = OutPoint::new(first.compute_txid(), 0);
        let destination = OutPoint::new(other.compute_txid(), 0);
        actor.apply_scan_update(seen(first, 2)).unwrap();
        lock_output(&actor, original);

        // a failed save still leaves the losing transaction staged in the live graph
        let result = actor.commit_graph_update(seen(other, 1), |_| {
            Err(crate::wallet::WalletError::PersistError("save failed".into()))
        });
        assert!(result.is_err());
        assert!(actor.wallet.bdk.get_utxo(original).is_some());

        let mut evicted = bdk_wallet::Update::default();
        evicted.tx_update.evicted_ats.insert((original.txid, 3));
        actor.apply_scan_update(evicted).unwrap();
        assert!(actor.wallet.bdk.get_utxo(destination).is_some());
        assert!(actor.db.labels.locked_output_outpoints().unwrap().contains(&destination));

        let mut seen_again = bdk_wallet::Update::default();
        seen_again.tx_update.seen_ats.insert((original.txid, 4));
        assert!(actor.wallet.replacement_preview(&seen_again).unwrap().is_some());
        actor.apply_scan_update(seen_again).unwrap();
        assert!(actor.wallet.bdk.get_utxo(original).is_some());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn formal_repeat_scan_skips_unchanged_conflict_observations() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;
        let first = payment(&actor, fixture.unlocked, 75_000);
        let replacement = payment(&actor, fixture.unlocked, 70_000);
        let id = replacement.compute_txid();
        let mut child = payment(&actor, fixture.unlocked, 65_000);
        child.input[0].previous_output = OutPoint::new(id, 0);
        let child_id = child.compute_txid();
        let anchor = ConfirmationBlockTime {
            block_id: actor.wallet.bdk.latest_checkpoint().block_id(),
            confirmation_time: 4,
        };

        actor.apply_scan_update(seen(first, 1)).unwrap();
        let mut history = seen(replacement, 3);
        history.tx_update.txs.push(Arc::new(child));
        history.tx_update.anchors.insert((anchor, child_id));
        history.tx_update.evicted_ats.insert((id, 2));
        actor.apply_scan_update(history.clone()).unwrap();
        assert!(actor.wallet.bdk.get_tx(id).unwrap().chain_position.is_confirmed());
        assert!(actor.wallet.replacement_preview(&history).unwrap().is_none());
        actor.apply_scan_update(history).unwrap();

        let mut update = bdk_wallet::Update::default();
        update.tx_update.anchors.insert((anchor, id));
        assert!(actor.wallet.replacement_preview(&update).unwrap().is_some());
        actor.apply_scan_update(update).unwrap();

        let mut update = bdk_wallet::Update::default();
        update.tx_update.seen_ats.insert((id, 5));
        assert!(actor.wallet.replacement_preview(&update).unwrap().is_some());
        actor.apply_scan_update(update).unwrap();

        let mut update = bdk_wallet::Update::default();
        update.tx_update.seen_ats.insert((id, 4));
        update.tx_update.evicted_ats.insert((id, 1));
        assert!(actor.wallet.replacement_preview(&update).unwrap().is_none());
        update.tx_update.evicted_ats.insert((id, 6));
        assert!(actor.wallet.replacement_preview(&update).unwrap().is_some());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn formal_replacement_locks_change_beyond_lookahead() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;
        let internal = KeychainKind::Internal;
        let mut original = payment(&actor, fixture.unlocked, 75_000);
        original.output[0].script_pubkey =
            actor.wallet.bdk.next_unused_address(internal).address.script_pubkey();
        let mut replacement = original.clone();
        let txid = original.compute_txid();
        actor.apply_scan_update(seen(original, 1)).unwrap();
        lock_output(&actor, OutPoint { txid, vout: 0 });

        // indexing the first output brings the second one into the lookahead window
        let index = actor.wallet.bdk.spk_index();
        let last = index.last_revealed_index(internal).unwrap() + index.lookahead();
        replacement.output = [last, last + 1]
            .map(|i| TxOut {
                value: Amount::from_sat(35_000),
                script_pubkey: actor.wallet.bdk.peek_address(internal, i).address.script_pubkey(),
            })
            .to_vec();

        assert!(index.index_of_spk(replacement.output[0].script_pubkey.clone()).is_some());
        assert!(index.index_of_spk(replacement.output[1].script_pubkey.clone()).is_none());
        let txid = replacement.compute_txid();
        let update = seen(replacement, 2);
        assert!(update.last_active_indices.is_empty());
        actor.apply_scan_update(update).unwrap();
        let locked = actor.db.labels.locked_output_outpoints().unwrap();

        for vout in [0, 1] {
            let outpoint = OutPoint { txid, vout };
            assert!(actor.wallet.bdk.get_utxo(outpoint).is_some());
            assert!(locked.contains(&outpoint), "missing lock for output {vout}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn formal_conflict_does_not_authorize_a_locked_input() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::test_support::init_test_keychain();
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;
        let result = actor
            .build_tx(Amount::from_sat(40_000), Address::preview_new(), one_sat_vbyte_fee_rate())
            .await;
        let psbt = actor_value(result).await.unwrap();
        let other = payment(&actor, fixture.unlocked, 75_000);
        lock_output(&actor, fixture.unlocked);
        actor.apply_scan_update(seen(other, 1)).unwrap();
        assert!(actor.wallet.bdk.get_utxo(fixture.unlocked).is_none());

        let result = actor
            .initiate_approved_payment(
                ApprovedPayment::trusted(psbt),
                UnsignedPaymentMode::Standard,
            )
            .await;
        assert!(matches!(actor_value(result).await, Err(super::Error::LockedOutputsSelected)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn formal_locks_follow_all_listed_predecessors() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;
        let first = payment(&actor, fixture.unlocked, 75_000);
        let second = payment(&actor, fixture.locked, 70_000);
        let mut replacement = first.clone();
        replacement.input.extend(second.input.clone());
        replacement.output[0].value = Amount::from_sat(140_000);
        let destination = OutPoint { txid: replacement.compute_txid(), vout: 0 };
        lock_output(&actor, OutPoint { txid: first.compute_txid(), vout: 0 });
        actor.apply_scan_update(seen(first, 1)).unwrap();
        actor.apply_scan_update(seen(second, 2)).unwrap();
        actor.apply_scan_update(seen(replacement, 3)).unwrap();

        assert!(actor.wallet.bdk.get_utxo(destination).is_some());
        assert!(actor.db.labels.locked_output_outpoints().unwrap().contains(&destination));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn formal_reorg_promotes_a_known_conflict_without_its_body() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;
        let first = payment(&actor, fixture.unlocked, 75_000);
        let replacement = payment(&actor, fixture.unlocked, 70_000);
        let destination = OutPoint { txid: replacement.compute_txid(), vout: 0 };
        let tip = actor.wallet.bdk.local_chain().tip();
        let block = BlockId { height: 2, hash: BlockHash::from_byte_array([3; 32]) };
        let anchor = ConfirmationBlockTime { block_id: block, confirmation_time: 3 };
        let id = first.compute_txid();
        let mut confirmed = seen(first, 1);
        confirmed.chain = Some(tip.clone().push(block).unwrap());
        confirmed.tx_update.anchors.insert((anchor, id));
        actor.apply_scan_update(confirmed).unwrap();
        lock_output(&actor, OutPoint { txid: id, vout: 0 });
        actor.apply_scan_update(seen(replacement, 4)).unwrap();
        assert!(actor.wallet.bdk.get_tx(id).unwrap().chain_position.is_confirmed());
        assert!(!actor.db.labels.locked_output_outpoints().unwrap().contains(&destination));

        let fork = BlockId { height: 2, hash: BlockHash::from_byte_array([4; 32]) };
        actor
            .apply_scan_update(bdk_wallet::Update {
                chain: Some(tip.push(fork).unwrap()),
                ..Default::default()
            })
            .unwrap();
        assert!(actor.wallet.bdk.get_utxo(destination).is_some());
        assert!(actor.db.labels.locked_output_outpoints().unwrap().contains(&destination));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn formal_lock_read_failure_leaves_graph_unchanged() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;
        let first = payment(&actor, fixture.unlocked, 75_000);
        let replacement = payment(&actor, fixture.unlocked, 70_000);
        let id = first.compute_txid();
        actor.apply_scan_update(seen(first, 1)).unwrap();
        let write = actor.db.db.begin_write().unwrap();
        write.delete_table(crate::database::wallet_data::label::OUTPUT_TABLE).unwrap();
        write.commit().unwrap();

        assert!(actor.apply_scan_update(seen(replacement.clone(), 2)).is_err());
        assert!(actor.wallet.bdk.get_tx(id).is_some());
        assert!(actor.wallet.bdk.tx_graph().get_tx(replacement.compute_txid()).is_none());
        actor.wallet.persist().unwrap();

        assert!(actor.persist_broadcast(&replacement, 2).is_err());
        assert!(actor.ensure_ledger_ready_for_spend().is_err());
        assert!(actor.wallet.bdk.get_tx(id).is_some());
        lock_output(&actor, OutPoint { txid: id, vout: 0 });
        actor.apply_scan_update(bdk_wallet::Update::default()).unwrap();
        actor.ensure_ledger_ready_for_spend().unwrap();
        let output = OutPoint { txid: replacement.compute_txid(), vout: 0 };
        assert!(actor.wallet.bdk.get_utxo(output).is_some());
        assert!(actor.db.labels.locked_output_outpoints().unwrap().contains(&output));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn formal_lock_after_build_stops_payment_before_signing() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::test_support::init_test_keychain();
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;
        let result = actor
            .build_tx(Amount::from_sat(40_000), Address::preview_new(), one_sat_vbyte_fee_rate())
            .await;
        let psbt = actor_value(result).await.unwrap();
        assert_eq!(spent_outpoints(&psbt), HashSet::from([fixture.unlocked]));
        lock_output(&actor, fixture.unlocked);

        let result = actor
            .initiate_approved_payment(
                ApprovedPayment::trusted(psbt.clone()),
                UnsignedPaymentMode::Standard,
            )
            .await;
        let error = actor_value(result).await.unwrap_err();
        assert!(matches!(error, super::Error::LockedOutputsSelected), "{error:?}");

        let signed = actor.broadcast_signed_payment(SignedPayment::trusted(psbt.unsigned_tx)).await;
        assert!(matches!(signed, Ok(Produces::Value(Err(super::Error::LockedOutputsSelected)))));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn actor_build_tx_excludes_db_locked_outpoints_from_psbt_inputs() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;

        let result = actor
            .build_tx(Amount::from_sat(40_000), Address::preview_new(), one_sat_vbyte_fee_rate())
            .await;
        let psbt = actor_value(result).await.expect("unlocked output funds transaction");
        let spent_outpoints = spent_outpoints(&psbt);

        assert!(!spent_outpoints.contains(&fixture.locked));
        assert!(spent_outpoints.contains(&fixture.unlocked));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn actor_fee_options_include_fee_when_amount_exceeds_available_with_fee() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;

        let result = actor
            .fee_rate_options_with_total_fee(
                one_sat_fee_options(),
                None,
                Amount::from_sat(79_950),
                Address::preview_new(),
            )
            .await;
        let options = actor_value(result).await.expect("fee totals are estimated");
        let medium_fee = options.medium.total_fee.expect("medium fee total exists");

        assert!(medium_fee.as_sats() > 50);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn actor_drain_tx_excludes_db_locked_outpoints_from_psbt_inputs() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;

        let result = actor
            .build_ephemeral_drain_tx(Address::preview_new(), one_sat_vbyte_fee_rate().into())
            .await;
        let psbt = actor_value(result).await.expect("unlocked output funds drain transaction");
        let spent_outpoints = spent_outpoints(&psbt);

        assert!(!spent_outpoints.contains(&fixture.locked));
        assert!(spent_outpoints.contains(&fixture.unlocked));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn actor_build_tx_fails_when_all_outputs_are_locked() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;
        lock_output(&actor, fixture.unlocked);

        let result = actor
            .build_tx(Amount::from_sat(40_000), Address::preview_new(), one_sat_vbyte_fee_rate())
            .await;
        let error =
            actor_value(result).await.expect_err("all locked outputs cannot fund transaction");

        assert!(matches!(error, super::Error::InsufficientFunds(_)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn actor_drain_tx_fails_when_all_outputs_are_locked() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;
        lock_output(&actor, fixture.unlocked);

        let result = actor
            .build_ephemeral_drain_tx(Address::preview_new(), one_sat_vbyte_fee_rate().into())
            .await;
        let error = actor_value(result)
            .await
            .expect_err("all locked outputs cannot fund drain transaction");

        assert!(matches!(error, super::Error::InsufficientFunds(_)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn actor_manual_tx_rejects_db_locked_outpoints() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = locked_actor_fixture();
        let mut actor = fixture.actor;

        let result = actor
            .build_manual_tx(
                vec![fixture.locked],
                Amount::from_sat(76_000),
                Address::preview_new(),
                one_sat_vbyte_fee_rate(),
            )
            .await;
        let error =
            actor_value(result).await.expect_err("locked manual output selection is rejected");

        assert!(matches!(error, super::Error::LockedOutputsSelected));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn actor_manual_max_send_uses_recipient_exact_dust_floor() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();

        let mut wallet = Wallet::preview_new_wallet();
        mark_wallet_ledger_ready(&mut wallet);
        insert_checkpoint(
            &mut wallet.bdk,
            BlockId { height: 1, hash: BlockHash::from_byte_array([2; 32]) },
        );
        let spendable = receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(4_000));

        let (sender, _receiver) = flume::bounded(10);
        let mut actor = new_test_wallet_actor(wallet, sender);
        let (db, _tmp) = new_test_wallet_data_db(actor.wallet.id.clone());
        actor.use_test_wallet_data_db(db);

        let result = actor
            .build_manual_tx(
                vec![spendable],
                Amount::from_sat(4_000),
                Address::preview_new(),
                one_sat_vbyte_fee_rate(),
            )
            .await;

        actor_value(result).await.expect("manual max send above dust is allowed below 5000 sats");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn actor_manual_max_send_returns_domain_error_when_fee_shortfall_consumes_estimate() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();

        let mut wallet = Wallet::preview_new_wallet();
        mark_wallet_ledger_ready(&mut wallet);
        insert_checkpoint(
            &mut wallet.bdk,
            BlockId { height: 1, hash: BlockHash::from_byte_array([2; 32]) },
        );
        let spendable = receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(7_500));

        let (sender, _receiver) = flume::bounded(10);
        let mut actor = new_test_wallet_actor(wallet, sender);
        let (db, _tmp) = new_test_wallet_data_db(actor.wallet.id.clone());
        actor.use_test_wallet_data_db(db);

        let result = actor
            .build_manual_tx(
                vec![spendable],
                Amount::from_sat(7_500),
                Address::preview_new(),
                high_sat_vbyte_fee_rate(),
            )
            .await;
        let error = actor_value(result)
            .await
            .expect_err("fee shortfall consuming the estimate is rejected");

        assert!(matches!(error, super::Error::InsufficientFunds(_)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn actor_manual_tx_never_adds_unselected_inputs_to_cover_a_high_fee() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();

        let mut wallet = Wallet::preview_new_wallet();
        mark_wallet_ledger_ready(&mut wallet);
        insert_checkpoint(
            &mut wallet.bdk,
            BlockId { height: 1, hash: BlockHash::from_byte_array([2; 32]) },
        );
        let selected = receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(50_000));
        let unselected = receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(80_000));

        let (sender, _receiver) = flume::bounded(10);
        let mut actor = new_test_wallet_actor(wallet, sender);
        let (db, _tmp) = new_test_wallet_data_db(actor.wallet.id.clone());
        actor.use_test_wallet_data_db(db);

        // the selected coin clears the per-input fee estimate at 100 sat/vbyte, so the fee probe
        // and the final build both run; the probe's first attempt falls short of the full fee,
        // which is where coin selection would reach for the unselected 80_000 sat output
        let result = actor
            .build_manual_tx(
                vec![selected],
                Amount::from_sat(50_000),
                Address::preview_new(),
                high_sat_vbyte_fee_rate(),
            )
            .await;
        let psbt = actor_value(result).await.expect("selected coin covers a 100 sat/vbyte fee");
        let spent = spent_outpoints(&psbt);
        let fee = psbt.fee().expect("psbt fee");
        let outputs: Vec<Amount> =
            psbt.unsigned_tx.output.iter().map(|output| output.value).collect();

        assert_eq!(spent, HashSet::from([selected]));
        assert!(!spent.contains(&unselected));

        // a max send sized against a two-input fee would leave change behind instead
        assert_eq!(outputs, vec![Amount::from_sat(50_000) - fee]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn broadcast_transaction_posts_to_node_exactly_once() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let server = set_broadcast_esplora_node(200).await;

        let metadata = WalletMetadata::preview_new();
        let mut wallet = persisted_preview_wallet(metadata.clone());
        mark_wallet_ledger_ready(&mut wallet);
        let (addr, _receiver) = spawn_test_wallet_actor(wallet);

        let result = call!(
            addr.broadcast_signed_payment(SignedPayment::trusted(test_broadcast_transaction()))
        )
        .await
        .expect("broadcast actor responds");

        restore_default_bitcoin_node();
        server.server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        result.expect("broadcast succeeds");
        assert_eq!(server.broadcast_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn broadcast_transaction_propagates_node_error() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let server = set_broadcast_esplora_node(500).await;

        let metadata = WalletMetadata::preview_new();
        let mut wallet = persisted_preview_wallet(metadata.clone());
        mark_wallet_ledger_ready(&mut wallet);
        let (addr, _receiver) = spawn_test_wallet_actor(wallet);

        let error = call!(
            addr.broadcast_signed_payment(SignedPayment::trusted(test_broadcast_transaction()))
        )
        .await
        .expect("broadcast actor responds")
        .expect_err("broadcast node error is returned");

        restore_default_bitcoin_node();
        server.server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert_eq!(server.broadcast_requests.load(Ordering::SeqCst), 1);
        assert!(matches!(error, super::Error::BroadcastError(_)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn terminal_payjoin_fallback_waits_for_node_broadcast() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let server = set_broadcast_esplora_node(200).await;
        let wallet = Wallet::preview_new_wallet();
        let (sender, _receiver) = flume::bounded(10);
        let mut actor = new_test_wallet_actor(wallet, sender);

        actor
            .broadcast_payjoin_terminal_for_shutdown(test_broadcast_transaction())
            .await
            .expect("terminal fallback reaches the node before shutdown returns");

        restore_default_bitcoin_node();
        server.server.abort();
        assert_eq!(server.broadcast_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_retry_cannot_commit_another_sessions_fallback() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        let (sender, receiver) = flume::unbounded();
        let mut actor = new_test_wallet_actor(Wallet::preview_new_wallet(), sender);
        let persister = super::PayjoinSessionPersister::new(actor.db.clone());
        let saved_id = PayjoinSessionId::generate();
        persister
            .create_session(saved_id.clone(), &test_broadcast_transaction(), unix_now_secs())
            .unwrap();

        actor.payjoin_phase = super::PayjoinPhase::UnsavedFallback {
            session_id: PayjoinSessionId::generate(),
            reason: super::FallbackReason::Automatic,
        };
        actor_value(actor.resume_payjoin_session().await).await;

        let saved = actor.db.get_payjoin_sender_session().unwrap().unwrap();
        assert_eq!(saved.session_id, saved_id);
        assert!(saved.pending_action.is_none());
        assert!(matches!(
            receiver.try_recv().unwrap(),
            SingleOrMany::Single(WalletManagerReconcileMessage::SendFlowError(
                super::SendFlowErrorAlert::RecoveryStateNotSaved
            ))
        ));
    }

    impl super::PayjoinActor {
        async fn wait_before_shutdown(
            &mut self,
            release: oneshot::Receiver<()>,
        ) -> ActorResult<()> {
            release.await.unwrap();
            act_zero::Produces::ok(())
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn interrupted_payjoin_quiesce_recovers_the_committed_fallback_once() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        let server = set_pending_broadcast_esplora_node().await;
        let wallet = persisted_preview_wallet(WalletMetadata::preview_new());
        let (sender, _receiver) = flume::unbounded();
        let mut actor = new_test_wallet_actor(wallet, sender);
        let db = actor.db.clone();
        let persister = super::PayjoinSessionPersister::new(db.clone());
        let tx = test_broadcast_transaction();
        let txid = Arc::new(tx.compute_txid().into());
        let child = crate::manager::wallet_manager::payjoin::test_support::terminal_actor(
            persister.clone(),
            tx.clone(),
        );
        let session_id = child.session_id().clone();
        persister.create_session(session_id.clone(), &tx, unix_now_secs()).unwrap();
        actor.spawn_payjoin_actor(child);
        let super::PayjoinPhase::Negotiating(negotiation) = &actor.payjoin_phase else {
            panic!("the child is negotiating");
        };
        let (release, blocked) = oneshot::channel();
        send!(negotiation.actor.wait_before_shutdown(blocked));

        let (authority, preparation) =
            crate::wallet_lifecycle::test_support::begin_wallet_deletion(db.id.clone());

        // poll only once, then let the child finish without consuming its reply
        {
            let mut shutdown = std::pin::pin!(actor.quiesce_for_terminal_shutdown(authority));
            assert!(futures::poll!(&mut shutdown).is_pending());
            release.send(()).unwrap();

            let deadline = crate::test_support::LoadedHostDeadline::after(Duration::from_secs(5));
            while db.get_payjoin_sender_session().unwrap().unwrap().pending_action.is_none() {
                assert!(!deadline.has_passed(), "the child commits the fallback");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        drop(preparation);
        let addr = spawn_actor(actor);
        call!(addr.resume_after_failed_quiesce()).await.unwrap();
        call!(addr.resume_payjoin_session()).await.unwrap();
        wait_for_broadcast_request_count(&server.broadcast_requests, 1).await;
        server.release.send(true).unwrap();
        assert!(wait_for_payjoin_idle(&addr).await);
        server.server.abort();
        restore_default_bitcoin_node();

        assert_eq!(server.broadcast_requests.load(Ordering::SeqCst), 1);
        assert!(db.get_payjoin_sender_session().unwrap().is_none());
        assert_eq!(
            call!(addr.payjoin_status()).await.unwrap(),
            PayjoinStatus::Completed {
                session_id,
                txid,
                kind: PayjoinTransactionKind::Fallback,
                fee_paid: None
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn destructive_quiesce_succeeds_after_terminal_broadcast_failure() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let failed_server = set_broadcast_esplora_node(500).await;
        let wallet = Wallet::preview_new_wallet();
        let (sender, _receiver) = flume::bounded(10);
        let mut actor = new_test_wallet_actor(wallet, sender);
        let (db, _tmp) = new_test_wallet_data_db(actor.wallet.id.clone());
        let terminal_tx = test_broadcast_transaction();
        let persister =
            crate::manager::wallet_manager::payjoin::PayjoinSessionPersister::new(db.clone());
        persister
            .create_session(PayjoinSessionId::generate(), &terminal_tx, unix_now_secs())
            .unwrap();
        actor.spawn_payjoin_actor(
            crate::manager::wallet_manager::payjoin::test_support::terminal_actor(
                persister,
                terminal_tx,
            ),
        );
        actor.use_test_wallet_data_db(db.clone());

        let (authority, preparation) =
            crate::wallet_lifecycle::test_support::begin_wallet_deletion(db.id.clone());
        actor_value(actor.quiesce_for_terminal_shutdown(authority).await).await;
        wait_for_broadcast_request_count(&failed_server.broadcast_requests, 1).await;
        drop(preparation);
        failed_server.server.abort();

        assert!(matches!(actor.payjoin_phase, super::PayjoinPhase::Quiesced { .. }));
        assert_eq!(
            db.get_payjoin_sender_session().unwrap().unwrap().pending_action,
            Some(crate::database::wallet_data::PendingAction::BroadcastFallback),
            "the retry marker must remain after the failed broadcast"
        );

        restore_default_bitcoin_node();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn destructive_quiesce_does_not_wait_for_terminal_broadcast() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let pending_server = set_pending_broadcast_esplora_node().await;
        let wallet = Wallet::preview_new_wallet();
        let (sender, _receiver) = flume::bounded(10);
        let mut actor = new_test_wallet_actor(wallet, sender);
        let (db, _tmp) = new_test_wallet_data_db(actor.wallet.id.clone());
        let terminal_tx = test_broadcast_transaction();
        let persister =
            crate::manager::wallet_manager::payjoin::PayjoinSessionPersister::new(db.clone());
        persister
            .create_session(PayjoinSessionId::generate(), &terminal_tx, unix_now_secs())
            .unwrap();
        persister.set_pending_fallback().unwrap();
        actor.use_test_wallet_data_db(db.clone());

        let (authority, preparation) =
            crate::wallet_lifecycle::test_support::begin_wallet_deletion(db.id.clone());

        // a quiesce that waited on the held broadcast would end at cove-http's 30 second request
        // timeout, so this bound stays well under it rather than taking the loaded-host floor
        async { actor_value(actor.quiesce_for_terminal_shutdown(authority).await).await }
            .with_timeout(Duration::from_secs(10))
            .await
            .expect("destructive quiesce does not wait for a pending node request");
        wait_for_broadcast_request_count(&pending_server.broadcast_requests, 1).await;

        pending_server.release.send(true).expect("pending broadcast request is listening");
        drop(preparation);
        pending_server.server.abort();
        restore_default_bitcoin_node();
    }

    /// A wallet on `network` with one 100,000 sat coin, and a signed-ready PSBT paying a BIP 21
    /// URI with a BIP 77 v2 pj= endpoint, so the payment has a recipient and a change output
    struct PjV2Payment {
        actor: super::WalletActor,
        psbt: bitcoin::Psbt,
        endpoint: String,
        metadata: WalletMetadata,
    }

    impl PjV2Payment {
        async fn new(network: CoveNetwork, address: &str) -> Self {
            // the pj= endpoint comes from the payjoin crate's own test vectors
            let uri = format!(
                "bitcoin:{address}?amount=0.0005&pjos=0&pj=HTTPS://PAYJO.IN/TXJCGKTKXLUUZ%23EX1C4UC6ES-OH1QYPM5JXYNS754Y4R45QWE336QFX6ZR8DQGVQCULVZTV20TFVEYDMFQC-RK1Q0DJS3VVDXWQQTLQ8022QGXSX7ML9PHZ6EDSF6AKEWQG758JPS2EV"
            );
            let parsed =
                cove_types::address::AddressWithNetwork::try_new(&uri).expect("URI parses");
            let endpoint = parsed.payjoin.expect("the URI carries a payjoin endpoint").endpoint;
            let amount =
                Amount::from_sat(parsed.amount.expect("the URI carries an amount").as_sats());

            let mut metadata = WalletMetadata::preview_new();
            metadata.network = network;
            metadata.internal.performed_full_scan_at = Some(1);

            let mut wallet = persisted_preview_wallet(metadata.clone());
            insert_checkpoint(
                &mut wallet.bdk,
                BlockId { height: 1, hash: BlockHash::from_byte_array([1; 32]) },
            );
            receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(100_000));

            // preview wallet skips keychain storage, so save the mnemonic manually for signing
            Keychain::global()
                .save_wallet_key(&metadata.id, test_mnemonic())
                .expect("mnemonic stored in test keychain");

            let (sender, _receiver) = flume::bounded(100);
            let mut actor = new_test_wallet_actor(wallet, sender);

            let result = actor.build_tx(amount, parsed.address, one_sat_vbyte_fee_rate()).await;
            let psbt = actor_value(result).await.expect("psbt is built");

            Self { actor, psbt, endpoint, metadata }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn setup_failure_before_any_status_reports_only_recovery_warning() {
        use crate::manager::wallet_manager::payjoin::test_support::persister_with_store;
        use crate::test_support::payjoin_crash::{CrashSwitch, DurableStep};

        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let _ = rustls::crypto::ring::default_provider().install_default();
        test_keychain();
        crate::database::test_support::init_test_database();

        let PjV2Payment { mut actor, psbt, .. } =
            PjV2Payment::new(CoveNetwork::Bitcoin, "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm")
                .await;
        let (sender, receiver) = flume::unbounded();
        actor.reconciler = MessageSender::new(sender);

        // save the session but refuse the fallback marker when the v1 endpoint fails setup
        let switch = CrashSwitch::after(1);
        actor.payjoin_store = persister_with_store(switch.store(actor.db.clone()));
        let intent = PayjoinIntent::new("https://payjoin.example/pj".to_string(), None);
        let session_id = intent.session_id.clone();
        let result = actor_value(
            actor
                .initiate_approved_payment(
                    ApprovedPayment::trusted(psbt),
                    UnsignedPaymentMode::Payjoin { intent },
                )
                .await,
        )
        .await;

        assert!(matches!(result, Err(super::Error::PayjoinSessionError(_))));
        assert!(receiver.is_empty(), "the caller owns the setup error");
        assert_eq!(switch.steps(), vec![DurableStep::StoreWrite]);
        let saved = actor.payjoin_store.session().unwrap().unwrap();
        assert_eq!(saved.session_id, session_id);
        assert!(saved.pending_action.is_none());
        assert!(matches!(actor.payjoin_phase, super::PayjoinPhase::Idle));

        // the same failure during background recovery has no initiating caller
        let original = bitcoin::consensus::deserialize(saved.fallback_tx.as_ref()).unwrap();
        actor.start_payjoin_fallback_broadcast(session_id, original);
        assert!(matches!(
            receiver.try_recv().unwrap(),
            SingleOrMany::Single(WalletManagerReconcileMessage::SendFlowError(
                super::SendFlowErrorAlert::RecoveryStateNotSaved
            ))
        ));
        assert!(receiver.is_empty(), "no session status accompanies the warning");
    }

    async fn stale_payjoin_payment() -> PjV2Payment {
        let _ = rustls::crypto::ring::default_provider().install_default();
        test_keychain();
        crate::database::test_support::init_test_database();
        let mut payment =
            PjV2Payment::new(CoveNetwork::Bitcoin, "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm")
                .await;

        // confirm a competing spend after the user has already opened the confirmation
        let actor = &mut payment.actor;
        let mut conflict = payment.psbt.unsigned_tx.clone();
        conflict.output = vec![TxOut {
            value: Amount::from_sat(98_000),
            script_pubkey: ScriptBuf::new_op_return([1]),
        }];
        let block = BlockId { height: 2, hash: BlockHash::from_byte_array([2; 32]) };
        insert_checkpoint(&mut actor.wallet.bdk, block);
        bdk_wallet::test_utils::insert_tx(&mut actor.wallet.bdk, conflict.clone());
        bdk_wallet::test_utils::insert_anchor(
            &mut actor.wallet.bdk,
            conflict.compute_txid(),
            ConfirmationBlockTime { block_id: block, confirmation_time: 1 },
        );
        actor.wallet.persist().unwrap();
        payment
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_setup_conflict_belongs_to_the_current_payment() {
        use crate::manager::wallet_manager::payjoin::test_support::persister_with_store;
        use crate::test_support::payjoin_crash::FlakyStore;

        let _guard = crate::test_support::global_state_test_lock().lock().await;

        for refuse_cleanup in [false, true] {
            let PjV2Payment { mut actor, psbt, .. } = stale_payjoin_payment().await;

            if refuse_cleanup {
                // the session and marker commit, then deletion fails
                actor.payjoin_store =
                    persister_with_store(FlakyStore::failing_delete_once(actor.db.clone()));
            }

            let intent = PayjoinIntent::new("https://payjoin.example/pj".to_string(), None);
            let session_id = intent.session_id.clone();
            let mode = UnsignedPaymentMode::Payjoin { intent };
            let result = actor_value(
                actor.initiate_approved_payment(ApprovedPayment::trusted(psbt), mode).await,
            )
            .await;
            let status = actor_value(actor.payjoin_status().await).await;

            if refuse_cleanup {
                assert_eq!(result, Err(super::Error::PayjoinCurrentUnresolved));
                assert_eq!(
                    status,
                    PayjoinStatus::RecoveryRequired { session_id: Some(session_id) }
                );
            } else {
                assert_eq!(result, Err(super::Error::PayjoinCurrentInputsSpent));
                assert_eq!(status, PayjoinStatus::NoPendingRecord);
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_stale_psbt_waits_after_marker() {
        use crate::manager::wallet_manager::payjoin::test_support::persister_with_store;
        use crate::test_support::payjoin_crash::HoldAfterMarker;

        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let PjV2Payment { mut actor, psbt, .. } = stale_payjoin_payment().await;
        let (db, _tmp) = new_test_wallet_data_db(actor.wallet.id.clone());
        assert!(!db.is_isolated());
        actor.use_test_wallet_data_db(db.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        actor.payjoin_store = persister_with_store(Arc::new(HoldAfterMarker(db.clone(), tx)));
        let (sender, receiver) = flume::unbounded();
        actor.reconciler = MessageSender::new(sender);
        let addr = spawn_actor(actor);
        assert_eq!(call!(addr.payjoin_status()).await.unwrap(), PayjoinStatus::NoPendingRecord);
        assert_eq!(call!(addr.check_payjoin_send_gate_for_test()).await.unwrap(), Ok(()));
        let intent = PayjoinIntent::new("https://payjoin.example/pj".to_string(), None);
        let id = intent.session_id.clone();
        let result = call!(addr.initiate_approved_payment(
            ApprovedPayment::trusted(psbt),
            UnsignedPaymentMode::Payjoin { intent }
        ))
        .await
        .unwrap();
        assert_eq!(result, Ok(()));
        let hold = rx.try_recv().expect("real marker has committed");
        let saved = db.get_payjoin_sender_session().unwrap().unwrap();
        assert_eq!(saved.session_id, id);
        assert!(matches!(
            saved.pending_action,
            Some(crate::database::wallet_data::PendingAction::BroadcastFallback)
        ));
        assert!(!call!(addr.payjoin_phase_is_idle_for_test()).await.unwrap());
        let settling = PayjoinStatus::Settling { session_id: id.clone() };
        assert_eq!(call!(addr.payjoin_status()).await.unwrap(), settling);
        let updates = receiver
            .try_iter()
            .filter_map(|message| match message {
                SingleOrMany::Single(WalletManagerReconcileMessage::PayjoinStatusChanged(
                    status,
                )) => Some(status),
                SingleOrMany::Single(WalletManagerReconcileMessage::SendFlowError(error)) => {
                    panic!("unexpected warning {error:?}")
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(updates, vec![settling]);
        assert_eq!(
            call!(addr.check_payjoin_send_gate_for_test()).await.unwrap(),
            Err(super::Error::PayjoinUnresolved)
        );
        drop(hold);
        let deadline = crate::test_support::LoadedHostDeadline::after(Duration::from_secs(3));
        while db.get_payjoin_sender_session().unwrap().is_some() {
            assert!(!deadline.has_passed());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(call!(addr.payjoin_status()).await.unwrap(), PayjoinStatus::NoPendingRecord);
        let mut statuses = Vec::new();
        let outcomes = receiver
            .try_iter()
            .filter_map(|m| match m {
                SingleOrMany::Single(WalletManagerReconcileMessage::SendFlowError(error)) => {
                    Some(error)
                }
                SingleOrMany::Single(WalletManagerReconcileMessage::PayjoinStatusChanged(
                    status,
                )) => {
                    statuses.push(status);
                    None
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(statuses, vec![PayjoinStatus::NoPendingRecord]);
        assert_eq!(outcomes, vec![super::SendFlowErrorAlert::PayjoinInputsSpent]);
    }

    // regression for #1088: the fallback was dispatched once by the failed setup and again by
    // the startup resume that found its session record
    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_setup_fallback_broadcasts_once_with_resume_queued() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        let _ = rustls::crypto::ring::default_provider().install_default();
        test_keychain();
        crate::database::test_support::init_test_database();

        let server = set_broadcast_esplora_node(200).await;
        let PjV2Payment { actor, psbt, metadata, .. } =
            PjV2Payment::new(CoveNetwork::Bitcoin, "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm")
                .await;
        let db = actor.db.clone();

        // startup's resume finds no session yet; the explicit resume below runs after the
        // payment saved its record, as the queued startup resume did in the issue
        let addr = spawn_actor(actor);

        // a v1 endpoint fails sender setup after the session record is saved, so the payment
        // takes the fallback without contacting a payjoin directory
        let intent = PayjoinIntent::new("https://payjoin.example/pj".to_string(), None);
        let result = call!(addr.initiate_approved_payment(
            ApprovedPayment::trusted(psbt),
            UnsignedPaymentMode::Payjoin { intent }
        ))
        .await
        .expect("initiate_payment actor responds");

        // the send gate and failed-quiesce recovery resume the same way
        call!(addr.resume_payjoin_session()).await.expect("actor responds");
        let idle = wait_for_payjoin_idle(&addr).await;

        // a duplicate dispatch posts to the local node right after the first, so this window
        // is the signal on master, where it saw three posts
        tokio::time::sleep(Duration::from_millis(200)).await;
        let payjoin_session = db.get_payjoin_sender_session().expect("payjoin session reads");

        restore_default_bitcoin_node();
        server.server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        result.expect("payjoin payment falls back");
        assert_eq!(server.broadcast_requests.load(Ordering::SeqCst), 1, "fallback broadcasts");
        assert!(idle, "the applied fallback returns the payjoin phase to idle");
        assert!(payjoin_session.is_none(), "the applied fallback clears its session record");
    }

    // a screen opened as the wallet starts reads its status before anything else reaches the
    // actor, and must already see the session the previous app run left behind
    #[tokio::test(flavor = "current_thread")]
    async fn first_payjoin_status_read_reports_the_stored_session() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        let _ = rustls::crypto::ring::default_provider().install_default();
        test_keychain();
        crate::database::test_support::init_test_database();

        let server = set_broadcast_esplora_node(200).await;
        let PjV2Payment { actor, metadata, .. } =
            PjV2Payment::new(CoveNetwork::Bitcoin, "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm")
                .await;

        // the previous run committed the fallback and exited before broadcasting it
        let fallback_tx = test_broadcast_transaction();
        let session_id = PayjoinSessionId::generate();
        let persister =
            crate::manager::wallet_manager::payjoin::PayjoinSessionPersister::new(actor.db.clone());
        persister.create_session(session_id.clone(), &fallback_tx, unix_now_secs()).unwrap();
        persister.set_pending_fallback().unwrap();

        let addr = spawn_actor(actor);
        let status = call!(addr.payjoin_status()).await.expect("actor responds");
        let idle = wait_for_payjoin_idle(&addr).await;

        restore_default_bitcoin_node();
        server.server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert_eq!(
            status,
            PayjoinStatus::Broadcasting {
                session_id,
                txid: Arc::new(fallback_tx.compute_txid().into()),
                kind: PayjoinTransactionKind::Fallback,
            },
            "the first read reports the stored session's broadcast"
        );
        assert!(idle, "the stored fallback finishes broadcasting");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_direct_esplora_stall_ends_without_a_second_post() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        let server = set_pending_broadcast_esplora_node().await;
        let node = crate::database::Database::global().global_config.selected_node();
        let client = crate::node::client::NodeClient::for_payjoin(&node).await.unwrap();
        let timeout = node.route().unwrap().timeouts().request;

        let (result, ()) =
            tokio::join!(client.broadcast_transaction(test_broadcast_transaction()), async {
                wait_for_broadcast_request_count(&server.broadcast_requests, 1).await;
                tokio::time::pause();
                tokio::time::advance(timeout + Duration::from_secs(1)).await;
            });

        tokio::time::resume();
        server.server.abort();
        restore_default_bitcoin_node();

        assert!(matches!(result, Err(crate::node::client::Error::EsploraBroadcast(_))));
        assert_eq!(server.broadcast_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_skips_a_node_deselected_during_connection() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        let old = set_height_esplora_node(100, Duration::from_millis(500)).await;
        let wallet = Wallet::preview_new_wallet();
        let (sender, _receiver) = flume::unbounded();
        let mut actor = new_test_wallet_actor(wallet, sender);
        let persister = super::PayjoinSessionPersister::new(actor.db.clone());
        let tx = test_broadcast_transaction();
        persister.create_session(PayjoinSessionId::generate(), &tx, unix_now_secs()).unwrap();
        persister.set_pending_fallback().unwrap();

        let (outcome, new) =
            tokio::join!(actor.broadcast_payjoin_terminal_for_shutdown(tx), async {
                wait_for_height_request_count(&old, 1).await;
                set_broadcast_esplora_node(200).await
            });

        old.server.abort();
        new.server.abort();
        restore_default_bitcoin_node();

        assert_eq!(old.broadcast_requests.load(Ordering::SeqCst), 0);
        assert_eq!(new.broadcast_requests.load(Ordering::SeqCst), 0);
        assert!(outcome.is_err());
        assert!(actor.db.get_payjoin_sender_session().unwrap().unwrap().pending_action.is_some());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_reopen_joins_the_pending_broadcast() {
        use crate::manager::wallet_manager::{RustWalletManager, WalletManagerError};
        use crate::wallet_lifecycle::WalletLifecycleFailure;

        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        test_keychain();

        crate::database::Database::global()
            .global_config
            .set_selected_network(CoveNetwork::Bitcoin)
            .unwrap();

        let server = set_pending_broadcast_esplora_node().await;
        let PjV2Payment { mut actor, psbt, metadata, .. } =
            PjV2Payment::new(CoveNetwork::Bitcoin, "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm")
                .await;

        actor.wallet.persist().unwrap();
        let db = actor.db.clone();
        drop(actor);

        let manager = RustWalletManager::try_new(metadata.id.clone()).unwrap();
        let stop = manager.actor.termination();

        call!(manager.actor.initiate_approved_payment(
            ApprovedPayment::trusted(psbt),
            UnsignedPaymentMode::Payjoin {
                intent: PayjoinIntent::new("https://payjoin.example/pj".to_string(), None)
            }
        ))
        .await
        .unwrap()
        .unwrap();

        wait_for_broadcast_request_count(&server.broadcast_requests, 1).await;
        let saved = db.get_payjoin_sender_session().unwrap().unwrap();
        let txid = super::TerminalTransaction::committed(saved.clone()).unwrap().tx.compute_txid();
        let count = || server.broadcast_requests.load(Ordering::SeqCst);
        assert_eq!(count(), 1);

        drop(manager);
        stop.with_timeout(crate::test_support::loaded_host_wait(Duration::from_secs(15)))
            .await
            .expect("ordinary close finishes");
        assert_eq!(db.get_payjoin_sender_session().unwrap(), Some(saved.clone()));

        let deadline = crate::test_support::LoadedHostDeadline::after(Duration::from_secs(5));
        let reopened = loop {
            match RustWalletManager::try_new(metadata.id.clone()) {
                Err(WalletManagerError::WalletLifecycle(
                    WalletLifecycleFailure::ManagerClosing { .. },
                )) => {
                    assert!(!deadline.has_passed());
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                other => break other.unwrap(),
            }
        };

        call!(reopened.actor.resume_payjoin_session()).await.unwrap();
        assert!(!call!(reopened.actor.payjoin_phase_is_idle_for_test()).await.unwrap());
        tokio::time::sleep(Duration::from_millis(200)).await;
        let held = count();
        assert_eq!(db.get_payjoin_sender_session().unwrap(), Some(saved));

        server.release.send(true).unwrap();
        assert!(wait_for_payjoin_idle(&reopened.actor).await);
        assert!(db.get_payjoin_sender_session().unwrap().is_none());

        let stop = reopened.actor.termination();
        drop(reopened);
        stop.with_timeout(crate::test_support::loaded_host_wait(Duration::from_secs(15)))
            .await
            .unwrap();

        let wallet = Wallet::load_for_test(metadata.id).unwrap();
        assert!(wallet.bdk.get_tx(txid).is_some());
        server.server.abort();
        restore_default_bitcoin_node();

        assert_eq!(held, 1, "reopening must not overlap requests");
        assert_eq!(count(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_shutdown_keeps_the_held_broadcast() {
        check_payjoin_shutdown(false).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_shutdown_holds_the_result_until_resume() {
        check_payjoin_shutdown(true).await;
    }

    async fn check_payjoin_shutdown(complete_before_resume: bool) {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        let server = set_pending_broadcast_esplora_node().await;
        let wallet = persisted_preview_wallet(WalletMetadata::preview_new());
        let (sender, receiver) = flume::unbounded();
        let actor = new_test_wallet_actor(wallet, sender);
        let db = actor.db.clone();
        let persister = super::PayjoinSessionPersister::new(db.clone());
        let session_id = PayjoinSessionId::generate();
        let tx = test_broadcast_transaction();
        let txid: Arc<super::TxId> = Arc::new(tx.compute_txid().into());
        persister.create_session(session_id.clone(), &tx, unix_now_secs()).unwrap();
        persister.set_pending_fallback().unwrap();

        let addr = spawn_actor(actor);
        wait_for_broadcast_request_count(&server.broadcast_requests, 1).await;
        let (authority, preparation) =
            crate::wallet_lifecycle::test_support::begin_wallet_deletion(db.id.clone());

        call!(addr.quiesce_for_terminal_shutdown(authority))
            .with_timeout(Duration::from_secs(10))
            .await
            .expect("shutdown does not wait for the node")
            .expect("the wallet quiesces");

        tokio::time::sleep(Duration::from_millis(200)).await;
        let requests = server.broadcast_requests.load(Ordering::SeqCst);
        let active = !call!(addr.payjoin_phase_is_idle_for_test()).await.unwrap();

        assert_eq!(
            call!(addr.payjoin_status()).await.unwrap(),
            PayjoinStatus::Broadcasting {
                session_id: session_id.clone(),
                txid: txid.clone(),
                kind: PayjoinTransactionKind::Fallback,
            }
        );

        if complete_before_resume {
            server.release.send(true).unwrap();
            let deadline = crate::test_support::LoadedHostDeadline::after(Duration::from_secs(2));

            while !call!(addr.payjoin_result_held_for_test()).await.unwrap() {
                assert!(!deadline.has_passed(), "the paused wallet receives the result");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            assert!(db.get_payjoin_sender_session().unwrap().is_some());
        }

        call!(addr.resume_after_failed_quiesce()).await.unwrap();
        assert!(db.get_payjoin_sender_session().unwrap().is_some());
        drop(preparation);

        if !complete_before_resume {
            server.release.send(true).unwrap();
        }

        let idle = wait_for_payjoin_idle(&addr).await;
        server.server.abort();
        restore_default_bitcoin_node();

        assert_eq!(requests, 1, "shutdown must not submit the transaction again");
        assert!(active && idle, "the original request owns the phase until completion");
        assert!(db.get_payjoin_sender_session().unwrap().is_none());
        assert_eq!(server.broadcast_requests.load(Ordering::SeqCst), 1);

        assert_eq!(
            call!(addr.payjoin_status()).await.unwrap(),
            PayjoinStatus::Completed {
                session_id,
                txid,
                kind: PayjoinTransactionKind::Fallback,
                fee_paid: None
            }
        );

        let completions = receiver
            .try_iter()
            .filter(|batch| {
                matches!(
                    batch,
                    SingleOrMany::Single(WalletManagerReconcileMessage::PayjoinStatusChanged(
                        PayjoinStatus::Completed { .. }
                    ))
                )
            })
            .count();
        assert_eq!(completions, 1, "the wallet applies the result once");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_before_startup_resume_preserves_the_saved_payment() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        test_keychain();
        crate::database::test_support::init_test_database();
        let PjV2Payment { mut actor, psbt, endpoint, metadata } =
            PjV2Payment::new(CoveNetwork::Bitcoin, "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm")
                .await;

        let (db, _tmp) = new_test_wallet_data_db(actor.wallet.id.clone());
        actor.use_test_wallet_data_db(db.clone());
        let saved = test_broadcast_transaction();
        assert_ne!(saved.compute_txid(), psbt.unsigned_tx.compute_txid());
        super::PayjoinSessionPersister::new(db.clone())
            .create_session(PayjoinSessionId::generate(), &saved, unix_now_secs())
            .unwrap();
        let before = db.get_payjoin_sender_session().unwrap().unwrap();

        // run the send handler before startup gets its turn to resume the saved session
        let result = actor_value(
            actor
                .initiate_approved_payment(
                    ApprovedPayment::trusted(psbt),
                    UnsignedPaymentMode::Payjoin { intent: PayjoinIntent::new(endpoint, None) },
                )
                .await,
        )
        .await;
        let after = db.get_payjoin_sender_session().unwrap().unwrap();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert_eq!(after, before, "the earlier payment must keep its exact recovery record");
        assert!(actor.payjoin_phase.is_idle(), "no new broadcast started");
        assert!(matches!(result, Err(super::Error::PayjoinUnresolved)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn duplicate_payjoin_terminal_dispatch_broadcasts_once() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let pending_server = set_pending_broadcast_esplora_node().await;
        let mut wallet = Wallet::preview_new_wallet();
        mark_wallet_ledger_ready(&mut wallet);
        let (db, _tmp) = new_test_wallet_data_db(wallet.id.clone());
        let fallback_tx = test_broadcast_transaction();
        let session_id = PayjoinSessionId::generate();
        crate::manager::wallet_manager::payjoin::PayjoinSessionPersister::new(db.clone())
            .create_session(session_id.clone(), &fallback_tx, unix_now_secs())
            .unwrap();

        let (addr, _receiver) = spawn_test_wallet_actor(wallet);
        call!(addr.set_test_wallet_data_db(db.clone())).await.expect("actor responds");

        // the node holds the first broadcast, so a second dispatch cannot find it in the wallet
        call!(addr.handle_payjoin_fallback(session_id.clone(), fallback_tx.clone()))
            .await
            .expect("actor responds");
        call!(addr.handle_payjoin_fallback(session_id, fallback_tx)).await.expect("actor responds");
        wait_for_broadcast_request_count(&pending_server.broadcast_requests, 1).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let held_broadcasts = pending_server.broadcast_requests.load(Ordering::SeqCst);

        pending_server.release.send(true).expect("pending broadcast request is listening");
        let idle = wait_for_payjoin_idle(&addr).await;

        let payjoin_session = db.get_payjoin_sender_session().expect("payjoin session reads");
        pending_server.server.abort();
        restore_default_bitcoin_node();

        assert_eq!(held_broadcasts, 1, "the duplicate dispatch does not post again");
        assert_eq!(pending_server.broadcast_requests.load(Ordering::SeqCst), 1);
        assert!(idle, "the applied broadcast returns the payjoin phase to idle");
        assert!(payjoin_session.is_none(), "the applied broadcast clears its session record");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_sender_accepts_signed_payment_with_change() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        let _ = rustls::crypto::ring::default_provider().install_default();
        test_keychain();
        crate::database::test_support::init_test_database();

        let PjV2Payment { mut actor, psbt, endpoint, metadata } =
            PjV2Payment::new(CoveNetwork::Bitcoin, "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm")
                .await;

        let signed = actor.build_payjoin_sender_for_test(psbt, endpoint).await;
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        let signed = signed.expect("payjoin sender builds for one recipient and change");
        assert_eq!(signed.unsigned_tx.output.len(), 2, "the payment has a change output");
        assert!(
            signed.outputs.iter().all(|output| output.bip32_derivation.is_empty()),
            "signing clears output derivations, so they cannot identify the change"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slow_height_refresh_does_not_block_unrelated_actor_messages() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let server = set_height_esplora_node(321, Duration::from_millis(500)).await;

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let (addr, _receiver) = spawn_test_wallet_actor(wallet);

        let height = call!(addr.get_height(true));
        tokio::time::sleep(Duration::from_millis(50)).await;

        let balance = call!(addr.balance())
            .with_timeout(Duration::from_millis(100))
            .await
            .expect("balance is not blocked by height refresh")
            .expect("balance actor message completes");
        let _balance = balance;

        let height = height.await.expect("height actor message completes").expect("height loads");

        restore_default_bitcoin_node();
        server.server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert_eq!(height, 321);
        assert!(server.requests.load(Ordering::SeqCst) > 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn selected_node_change_rebuilds_cached_wallet_client() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let first_server = set_height_esplora_node(111, Duration::ZERO).await;

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let (addr, _receiver) = spawn_test_wallet_actor(wallet);

        let first_height = call!(addr.get_height(true))
            .await
            .expect("first height actor responds")
            .expect("first node height loads");

        let second_server = set_height_esplora_node(222, Duration::ZERO).await;
        let second_height = call!(addr.get_height(true))
            .await
            .expect("second height actor responds")
            .expect("selected node height loads");

        restore_default_bitcoin_node();
        first_server.server.abort();
        second_server.server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert_eq!(first_height, 111);
        assert_eq!(second_height, 222);
        assert!(second_server.height_requests.load(Ordering::SeqCst) > 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stale_node_refresh_cannot_overwrite_new_node_height() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let first_server = set_height_esplora_node(333, Duration::from_millis(300)).await;

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let (addr, _receiver) = spawn_test_wallet_actor(wallet);

        let first_height = call!(addr.get_height(true));
        wait_for_height_request_count(&first_server, 2).await;

        let second_server = set_height_esplora_node(222, Duration::ZERO).await;
        let second_height = call!(addr.get_height(true))
            .await
            .expect("second height actor responds")
            .expect("selected node height loads");
        let first_error = first_height
            .await
            .expect("first height actor responds")
            .expect_err("stale node height is rejected");

        tokio::time::sleep(Duration::from_millis(400)).await;
        let cached_height = call!(addr.cached_height_for_test())
            .await
            .expect("cached height actor responds")
            .expect("selected node height is cached");
        let persisted_height = persisted_wallet_metadata(&metadata)
            .internal
            .last_height_fetched
            .expect("selected node height is persisted")
            .block_height;

        restore_default_bitcoin_node();
        first_server.server.abort();
        second_server.server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert_eq!(first_error, super::Error::GetHeightError);
        assert_eq!(second_height, 222);
        assert_eq!(cached_height, 222);
        assert_eq!(persisted_height, 222);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shutdown_during_confirmation_block_refresh_stops_targeted_scan() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let server = set_height_esplora_node(10, Duration::from_millis(300)).await;

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let (addr, _receiver) = spawn_test_wallet_actor(wallet);
        let tx_id = Txid::all_zeros();

        call!(addr.handle_transaction_watcher_event(TransactionWatcherEvent::ConfirmedObserved {
            tx_id
        }))
        .await
        .expect("confirmation event actor responds");
        wait_for_height_request_count(&server, 2).await;
        let height_requests_at_shutdown = server.height_requests.load(Ordering::SeqCst);

        call!(addr.shutdown()).await.expect("wallet actor shuts down");
        tokio::time::sleep(Duration::from_millis(700)).await;

        restore_default_bitcoin_node();
        server.server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert_eq!(server.height_requests.load(Ordering::SeqCst), height_requests_at_shutdown);
        assert_eq!(server.transaction_requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confirmed_transaction_monitoring_returns_before_height_refresh_and_reconciles() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let server = set_height_esplora_node(10, Duration::from_millis(500)).await;

        let metadata = WalletMetadata::preview_new();
        let mut wallet = persisted_preview_wallet(metadata.clone());
        insert_checkpoint(
            &mut wallet.bdk,
            BlockId { height: 1, hash: BlockHash::from_byte_array([2; 32]) },
        );
        let outpoint = receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(20_000));
        let (addr, receiver) = spawn_test_wallet_actor(wallet);

        call!(addr.monitor_transaction_confirmation(outpoint.txid))
            .with_timeout(Duration::from_millis(200))
            .await
            .expect("local confirmation monitoring does not wait for node height")
            .expect("confirmation monitoring starts");
        let presentation = wait_for_transaction_details_update(&receiver).await;

        restore_default_bitcoin_node();
        server.server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert_eq!(presentation.confirmations(), Some(10));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn repeated_confirmation_events_coalesce_targeted_transaction_scan() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let server = set_height_esplora_node(10, Duration::from_millis(300)).await;

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let (addr, _receiver) = spawn_test_wallet_actor(wallet);
        let tx_id = Txid::all_zeros();

        wait_for_height_request_count(&server, 1).await;
        tokio::time::sleep(Duration::from_millis(350)).await;
        server.height_requests.store(0, Ordering::SeqCst);

        call!(addr.handle_transaction_watcher_event(TransactionWatcherEvent::ConfirmedObserved {
            tx_id
        }))
        .await
        .expect("first confirmation event starts targeted scan");
        call!(addr.handle_transaction_watcher_event(TransactionWatcherEvent::ConfirmedObserved {
            tx_id
        }))
        .await
        .expect("duplicate confirmation event is coalesced");
        let active_scan_count = call!(addr.active_targeted_transaction_scan_count_for_test())
            .await
            .expect("active scan count is available");
        wait_for_height_request_count(&server, 1).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        call!(addr.shutdown()).await.expect("wallet actor shuts down");
        restore_default_bitcoin_node();
        server.server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert_eq!(active_scan_count, 1);
        assert_eq!(server.height_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shutdown_during_confirmation_height_refresh_stops_targeted_sync() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let server = set_height_esplora_node(10, Duration::from_millis(300)).await;

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let (addr, _receiver) = spawn_test_wallet_actor(wallet);

        call!(addr.start_targeted_transaction_scan_after_block_refresh_for_test(Txid::all_zeros()))
            .await
            .expect("targeted scan actor responds");
        wait_for_height_request_count(&server, 2).await;

        call!(addr.shutdown()).await.expect("wallet actor shuts down");
        tokio::time::sleep(Duration::from_millis(500)).await;

        restore_default_bitcoin_node();
        server.server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert_eq!(server.transaction_requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn targeted_sync_completion_after_shutdown_does_not_change_actor_state() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let server = set_height_esplora_node(10, Duration::ZERO).await;

        let wallet = Wallet::preview_new_wallet();
        let (addr, _receiver) = spawn_test_wallet_actor(wallet);

        call!(addr.complete_targeted_sync_after_shutdown_for_test(Txid::all_zeros()))
            .await
            .expect("stale targeted sync completion is handled");
        let state = call!(addr.actor_state_for_test())
            .await
            .expect("actor state is available after stale completion");

        restore_default_bitcoin_node();
        server.server.abort();

        assert_eq!(state, ActorState::Initial);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn transaction_watcher_retries_after_initial_node_client_failure() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        set_invalid_bitcoin_electrum_node();

        let mut wallet = Wallet::preview_new_wallet();
        let pending =
            receive_output(&mut wallet.bdk, Amount::from_sat(20_000), ReceiveTo::Mempool(1));
        let tx_id = pending.txid;
        let (addr, _receiver) = spawn_test_wallet_actor(wallet);

        call!(addr.start_transaction_watcher(tx_id)).await.expect("transaction watcher starts");
        let watcher = call!(addr.transaction_watcher_for_test(tx_id))
            .await
            .expect("wallet actor responds")
            .expect("transaction watcher is registered");

        call!(watcher.probe()).await.expect("transaction watcher starts");
        call!(watcher.probe()).await.expect("initial watcher poll starts");

        // the initial poll already took the invalid node, so only the retry can reach this one
        let server = set_height_esplora_node(1, Duration::ZERO).await;

        // the initial client build runs on the global blocking pool in real time, so the paused
        // clock may only move once its failure has scheduled the retry
        let deadline = crate::test_support::LoadedHostDeadline::after(Duration::from_secs(1));
        let mut failures = 0;
        while failures == 0 && !deadline.has_passed() {
            tokio::task::yield_now().await;
            failures = call!(watcher.consecutive_failures_for_test())
                .await
                .expect("transaction watcher responds");
        }

        assert_eq!(failures, 1, "the initial node client build must fail");

        // let the retry's sleep start before the clock moves past it
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }

        for _ in 0..10 {
            tokio::time::advance(Duration::from_secs(31)).await;
            for _ in 0..100 {
                if server.requests.load(Ordering::SeqCst) > 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        }

        // the advances above bound the retry on the paused clock, while the request it makes is
        // real IO, so this gives it time to land on the wall clock
        let deadline = crate::test_support::LoadedHostDeadline::after(Duration::from_secs(1));
        while server.requests.load(Ordering::SeqCst) == 0 && !deadline.has_passed() {
            tokio::task::yield_now().await;
        }

        call!(watcher.stop_watching()).await.expect("transaction watcher stops");

        restore_default_bitcoin_node();
        server.server.abort();

        assert!(server.requests.load(Ordering::SeqCst) > 0, "transaction watcher must retry");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_watcher_quiescence_keeps_every_watcher_owned_for_resume() {
        // the actor opens its wallet database at the shared wallet-data root
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        test_keychain();

        let mut wallet = Wallet::preview_new_wallet();
        let pending =
            receive_output(&mut wallet.bdk, Amount::from_sat(20_000), ReceiveTo::Mempool(1));
        let tx_id = pending.txid;
        let (sender, _receiver) = flume::bounded(100);
        let mut actor = new_test_wallet_actor(wallet, sender);

        actor.start_transaction_watcher(tx_id).await.expect("transaction watcher starts");
        let watcher = actor
            .transaction_watchers
            .get(&tx_id)
            .cloned()
            .expect("transaction watcher is registered");
        let release = Arc::new(Notify::new());
        let (started_sender, started_receiver) = oneshot::channel();
        send!(watcher.block_for_test(started_sender, release.clone()));
        started_receiver.await.expect("watcher blocker starts");

        let mut first_error = None;
        assert!(
            actor
                .quiesce_transaction_watchers(&mut first_error)
                .with_timeout(Duration::from_millis(10))
                .await
                .is_err(),
            "quiescence is cancelled while the watcher stop is queued"
        );
        assert_eq!(
            (
                actor.transaction_watchers.contains_key(&tx_id),
                actor.quiesced_transaction_watchers.contains(&tx_id),
            ),
            (true, false),
            "the actor retains the active watcher until its stop request succeeds"
        );

        release.notify_one();
        actor.resume_transaction_watchers().await.expect("resume restores the cancelled watcher");
        assert_eq!(
            (
                actor.transaction_watchers.contains_key(&tx_id),
                actor.quiesced_transaction_watchers.contains(&tx_id),
            ),
            (true, false)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_or_failed_watcher_resume_retains_restart_ownership() {
        // the actor opens its wallet database at the shared wallet-data root
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        test_keychain();

        let mut wallet = Wallet::preview_new_wallet();
        let pending =
            receive_output(&mut wallet.bdk, Amount::from_sat(20_000), ReceiveTo::Mempool(1));
        let tx_id = pending.txid;
        let (sender, _receiver) = flume::bounded(100);
        let mut actor = new_test_wallet_actor(wallet, sender);

        actor.start_transaction_watcher(tx_id).await.expect("transaction watcher starts");
        let watcher = actor
            .transaction_watchers
            .get(&tx_id)
            .cloned()
            .expect("transaction watcher is registered");
        let release = Arc::new(Notify::new());
        let (started_sender, started_receiver) = oneshot::channel();
        send!(watcher.block_for_test(started_sender, release.clone()));
        started_receiver.await.expect("watcher blocker starts");
        assert!(
            actor
                .resume_transaction_watchers()
                .with_timeout(Duration::from_millis(10))
                .await
                .is_err(),
            "resume is cancelled while confirming the old watcher is stopped"
        );
        assert_eq!(
            (
                actor.transaction_watchers.contains_key(&tx_id),
                actor.quiesced_transaction_watchers.contains(&tx_id),
            ),
            (true, false),
            "cancelled reconciliation leaves the retained watcher actor-owned"
        );

        release.notify_one();
        watcher.send_mut(Box::new(|_| Box::pin(async { true })));
        watcher.termination().await;
        actor
            .resume_transaction_watchers()
            .await
            .expect("a terminated retained watcher is restarted");
        assert_eq!(
            (
                actor.transaction_watchers.contains_key(&tx_id),
                actor.quiesced_transaction_watchers.contains(&tx_id),
            ),
            (true, false),
            "resume replaces the failed retained watcher without losing its restart ID"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn height_staleness_windows_return_cached_or_refresh_as_before() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        set_unreachable_bitcoin_esplora_node();

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let (addr, _receiver) = spawn_test_wallet_actor(wallet);
        call!(addr.set_last_height_fetched_for_test(Duration::from_secs(10), 42))
            .await
            .expect("test height is set");

        let fresh_cached_height = call!(addr.get_height(false))
            .await
            .expect("height actor responds")
            .expect("fresh cache is returned");

        let server = set_height_esplora_node(88, Duration::ZERO).await;
        call!(addr.set_last_height_fetched_for_test(Duration::from_secs(30), 42))
            .await
            .expect("test height is set");

        let stale_cached_height =
            call!(addr.get_height(false)).await.expect("height actor responds").expect("height");
        wait_for_persisted_height(&metadata, 88).await;

        restore_default_bitcoin_node();
        server.server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert_eq!(fresh_cached_height, 42);
        assert_eq!(stale_cached_height, 42);
        assert!(server.requests.load(Ordering::SeqCst) > 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn height_refresh_completion_updates_state_and_persists() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let server = set_height_esplora_node(144, Duration::ZERO).await;

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let (addr, _receiver) = spawn_test_wallet_actor(wallet);

        let height = call!(addr.get_height(true))
            .await
            .expect("height actor responds")
            .expect("height refresh succeeds");
        let cached_height = call!(addr.cached_height_for_test())
            .await
            .expect("cached height actor responds")
            .expect("cached height is available");
        wait_for_persisted_height(&metadata, 144).await;

        restore_default_bitcoin_node();
        server.server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert_eq!(height, 144);
        assert_eq!(cached_height, 144);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_forced_height_refreshes_dedup_and_keep_height_monotonic() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let server = set_height_sequence_esplora_node(vec![150], Duration::from_millis(200)).await;

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let (addr, _receiver) = spawn_test_wallet_actor(wallet);

        tokio::time::sleep(Duration::from_millis(300)).await;
        server.height_requests.store(0, Ordering::SeqCst);
        call!(addr.set_last_height_fetched_for_test(Duration::from_secs(200), 200))
            .await
            .expect("test height is set");

        let first = call!(addr.get_height(true));
        let second = call!(addr.get_height(true));
        let (first, second) = tokio::join!(first, second);

        let first = first.expect("first height actor responds").expect("first height loads");
        let second = second.expect("second height actor responds").expect("second height loads");
        let cached_height = call!(addr.cached_height_for_test())
            .await
            .expect("cached height actor responds")
            .expect("cached height is available");

        restore_default_bitcoin_node();
        server.server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert_eq!(first, 200);
        assert_eq!(second, 200);
        assert_eq!(cached_height, 200);
        assert_eq!(server.height_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mnemonic_address_type_switch_restarts_wallet_scan() {
        let _guard = address_type_switch_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let server = set_test_bitcoin_esplora_node().await;

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        test_keychain().save_wallet_key(&wallet.id, test_mnemonic()).expect("mnemonic is saved");

        let (addr, receiver) = spawn_test_wallet_actor(wallet);
        drain_reconcile_messages(&receiver);

        call!(addr.switch_private_wallet_to_new_address_type(WalletAddressType::Legacy))
            .await
            .expect("address type switch actor responds")
            .expect("address type switches");

        wait_for_wallet_scan_started(&receiver).await;

        restore_default_bitcoin_node();
        server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);
    }

    // regression for #987: wrapped segwit had no origin format, so a switch kept the origin of
    // the previous address type
    #[tokio::test(flavor = "current_thread")]
    async fn switching_to_wrapped_segwit_stores_its_bip49_origin() {
        let _guard = address_type_switch_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let server = set_test_bitcoin_esplora_node().await;

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        test_keychain().save_wallet_key(&wallet.id, test_mnemonic()).expect("mnemonic is saved");

        let (addr, receiver) = spawn_test_wallet_actor(wallet);
        drain_reconcile_messages(&receiver);

        call!(addr.switch_private_wallet_to_new_address_type(WalletAddressType::WrappedSegwit))
            .await
            .expect("address type switch actor responds")
            .expect("address type switches");

        let stored = persisted_wallet_metadata(&metadata);

        restore_default_bitcoin_node();
        server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert_eq!(stored.address_type, WalletAddressType::WrappedSegwit);
        assert_eq!(stored.origin.as_deref(), Some("sh(wpkh([73c5da0a/49'/0'/0']))"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn published_reload_failure_moves_live_metadata_forward_and_reports_recovery() {
        let _guard = address_type_switch_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let server = set_test_bitcoin_esplora_node().await;

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let (addr, _receiver) = spawn_test_wallet_actor(wallet);

        let error = call!(addr.finish_published_address_switch_with_reload_failure_for_test(
            WalletAddressType::Legacy
        ))
        .await
        .expect("actor responds")
        .expect_err("published reload failure is recovery pending");
        let (wallet_metadata, shared_metadata, uses_persistent_storage) =
            call!(addr.address_switch_metadata_owners_for_test())
                .await
                .expect("metadata owners are available");

        let super::Error::AddressTypeSwitchCommittedWithRecoveryPending { address_type, failures } =
            error
        else {
            panic!("published reload failure must be classified as committed")
        };
        assert_eq!(address_type, WalletAddressType::Legacy);
        assert!(failures.iter().any(|failure| {
            failure.stage
                == crate::manager::wallet_manager::AddressTypeSwitchRecoveryStage::StoreReload
                && failure.source_detail == "injected reload failure"
        }));
        assert_eq!(wallet_metadata.address_type, WalletAddressType::Legacy);
        assert_eq!(shared_metadata.address_type, WalletAddressType::Legacy);
        assert!(
            !uses_persistent_storage,
            "the published reload failure leaves the live placeholder in memory"
        );
        assert_eq!(persisted_wallet_metadata(&metadata).address_type, WalletAddressType::Legacy);

        restore_default_bitcoin_node();
        server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mnemonic_address_type_switch_updates_keychain_descriptor_pair() {
        let _guard = address_type_switch_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let server = set_test_bitcoin_esplora_node().await;

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        test_keychain()
            .save_wallet_key(&metadata.id, test_mnemonic())
            .expect("wallet secret is saved");
        test_keychain()
            .save_public_descriptor(
                &metadata.id,
                wallet.bdk.public_descriptor(KeychainKind::External).clone(),
                wallet.bdk.public_descriptor(KeychainKind::Internal).clone(),
            )
            .expect("wallet descriptors are saved");
        let (old_external, old_internal) = test_keychain()
            .get_public_descriptor(&metadata.id)
            .expect("wallet descriptors load from keychain")
            .expect("wallet descriptors are saved");

        assert!(matches!(old_external.desc_type(), DescriptorType::Wpkh));
        assert!(matches!(old_internal.desc_type(), DescriptorType::Wpkh));

        let (addr, receiver) = spawn_test_wallet_actor(wallet);
        drain_reconcile_messages(&receiver);

        call!(addr.switch_private_wallet_to_new_address_type(WalletAddressType::Legacy))
            .await
            .expect("address type switch actor responds")
            .expect("address type switches");

        let (new_external, new_internal) = test_keychain()
            .get_public_descriptor(&metadata.id)
            .expect("updated wallet descriptors load from keychain")
            .expect("updated wallet descriptors are saved");
        assert!(matches!(new_external.desc_type(), DescriptorType::Pkh));
        assert!(matches!(new_internal.desc_type(), DescriptorType::Pkh));

        restore_default_bitcoin_node();
        server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn published_address_switch_heals_failed_keychain_write_on_reload() {
        let _guard = address_type_switch_test_lock().lock().await;

        crate::database::test_support::init_test_database();

        let metadata = WalletMetadata::preview_new();
        let mut wallet = persisted_preview_wallet(metadata.clone());
        let original_pair = (
            wallet.bdk.public_descriptor(KeychainKind::External).clone(),
            wallet.bdk.public_descriptor(KeychainKind::Internal).clone(),
        );
        test_keychain()
            .save_wallet_key(&metadata.id, test_mnemonic())
            .expect("wallet secret is saved");
        test_keychain()
            .save_public_descriptor(&metadata.id, original_pair.0.clone(), original_pair.1.clone())
            .expect("original descriptor pair is saved");
        crate::test_support::shared_mock_keychain().fail_save_at(1);

        let outcome = wallet
            .switch_private_wallet_to_new_address_type(WalletAddressType::Legacy)
            .expect("replacement store is published");
        assert!(
            outcome
                .durability_error
                .as_deref()
                .is_some_and(|error| error.contains("wallet descriptors")),
            "the failed keychain mirror is reported as recovery pending"
        );

        let stale_pair = test_keychain()
            .get_public_descriptor(&metadata.id)
            .expect("stale descriptor pair is readable")
            .expect("original descriptor pair remains");
        assert_eq!(stale_pair, original_pair);

        let mut target_metadata = metadata.clone();
        target_metadata.address_type = WalletAddressType::Legacy;
        crate::database::Database::global()
            .wallets
            .replace_wallet_metadata(target_metadata.clone())
            .expect("published metadata is persisted");
        drop(wallet);

        let reloaded = Wallet::load_for_test(metadata.id.clone())
            .expect("wallet reloads from the published store");
        let published_pair = (
            reloaded.bdk.public_descriptor(KeychainKind::External).clone(),
            reloaded.bdk.public_descriptor(KeychainKind::Internal).clone(),
        );
        let healed_pair = test_keychain()
            .get_public_descriptor(&metadata.id)
            .expect("healed descriptor pair is readable")
            .expect("descriptor pair is healed");

        assert!(matches!(published_pair.0.desc_type(), DescriptorType::Pkh));
        assert_eq!(healed_pair, published_pair);

        // backup and descriptor export share this store-first path, so a stale
        // keychain mirror cannot change either payload during a recovery gap
        test_keychain()
            .save_public_descriptor(&metadata.id, original_pair.0, original_pair.1)
            .expect("stale descriptor fixture is restored");
        let backup_pair =
            crate::wallet::addressing::authoritative_public_descriptors(&target_metadata)
                .expect("authoritative backup descriptors load from the published store");
        assert_eq!(backup_pair, published_pair);

        drop(reloaded);
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);
    }

    #[test]
    fn missing_store_rejects_stale_keychain_descriptor_mirror() {
        test_keychain();
        let mut metadata = WalletMetadata::preview_new();
        metadata.address_type = WalletAddressType::Legacy;
        let stale_wallet = Wallet::preview_new_wallet();
        test_keychain()
            .save_public_descriptor(
                &metadata.id,
                stale_wallet.bdk.public_descriptor(KeychainKind::External).clone(),
                stale_wallet.bdk.public_descriptor(KeychainKind::Internal).clone(),
            )
            .expect("stale descriptor mirror is saved");

        let error = crate::wallet::addressing::authoritative_public_descriptor_mirror(&metadata)
            .expect_err("stale keychain descriptors must not be used for backup");

        assert!(error.to_string().contains("do not match published wallet metadata"));
        assert!(test_keychain().delete_public_descriptor(&metadata.id));
    }

    // built-in Tor's proxy takes connections before Tor has joined the network, and node clients
    // give up on them sooner, so the wallet said the node failed while Tor was still connecting
    #[tokio::test(flavor = "current_thread")]
    async fn a_node_failure_while_tor_connects_shows_only_if_it_fails_once_tor_is_up() {
        let tor = TorTest::start().await;
        crate::database::test_support::init_test_database();
        set_unreachable_tor_routed_esplora_node();

        // nothing listens on the proxy, so every node connection fails at once
        let proxy = closed_proxy_address();
        tor.hold_built_in_starting(proxy.clone());

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let (_addr, receiver) = spawn_test_wallet_actor(wallet);

        // the actor checks the node as it starts, which fails while Tor connects
        let while_connecting = messages_within(&receiver, Duration::from_secs(2)).await;

        // once Tor is up the wallet tries again, and that failure is real
        tor.finish_built_in_start(proxy);
        let after_connecting = wait_for_node_connection_failed(&receiver).await;

        restore_default_bitcoin_node();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert!(
            !while_connecting.iter().any(contains_node_connection_failed),
            "the node failure showed while Tor was still connecting"
        );
        assert!(after_connecting, "the node failure never showed once Tor was up");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_node_failure_while_tor_connects_shows_once_tor_fails() {
        let tor = TorTest::start().await;
        crate::database::test_support::init_test_database();
        set_unreachable_tor_routed_esplora_node();
        tor.hold_built_in_starting(closed_proxy_address());

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let (_addr, receiver) = spawn_test_wallet_actor(wallet);
        let while_connecting = messages_within(&receiver, Duration::from_secs(2)).await;

        tor.fail_built_in_start();
        let after_failing = wait_for_node_connection_failed(&receiver).await;

        restore_default_bitcoin_node();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert!(
            !while_connecting.iter().any(contains_node_connection_failed),
            "the node failure showed while Tor was still connecting"
        );
        assert!(after_failing, "the node failure never showed once Tor failed");
    }

    // Arti tries again after a failed bootstrap attempt, so the wallet kept the node failure on
    // screen and never scanned again when a later attempt connected
    #[tokio::test(flavor = "current_thread")]
    async fn a_node_failure_waits_out_a_failed_tor_bootstrap_attempt() {
        let tor = TorTest::start().await;
        crate::database::test_support::init_test_database();
        set_unreachable_tor_routed_esplora_node();

        let proxy = closed_proxy_address();
        tor.hold_built_in_starting(proxy.clone());

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let (_addr, receiver) = spawn_test_wallet_actor(wallet);
        let while_connecting = messages_within(&receiver, Duration::from_secs(2)).await;

        tor.fail_built_in_bootstrap_attempt(proxy.clone());
        let after_failed_attempt = messages_within(&receiver, Duration::from_secs(2)).await;

        // the wallet tries again once Tor is up, and that failure is real
        tor.finish_built_in_start(proxy);
        let after_connecting = wait_for_node_connection_failed(&receiver).await;

        restore_default_bitcoin_node();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert!(
            !while_connecting
                .iter()
                .chain(&after_failed_attempt)
                .any(contains_node_connection_failed),
            "the node failure showed while Tor was still retrying its bootstrap"
        );
        assert!(after_connecting, "the wallet never tried the node again once Tor was up");
    }

    // a node on the local network connects directly, so Tor connecting can't be why it failed
    #[tokio::test(flavor = "current_thread")]
    async fn a_local_node_failure_while_tor_connects_shows_at_once() {
        let tor = TorTest::start().await;
        crate::database::test_support::init_test_database();
        set_unreachable_bitcoin_esplora_node();
        tor.hold_built_in_starting(closed_proxy_address());

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let (_addr, receiver) = spawn_test_wallet_actor(wallet);
        let while_connecting = messages_within(&receiver, Duration::from_secs(5)).await;

        restore_default_bitcoin_node();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert!(
            while_connecting.iter().any(contains_node_connection_failed),
            "a local node's failure waited for Tor"
        );
    }

    async fn messages_within(
        receiver: &flume::Receiver<SingleOrMany>,
        duration: Duration,
    ) -> Vec<SingleOrMany> {
        let mut messages = Vec::new();
        let _ = async {
            while let Ok(batch) = receiver.recv_async().await {
                messages.push(batch);
            }
        }
        .with_timeout(duration)
        .await;

        messages
    }

    async fn wait_for_node_connection_failed(receiver: &flume::Receiver<SingleOrMany>) -> bool {
        async {
            while let Ok(batch) = receiver.recv_async().await {
                if contains_node_connection_failed(&batch) {
                    return true;
                }
            }

            false
        }
        .with_timeout(Duration::from_secs(20))
        .await
        .unwrap_or(false)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mnemonic_address_type_switch_surfaces_scan_start_failure() {
        let _guard = address_type_switch_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        set_unreachable_bitcoin_esplora_node();

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        test_keychain().save_wallet_key(&wallet.id, test_mnemonic()).expect("mnemonic is saved");

        let (addr, receiver) = spawn_test_wallet_actor(wallet);
        drain_reconcile_messages(&receiver);

        let _error =
            call!(addr.switch_private_wallet_to_new_address_type(WalletAddressType::Legacy))
                .await
                .expect("address type switch actor responds")
                .expect_err("address-type switch fails when scan startup fails");
        let messages = receiver.try_iter().collect::<Vec<_>>();
        let actor_metadata =
            call!(addr.in_memory_wallet_metadata()).await.expect("wallet metadata loads");

        let node_connection_failed = messages.iter().any(contains_node_connection_failed);
        let wallet_scan_started = messages.iter().any(contains_wallet_scan_started);

        restore_default_bitcoin_node();

        assert!(node_connection_failed);
        assert!(!wallet_scan_started);
        assert_eq!(actor_metadata.address_type, WalletAddressType::NativeSegwit);
        assert_eq!(
            persisted_wallet_metadata(&metadata).address_type,
            WalletAddressType::NativeSegwit
        );
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn descriptor_address_type_switch_restarts_wallet_scan() {
        let _guard = address_type_switch_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let server = set_test_bitcoin_esplora_node().await;

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let descriptors = descriptor_pair_for_address_type(WalletAddressType::Legacy);

        let (addr, receiver) = spawn_test_wallet_actor(wallet);
        drain_reconcile_messages(&receiver);

        call!(addr.switch_descriptor_to_new_address_type(descriptors, WalletAddressType::Legacy))
            .await
            .expect("address type switch actor responds")
            .expect("address type switches");

        wait_for_wallet_scan_started(&receiver).await;

        restore_default_bitcoin_node();
        server.abort();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn descriptor_address_type_switch_surfaces_scan_start_failure() {
        let _guard = address_type_switch_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        set_unreachable_bitcoin_esplora_node();

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let descriptors = descriptor_pair_for_address_type(WalletAddressType::Legacy);

        let (addr, receiver) = spawn_test_wallet_actor(wallet);
        drain_reconcile_messages(&receiver);

        let _error = call!(
            addr.switch_descriptor_to_new_address_type(descriptors, WalletAddressType::Legacy)
        )
        .await
        .expect("address type switch actor responds")
        .expect_err("address-type switch fails when scan startup fails");
        let messages = receiver.try_iter().collect::<Vec<_>>();
        let actor_metadata =
            call!(addr.in_memory_wallet_metadata()).await.expect("wallet metadata loads");

        let node_connection_failed = messages.iter().any(contains_node_connection_failed);
        let wallet_scan_started = messages.iter().any(contains_wallet_scan_started);

        restore_default_bitcoin_node();

        assert!(node_connection_failed);
        assert!(!wallet_scan_started);
        assert_eq!(actor_metadata.address_type, WalletAddressType::NativeSegwit);
        assert_eq!(
            persisted_wallet_metadata(&metadata).address_type,
            WalletAddressType::NativeSegwit
        );
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn metadata_patch_failure_leaves_actor_metadata_unchanged() {
        let _guard = address_type_switch_test_lock().lock().await;

        crate::database::test_support::init_test_database();

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let expected_metadata = wallet.metadata.clone();
        let (addr, _receiver) = spawn_test_wallet_actor(wallet);

        crate::database::Database::global()
            .wallets
            .remove_wallet_metadata(metadata.network, metadata.wallet_mode, &metadata.id)
            .expect("metadata row is removed");

        let result =
            call!(addr.set_wallet_type(WalletType::WatchOnly)).await.expect("actor responds");
        assert!(result.is_err());

        let actor_metadata =
            call!(addr.in_memory_wallet_metadata()).await.expect("wallet metadata loads");
        assert_eq!(actor_metadata, expected_metadata);

        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn address_type_switch_metadata_failure_heals_forward_on_reload() {
        let _guard = address_type_switch_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        let server = set_test_bitcoin_esplora_node().await;

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let descriptors = descriptor_pair_for_address_type(WalletAddressType::Legacy);
        let (addr, _receiver) = spawn_test_wallet_actor(wallet);

        crate::database::Database::global()
            .wallets
            .remove_wallet_metadata(metadata.network, metadata.wallet_mode, &metadata.id)
            .expect("metadata row is removed");

        let result = call!(
            addr.switch_descriptor_to_new_address_type(descriptors, WalletAddressType::Legacy)
        )
        .await
        .expect("actor responds");
        assert!(result.is_err(), "the switch surfaces the metadata commit failure");

        // the store is already switched; restoring the metadata row and reloading
        // heals the metadata forward to match the store
        crate::database::Database::global()
            .wallets
            .save_new_wallet_metadata(metadata.clone())
            .expect("metadata row is restored for reload");
        let reloaded = Wallet::load_for_test(metadata.id.clone())
            .expect("wallet reloads from the switched store");

        assert_eq!(reloaded.metadata.address_type, WalletAddressType::Legacy);
        assert_eq!(reloaded.metadata.internal.performed_full_scan_at, None);
        assert_eq!(
            persisted_wallet_metadata(&metadata).address_type,
            WalletAddressType::Legacy,
            "the healed metadata is persisted"
        );

        restore_default_bitcoin_node();
        server.abort();
        drop(reloaded);
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn interrupted_address_type_switch_heals_metadata_on_next_load() {
        let _guard = address_type_switch_test_lock().lock().await;

        crate::database::test_support::init_test_database();

        let metadata = WalletMetadata::preview_new();
        let mut wallet = persisted_preview_wallet(metadata.clone());
        let original_address = wallet.bdk.peek_address(KeychainKind::External, 0).address;
        let descriptors = descriptor_pair_for_address_type(WalletAddressType::Legacy);

        let _switch_metadata = wallet
            .switch_descriptor_to_new_address_type(descriptors, WalletAddressType::Legacy)
            .expect("address type store is replaced");
        let replacement_address = wallet.bdk.peek_address(KeychainKind::External, 0).address;
        assert_ne!(replacement_address, original_address);

        // dropping the wallet simulates a process stop before the metadata commit
        drop(wallet);

        let reloaded = Wallet::load_for_test(metadata.id.clone())
            .expect("wallet reloads from the replacement store");
        let reloaded_address = reloaded.bdk.peek_address(KeychainKind::External, 0).address;

        assert_eq!(reloaded.metadata.address_type, WalletAddressType::Legacy);
        assert_eq!(
            reloaded.metadata.discovery_state,
            crate::wallet::metadata::DiscoveryState::ChoseAdressType
        );
        assert_eq!(reloaded.metadata.internal.performed_full_scan_at, None);
        assert_eq!(reloaded.metadata.internal.address_index, None);
        assert_eq!(reloaded_address, replacement_address);
        assert_eq!(
            persisted_wallet_metadata(&metadata).address_type,
            WalletAddressType::Legacy,
            "the healed metadata is persisted for the next load"
        );

        drop(reloaded);
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn completed_address_type_switch_reloads_without_healing() {
        let _guard = address_type_switch_test_lock().lock().await;

        crate::database::test_support::init_test_database();

        let metadata = WalletMetadata::preview_new();
        let mut wallet = persisted_preview_wallet(metadata.clone());
        let old_metadata = wallet.metadata.clone();
        let descriptors = descriptor_pair_for_address_type(WalletAddressType::Legacy);

        let switch_metadata = wallet
            .switch_descriptor_to_new_address_type(descriptors, WalletAddressType::Legacy)
            .expect("address type store is replaced");
        let replacement_address = wallet.bdk.peek_address(KeychainKind::External, 0).address;

        let patch = WalletMetadataPatch::AddressType(address_type_patch(
            WalletAddressType::Legacy,
            switch_metadata.metadata,
            &old_metadata,
        ));
        let mut target_metadata = old_metadata;
        patch.apply_to(&mut target_metadata);
        crate::database::Database::global()
            .wallets
            .replace_wallet_metadata(target_metadata.clone())
            .expect("target metadata is persisted");

        drop(wallet);

        let reloaded = Wallet::load_for_test(metadata.id.clone())
            .expect("wallet reloads from the replacement store");
        let reloaded_address = reloaded.bdk.peek_address(KeychainKind::External, 0).address;

        assert_eq!(reloaded.metadata, target_metadata, "a completed switch is not healed");
        assert_eq!(reloaded_address, replacement_address);

        drop(reloaded);
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn receive_address_index_patch_updates_shared_and_persisted_metadata() {
        let _guard = address_type_switch_test_lock().lock().await;

        crate::database::test_support::init_test_database();

        let metadata = WalletMetadata::preview_new();
        let mut wallet = persisted_preview_wallet(metadata.clone());
        let _ = wallet.bdk.reveal_addresses_to(KeychainKind::External, 25).last();
        let (addr, receiver) = spawn_test_wallet_actor(wallet);
        drain_reconcile_messages(&receiver);

        call!(addr.create_new_receive_address_intent())
            .await
            .expect("receive address actor responds");

        let actor_metadata =
            call!(addr.in_memory_wallet_metadata()).await.expect("wallet metadata loads");
        let persisted_metadata = persisted_wallet_metadata(&metadata);
        assert_eq!(
            actor_metadata.internal.address_index,
            persisted_metadata.internal.address_index
        );
        assert!(actor_metadata.internal.address_index.is_some());

        let emitted_address_index_update = receiver.try_iter().any(|batch| {
            let has_update = |message: &WalletManagerReconcileMessage| {
                matches!(
                    message,
                    WalletManagerReconcileMessage::WalletMetadataChanged(metadata)
                        if metadata.internal.address_index.is_some()
                )
            };

            match batch {
                SingleOrMany::Single(message) => has_update(&message),
                SingleOrMany::Many(messages) => messages.iter().any(has_update),
            }
        });
        assert!(emitted_address_index_update);

        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);
    }

    fn latest_receive_address(
        receiver: &flume::Receiver<SingleOrMany>,
    ) -> crate::manager::wallet_manager::receive_address::ReceiveAddressState {
        let mut latest = None;
        for batch in receiver.try_iter() {
            let messages = match batch {
                SingleOrMany::Single(message) => vec![message],
                SingleOrMany::Many(messages) => messages,
            };

            for message in messages {
                if let WalletManagerReconcileMessage::ReceiveAddressUpdated(state) = message {
                    latest = Some(state);
                }
            }
        }

        latest.expect("receive address update is emitted")
    }

    #[tokio::test]
    async fn reopening_receive_shows_the_same_unused_address_until_a_new_one_is_requested() {
        use crate::manager::wallet_manager::receive_address::ReceiveAddressStatus;

        let _guard = address_type_switch_test_lock().lock().await;

        crate::database::test_support::init_test_database();
        // with no reachable node the reopen can only fall back to the cached address
        set_unreachable_bitcoin_esplora_node();

        let metadata = WalletMetadata::preview_new();
        let wallet = persisted_preview_wallet(metadata.clone());
        let (addr, receiver) = spawn_test_wallet_actor(wallet);
        drain_reconcile_messages(&receiver);

        // first receive addresses of the BIP84 test mnemonic, from the BIP84 spec
        const BIP84_FIRST_RECEIVE: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";
        const BIP84_SECOND_RECEIVE: &str = "bc1qnjg0jd8228aq7egyzacy8cys3knf9xvrerkf9g";

        call!(addr.open_receive_address_intent()).await.expect("receive opens");
        let first = latest_receive_address(&receiver);
        assert_eq!(first.status, ReceiveAddressStatus::Fresh);
        assert_eq!(first.address.info.address.to_string(), BIP84_FIRST_RECEIVE);

        call!(addr.close_receive_address(first.request_id)).await.expect("receive closes");
        call!(addr.open_receive_address_intent()).await.expect("receive reopens");
        let reopened = latest_receive_address(&receiver);
        assert_eq!(reopened.status, ReceiveAddressStatus::CachedUnused);
        assert_eq!(reopened.address.info.address.to_string(), BIP84_FIRST_RECEIVE);
        assert_ne!(reopened.request_id, first.request_id);

        call!(addr.create_new_receive_address_intent()).await.expect("new address is created");
        let created = latest_receive_address(&receiver);
        assert_eq!(created.address.info.address.to_string(), BIP84_SECOND_RECEIVE);

        // the new address is now the cached one
        call!(addr.close_receive_address(created.request_id)).await.expect("receive closes");
        call!(addr.open_receive_address_intent()).await.expect("receive reopens");
        let reopened_again = latest_receive_address(&receiver);
        assert_eq!(reopened_again.address.info.address.to_string(), BIP84_SECOND_RECEIVE);

        restore_default_bitcoin_node();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn edited_label_reaches_both_the_transaction_list_and_the_detail_screen() {
        use crate::fiat::client::{PRICES, PriceResponse};
        use crate::label_manager::LabelManager;
        use crate::transaction::Transaction;

        // PRICES is process-global, so put the previous cache back even if an assertion panics
        struct RestorePrices(Arc<Option<PriceResponse>>);

        impl Drop for RestorePrices {
            fn drop(&mut self) {
                PRICES.store(self.0.clone());
            }
        }

        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();

        // cached prices keep the list build from fetching them over the network; a current
        // fetched_at keeps price age checks from underflowing in later tests
        let _restore_prices = RestorePrices(PRICES.swap(Arc::new(Some(PriceResponse {
            time: 0,
            fetched_at: jiff::Timestamp::now().as_second() as u64,
            usd: 100_000,
            eur: 100_000,
            gbp: 100_000,
            cad: 100_000,
            chf: 100_000,
            aud: 100_000,
            jpy: 100_000,
        }))));

        let mut wallet = Wallet::preview_new_wallet();
        insert_checkpoint(
            &mut wallet.bdk,
            BlockId { height: 1, hash: BlockHash::from_byte_array([2; 32]) },
        );
        let outpoint = receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(50_000));

        // the label manager shares the actor's in-memory wallet db, which also keeps the edit
        // away from cloud backup scheduling
        let (sender, _receiver) = flume::bounded(10);
        let mut actor = new_test_wallet_actor(wallet, sender);
        actor.db =
            WalletDataDb::new_in_memory(actor.wallet.id.clone()).expect("in-memory wallet db");
        let manager = LabelManager::new_with_db(actor.db.clone());
        let tx_id = crate::transaction::TxId::from(outpoint.txid);

        let list_label = async |actor: &mut super::WalletActor| {
            let transactions = actor_value(actor.transactions().await).await;
            assert_eq!(transactions.len(), 1);

            match &transactions[0] {
                Transaction::Confirmed(tx) => tx.label(),
                Transaction::Unconfirmed(tx) => tx.label(),
            }
        };

        // the detail screen reads the label from the details inside this presentation
        let detail_details = async |actor: &mut super::WalletActor| {
            actor_value(actor.transaction_details(tx_id).await).await.details()
        };

        let unlabeled = list_label(&mut actor).await;
        let details = detail_details(&mut actor).await;
        assert_eq!(details.transaction_label(), None);

        manager
            .insert_or_update_labels_for_txn(details, "  Rent  ".to_string(), None)
            .expect("label is saved");
        assert_eq!(list_label(&mut actor).await, "Rent");
        let details = detail_details(&mut actor).await;
        assert_eq!(details.transaction_label().as_deref(), Some("Rent"));

        manager
            .insert_or_update_labels_for_txn(details, "Groceries".to_string(), None)
            .expect("label is edited");
        assert_eq!(list_label(&mut actor).await, "Groceries");
        let details = detail_details(&mut actor).await;
        assert_eq!(details.transaction_label().as_deref(), Some("Groceries"));

        // clearing the field removes the label and the list falls back to the default text
        manager
            .insert_or_update_labels_for_txn(details, "   ".to_string(), None)
            .expect("label is cleared");
        assert_eq!(list_label(&mut actor).await, unlabeled);
        assert_eq!(detail_details(&mut actor).await.transaction_label(), None);
    }

    #[test]
    fn prepare_failure_before_first_full_scan_returns_to_initial_state() {
        assert_eq!(
            super::state_after_full_scan_prepare_failed(FullScanType::Full, false),
            ActorState::Initial
        );
    }

    #[test]
    fn prepare_failure_after_completed_full_scan_records_failed_scan() {
        assert_eq!(
            super::state_after_full_scan_prepare_failed(FullScanType::Rescan(50), true),
            ActorState::FailedFullScan(FullScanType::Rescan(50))
        );
    }

    #[test]
    fn address_type_switch_resets_completed_scan_states() {
        let mut full_scan_state = ActorState::FullScanComplete(FullScanType::Full);
        reset_scan_lifecycle_state_for_address_type_switch(&mut full_scan_state);
        assert_eq!(full_scan_state, ActorState::Initial);

        let mut incremental_scan_state = ActorState::IncrementalScanComplete;
        reset_scan_lifecycle_state_for_address_type_switch(&mut incremental_scan_state);
        assert_eq!(incremental_scan_state, ActorState::Initial);
    }

    #[test]
    fn scan_events_from_previous_wallet_generation_are_rejected() {
        let started_generation = super::WalletScanGeneration::INITIAL;
        let current_generation = started_generation.next();

        assert!(should_accept_wallet_scan_generation(started_generation, started_generation));
        assert!(!should_accept_wallet_scan_generation(current_generation, started_generation));
    }

    #[test]
    fn first_full_scan_uses_immediate_progress() {
        assert_eq!(wallet_scan_progress_start(false, true), ScanProgressStart::Immediate);
        assert_eq!(wallet_scan_progress_start(false, false), ScanProgressStart::Immediate);
    }

    #[test]
    fn incomplete_scan_routes_to_full_scan_even_with_last_scan_finished() {
        assert_eq!(initial_scan_route(false), InitialScanRoute::Full);
        assert!(should_skip_recent_scan(Some(UNIX_EPOCH.elapsed().unwrap()), false));
    }

    #[test]
    fn recent_scan_skip_applies_only_after_readiness_is_complete() {
        assert_eq!(initial_scan_route(true), InitialScanRoute::Incremental);
        assert!(should_skip_recent_scan(Some(UNIX_EPOCH.elapsed().unwrap()), false));
        assert!(!should_skip_recent_scan(Some(UNIX_EPOCH.elapsed().unwrap()), true));
        assert!(!should_skip_recent_scan(None, false));
    }

    #[test]
    fn full_scan_updates_initial_metadata_for_full_range_scans() {
        assert!(full_scan_updates_initial_metadata(FullScanType::Full));
        assert!(full_scan_updates_initial_metadata(FullScanType::Rescan(150)));
        assert!(!full_scan_updates_initial_metadata(FullScanType::Rescan(20)));
    }

    #[test]
    fn spend_guard_rejects_incomplete_initial_scan() {
        assert_eq!(ledger_ready_for_spend(false), Err(super::Error::InitialScanIncomplete));
    }

    #[test]
    fn spend_guard_allows_completed_initial_scan() {
        assert_eq!(ledger_ready_for_spend(true), Ok(()));
    }

    #[test]
    fn returning_wallet_with_transactions_delays_progress() {
        assert_eq!(
            wallet_scan_progress_start(true, false),
            ScanProgressStart::Delayed(RETURNING_WALLET_SCAN_PROGRESS_DELAY)
        );
    }

    #[test]
    fn empty_returning_wallet_delays_progress_separately() {
        assert_eq!(
            wallet_scan_progress_start(true, true),
            ScanProgressStart::Delayed(EMPTY_WALLET_SCAN_PROGRESS_DELAY)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn send_gate_retries_pending_terminal_action_and_rejects_new_send() {
        // the actor opens its wallet database at the shared wallet-data root
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        let mut wallet = Wallet::preview_new_wallet();
        mark_wallet_ledger_ready(&mut wallet);

        let (sender, _receiver) = flume::bounded(10);
        let mut actor = new_test_wallet_actor(wallet, sender);
        let (db, _tmp) = new_test_wallet_data_db(actor.wallet.id.clone());

        let fallback_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![],
            output: vec![],
        };

        crate::manager::wallet_manager::payjoin::PayjoinSessionPersister::new(db.clone())
            .create_session(PayjoinSessionId::generate(), &fallback_tx, unix_now_secs())
            .unwrap();

        actor.use_test_wallet_data_db(db);

        let empty_psbt = bitcoin::Psbt::from_unsigned_tx(fallback_tx).unwrap();
        let result = actor
            .initiate_approved_payment(
                ApprovedPayment::trusted(empty_psbt),
                UnsignedPaymentMode::Standard,
            )
            .await;
        let outcome = actor_value(result).await;

        assert!(matches!(&outcome, Err(super::Error::PayjoinUnresolved)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn restored_payment_without_labels_does_not_attribute_the_network_fee() {
        check_restored_payment(100_200, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn restored_payment_with_a_share_does_not_infer_the_requested_amount() {
        check_restored_payment(39_417, Some(0));
    }

    fn check_restored_payment(debit: u64, share: Option<u64>) {
        use crate::database::wallet_data::label::accounting::LabelBackup;

        crate::database::test_support::init_test_database();
        test_keychain();
        let mut wallet = Wallet::preview_new_wallet();
        mark_wallet_ledger_ready(&mut wallet);
        insert_checkpoint(
            &mut wallet.bdk,
            BlockId { height: 1, hash: BlockHash::from_byte_array([2; 32]) },
        );

        let coin = receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(120_000));
        let external = OutPoint { txid: Txid::from_byte_array([83; 32]), vout: 0 };
        wallet.bdk.insert_txout(
            external,
            TxOut { value: Amount::from_sat(10_000), script_pubkey: ScriptBuf::new() },
        );

        let change = wallet.bdk.next_unused_address(KeychainKind::Internal).script_pubkey();
        let payment = BdkTransaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![
                TxIn { previous_output: coin, ..Default::default() },
                TxIn { previous_output: external, ..Default::default() },
            ],
            output: vec![
                TxOut { value: Amount::from_sat(120_000 - debit), script_pubkey: change },
                TxOut { value: Amount::from_sat(debit + 9_700), script_pubkey: ScriptBuf::new() },
            ],
        };

        assert_eq!(wallet.bdk.calculate_fee(&payment).unwrap(), Amount::from_sat(300));
        let txid = payment.compute_txid();
        wallet.bdk.apply_unconfirmed_txs([(payment, unix_now_secs())]);

        let (db, _tmp) = new_test_wallet_data_db(wallet.id.clone());
        if let Some(share) = share {
            let line = serde_json::json!({
                "type":"tx", "ref":txid, "protocol":"payjoin", "fee_share":share,
                "fee":300, "value":-i64::try_from(debit).unwrap()
            });

            db.labels
                .insert_missing_imported_labels(LabelBackup::parse(&line.to_string()).unwrap())
                .unwrap();
        }

        let (sender, _receiver) = flume::unbounded();
        let mut actor = new_test_wallet_actor(wallet, sender);
        actor.use_test_wallet_data_db(db);
        let details = actor.transaction_details_for_tx_id(txid.into()).unwrap();
        assert_eq!(details.amount().as_sats(), debit);
        assert_eq!(details.fee.map(|fee| fee.as_sats()), share);
        assert_eq!(details.sent_sans_fee(), None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_gate_distinguishes_credit_from_missing_original_inputs() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        crate::test_support::ensure_tokio_runtime();
        test_keychain();

        use crate::manager::wallet_manager::payjoin::test_support::persister_with_store;
        use crate::test_support::payjoin_crash::FlakyStore;

        #[derive(Clone, Copy, PartialEq)]
        enum Evidence {
            Missing,
            Swapped,
            Additional,
            WriteFailure,
        }

        for evidence in
            [Evidence::Missing, Evidence::Swapped, Evidence::Additional, Evidence::WriteFailure]
        {
            let mut wallet = Wallet::preview_new_wallet();
            mark_wallet_ledger_ready(&mut wallet);
            insert_checkpoint(
                &mut wallet.bdk,
                BlockId { height: 1, hash: BlockHash::from_byte_array([5; 32]) },
            );

            let funding = BdkTransaction {
                version: Version::TWO,
                lock_time: LockTime::ZERO,
                input: vec![TxIn {
                    previous_output: OutPoint { txid: Txid::from_byte_array([84; 32]), vout: 1 },
                    ..Default::default()
                }],
                output: vec![TxOut {
                    value: Amount::from_sat(10_000),
                    script_pubkey: wallet
                        .bdk
                        .next_unused_address(KeychainKind::External)
                        .script_pubkey(),
                }],
            };
            let coin = OutPoint { txid: funding.compute_txid(), vout: 0 };
            if evidence != Evidence::Missing {
                wallet.bdk.apply_unconfirmed_txs([(funding.clone(), unix_now_secs())]);
            }

            let change = wallet.bdk.next_unused_address(KeychainKind::Internal).script_pubkey();
            let original = BdkTransaction {
                version: Version::TWO,
                lock_time: LockTime::ZERO,
                input: vec![TxIn { previous_output: coin, ..Default::default() }],
                output: vec![
                    TxOut {
                        value: Amount::from_sat(6_000),
                        script_pubkey: ScriptBuf::new_op_return([1]),
                    },
                    TxOut { value: Amount::from_sat(3_000), script_pubkey: change },
                ],
            };

            let mut proposal = original.clone();
            proposal.input.push(TxIn {
                previous_output: bitcoin::OutPoint {
                    txid: bitcoin::Txid::from_byte_array([83; 32]),
                    vout: 0,
                },
                ..Default::default()
            });
            proposal.output[1].value = Amount::from_sat(4_500);
            if matches!(evidence, Evidence::Additional | Evidence::Swapped) {
                let other =
                    receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(10_000));
                let index = usize::from(evidence == Evidence::Additional);
                proposal.input[index].previous_output = other;
            }

            let txid = proposal.compute_txid();
            wallet.bdk.apply_unconfirmed_txs([(proposal.clone(), unix_now_secs())]);

            let (db, _tmp) = new_test_wallet_data_db(wallet.id.clone());
            let persister =
                crate::manager::wallet_manager::payjoin::PayjoinSessionPersister::new(db.clone());
            persister
                .create_session(PayjoinSessionId::generate(), &original, unix_now_secs())
                .unwrap();
            persister.set_pending_proposal(&proposal).unwrap();
            let saved = db.get_payjoin_sender_session().unwrap().unwrap();
            let (sender, _receiver) = flume::unbounded();
            let mut actor = new_test_wallet_actor(wallet, sender);
            actor.use_test_wallet_data_db(db.clone());

            if evidence == Evidence::WriteFailure {
                actor.payjoin_store = persister_with_store(FlakyStore::failing_once(db.clone()));
            }

            let outcome = actor_value(actor.check_payjoin_send_gate_for_test().await).await;
            assert_eq!(outcome, Err(super::Error::PayjoinUnresolved));
            assert_eq!(db.payjoin_amounts(txid).unwrap(), None);
            assert_eq!(db.get_payjoin_sender_session().unwrap(), Some(saved));

            match evidence {
                Evidence::Swapped | Evidence::Additional => continue,
                Evidence::Missing => {
                    actor.wallet.bdk.apply_unconfirmed_txs([(funding, unix_now_secs())])
                }
                Evidence::WriteFailure => {}
            }

            let retried = actor_value(actor.check_payjoin_send_gate_for_test().await).await;
            assert_eq!(retried, Err(super::Error::PayjoinRecorded));
            assert_eq!(
                db.payjoin_amounts(txid).unwrap(),
                Some(PayjoinAmounts {
                    requested: Amount::from_sat(6_000),
                    sender_fee: Amount::ZERO
                })
            );
            let backup: serde_json::Value =
                serde_json::from_str(&db.labels.export_jsonl().unwrap()).unwrap();
            assert_eq!(backup["ref"], txid.to_string());
            assert_eq!(backup["fee_share"], 0);
            assert_eq!(backup["value"], -5_500);

            assert!(db.get_payjoin_sender_session().unwrap().is_none());
            assert_eq!(actor_value(actor.check_payjoin_send_gate_for_test().await).await, Ok(()));

            // keep labels readable while the amounts table is unavailable
            actor.db.db = Arc::new(
                redb::Database::builder()
                    .create_with_backend(redb::backends::InMemoryBackend::new())
                    .unwrap(),
            );
            let missing_table = actor.transaction_details_for_tx_id(txid.into());
            assert!(matches!(missing_table, Err(super::Error::TransactionDetailsError(_))));

            actor.db = db;
            let details = actor.transaction_details_for_tx_id(txid.into()).unwrap();
            assert_eq!(details.sent_sans_fee().unwrap().as_sats(), 6_000);
            assert_eq!(details.fee.unwrap().as_sats(), 0);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn send_gate_clears_stale_session_when_terminal_tx_already_in_wallet() {
        check_payjoin_cleanup(PayjoinTransactionKind::Fallback).await;
        check_payjoin_cleanup(PayjoinTransactionKind::Proposal).await;
    }

    fn expected_fee(sats: u64) -> super::PayjoinFeePaid {
        super::PayjoinFeePaid {
            total: Arc::new(Amount::from_sat(sats).into()),
            fee_help: Arc::new(Amount::ZERO.into()),
        }
    }

    async fn check_payjoin_cleanup(kind: PayjoinTransactionKind) {
        // the actor opens its wallet database at the shared wallet-data root
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        crate::test_support::ensure_tokio_runtime();
        test_keychain();
        let mut wallet = Wallet::preview_new_wallet();
        mark_wallet_ledger_ready(&mut wallet);
        insert_checkpoint(
            &mut wallet.bdk,
            BlockId { height: 1, hash: BlockHash::from_byte_array([4; 32]) },
        );

        let outpoint = receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(10_000));
        let recipient = BdkAddress::from_str("bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm")
            .unwrap()
            .require_network(Network::Bitcoin)
            .unwrap();
        let terminal_tx = BdkTransaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn { previous_output: outpoint, ..Default::default() }],
            output: vec![TxOut {
                value: Amount::from_sat(9_000),
                script_pubkey: recipient.script_pubkey(),
            }],
        };
        let txid = terminal_tx.compute_txid();
        wallet.bdk.apply_unconfirmed_txs([(terminal_tx.clone(), unix_now_secs())]);
        assert!(!wallet.bdk.get_tx(txid).unwrap().chain_position.is_confirmed());

        let (sender, receiver) = flume::unbounded();
        let server = set_broadcast_esplora_node(200).await;
        let session_id = PayjoinSessionId::generate();
        let mut actor = new_test_wallet_actor(wallet, sender);
        let (db, _tmp) = new_test_wallet_data_db(actor.wallet.id.clone());

        let persister =
            crate::manager::wallet_manager::payjoin::PayjoinSessionPersister::new(db.clone());
        let original = match kind {
            PayjoinTransactionKind::Fallback => terminal_tx.clone(),
            PayjoinTransactionKind::Proposal => {
                let mut original = terminal_tx.clone();
                original.output[0].value = Amount::from_sat(8_900);
                original
            }
        };
        persister.create_session(session_id.clone(), &original, unix_now_secs()).unwrap();

        match kind {
            PayjoinTransactionKind::Fallback => persister.set_pending_fallback().unwrap(),
            PayjoinTransactionKind::Proposal => {
                persister.set_pending_proposal(&terminal_tx).unwrap()
            }
        }

        actor.use_test_wallet_data_db(db.clone());

        if kind == PayjoinTransactionKind::Proposal {
            use crate::manager::wallet_manager::payjoin::test_support::persister_with_store;
            use crate::test_support::payjoin_crash::FlakyStore;

            actor.payjoin_store = persister_with_store(FlakyStore::failing_once(db.clone()));
            let saved = db.get_payjoin_sender_session().unwrap().unwrap();
            let result = actor_value(actor.check_payjoin_send_gate_for_test().await).await;
            assert_eq!(result, Err(super::Error::PayjoinUnresolved));
            assert_eq!(db.get_payjoin_sender_session().unwrap(), Some(saved));
            assert_eq!(db.payjoin_amounts(txid).unwrap(), None);
        }

        let fresh = receive_output_in_latest_block(&mut actor.wallet.bdk, Amount::from_sat(11_000));
        let mut later = terminal_tx.clone();
        later.input = vec![TxIn { previous_output: fresh, ..Default::default() }];
        assert_ne!(fresh, outpoint);
        assert_eq!(later.output, terminal_tx.output);
        let psbt = bitcoin::Psbt::from_unsigned_tx(later).unwrap();
        let result = actor
            .initiate_approved_payment(
                ApprovedPayment::trusted(psbt),
                UnsignedPaymentMode::Standard,
            )
            .await;
        let outcome = actor_value(result).await;

        let session = actor.db.get_payjoin_sender_session().expect("db query succeeded");
        assert!(session.is_none(), "gate should have cleared the stale session record");
        if kind == PayjoinTransactionKind::Proposal {
            assert_eq!(
                db.payjoin_amounts(txid).unwrap(),
                Some(PayjoinAmounts {
                    requested: Amount::from_sat(8_900),
                    sender_fee: Amount::from_sat(1_100)
                })
            );
        } else {
            assert_eq!(db.payjoin_amounts(txid).unwrap(), None);
            let line = serde_json::json!({"type":"tx", "ref":txid, "fee_share":5});
            let imported = crate::database::wallet_data::label::accounting::LabelBackup::parse(
                &line.to_string(),
            )
            .unwrap();
            db.labels.insert_imported_labels(imported).unwrap();
            let details = actor.transaction_details_for_tx_id(txid.into()).unwrap();
            assert_eq!(details.fee.unwrap().as_sats(), 1_000);
            assert_eq!(details.sent_sans_fee().unwrap().as_sats(), 9_000);
        }
        server.server.abort();
        restore_default_bitcoin_node();
        assert_eq!(server.broadcast_requests.load(Ordering::SeqCst), 0);
        let total = if kind == PayjoinTransactionKind::Proposal { 1_100 } else { 1_000 };
        let expected = PayjoinStatus::Completed {
            session_id,
            txid: Arc::new(txid.into()),
            kind,
            fee_paid: Some(expected_fee(total)),
        };
        assert_eq!(actor.payjoin_phase.status(&actor.payjoin_store), expected);
        let statuses: Vec<_> = receiver
            .try_iter()
            .filter_map(|batch| match batch {
                SingleOrMany::Single(WalletManagerReconcileMessage::PayjoinStatusChanged(
                    status,
                )) => Some(status),
                _ => None,
            })
            .collect();
        assert_eq!(statuses, vec![expected]);
        assert_eq!(outcome, Err(super::Error::PayjoinRecorded));
    }

    #[derive(Clone, Copy)]
    enum Cleanup {
        Gate,
        Resume,
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_conflict_gate() {
        check_confirmed_spend(Cleanup::Gate).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_conflict_resume() {
        check_confirmed_spend(Cleanup::Resume).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn receiver_only_gate() {
        receiver_only(Cleanup::Gate).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn receiver_only_resume() {
        receiver_only(Cleanup::Resume).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confirmed_original_while_writes_held() {
        check_held_cleanup(None).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn late_fallback_while_writes_held() {
        check_held_cleanup(Some(PayjoinTransactionKind::Fallback)).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn late_success_while_writes_held() {
        check_held_cleanup(Some(PayjoinTransactionKind::Proposal)).await;
    }

    async fn check_held_cleanup(late: Option<PayjoinTransactionKind>) {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        let server = set_broadcast_esplora_node(200).await;
        let mut wallet = persisted_preview_wallet(WalletMetadata::preview_new());
        mark_wallet_ledger_ready(&mut wallet);
        let block = BlockId { height: 1, hash: BlockHash::from_byte_array([6; 32]) };
        insert_checkpoint(&mut wallet.bdk, block);
        let (original, proposal) = confirmed_original_and_conflicting_proposal(&mut wallet, block);
        wallet.persist().unwrap();
        let (sender, receiver) = flume::unbounded();
        let actor = new_test_wallet_actor(wallet, sender);
        let db = actor.db.clone();
        let addr = spawn_actor(actor);
        assert_eq!(call!(addr.payjoin_status()).await.unwrap(), PayjoinStatus::NoPendingRecord);
        let persister = super::PayjoinSessionPersister::new(db.clone());
        let session_id = PayjoinSessionId::generate();
        persister.create_session(session_id.clone(), &original, unix_now_secs()).unwrap();
        persister.set_pending_proposal(&proposal).unwrap();
        let (authority, preparation) =
            crate::wallet_lifecycle::test_support::begin_wallet_deletion(db.id.clone());
        call!(addr.quiesce_for_terminal_shutdown(authority)).await.unwrap();
        call!(addr.resume_after_failed_quiesce()).await.unwrap();
        let before = persister.session().unwrap().unwrap();

        match late {
            Some(PayjoinTransactionKind::Fallback) => {
                call!(addr.handle_payjoin_fallback(session_id.clone(), original.clone()))
                    .await
                    .unwrap();
            }
            Some(PayjoinTransactionKind::Proposal) => {
                let psbt = bitcoin::Psbt::from_unsigned_tx(proposal.clone()).unwrap();
                call!(addr.handle_payjoin_success(session_id.clone(), psbt, original.clone()))
                    .await
                    .unwrap();
            }
            None => {}
        }
        assert_eq!(persister.session().unwrap(), Some(before));

        let waiting = !call!(addr.payjoin_phase_is_idle_for_test()).await.unwrap();

        assert_eq!(
            call!(addr.check_payjoin_send_gate_for_test()).await.unwrap(),
            Err(super::Error::PayjoinUnresolved)
        );
        assert!(persister.session().unwrap().is_some());
        assert_eq!(
            call!(addr.payjoin_status()).await.unwrap(),
            PayjoinStatus::Settling { session_id: session_id.clone() }
        );
        let alerts = receiver
            .try_iter()
            .filter_map(|m| match m {
                SingleOrMany::Single(WalletManagerReconcileMessage::SendFlowError(alert)) => {
                    Some(alert)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(waiting && alerts.is_empty(), "waiting={waiting} alerts={alerts:?}");

        drop(preparation);
        let expected = PayjoinStatus::Completed {
            session_id,
            txid: Arc::new(original.compute_txid().into()),
            kind: PayjoinTransactionKind::Fallback,
            fee_paid: Some(expected_fee(1_000)),
        };
        let deadline = crate::test_support::LoadedHostDeadline::after(Duration::from_secs(3));
        while call!(addr.payjoin_status()).await.unwrap() != expected {
            assert!(!deadline.has_passed(), "cleanup resumes when writes are permitted");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert!(persister.session().unwrap().is_none());
        let statuses = receiver
            .try_iter()
            .filter_map(|message| match message {
                SingleOrMany::Single(WalletManagerReconcileMessage::PayjoinStatusChanged(
                    status,
                )) => Some(status),
                SingleOrMany::Single(WalletManagerReconcileMessage::SendFlowError(error)) => {
                    panic!("unexpected warning: {error:?}")
                }
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(statuses, [expected]);
        assert_eq!(server.broadcast_requests.load(Ordering::SeqCst), 0);
        server.server.abort();
        restore_default_bitcoin_node();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unreadable_committed_proposal_blocks_new_send() {
        check_unreadable_commitment(PayjoinTransactionKind::Proposal).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unreadable_committed_fallback_blocks_new_send() {
        check_unreadable_commitment(PayjoinTransactionKind::Fallback).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_unreadable_store_blocks_a_new_payment() {
        use crate::manager::wallet_manager::payjoin::test_support::persister_with_store;
        use crate::test_support::payjoin_crash::FlakyStore;

        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        let mut wallet = Wallet::preview_new_wallet();
        mark_wallet_ledger_ready(&mut wallet);
        let (sender, _receiver) = flume::unbounded();
        let mut actor = new_test_wallet_actor(wallet, sender);
        let (db, _tmp) = new_test_wallet_data_db(actor.wallet.id.clone());
        actor.use_test_wallet_data_db(db.clone());
        actor
            .payjoin_store
            .create_session(
                PayjoinSessionId::generate(),
                &test_broadcast_transaction(),
                unix_now_secs(),
            )
            .unwrap();
        let before = actor.payjoin_store.session().unwrap().unwrap();
        actor.payjoin_store = persister_with_store(FlakyStore::failing_read_once(db.clone()));
        assert_eq!(
            actor_value(actor.payjoin_status().await).await,
            PayjoinStatus::RecoveryRequired { session_id: None }
        );

        actor.payjoin_store = persister_with_store(FlakyStore::failing_read_once(db.clone()));
        let retry = actor.check_retry_gate_for_test(&before.session_id).await;
        actor.payjoin_store = persister_with_store(FlakyStore::failing_read_once(db));

        let result = actor_value(actor.check_payjoin_send_gate_for_test().await).await;
        assert_eq!(result, Err(super::Error::PayjoinUnresolved));
        assert_eq!(actor.payjoin_store.session().unwrap(), Some(before));
        assert_eq!(retry, Err(super::Error::PayjoinCurrentUnresolved));
    }

    async fn check_unreadable_commitment(kind: PayjoinTransactionKind) {
        use crate::database::wallet_data::PendingAction;

        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        let server = set_broadcast_esplora_node(200).await;
        let mut wallet = Wallet::preview_new_wallet();
        mark_wallet_ledger_ready(&mut wallet);
        let (sender, _receiver) = flume::unbounded();
        let mut actor = new_test_wallet_actor(wallet, sender);
        let (db, _tmp) = new_test_wallet_data_db(actor.wallet.id.clone());
        actor.use_test_wallet_data_db(db.clone());
        let original = test_broadcast_transaction();
        actor
            .payjoin_store
            .create_session(PayjoinSessionId::generate(), &original, unix_now_secs())
            .unwrap();
        let mut session = actor.payjoin_store.session().unwrap().unwrap();
        let damaged = vec![0xff].into();
        session.pending_action = Some(match kind {
            PayjoinTransactionKind::Proposal => {
                PendingAction::BroadcastProposal { transaction: damaged }
            }
            PayjoinTransactionKind::Fallback => {
                session.fallback_tx = damaged;
                PendingAction::BroadcastFallback
            }
        });
        db.set_payjoin_sender_session(session.clone()).unwrap();
        let addr = spawn_actor(actor);
        let outcome = call!(addr.check_payjoin_send_gate_for_test()).await.unwrap();
        assert_eq!(
            call!(addr.payjoin_status()).await.unwrap(),
            PayjoinStatus::RecoveryRequired { session_id: Some(session.session_id.clone()) }
        );
        assert_eq!(db.get_payjoin_sender_session().unwrap(), Some(session));
        assert_eq!(server.broadcast_requests.load(Ordering::SeqCst), 0);
        server.server.abort();
        restore_default_bitcoin_node();
        assert_eq!(outcome, Err(super::Error::PayjoinUnresolved));
    }

    async fn receiver_only(cleanup: Cleanup) {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        crate::test_support::ensure_tokio_runtime();
        test_keychain();
        let server = set_broadcast_esplora_node(200).await;
        let mut wallet = persisted_preview_wallet(WalletMetadata::preview_new());
        let id = wallet.id.clone();
        mark_wallet_ledger_ready(&mut wallet);
        let block = BlockId { height: 1, hash: BlockHash::from_byte_array([6; 32]) };
        insert_checkpoint(&mut wallet.bdk, block);
        let coin = receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(100_000));
        let other = bitcoin::OutPoint { txid: bitcoin::Txid::from_byte_array([83; 32]), vout: 0 };
        let original = BdkTransaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn { previous_output: coin, ..Default::default() }],
            output: vec![TxOut {
                value: Amount::from_sat(99_000),
                script_pubkey: ScriptBuf::new_op_return([1]),
            }],
        };

        let mut proposal = original.clone();
        proposal.input.push(TxIn { previous_output: other, ..Default::default() });

        let mut unrelated = original.clone();
        unrelated.input[0].previous_output = other;
        unrelated.output[0].script_pubkey = wallet
            .bdk
            .reveal_next_address(bdk_wallet::KeychainKind::External)
            .address
            .script_pubkey();

        let txid = unrelated.compute_txid();
        bdk_wallet::test_utils::insert_tx(&mut wallet.bdk, unrelated);
        bdk_wallet::test_utils::insert_anchor(
            &mut wallet.bdk,
            txid,
            ConfirmationBlockTime { block_id: block, confirmation_time: 0 },
        );

        assert!(wallet.bdk.get_tx(txid).unwrap().chain_position.is_confirmed());
        assert!(wallet.bdk.list_unspent().any(|utxo| utxo.outpoint == coin));

        let (sender, receiver) = flume::bounded(10);
        let mut actor = new_test_wallet_actor(wallet, sender);
        actor.wallet.persist().unwrap();
        let session_id = PayjoinSessionId::generate();
        actor.payjoin_store.create_session(session_id.clone(), &original, unix_now_secs()).unwrap();
        actor.payjoin_store.set_pending_proposal(&proposal).unwrap();

        match cleanup {
            Cleanup::Gate => assert_eq!(
                actor_value(actor.check_payjoin_send_gate_for_test().await).await,
                Err(super::Error::PayjoinUnresolved)
            ),
            Cleanup::Resume => actor_value(actor.resume_payjoin_session().await).await,
        }

        let warned = receiver.try_iter().any(|m| {
            matches!(
                m,
                SingleOrMany::Single(WalletManagerReconcileMessage::SendFlowError(
                    super::SendFlowErrorAlert::PayjoinUnresolved
                ))
            )
        });

        assert_eq!(warned, matches!(cleanup, Cleanup::Resume));

        let gate = actor_value(actor.check_payjoin_send_gate_for_test().await).await;
        assert_eq!(gate, Err(super::Error::PayjoinUnresolved));
        let saved =
            actor.db.get_payjoin_sender_session().unwrap().expect("the payment stays blocked");
        let terminal = super::TerminalTransaction::committed(saved.clone()).unwrap();
        assert_eq!(terminal.session_id, session_id);
        assert_eq!(terminal.tx, proposal);
        assert_eq!(
            actor.payjoin_phase.status(&actor.payjoin_store),
            PayjoinStatus::RecoveryRequired { session_id: Some(session_id.clone()) }
        );

        drop(actor);
        let wallet = Wallet::load_for_test(id.clone()).unwrap();
        let (sender, _receiver) = flume::bounded(10);
        let mut reopened = new_test_wallet_actor(wallet, sender);
        actor_value(reopened.resume_payjoin_session().await).await;

        let gate = actor_value(reopened.check_payjoin_send_gate_for_test().await).await;
        assert_eq!(gate, Err(super::Error::PayjoinUnresolved));
        assert_eq!(reopened.db.get_payjoin_sender_session().unwrap(), Some(saved));
        assert_eq!(server.broadcast_requests.load(Ordering::SeqCst), 0);

        // only the receiver knows when it will publish the signed Original
        let original_id = original.compute_txid();
        bdk_wallet::test_utils::insert_tx(&mut reopened.wallet.bdk, original);
        bdk_wallet::test_utils::insert_anchor(
            &mut reopened.wallet.bdk,
            original_id,
            ConfirmationBlockTime { block_id: block, confirmation_time: 0 },
        );

        match cleanup {
            Cleanup::Gate => {
                let result = actor_value(reopened.check_payjoin_send_gate_for_test().await).await;
                assert!(matches!(result, Err(super::Error::PayjoinRecorded)));
            }

            Cleanup::Resume => actor_value(reopened.resume_payjoin_session().await).await,
        }

        assert_eq!(
            reopened.payjoin_phase.status(&reopened.payjoin_store),
            PayjoinStatus::Completed {
                session_id,
                txid: Arc::new(original_id.into()),
                kind: PayjoinTransactionKind::Fallback,
                fee_paid: Some(expected_fee(1_000)),
            }
        );
        assert!(reopened.db.get_payjoin_sender_session().unwrap().is_none());
        assert_eq!(actor_value(reopened.check_payjoin_send_gate_for_test().await).await, Ok(()));
        assert_eq!(server.broadcast_requests.load(Ordering::SeqCst), 0);
        server.server.abort();
        restore_default_bitcoin_node();

        let persisted = Wallet::load_for_test(id).unwrap();
        assert!(persisted.bdk.get_tx(original_id).unwrap().chain_position.is_confirmed());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_cleanup_retry_without_terminal_work() {
        use crate::manager::wallet_manager::payjoin::test_support::persister_with_store;
        use crate::test_support::payjoin_crash::FlakyStore;

        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();

        for retained in [false, true] {
            let (sender, receiver) = flume::unbounded();
            let mut actor = new_test_wallet_actor(Wallet::preview_new_wallet(), sender);
            let (db, _tmp) = new_test_wallet_data_db(actor.wallet.id.clone());
            actor.use_test_wallet_data_db(db.clone());
            let id = PayjoinSessionId::generate();
            let expected = if retained {
                actor
                    .payjoin_store
                    .create_session(id.clone(), &test_broadcast_transaction(), unix_now_secs())
                    .unwrap();
                actor.payjoin_store =
                    persister_with_store(FlakyStore::failing_read_once(db.clone()));
                PayjoinStatus::RecoveryRequired { session_id: Some(id.clone()) }
            } else {
                PayjoinStatus::NoPendingRecord
            };

            actor.payjoin_phase = super::PayjoinPhase::WaitingForWrites(id.clone());
            actor_value(actor.retry_payjoin_cleanup(id.clone()).await).await;
            actor_value(actor.retry_payjoin_cleanup(id).await).await;
            let (statuses, alerts) = cleanup_messages(&receiver);
            assert_eq!(statuses, [expected]);
            assert_eq!(db.get_payjoin_sender_session().unwrap().is_some(), retained);
            let expected_alert = retained.then_some(super::SendFlowErrorAlert::PayjoinUnresolved);
            assert_eq!(alerts, expected_alert.as_slice());
        }
    }

    fn cleanup_messages(
        receiver: &flume::Receiver<SingleOrMany>,
    ) -> (Vec<PayjoinStatus>, Vec<super::SendFlowErrorAlert>) {
        let mut statuses = vec![];
        let mut alerts = vec![];
        for message in receiver.try_iter().flat_map(|batch| match batch {
            SingleOrMany::Single(message) => vec![message],
            SingleOrMany::Many(messages) => messages,
        }) {
            match message {
                WalletManagerReconcileMessage::PayjoinStatusChanged(status) => {
                    statuses.push(status)
                }
                WalletManagerReconcileMessage::SendFlowError(alert) => alerts.push(alert),
                _ => {}
            }
        }

        (statuses, alerts)
    }

    async fn check_confirmed_spend(cleanup: Cleanup) {
        use crate::manager::wallet_manager::payjoin::test_support::persister_with_store;
        use crate::test_support::payjoin_crash::FlakyStore;

        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        crate::test_support::ensure_tokio_runtime();
        test_keychain();
        let server = set_broadcast_esplora_node(200).await;

        for exact in [false, true] {
            let mut wallet = Wallet::preview_new_wallet();
            mark_wallet_ledger_ready(&mut wallet);
            let block = BlockId { height: 1, hash: BlockHash::from_byte_array([6; 32]) };
            insert_checkpoint(&mut wallet.bdk, block);

            let (mut original, proposal) =
                confirmed_original_and_conflicting_proposal(&mut wallet, block);
            if !exact {
                original.output[0].value = Amount::from_sat(98_900);
            }

            let (sender, receiver) = flume::bounded(10);
            let mut actor = new_test_wallet_actor(wallet, sender);
            let (db, _tmp) = new_test_wallet_data_db(actor.wallet.id.clone());
            let session_id = PayjoinSessionId::generate();
            actor.use_test_wallet_data_db(db.clone());
            actor
                .payjoin_store
                .create_session(session_id.clone(), &original, unix_now_secs())
                .unwrap();
            actor.payjoin_store.set_pending_proposal(&proposal).unwrap();
            actor.payjoin_store = persister_with_store(FlakyStore::failing_once(db.clone()));

            for fail in [true, false] {
                match cleanup {
                    Cleanup::Gate => {
                        let outcome =
                            actor_value(actor.check_payjoin_send_gate_for_test().await).await;
                        match (fail, exact) {
                            (true, _) => assert_eq!(outcome, Err(super::Error::PayjoinUnresolved)),
                            (false, false) => {
                                assert_eq!(outcome, Err(super::Error::PayjoinInputsSpent))
                            }
                            (false, true) => {
                                assert!(matches!(outcome, Err(super::Error::PayjoinRecorded)))
                            }
                        }
                    }
                    Cleanup::Resume => actor_value(actor.resume_payjoin_session().await).await,
                }

                let session = db.get_payjoin_sender_session().unwrap();
                assert_eq!(session.is_some(), fail);
                let expected = if exact && !fail {
                    PayjoinStatus::Completed {
                        session_id: session_id.clone(),
                        txid: Arc::new(original.compute_txid().into()),
                        kind: PayjoinTransactionKind::Fallback,
                        fee_paid: Some(expected_fee(1_000)),
                    }
                } else if fail {
                    PayjoinStatus::RecoveryRequired { session_id: Some(session_id.clone()) }
                } else {
                    PayjoinStatus::NoPendingRecord
                };

                assert_eq!(
                    actor.payjoin_phase.status(&actor.payjoin_store),
                    expected,
                    "exact={exact}, fail={fail}"
                );

                let (statuses, alerts) = cleanup_messages(&receiver);
                assert_eq!(statuses, (!fail).then_some(expected).as_slice());

                let expected = match (cleanup, fail, exact) {
                    (Cleanup::Resume, true, _) => {
                        vec![super::SendFlowErrorAlert::PayjoinUnresolved]
                    }
                    (Cleanup::Resume, false, false) => {
                        vec![super::SendFlowErrorAlert::PayjoinInputsSpent]
                    }
                    _ => vec![],
                };
                assert_eq!(alerts, expected);
            }

            assert_eq!(actor_value(actor.check_payjoin_send_gate_for_test().await).await, Ok(()));
        }

        server.server.abort();
        restore_default_bitcoin_node();
        assert_eq!(server.broadcast_requests.load(Ordering::SeqCst), 0);
    }

    /// A confirmed original paying from a wallet coin, and a proposal spending the same coin,
    /// as when the receiver broadcast the original itself and it confirmed
    fn confirmed_original_and_conflicting_proposal(
        wallet: &mut Wallet,
        block: BlockId,
    ) -> (BdkTransaction, BdkTransaction) {
        let coin = receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(100_000));
        let paid_to = ScriptBuf::new_op_return([1]);
        let spend = |value| BdkTransaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn { previous_output: coin, ..Default::default() }],
            output: vec![TxOut { value: Amount::from_sat(value), script_pubkey: paid_to.clone() }],
        };

        let original = spend(99_000);
        bdk_wallet::test_utils::insert_tx(&mut wallet.bdk, original.clone());
        bdk_wallet::test_utils::insert_anchor(
            &mut wallet.bdk,
            original.compute_txid(),
            ConfirmationBlockTime { block_id: block, confirmation_time: 0 },
        );

        (original, spend(98_500))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn send_gate_clears_a_stored_proposal_once_a_confirmed_tx_spends_its_coin() {
        // the actor opens its wallet database at the shared wallet-data root
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        crate::test_support::ensure_tokio_runtime();
        test_keychain();
        let mut wallet = Wallet::preview_new_wallet();
        mark_wallet_ledger_ready(&mut wallet);
        let block = BlockId { height: 1, hash: BlockHash::from_byte_array([6; 32]) };
        insert_checkpoint(&mut wallet.bdk, block);

        let (original, proposal) = confirmed_original_and_conflicting_proposal(&mut wallet, block);

        let (sender, _receiver) = flume::bounded(10);
        let mut actor = new_test_wallet_actor(wallet, sender);
        let (db, _tmp) = new_test_wallet_data_db(actor.wallet.id.clone());

        let persister =
            crate::manager::wallet_manager::payjoin::PayjoinSessionPersister::new(db.clone());
        let session_id = PayjoinSessionId::generate();
        persister.create_session(session_id.clone(), &original, unix_now_secs()).unwrap();
        persister.set_pending_proposal(&proposal).unwrap();

        actor.use_test_wallet_data_db(db);

        let outcome = actor_value(actor.check_payjoin_send_gate_for_test().await).await;

        let session = actor.db.get_payjoin_sender_session().expect("db query succeeded");
        assert!(session.is_none(), "gate should clear a proposal a confirmed tx conflicts with");
        assert_eq!(
            actor.payjoin_phase.status(&actor.payjoin_store),
            PayjoinStatus::Completed {
                session_id,
                txid: Arc::new(original.compute_txid().into()),
                kind: PayjoinTransactionKind::Fallback,
                fee_paid: Some(expected_fee(1_000)),
            }
        );
        assert_eq!(outcome, Err(super::Error::PayjoinRecorded));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn broadcast_payjoin_terminal_skips_rebroadcast_when_tx_already_in_wallet() {
        // the actor opens its wallet database at the shared wallet-data root
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        crate::test_support::ensure_tokio_runtime();
        test_keychain();
        let server = set_broadcast_esplora_node(200).await;
        let mut wallet = Wallet::preview_new_wallet();
        mark_wallet_ledger_ready(&mut wallet);
        insert_checkpoint(
            &mut wallet.bdk,
            BlockId { height: 1, hash: BlockHash::from_byte_array([5; 32]) },
        );

        let outpoint = receive_output_in_latest_block(&mut wallet.bdk, Amount::from_sat(10_000));
        let original = BdkTransaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn { previous_output: outpoint, ..Default::default() }],
            output: vec![TxOut {
                value: Amount::from_sat(9_000),
                script_pubkey: ScriptBuf::new_op_return([1]),
            }],
        };

        let mut terminal_tx = original.clone();
        terminal_tx.input.push(TxIn {
            previous_output: bitcoin::OutPoint {
                txid: bitcoin::Txid::from_byte_array([83; 32]),
                vout: 0,
            },
            ..Default::default()
        });
        wallet.bdk.apply_unconfirmed_txs([(terminal_tx.clone(), unix_now_secs())]);

        let (db, _tmp) = new_test_wallet_data_db(wallet.id.clone());

        let persister =
            crate::manager::wallet_manager::payjoin::PayjoinSessionPersister::new(db.clone());
        persister.create_session(PayjoinSessionId::generate(), &original, unix_now_secs()).unwrap();
        persister.set_pending_proposal(&terminal_tx).unwrap();

        let saved = db.get_payjoin_sender_session().unwrap().unwrap();
        let (sender, _receiver) = flume::unbounded();
        let mut actor = new_test_wallet_actor(wallet, sender);
        actor.use_test_wallet_data_db(db.clone());
        let store = crate::test_support::payjoin_crash::FlakyStore::failing_once(db.clone());
        let addr = spawn_actor(actor.with_payjoin_store_for_test(store));

        call!(addr.resume_payjoin_session()).await.unwrap();
        assert!(wait_for_payjoin_idle(&addr).await);
        assert_eq!(db.get_payjoin_sender_session().unwrap(), Some(saved));
        assert_eq!(db.payjoin_amounts(terminal_tx.compute_txid()).unwrap(), None);

        call!(addr.resume_payjoin_session()).await.expect("actor responds");

        let idle = wait_for_payjoin_idle(&addr).await;
        let session = db.get_payjoin_sender_session().expect("db query succeeded");
        server.server.abort();
        restore_default_bitcoin_node();

        assert!(idle);
        assert!(session.is_none(), "the wallet clears the stored transaction");
        assert_eq!(
            db.payjoin_amounts(terminal_tx.compute_txid()).unwrap(),
            Some(PayjoinAmounts {
                requested: Amount::from_sat(9_000),
                sender_fee: Amount::from_sat(1_000)
            })
        );
        assert_eq!(server.broadcast_requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resume_clears_a_stored_proposal_once_a_confirmed_tx_spends_its_coin() {
        // the actor opens its wallet database at the shared wallet-data root
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        crate::test_support::ensure_tokio_runtime();
        let mut wallet = Wallet::preview_new_wallet();
        mark_wallet_ledger_ready(&mut wallet);
        let block = BlockId { height: 1, hash: BlockHash::from_byte_array([7; 32]) };
        insert_checkpoint(&mut wallet.bdk, block);

        let (original, proposal) = confirmed_original_and_conflicting_proposal(&mut wallet, block);
        let (db, _tmp) = new_test_wallet_data_db(wallet.id.clone());

        let persister =
            crate::manager::wallet_manager::payjoin::PayjoinSessionPersister::new(db.clone());
        let session_id = PayjoinSessionId::generate();
        persister.create_session(session_id.clone(), &original, unix_now_secs()).unwrap();
        persister.set_pending_proposal(&proposal).unwrap();

        let (addr, _receiver) = spawn_test_wallet_actor(wallet);
        call!(addr.set_test_wallet_data_db(db.clone())).await.expect("actor responds");

        call!(addr.resume_payjoin_session()).await.expect("actor responds");

        // the handler clears the record itself, with no broadcast to wait for
        let session = db.get_payjoin_sender_session().expect("db query succeeded");
        assert!(session.is_none(), "recovery should drop a proposal a confirmed tx conflicts with");
        let status = call!(addr.payjoin_status()).await.expect("actor responds");
        assert_eq!(
            status,
            PayjoinStatus::Completed {
                session_id,
                txid: Arc::new(original.compute_txid().into()),
                kind: PayjoinTransactionKind::Fallback,
                fee_paid: Some(expected_fee(1_000)),
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn recovered_payjoin_signing_failure_retains_session_record() {
        // the actor opens its wallet database at the shared wallet-data root
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        test_keychain();
        let mut wallet = Wallet::preview_new_wallet();
        mark_wallet_ledger_ready(&mut wallet);

        let (sender, _receiver) = flume::bounded(10);
        let mut actor = new_test_wallet_actor(wallet, sender);
        let (db, _tmp) = new_test_wallet_data_db(actor.wallet.id.clone());

        let fallback_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![],
            output: vec![],
        };

        crate::manager::wallet_manager::payjoin::PayjoinSessionPersister::new(db.clone())
            .create_session(PayjoinSessionId::generate(), &fallback_tx, unix_now_secs())
            .unwrap();

        actor.use_test_wallet_data_db(db);

        let proposal_psbt = bitcoin::Psbt::from_unsigned_tx(bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![],
            output: vec![],
        })
        .unwrap();

        actor
            .recover_payjoin_success(PayjoinSessionId::generate(), proposal_psbt, fallback_tx)
            .await;

        let session = actor.db.get_payjoin_sender_session().expect("db query succeeded");
        assert!(session.is_some(), "session must be retained when signing fails");
        assert!(
            session.unwrap().pending_action.is_none(),
            "signing failure must not select fallback"
        );
    }
}
