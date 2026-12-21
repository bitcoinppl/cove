//! Pure BDK reads and portfolio accounting in satoshis

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap, HashMap, HashSet},
};

use bdk_wallet::{KeychainKind, Wallet, chain::ChainPosition};
use bitcoin::{OutPoint, Txid, constants::COINBASE_MATURITY};
use cove_types::WalletId;
use serde::{Deserialize, Serialize};

use crate::wallet::metadata::{WalletMetadata, WalletType};

/// Display categories include funds the wallet cannot currently spend
#[derive(Debug, Default, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PortfolioBalance {
    pub confirmed: u64,
    pub trusted_pending: u64,
    pub untrusted_pending: u64,
    pub immature: u64,
}

impl PortfolioBalance {
    fn add(&mut self, coin: &Coin) {
        let bucket = match coin.category {
            Category::Confirmed => &mut self.confirmed,
            Category::TrustedPending => &mut self.trusted_pending,
            Category::UntrustedPending => &mut self.untrusted_pending,
            Category::Immature => &mut self.immature,
        };

        *bucket += coin.sats;
    }

    fn total(&self) -> u64 {
        self.confirmed + self.trusted_pending + self.untrusted_pending + self.immature
    }
}

/// Status of discovery and the most recent completed sync
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PortfolioFreshness {
    Synced,
    Partial,
    Stale,
    NeverSynced,
    Unavailable,
}

impl PortfolioFreshness {
    fn of(metadata: &WalletMetadata, now: u64, has_activity: bool) -> Self {
        let last = metadata.internal.last_scan_finished.map(|time| time.as_secs());
        if metadata.internal.performed_full_scan_at.is_none() {
            return if last.is_some() || has_activity { Self::Partial } else { Self::NeverSynced };
        }

        match last.and_then(|last| now.checked_sub(last)) {
            Some(age) if age < 3600 => Self::Synced,
            _ => Self::Stale,
        }
    }
}

/// One wallet in user-defined sidebar order
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PortfolioWallet {
    pub id: WalletId,
    pub name: String,
    pub wallet_type: WalletType,
    pub freshness: PortfolioFreshness,
    pub amounts: PortfolioAmounts,
}

/// A hidden or unreadable wallet never carries an amount
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum PortfolioAmounts {
    Visible(PortfolioBalance),
    Hidden,
    Unavailable,
}

/// A confirmation supersedes every pending observation of the same transaction
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
pub enum PortfolioPosition {
    Pending { last_seen: Option<u64> },
    Confirmed { height: u32, confirmed_at: u64 },
}

impl PortfolioPosition {
    fn order(self) -> (bool, std::cmp::Reverse<Option<u64>>) {
        match self {
            Self::Pending { last_seen } => (false, std::cmp::Reverse(last_seen)),
            Self::Confirmed { confirmed_at, .. } => (true, std::cmp::Reverse(Some(confirmed_at))),
        }
    }
}

/// One canonical transaction across visible wallets, including both ends of a transfer
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PortfolioActivity {
    pub txid: std::sync::Arc<cove_types::TxId>,
    pub position: PortfolioPosition,
    pub sources: Vec<WalletId>,
    pub destinations: Vec<WalletId>,
    pub owned_inputs_sats: u64,
    pub owned_outputs_sats: u64,
}

/// Visible funds, including cold and watch-only wallets, with explicit coverage
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PortfolioSummary {
    pub visible_balance: PortfolioBalance,
    pub visible_total_sats: u64,
    pub hidden_wallets: u32,
    pub stale_wallets: u32,
    pub unsynced_wallets: u32,
}

/// A single revision of the summary, sidebar and unified activity
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PortfolioView {
    pub summary: PortfolioSummary,
    pub wallets: Vec<PortfolioWallet>,
    pub activity: Vec<PortfolioActivity>,
}

