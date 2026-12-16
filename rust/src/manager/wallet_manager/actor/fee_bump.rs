//! Building a higher-fee replacement for a pending transaction this wallet sent

mod package;
mod return_selection;
pub(crate) use package::{PackageQuote, Plan, QuoteUse};
use return_selection::ReturnSelection;

use std::{collections::BTreeSet, sync::Arc};

use act_zero_ext::into_actor_result;
use bdk_wallet::{KeychainKind, TxOrdering, chain::ChainPosition, chain::bitcoin::Psbt};
use bitcoin::{
    FeeRate as BdkFeeRate, OutPoint, ScriptBuf, Transaction as BdkTransaction, Txid, Weight,
};
use cove_bdk::coin_selection::CoveDefaultCoinSelection;
use cove_util::result_ext::ResultExt as _;
use tracing::warn;

use crate::{
    database::Database,
    label_manager::LabelManager,
    manager::wallet_manager::actor::WalletActor,
    node::{NodeConnectionIdentity, client::package::ResolvedPackage},
    transaction::{
        TxId,
        fee_bump::{
            self, FeeBumpBlocker, FeeBumpConfirmContext, FeeBumpError, FeeBumpWallet,
            ReplaceableTransaction, ReplacementFunding,
        },
    },
};

/// A replacement's weight can change with the rate, when coin selection adds an input or drops
/// the change output, or a shrunk output drops below dust, so the minimum rate is searched for
/// a few times before giving up
const MINIMUM_FEE_RATE_ATTEMPTS: usize = 4;

/// A pending transaction that can be fee bumped, with the lowest rate a replacement can pay
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeeBumpTarget {
    pub(crate) basis: PaymentBasis,
    pub minimum_fee_rate: BdkFeeRate,
}

/// Terms common to all rates, excluding scan generation and rate-specific funding inputs
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaymentBasis {
    pub(crate) plan: Plan,
    package: ResolvedPackage,
}

pub(crate) struct FeePricing {
    pub(crate) basis: PaymentBasis,
    pub(crate) preview: Result<FeePreview, FeeBumpError>,
}

#[derive(Clone, Debug)]
pub(crate) struct FeePreview {
    pub(crate) fee: crate::transaction::Amount,
    pub(crate) context: FeeBumpConfirmContext,
}

enum ReplacementPrice {
    Rate(BdkFeeRate),
    Absolute(bitcoin::Amount),
}

impl WalletActor {
    /// Whether the quoted transaction can be fee bumped, and the lowest rate a replacement for it can pay
    ///
    /// Fails with a [`FeeBumpBlocker`] when the transaction can't be replaced at all, and with
    /// [`FeeBumpError::InsufficientFunds`] when even the lowest rate can't be paid
    #[into_actor_result]
    pub(crate) async fn fee_bump_target(
        &mut self,
        quote: PackageQuote,
    ) -> Result<FeeBumpTarget, FeeBumpError> {
        let plan = self.apply_quote(&quote)?;
        let minimum_fee_rate = self.speed_up_minimum(&plan)?;
        let basis = PaymentBasis { plan, package: quote.package.membership };

        Ok(FeeBumpTarget { basis, minimum_fee_rate })
    }

    /// Build a replacement for the quote at `fee_rate` without reserving its change address, to
    /// show what a rate would cost
    #[into_actor_result]
    pub(crate) async fn build_ephemeral_fee_bump(
        &mut self,
        quote: PackageQuote,
        fee_rate: BdkFeeRate,
    ) -> Result<FeePricing, FeeBumpError> {
        let plan = self.apply_quote(&quote)?;
        let preview = self.preview_at_rate(&quote, plan.clone(), fee_rate);
        let basis = PaymentBasis { plan, package: quote.package.membership };

        Ok(FeePricing { basis, preview })
    }

