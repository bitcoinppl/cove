//! Choose a replacement or one spend of a pending wallet output

use super::super::{WalletScanGeneration, node::node_client_or_new};
use act_zero_ext::into_actor_result;
use bdk_wallet::KeychainKind;
use bitcoin::{
    Amount, FeeRate, OutPoint, Psbt, Transaction, TxIn, TxOut, Txid, Weight, absolute::LockTime,
    transaction::Version,
};
use cove_util::result_ext::ResultExt as _;
use std::collections::HashSet;

use super::{FeeBumpBlocker, FeeBumpError, ReplaceableTransaction, WalletActor, fee_bump};
use crate::{
    database::Database,
    node::{
        Node, NodeConnectionIdentity,
        client::{
            NodeClient,
            package::{MiningFees, Package, PackageError, PackageGraph},
        },
    },
    wallet::metadata::WalletType,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    Replace(ReplaceableTransaction),
    Reprice { original: ReplaceableTransaction, ancestors: MiningFees, child: Option<OutPoint> },
    Child { coin: OutPoint, ancestors: MiningFees },
}

impl From<PackageError> for FeeBumpError {
    fn from(error: PackageError) -> Self {
        match error {
            PackageError::TooMany => FeeBumpBlocker::TooManyAncestors.into(),
            PackageError::Unknown | PackageError::Node(_) => FeeBumpBlocker::UnknownPackage.into(),
        }
    }
}

impl Package {
    fn replacement_fee(
        self,
        original: ReplaceableTransaction,
        rate: FeeRate,
        size: u64,
    ) -> Result<Amount, FeeBumpError> {
        let target = self.required_fee(rate, size).ok_or(FeeBumpBlocker::UnknownFee)?;
        Ok(target.max(original.minimum_fee(Weight::from_vb_unchecked(size))))
    }

    fn rate(self) -> FeeRate {
        fee_bump::fee_rate_covering(self.fee, Weight::from_vb_unchecked(self.vbytes))
    }

    fn next_rate(self) -> FeeRate {
        fee_bump::round_up_to_step(FeeRate::from_sat_per_kwu(
            self.fee.to_sat() * 250 / self.vbytes + 1,
        ))
    }
}

impl From<ReplaceableTransaction> for Package {
    fn from(original: ReplaceableTransaction) -> Self {
        Self { fee: original.fee, vbytes: original.weight.to_vbytes_ceil() }
    }
}