// prefer the more conservative classification when wallets disagree about the same outpoint
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum Category {
    Confirmed,
    TrustedPending,
    UntrustedPending,
    Immature,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Coin {
    outpoint: OutPoint,
    sats: u64,
    category: Category,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Payment {
    txid: Txid,
    inputs: Vec<OutPoint>,
    position: PortfolioPosition,
}

impl Payment {
    // different wallet tips can disagree about a replacement or its confirmation
    fn priority(&self) -> (bool, Reverse<u32>, Option<u64>, Txid) {
        match self.position {
            PortfolioPosition::Confirmed { height, confirmed_at } => {
                (true, Reverse(height), Some(confirmed_at), self.txid)
            }
            PortfolioPosition::Pending { last_seen } => (false, Reverse(0), last_seen, self.txid),
        }
    }
}

/// Resolve every observed spend before filtering out private wallet information
fn canonical_payments(rows: &[(WalletMetadata, Option<Projection>)]) -> HashMap<Txid, &Payment> {
    let mut payments = HashMap::new();
    for tx in rows.iter().filter_map(|(_, row)| row.as_ref()).flat_map(|row| &row.payments) {
        let current = payments.entry(tx.txid).or_insert(tx);
        if tx.priority() > current.priority() {
            *current = tx;
        }
    }

    let mut confirmed_candidates: Vec<_> = payments
        .values()
        .copied()
        .filter(|tx| matches!(tx.position, PortfolioPosition::Confirmed { .. }))
        .collect();
    confirmed_candidates.sort_unstable_by_key(|tx| Reverse(tx.priority()));

    let mut accepted = HashMap::new();
    let mut rejected = HashSet::new();
    let mut claimed_inputs = HashSet::new();
    let mut package = PaymentPackage::default();

    for tx in confirmed_candidates {
        if accepted.contains_key(&tx.txid) || rejected.contains(&tx.txid) {
            continue;
        }

        // a confirmed child can establish a parent still pending in another wallet
        if package.collect(tx, &payments, &accepted, &rejected, &claimed_inputs) {
            accepted.extend(package.payments.drain());
            claimed_inputs.extend(package.inputs.drain());
        } else {
            // a failed child must leave its parents and other inputs eligible
            rejected.insert(tx.txid);
        }
    }

    resolve_pending_payments(&payments, &mut accepted, &mut rejected, &mut claimed_inputs);
    accepted
}

/// Per-input pending spenders ordered from highest to lowest priority
struct InputQueue {
    spenders: Vec<Txid>,
    top: usize,
}

/// Resolve pending transactions without letting a newer child pull a losing parent ahead of its replacement
fn resolve_pending_payments<'a>(
    payments: &HashMap<Txid, &'a Payment>,
    accepted: &mut HashMap<Txid, &'a Payment>,
    rejected: &mut HashSet<Txid>,
    claimed_inputs: &mut HashSet<OutPoint>,
) {
    let mut pending: HashMap<Txid, &'a Payment> = HashMap::new();
    let mut children: HashMap<Txid, Vec<Txid>> = HashMap::new();
    let mut remaining_parents: HashMap<Txid, usize> = HashMap::new();
    let mut input_spenders: HashMap<OutPoint, Vec<Txid>> = HashMap::new();
    let mut initial_rejects = Vec::new();

    for (&txid, &tx) in payments {
        if accepted.contains_key(&txid) || rejected.contains(&txid) {
            continue;
        }

        pending.insert(txid, tx);
        let mut seen_inputs = HashSet::new();
        let mut seen_parents = HashSet::new();
        let mut invalid = false;

        for &input in &tx.inputs {
            if !seen_inputs.insert(input) || claimed_inputs.contains(&input) {
                invalid = true;
            }
            input_spenders.entry(input).or_default().push(txid);

            if payments.contains_key(&input.txid) && !accepted.contains_key(&input.txid) {
                if rejected.contains(&input.txid) || input.txid == txid {
                    invalid = true;
                } else if seen_parents.insert(input.txid) {
                    children.entry(input.txid).or_default().push(txid);
                }
            }
        }

        remaining_parents.insert(txid, seen_parents.len());
        if invalid {
            initial_rejects.push(txid);
        }
    }

    let reject_cascade = |seeds: Vec<Txid>,
                          pending: &mut HashMap<Txid, &'a Payment>,
                          rejected: &mut HashSet<Txid>,
                          children: &HashMap<Txid, Vec<Txid>>|
     -> Vec<OutPoint> {
        let mut stack = seeds;
        let mut touched_inputs = Vec::new();
        while let Some(txid) = stack.pop() {
            let Some(tx) = pending.remove(&txid) else {
                continue;
            };
            rejected.insert(txid);
            touched_inputs.extend(tx.inputs.iter().copied());
            if let Some(dependents) = children.get(&txid) {
                stack.extend(dependents.iter().copied());
            }
        }
        touched_inputs
    };

    reject_cascade(initial_rejects, &mut pending, rejected, &children);

    // prune pending cycles upfront so unreachable vertices cannot contest live inputs
    let mut topo_remaining = remaining_parents.clone();
    let mut acyclic = HashSet::new();
    let mut queue: Vec<Txid> = pending
        .keys()
        .copied()
        .filter(|txid| topo_remaining.get(txid).copied().unwrap_or(0) == 0)
        .collect();
    while let Some(txid) = queue.pop() {
        if !acyclic.insert(txid) {
            continue;
        }
        if let Some(dependents) = children.get(&txid) {
            for &child in dependents {
                if !pending.contains_key(&child) {
                    continue;
                }
                if let Some(count) = topo_remaining.get_mut(&child) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        queue.push(child);
                    }
                }
            }
        }
    }

    let cyclic: Vec<Txid> =
        pending.keys().copied().filter(|txid| !acyclic.contains(txid)).collect();
    reject_cascade(cyclic, &mut pending, rejected, &children);

    // every surviving pending transaction has distinct inputs, so track how many
    // of its inputs still have a higher-priority live competitor in O((V + E) log V)
    let mut unwon_inputs: HashMap<Txid, usize> =
        pending.iter().map(|(&txid, &tx)| (txid, tx.inputs.len())).collect();
    let mut input_queues: HashMap<OutPoint, InputQueue> = HashMap::new();
    for (input, mut spenders) in input_spenders {
        spenders.retain(|txid| pending.contains_key(txid));
        if spenders.is_empty() {
            continue;
        }
        spenders.sort_unstable_by_key(|txid| Reverse(pending[txid].priority()));
        if let Some(count) = unwon_inputs.get_mut(&spenders[0]) {
            *count = count.saturating_sub(1);
        }
        input_queues.insert(input, InputQueue { spenders, top: 0 });
    }

    let mut dominant_ready = BinaryHeap::new();
    let mut all_ready = BinaryHeap::new();
    for (&txid, &tx) in &pending {
        if remaining_parents.get(&txid).copied().unwrap_or(0) == 0 {
            let entry = (tx.priority(), txid);
            all_ready.push(entry);
            if unwon_inputs.get(&txid).copied().unwrap_or(0) == 0 {
                dominant_ready.push(entry);
            }
        }
    }

    loop {
        // prefer a ready transaction with no higher-priority live competitor on any input
        let winner_id = loop {
            match dominant_ready.pop() {
                Some((_, txid)) if pending.contains_key(&txid) => break Some(txid),
                Some(_) => continue,
                None => break None,
            }
        }
        .or_else(|| {
            loop {
                match all_ready.pop() {
                    Some((_, txid)) if pending.contains_key(&txid) => break Some(txid),
                    Some(_) => continue,
                    None => break None,
                }
            }
        });

        let Some(winner_id) = winner_id else { break };
        let Some(winner) = pending.remove(&winner_id) else { continue };

        accepted.insert(winner_id, winner);
        let mut losers = Vec::new();
        for &input in &winner.inputs {
            claimed_inputs.insert(input);
            if let Some(queue) = input_queues.remove(&input) {
                losers.extend(
                    queue.spenders.into_iter().filter(|&other_id| {
                        other_id != winner_id && pending.contains_key(&other_id)
                    }),
                );
            }
        }

        let touched_inputs = reject_cascade(losers, &mut pending, rejected, &children);
        for input in touched_inputs {
            let Some(queue) = input_queues.get_mut(&input) else { continue };
            if queue.top >= queue.spenders.len() || pending.contains_key(&queue.spenders[queue.top])
            {
                continue;
            }
            while queue.top < queue.spenders.len()
                && !pending.contains_key(&queue.spenders[queue.top])
            {
                queue.top += 1;
            }
            if let Some(&new_top) = queue.spenders.get(queue.top)
                && let Some(count) = unwon_inputs.get_mut(&new_top)
            {
                *count = count.saturating_sub(1);
                if *count == 0 && remaining_parents.get(&new_top).copied().unwrap_or(0) == 0 {
                    dominant_ready.push((pending[&new_top].priority(), new_top));
                }
            }
        }

        if let Some(dependents) = children.get(&winner_id) {
            for &child in dependents {
                if !pending.contains_key(&child) {
                    continue;
                }
                if let Some(count) = remaining_parents.get_mut(&child) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        let entry = (pending[&child].priority(), child);
                        all_ready.push(entry);
                        if unwon_inputs.get(&child).copied().unwrap_or(0) == 0 {
                            dominant_ready.push(entry);
                        }
                    }
                }
            }
        }
    }
}