    fn preview_at_rate(
        &mut self,
        quote: &PackageQuote,
        plan: Plan,
        fee_rate: BdkFeeRate,
    ) -> Result<FeePreview, FeeBumpError> {
        let psbt = self.speed_up_psbt(&plan, fee_rate)?;
        self.wallet.unreserve_tx_change_addresses(&psbt.unsigned_tx);
        let context = self.confirm_context(plan, quote, &psbt, fee_rate)?;
        let fee = psbt.fee().map_err_str(FeeBumpError::Build)?;
        Ok(FeePreview { fee: fee.into(), context })
    }

    /// Build the replacement for the quote at `fee_rate` that the user will sign
    #[into_actor_result]
    pub(crate) async fn build_fee_bump(
        &mut self,
        quote: PackageQuote,
        fee_rate: BdkFeeRate,
    ) -> Result<(Psbt, PaymentBasis), FeeBumpError> {
        let plan = self.apply_quote(&quote)?;
        let psbt = self.speed_up_psbt(&plan, fee_rate)?;
        let context = self.confirm_context(plan.clone(), &quote, &psbt, fee_rate)?;
        self.speed_up_contexts.insert(TxId::for_unsigned(&psbt.unsigned_tx), context);
        Ok((psbt, PaymentBasis { plan, package: quote.package.membership }))
    }

    fn checked_replacement(
        &mut self,
        original: &ReplaceableTransaction,
        fee_rate: BdkFeeRate,
    ) -> Result<Psbt, FeeBumpError> {
        let psbt = self.build_replacement(original, fee_rate)?;

        if let Err(error) = self.ensure_relays(original, &psbt) {
            self.wallet.unreserve_tx_change_addresses(&psbt.unsigned_tx);
            return Err(error);
        }

        Ok(psbt)
    }

    /// The pending payment `tx` takes the place of when it is a fee bump of one
    ///
    /// The route or saved draft carries the context through signing and confirmation
    #[into_actor_result]
    pub async fn fee_bump_context(
        &mut self,
        tx: BdkTransaction,
        fee: bitcoin::Amount,
    ) -> Option<FeeBumpConfirmContext> {
        self.saved_speed_up(&tx)
            .ok()?
            .or_else(|| fee_bump::replaced_payment(&self.wallet.bdk, &tx, fee))
    }

    /// The pending transaction `txid` if this wallet can replace it
    fn replaceable_transaction(&self, txid: Txid) -> Result<ReplaceableTransaction, FeeBumpError> {
        fee_bump::replaceable_transaction(&self.wallet.bdk, self.fee_bump_wallet(), txid)
    }

    pub(crate) fn fee_bump_wallet(&self) -> FeeBumpWallet {
        FeeBumpWallet {
            wallet_type: self.metadata.read().wallet_type,
            completed_initial_scan: self.completed_initial_scan(),
        }
    }

    /// The lowest rate a replacement can pay and still relay, see [`ReplaceableTransaction`]
    fn minimum_replacement_fee_rate(
        &mut self,
        original: &ReplaceableTransaction,
    ) -> Result<BdkFeeRate, FeeBumpError> {
        let mut fee_rate = original.starting_fee_rate();

        for _ in 0..MINIMUM_FEE_RATE_ATTEMPTS {
            let psbt = self.build_ephemeral_replacement(original, fee_rate)?;
            let weight = self.signed_weight_upper_bound(&psbt.unsigned_tx)?;
            let fee = psbt.fee().map_err_str(FeeBumpError::Build)?;

            if fee >= original.minimum_fee(weight) {
                return Ok(fee_rate);
            }

            let needed = original.minimum_fee_rate(weight);
            fee_rate = if needed > fee_rate {
                needed
            } else {
                BdkFeeRate::from_sat_per_kwu(fee_rate.to_sat_per_kwu() + 1)
            };
        }

        Err(FeeBumpError::Build("the minimum replacement fee rate did not settle".into()))
    }

