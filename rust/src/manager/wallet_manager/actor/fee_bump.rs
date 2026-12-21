//! Building a higher-fee replacement for a pending transaction this wallet sent

use std::{collections::BTreeSet, sync::Arc};

use act_zero_ext::into_actor_result;
use bdk_wallet::{
    KeychainKind, TxOrdering,
    chain::{ChainPosition, ConfirmationBlockTime, Indexer as _, bitcoin::Psbt, tx_graph},
};
use bitcoin::{
    FeeRate as BdkFeeRate, OutPoint, ScriptBuf, Transaction as BdkTransaction, Txid, Weight,
};
use cove_bdk::coin_selection::CoveDefaultCoinSelection;
use cove_util::result_ext::ResultExt as _;
use tracing::{debug, warn};

use crate::{
    label_manager::LabelManager,
    manager::wallet_manager::actor::WalletActor,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeeBumpTarget {
    pub original: ReplaceableTransaction,
    pub minimum_fee_rate: BdkFeeRate,
}

impl WalletActor {
    /// Whether `txid` can be fee bumped, and the lowest rate a replacement for it can pay
    ///
    /// Fails with a [`FeeBumpBlocker`] when the transaction can't be replaced at all, and with
    /// [`FeeBumpError::InsufficientFunds`] when even the lowest rate can't be paid
    #[into_actor_result]
    pub async fn fee_bump_target(&mut self, txid: Txid) -> Result<FeeBumpTarget, FeeBumpError> {
        let original = self.replaceable_transaction(txid)?;
        let minimum_fee_rate = self.minimum_replacement_fee_rate(&original)?;

        Ok(FeeBumpTarget { original, minimum_fee_rate })
    }

    /// Build a replacement for `txid` at `fee_rate` without reserving its change address, to
    /// show what a rate would cost
    #[into_actor_result]
    pub async fn build_ephemeral_fee_bump(
        &mut self,
        txid: Txid,
        fee_rate: BdkFeeRate,
    ) -> Result<Psbt, FeeBumpError> {
        let original = self.replaceable_transaction(txid)?;
        let psbt = self.build_ephemeral_replacement(&original, fee_rate)?;
        self.ensure_relays(&original, &psbt)?;

        Ok(psbt)
    }

    /// Build the replacement for `txid` at `fee_rate` that the user will sign
    #[into_actor_result]
    pub async fn build_fee_bump(
        &mut self,
        txid: Txid,
        fee_rate: BdkFeeRate,
    ) -> Result<Psbt, FeeBumpError> {
        debug!("build_fee_bump: {txid}");
        let original = self.replaceable_transaction(txid)?;
        let psbt = self.build_replacement(&original, fee_rate)?;

        if let Err(error) = self.ensure_relays(&original, &psbt) {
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
        fee_bump::replaced_payment(&self.wallet.bdk, &tx, fee)
    }

    /// The pending transaction `txid` if this wallet can replace it
    fn replaceable_transaction(&self, txid: Txid) -> Result<ReplaceableTransaction, FeeBumpError> {
        if !self.pending_broadcasts.is_empty() {
            return Err(FeeBumpError::Build("wallet update after broadcast is pending".into()));
        }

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
        let original_tx =
            self.wallet.bdk.get_tx(original.txid).ok_or(FeeBumpError::NotFound)?.tx_node.tx;

        let original_inputs =
            original_tx.input.iter().map(|input| input.previous_output).collect::<Vec<_>>();

        // the original's inputs are spent already, so a lock on one only guards new spends
        let spend_policy = self.automatic_spend_policy()?.allowing(&original_inputs);

        let coin_selection = CoveDefaultCoinSelection::new(self.seed);
        let mut tx_builder =
            self.wallet.bdk.build_fee_bump(original.txid)?.coin_selection(coin_selection);

        spend_policy.apply(&mut tx_builder);
        tx_builder.ordering(TxOrdering::Untouched);
        tx_builder.fee_rate(fee_rate);

        // BDK's shrink pattern: with the recipient removed, the original's inputs, which BDK
        // already must spend, drain to its script after the fee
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

/// A newly selected transaction and all direct conflicts listed before the update
pub(crate) struct Replacement {
    tx: Arc<BdkTransaction>,
    replaced: Vec<ReplacedTransaction>,
}

/// An unconfirmed wallet transaction that a just-broadcast one double-spends
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

    /// Only a higher-fee version of one eligible payment may reuse its locked inputs
    pub(crate) fn verified_bump_inputs(&self, tx: &BdkTransaction) -> Option<BTreeSet<OutPoint>> {
        let bdk = &self.wallet.bdk;
        let fee = bdk.calculate_fee(tx).ok()?;
        let context = fee_bump::replaced_payment(bdk, tx, fee)?;
        let original = self.replaceable_transaction(context.replaces.0).ok()?;
        let previous = bdk.get_tx(original.txid)?.tx_node.tx;
        let inputs =
            previous.input.iter().map(|input| input.previous_output).collect::<BTreeSet<_>>();
        let proposed = tx.input.iter().map(|input| input.previous_output).collect::<BTreeSet<_>>();

        if !inputs.is_subset(&proposed) || fee < original.minimum_fee(tx.weight()) {
            return None;
        }

        let recipients = |payment: &BdkTransaction| {
            payment
                .output
                .iter()
                .filter(|output| {
                    !bdk.derivation_of_spk(output.script_pubkey.clone())
                        .is_some_and(|(chain, _)| chain == KeychainKind::Internal)
                })
                .cloned()
                .collect::<Vec<_>>()
        };

        match original.funding {
            ReplacementFunding::Change if recipients(&previous) == recipients(tx) => Some(inputs),
            ReplacementFunding::Amount { .. }
                if inputs == proposed
                    && matches!(tx.output.as_slice(), [only] if only.script_pubkey == previous.output[0].script_pubkey && only.value < previous.output[0].value) =>
            {
                Some(inputs)
            }
            _ => None,
        }
    }

    /// Preview BDK's canonical view without staging an unlocked replacement in the live wallet
    pub(crate) fn prepare_replacements(
        &self,
        update: &bdk_wallet::Update,
    ) -> eyre::Result<Vec<Replacement>> {
        let bdk = &self.wallet.bdk;
        let listed = bdk.transactions().map(|tx| tx.tx_node.txid).collect::<BTreeSet<_>>();
        if listed.is_empty() {
            return Ok(Vec::new());
        }

        let mut chain = bdk.local_chain().clone();
        if let Some(tip) = &update.chain {
            let _ = chain.apply_update(tip.clone())?;
        }

        let mut graph = bdk.tx_graph().clone();
        let changes = graph.apply_update(update.tx_update.clone());
        let mut replacements = Vec::new();

        for selected in graph.list_canonical_txs(&chain, chain.tip().block_id(), Default::default())
        {
            let tx = selected.tx_node.tx;
            if listed.contains(&selected.tx_node.txid) || tx.is_coinbase() {
                continue;
            }

            let predecessors = graph
                .direct_conflicts(&tx)
                .map(|(_, id)| id)
                .filter(|id| listed.contains(id))
                .collect::<BTreeSet<_>>();
            if predecessors.is_empty() {
                continue;
            }

            let replaced = predecessors
                .into_iter()
                .map(|txid| ReplacedTransaction {
                    txid,
                    listed: true,
                    last_seen: graph
                        .get_tx_node(txid)
                        .and_then(|node| node.last_seen)
                        .unwrap_or_default(),
                })
                .collect();
            replacements.push(Replacement { tx, replaced });
        }

        if !replacements.is_empty() {
            self.carry_locks_to_replacement(&replacements, update, &changes)?;
        }

        Ok(replacements)
    }

    /// Transfer all matching locks in one batch before BDK can save the new graph
    fn carry_locks_to_replacement(
        &self,
        replacements: &[Replacement],
        update: &bdk_wallet::Update,
        changes: &tx_graph::ChangeSet<ConfirmationBlockTime>,
    ) -> eyre::Result<()> {
        let locked = self.db.labels.locked_output_outpoints()?;
        if locked.is_empty() {
            return Ok(());
        }

        let bdk = &self.wallet.bdk;
        let mut index = bdk.spk_index().clone();
        let _ = index.reveal_to_target_multi(&update.last_active_indices);

        // mirror IndexedTxGraph::apply_update since each output can extend the lookahead
        for tx in &changes.txs {
            let _ = index.index_tx(tx);
        }

        for (&outpoint, output) in &changes.txouts {
            let _ = index.index_txout(outpoint, output);
        }

        let is_change = |script: &ScriptBuf| {
            index
                .index_of_spk(script.clone())
                .is_some_and(|(keychain, _)| *keychain == KeychainKind::Internal)
        };
        let mut outpoints = Vec::new();

        for Replacement { tx, replaced } in replacements {
            let mut scripts = BTreeSet::new();
            for previous in replaced {
                let txid = previous.txid;
                let original = bdk
                    .tx_graph()
                    .get_tx(txid)
                    .ok_or_else(|| eyre::eyre!("missing listed transaction {txid}"))?;
                for (vout, output) in (0_u32..).zip(&original.output) {
                    if locked.contains(&OutPoint { txid, vout }) {
                        scripts.insert(output.script_pubkey.clone());
                    }
                }
            }

            let change_locked = scripts.iter().any(is_change);
            let txid = tx.compute_txid();
            for (vout, output) in (0_u32..).zip(&tx.output) {
                if scripts.contains(&output.script_pubkey)
                    || (change_locked && is_change(&output.script_pubkey))
                {
                    outpoints.push(OutPoint { txid, vout });
                }
            }
        }

        if !outpoints.is_empty() {
            LabelManager::new_with_db(self.db.clone())
                .set_output_spendability_for_outpoints(outpoints, false)?;
        }

        Ok(())
    }

    pub(crate) fn carry_replacement_labels(&self, replacements: Vec<Replacement>) {
        for Replacement { tx, replaced } in replacements {
            if let Err(error) = self.carry_label_to_replacement(&replaced, &tx) {
                warn!("failed to carry a label to {}: {error}", tx.compute_txid());
            }
        }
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