/// Tentative transactions and inputs for one candidate and its unaccepted ancestors
#[derive(Default)]
struct PaymentPackage<'a> {
    payments: HashMap<Txid, &'a Payment>,
    inputs: HashSet<OutPoint>,
    visiting: HashSet<Txid>,
    stack: Vec<(&'a Payment, std::slice::Iter<'a, OutPoint>)>,
}

impl<'a> PaymentPackage<'a> {
    fn collect(
        &mut self,
        candidate: &'a Payment,
        observed: &HashMap<Txid, &'a Payment>,
        accepted: &HashMap<Txid, &'a Payment>,
        rejected: &HashSet<Txid>,
        claimed_inputs: &HashSet<OutPoint>,
    ) -> bool {
        self.payments.clear();
        self.inputs.clear();
        self.visiting.clear();
        self.stack.clear();

        // use an explicit stack so a long chain cannot exhaust the worker's call stack
        self.visiting.insert(candidate.txid);
        self.stack.push((candidate, candidate.inputs.iter()));

        while let Some((tx, inputs)) = self.stack.last_mut() {
            let Some(input) = inputs.next() else {
                self.visiting.remove(&tx.txid);
                self.payments.insert(tx.txid, *tx);
                self.stack.pop();
                continue;
            };

            if claimed_inputs.contains(input) || !self.inputs.insert(*input) {
                return false;
            }

            let Some(&parent) = observed.get(&input.txid) else { continue };
            if accepted.contains_key(&parent.txid) || self.payments.contains_key(&parent.txid) {
                continue;
            }

            if rejected.contains(&parent.txid) || !self.visiting.insert(parent.txid) {
                return false;
            }

            self.stack.push((parent, parent.inputs.iter()));
        }

        true
    }
}