    /// Refuses a replacement that pays less than the original's fee plus its own relay
    ///
    /// BDK only checks that the rate rises by one step, which a replacement that dropped its
    /// change output can meet while still paying too little in total for a node to accept it
    fn ensure_relays(
        &self,
        original: &ReplaceableTransaction,
        psbt: &Psbt,
    ) -> Result<(), FeeBumpError> {
        let weight = self.signed_weight_upper_bound(&psbt.unsigned_tx)?;
        let fee = psbt.fee().map_err_str(FeeBumpError::Build)?;

        if fee < original.minimum_fee(weight) {
            return Err(FeeBumpError::FeeRateTooLow { minimum: original.minimum_fee_rate(weight) });
        }

        Ok(())
    }

    fn build_ephemeral_replacement(
        &mut self,
        original: &ReplaceableTransaction,
        fee_rate: BdkFeeRate,
    ) -> Result<Psbt, FeeBumpError> {
        let psbt = self.build_replacement(original, fee_rate)?;
        self.wallet.unreserve_tx_change_addresses(&psbt.unsigned_tx);

        Ok(psbt)
    }

    /// Build a replacement that spends all of the original's inputs and pays the higher fee as
    /// [`ReplacementFunding`] says
    ///
    /// From change, it keeps the original's recipients and adds confirmed coins when the change
    /// can't cover the fee. From the amount, it spends only the original's inputs and drains them
    /// to its one output's script, so that output pays the fee, and a shrink below dust fails as
    /// [`FeeBumpError::InsufficientFunds`]
    fn build_replacement(
        &mut self,
        original: &ReplaceableTransaction,
        fee_rate: BdkFeeRate,
    ) -> Result<Psbt, FeeBumpError> {
        self.replacement_with_fee(original, ReplacementPrice::Rate(fee_rate))
    }

    fn replacement_with_fee(
        &mut self,
        original: &ReplaceableTransaction,
        price: ReplacementPrice,
    ) -> Result<Psbt, FeeBumpError> {
        let original_tx =
            self.wallet.bdk.get_tx(original.txid).ok_or(FeeBumpError::NotFound)?.tx_node.tx;

        let original_inputs =
            original_tx.input.iter().map(|input| input.previous_output).collect::<Vec<_>>();

        // the original's inputs are spent already, so a lock on one only guards new spends
        let mut spend_policy = self.automatic_spend_policy()?.allowing(&original_inputs);
        let drafts = self.draft_inputs()?;
        spend_policy.locked_outpoints.extend(drafts);
        spend_policy.locked_outpoints.extend(
            self.wallet
                .bdk
                .list_unspent()
                .filter(|coin| !coin.chain_position.is_confirmed())
                .map(|coin| coin.outpoint),
        );

        let coin_selection = CoveDefaultCoinSelection::new(self.seed);
        let mut tx_builder =
            self.wallet.bdk.build_fee_bump(original.txid)?.coin_selection(coin_selection);

        spend_policy.apply(&mut tx_builder);
        tx_builder.ordering(TxOrdering::Untouched);
        match price {
            ReplacementPrice::Rate(rate) => tx_builder.fee_rate(rate),
            ReplacementPrice::Absolute(fee) => tx_builder.fee_absolute(fee),
        };

        // BDK's shrink pattern: with the recipient removed, the original's inputs, which BDK
        // already must spend, drain to its script after the fee
        if let ReplacementFunding::Wallet = original.funding
            && let [recipient] = original_tx.output.as_slice()
        {
            tx_builder.set_recipients(Vec::new()).drain_to(recipient.script_pubkey.clone());
            return Ok(tx_builder
                .coin_selection(ReturnSelection(CoveDefaultCoinSelection::new(self.seed)))
                .finish()?);
        }

        if let ReplacementFunding::Amount { .. } = original.funding
            && let [recipient] = original_tx.output.as_slice()
        {
            tx_builder
                .set_recipients(Vec::new())
                .drain_to(recipient.script_pubkey.clone())
                .manually_selected_only();
        }

        Ok(tx_builder.finish()?)
    }

