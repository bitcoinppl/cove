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
    consensus, params::Params,
};
use cove_bdk::coin_selection::CoveDefaultCoinSelection;
use cove_device::keychain::Keychain;
use cove_tokio::task::spawn_actor;
use cove_types::{
    confirm::{AddressAndAmount, ConfirmDetails, ExtraItem, InputOutputDetails, SplitOutput},
    fees::{FeeRateOption, FeeRateOptionWithTotalFee, FeeRateOptions, FeeRateOptionsWithTotalFee},
    utxo::{UtxoList, UtxoType},
};
use cove_util::result_ext::ResultExt as _;
use payjoin::send::v2::{Sender as V2Sender, WithReplyKey};
use tap::TapFallible as _;
use tracing::{debug, error, warn};

use crate::{
    database::{Database, unsigned_transactions::UnsignedTransactionRecord},
    manager::wallet_manager::{
        Error, SendFlowErrorAlert, WalletManagerBuildTxError, WalletManagerError,
        WalletManagerFeesError, WalletManagerReconcileMessage,
        actor::{
            PayjoinBroadcast, PayjoinCompletion, PayjoinNegotiation, PayjoinPhase, SpendPolicy,
            WalletActor, current_wallet_unspent_outpoints_for_txid,
        },
        payjoin::{
            PayjoinActor, PayjoinDeadline, PayjoinFeeContribution, PayjoinFeeHelp, PayjoinFeePaid,
            PayjoinIntent, PayjoinSessionId, PayjoinSessionPersister, PayjoinTransactionKind,
            build_sender, unix_now_secs,
        },
    },
    node::{Node, client::NodeClient},
    router::UnsignedPaymentMode,
    transaction::{FeeRate, Transaction, TransactionDetails, TransactionDetailsPresentation, TxId},
    transfer_labels::label_transfer,
    wallet::Address,
    wallet_secret::WalletSecretExt as _,
};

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

    // Build a transaction but don't advance the change address index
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
        tx_builder.drain_wallet().drain_to(script_pubkey).fee_rate(fee.into());
        let psbt = tx_builder.finish()?;
        self.wallet.unreserve_tx_change_addresses(&psbt.unsigned_tx);

        Ok(psbt)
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

        let settled = settled_unsigned_transactions(&self.wallet.bdk, records.clone());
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
            if let Err(error) = table.delete_tx(&record.tx_id) {
                warn!("failed to prune settled unsigned transaction {}: {error}", record.tx_id);
                continue;
            }

            // release only what a deleted record held, since a kept record still owns its change
            self.wallet.unreserve_tx_change_addresses(&record.confirm_details.psbt.0.unsigned_tx);
            debug!("pruned settled unsigned transaction {}", record.tx_id);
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
        amount: Amount,
        address: Address,
    ) -> Result<FeeRateOptionsWithTotalFee, Error> {
        self.ensure_ledger_ready_for_spend()?;
        let spend_policy = self.automatic_spend_policy()?;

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
            custom: None,
        };

        Ok(options)
    }

    #[into_actor_result]
    pub async fn fee_rate_options_with_total_fee_for_manual(
        &mut self,
        utxos: Arc<UtxoList>,
        fee_rate_options: FeeRateOptions,
        amount: Amount,
        address: Address,
    ) -> Result<FeeRateOptionsWithTotalFee, Error> {
        self.ensure_ledger_ready_for_spend()?;

        debug!("fee_rate_options_with_total_fee_for_manual");
        let fast_fee_rate = fee_rate_options.fast.fee_rate;
        let medium_fee_rate = fee_rate_options.medium.fee_rate;
        let slow_fee_rate = fee_rate_options.slow.fee_rate;

        let fast_psbt = self
            .do_build_manual_ephemeral_tx(
                utxos.clone().outpoints(),
                amount,
                address.clone(),
                fast_fee_rate,
            )
            .await?;

        let medium_psbt = self
            .do_build_manual_ephemeral_tx(
                utxos.clone().outpoints(),
                amount,
                address.clone(),
                medium_fee_rate,
            )
            .await?;

        let slow_psbt = self
            .do_build_manual_ephemeral_tx(
                utxos.clone().outpoints(),
                amount,
                address.clone(),
                slow_fee_rate,
            )
            .await?;

        let options = FeeRateOptionsWithTotalFee {
            fast: FeeRateOptionWithTotalFee::new(
                fee_rate_options.fast,
                fast_psbt.fee().map_err(WalletManagerFeesError::from)?,
            ),
            medium: FeeRateOptionWithTotalFee::new(
                fee_rate_options.medium,
                medium_psbt.fee().map_err(WalletManagerFeesError::from)?,
            ),
            slow: FeeRateOptionWithTotalFee::new(
                fee_rate_options.slow,
                slow_psbt.fee().map_err(WalletManagerFeesError::from)?,
            ),
            custom: None,
        };

        Ok(options)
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

    /// Sign an unsigned payment and send it the way `mode` asks
    ///
    /// A `Standard` payment is broadcast as built. A `Payjoin` payment is offered to the receiver
    /// first, and the signed original goes out instead when the receiver doesn't answer in time
    pub async fn initiate_payment(
        &mut self,
        psbt: Psbt,
        mode: UnsignedPaymentMode,
    ) -> ActorResult<Result<(), Error>> {
        if let Err(error) = self.ensure_ledger_ready_for_spend() {
            return Produces::ok(Err(error));
        }

        if let Err(error) = self.payjoin_send_gate() {
            return Produces::ok(Err(error));
        }

        if let UnsignedPaymentMode::Payjoin { intent } = mode {
            return Produces::ok(self.initiate_payjoin_payment(psbt, intent).await);
        }

        let (_, transaction) = match self.do_sign_original_psbt(psbt).await {
            Ok(result) => result,
            Err(error) => return Produces::ok(Err(error)),
        };

        Ok(self.start_broadcast_transaction(transaction))
    }

    /// Whether a new payment may start, given the last Payjoin session
    ///
    /// A stored session record blocks sending until its terminal transaction is settled, see
    /// [`payjoin_terminal_settled`], and the record is cleared. When the transaction is already
    /// settled this clears the record itself, otherwise it restarts the record's recovery, so a
    /// retained record never needs an app restart to unblock sending
    fn payjoin_send_gate(&mut self) -> Result<(), Error> {
        if !self.payjoin_phase.is_idle() {
            return Err(payjoin_in_progress_error());
        }

        match self.payjoin_store.session() {
            Ok(None) => Ok(()),

            Ok(Some(_)) => {
                // If the session has a terminal marker the local wallet already settles, the
                // only remaining work is session cleanup — no network needed.
                // Attempt it here so this send can proceed without requiring a restart.
                let can_cleanup = self
                    .payjoin_store
                    .pending_transaction()
                    .is_some_and(|tx| payjoin_terminal_settled(&self.wallet.bdk, &tx));

                if !can_cleanup {
                    // Broadcast hasn't completed yet, re-dispatch so the user doesn't need to restart.
                    send!(self.addr.resume_payjoin_session());
                    return Err(Error::PayjoinSessionError(
                        "retrying a previous payjoin broadcast; please try again in a moment"
                            .to_string(),
                    ));
                }

                // Retry persistence before cleanup — a prior broadcast may have applied the tx
                // in memory without flushing to disk; only drop the session once it is durable.
                if let Err(error) = self.wallet.persist() {
                    warn!("failed to persist wallet at send gate before payjoin cleanup: {error}");
                    return Err(Error::PayjoinSessionError(
                        "a previous payjoin session is pending cleanup; please try again later"
                            .to_string(),
                    ));
                }

                if let Err(error) = self.payjoin_store.delete_session() {
                    warn!("payjoin session cleanup at send gate failed: {error}");
                    return Err(Error::PayjoinSessionError(
                        "a previous payjoin session is pending cleanup; please try again later"
                            .to_string(),
                    ));
                }

                // The completed tx may have been the payjoin proposal, so reusing the
                // supplied PSBT (which is still the fallback) could cause a conflict.
                // Ask the user to confirm again now that the record is cleared.
                Err(Error::PayjoinSessionError(
                    "previous payjoin session cleared; please confirm your payment again"
                        .to_string(),
                ))
            }

            Err(error) => {
                error!("failed to check for pending payjoin session: {error}");
                Err(Error::PayjoinSessionError(
                    "unable to verify payjoin session state; please try again later".to_string(),
                ))
            }
        }
    }

    /// Start a Payjoin send, falling back to the signed original when negotiation cannot start
    ///
    /// Each fallback starts in this handler rather than from a queued message, so the phase
    /// leaves Idle before a later resume can find the session record and dispatch it again
    async fn initiate_payjoin_payment(
        &mut self,
        psbt: Psbt,
        intent: PayjoinIntent,
    ) -> Result<(), Error> {
        if !self.payjoin_phase.is_idle() {
            return Err(payjoin_in_progress_error());
        }

        let PayjoinIntent { session_id, endpoint, fee_contribution } = intent;
        let (signed_psbt, fallback_tx) = self.do_sign_original_psbt(psbt).await?;

        // persist the session before the first network request so it survives app restarts
        let created_at_secs = unix_now_secs();
        let persister = self.payjoin_store.clone();
        if let Err(error) =
            persister.create_session(session_id.clone(), &fallback_tx, created_at_secs)
        {
            warn!("payjoin session could not be persisted, broadcasting fallback tx: {error}");
            self.start_payjoin_fallback_broadcast(session_id, fallback_tx);
            return Ok(());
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
            self.start_payjoin_fallback_broadcast(session_id, fallback_tx);
            return Ok(());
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

    /// What `tx`, the stored session's terminal transaction, cost this wallet in fees
    ///
    /// A proposal spends a coin of the receiver's too, so its own fee mixes both sides'
    /// shares. The wallet's share is what it spent minus the amount the original paid the
    /// receiver, and the part above the original's fee is what the receiver took
    fn payjoin_fee_paid(&self, tx: &BdkTransaction) -> Option<PayjoinFeePaid> {
        let record = self
            .payjoin_store
            .session()
            .inspect_err(|error| warn!("payjoin fee paid: session record unreadable: {error}"))
            .ok()
            .flatten()?;

        let fallback_tx: BdkTransaction = consensus::deserialize(record.fallback_tx.as_ref())
            .inspect_err(|error| warn!("payjoin fee paid: original unreadable: {error}"))
            .ok()?;

        let wallet = &self.wallet.bdk;
        let payment = fallback_tx
            .output
            .iter()
            .find(|output| !wallet.is_mine(output.script_pubkey.clone()))?
            .value;

        let original_fee = wallet.calculate_fee(&fallback_tx).ok()?;
        let (sent, received) = wallet.sent_and_received(tx);
        let total = sent.checked_sub(received)?.checked_sub(payment)?;
        let fee_help = total.checked_sub(original_fee).unwrap_or(Amount::ZERO);

        Some(PayjoinFeePaid { total: Arc::new(total.into()), fee_help: Arc::new(fee_help.into()) })
    }

    async fn do_sign_original_psbt(
        &mut self,
        mut psbt: Psbt,
    ) -> Result<(Psbt, BdkTransaction), Error> {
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

    pub async fn broadcast_transaction(
        &mut self,
        transaction: BdkTransaction,
    ) -> ActorResult<Result<(), Error>> {
        if let Err(error) = self.ensure_ledger_ready_for_spend() {
            return Produces::ok(Err(error));
        }

        Ok(self.start_broadcast_transaction(transaction))
    }

    fn start_broadcast_transaction(
        &mut self,
        transaction: BdkTransaction,
    ) -> Produces<Result<(), Error>> {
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
        self.insert_broadcast_transaction(transaction).await;

        Produces::ok(Ok(()))
    }

    #[into_actor_result]
    pub async fn finalize_psbt(&mut self, psbt: Psbt) -> Result<bitcoin::Transaction, Error> {
        self.ensure_ledger_ready_for_spend()?;

        Ok(self.wallet.finalize_signed_psbt(psbt)?)
    }

    /// Insert a broadcast transaction into the local wallet and update the UI
    async fn insert_broadcast_transaction(&mut self, transaction: BdkTransaction) {
        use WalletManagerReconcileMessage as Msg;

        let now =
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_else(|e| {
                warn!("System clock skew detected: {e}");
                0
            });

        let txid = transaction.compute_txid();
        self.label_transfer_in_background(transaction.clone());

        // insert the unconfirmed transaction into the local wallet
        self.wallet.bdk.apply_unconfirmed_txs([(transaction, now)]);

        // persist the wallet to save the new transaction
        let persisted = match self.wallet.persist() {
            Ok(()) => true,
            Err(error) => {
                error!("Failed to persist wallet after inserting broadcast tx: {error}");
                false
            }
        };

        // send updated balance to UI
        let balance = self.wallet.balance();
        self.send(Msg::WalletBalanceChanged(balance.into()));

        // send updated transactions to UI
        let transactions = self.do_transactions().await;
        self.send(Msg::UpdatedTransactions(transactions));

        // keep the unsigned record until the wallet state is durable, the next scan prunes it
        if persisted {
            self.prune_settled_unsigned_transactions();
        }

        send!(self.addr.start_transaction_watcher(txid));
    }

    /// Labels a send to another of the user's wallets on both sides
    ///
    /// The ownership lookup reads every wallet store on this network, so it runs on a blocking
    /// thread and only the refresh of this wallet's transaction list comes back to the actor
    fn label_transfer_in_background(&self, transaction: BdkTransaction) {
        let sender = self.wallet.metadata.clone();

        self.addr.send_fut_with(|addr| async move {
            let txid = transaction.compute_txid();
            let labeled =
                cove_tokio::task::spawn_blocking(move || label_transfer(&sender, &transaction))
                    .await;

            match labeled {
                Ok(true) => send!(addr.transaction_labels_changed(txid)),
                Ok(false) => {}
                Err(error) => warn!("transfer labelling stopped txid={txid}: {error}"),
            }
        });
    }

    /// Whether a terminal broadcast already owns the session, logging why `txid` is skipped
    fn payjoin_terminal_broadcast_in_flight(&self, txid: Txid) -> bool {
        let PayjoinPhase::Broadcasting(PayjoinBroadcast { txid: current, .. }) =
            &self.payjoin_phase
        else {
            return false;
        };

        if *current == txid {
            debug!("payjoin terminal tx {txid} is already broadcasting, skipping duplicate");
        } else {
            // a session commits one terminal tx, so a second one means a dispatch bug
            error!("payjoin terminal tx {txid} dispatched while {current} is broadcasting");
        }

        true
    }

    pub(crate) fn start_payjoin_terminal_broadcast(
        &mut self,
        session_id: PayjoinSessionId,
        tx: BdkTransaction,
        kind: PayjoinTransactionKind,
    ) {
        let txid = tx.compute_txid();
        if self.payjoin_terminal_broadcast_in_flight(txid) {
            return;
        }

        // dropping a negotiating child is safe, it has closed before handing over its result
        self.set_payjoin_phase(PayjoinPhase::Broadcasting(PayjoinBroadcast {
            session_id,
            txid,
            kind,
        }));

        let connection = self.deferred_node_connection();

        self.addr.send_fut_with(|addr| async move {
            let result =
                broadcast_payjoin_terminal_with_connection(addr.clone(), connection, tx).await;
            send!(addr.handle_payjoin_terminal_broadcast_result(txid, result));
        });
    }

    pub(crate) fn start_payjoin_fallback_broadcast(
        &mut self,
        session_id: PayjoinSessionId,
        tx: BdkTransaction,
    ) {
        if self.payjoin_terminal_broadcast_in_flight(tx.compute_txid()) {
            return;
        }

        match self.payjoin_store.session() {
            Ok(None) => {}

            Ok(Some(_)) => {
                if let Err(error) = self.payjoin_store.set_pending_fallback() {
                    error!("failed to persist fallback intent before broadcast, aborting: {error}");
                    self.send(WalletManagerReconcileMessage::SendFlowError(
                        SendFlowErrorAlert::SignAndBroadcast(
                            "failed to persist recovery state; please restart the app".to_string(),
                        ),
                    ));
                    self.set_payjoin_phase(PayjoinPhase::Idle);
                    return;
                }
            }

            Err(error) => {
                error!("failed to check for payjoin session before fallback, aborting: {error}");
                self.send(WalletManagerReconcileMessage::SendFlowError(
                    SendFlowErrorAlert::SignAndBroadcast(
                        "failed to persist recovery state; please restart the app".to_string(),
                    ),
                ));
                self.set_payjoin_phase(PayjoinPhase::Idle);
                return;
            }
        }

        self.start_payjoin_terminal_broadcast(session_id, tx, PayjoinTransactionKind::Fallback);
    }

    /// Schedule best-effort broadcast of the exact committed Payjoin transaction
    pub(crate) fn schedule_payjoin_terminal_broadcast(&mut self, tx: BdkTransaction) {
        let node = Database::global().global_config.selected_node();
        let node_client = self.node_client().ok().cloned();

        cove_tokio::task::spawn(async move {
            if let Err(error) = broadcast_payjoin_terminal_with_client(node_client, node, tx).await
            {
                warn!(
                    "failed to broadcast committed Payjoin transaction during destructive wallet shutdown; the durable terminal marker remains for retry: {error}"
                );
            }
        });
    }

    /// Broadcast the exact committed Payjoin transaction
    pub(crate) async fn broadcast_payjoin_terminal_for_shutdown(
        &mut self,
        tx: BdkTransaction,
    ) -> Result<(), Error> {
        let node = Database::global().global_config.selected_node();
        let node_client = self.node_client().ok().cloned();

        broadcast_payjoin_terminal_with_client(node_client, node, tx.clone()).await?;

        // the actor is shutting down, so nothing refreshes and the labels are read when the
        // wallets next load. A wallet being deleted refuses the label's persistence operation
        let sender = self.wallet.metadata.clone();
        drop(cove_tokio::task::spawn_blocking(move || label_transfer(&sender, &tx)));

        Ok(())
    }

    fn start_payjoin_proposal_broadcast(
        &mut self,
        session_id: PayjoinSessionId,
        proposal_tx: BdkTransaction,
    ) {
        if self.payjoin_terminal_broadcast_in_flight(proposal_tx.compute_txid()) {
            return;
        }

        if let Err(error) = self.payjoin_store.set_pending_proposal(&proposal_tx) {
            error!("failed to persist proposal broadcast intent, aborting: {error}");
            self.send(WalletManagerReconcileMessage::SendFlowError(
                SendFlowErrorAlert::SignAndBroadcast(
                    "failed to persist recovery state; please restart the app".to_string(),
                ),
            ));
            self.set_payjoin_phase(PayjoinPhase::Idle);
            return;
        }

        let kind = PayjoinTransactionKind::Proposal;
        self.start_payjoin_terminal_broadcast(session_id, proposal_tx, kind);
    }

    /// Clears a stored session whose committed terminal transaction a confirmed wallet
    /// transaction conflicts with, returning whether it did
    ///
    /// Recovery runs this first, so it never broadcasts a transaction that can no longer
    /// confirm. The payment already went out as the conflicting transaction, normally the
    /// original the receiver broadcast, and the wallet shows it like any other
    pub(crate) fn clear_conflicted_payjoin_session(&mut self) -> bool {
        let Some(terminal) = self.payjoin_store.pending_transaction() else {
            return false;
        };

        if !payjoin_terminal_conflicted(&self.wallet.bdk, &terminal) {
            return false;
        }

        if let Err(error) = self.payjoin_store.delete_session() {
            warn!("failed to clear a payjoin session a confirmed spend replaced: {error}");
            return false;
        }

        warn!("cleared payjoin session {}: a confirmed spend replaced it", terminal.compute_txid());
        true
    }

    async fn payjoin_terminal_tx_in_wallet(&mut self, txid: Txid) -> ActorResult<bool> {
        Produces::ok(self.wallet.bdk.get_tx(txid).is_some())
    }

    async fn apply_payjoin_terminal_broadcast(
        &mut self,
        tx: BdkTransaction,
    ) -> ActorResult<Result<(), Error>> {
        use WalletManagerReconcileMessage as Msg;

        let now =
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_else(|e| {
                warn!("System clock skew detected: {e}");
                0
            });

        let txid = tx.compute_txid();
        self.label_transfer_in_background(tx.clone());
        let kind = match &self.payjoin_phase {
            PayjoinPhase::Broadcasting(broadcast) if broadcast.txid == txid => Some(broadcast.kind),
            _ => None,
        };

        self.wallet.bdk.apply_unconfirmed_txs([(tx.clone(), now)]);

        // keep the session record until wallet state is durable so startup can recover
        if let Err(error) = self.wallet.persist() {
            error!(
                "failed to persist wallet after payjoin broadcast; retaining session record for recovery: {error}"
            );
            return Produces::ok(Err(Error::PayjoinSessionError(
                "transaction was broadcast but wallet state could not be saved; please restart the app"
                    .to_string(),
            )));
        }

        // the session record holds the original this works from, so read it before clearing
        let fee_paid = self.payjoin_fee_paid(&tx);
        if let (Some(PayjoinTransactionKind::Proposal), Some(fee_paid)) = (kind, &fee_paid)
            && let Err(error) = self.db.save_payjoin_fee(txid, fee_paid.total.0)
        {
            warn!("failed to save the fee paid for payjoin proposal {txid}: {error}");
        }

        let session_cleared = match self.payjoin_store.delete_session() {
            Ok(()) => true,
            Err(error) => {
                warn!("failed to clear payjoin session record: {error}");
                false
            }
        };

        let balance = self.wallet.balance();
        self.send(Msg::WalletBalanceChanged(balance.into()));

        let transactions = self.do_transactions().await;
        self.send(Msg::UpdatedTransactions(transactions));

        send!(self.addr.start_transaction_watcher(txid));

        if session_cleared {
            self.complete_payjoin_broadcast(txid, fee_paid);
        } else {
            // tx is broadcast and wallet-persisted, but the session record remains
            // initiate_payment will reject new sends until the record is gone
            // on restart resume_payjoin_session re-dispatches the stored terminal tx
            // because it is already in the wallet, broadcast is skipped and cleanup is retried
            self.send(Msg::SendFlowError(SendFlowErrorAlert::SignAndBroadcast(
                "transaction was broadcast; restart the app to unlock sending".to_string(),
            )));
        }

        Produces::ok(Ok(()))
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
                self.send(WalletManagerReconcileMessage::SendFlowError(
                    SendFlowErrorAlert::SignAndBroadcast(error.to_string()),
                ));
            }

            Err(BroadcastTransactionError::PostBroadcastFailed(error)) => {
                error!("payjoin broadcast bookkeeping failed: {error}");
                self.send(WalletManagerReconcileMessage::SendFlowError(
                    SendFlowErrorAlert::SignAndBroadcast(error.to_string()),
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

    /// Mark the session complete once its broadcast is saved and its record cleared
    fn complete_payjoin_broadcast(&mut self, txid: Txid, fee_paid: Option<PayjoinFeePaid>) {
        match &self.payjoin_phase {
            PayjoinPhase::Broadcasting(current) if current.txid == txid => {
                let broadcast = current.clone();
                let completed = PayjoinCompletion { broadcast, fee_paid };
                self.set_payjoin_phase(PayjoinPhase::Completed(completed));
            }

            phase => warn!("payjoin broadcast for {txid} completed in phase {phase:?}"),
        }
    }

    pub async fn handle_payjoin_success(
        &mut self,
        session_id: PayjoinSessionId,
        proposal_psbt: Psbt,
        fallback_tx: BdkTransaction,
    ) -> ActorResult<()> {
        let Ok((_, proposal_tx)) =
            self.do_sign_original_psbt(proposal_psbt).await.inspect_err(|error| {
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
        let proposal_tx = match self.do_sign_original_psbt(proposal_psbt).await {
            Ok((_, tx)) => tx,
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
            let mut max_send_estimate =
                utxo_total_amount.checked_sub(fee_estimate).ok_or_else(|| {
                    Error::InsufficientFunds(format!(
                        "no enough funds to cover the fees, total available: {total_amount}, fees: {fee_estimate}",
                    ))
                })?;

            let recipient_dust_limit = address.script_pubkey().minimal_non_dust();
            let mut fee_psbt = None;
            while fee_psbt.is_none() {
                if max_send_estimate < recipient_dust_limit {
                    return Err(Error::OutputBelowDustLimit);
                }

                let mut tx_builder = self.wallet.bdk.build_tx();
                tx_builder.add_utxos(utxos)?;
                tx_builder.manually_selected_only();
                tx_builder.ordering(TxOrdering::Untouched);
                tx_builder.add_recipient(address.script_pubkey(), max_send_estimate);
                tx_builder.fee_rate(fee_rate);
                let current_fee_psbt = tx_builder.finish();

                match current_fee_psbt {
                    Ok(psbt) => {
                        fee_psbt = Some(psbt);
                    }
                    Err(CreateTxError::CoinSelection(result)) => {
                        let difference = result.needed - result.available;
                        let Some(reduced_estimate) = max_send_estimate.checked_sub(difference)
                        else {
                            return Err(Error::InsufficientFunds(format!(
                                "not enough funds to cover the fee shortfall, total available: {utxo_total_amount}, estimate: {max_send_estimate}, shortfall: {difference}",
                            )));
                        };

                        if reduced_estimate < recipient_dust_limit {
                            return Err(Error::OutputBelowDustLimit);
                        }

                        max_send_estimate = reduced_estimate;
                    }
                    Err(err) => return Err(err.into()),
                }
            }

            let fee_psbt = fee_psbt.expect("unwrapped in while");
            self.wallet.unreserve_tx_change_addresses(&fee_psbt.unsigned_tx);
            fee_psbt.fee().map_err(WalletManagerBuildTxError::from)?
        };

        let max_send_amount = utxo_total_amount.checked_sub(fee).ok_or_else(|| {
            Error::InsufficientFunds(format!(
                "no enough funds to cover the fees, total available: {total_amount}, fees: {fee}",
            ))
        })?;

        debug!("getting_max::send_amount: {max_send_amount:?}");
        if total_amount < max_send_amount {
            return Ok(total_amount);
        }

        Ok(max_send_amount)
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

        let sent_and_received = self.wallet.bdk.sent_and_received(&tx.tx_node.tx).into();
        let labels = self
            .db
            .labels
            .all_labels_for_txn(tx.tx_node.txid)
            .map_err_str(Error::TransactionDetailsError)?
            .into();

        Ok(Some(Transaction::new_with_labels(sent_and_received, tx, labels)))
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
        let payjoin_fee = self
            .db
            .payjoin_fee(tx.tx_node.txid)
            .inspect_err(|error| warn!("failed to read the payjoin fee for a transaction: {error}"))
            .ok()
            .flatten();

        TransactionDetails::try_new(&self.wallet.bdk, tx, labels.into(), payjoin_fee)
            .map_err_str(Error::TransactionDetailsError)
    }

    pub(crate) fn transaction_details_presentation_for_tx_id(
        &mut self,
        tx_id: TxId,
    ) -> Result<TransactionDetailsPresentation, Error> {
        let details = self.transaction_details_for_tx_id(tx_id)?;
        let current_height = self.current_confirmation_height();

        Ok(TransactionDetailsPresentation::new(details, current_height))
    }

    fn current_confirmation_height(&mut self) -> u32 {
        self.last_height_fetched()
            .map(|(_, block_height)| block_height as u32)
            .unwrap_or_else(|| self.wallet.bdk.local_chain().tip().height())
    }
}

fn payjoin_in_progress_error() -> Error {
    Error::PayjoinSessionError("a payjoin session is already in progress".to_string())
}

async fn broadcast_payjoin_terminal_with_client(
    node_client: Option<NodeClient>,
    node: Node,
    tx: BdkTransaction,
) -> Result<(), Error> {
    let node_client = match node_client {
        Some(node_client) => node_client,
        None => super::node::checked_node_client(&node).await?,
    };
    let txid = tx.compute_txid();

    if let Err(error) = node_client.broadcast_transaction(tx).await {
        let known_to_node = node_client
            .get_transaction(txid)
            .await
            .is_ok_and(|found| found.is_some_and(|transaction| transaction.compute_txid() == txid));
        if !known_to_node {
            return Err(Error::BroadcastError(format!(
                "failed to broadcast committed Payjoin transaction during wallet shutdown: {error}"
            )));
        }
    }

    Ok(())
}

/// Whether a Payjoin session's committed terminal transaction needs no more broadcasting
///
/// That holds once the wallet has it, or once [`payjoin_terminal_conflicted`]
fn payjoin_terminal_settled(wallet: &bdk_wallet::Wallet, terminal: &BdkTransaction) -> bool {
    wallet.get_tx(terminal.compute_txid()).is_some()
        || payjoin_terminal_conflicted(wallet, terminal)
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
/// A record is settled when the wallet already holds the same transaction, or when a confirmed
/// transaction spends one of its inputs. Transactions are matched by unsigned txid because
/// signing legacy and nested segwit inputs changes the regular txid. Unconfirmed conflicts are
/// kept so a deliberate replacement of a pending transaction is not deleted before it is signed
fn settled_unsigned_transactions(
    wallet: &bdk_wallet::Wallet,
    records: Vec<UnsignedTransactionRecord>,
) -> Vec<UnsignedTransactionRecord> {
    if records.is_empty() {
        return records;
    }

    let mut wallet_tx_ids = HashSet::new();
    let mut confirmed_spends = HashSet::new();
    for tx in wallet.transactions() {
        wallet_tx_ids.insert(TxId::for_unsigned(&tx.tx_node.tx));

        if tx.chain_position.is_confirmed() {
            confirmed_spends.extend(tx.tx_node.tx.input.iter().map(|input| input.previous_output));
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
                    .any(|input| confirmed_spends.contains(&input.previous_output))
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

async fn broadcast_payjoin_terminal_with_connection(
    addr: WeakAddr<WalletActor>,
    connection: Produces<Result<(), Error>>,
    transaction: BdkTransaction,
) -> Result<(), BroadcastTransactionError> {
    let txid = transaction.compute_txid();
    let already_in_wallet = call!(addr.payjoin_terminal_tx_in_wallet(txid))
        .await
        .map_err(|_| BroadcastTransactionError::BroadcastFailed(Error::ActorNotFound))?;

    if !already_in_wallet {
        match broadcast_to_node_with_connection(addr.clone(), connection, &transaction).await {
            Ok(()) => {}

            Err(BroadcastTransactionError::BroadcastFailed(error)) => {
                if !payjoin_tx_known_to_node(addr.clone(), txid).await {
                    return Err(BroadcastTransactionError::BroadcastFailed(error));
                }
            }

            Err(error) => return Err(error),
        }
    }

    call!(addr.apply_payjoin_terminal_broadcast(transaction))
        .await
        .map_err(|_| BroadcastTransactionError::PostBroadcastFailed(Error::ActorNotFound))?
        .map_err(BroadcastTransactionError::PostBroadcastFailed)?;

    Ok(())
}

async fn payjoin_tx_known_to_node(addr: WeakAddr<WalletActor>, txid: Txid) -> bool {
    let node_client = match call!(addr.node_client_for_broadcast()).await {
        Ok(Ok(node_client)) => node_client,
        _ => return false,
    };

    let response = node_client.get_transaction(txid).await;
    matches!(response, Ok(Some(ref found)) if found.compute_txid() == txid)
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
            payjoin::{self, PayjoinConfig, PayjoinSessionId, PayjoinSessionStore, unix_now_secs},
        },
    };

    impl WalletActor {
        /// Points this wallet's Payjoin sessions at a test's own relays and timeout
        pub(crate) async fn set_payjoin_config_for_test(
            &mut self,
            config: PayjoinConfig,
        ) -> ActorResult<()> {
            self.payjoin_config = config;
            Produces::ok(())
        }

        /// Sign `psbt` and build its Payjoin sender, returning the signed PSBT it was built from
        pub(crate) async fn build_payjoin_sender_for_test(
            &mut self,
            psbt: Psbt,
            endpoint: String,
        ) -> Result<Psbt, String> {
            let (signed_psbt, fallback_tx) =
                self.do_sign_original_psbt(psbt).await.map_err(|error| error.to_string())?;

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

        /// Drop the negotiating child as a process exit would, leaving its session record
        /// for the next `resume_payjoin_session`
        ///
        /// Returns once the child has stopped, so none of its requests are still in flight
        pub(crate) async fn abandon_payjoin_negotiation_for_test(&mut self) -> ActorResult<()> {
            let PayjoinPhase::Negotiating(negotiation) = std::mem::take(&mut self.payjoin_phase)
            else {
                panic!("a Payjoin negotiation is running");
            };

            let stopped = negotiation.actor.termination();
            drop(negotiation);
            stopped.await;

            Produces::ok(())
        }

        /// The persisted Payjoin sender session record, if one exists
        pub(crate) async fn payjoin_session_for_test(
            &mut self,
        ) -> ActorResult<Option<PayjoinSenderSession>> {
            Produces::ok(self.payjoin_store.session().expect("payjoin session reads"))
        }

        /// Whether the stored Payjoin session has reached polling for the receiver's proposal
        pub(crate) async fn payjoin_session_is_polling_for_test(&mut self) -> ActorResult<bool> {
            Produces::ok(payjoin::test_support::session_is_polling(&self.payjoin_store))
        }

        /// Runs the send gate a new payment passes first, without building a payment
        pub(crate) async fn check_payjoin_send_gate_for_test(
            &mut self,
        ) -> ActorResult<Result<(), Error>> {
            Produces::ok(self.payjoin_send_gate())
        }

        /// Sends this wallet's Payjoin sessions through `config`, set before the actor starts so
        /// its startup resume uses the same relays and timeout as the run that saved the session
        pub(crate) fn with_payjoin_config_for_test(mut self, config: PayjoinConfig) -> Self {
            self.payjoin_config = config;
            self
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

        /// Stops the running Payjoin session without ending it, as quitting the app does, then
        /// resumes it from its saved record with `config`, as the next launch does
        pub(crate) async fn restart_payjoin_session_for_test(
            &mut self,
            config: PayjoinConfig,
        ) -> ActorResult<()> {
            self.abandon_payjoin_negotiation_for_test().await?;
            self.payjoin_config = config;
            self.resume_payjoin_session().await
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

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
        BroadcastTransactionError, WalletActor, WalletManagerError,
        broadcast_to_node_with_connection, settled_unsigned_transactions,
    };
    use crate::{
        database::{
            unsigned_transactions::UnsignedTransactionRecord,
            wallet_data::{WalletDataDb, wallet_data_artifact_paths},
        },
        manager::{
            deferred_sender::MessageSender,
            wallet_manager::{WalletScanStatus, WalletSnapshot},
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
            wallet_id: WalletId::preview_new_random(),
            tx_id: psbt.tx_id(),
            confirm_details,
            created_at: 0,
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
        assert!(settled_unsigned_transactions(&wallet, vec![record.clone()]).is_empty());

        insert_tx(&mut wallet, signed);

        assert_eq!(settled_unsigned_transactions(&wallet, vec![record.clone()]), vec![record]);
    }

    #[test]
    fn only_confirmed_conflicts_settle_an_unsigned_record() {
        let (mut wallet, _) = get_funded_wallet_single(get_test_pkh());
        let record = unsigned_record(&build_legacy_psbt(&mut wallet, 10_000));
        let conflict_psbt = build_legacy_psbt(&mut wallet, 20_000);
        let conflict = sign_and_extract(&wallet, &conflict_psbt);
        let conflict_txid = conflict.compute_txid();

        insert_tx(&mut wallet, conflict);

        assert!(settled_unsigned_transactions(&wallet, vec![record.clone()]).is_empty());

        let height = wallet.latest_checkpoint().height() + 1;
        let block_id = BlockId { height, hash: BlockHash::hash(b"conflict block") };
        insert_checkpoint(&mut wallet, block_id);
        insert_anchor(
            &mut wallet,
            conflict_txid,
            ConfirmationBlockTime { block_id, confirmation_time: 1 },
        );

        assert_eq!(settled_unsigned_transactions(&wallet, vec![record.clone()]), vec![record]);
    }

    // the send screen shows this text in its broadcast failure alert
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