/// Only facts recoverable from one BDK graph, independent of preferences and the clock
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Projection {
    coins: Vec<Coin>,
    payments: Vec<Payment>,
}

impl Projection {
    /// Read canonical transactions directly, bypassing watchers, labels, fiat and node clients
    pub(crate) fn extract(wallet: &Wallet) -> Self {
        let tip = wallet.latest_checkpoint().height();
        let mut coinbase = HashSet::new();
        let mut payments = Vec::new();

        for tx in wallet.transactions() {
            let txid = tx.tx_node.txid;
            if tx.tx_node.tx.is_coinbase() {
                coinbase.insert(txid);
            }

            let position = match tx.chain_position {
                ChainPosition::Confirmed { anchor, .. } => PortfolioPosition::Confirmed {
                    height: anchor.block_id.height,
                    confirmed_at: anchor.confirmation_time,
                },
                ChainPosition::Unconfirmed { .. } => {
                    // BDK can assign a child's observation to its ancestors. Only a
                    // direct observation after the last eviction can rank this spend
                    let last_seen = tx.tx_node.last_seen.filter(|&seen| {
                        wallet
                            .tx_graph()
                            .get_last_evicted(txid)
                            .is_none_or(|evicted| seen > evicted)
                    });

                    PortfolioPosition::Pending { last_seen }
                }
            };

            let inputs = tx
                .tx_node
                .tx
                .input
                .iter()
                .map(|input| input.previous_output)
                .filter(|point| !point.is_null())
                .collect();
            payments.push(Payment { txid, inputs, position });
        }

        let coins = wallet
            .list_output()
            .map(|output| {
                let category = match output.chain_position {
                    ChainPosition::Confirmed { anchor, .. }
                        if coinbase.contains(&output.outpoint.txid)
                            && tip.saturating_sub(anchor.block_id.height)
                                < COINBASE_MATURITY - 1 =>
                    {
                        Category::Immature
                    }
                    ChainPosition::Confirmed { .. } => Category::Confirmed,
                    ChainPosition::Unconfirmed { .. }
                        if output.keychain == KeychainKind::Internal =>
                    {
                        Category::TrustedPending
                    }
                    ChainPosition::Unconfirmed { .. } => Category::UntrustedPending,
                };

                Coin { outpoint: output.outpoint, sats: output.txout.value.to_sat(), category }
            })
            .collect();

        Self { coins, payments }
    }
}