    /// The most the signed replacement can weigh, from each input's descriptor
    ///
    /// The unsigned transaction has no witnesses, so its own weight understates the fee a node
    /// counts. Every input is the wallet's own, checked before the replacement is built
    fn signed_weight_upper_bound(&self, tx: &BdkTransaction) -> Result<Weight, FeeBumpError> {
        let bdk = &self.wallet.bdk;

        // segwit marker and flag
        let mut weight = tx.weight() + Weight::from_wu(2);

        for input in &tx.input {
            let prevout = bdk
                .tx_graph()
                .get_txout(input.previous_output)
                .ok_or(FeeBumpBlocker::UnknownFee)?;

            let (keychain, _) = bdk
                .spk_index()
                .index_of_spk(prevout.script_pubkey.clone())
                .ok_or(FeeBumpBlocker::ForeignInputs)?;

            let satisfaction = bdk
                .public_descriptor(*keychain)
                .max_weight_to_satisfy()
                .map_err_str(FeeBumpError::Build)?;

            // the witness item count, as BDK's own estimate adds it
            weight += Weight::from_wu(1) + satisfaction;
        }

        Ok(weight)
    }
}

// MARK: after a replacement is broadcast

/// An unconfirmed wallet transaction that a just-broadcast one double-spends
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplacedTransaction {
    pub(crate) txid: Txid,
    pub(crate) last_seen: u64,

    /// Whether the wallet still lists it, so the replacement must count as seen after it
    pub(crate) listed: bool,
}

impl ReplacedTransaction {
    /// When a transaction replacing `replaced` should count as seen, so that BDK, which keeps
    /// whichever double spend it saw last, lists it in their place
    pub(crate) fn seen_at(replaced: &[Self], now: u64) -> u64 {
        replaced
            .iter()
            .filter(|replaced| replaced.listed)
            .map(|replaced| replaced.last_seen.saturating_add(1))
            .fold(now, u64::max)
    }
}

impl WalletActor {
    /// The unconfirmed wallet transactions `tx` double-spends
    ///
    /// The node just accepted `tx`, so it holds none of them any more. Includes ones the wallet
    /// already dropped from its list, since a sync can find `tx` before its broadcast result
    /// arrives. Another device or a payjoin peer could replace `tx` in turn before its result
    /// arrives; the wallet then lists `tx` until the next sync stamps the node's transaction as
    /// seen later
    pub(crate) fn transactions_replaced_by(&self, tx: &BdkTransaction) -> Vec<ReplacedTransaction> {
        let bdk = &self.wallet.bdk;
        let graph = bdk.tx_graph();

        graph
            .direct_conflicts(tx)
            .filter_map(|(_, txid)| {
                let node = graph.get_tx_node(txid)?;
                let canonical = bdk.get_tx(txid).map(|canonical| canonical.chain_position);

                // a confirmed double spend would have made the node refuse `tx`
                if matches!(canonical, Some(ChainPosition::Confirmed { .. })) {
                    return None;
                }

                let last_seen = node.last_seen.unwrap_or_default();
                Some(ReplacedTransaction { txid, last_seen, listed: canonical.is_some() })
            })
            .collect()
    }

    /// Stops watching the transactions `replacement` replaced, and gives it their label and
    /// output locks
    ///
    /// Labels are keyed by txid and locks by outpoint, so without this a sped up payment would
    /// lose its label and its locked change would become spendable
    pub(crate) async fn hand_over_to_replacement(
        &mut self,
        replaced: &[ReplacedTransaction],
        replacement: &BdkTransaction,
    ) {
        for replaced in replaced {
            self.remove_watcher_for_txn(replaced.txid).await;
        }

        // a scan may already have handed over the metadata before broadcast returned
        if replaced.iter().any(|previous| previous.listed) {
            self.carry_replacement_metadata(replaced, replacement);
        }
    }

