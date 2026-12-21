//! Pure BDK reads and portfolio accounting in satoshis

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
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

    let mut spenders = HashMap::new();
    let mut children: HashMap<Txid, Vec<Txid>> = HashMap::new();
    let mut discarded = Vec::new();

    for &tx in payments.values() {
        for input in &tx.inputs {
            children.entry(input.txid).or_default().push(tx.txid);
            let winner = spenders.entry(*input).or_insert(tx);
            if winner.txid == tx.txid {
                continue;
            }

            if tx.priority() > winner.priority() {
                discarded.push(winner.txid);
                *winner = tx;
            } else {
                discarded.push(tx.txid);
            }
        }
    }

    // a child cannot keep an output of a discarded transaction alive
    while let Some(id) = discarded.pop() {
        if payments.remove(&id).is_some()
            && let Some(descendants) = children.remove(&id)
        {
            discarded.extend(descendants);
        }
    }

    payments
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
                ChainPosition::Unconfirmed { last_seen, .. } => {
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

    use super::{
        PortfolioPosition::{Confirmed, Pending},
        *,
    };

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