struct Owned<'a> {
    coin: &'a Coin,
    wallets: Vec<WalletId>,
}

impl PortfolioView {
    pub(crate) fn build(rows: &[(WalletMetadata, Option<Projection>)], now: u64) -> Self {
        // a destination may already know a spend that the source still lists as unspent
        let canonical = canonical_payments(rows);
        let spent: HashSet<_> =
            canonical.values().flat_map(|tx| tx.inputs.iter().copied()).collect();

        let mut wallets = Vec::new();
        let mut owned = BTreeMap::new();
        let mut payments: HashMap<Txid, &Payment> = HashMap::new();
        let mut hidden_wallets = 0;
        let mut stale_wallets = 0;
        let mut unsynced_wallets = 0;

        for (metadata, projection) in rows {
            let freshness = projection.as_ref().map_or(PortfolioFreshness::Unavailable, |row| {
                PortfolioFreshness::of(metadata, now, !row.payments.is_empty())
            });

            match freshness {
                PortfolioFreshness::Synced => {}
                PortfolioFreshness::Stale => stale_wallets += 1,
                _ => unsynced_wallets += 1,
            }

            let amounts = if !metadata.sensitive_visible {
                hidden_wallets += 1;
                PortfolioAmounts::Hidden
            } else if let Some(row) = projection {
                let mut balance = PortfolioBalance::default();
                for coin in &row.coins {
                    if !canonical.contains_key(&coin.outpoint.txid) {
                        continue;
                    }

                    let entry = owned
                        .entry(coin.outpoint)
                        .or_insert_with(|| Owned { coin, wallets: vec![] });
                    entry.wallets.push(metadata.id.clone());
                    if coin.category > entry.coin.category {
                        entry.coin = coin;
                    }

                    if !spent.contains(&coin.outpoint) {
                        balance.add(coin);
                    }
                }

                for payment in &row.payments {
                    if let Some(&winner) = canonical.get(&payment.txid) {
                        payments.insert(payment.txid, winner);
                    }
                }

                PortfolioAmounts::Visible(balance)
            } else {
                PortfolioAmounts::Unavailable
            };

            wallets.push(PortfolioWallet {
                id: metadata.id.clone(),
                name: metadata.name.clone(),
                wallet_type: metadata.wallet_type,
                freshness,
                amounts,
            });
        }

        let mut visible_balance = PortfolioBalance::default();
        let mut activity = Vec::with_capacity(payments.len());

        for (txid, tx) in payments {
            let mut entry = PortfolioActivity {
                txid: std::sync::Arc::new(txid.into()),
                position: tx.position,
                sources: vec![],
                destinations: vec![],
                owned_inputs_sats: 0,
                owned_outputs_sats: 0,
            };

            for input in tx.inputs.iter().filter_map(|input| owned.get(input)) {
                entry.owned_inputs_sats += input.coin.sats;
                append_owners(&mut entry.sources, input);
            }

            let outputs = OutPoint::new(txid, 0)..=OutPoint::new(txid, u32::MAX);
            for (point, output) in owned.range(outputs) {
                entry.owned_outputs_sats += output.coin.sats;
                append_owners(&mut entry.destinations, output);
                if !spent.contains(point) {
                    visible_balance.add(output.coin);
                }
            }

            activity.push(entry);
        }

        activity.sort_by_key(|entry| (entry.position.order(), *entry.txid));

        let summary = PortfolioSummary {
            visible_total_sats: visible_balance.total(),
            visible_balance,
            hidden_wallets,
            stale_wallets,
            unsynced_wallets,
        };

        Self { summary, wallets, activity }
    }
}