    /// Apply the same label and lock rules whether a scan or a broadcast finds the replacement
    pub(crate) fn carry_replacement_metadata(
        &self,
        replaced: &[ReplacedTransaction],
        replacement: &BdkTransaction,
    ) {
        let txid = replacement.compute_txid();
        if let Err(error) = self.carry_label_to_replacement(replaced, replacement) {
            warn!("failed to carry the label of a replaced transaction to {txid}: {error}");
        }

        if let Err(error) = self.carry_locks_to_replacement(replaced, replacement) {
            warn!("failed to carry the output locks of a replaced transaction to {txid}: {error}");
        }
    }

    /// Locks each output of `replacement` that takes the place of a locked output of the latest
    /// transaction it replaced: one paying the same script, or its change when that change was
    /// locked
    ///
    /// A lock follows the coin rather than the payment, so a double spend paying someone else
    /// keeps the lock on its change too. BDK gives a replacement a fresh change address, so change
    /// is matched by keychain rather than by script
    fn carry_locks_to_replacement(
        &self,
        replaced: &[ReplacedTransaction],
        replacement: &BdkTransaction,
    ) -> Result<(), String> {
        let locked = self.db.labels.locked_output_outpoints().map_err(|error| error.to_string())?;
        let bdk = &self.wallet.bdk;
        let graph = bdk.tx_graph();
        let is_change = |script: &ScriptBuf| {
            bdk.derivation_of_spk(script.clone())
                .is_some_and(|(keychain, _)| keychain == KeychainKind::Internal)
        };

        // a payment sped up more than once leaves several originals, the latest one holds the
        // locks the user set last, which an older one's mustn't undo
        let Some(latest) = replaced.iter().max_by_key(|replaced| replaced.last_seen) else {
            return Ok(());
        };

        let Some(latest_tx) = graph.get_tx(latest.txid) else { return Ok(()) };
        let locked_scripts = (0_u32..)
            .zip(&latest_tx.output)
            .filter(|(vout, _)| locked.contains(&OutPoint { txid: latest.txid, vout: *vout }))
            .map(|(_, output)| output.script_pubkey.clone())
            .collect::<BTreeSet<_>>();

        let change_locked = locked_scripts.iter().any(is_change);
        let txid = replacement.compute_txid();
        let outpoints = (0_u32..)
            .zip(&replacement.output)
            .filter(|(_, output)| {
                locked_scripts.contains(&output.script_pubkey)
                    || (change_locked && is_change(&output.script_pubkey))
            })
            .map(|(vout, _)| OutPoint { txid, vout })
            .collect::<Vec<_>>();

        if outpoints.is_empty() {
            return Ok(());
        }

        LabelManager::new_with_db(self.db.clone())
            .set_output_spendability_for_outpoints(outpoints, false)
            .map_err(|error| error.to_string())
    }

    /// The latest transaction of the same payment that `replacement` replaced, when it is a fee
    /// bump of that payment
    ///
    /// Only a fee bump of the same payment takes over its labels: a double spend from another
    /// device can pay someone else entirely. A payment sped up more than once leaves several
    /// originals, and the latest one holds the labels the user saw last, or none when they deleted
    /// them, which an older one mustn't undo
    pub(crate) fn previous_version_of_payment(
        &self,
        replaced: &[ReplacedTransaction],
        replacement: &BdkTransaction,
    ) -> Option<Txid> {
        let bdk = &self.wallet.bdk;
        let recipients = fee_bump::outside_scripts(bdk, replacement);
        let graph = bdk.tx_graph();

        replaced
            .iter()
            .filter(|replaced| {
                graph
                    .get_tx(replaced.txid)
                    .is_some_and(|tx| fee_bump::outside_scripts(bdk, &tx) == recipients)
            })
            .max_by_key(|replaced| replaced.last_seen)
            .map(|replaced| replaced.txid)
    }

