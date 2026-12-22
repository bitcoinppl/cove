use std::{
    collections::HashSet,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use act_zero::*;
use act_zero_ext::into_actor_result;
use bdk_wallet::{
    AddUtxoError, KeychainKind, LocalOutput, TxOrdering, Utxo, WeightedUtxo, chain::bitcoin::Psbt,
    error::CreateTxError,
};
use bitcoin::{
    Amount, FeeRate as BdkFeeRate, OutPoint, Script, Transaction as BdkTransaction, TxIn, Txid,
    params::Params,
};
use cove_approval::check_signing_only;
use cove_bdk::coin_selection::CoveDefaultCoinSelection;
use cove_device::keychain::Keychain;
use cove_spend::max::{self, Unfunded};
use cove_tokio::task::spawn_actor;
use cove_types::{
    confirm::{AddressAndAmount, ConfirmDetails, ExtraItem, InputOutputDetails, SplitOutput},
    fees::{FeeRateOption, FeeRateOptionWithTotalFee, FeeRateOptions, FeeRateOptionsWithTotalFee},
    utxo::{UtxoList, UtxoType},
};
use cove_util::result_ext::ResultExt as _;
use payjoin::send::v2::{Sender as V2Sender, WithReplyKey};
use tap::TapFallible as _;
use tracing::{debug, error, info, warn};

use crate::{
    database::{
        Database,
        unsigned_transactions::UnsignedTransactionRecord,
        wallet_data::{
            PayjoinAmounts, PayjoinSenderSession, ProposalAccounting,
            label::accounting::{Accounting, WalletFee},
        },
    },
    label_manager::LabelManager,
    manager::wallet_manager::{
        Error, SendFlowErrorAlert, WalletManagerBuildTxError, WalletManagerError,
        WalletManagerFeesError, WalletManagerReconcileMessage,
        actor::{
            PayjoinBroadcast, PayjoinCompletion, PayjoinNegotiation, PayjoinPhase, SpendPolicy,
            WalletActor, current_wallet_unspent_outpoints_for_txid, fee_bump::ReplacedTransaction,
        },
        payjoin::{
            CreateSessionError, DamagedOriginal, PayjoinActor, PayjoinDeadline,
            PayjoinFeeContribution, PayjoinFeeHelp, PayjoinFeePaid, PayjoinIntent,
            PayjoinSessionId, PayjoinSessionPersister, PayjoinTransactionKind, TerminalTransaction,
            build_sender, unix_now_secs,
        },
    },
    node::client::NodeClient,
    router::UnsignedPaymentMode,
    transaction::{
        FeeRate, SentAndReceived, Transaction, TransactionDetails, TransactionDetailsPresentation,
        TransactionDirection, TxId,
        fee_bump::check_replacement_descendants,
        pending_send::{PendingSendContext, PendingSendStatus},
    },
    transfer_labels::{TransferBroadcast, label_transfer},
    wallet::{
        Address,
        approved_payment::{
            ApprovedPayment, PaymentApprovalFailure, SignedPayment, SignedPaymentError,
        },
    },
    wallet_lifecycle::WalletLifecycleCoordinator,
    wallet_secret::WalletSecretExt as _,
};

/// A rate-specific refusal that does not invalidate estimates for other rates
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManualFeeError {
    BelowDust,
    InsufficientFunds,
}

/// A completed estimate retains the reason a rate could not spend the selected coins
#[derive(Clone, Copy)]
enum ManualFee {
    Priced(FeeRateOption, Amount),
    Unavailable(FeeRateOption, ManualFeeError),
}

impl From<ManualFee> for FeeRateOptionWithTotalFee {
    fn from(fee: ManualFee) -> Self {
        match fee {
            ManualFee::Priced(option, total) => Self::new(option, total),
            ManualFee::Unavailable(option, _) => Self::without_total(option),
        }
    }
}

/// Each rate spends the same coins but can leave a different recipient amount
pub(crate) struct ManualFees {
    fast: ManualFee,
    medium: ManualFee,
    slow: ManualFee,
    custom: Option<ManualFee>,
}

impl ManualFees {
    pub(crate) fn unavailable(&self) -> Vec<(FeeRateOption, ManualFeeError)> {
        [self.fast, self.medium, self.slow]
            .into_iter()
            .chain(self.custom)
            .filter_map(|fee| match fee {
                ManualFee::Unavailable(rate, error) => Some((rate, error)),
                ManualFee::Priced(..) => None,
            })
            .collect()
    }
}

impl From<ManualFees> for FeeRateOptionsWithTotalFee {
    fn from(fees: ManualFees) -> Self {
        Self {
            fast: fees.fast.into(),
            medium: fees.medium.into(),
            slow: fees.slow.into(),
            custom: fees.custom.map(Into::into),
        }
    }
}

#[derive(Debug)]
pub(crate) enum BroadcastTransactionError {
    BroadcastFailed(Error),
    PostBroadcastFailed(Error),
}

impl BroadcastTransactionError {
    fn log(&self) {
        match self {
            Self::BroadcastFailed(error) => warn!("transaction broadcast failed: {error}"),
            Self::PostBroadcastFailed(error) => {
                error!("transaction broadcast bookkeeping failed: {error}")
            }
        }
    }

    fn into_error(self) -> Error {
        match self {
            Self::BroadcastFailed(error) | Self::PostBroadcastFailed(error) => error,
        }
    }
}

impl WalletActor {
    fn fee_from_insufficient_funds_needed(amount: Amount, needed: Amount) -> Result<Amount, Error> {
        needed.checked_sub(amount).ok_or_else(|| {
            WalletManagerError::FeesError(format!(
                "coin selection needed amount below send amount: needed_sats={}, amount_sats={}",
                needed.to_sat(),
                amount.to_sat()
            ))
        })
    }

    fn fee_option_with_total_fee(
        &mut self,
        option: FeeRateOption,
        amount: Amount,
        address: Address,
        spend_policy: &SpendPolicy,
    ) -> Result<FeeRateOptionWithTotalFee, Error> {
        let coin_selection = CoveDefaultCoinSelection::new(self.seed);
        let mut tx_builder = self.wallet.bdk.build_tx().coin_selection(coin_selection);

        spend_policy.apply(&mut tx_builder);
        tx_builder.ordering(TxOrdering::Untouched);
        tx_builder.add_recipient(address.script_pubkey(), amount);
        tx_builder.fee_rate(*option.fee_rate);

        let psbt = tx_builder.finish();
        let total_fee = match psbt {
            Ok(psbt) => {
                self.wallet.unreserve_tx_change_addresses(&psbt.unsigned_tx);
                psbt.fee().map_err(WalletManagerFeesError::from)?
            }
            Err(CreateTxError::CoinSelection(insufficient_funds)) => {
                Self::fee_from_insufficient_funds_needed(amount, insufficient_funds.needed)?
            }
            Err(error) => return Err(error.into()),
        };

        Ok(FeeRateOptionWithTotalFee::new(option, total_fee))
    }

    /// Build a transaction that sends every coin an automatic payment may spend
    ///
    /// It has no change output, so it reserves no change address
    #[into_actor_result]
    pub async fn build_ephemeral_drain_tx(
        &mut self,
        address: Address,
        fee: FeeRate,
    ) -> Result<Psbt, Error> {
        self.ensure_ledger_ready_for_spend()?;

        debug!("build_ephemeral_drain_tx for fee rate {}", fee.sat_per_vb());
        let script_pubkey = address.script_pubkey();
        let spend_policy = self.automatic_spend_policy()?;
        let mut tx_builder = self.wallet.bdk.build_tx();

        spend_policy.apply(&mut tx_builder);
        // the same coins always build the same transaction, so a repeated Max is the same draft
        tx_builder.ordering(TxOrdering::Untouched);
        tx_builder.drain_wallet().drain_to(script_pubkey).fee_rate(fee.into());
        let psbt = tx_builder.finish()?;
        self.wallet.unreserve_tx_change_addresses(&psbt.unsigned_tx);

        Ok(psbt)
    }

    /// Recheck the wallet before Next reuses an export after a scan or coin lock
    #[into_actor_result]
    pub(crate) async fn reopen_draft(
        &mut self,
        tx_id: TxId,
    ) -> Result<Option<ConfirmDetails>, Error> {
        self.ensure_ledger_ready_for_spend()?;
        if !self.wallet.uses_persistent_storage() {
            return Ok(None);
        }

        let saved = Database::global()
            .unsigned_transactions()
            .get_tx(&tx_id)
            .map_err_str(Error::PendingUnsignedTransactionsLoadError)?;

        let Some(record) = saved.filter(|record| record.wallet_id == self.wallet.id) else {
            return Ok(None);
        };

        let locked = self.locked_output_outpoints()?;
        let inputs = &record.confirm_details.psbt.0.unsigned_tx.input;

        if inputs.iter().any(|input| {
            locked.contains(&input.previous_output)
                || self.wallet.bdk.get_utxo(input.previous_output).is_none()
        }) {
            return Ok(None);
        }

        Ok(Some(record.confirm_details))
    }

    /// Build a transaction
    #[into_actor_result]
    pub async fn build_tx(
        &mut self,
        amount: Amount,
        address: Address,
        fee_rate: impl Into<BdkFeeRate>,
    ) -> Result<Psbt, Error> {
        self.ensure_ledger_ready_for_spend()?;

        debug!("build_tx");
        let fee_rate = fee_rate.into();
        let script_pubkey = address.script_pubkey();

        let coin_selection = CoveDefaultCoinSelection::new(self.seed);
        let spend_policy = self.automatic_spend_policy()?;
        let mut tx_builder = self.wallet.bdk.build_tx().coin_selection(coin_selection);

        spend_policy.apply(&mut tx_builder);
        tx_builder.ordering(TxOrdering::Untouched);
        tx_builder.add_recipient(script_pubkey, amount);
        tx_builder.fee_rate(fee_rate);

        let psbt = tx_builder.finish()?;
        Ok(psbt)
    }

    /// Build a transaction but don't advance the change address index
    #[into_actor_result]
    pub async fn build_ephemeral_tx(
        &mut self,
        amount: Amount,
        address: Address,
        fee: impl Into<BdkFeeRate>,
    ) -> Result<Psbt, Error> {
        self.ensure_ledger_ready_for_spend()?;

        debug!("build_ephemeral_tx");
        let psbt = self.do_build_tx(amount, address, fee).await?;
        self.wallet.unreserve_tx_change_addresses(&psbt.unsigned_tx);
        Ok(psbt)
    }

    /// Build a transaction using only the given UTXOs
    #[into_actor_result]
    pub async fn build_manual_tx(
        &mut self,
        utxos: Vec<OutPoint>,
        total_amount: Amount,
        address: Address,
        fee_rate: impl Into<BdkFeeRate>,
    ) -> Result<Psbt, Error> {
        self.ensure_ledger_ready_for_spend()?;

        // the amount can be a pasted PIN parsed as sats, so only the input count is logged
        debug!("build_manual_tx: {} utxos", utxos.len());

        let fee_rate = fee_rate.into();

        // BDK adds each outpoint once, so Max must price that same set
        let mut utxos = utxos;
        let mut seen = HashSet::with_capacity(utxos.len());
        utxos.retain(|outpoint| seen.insert(*outpoint));

        let send_amount = self.get_max_send_for_utxos(total_amount, &address, fee_rate, &utxos)?;

        let mut tx_builder = self.wallet.bdk.build_tx();
        tx_builder.add_utxos(&utxos)?;
        tx_builder.manually_selected_only();
        tx_builder.ordering(TxOrdering::Untouched);
        tx_builder.add_recipient(address.script_pubkey(), send_amount);
        tx_builder.fee_rate(fee_rate);

        let psbt = tx_builder.finish()?;
        Ok(psbt)
    }

    /// Build a manual transaction but don't advance the change address index
    #[into_actor_result]
    pub async fn build_manual_ephemeral_tx(
        &mut self,
        utxos: Vec<OutPoint>,
        amount: Amount,
        address: Address,
        fee: impl Into<BdkFeeRate>,
    ) -> Result<Psbt, Error> {
        self.ensure_ledger_ready_for_spend()?;

        debug!("build_manual_ephemeral_tx");
        let psbt = self.do_build_manual_tx(utxos, amount, address, fee).await?;
        self.wallet.unreserve_tx_change_addresses(&psbt.unsigned_tx);
        Ok(psbt)
    }

    // release reserved change addresses for a discarded unsigned transaction; the caller
    // already deleted its record, so the next load does not reserve them again
    pub async fn cancel_txn(&mut self, txn: BdkTransaction) {
        // drafts saved before reservations survived a reload can share a change address, so
        // read the remaining drafts first and keep the reservation when that read fails
        let table = Database::global().unsigned_transactions();
        let remaining = match table.get_by_wallet_id(&self.wallet.id) {
            Ok(remaining) => remaining,
            Err(error) => {
                warn!("failed to load unsigned transactions, keeping change reserved: {error}");
                return;
            }
        };

        self.wallet.unreserve_tx_change_addresses(&txn);
        self.wallet.reserve_draft_change_addresses(&remaining);
    }

    /// Delete saved unsigned transactions that the wallet graph shows can no longer be signed
    /// and broadcast, then tell the UI when any were removed
    pub(crate) fn prune_settled_unsigned_transactions(&mut self) {
        self.prune_unsigned_transactions(&HashSet::new());
    }

    /// Delete saved unsigned transactions that the just broadcast transaction settles, as well as
    /// those the wallet graph settles
    ///
    /// This includes conflicting drafts from other sends. Fee bumps created after broadcast
    /// survive until confirmation
    fn prune_unsigned_transactions_after_broadcast(&mut self, broadcast: &BdkTransaction) {
        let spends = broadcast.input.iter().map(|input| input.previous_output).collect();
        self.prune_unsigned_transactions(&spends);
    }

    fn prune_unsigned_transactions(&mut self, broadcast_spends: &HashSet<OutPoint>) {
        // in-memory wallets never persist unsigned transactions
        if !self.wallet.uses_persistent_storage() {
            return;
        }

        let table = Database::global().unsigned_transactions();
        let records = match table.get_by_wallet_id(&self.wallet.id) {
            Ok(records) => records,
            Err(error) => {
                warn!("failed to load unsigned transactions for pruning: {error}");
                return;
            }
        };

        let settled =
            settled_unsigned_transactions(&self.wallet.bdk, records.clone(), broadcast_spends);
        if settled.is_empty() {
            return;
        }

        // a record settled by its own broadcast keeps its change address used through the wallet
        // graph once the record is gone, so the graph must be durable before the delete,
        // otherwise a restart could hand that change address to a new draft. a record settled by
        // a conflicting spend never used its change address, so releasing it is correct
        if let Err(error) = self.wallet.persist() {
            warn!("failed to persist the wallet graph, keeping settled records: {error}");
            return;
        }

        let mut pruned = HashSet::new();
        for record in settled {
            match table.delete_draft(&record.wallet_id, &record.tx_id, record.draft_id) {
                Ok(Some(_)) => {}
                Ok(None) => continue,
                Err(error) => {
                    warn!("failed to prune settled unsigned transaction {}: {error}", record.tx_id);
                    continue;
                }
            }

            // release only what a deleted record held, since a kept record still owns its change
            self.wallet.unreserve_tx_change_addresses(&record.confirm_details.psbt.0.unsigned_tx);
            info!("pruned settled unsigned transaction {}", record.tx_id);
            pruned.insert(record.tx_id);
        }

        if pruned.is_empty() {
            return;
        }

        // a kept draft may share a change address with a pruned one
        let kept: Vec<_> =
            records.into_iter().filter(|record| !pruned.contains(&record.tx_id)).collect();

        self.wallet.reserve_draft_change_addresses(&kept);
        self.send(WalletManagerReconcileMessage::UnsignedTransactionsChanged);
    }

    pub async fn list_unspent(&mut self) -> ActorResult<Result<Vec<LocalOutput>, Error>> {
        if let Err(error) = self.ensure_ledger_ready_for_spend() {
            return Produces::ok(Err(error));
        }

        Produces::ok(Ok(self.wallet.bdk.list_unspent().collect()))
    }

    pub async fn split_transaction_outputs(
        &mut self,
        outputs: Vec<AddressAndAmount>,
    ) -> ActorResult<SplitOutput> {
        let external = outputs
            .iter()
            .filter(|output| !self.wallet.bdk.is_mine(output.address.script_pubkey()))
            .cloned()
            .collect();

        let internal = outputs
            .iter()
            .filter(|output| self.wallet.bdk.is_mine(output.address.script_pubkey()))
            .cloned()
            .collect();

        Produces::ok(SplitOutput { external, internal })
    }

    #[into_actor_result]
    pub async fn fee_rate_options_with_total_fee(
        &mut self,
        fee_rate_options: FeeRateOptions,
        custom: Option<FeeRateOption>,
        amount: Amount,
        address: Address,
    ) -> Result<FeeRateOptionsWithTotalFee, Error> {
        self.ensure_ledger_ready_for_spend()?;
        let spend_policy = self.automatic_spend_policy()?;

        // use the same coin selection estimate even when the custom fee exceeds the balance
        let custom = custom
            .map(|option| {
                self.fee_option_with_total_fee(option, amount, address.clone(), &spend_policy)
            })
            .transpose()?;

        let options = FeeRateOptionsWithTotalFee {
            fast: self.fee_option_with_total_fee(
                fee_rate_options.fast,
                amount,
                address.clone(),
                &spend_policy,
            )?,
            medium: self.fee_option_with_total_fee(
                fee_rate_options.medium,
                amount,
                address.clone(),
                &spend_policy,
            )?,
            slow: self.fee_option_with_total_fee(
                fee_rate_options.slow,
                amount,
                address,
                &spend_policy,
            )?,
            custom,
        };

        Ok(options)
    }

    async fn manual_fee(
        &mut self,
        utxos: &UtxoList,
        amount: Amount,
        address: &Address,
        option: FeeRateOption,
    ) -> Result<ManualFee, Error> {
        match self
            .do_build_manual_ephemeral_tx(
                utxos.outpoints(),
                amount,
                address.clone(),
                option.fee_rate,
            )
            .await
        {
            Ok(psbt) => {
                Ok(ManualFee::Priced(option, psbt.fee().map_err(WalletManagerFeesError::from)?))
            }
            Err(Error::OutputBelowDustLimit) => {
                Ok(ManualFee::Unavailable(option, ManualFeeError::BelowDust))
            }
            Err(Error::InsufficientFunds(_)) => {
                Ok(ManualFee::Unavailable(option, ManualFeeError::InsufficientFunds))
            }
            Err(error) => Err(error),
        }
    }

    #[into_actor_result]
    pub(crate) async fn fee_rate_options_with_total_fee_for_manual(
        &mut self,
        utxos: Arc<UtxoList>,
        rates: FeeRateOptions,
        custom: Option<FeeRateOption>,
        amount: Amount,
        address: Address,
    ) -> Result<ManualFees, Error> {
        self.ensure_ledger_ready_for_spend()?;

        Ok(ManualFees {
            fast: self.manual_fee(&utxos, amount, &address, rates.fast).await?,
            medium: self.manual_fee(&utxos, amount, &address, rates.medium).await?,
            slow: self.manual_fee(&utxos, amount, &address, rates.slow).await?,
            custom: match custom {
                Some(rate) => Some(self.manual_fee(&utxos, amount, &address, rate).await?),
                None => None,
            },
        })
    }

    #[into_actor_result]
    pub async fn fee_rate_options_with_total_fee_for_drain(
        &mut self,
        fee_rate_options: FeeRateOptions,
        address: Address,
    ) -> Result<FeeRateOptionsWithTotalFee, Error> {
        self.ensure_ledger_ready_for_spend()?;

        let options = fee_rate_options;

        let fast_fee_rate = options.fast.fee_rate;
        let fast_psbt: Psbt =
            self.do_build_ephemeral_drain_tx(address.clone(), fast_fee_rate).await?;

        let medium_fee_rate = options.medium.fee_rate;
        let medium_psbt: Psbt =
            self.do_build_ephemeral_drain_tx(address.clone(), medium_fee_rate).await?;

        let slow_fee_rate = options.slow.fee_rate;
        let slow_psbt: Psbt =
            self.do_build_ephemeral_drain_tx(address.clone(), slow_fee_rate).await?;

        let options_with_fee = FeeRateOptionsWithTotalFee {
            fast: FeeRateOptionWithTotalFee::new(
                options.fast,
                fast_psbt.fee().map_err(WalletManagerFeesError::from)?,
            ),
            medium: FeeRateOptionWithTotalFee::new(
                options.medium,
                medium_psbt.fee().map_err(WalletManagerFeesError::from)?,
            ),
            slow: FeeRateOptionWithTotalFee::new(
                options.slow,
                slow_psbt.fee().map_err(WalletManagerFeesError::from)?,
            ),
            custom: None,
        };

        Ok(options_with_fee)
    }

    #[into_actor_result]
    pub async fn get_confirm_details(
        &mut self,
        psbt: Psbt,
        fee_rate: BdkFeeRate,
    ) -> Result<ConfirmDetails, Error> {
        self.ensure_ledger_ready_for_spend()?;

        // coin control writes locks outside this actor, so one can land after the inputs were picked
        self.check_payment_locks(&psbt.unsigned_tx)?;

        #[inline(always)]
        fn error(s: &str) -> WalletManagerError {
            WalletManagerError::GetConfirmDetailsError(s.to_string())
        }

        #[inline(always)]
        fn err_fmt(s: &str, err: impl std::fmt::Display) -> WalletManagerError {
            WalletManagerError::GetConfirmDetailsError(format!("{s}: {err}"))
        }

        let network = self.wallet.bdk.network();
        let external_outputs = psbt
            .unsigned_tx
            .output
            .iter()
            .filter(|output| !self.wallet.bdk.is_mine(output.script_pubkey.clone()))
            .collect::<Vec<&bitcoin::TxOut>>();

        if external_outputs.len() > 1 {
            return Err(error("multiple address to send to found, not currently supported"));
        }

        // if there is an external output, use that
        // otherwise this is a consolidation txn, sending to the same wallet so use the first output
        let output = external_outputs
            .first()
            .copied()
            .or_else(|| psbt.unsigned_tx.output.first())
            .ok_or_else(|| error("no addess to send to found"))?;

        let params = Params::from(network);
        let sending_to = bitcoin::Address::from_script(&output.script_pubkey, params)
            .map_err(|err| err_fmt("unable to get address from script", err))?;

        let output_amount = output.value;

        if output_amount == Amount::ZERO {
            return Err(error("zero amount"));
        }

        let fee = psbt.fee().map_err(|err| err_fmt("unable to get fee", err))?;

        let total_spent = output_amount
            .checked_add(fee)
            .ok_or_else(|| error("fee overflow, cannot calculate spending amount"))?;

        let psbt = cove_types::psbt::Psbt::from(psbt);
        let labels_db = self.db.labels.clone();

        // label reads run per input, so failures are counted and logged once below
        let mut label_read_failures = 0_usize;
        let mut last_label_read_error = None;
        let mut record_label_error = |error: crate::database::wallet_data::label::LabelDbError| {
            label_read_failures += 1;
            last_label_read_error = Some(error);
        };

        let extras = psbt
            .utxos_iter()
            .map(|(tx_in, tx_out)| {
                let outpoint = &tx_in.previous_output;
                let utxo_type = self.wallet.bdk.get_utxo(*outpoint).map(|x| match x.keychain {
                    KeychainKind::External => UtxoType::Output,
                    KeychainKind::Internal => UtxoType::Change,
                });

                let address =
                    bitcoin::Address::from_script(&tx_out.script_pubkey, Params::from(network))
                        .ok();

                let txn_label = labels_db
                    .get_txn_label_record(outpoint.txid)
                    .unwrap_or_else(|error| {
                        record_label_error(error);
                        None
                    })
                    .map(|record| record.item.label);

                let label = txn_label.unwrap_or_else(|| {
                    let address = address?;
                    labels_db
                        .get_address_record(address.into_unchecked())
                        .unwrap_or_else(|error| {
                            record_label_error(error);
                            None
                        })
                        .and_then(|record| record.item.label)
                });

                let extra = ExtraItem::new(label, utxo_type);
                (&outpoint.txid, extra)
            })
            .collect();

        if let Some(error) = last_label_read_error {
            warn!(
                "confirm details missing labels, {label_read_failures} label reads failed, last: {error}"
            );
        }

        let more_details = InputOutputDetails::new_with_labels(&psbt, self.wallet.network, extras);
        let fee_percentage = fee.to_sat() * 100 / output_amount.to_sat();

        let details = ConfirmDetails {
            spending_amount: total_spent.into(),
            sending_amount: output_amount.into(),
            fee_total: fee.into(),
            fee_rate: fee_rate.into(),
            fee_percentage,
            sending_to: sending_to.into(),
            psbt,
            more_details,
        };

        Ok(details)
    }

    /// Sign the payment the user reviewed in `details` and send it the way `mode` asks
    pub(crate) async fn initiate_payment(
        &mut self,
        details: Arc<ConfirmDetails>,
        mode: UnsignedPaymentMode,
    ) -> ActorResult<Result<(), Error>> {
        match self.wallet.approve_payment(&details) {
            Ok(approved) => self.initiate_approved_payment(approved, mode).await,
            Err(error) => Produces::ok(Err(error.into())),
        }
    }

    /// Sign an approved payment and send it the way `mode` asks
    ///
    /// A `Standard` payment is broadcast as built. A `Payjoin` payment is offered to the receiver
    /// first, and the signed original goes out instead when the receiver doesn't answer in time
    pub(crate) async fn initiate_approved_payment(
        &mut self,
        approved: ApprovedPayment,
        mode: UnsignedPaymentMode,
    ) -> ActorResult<Result<(), Error>> {
        if let Err(error) = self.ensure_ledger_ready_for_spend() {
            return Produces::ok(Err(error));
        }

        let requested = match &mode {
            UnsignedPaymentMode::Payjoin { intent } => Some(&intent.session_id),
            UnsignedPaymentMode::StandardForPayjoin { session_id } => Some(session_id),
            UnsignedPaymentMode::Standard => None,
        };

        if let Err(error) = self.payjoin_send_gate(requested).await {
            return Produces::ok(Err(error));
        }

        if let Err(error) = self.check_payment_locks(&approved.psbt().unsigned_tx) {
            return Produces::ok(Err(error));
        }

        if let UnsignedPaymentMode::Payjoin { intent } = mode {
            let result = self
                .initiate_payjoin_payment(approved, intent)
                .await
                .map_err(|error| PayjoinScope::Current.failure(error));

            return Produces::ok(result);
        }

        let payment = match self.sign_approved_payment(&approved).await {
            Ok((_, payment)) => payment,
            Err(error) => return Produces::ok(Err(error)),
        };

        Ok(self.start_broadcast_transaction(payment))
    }

    /// A receiver input can invalidate a proposal without invalidating the signed Original
    fn confirmed_payjoin_spend(
        &self,
        session_id: PayjoinSessionId,
        kind: PayjoinTransactionKind,
    ) -> Result<PayjoinSettlement, Error> {
        let session = self.payjoin_store.session().map_err(|error| {
            warn!("failed to read payjoin commitment: {error}");
            Error::PayjoinUnresolved
        })?;

        let Some(session) = session else {
            return match kind {
                PayjoinTransactionKind::Fallback => Ok(PayjoinSettlement::InputsSpent),
                PayjoinTransactionKind::Proposal => Err(Error::PayjoinUnresolved),
            };
        };

        if session.session_id != session_id {
            return Err(Error::PayjoinUnresolved);
        }

        let original = session.original_for_settlement().ok_or(Error::PayjoinUnresolved)?;

        let txid = original.compute_txid();

        if self.wallet.bdk.get_tx(txid).is_some_and(|tx| tx.chain_position.is_confirmed()) {
            return Ok(PayjoinSettlement::Paid(PayjoinBroadcast::new(
                session_id,
                txid,
                PayjoinTransactionKind::Fallback,
            )));
        }

        if payjoin_terminal_conflicted(&self.wallet.bdk, &original) {
            return Ok(PayjoinSettlement::InputsSpent);
        }

        // the receiver can still publish the Original, so keep the committed proposal
        Err(Error::PayjoinUnresolved)
    }

    /// Keep the hold until neither candidate can still settle later
    pub(crate) fn settle_conflicting_originals(
        &mut self,
        session_id: PayjoinSessionId,
        candidates: &[BdkTransaction; 2],
    ) -> Result<(), Error> {
        let mut settlement = PayjoinSettlement::InputsSpent;
        for tx in candidates {
            let txid = tx.compute_txid();
            if self.wallet.bdk.get_tx(txid).is_some_and(|known| known.chain_position.is_confirmed())
            {
                settlement = PayjoinSettlement::Paid(PayjoinBroadcast::new(
                    session_id.clone(),
                    txid,
                    PayjoinTransactionKind::Fallback,
                ));
            } else if !payjoin_terminal_conflicted(&self.wallet.bdk, tx) {
                return Err(Error::PayjoinUnresolved);
            }
        }

        self.finish_payjoin_cleanup(settlement)
    }

    /// Only report success once both the wallet and session cleanup are durable
    fn finish_payjoin_cleanup(&mut self, settlement: PayjoinSettlement) -> Result<(), Error> {
        if let Err(error) = self.wallet.persist() {
            warn!("failed to persist wallet before payjoin cleanup: {error}");
            return Err(Error::PayjoinUnresolved);
        }

        match settlement {
            PayjoinSettlement::Paid(payment) => {
                let tx = self.wallet.bdk.get_tx(payment.txid).ok_or(Error::PayjoinUnresolved)?;
                let payment = self.save_payjoin_completion(payment, &tx.tx_node.tx)?;

                self.set_payjoin_phase(PayjoinPhase::Completed(payment));
                Ok(())
            }

            PayjoinSettlement::InputsSpent => {
                self.clear_payjoin_session()?;

                // deleting the record changes the visible status even when the gate was idle
                self.payjoin_phase = PayjoinPhase::Idle;
                self.publish_payjoin_status();
                Err(Error::PayjoinInputsSpent)
            }
        }
    }

    /// Recover a stored session before accepting a payment, including a retry of that session
    async fn payjoin_send_gate(
        &mut self,
        requested: Option<&PayjoinSessionId>,
    ) -> Result<(), Error> {
        if !self.payjoin_phase.is_idle() {
            let scope = self
                .payjoin_phase
                .session_id()
                .map_or(PayjoinScope::Earlier, |id| PayjoinScope::for_session(requested, id));

            if matches!(self.payjoin_phase, PayjoinPhase::UnsavedFallback { .. }) {
                self.resume_payjoin_session()
                    .await
                    .map_err(|_| scope.failure(Error::PayjoinUnresolved))?;
            }

            return Err(scope.failure(Error::PayjoinUnresolved));
        }

        match self.payjoin_store.session() {
            Ok(None) => {
                if let PayjoinPhase::Completed(payment) = &self.payjoin_phase
                    && requested == Some(&payment.broadcast.session_id)
                {
                    return Err(Error::PayjoinCurrentRecorded);
                }

                Ok(())
            }

            Ok(Some(session)) => {
                let scope = PayjoinScope::for_session(requested, &session.session_id);
                self.recover_gated_payment(session).map_err(|error| scope.failure(error))
            }

            Err(error) => {
                error!("failed to check for pending payjoin session: {error}");
                // an unreadable record could be the payment being submitted again
                match requested {
                    Some(_) => Err(Error::PayjoinCurrentUnresolved),
                    None => Err(Error::PayjoinUnresolved),
                }
            }
        }
    }

    fn recover_gated_payment(&mut self, session: PayjoinSenderSession) -> Result<(), Error> {
        if session.pending_action.is_none() {
            if let Some(DamagedOriginal::Conflicting(candidates)) =
                DamagedOriginal::from_record(&session)
            {
                self.settle_conflicting_originals(session.session_id, &candidates)?;
                return Err(Error::PayjoinRecorded);
            }

            send!(self.addr.resume_payjoin_session());
            return Err(Error::PayjoinUnresolved);
        }

        let terminal = TerminalTransaction::committed(session).ok_or(Error::PayjoinUnresolved)?;
        let txid = terminal.tx.compute_txid();
        let settlement = if self.wallet.bdk.get_tx(txid).is_some() {
            PayjoinSettlement::Paid(PayjoinBroadcast::new(terminal.session_id, txid, terminal.kind))
        } else if payjoin_terminal_conflicted(&self.wallet.bdk, &terminal.tx) {
            self.confirmed_payjoin_spend(terminal.session_id, terminal.kind)?
        } else {
            send!(self.addr.resume_gated_broadcast(terminal.session_id, txid));
            return Err(Error::PayjoinUnresolved);
        };

        self.finish_payjoin_cleanup(settlement)?;

        // even a different set of inputs can pay the same recipient twice
        Err(Error::PayjoinRecorded)
    }

    /// Claim only the refusal warning for the committed retry this gate actually started
    async fn resume_gated_broadcast(
        &mut self,
        session_id: PayjoinSessionId,
        txid: Txid,
    ) -> ActorResult<()> {
        if !self.payjoin_phase.is_idle() {
            return Produces::ok(());
        }

        self.resume_payjoin_session().await?;
        if let PayjoinPhase::Broadcasting(current) = &mut self.payjoin_phase
            && current.session_id == session_id
            && current.txid == txid
        {
            current.refusal_warning = super::RefusalWarning::SendGate;
        }

        Produces::ok(())
    }

    /// Start a Payjoin send, falling back to the signed original when negotiation cannot start
    ///
    /// Each fallback starts in this handler rather than from a queued message, so the phase
    /// leaves Idle before a later resume can find the session record and dispatch it again
    async fn initiate_payjoin_payment(
        &mut self,
        approved: ApprovedPayment,
        intent: PayjoinIntent,
    ) -> Result<(), Error> {
        if !self.payjoin_phase.is_idle() {
            return Err(Error::PayjoinUnresolved);
        }

        let PayjoinIntent { session_id, endpoint, fee_contribution } = intent;
        if fee_contribution.as_ref().is_some_and(|offer| !offer.approves(approved.psbt())) {
            return Err(Error::SigningError(
                "payment differs from the confirmed Payjoin offer".into(),
            ));
        }

        // the original is an ordinary payment, so only it carries the user's exact approval
        let (signed_psbt, original) = self.sign_approved_payment(&approved).await?;
        let fallback_tx = original.into_transaction();

        // persist the session before the first network request so it survives app restarts
        let created_at_secs = unix_now_secs();
        let persister = self.payjoin_store.fresh();
        match persister.create_session(session_id.clone(), &fallback_tx, created_at_secs) {
            Ok(()) => self.payjoin_store = persister.clone(),
            Err(CreateSessionError::Occupied) => return Err(Error::PayjoinUnresolved),

            Err(CreateSessionError::Read(error)) => {
                error!("failed to check for pending payjoin session: {error}");
                return Err(Error::PayjoinUnresolved);
            }

            Err(CreateSessionError::Write(error)) => {
                warn!("payjoin session could not be persisted: {error}");
                return self.try_start_payjoin_fallback_broadcast(session_id, fallback_tx);
            }
        }

        let Ok(sender) = self
            .build_payjoin_sender(
                signed_psbt,
                &fallback_tx,
                endpoint,
                fee_contribution.as_deref(),
                &persister,
            )
            .inspect_err(|error| warn!("payjoin setup failed, broadcasting fallback tx: {error}"))
        else {
            // commits the BroadcastFallback marker before posting, so the stored record and
            // this actor agree that the session ended in its fallback
            return self.try_start_payjoin_fallback_broadcast(session_id, fallback_tx);
        };

        let config = self.payjoin_config.clone();
        let deadline =
            PayjoinDeadline::for_session(Some(created_at_secs), config.session_timeout());
        let actor = PayjoinActor::new(
            self.addr.clone(),
            persister,
            config,
            session_id,
            deadline,
            sender,
            fallback_tx,
        );

        self.spawn_payjoin_actor(actor);
        Ok(())
    }

    /// Build the Payjoin sender, telling it which outputs pay back into this wallet
    fn build_payjoin_sender(
        &self,
        signed_psbt: Psbt,
        fallback_tx: &BdkTransaction,
        endpoint: String,
        fee_contribution: Option<&PayjoinFeeContribution>,
        persister: &PayjoinSessionPersister,
    ) -> eyre::Result<V2Sender<WithReplyKey>> {
        let network: bitcoin::Network = self.wallet.network.into();

        // finalizing clears output derivations, so ask the wallet's script index instead
        let wallet = &self.wallet.bdk;
        let is_mine = |script: &Script| wallet.is_mine(script.to_owned());

        build_sender(
            signed_psbt,
            fallback_tx,
            endpoint,
            fee_contribution,
            network,
            persister,
            is_mine,
        )
    }

    /// What a Payjoin payment of `details` offers the receiver under `help`, `None` when it
    /// offers nothing
    pub async fn payjoin_fee_contribution(
        &mut self,
        details: Arc<ConfirmDetails>,
        help: PayjoinFeeHelp,
    ) -> ActorResult<Option<PayjoinFeeContribution>> {
        let wallet = &self.wallet.bdk;
        let address_type = self.wallet.metadata.address_type;
        let is_mine = |script: &Script| wallet.is_mine(script.to_owned());

        Produces::ok(PayjoinFeeContribution::offer(help, &details, address_type, is_mine))
    }

    // both live broadcast and recovery need the original until the fee is durable
    fn save_payjoin_completion(
        &self,
        broadcast: PayjoinBroadcast,
        tx: &BdkTransaction,
    ) -> Result<PayjoinCompletion, Error> {
        let accounting = self.payjoin_accounting(&broadcast, tx);

        if broadcast.kind == PayjoinTransactionKind::Proposal {
            let (amounts, _) = accounting.ok_or(Error::PayjoinUnresolved)?;
            let wallet = &self.wallet.bdk;
            let (sent, received) = wallet.sent_and_received(tx);
            let value = received.to_sat() as i64 - sent.to_sat() as i64;
            let facts =
                Accounting::payjoin(wallet.calculate_fee(tx).ok(), value, amounts.sender_fee);
            let proposal = ProposalAccounting { amounts, facts };
            self.payjoin_store.save_amounts(broadcast.txid, proposal).map_err(|error| {
                warn!("failed to save payjoin proposal amounts: {error}");
                Error::PayjoinUnresolved
            })?;

            LabelManager::new_with_db(self.db.clone()).mark_cloud_backup_dirty();
        }

        self.clear_payjoin_session()?;
        let fee_paid = accounting.map(|(amounts, fee_help)| PayjoinFeePaid {
            total: Arc::new(amounts.sender_fee.into()),
            fee_help: Arc::new(fee_help.into()),
        });

        Ok(PayjoinCompletion { broadcast, fee_paid })
    }

    fn clear_payjoin_session(&self) -> Result<(), Error> {
        self.payjoin_store.delete_session().map_err(|error| {
            warn!("failed to clear payjoin session record: {error}");
            Error::PayjoinUnresolved
        })
    }

    /// What `tx`, the stored session's terminal transaction, cost this wallet in fees
    ///
    /// A proposal spends a coin of the receiver's too, so its own fee mixes both sides'
    /// shares. The wallet's share is what it spent minus the amount the original paid the
    /// receiver, and the part above the original's fee is what the receiver took
    fn payjoin_accounting(
        &self,
        broadcast: &PayjoinBroadcast,
        tx: &BdkTransaction,
    ) -> Option<(PayjoinAmounts, Amount)> {
        let record = self
            .payjoin_store
            .session()
            .inspect_err(|error| warn!("payjoin fee paid: session record unreadable: {error}"))
            .ok()
            .flatten()?;

        // a confirmed fallback is authoritative even if the saved copy was damaged
        let fallback_tx = if broadcast.kind == PayjoinTransactionKind::Fallback {
            tx.clone()
        } else {
            record.original_for_settlement()?
        };

        if record.session_id != broadcast.session_id || tx.compute_txid() != broadcast.txid {
            return None;
        }

        if broadcast.kind == PayjoinTransactionKind::Proposal {
            let terminal = TerminalTransaction::committed(record)?;
            if terminal.kind != broadcast.kind || terminal.tx.compute_txid() != broadcast.txid {
                return None;
            }
        }

        let wallet = &self.wallet.bdk;
        let mut recipients = fallback_tx
            .output
            .iter()
            .filter(|output| !wallet.is_mine(output.script_pubkey.clone()));
        let recipient = recipients.next()?;
        if recipients.next().is_some()
            || !tx.output.iter().any(|out| {
                out.script_pubkey == recipient.script_pubkey && out.value >= recipient.value
            })
        {
            return None;
        }

        // equal input totals alone cannot prove the proposal spends the original coins
        let mut original_inputs: HashSet<_> =
            fallback_tx.input.iter().map(|input| input.previous_output).collect();
        if original_inputs.is_empty() || original_inputs.len() != fallback_tx.input.len() {
            return None;
        }

        for input in &tx.input {
            let prevout = wallet.tx_graph().get_txout(input.previous_output);
            let ours = prevout.is_some_and(|out| wallet.is_mine(out.script_pubkey.clone()));
            if ours != original_inputs.remove(&input.previous_output) {
                return None;
            }
        }

        if !original_inputs.is_empty() {
            return None;
        }

        let payment = recipient.value;

        let original_fee = wallet.calculate_fee(&fallback_tx).ok()?;
        let (sent, received) = wallet.sent_and_received(tx);

        // with the original spend accounted for, extra change can cover the entire fee
        let returned = received.checked_add(payment)?;
        let total = sent.checked_sub(returned).unwrap_or(Amount::ZERO);
        let fee_help = total.checked_sub(original_fee).unwrap_or(Amount::ZERO);

        Some((PayjoinAmounts { requested: payment, sender_fee: total }, fee_help))
    }

    async fn sign_approved_payment(
        &mut self,
        approved: &ApprovedPayment,
    ) -> Result<(Psbt, SignedPayment), Error> {
        let (psbt, transaction) = self.do_sign_psbt(approved.psbt().clone()).await?;
        let payment = self.wallet.verify_signed_payment(approved, transaction)?;

        Ok((psbt, payment))
    }

    /// Sign a proposal the payjoin crate already checked against the original
    ///
    /// It adds the receiver's coin and can use the fee offer, so it is not the exact payment the
    /// user approved, but signing must not change it further
    async fn sign_payjoin_proposal(&mut self, proposal: Psbt) -> Result<BdkTransaction, Error> {
        let unsigned = proposal.unsigned_tx.clone();
        let (_, signed) = self.do_sign_psbt(proposal).await?;
        check_signing_only(&unsigned, &signed).map_err(PaymentApprovalFailure::from)?;

        Ok(signed)
    }

    async fn do_sign_psbt(&mut self, mut psbt: Psbt) -> Result<(Psbt, BdkTransaction), Error> {
        fn err(s: &str) -> Error {
            Error::SigningError(s.to_string())
        }

        let network = self.wallet.network;
        let secret = Keychain::global()
            .get_wallet_secret(&self.wallet.metadata.id)
            .tap_err(|error| error!("failed to get wallet secret: {error}"))?
            .ok_or_else(|| {
                error!("wallet secret missing, unable to sign");
                err("failed to get wallet secret")
            })?;
        let descriptors = secret.into_descriptors(network, self.wallet.metadata.address_type);

        let create_params = descriptors.into_create_params().network(network.into());

        // create a new temp wallet with the descriptors to sign
        let wallet = create_params
            .create_wallet_no_persist()
            .tap_err(|error| error!("failed to create wallet: {error}"))
            .map_err(|_| err("unable to sign"))?;

        let finalized = wallet
            .sign(&mut psbt, Default::default())
            .tap_err(|error| error!("failed to sign: {error}"))
            .map_err(|_| err("unable to sign"))?;

        if !finalized {
            warn!("signing did not finalize every input");
            return Err(err("transaction not finalized, unable to sign"));
        }

        let fallback_tx = psbt
            .clone()
            .extract_tx_fee_rate_limit()
            .tap_err(|error| error!("failed to extract transaction: {error}"))
            .map_err(|_| err("failed to extract transaction"))?;

        Ok((psbt, fallback_tx))
    }

    pub(crate) async fn broadcast_transaction(
        &mut self,
        details: Arc<ConfirmDetails>,
        transaction: BdkTransaction,
    ) -> ActorResult<Result<(), Error>> {
        let payment = self
            .wallet
            .approve_payment(&details)
            .map_err(SignedPaymentError::from)
            .and_then(|approved| self.wallet.verify_signed_payment(&approved, transaction));

        match payment {
            Ok(payment) => self.broadcast_signed_payment(payment).await,
            Err(error) => Produces::ok(Err(error.into())),
        }
    }

    pub(crate) async fn broadcast_signed_payment(
        &mut self,
        payment: SignedPayment,
    ) -> ActorResult<Result<(), Error>> {
        if let Err(error) = self.ensure_ledger_ready_for_spend() {
            return Produces::ok(Err(error));
        }

        if let Err(error) = self.check_payment_locks(payment.transaction()) {
            return Produces::ok(Err(error));
        }

        Ok(self.start_broadcast_transaction(payment))
    }

    /// Recheck new spends before showing them for approval, and at admission before signing or
    /// dispatch of an external signature
    fn check_payment_locks(&self, transaction: &BdkTransaction) -> Result<(), Error> {
        let locked =
            self.db.labels.locked_output_outpoints().map_err_str(Error::OutputLabelsError)?;

        let selected = transaction
            .input
            .iter()
            .map(|input| input.previous_output)
            .filter(|coin| locked.contains(coin))
            .collect::<Vec<_>>();
        if !selected.is_empty()
            && !self
                .verified_bump_inputs(transaction)
                .is_some_and(|original| selected.iter().all(|input| original.contains(input)))
        {
            return Err(Error::LockedOutputsSelected);
        }

        Ok(())
    }

    fn start_broadcast_transaction(
        &mut self,
        payment: SignedPayment,
    ) -> Produces<Result<(), Error>> {
        let transaction = payment.into_transaction();
        if let Err(blocker) = check_replacement_descendants(&self.wallet.bdk, &transaction) {
            return Produces::Value(Err(Error::BroadcastError(blocker.user_message())));
        }

        let connection = self.deferred_node_connection();
        let (reply, receiver) = futures::channel::oneshot::channel();

        self.addr.send_fut_with(|addr| async move {
            let result = broadcast_transaction_with_connection(addr, connection, transaction)
                .await
                .inspect_err(BroadcastTransactionError::log)
                .map_err(BroadcastTransactionError::into_error);
            let _ = reply.send(Produces::Value(result));
        });

        Produces::Deferred(receiver)
    }

    async fn node_client_for_broadcast(&mut self) -> ActorResult<Result<NodeClient, Error>> {
        Produces::ok(self.node_client().cloned().map_err(|_| {
            Error::BroadcastError(
                "failed to broadcast transaction, could not get node client, try again".to_string(),
            )
        }))
    }

    async fn apply_broadcast_transaction(
        &mut self,
        transaction: BdkTransaction,
    ) -> ActorResult<Result<(), Error>> {
        Produces::ok(self.insert_broadcast_transaction(transaction).await)
    }

    #[into_actor_result]
    pub(crate) async fn finalize_psbt(
        &mut self,
        details: Arc<ConfirmDetails>,
        psbt: Psbt,
    ) -> Result<bitcoin::Transaction, Error> {
        self.ensure_ledger_ready_for_spend()?;

        let approved = self.wallet.approve_payment(&details)?;
        let payment = self.wallet.finalize_signed_payment(&approved, psbt)?;

        Ok(payment.into_transaction())
    }

    /// Insert a broadcast transaction into the local wallet and update the UI
    async fn insert_broadcast_transaction(
        &mut self,
        transaction: BdkTransaction,
    ) -> Result<(), Error> {
        use WalletManagerReconcileMessage as Msg;

        let now =
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_else(|e| {
                warn!("System clock skew detected: {e}");
                0
            });

        let txid = transaction.compute_txid();

        // a replacement must be seen after the transactions it replaces, since the wallet keeps
        // whichever of two double spends it saw last
        let replaced = self.transactions_replaced_by(&transaction);
        let seen_at = ReplacedTransaction::seen_at(&replaced, now);

        let broadcast = match self.previous_version_of_payment(&replaced, &transaction) {
            Some(previous) => TransferBroadcast::FeeBump { previous },
            None => TransferBroadcast::NewPayment,
        };

        self.label_transfer_in_background(transaction.clone(), broadcast);

        self.persist_broadcast(&transaction, seen_at)?;

        // send updated balance to UI
        let balance = self.wallet.balance();
        self.send(Msg::WalletBalanceChanged(balance.into()));

        // send updated transactions to UI
        let transactions = self.do_transactions().await;
        self.send(Msg::UpdatedTransactions(transactions));

        // keep the unsigned record until the wallet state is durable, the next scan prunes it
        self.prune_unsigned_transactions_after_broadcast(&transaction);

        for previous in replaced {
            self.remove_watcher_for_txn(previous.txid).await;
        }

        send!(self.addr.start_transaction_watcher(txid));
        Ok(())
    }

    /// Keep accepted payments for retry if their wallet update could not be committed
    pub(crate) fn persist_broadcast(
        &mut self,
        tx: &BdkTransaction,
        seen_at: u64,
    ) -> Result<(), Error> {
        let mut update = bdk_wallet::Update::default();
        update.tx_update.txs.push(Arc::new(tx.clone()));
        update.tx_update.seen_ats.insert((tx.compute_txid(), seen_at));
        self.pending_broadcasts.push_back(update);
        self.flush_broadcasts().map_err_str(Error::BroadcastError)
    }

    /// Labels a send to another of the user's wallets on both sides
    ///
    /// The ownership lookup reads every wallet store on this network, so it runs on a blocking
    /// thread and only the refresh of this wallet's transaction list comes back to the actor
    fn label_transfer_in_background(
        &self,
        transaction: BdkTransaction,
        broadcast: TransferBroadcast,
    ) {
        let sender = self.wallet.metadata.clone();

        self.addr.send_fut_with(|addr| async move {
            let txid = transaction.compute_txid();
            let labeled = cove_tokio::task::spawn_blocking(move || {
                label_transfer(&sender, &transaction, broadcast)
            })
            .await;

            match labeled {
                Ok(true) => send!(addr.transaction_labels_changed(txid)),
                Ok(false) => {}
                Err(error) => warn!("transfer labelling stopped txid={txid}: {error}"),
            }
        });
    }

    /// Whether terminal work owns the session and excludes late replies
    fn payjoin_terminal_work_in_progress(&self, txid: Txid) -> bool {
        if matches!(self.payjoin_phase, PayjoinPhase::WaitingForWrites(_)) {
            return true;
        }

        let (PayjoinPhase::Broadcasting(current)
        | PayjoinPhase::Quiesced { broadcast: current, .. }) = &self.payjoin_phase
        else {
            return false;
        };

        if current.txid == txid {
            debug!("payjoin terminal tx {txid} is already broadcasting, skipping duplicate");
        } else {
            // a session commits one terminal tx, so a second one means a dispatch bug
            error!("payjoin terminal tx {txid} dispatched while {} is broadcasting", current.txid);
        }

        true
    }

    pub(crate) fn start_payjoin_terminal_broadcast(
        &mut self,
        session_id: PayjoinSessionId,
        tx: BdkTransaction,
        kind: PayjoinTransactionKind,
    ) {
        if let Err(error) = self.try_start_payjoin_terminal_broadcast(session_id, tx, kind) {
            self.report_payjoin_start_failure(error);
        }
    }

    fn report_payjoin_start_failure(&self, error: Error) {
        let alert = match error {
            Error::PayjoinSessionError(_) => SendFlowErrorAlert::RecoveryStateNotSaved,
            Error::PayjoinInputsSpent => SendFlowErrorAlert::PayjoinInputsSpent,
            _ => SendFlowErrorAlert::PayjoinUnresolved,
        };

        self.send(WalletManagerReconcileMessage::SendFlowError(alert));
    }

    fn try_start_payjoin_terminal_broadcast(
        &mut self,
        session_id: PayjoinSessionId,
        tx: BdkTransaction,
        kind: PayjoinTransactionKind,
    ) -> Result<(), Error> {
        let txid = tx.compute_txid();
        if self.payjoin_terminal_work_in_progress(txid) {
            return Ok(());
        }

        // the receiver may have confirmed the original before recovery of its proposal
        if payjoin_terminal_conflicted(&self.wallet.bdk, &tx) {
            let id = self.wallet.id.clone();
            let coordinator = WalletLifecycleCoordinator::global();
            let Ok(_operation) = coordinator.begin_persistence_operation(id.clone()) else {
                self.set_payjoin_phase(PayjoinPhase::WaitingForWrites(session_id.clone()));
                self.addr.send_fut_with(|addr| async move {
                    coordinator.wait_for_wallet_writes(&id).await;
                    send!(addr.retry_payjoin_cleanup(session_id));
                });
                return Ok(());
            };

            let result = self
                .confirmed_payjoin_spend(session_id, kind)
                .and_then(|settlement| self.finish_payjoin_cleanup(settlement));

            if let Err(error) = &result {
                warn!("failed to settle replaced payjoin transaction {txid}: {error}");
                self.set_payjoin_phase(PayjoinPhase::Idle);
            }

            return result;
        }

        // dropping a negotiating child is safe, it has closed before handing over its result
        self.set_payjoin_phase(PayjoinPhase::Broadcasting(PayjoinBroadcast::new(
            session_id, txid, kind,
        )));

        let addr = self.addr.clone();
        if self.wallet.bdk.get_tx(txid).is_some() {
            send!(addr.finish_payjoin_broadcast(txid, Ok(tx)));
            return Ok(());
        }

        let request = super::payjoin_broadcast::start(
            self.wallet.id.clone(),
            self.wallet.network,
            tx.clone(),
        );
        addr.send_fut_with(|addr| async move {
            let result = request.await.map(|()| tx);
            send!(addr.finish_payjoin_broadcast(txid, result));
        });

        Ok(())
    }

    pub(crate) fn start_payjoin_fallback_broadcast(
        &mut self,
        session_id: PayjoinSessionId,
        tx: BdkTransaction,
    ) {
        if let Err(error) = self.try_start_payjoin_fallback_broadcast(session_id, tx) {
            self.report_payjoin_start_failure(error);
            self.set_payjoin_phase(PayjoinPhase::Idle);
        }
    }

    // the initiating call owns a synchronous rejection. Only background work needs reconciliation
    fn try_start_payjoin_fallback_broadcast(
        &mut self,
        session_id: PayjoinSessionId,
        tx: BdkTransaction,
    ) -> Result<(), Error> {
        if self.payjoin_terminal_work_in_progress(tx.compute_txid()) {
            return Ok(());
        }

        let intent = self.payjoin_store.session().and_then(|session| {
            if session.is_some() {
                self.payjoin_store.set_pending_fallback()?;
            }

            Ok(())
        });

        if let Err(error) = intent {
            error!("failed to secure fallback intent before broadcast: {error}");
            return Err(Error::PayjoinSessionError(error.to_string()));
        }

        self.try_start_payjoin_terminal_broadcast(session_id, tx, PayjoinTransactionKind::Fallback)
    }

    /// Broadcast the exact committed Payjoin transaction
    pub(crate) async fn broadcast_payjoin_terminal_for_shutdown(
        &mut self,
        tx: BdkTransaction,
    ) -> Result<(), Error> {
        super::payjoin_broadcast::start(self.wallet.id.clone(), self.wallet.network, tx.clone())
            .await?;

        // the actor is shutting down, so nothing refreshes and the labels are read when the
        // wallets next load. A wallet being deleted refuses the label's persistence operation
        let sender = self.wallet.metadata.clone();
        drop(cove_tokio::task::spawn_blocking(move || {
            label_transfer(&sender, &tx, TransferBroadcast::NewPayment)
        }));

        Ok(())
    }

    fn start_payjoin_proposal_broadcast(
        &mut self,
        session_id: PayjoinSessionId,
        proposal_tx: BdkTransaction,
    ) {
        if self.payjoin_terminal_work_in_progress(proposal_tx.compute_txid()) {
            return;
        }

        if let Err(error) = self.payjoin_store.set_pending_proposal(&proposal_tx) {
            error!("failed to persist proposal broadcast intent, aborting: {error}");
            self.send(WalletManagerReconcileMessage::SendFlowError(
                SendFlowErrorAlert::RecoveryStateNotSaved,
            ));
            self.set_payjoin_phase(PayjoinPhase::Idle);
            return;
        }

        let kind = PayjoinTransactionKind::Proposal;
        self.start_payjoin_terminal_broadcast(session_id, proposal_tx, kind);
    }

    /// Hold the node result during deletion so a cancelled deletion can resume without another POST
    pub(crate) async fn finish_payjoin_broadcast(
        &mut self,
        txid: Txid,
        result: Result<BdkTransaction, Error>,
    ) -> ActorResult<()> {
        match &mut self.payjoin_phase {
            PayjoinPhase::Quiesced { broadcast: current, completed } if current.txid == txid => {
                *completed = Some(Box::new(result));
                return Produces::ok(());
            }

            PayjoinPhase::Broadcasting(current) if current.txid == txid => {}
            _ => return Produces::ok(()),
        }

        let result = match result {
            Ok(tx) => {
                let saved = {
                    let id = self.wallet.id.clone();
                    let coordinator = WalletLifecycleCoordinator::global();

                    // resume runs before the coordinator releases deletion. A later attempt
                    // must acquire its own permit in case another deletion has started
                    let Ok(_operation) = coordinator.begin_persistence_operation(id) else {
                        self.defer_payjoin_result(tx);
                        return Produces::ok(());
                    };

                    self.persist_payjoin_broadcast(tx)
                };

                match saved {
                    Ok(saved) => {
                        self.notify_payjoin_broadcast(txid, saved).await;
                        Ok(())
                    }

                    Err(error) => Err(BroadcastTransactionError::PostBroadcastFailed(error)),
                }
            }

            Err(error) => Err(BroadcastTransactionError::BroadcastFailed(error)),
        };

        self.handle_payjoin_terminal_broadcast_result(txid, result).await
    }

    fn defer_payjoin_result(&self, tx: BdkTransaction) {
        let id = self.wallet.id.clone();
        let txid = tx.compute_txid();
        self.addr.send_fut_with(|addr| async move {
            WalletLifecycleCoordinator::global().wait_for_wallet_writes(&id).await;
            send!(addr.finish_payjoin_broadcast(txid, Ok(tx)));
        });
    }

    fn persist_payjoin_broadcast(&mut self, tx: BdkTransaction) -> Result<SavedPayjoin, Error> {
        let now =
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_else(|e| {
                warn!("System clock skew detected: {e}");
                0
            });

        self.label_transfer_in_background(tx.clone(), TransferBroadcast::NewPayment);

        let replaced = self.transactions_replaced_by(&tx);
        let seen_at = ReplacedTransaction::seen_at(&replaced, now);

        // keep the recovery marker until locks and the wallet graph are durable
        self.persist_broadcast(&tx, seen_at).map_err_str(Error::PayjoinSessionError)?;

        let PayjoinPhase::Broadcasting(payment) = &self.payjoin_phase else {
            return Err(Error::PayjoinUnresolved);
        };

        match self.save_payjoin_completion(payment.clone(), &tx) {
            Ok(completion) => Ok(SavedPayjoin::Completed(completion)),
            Err(_) => Ok(SavedPayjoin::CleanupPending),
        }
    }

    async fn notify_payjoin_broadcast(&mut self, txid: Txid, saved: SavedPayjoin) {
        use WalletManagerReconcileMessage as Msg;

        let balance = self.wallet.balance();
        self.send(Msg::WalletBalanceChanged(balance.into()));

        let transactions = self.do_transactions().await;
        self.send(Msg::UpdatedTransactions(transactions));

        send!(self.addr.start_transaction_watcher(txid));

        match saved {
            SavedPayjoin::Completed(payment) => {
                self.set_payjoin_phase(PayjoinPhase::Completed(payment))
            }
            SavedPayjoin::CleanupPending => {
                self.send(Msg::SendFlowError(SendFlowErrorAlert::BroadcastNeedsRestart));
            }
        }
    }

    async fn handle_payjoin_terminal_broadcast_result(
        &mut self,
        txid: Txid,
        result: Result<(), BroadcastTransactionError>,
    ) -> ActorResult<()> {
        match result {
            Ok(()) => {}

            Err(BroadcastTransactionError::BroadcastFailed(error)) => {
                error!("payjoin broadcast failed: {error}");
                if let PayjoinPhase::Broadcasting(current) = &self.payjoin_phase
                    && current.txid == txid
                    && current.refusal_warning == super::RefusalWarning::Wallet
                {
                    self.send(WalletManagerReconcileMessage::SendFlowError(
                        SendFlowErrorAlert::PayjoinUnresolved,
                    ));
                }
            }

            Err(BroadcastTransactionError::PostBroadcastFailed(error)) => {
                error!("payjoin broadcast bookkeeping failed: {error}");
                self.send(WalletManagerReconcileMessage::SendFlowError(
                    SendFlowErrorAlert::BroadcastNeedsRestart,
                ));
            }
        }

        match &self.payjoin_phase {
            // a successful broadcast completed the session when it cleared the record
            PayjoinPhase::Completed(completed) if completed.broadcast.txid == txid => {}

            PayjoinPhase::Broadcasting(current) if current.txid == txid => {
                self.set_payjoin_phase(PayjoinPhase::Idle);
            }

            phase => warn!("payjoin broadcast result for {txid} arrived in phase {phase:?}"),
        }

        Produces::ok(())
    }

    pub async fn handle_payjoin_success(
        &mut self,
        session_id: PayjoinSessionId,
        proposal_psbt: Psbt,
        fallback_tx: BdkTransaction,
    ) -> ActorResult<()> {
        if self.payjoin_terminal_work_in_progress(proposal_psbt.unsigned_tx.compute_txid()) {
            return Produces::ok(());
        }

        let Ok(proposal_tx) =
            self.sign_payjoin_proposal(proposal_psbt).await.inspect_err(|error| {
                error!("failed to sign payjoin proposal, falling back to original tx: {error:?}")
            })
        else {
            self.start_payjoin_fallback_broadcast(session_id, fallback_tx);
            return Produces::ok(());
        };

        self.start_payjoin_proposal_broadcast(session_id, proposal_tx);
        Produces::ok(())
    }

    /// Handles a recovered session that closed with a receiver proposal but no stored tx.
    /// On signing failure the session record is retained — the receiver's proposal was valid
    /// and the user should retry after resolving the signing issue.
    /// If the proposal intent cannot be persisted, `fallback_tx` is broadcast instead —
    /// no terminal marker was written so falling back is safe at that point.
    pub(crate) async fn recover_payjoin_success(
        &mut self,
        session_id: PayjoinSessionId,
        proposal_psbt: Psbt,
        fallback_tx: BdkTransaction,
    ) {
        let proposal_tx = match self.sign_payjoin_proposal(proposal_psbt).await {
            Ok(tx) => tx,
            Err(error) => {
                error!("failed to sign recovered payjoin proposal, pausing for retry: {error:?}");
                // the receiver accepted a valid proposal; do not fall back — retain the record
                // so the user can retry after resolving the signing failure
                self.send(WalletManagerReconcileMessage::WalletError(Error::PayjoinSessionError(
                    "could not sign the recovered payjoin proposal; unlock the wallet and restart"
                        .to_string(),
                )));
                self.set_payjoin_phase(PayjoinPhase::Idle);
                return;
            }
        };

        if let Err(error) = self.payjoin_store.set_pending_proposal(&proposal_tx) {
            error!("failed to persist recovered proposal intent, falling back: {error}");
            // no terminal marker was written yet; safe to fall back to the original tx
            self.start_payjoin_fallback_broadcast(session_id, fallback_tx);
            return;
        }

        let kind = PayjoinTransactionKind::Proposal;
        self.start_payjoin_terminal_broadcast(session_id, proposal_tx, kind);
    }

    pub async fn handle_payjoin_fallback(
        &mut self,
        session_id: PayjoinSessionId,
        fallback_tx: BdkTransaction,
    ) -> ActorResult<()> {
        self.start_payjoin_fallback_broadcast(session_id, fallback_tx);
        Produces::ok(())
    }

    pub(crate) fn spawn_payjoin_actor(&mut self, actor: PayjoinActor) {
        let session_id = actor.session_id().clone();
        let deadline = actor.deadline();
        let actor = spawn_actor(actor);

        self.set_payjoin_phase(PayjoinPhase::Negotiating(PayjoinNegotiation {
            session_id,
            deadline,
            actor,
            shutdown: None,
        }));
    }

    fn get_max_send_for_utxos(
        &mut self,
        total_amount: Amount,
        address: &Address,
        fee_rate: BdkFeeRate,
        utxos: &[OutPoint],
    ) -> Result<Amount, Error> {
        self.reject_locked_outpoints(utxos)?;

        let (utxo_total_amount, fee_estimate) = {
            let mut utxo_total_amount = Amount::ZERO;
            let mut total_fee_amount = Amount::ZERO;

            let weighted_utxos = self.get_weighted_utxos(utxos)?;

            for weighted_utxo in weighted_utxos {
                let weight = TxIn::default()
                    .segwit_weight()
                    .checked_add(weighted_utxo.satisfaction_weight)
                    .expect("`Weight` addition should not cause an integer overflow");

                utxo_total_amount += weighted_utxo.utxo.txout().value;
                total_fee_amount += fee_rate * weight;
            }

            (utxo_total_amount, total_fee_amount)
        };

        if total_amount > utxo_total_amount {
            return Err(Error::InsufficientFunds(format!(
                "custom amount {total_amount} is greater than the total amount available, total available: {utxo_total_amount}, fees: {fee_estimate}",
            )));
        }

        let fee = {
            let mut estimate = max::after_fee(utxo_total_amount.to_sat(), fee_estimate.to_sat())
                .map(Amount::from_sat)
                .ok_or_else(|| {
                    Error::InsufficientFunds(format!(
                        "no enough funds to cover the fees, total available: {total_amount}, fees: {fee_estimate}",
                    ))
                })?;

            let recipient_dust_limit = address.script_pubkey().minimal_non_dust();
            let fee_psbt = loop {
                if estimate < recipient_dust_limit {
                    return Err(Error::OutputBelowDustLimit);
                }

                let mut tx_builder = self.wallet.bdk.build_tx();
                tx_builder.add_utxos(utxos)?;
                tx_builder.manually_selected_only();
                tx_builder.ordering(TxOrdering::Untouched);
                tx_builder.add_recipient(address.script_pubkey(), estimate);
                tx_builder.fee_rate(fee_rate);

                let unfunded = match tx_builder.finish() {
                    Ok(psbt) => break psbt,
                    Err(CreateTxError::CoinSelection(result)) => Unfunded {
                        needed: result.needed.to_sat(),
                        available: result.available.to_sat(),
                    },
                    Err(err) => return Err(err.into()),
                };

                estimate = max::lower_estimate(estimate.to_sat(), unfunded)
                    .map(Amount::from_sat)
                    .ok_or_else(|| {
                        Error::InsufficientFunds(format!(
                            "not enough funds to cover the fee shortfall, total available: {utxo_total_amount}, estimate: {estimate}, shortfall: {unfunded:?}",
                        ))
                    })?;
            };

            self.wallet.unreserve_tx_change_addresses(&fee_psbt.unsigned_tx);
            fee_psbt.fee().map_err(WalletManagerBuildTxError::from)?
        };

        let max_send_amount = max::after_fee(utxo_total_amount.to_sat(), fee.to_sat()).ok_or_else(|| {
            Error::InsufficientFunds(format!(
                "no enough funds to cover the fees, total available: {total_amount}, fees: {fee}",
            ))
        })?;

        debug!("getting_max::send_amount: {max_send_amount}");
        Ok(Amount::from_sat(max::recipient_amount(total_amount.to_sat(), max_send_amount)))
    }

    fn get_weighted_utxos(
        &self,
        outpoints: &[bitcoin::OutPoint],
    ) -> Result<Vec<WeightedUtxo>, AddUtxoError> {
        outpoints
            .iter()
            .map(|outpoint| {
                self.wallet.bdk.get_utxo(*outpoint).ok_or(AddUtxoError::UnknownUtxo(*outpoint)).map(
                    |output| WeightedUtxo {
                        satisfaction_weight: self
                            .wallet
                            .bdk
                            .public_descriptor(output.keychain)
                            .max_weight_to_satisfy()
                            .unwrap(),
                        utxo: Utxo::Local(output),
                    },
                )
            })
            .collect()
    }

    pub(crate) fn current_wallet_unspent_outpoints_for_txid(&self, txid: Txid) -> Vec<OutPoint> {
        current_wallet_unspent_outpoints_for_txid(self.wallet.bdk.list_unspent(), txid)
    }

    pub(crate) fn transaction_for_tx_id(&self, tx_id: Txid) -> Result<Option<Transaction>, Error> {
        let Some(tx) = self.wallet.bdk.get_tx(tx_id) else {
            return Ok(None);
        };

        let sent_and_received: SentAndReceived =
            self.wallet.bdk.sent_and_received(&tx.tx_node.tx).into();

        let labels = self
            .db
            .labels
            .all_labels_for_txn(tx.tx_node.txid)
            .map_err_str(Error::TransactionDetailsError)?
            .into();

        let context = PendingSendContext::current(self.fee_bump_wallet());
        let pending_send = self.pending_send_status(&context, &tx, sent_and_received.direction);

        Ok(Some(Transaction::new_with_labels(
            sent_and_received,
            tx,
            labels,
            &context,
            pending_send,
        )))
    }

    /// The status of `tx` when it is a pending payment this wallet sent
    fn pending_send_status(
        &self,
        context: &PendingSendContext,
        tx: &bdk_wallet::WalletTx<'_>,
        direction: TransactionDirection,
    ) -> Option<PendingSendStatus> {
        let bdk = &self.wallet.bdk;
        context.status(bdk, tx, direction, |txid| bdk.get_tx(txid).is_some())
    }

    pub(crate) fn transaction_details_for_tx_id(
        &self,
        tx_id: TxId,
    ) -> Result<TransactionDetails, Error> {
        let tx = self
            .wallet
            .bdk
            .get_tx(tx_id.0)
            .ok_or(Error::TransactionDetailsError("transaction not found".to_string()))?;

        let labels = self
            .db
            .labels
            .all_labels_for_txn(tx.tx_node.txid)
            .map_err_str(Error::TransactionDetailsError)?;
        let payjoin_amounts =
            self.db.payjoin_amounts(tx.tx_node.txid).map_err_str(Error::TransactionDetailsError)?;

        let fee = match payjoin_amounts {
            Some(amounts) => WalletFee::Verified(amounts),
            // a label cannot change a fee paid entirely by this wallet
            None if tx.tx_node.tx.input.iter().all(|input| {
                self.wallet
                    .bdk
                    .tx_graph()
                    .get_txout(input.previous_output)
                    .is_some_and(|output| self.wallet.bdk.is_mine(output.script_pubkey.clone()))
            }) =>
            {
                WalletFee::Network
            }
            None => self
                .db
                .labels
                .wallet_fee(tx.tx_node.txid)
                .map_err_str(Error::TransactionDetailsError)?,
        };

        TransactionDetails::try_new(&self.wallet.bdk, tx, labels.into(), fee)
            .map_err_str(Error::TransactionDetailsError)
    }

    pub(crate) fn transaction_details_presentation_for_tx_id(
        &mut self,
        tx_id: TxId,
    ) -> Result<TransactionDetailsPresentation, Error> {
        let details = self.transaction_details_for_tx_id(tx_id)?;
        let current_height = self.current_confirmation_height();

        let context = PendingSendContext::current(self.fee_bump_wallet());
        let pending_send = self.wallet.bdk.get_tx(tx_id.0).and_then(|tx| {
            self.pending_send_status(&context, &tx, details.sent_and_received.direction)
        });

        Ok(TransactionDetailsPresentation::new(details, current_height, pending_send))
    }

    fn current_confirmation_height(&mut self) -> u32 {
        self.last_height_fetched()
            .map(|(_, block_height)| block_height as u32)
            .unwrap_or_else(|| self.wallet.bdk.local_chain().tip().height())
    }
}

/// A gate can recover the confirmation being submitted or block it on a different payment
#[derive(Clone, Copy)]
enum PayjoinScope {
    Current,
    Earlier,
}

impl PayjoinScope {
    fn for_session(requested: Option<&PayjoinSessionId>, session_id: &PayjoinSessionId) -> Self {
        if requested == Some(session_id) { Self::Current } else { Self::Earlier }
    }

    fn failure(self, error: Error) -> Error {
        match (self, error) {
            (Self::Current, Error::PayjoinUnresolved) => Error::PayjoinCurrentUnresolved,
            (Self::Current, Error::PayjoinInputsSpent) => Error::PayjoinCurrentInputsSpent,
            (Self::Current, Error::PayjoinRecorded) => Error::PayjoinCurrentRecorded,
            (_, error) => error,
        }
    }
}

/// The wallet has saved the transaction and can refresh its balance in either case
enum SavedPayjoin {
    Completed(PayjoinCompletion),
    CleanupPending,
}

enum PayjoinSettlement {
    Paid(PayjoinBroadcast),
    InputsSpent,
}

/// Whether another confirmed wallet transaction spends one of the terminal transaction's
/// inputs, so it can never confirm
///
/// BIP 77 lets the receiver broadcast the signed original itself, so when a stored proposal's
/// broadcast fails and the original confirms, the proposal can only fail again, and retrying
/// it would block every later send
fn payjoin_terminal_conflicted(wallet: &bdk_wallet::Wallet, terminal: &BdkTransaction) -> bool {
    let txid = terminal.compute_txid();
    let inputs: HashSet<OutPoint> =
        terminal.input.iter().map(|input| input.previous_output).collect();

    wallet.transactions().any(|tx| {
        tx.chain_position.is_confirmed()
            && tx.tx_node.txid != txid
            && tx.tx_node.tx.input.iter().any(|input| inputs.contains(&input.previous_output))
    })
}

/// Pick the unsigned transaction records that are settled by the wallet's canonical transactions
///
/// A record is settled when the wallet already holds the same transaction, when a confirmed
/// transaction spends one of its inputs, or when the transaction just broadcast does, whose inputs
/// are `broadcast_spends`. Transactions are matched by unsigned txid because signing legacy and
/// nested segwit inputs changes the regular txid. Other unconfirmed conflicts are kept so a
/// deliberate replacement of a pending transaction is not deleted before it is signed
fn settled_unsigned_transactions(
    wallet: &bdk_wallet::Wallet,
    records: Vec<UnsignedTransactionRecord>,
    broadcast_spends: &HashSet<OutPoint>,
) -> Vec<UnsignedTransactionRecord> {
    if records.is_empty() {
        return records;
    }

    let mut wallet_tx_ids = HashSet::new();
    let mut settling_spends = broadcast_spends.clone();
    for tx in wallet.transactions() {
        wallet_tx_ids.insert(TxId::for_unsigned(&tx.tx_node.tx));

        if tx.chain_position.is_confirmed() {
            settling_spends.extend(tx.tx_node.tx.input.iter().map(|input| input.previous_output));
        }
    }

    records
        .into_iter()
        .filter(|record| {
            wallet_tx_ids.contains(&record.tx_id)
                || record
                    .confirm_details
                    .psbt
                    .0
                    .unsigned_tx
                    .input
                    .iter()
                    .any(|input| settling_spends.contains(&input.previous_output))
        })
        .collect()
}

async fn broadcast_transaction_with_connection(
    addr: WeakAddr<WalletActor>,
    connection: Produces<Result<(), Error>>,
    transaction: BdkTransaction,
) -> Result<(), BroadcastTransactionError> {
    broadcast_to_node_with_connection(addr.clone(), connection, &transaction).await?;

    call!(addr.apply_broadcast_transaction(transaction))
        .await
        .map_err(|_| BroadcastTransactionError::PostBroadcastFailed(Error::ActorNotFound))?
        .map_err(BroadcastTransactionError::PostBroadcastFailed)?;

    Ok(())
}

async fn broadcast_to_node_with_connection(
    addr: WeakAddr<WalletActor>,
    connection: Produces<Result<(), Error>>,
    transaction: &BdkTransaction,
) -> Result<(), BroadcastTransactionError> {
    connection
        .await
        .map_err(|_| BroadcastTransactionError::BroadcastFailed(Error::ActorNotFound))?
        .map_err(|error| {
            BroadcastTransactionError::BroadcastFailed(Error::BroadcastError(error.to_string()))
        })?;

    let node_client = call!(addr.node_client_for_broadcast())
        .await
        .map_err(|_| BroadcastTransactionError::BroadcastFailed(Error::ActorNotFound))?
        .map_err(BroadcastTransactionError::BroadcastFailed)?;

    node_client.broadcast_transaction(transaction.clone()).await.map_err(|error| {
        BroadcastTransactionError::BroadcastFailed(Error::BroadcastError(format!(
            "failed to broadcast transaction, try again: {error}"
        )))
    })?;

    Ok(())
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;

    use act_zero::{ActorResult, AddrLike as _, Produces};
    use bdk_wallet::chain::bitcoin::Psbt;

    use crate::{
        database::wallet_data::PayjoinSenderSession,
        manager::wallet_manager::{
            Error,
            actor::{PayjoinPhase, WalletActor},
            payjoin::{self, PayjoinSessionId, PayjoinSessionStore, unix_now_secs},
        },
    };

    impl WalletActor {
        /// Revealed change indexes unavailable for the next build
        pub(crate) async fn reserved_change_for_test(&self) -> ActorResult<Vec<u32>> {
            use bdk_wallet::KeychainKind;

            let wallet = &self.wallet.bdk;
            let keychain = KeychainKind::Internal;
            let mut unused = wallet.list_unused_addresses(keychain).peekable();
            let reserved = (0..wallet.next_derivation_index(keychain))
                .filter(|index| unused.next_if(|address| address.index == *index).is_none())
                .collect();

            Produces::ok(reserved)
        }

        pub(crate) async fn saved_polling_for_test(&self) -> ActorResult<bool> {
            Produces::ok(payjoin::test_support::session_is_polling(&self.payjoin_store))
        }

        /// Simulates an exit after the post is durable, without triggering shutdown's fallback
        pub(crate) async fn interrupt_polling_for_test(&mut self) -> ActorResult<bool> {
            if !payjoin::test_support::session_is_polling(&self.payjoin_store) {
                return Produces::ok(false);
            }

            let PayjoinPhase::Negotiating(negotiation) = std::mem::take(&mut self.payjoin_phase)
            else {
                panic!("a Payjoin negotiation is running");
            };

            let stopped = negotiation.actor.termination();
            drop(negotiation);
            stopped.await;

            Produces::ok(true)
        }

        /// Sign `psbt` and build its Payjoin sender, returning the signed PSBT it was built from
        pub(crate) async fn build_payjoin_sender_for_test(
            &mut self,
            psbt: Psbt,
            endpoint: String,
        ) -> Result<Psbt, String> {
            let (signed_psbt, fallback_tx) =
                self.do_sign_psbt(psbt).await.map_err(|error| error.to_string())?;

            let persister = self.payjoin_store.clone();
            persister
                .create_session(PayjoinSessionId::generate(), &fallback_tx, unix_now_secs())
                .map_err(|error| error.to_string())?;

            self.build_payjoin_sender(
                signed_psbt.clone(),
                &fallback_tx,
                endpoint,
                None,
                &persister,
            )
            .map_err(|error| error.to_string())?;

            Ok(signed_psbt)
        }

        /// The persisted Payjoin sender session record, if one exists
        pub(crate) async fn payjoin_session_for_test(
            &mut self,
        ) -> ActorResult<Option<PayjoinSenderSession>> {
            Produces::ok(self.payjoin_store.session().expect("payjoin session reads"))
        }

        pub(crate) async fn check_retry_gate_for_test(
            &mut self,
            id: &PayjoinSessionId,
        ) -> Result<(), Error> {
            self.payjoin_send_gate(Some(id)).await
        }

        /// Runs the send gate a new payment passes first, without building a payment
        pub(crate) async fn check_payjoin_send_gate_for_test(
            &mut self,
        ) -> ActorResult<Result<(), Error>> {
            Produces::ok(self.payjoin_send_gate(None).await)
        }

        /// Keeps this wallet's Payjoin session record in `store` instead of the wallet's
        /// database, set before the actor starts so its startup resume reads it too
        pub(crate) fn with_payjoin_store_for_test(
            mut self,
            store: Arc<dyn PayjoinSessionStore>,
        ) -> Self {
            self.payjoin_store = payjoin::test_support::persister_with_store(store);
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, sync::Arc};

    use bdk_wallet::{
        SignOptions,
        chain::{BlockId, ConfirmationBlockTime},
        test_utils::{
            ReceiveTo, get_funded_wallet_single, get_test_pkh, insert_anchor, insert_checkpoint,
            insert_tx, receive_output,
        },
    };
    use bitcoin::{
        Address, Amount, BlockHash, Network, Psbt as BdkPsbt, Transaction as BdkTransaction,
        hashes::Hash as _,
    };
    use cove_types::{WalletId, confirm::confirm_details_preview_new, psbt::Psbt};
    use parking_lot::RwLock;
    use std::str::FromStr as _;

    use act_zero::{Produces, WeakAddr};

    use super::{
        BroadcastTransactionError, PayjoinPhase, TxId, Txid, WalletActor, WalletManagerError,
        broadcast_to_node_with_connection, settled_unsigned_transactions,
    };
    use crate::{
        database::{
            unsigned_transactions::UnsignedTransactionRecord,
            wallet_data::{WalletDataDb, wallet_data_artifact_paths},
        },
        manager::{
            deferred_sender::{MessageSender, SingleOrMany},
            wallet_manager::{
                SendFlowErrorAlert, WalletManagerReconcileMessage, WalletScanStatus, WalletSnapshot,
            },
        },
        wallet::{Wallet, metadata::WalletMetadata},
    };

    #[test]
    fn preview_transaction_lookup_uses_in_memory_labels() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::test_support::ensure_tokio_runtime();
        crate::database::test_support::init_test_database();
        crate::test_support::init_test_keychain();
        let metadata = WalletMetadata::preview_new();
        let wallet_data_paths = wallet_data_artifact_paths(&metadata.id);
        let mut wallet = Wallet::preview_new_wallet_with_metadata(metadata);
        let outpoint =
            receive_output(&mut wallet.bdk, Amount::from_sat(50_000), ReceiveTo::Mempool(1));
        let wallet_snapshot = Arc::new(RwLock::new(WalletSnapshot::from_wallet(&wallet)));
        let scan_status = Arc::new(RwLock::new(WalletScanStatus::Idle));
        let wallet_data_db =
            WalletDataDb::new_in_memory(wallet.id.clone()).expect("in-memory label database opens");
        let (reconciler, _) = flume::bounded(1);
        let actor = WalletActor::new_with_db(
            wallet,
            MessageSender::new(reconciler),
            scan_status,
            wallet_snapshot,
            wallet_data_db,
        );

        assert!(actor.transaction_for_tx_id(outpoint.txid).unwrap().is_some());
        assert!(wallet_data_paths.iter().all(|path| !path.exists()));
    }

    #[test]
    fn insufficient_funds_needed_amount_derives_fee() {
        let fee = WalletActor::fee_from_insufficient_funds_needed(
            Amount::from_sat(5_000),
            Amount::from_sat(5_156),
        )
        .expect("fee is derived");

        assert_eq!(fee, Amount::from_sat(156));
    }

    #[test]
    fn insufficient_funds_needed_below_amount_returns_error() {
        let error = WalletActor::fee_from_insufficient_funds_needed(
            Amount::from_sat(5_000),
            Amount::from_sat(4_999),
        )
        .expect_err("invalid needed amount is rejected");

        assert!(matches!(
            error,
            WalletManagerError::FeesError(message)
                if message.contains("needed amount below send amount")
        ));
    }

    fn build_legacy_psbt(wallet: &mut bdk_wallet::Wallet, amount: u64) -> BdkPsbt {
        let address = Address::from_str("bcrt1q3qtze4ys45tgdvguj66zrk4fu6hq3a3v9pfly5")
            .unwrap()
            .require_network(Network::Regtest)
            .unwrap();

        let mut builder = wallet.build_tx();
        builder.add_recipient(address.script_pubkey(), Amount::from_sat(amount));
        builder.fee_absolute(Amount::from_sat(1_000));
        builder.finish().unwrap()
    }

    #[allow(deprecated)] // SignOptions usage required by bdk_wallet API, no replacement yet
    fn sign_and_extract(wallet: &bdk_wallet::Wallet, psbt: &BdkPsbt) -> BdkTransaction {
        let mut psbt = psbt.clone();
        assert!(wallet.sign(&mut psbt, SignOptions::default()).unwrap());
        psbt.extract_tx().unwrap()
    }

    fn unsigned_record(psbt: &BdkPsbt) -> UnsignedTransactionRecord {
        let psbt = Psbt(psbt.clone());
        let confirm_details = cove_types::confirm::ConfirmDetails {
            psbt: psbt.clone(),
            ..confirm_details_preview_new()
        };

        UnsignedTransactionRecord {
            draft_id: None,
            wallet_id: WalletId::preview_new_random(),
            tx_id: psbt.tx_id(),
            confirm_details,
            created_at: 0,
            fee_bump: None,
        }
    }

    #[test]
    fn signed_legacy_broadcast_settles_its_unsigned_record() {
        let (mut wallet, _) = get_funded_wallet_single(get_test_pkh());
        let psbt = build_legacy_psbt(&mut wallet, 10_000);
        let record = unsigned_record(&psbt);
        let signed = sign_and_extract(&wallet, &psbt);

        // signing fills the legacy scriptSig, so the broadcast txid differs from the record key
        assert_ne!(signed.compute_txid(), psbt.unsigned_tx.compute_txid());
        assert!(
            settled_unsigned_transactions(&wallet, vec![record.clone()], &HashSet::new())
                .is_empty()
        );

        insert_tx(&mut wallet, signed);

        assert_eq!(
            settled_unsigned_transactions(&wallet, vec![record.clone()], &HashSet::new()),
            vec![record]
        );
    }

    #[test]
    fn only_confirmed_conflicts_settle_an_unsigned_record() {
        let (mut wallet, _) = get_funded_wallet_single(get_test_pkh());
        let record = unsigned_record(&build_legacy_psbt(&mut wallet, 10_000));
        let conflict_psbt = build_legacy_psbt(&mut wallet, 20_000);
        let conflict = sign_and_extract(&wallet, &conflict_psbt);
        let conflict_txid = conflict.compute_txid();

        insert_tx(&mut wallet, conflict);

        assert!(
            settled_unsigned_transactions(&wallet, vec![record.clone()], &HashSet::new())
                .is_empty()
        );

        let height = wallet.latest_checkpoint().height() + 1;
        let block_id = BlockId { height, hash: BlockHash::hash(b"conflict block") };
        insert_checkpoint(&mut wallet, block_id);
        insert_anchor(
            &mut wallet,
            conflict_txid,
            ConfirmationBlockTime { block_id, confirmation_time: 1 },
        );

        assert_eq!(
            settled_unsigned_transactions(&wallet, vec![record.clone()], &HashSet::new()),
            vec![record]
        );
    }

    #[test]
    fn a_broadcast_settles_other_drafts_of_its_coins() {
        let (mut wallet, _) = get_funded_wallet_single(get_test_pkh());
        let earlier_build = unsigned_record(&build_legacy_psbt(&mut wallet, 10_000));
        let broadcast_psbt = build_legacy_psbt(&mut wallet, 11_000);
        let broadcast = sign_and_extract(&wallet, &broadcast_psbt);
        let spends = broadcast.input.iter().map(|input| input.previous_output).collect();

        // a rebuilt send, so the earlier draft is not the broadcast one but spends its coins
        assert_ne!(earlier_build.tx_id, TxId::for_unsigned(&broadcast));
        insert_tx(&mut wallet, broadcast);

        // unconfirmed, the broadcast settles the earlier build only when it is the one just sent
        assert!(
            settled_unsigned_transactions(&wallet, vec![earlier_build.clone()], &HashSet::new())
                .is_empty()
        );
        assert_eq!(
            settled_unsigned_transactions(&wallet, vec![earlier_build.clone()], &spends),
            vec![earlier_build]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_distinguishes_uncertain_broadcast_from_failed_bookkeeping() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::test_support::ensure_tokio_runtime();
        crate::database::test_support::init_test_database();
        crate::test_support::init_test_keychain();

        let wallet = Wallet::preview_new_wallet_with_metadata(WalletMetadata::preview_new());
        let snapshot = Arc::new(RwLock::new(WalletSnapshot::from_wallet(&wallet)));
        let db = WalletDataDb::new_in_memory(wallet.id.clone()).unwrap();
        let (sender, receiver) = flume::unbounded();
        let mut actor = WalletActor::new_with_db(
            wallet,
            MessageSender::new(sender),
            Arc::new(RwLock::new(WalletScanStatus::Idle)),
            snapshot,
            db,
        );

        for (failure, expected) in [
            (
                BroadcastTransactionError::BroadcastFailed(WalletManagerError::ActorNotFound),
                SendFlowErrorAlert::PayjoinUnresolved,
            ),
            (
                BroadcastTransactionError::PostBroadcastFailed(WalletManagerError::ActorNotFound),
                SendFlowErrorAlert::BroadcastNeedsRestart,
            ),
        ] {
            let txid = Txid::from_byte_array([1; 32]);
            actor.payjoin_phase = PayjoinPhase::Broadcasting(super::PayjoinBroadcast::new(
                super::PayjoinSessionId::generate(),
                txid,
                super::PayjoinTransactionKind::Fallback,
            ));
            actor.handle_payjoin_terminal_broadcast_result(txid, Err(failure)).await.unwrap();

            assert!(actor.payjoin_phase.is_idle());

            let SingleOrMany::Single(WalletManagerReconcileMessage::SendFlowError(alert)) =
                receiver.try_recv().expect("the terminal result must notify the send screen")
            else {
                panic!("expected a send error alert")
            };

            assert_eq!(alert, expected);
            assert!(matches!(
                receiver.try_recv().unwrap(),
                SingleOrMany::Single(WalletManagerReconcileMessage::PayjoinStatusChanged(
                    crate::manager::wallet_manager::PayjoinStatus::NoPendingRecord
                ))
            ));
            assert!(receiver.is_empty());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn broadcast_failure_text_reads_as_a_sentence() {
        let connection = Produces::Value(Err(WalletManagerError::NodeConnectionFailed(
            "connection refused".into(),
        )));
        let transaction = BdkTransaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![],
            output: vec![],
        };

        let error =
            broadcast_to_node_with_connection(WeakAddr::default(), connection, &transaction)
                .await
                .expect_err("a failed node connection fails the broadcast");

        let BroadcastTransactionError::BroadcastFailed(error) = error else {
            panic!("expected a broadcast failure, got {error:?}");
        };

        assert_eq!(
            error.to_string(),
            "broadcast failed: unable to connect to node: connection refused"
        );
    }
}