fn append_owners(ids: &mut Vec<WalletId>, output: &Owned<'_>) {
    for id in &output.wallets {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use bitcoin::hashes::Hash as _;
    use itertools::Itertools as _;

    use super::{
        PortfolioPosition::{Confirmed, Pending},
        *,
    };

    fn output(id: u8) -> OutPoint {
        OutPoint::new(Txid::from_byte_array([id; 32]), 0)
    }

    fn confirmed(height: u32) -> PortfolioPosition {
        Confirmed { height, confirmed_at: u64::from(height) }
    }

    fn spend(output: OutPoint, position: PortfolioPosition, inputs: &[OutPoint]) -> Payment {
        Payment { txid: output.txid, inputs: inputs.to_vec(), position }
    }

    fn assert_winners(payments: Vec<Payment>, winners: &[OutPoint], unspent: u64) {
        let expected: HashSet<_> = winners.iter().map(|point| point.txid).collect();
        let count = payments.len();
        let wallets = payments.into_iter().map(|tx| {
            let coin = Coin {
                outpoint: OutPoint::new(tx.txid, 0),
                sats: 100,
                category: match tx.position {
                    Confirmed { .. } => Category::Confirmed,
                    Pending { .. } => Category::UntrustedPending,
                },
            };

            let projection = Projection { coins: vec![coin], payments: vec![tx] };
            (WalletMetadata::preview_new(), Some(projection))
        });

        for rows in wallets.permutations(count) {
            let view = PortfolioView::build(&rows, 100);
            let ids: HashSet<_> = view.activity.iter().map(|entry| entry.txid.0).collect();
            assert_eq!(ids, expected);
            assert_eq!(view.activity.len(), winners.len());
            assert_eq!(view.summary.visible_total_sats, unspent * 100);
        }
    }

    #[test]
    fn rejected_multi_input_spend_cannot_claim_another_input() {
        let [x, y, a, b, c] = [1, 2, 3, 4, 5].map(output);
        assert_winners(
            vec![
                spend(a, confirmed(10), &[x]),
                spend(b, confirmed(20), &[x, y]),
                spend(c, confirmed(30), &[y]),
            ],
            &[a, c],
            2,
        );
    }

    #[test]
    fn child_of_a_rejected_spend_cannot_claim_another_input() {
        let [x, y, a, b, child, c] = [1, 2, 3, 4, 5, 6].map(output);
        assert_winners(
            vec![
                spend(a, confirmed(10), &[x]),
                spend(b, confirmed(20), &[x]),
                spend(child, confirmed(25), &[b, y]),
                spend(c, confirmed(30), &[y]),
            ],
            &[a, c],
            2,
        );
    }

    #[test]
    fn rejected_child_leaves_its_pending_parent_eligible() {
        let [x, y, a, parent, child] = [1, 2, 3, 4, 5].map(output);
        assert_winners(
            vec![
                spend(a, confirmed(10), &[y]),
                spend(parent, Pending { last_seen: Some(1) }, &[x]),
                spend(child, confirmed(15), &[parent, y]),
            ],
            &[a, parent],
            2,
        );
    }

    #[test]
    fn confirmed_child_accepts_its_parent_before_a_lower_priority_competitor() {
        let [x, parent, child, other] = [1, 2, 3, 4].map(output);
        assert_winners(
            vec![
                spend(parent, Pending { last_seen: Some(1) }, &[x]),
                spend(child, confirmed(15), &[parent]),
                spend(other, confirmed(20), &[x]),
            ],
            &[parent, child],
            1,
        );
    }

    #[test]
    fn cyclic_ancestors_leave_inputs_for_independent_spends() {
        let [x, a, b, other] = [1, 2, 3, 4].map(output);
        assert_winners(
            vec![
                spend(a, confirmed(10), &[b, x]),
                spend(b, confirmed(11), &[a]),
                spend(other, confirmed(20), &[x]),
            ],
            &[other],
            1,
        );
    }

    #[test]
    fn two_branches_can_share_an_ancestor_without_forming_a_cycle() {
        let [x, parent, left, right, child] = [1, 2, 3, 4, 5].map(output);
        let second_output = OutPoint::new(parent.txid, 1);
        let pending = Pending { last_seen: Some(1) };
        assert_winners(
            vec![
                spend(parent, pending, &[x]),
                spend(left, pending, &[parent]),
                spend(right, pending, &[second_output]),
                spend(child, confirmed(10), &[left, right]),
            ],
            &[parent, left, right, child],
            1,
        );
    }

    #[test]
    fn incompatible_parents_reject_only_the_child() {
        let [x, a, b, child] = [1, 2, 3, 4].map(output);
        assert_winners(
            vec![
                spend(a, Pending { last_seen: Some(20) }, &[x]),
                spend(b, Pending { last_seen: Some(10) }, &[x]),
                spend(child, confirmed(15), &[a, b]),
            ],
            &[a],
            1,
        );
    }

    #[test]
    fn pending_child_does_not_refresh_its_parent_across_wallets() {
        use bdk_wallet::test_utils::{get_funded_wallet_wpkh, new_tx};
        use bitcoin::{Amount, TxIn, TxOut};

        let (mut first, funding) = get_funded_wallet_wpkh();
        let (mut second, _) = get_funded_wallet_wpkh();
        let script = first.peek_address(KeychainKind::External, 0).script_pubkey();
        let payment = |previous_output, sats| {
            let mut tx = new_tx(0);
            tx.input.push(TxIn { previous_output, ..Default::default() });
            tx.output.push(TxOut { value: Amount::from_sat(sats), script_pubkey: script.clone() });
            tx
        };

        let input = OutPoint::new(funding, 0);
        let parent = payment(input, 49_000);
        let parent_id = parent.compute_txid();
        let child = payment(OutPoint::new(parent_id, 0), 48_000);
        let replacement = payment(input, 47_000);
        let winner = replacement.compute_txid();
        first.apply_unconfirmed_txs([(parent, 10), (child, 30)]);
        second.apply_unconfirmed_txs([(replacement, 20)]);

        let check = |source: &Wallet| {
            let mut rows = [source, &second]
                .map(|wallet| (WalletMetadata::preview_new(), Some(Projection::extract(wallet))));

            for _ in 0..2 {
                let view = PortfolioView::build(&rows, 100);
                assert_eq!(view.summary.visible_total_sats, 47_000);
                assert_eq!(view.activity[0].txid.0, winner);
                rows.reverse();
            }
        };

        check(&first);

        // an evicted observation no longer outranks the replacement either
        let mut update = bdk_wallet::Update::default();
        update.tx_update.seen_ats.insert((parent_id, 25));
        update.tx_update.evicted_ats.insert((parent_id, 25));
        first.apply_update(update).unwrap();
        check(&first);
    }

    #[test]
    fn older_pending_parent_with_newer_child_loses_to_newer_replacement() {
        let [x, parent, child, replacement] = [1, 2, 3, 4].map(output);
        assert_winners(
            vec![
                spend(parent, Pending { last_seen: Some(10) }, &[x]),
                spend(child, Pending { last_seen: Some(30) }, &[parent]),
                spend(replacement, Pending { last_seen: Some(20) }, &[x]),
            ],
            &[replacement],
            1,
        );
    }

    #[test]
    fn uncontested_older_parent_allows_newer_child_to_beat_older_conflict() {
        let [x, y, parent, child, competitor] = [1, 2, 3, 4, 5].map(output);
        assert_winners(
            vec![
                spend(parent, Pending { last_seen: Some(10) }, &[x]),
                spend(child, Pending { last_seen: Some(30) }, &[parent, y]),
                spend(competitor, Pending { last_seen: Some(20) }, &[y]),
            ],
            &[parent, child],
            1,
        );
    }

    #[test]
    fn winning_pending_parent_unlocks_newer_child_over_contested_sibling() {
        let [x, y, parent, losing_parent, child, competitor] = [1, 2, 3, 4, 5, 6].map(output);
        assert_winners(
            vec![
                spend(parent, Pending { last_seen: Some(22) }, &[x]),
                spend(losing_parent, Pending { last_seen: Some(20) }, &[x]),
                spend(child, Pending { last_seen: Some(30) }, &[parent, y]),
                spend(competitor, Pending { last_seen: Some(25) }, &[y]),
            ],
            &[parent, child],
            1,
        );
    }

    #[test]
    fn cyclic_pending_ancestors_cannot_block_independent_pending_spend() {
        let [x, a, b, independent] = [1, 2, 3, 4].map(output);
        assert_winners(
            vec![
                spend(a, Pending { last_seen: Some(100) }, &[b, x]),
                spend(b, Pending { last_seen: Some(90) }, &[a]),
                spend(independent, Pending { last_seen: Some(10) }, &[x]),
            ],
            &[independent],
            1,
        );
    }

    #[test]
    fn mutual_pending_block_uses_priority_fallback_independently_of_wallet_order() {
        let [x, y, a, b, c, d] = [1, 2, 3, 4, 5, 6].map(output);
        assert_winners(
            vec![
                spend(a, Pending { last_seen: Some(20) }, &[x]),
                spend(b, Pending { last_seen: Some(10) }, &[y]),
                spend(c, Pending { last_seen: Some(30) }, &[b, x]),
                spend(d, Pending { last_seen: Some(40) }, &[a, y]),
            ],
            &[a, d],
            1,
        );
    }

    #[test]
    fn large_independent_pending_set_resolves_completely() {
        let count = 2_000u32;
        let payments: Vec<_> = (0..count)
            .map(|index| {
                let mut tx_bytes = [0u8; 32];
                tx_bytes[..4].copy_from_slice(&index.to_le_bytes());
                let mut input_bytes = [0u8; 32];
                input_bytes[..4].copy_from_slice(&index.to_le_bytes());
                input_bytes[4] = 1;
                Payment {
                    txid: Txid::from_byte_array(tx_bytes),
                    inputs: vec![OutPoint::new(Txid::from_byte_array(input_bytes), 0)],
                    position: Pending { last_seen: Some(u64::from(index)) },
                }
            })
            .collect();
        let rows = [(WalletMetadata::preview_new(), Some(Projection { coins: vec![], payments }))];
        assert_eq!(canonical_payments(&rows).len(), count as usize);
    }

    #[test]
    fn conflicts_use_height_then_observation_time_independently_of_wallet_order() {
        let first = Txid::from_byte_array([1; 32]);
        let second = Txid::from_byte_array([2; 32]);
        let shared = OutPoint::new(Txid::from_byte_array([3; 32]), 0);
        let row = |txid, position| {
            let payments = vec![Payment { txid, inputs: vec![shared], position }];
            (WalletMetadata::preview_new(), Some(Projection { coins: vec![], payments }))
        };

        let recent = Pending { last_seen: Some(200) };
        let early = Confirmed { height: 1, confirmed_at: 30 };
        let late = Confirmed { height: 2, confirmed_at: 40 };

        for (a, b, expected) in [
            (early, late, first),
            (recent, late, second),
            (recent, Pending { last_seen: Some(100) }, first),
            (recent, recent, second),
        ] {
            let mut rows = [row(first, a), row(second, b)];
            assert_eq!(canonical_payments(&rows).into_keys().collect::<Vec<_>>(), [expected]);
            rows.reverse();
            assert_eq!(canonical_payments(&rows).into_keys().collect::<Vec<_>>(), [expected]);
        }
    }
}