    fn carry_label_to_replacement(
        &self,
        replaced: &[ReplacedTransaction],
        replacement: &BdkTransaction,
    ) -> Result<(), String> {
        let txid = replacement.compute_txid();
        let labels = &self.db.labels;
        if labels.get_txn_label_record(txid).map_err(|error| error.to_string())?.is_some() {
            return Ok(());
        }

        let Some(previous) = self.previous_version_of_payment(replaced, replacement) else {
            return Ok(());
        };

        let record = labels.get_txn_label_record(previous).map_err(|error| error.to_string())?;
        let Some(label) = record.map(|record| record.item).filter(|label| label.label.is_some())
        else {
            return Ok(());
        };

        let details = self
            .transaction_details_for_tx_id(TxId::from(txid))
            .map_err(|error| error.to_string())?;

        LabelManager::new_with_db(self.db.clone())
            .with_wallet_actor(self.addr.clone())
            .insert_or_update_labels_for_txn(
                Arc::new(details),
                label.label.unwrap_or_default(),
                label.origin,
            )
            .map_err(|error| error.to_string())
    }
}

impl WalletActor {
    fn confirm_context(
        &self,
        plan: Plan,
        quote: &PackageQuote,
        psbt: &Psbt,
        fee_rate: BdkFeeRate,
    ) -> Result<FeeBumpConfirmContext, FeeBumpError> {
        use crate::transaction::fee_bump::{ChildPayment, PackageApproval};

        let bdk = &self.wallet.bdk;
        let tx = &psbt.unsigned_tx;
        let fee = psbt.fee().map_err_str(FeeBumpError::Build)?;
        let mut context = match plan {
            Plan::Child { coin, .. } => FeeBumpConfirmContext {
                package: None,
                child: None,
                original: Arc::new(coin.txid.into()),
                previous_fee: Arc::new(bitcoin::Amount::ZERO.into()),
                previous_fee_rate: Arc::new(plan.current_rate().into()),
                recipient_receives_less: None,
            },
            _ => fee_bump::replaced_payment(bdk, tx, fee).ok_or(FeeBumpBlocker::Replaced)?,
        };

        let package = &quote.package.membership;
        if package.pending.is_empty() {
            return Ok(context);
        }

        let approval = Arc::new(PackageApproval {
            inputs: tx.input.iter().map(|input| input.previous_output).collect(),
            package: package.clone(),
        });
        context.package = Some(approval.clone());
        context.previous_fee_rate = Arc::new(plan.current_rate().into());

        let coin = match plan {
            Plan::Child { coin, .. } => coin,
            Plan::Reprice { child: Some(coin), .. } => coin,
            _ => return Ok(context),
        };
        let value = bdk.tx_graph().get_txout(coin).ok_or(FeeBumpBlocker::Replaced)?.value;
        let confirmed = approval.inputs.iter().filter(|input| **input != coin).try_fold(
            bitcoin::Amount::ZERO,
            |sum, input| {
                let output = bdk.tx_graph().get_txout(*input).ok_or(FeeBumpBlocker::Replaced)?;
                sum.checked_add(output.value).ok_or(FeeBumpBlocker::UnknownFee)
            },
        )?;

        let priced = quote.package.mining.at_target(fee_rate);
        context.child = Some(ChildPayment {
            parent: Arc::new(coin.txid.into()),
            amount: Arc::new(value.into()),
            confirmed_funds: Arc::new(confirmed.into()),
            ancestor_fee: Arc::new(priced.fee.into()),
            ancestor_vbytes: priced.vbytes,
            child_vbytes: self.signed_weight_upper_bound(tx)?.to_vbytes_ceil(),
        });

        Ok(context)
    }

    fn saved_speed_up(
        &self,
        tx: &BdkTransaction,
    ) -> Result<Option<FeeBumpConfirmContext>, FeeBumpError> {
        let id = TxId::for_unsigned(tx);
        if let Some(context) = self.speed_up_contexts.get(&id) {
            return Ok(Some(context.clone()));
        }

        let draft = Database::global()
            .unsigned_transactions()
            .get_tx(&id)
            .map_err_str(FeeBumpError::Build)?;
        Ok(draft.filter(|draft| draft.wallet_id == self.wallet.id).and_then(|draft| draft.fee_bump))
    }