impl Plan {
    pub(crate) fn current_rate(&self) -> FeeRate {
        match self {
            Self::Replace(original) => original.fee_rate(),
            Self::Reprice { original, ancestors, .. } => {
                ancestors.effective((*original).into()).rate()
            }
            Self::Child { ancestors, .. } => ancestors.effective(Package::default()).rate(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Candidate {
    Replacement { original: ReplaceableTransaction, roots: Vec<OutPoint> },
    Child(OutPoint),
}

impl Candidate {
    fn roots(&self) -> &[OutPoint] {
        match self {
            Self::Replacement { roots, .. } => roots,
            Self::Child(coin) => std::slice::from_ref(coin),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RequestKey {
    node: NodeConnectionIdentity,
    generation: WalletScanGeneration,
    candidate: Candidate,
    txid: Txid,
}

#[derive(Clone, Debug)]
pub(crate) struct PackageQuote {
    key: RequestKey,
    pub(crate) package: PackageGraph,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuoteUse {
    Preview,
    Fresh,
}

pub(crate) enum Lookup {
    Ready(PackageQuote),
    Fetch { key: RequestKey, node: Node, client: Option<Box<NodeClient>> },
}

impl Lookup {
    pub(crate) async fn resolve(self) -> Result<PackageQuote, FeeBumpError> {
        let (key, node, client) = match self {
            Lookup::Ready(quote) => return Ok(quote),
            Lookup::Fetch { key, node, client } => (key, node, client),
        };
        let client = node_client_or_new(&node, client.map(|client| *client)).await?;
        if client.connection_identity() != &key.node {
            return Err(FeeBumpBlocker::UnknownPackage.into());
        }

        let package = client.package(key.candidate.roots().to_vec()).await?;
        Ok(PackageQuote { key, package })
    }
}

impl WalletActor {
    fn request_key(&self, txid: Txid, node: &Node) -> Result<RequestKey, FeeBumpError> {
        Ok(RequestKey {
            node: node.connection_identity(),
            generation: self.scan_generation,
            candidate: self.speed_up_candidate(txid)?,
            txid,
        })
    }

    #[into_actor_result]
    pub(crate) async fn prepare_speed_up(
        &mut self,
        txid: Txid,
        purpose: QuoteUse,
    ) -> Result<Lookup, FeeBumpError> {
        let node = Database::global().global_config.selected_node();
        let key = self.request_key(txid, &node)?;

        if key.candidate.roots().is_empty() {
            return Ok(Lookup::Ready(PackageQuote { key, package: PackageGraph::default() }));
        }

        if purpose == QuoteUse::Preview
            && let Some(quote) = &self.package_quote
            && quote.key == key
        {
            return Ok(Lookup::Ready(quote.clone()));
        }

        Ok(Lookup::Fetch { key, node, client: self.node_client.clone().map(Box::new) })
    }

    pub(crate) fn apply_quote(&mut self, quote: &PackageQuote) -> Result<Plan, FeeBumpError> {
        let node = Database::global().global_config.selected_node();
        if self.request_key(quote.key.txid, &node)? != quote.key {
            return Err(FeeBumpBlocker::UnknownPackage.into());
        }

        let ancestors = quote.package.mining.clone();
        let plan = match &quote.key.candidate {
            Candidate::Replacement { original, .. }
                if quote.package.membership.pending.is_empty() =>
            {
                Plan::Replace(*original)
            }
            Candidate::Replacement { original, roots } => {
                let pending = roots
                    .iter()
                    .copied()
                    .filter(|coin| quote.package.membership.pending.contains(&coin.txid))
                    .collect::<Vec<_>>();
                let tx = self
                    .wallet
                    .bdk
                    .get_tx(original.txid)
                    .ok_or(FeeBumpBlocker::Replaced)?
                    .tx_node
                    .tx;

                // only the single pending input of a one-output change spend has a child summary
                let child = match (pending.as_slice(), tx.output.as_slice()) {
                    ([coin], [output])
                        if self
                            .wallet
                            .bdk
                            .derivation_of_spk(output.script_pubkey.clone())
                            .is_some_and(|(kind, _)| kind == KeychainKind::Internal) =>
                    {
                        Some(*coin)
                    }
                    _ => None,
                };
                Plan::Reprice { original: *original, ancestors, child }
            }
            Candidate::Child(_) if quote.package.membership.pending.is_empty() => {
                return Err(FeeBumpBlocker::Confirmed.into());
            }
            Candidate::Child(coin) => Plan::Child { coin: *coin, ancestors },
        };
        self.package_quote = Some(quote.clone());
        Ok(plan)
    }

    pub(crate) fn draft_inputs(&self) -> Result<HashSet<OutPoint>, FeeBumpError> {
        let drafts = Database::global()
            .unsigned_transactions()
            .get_by_wallet_id(&self.wallet.id)
            .map_err_str(FeeBumpError::Build)?;

        Ok(drafts
            .iter()
            .flat_map(|record| {
                record
                    .confirm_details
                    .psbt
                    .0
                    .unsigned_tx
                    .input
                    .iter()
                    .map(|input| input.previous_output)
            })
            .collect())
    }

    fn speed_up_candidate(&self, mut id: Txid) -> Result<Candidate, FeeBumpError> {
        let mut visited = HashSet::new();
        loop {
            if !visited.insert(id) || visited.len() > 26 {
                return Err(FeeBumpBlocker::TooManyAncestors.into());
            }

            let bdk = &self.wallet.bdk;
            let reason = match self.replaceable_transaction(id) {
                Ok(original) => {
                    let tx = bdk.get_tx(id).ok_or(FeeBumpError::NotFound)?.tx_node.tx;
                    let roots = tx
                        .input
                        .iter()
                        .map(|input| input.previous_output)
                        .filter(|out| {
                            !bdk.get_tx(out.txid).is_some_and(|tx| tx.chain_position.is_confirmed())
                        })
                        .collect::<Vec<_>>();

                    return Ok(Candidate::Replacement { original, roots });
                }

                Err(FeeBumpError::Blocked(
                    reason @ (FeeBumpBlocker::NotSentByWallet
                    | FeeBumpBlocker::NotReplaceable
                    | FeeBumpBlocker::ForeignInputs
                    | FeeBumpBlocker::MultipleRecipients
                    | FeeBumpBlocker::PendingDescendant),
                )) => reason,
                Err(error) => return Err(error),
            };

            if self.fee_bump_wallet().wallet_type == WalletType::WatchOnly {
                return Err(FeeBumpBlocker::WatchOnly.into());
            }

            let tx = bdk.get_tx(id).ok_or(FeeBumpError::NotFound)?.tx_node.tx;
            if let Some(spender) = fee_bump::pending_spender_of_outputs(bdk, id, &tx, |other| {
                bdk.get_tx(other).is_some()
            }) {
                id = spender;
                continue;
            }

            // do not create a chain of children if the later spend cannot be replaced
            if visited.len() > 1 {
                return Err(reason.into());
            }

            let locked = self.locked_output_outpoints()?;
            let drafts = self.draft_inputs()?;
            let mut blocked = reason;
            let coin = bdk
                .list_unspent()
                .filter(|output| {
                    output.outpoint.txid == id
                        && (reason == FeeBumpBlocker::NotSentByWallet
                            || output.keychain == KeychainKind::Internal)
                })
                .filter(|output| {
                    if locked.contains(&output.outpoint) {
                        blocked = FeeBumpBlocker::LockedCoin;
                        false
                    } else if drafts.contains(&output.outpoint) {
                        blocked = FeeBumpBlocker::DraftCoin;
                        false
                    } else {
                        true
                    }
                })
                .max_by_key(|output| (output.txout.value, output.outpoint))
                .ok_or(blocked)?
                .outpoint;
            return Ok(Candidate::Child(coin));
        }
    }

    pub(crate) fn speed_up_minimum(&mut self, plan: &Plan) -> Result<FeeRate, FeeBumpError> {
        match plan {
            Plan::Replace(original) => self.minimum_replacement_fee_rate(original),
            Plan::Child { ancestors, .. } => {
                Ok(ancestors.effective(Package::default()).next_rate().max(FeeRate::BROADCAST_MIN))
            }

            Plan::Reprice { original, ancestors, .. } => {
                let rate = self.minimum_replacement_fee_rate(original)?;
                let psbt = self.build_ephemeral_replacement(original, rate)?;
                let vbytes = self.signed_weight_upper_bound(&psbt.unsigned_tx)?.to_vbytes_ceil();
                let fee = psbt.fee().map_err_str(FeeBumpError::Build)?;
                let floor = ancestors.effective(Package { fee, vbytes });
                let current = ancestors.effective(Package::from(*original));
                Ok(fee_bump::round_up_to_step(floor.rate()).max(current.next_rate()))
            }
        }
    }

    pub(crate) fn speed_up_psbt(
        &mut self,
        plan: &Plan,
        rate: FeeRate,
    ) -> Result<Psbt, FeeBumpError> {
        if !matches!(plan, Plan::Replace(_)) {
            let minimum = self.speed_up_minimum(plan)?;
            if rate < minimum {
                return Err(FeeBumpError::FeeRateTooLow { minimum });
            }
        }

        match plan {
            Plan::Replace(original) => self.checked_replacement(original, rate),
            Plan::Child { coin, ancestors } => {
                self.build_child(*coin, ancestors.at_target(rate), rate)
            }
            Plan::Reprice { original, ancestors, .. } => {
                let ancestors = ancestors.at_target(rate);
                let mut size = original.weight.to_vbytes_ceil();
                loop {
                    let psbt = self.replacement_with_fee(
                        original,
                        super::ReplacementPrice::Absolute(
                            ancestors.replacement_fee(*original, rate, size)?,
                        ),
                    )?;
                    let actual =
                        self.signed_weight_upper_bound(&psbt.unsigned_tx)?.to_vbytes_ceil();
                    let paid = psbt.fee().map_err_str(FeeBumpError::Build)?;

                    // dropping dust change can only lower the floor, so keep a sufficient payment
                    if paid >= ancestors.replacement_fee(*original, rate, actual)? {
                        return Ok(psbt);
                    }

                    self.wallet.unreserve_tx_change_addresses(&psbt.unsigned_tx);
                    if actual <= size {
                        return Err(FeeBumpBlocker::UnknownFee.into());
                    }

                    size = actual;
                }
            }
        }
    }

    fn build_child(
        &mut self,
        coin: OutPoint,
        ancestors: Package,
        rate: FeeRate,
    ) -> Result<Psbt, FeeBumpError> {
        let locked = self.locked_output_outpoints()?;
        let drafts = self.draft_inputs()?;
        let bdk = &self.wallet.bdk;
        let tip = bdk.local_chain().tip().height();
        let mut confirmed = bdk
            .list_unspent()
            .filter(|output| {
                output.chain_position.is_confirmed()
                    && !locked.contains(&output.outpoint)
                    && !drafts.contains(&output.outpoint)
                    && super::super::trusted_spendable_output(
                        output,
                        bdk.get_tx(output.outpoint.txid)
                            .is_some_and(|tx| tx.tx_node.tx.is_coinbase()),
                        tip,
                    )
            })
            .collect::<Vec<_>>();
        confirmed.sort_by_key(|output| (output.txout.value, output.outpoint));

        let mut available = bdk.get_utxo(coin).ok_or(FeeBumpBlocker::Replaced)?.txout.value;
        let address = self.wallet.bdk.next_unused_address(KeychainKind::Internal);
        let script = address.script_pubkey();
        let mut template = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn { previous_output: coin, ..TxIn::default() }],
            output: vec![TxOut { value: Amount::ZERO, script_pubkey: script.clone() }],
        };

        let fee = loop {
            let size = self.signed_weight_upper_bound(&template)?.to_vbytes_ceil();
            let fee = ancestors
                .required_fee(rate, size)
                .ok_or(FeeBumpBlocker::UnknownFee)?
                .max(Amount::from_sat(size));
            let needed =
                fee.checked_add(script.minimal_non_dust()).ok_or(FeeBumpBlocker::UnknownFee)?;
            if available >= needed {
                break fee;
            }

            let extra =
                confirmed.pop().ok_or(FeeBumpError::InsufficientFunds { needed, available })?;
            available += extra.txout.value;
            template.input.push(TxIn { previous_output: extra.outpoint, ..TxIn::default() });
        };

        let inputs = template.input.iter().map(|input| input.previous_output).collect::<Vec<_>>();
        let mut builder = self.wallet.bdk.build_tx();
        builder
            .add_utxos(&inputs)
            .map_err_str(FeeBumpError::Build)?
            .manually_selected_only()
            .drain_to(script)
            .fee_absolute(fee);
        let psbt = builder.finish()?;
        if psbt.fee().map_err_str(FeeBumpError::Build)? != fee || psbt.unsigned_tx.output.len() != 1
        {
            return Err(FeeBumpBlocker::UnknownFee.into());
        }

        self.wallet.bdk.mark_used(KeychainKind::Internal, address.index);
        Ok(psbt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash as _;
    use fee_bump::ReplacementFunding;

    #[test]
    fn a_high_fee_parent_cannot_pay_the_replacement_relay_fee() {
        let original = ReplaceableTransaction {
            txid: Txid::all_zeros(),
            fee: Amount::from_sat(2_000),
            weight: Weight::from_vb_unchecked(141),
            funding: ReplacementFunding::Change,
        };
        let ancestors = Package { fee: Amount::from_sat(5_000), vbytes: 140 };
        let rate = FeeRate::from_sat_per_kwu(6_375);

        assert_eq!(ancestors.replacement_fee(original, rate, 110).unwrap().to_sat(), 2_110);
        assert_eq!(ancestors.replacement_fee(original, rate, 141).unwrap().to_sat(), 2_166);

        // an added input must still beat 14,184 sat/kvB, even with a lower combined target
        assert_eq!(original.minimum_fee(Weight::from_vb_unchecked(210)).to_sat(), 2_979);
    }
}