    pub(crate) fn label_child(&mut self, tx: &BdkTransaction) {
        let context = self.saved_speed_up(tx).ok().flatten();
        self.speed_up_contexts.remove(&TxId::for_unsigned(tx));
        let Some(child) = context.and_then(|context| context.child) else { return };
        let parent = child.parent.0;
        let label = format!("Speed Up for {}", &parent.to_string()[..12]);
        if let Err(error) = LabelManager::new_with_db(self.db.clone())
            .label_transaction_if_unlabeled(tx.compute_txid().into(), label)
        {
            warn!("could not label speed up: {error}");
        }
    }
}

impl WalletActor {
    #[into_actor_result]
    pub(crate) async fn broadcast_approval(
        &mut self,
        tx: BdkTransaction,
        node: NodeConnectionIdentity,
    ) -> Result<Option<BroadcastApproval>, FeeBumpError> {
        let Some(context) = self.saved_speed_up(&tx)? else { return Ok(None) };

        if Database::global().global_config.selected_node().connection_identity() != node {
            return Err(FeeBumpBlocker::UnknownPackage.into());
        }

        // a refresh may already have seen this exact broadcast before the reply arrived
        let bdk = &self.wallet.bdk;
        if bdk.get_tx(tx.compute_txid()).is_some() {
            return Ok(None);
        }

        let original = bdk.get_tx(context.original.0).ok_or(FeeBumpBlocker::Replaced)?;
        if original.chain_position.is_confirmed() {
            return Err(FeeBumpBlocker::Confirmed.into());
        }

        let locked = self.locked_output_outpoints()?;
        let inputs = tx.input.iter().map(|input| input.previous_output).collect::<BTreeSet<_>>();
        for coin in &inputs {
            let existing = original.tx_node.tx.input.iter().any(|old| old.previous_output == *coin);
            if !existing && locked.contains(coin) {
                return Err(FeeBumpBlocker::LockedCoin.into());
            }

            if !existing && bdk.get_utxo(*coin).is_none() {
                return Err(FeeBumpBlocker::Replaced.into());
            }
        }

        let roots = if let Some(approval) = &context.package {
            if approval.inputs != inputs {
                return Err(FeeBumpBlocker::UnknownPackage.into());
            }

            approval.roots()
        } else if let Some(child) = &context.child {
            // older hardware drafts saved the parent and totals, but not the full input set
            inputs
                .into_iter()
                .filter(|coin| {
                    coin.txid == child.parent.0
                        || !bdk.get_tx(coin.txid).is_some_and(|tx| tx.chain_position.is_confirmed())
                })
                .collect()
        } else {
            return Ok(None);
        };

        if roots.is_empty() {
            return Err(FeeBumpBlocker::Replaced.into());
        }

        Ok(Some(BroadcastApproval { roots, context, generation: self.scan_generation }))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BroadcastApproval {
    pub(crate) roots: Vec<OutPoint>,
    context: FeeBumpConfirmContext,
    generation: super::WalletScanGeneration,
}

impl BroadcastApproval {
    pub(crate) fn verify(&self, package: &ResolvedPackage) -> Result<(), FeeBumpError> {
        if package.pending.is_empty() {
            // only a first child accelerates its own input; a replacement accelerates a different transaction
            let blocker = match &self.context.child {
                Some(child) if child.parent == self.context.original => FeeBumpBlocker::Confirmed,
                _ => FeeBumpBlocker::ParentConfirmed,
            };
            return Err(blocker.into());
        }

        let matches = match &self.context.package {
            Some(approval)
                if package.pending.is_subset(&approval.package.pending)
                    && package.pending != approval.package.pending =>
            {
                return Err(FeeBumpBlocker::ParentConfirmed.into());
            }

            Some(approval) => approval.package == *package,
            None => self.context.child.as_ref().is_some_and(|child| {
                package.totals.vbytes == child.ancestor_vbytes
                    && package.totals.fee == child.ancestor_fee.0
            }),
        };
        if !matches {
            return Err(FeeBumpBlocker::UnknownPackage.into());
        }

        Ok(())
    }
}
