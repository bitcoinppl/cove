//! Replacement checks for incremental wallet updates

use std::{
    collections::{HashMap, HashSet},
    ops::{Deref, DerefMut},
};

use bdk_wallet::{
    Update,
    chain::{ConfirmationBlockTime, TxGraph, local_chain::LocalChain},
};
use bitcoin::Txid;
use eyre::Result;

use super::WalletActor;
use crate::wallet::{Wallet, WalletError};

/// Keep the conflict index with the exact wallet it describes, including across reloads
#[derive(Debug)]
pub(crate) struct ActorWallet {
    inner: Wallet,
    conflicts: Option<ConflictIndex>,
}

impl From<Wallet> for ActorWallet {
    fn from(inner: Wallet) -> Self {
        Self { inner, conflicts: None }
    }
}

impl Deref for ActorWallet {
    type Target = Wallet;

    fn deref(&self) -> &Wallet {
        &self.inner
    }
}

impl DerefMut for ActorWallet {
    fn deref_mut(&mut self) -> &mut Wallet {
        // unrestricted writes can replace the entire graph, even on a failed address switch
        self.conflicts = None;
        &mut self.inner
    }
}

impl ActorWallet {
    /// Persisting clears staged changes without changing the graph
    pub(crate) fn persist(&mut self) -> Result<(), WalletError> {
        self.inner.persist()
    }

    /// Return the updated chain only when a replacement is possible
    pub(crate) fn replacement_preview(&mut self, update: &Update) -> Result<Option<LocalChain>> {
        let bdk = &self.inner.bdk;
        let graph = bdk.tx_graph();
        let conflicts = self.conflicts.get_or_insert_with(|| ConflictIndex::new(graph));
        let mut chain = bdk.local_chain().clone();

        // even an extension can make a previously unknown anchor valid
        if let Some(tip) = &update.chain {
            let changes = chain.apply_update(tip.clone())?;
            if changes.blocks.keys().any(|height| conflicts.heights.contains(height)) {
                return Ok(Some(chain));
            }
        }

        Ok(conflicts.affected_by(graph, update).then_some(chain))
    }
}

impl WalletActor {
    /// Make required locks durable before staging any replacement in the live wallet
    pub(crate) fn commit_graph_update(
        &mut self,
        update: Update,
        persist: impl FnOnce(&mut ActorWallet) -> Result<(), WalletError>,
    ) -> Result<()> {
        if let Some(chain) = self.wallet.replacement_preview(&update)? {
            let replacements = self.prepare_replacements(&update, &chain)?;
            self.wallet.bdk.apply_update(update)?;

            // after a restart the persisted replacements will already be listed
            self.carry_replacement_labels(replacements);
        } else {
            // this update preserves both the conflict set and its anchor heights
            self.wallet.inner.bdk.apply_update(update)?;
        }

        persist(&mut self.wallet)?;
        Ok(())
    }
}

/// BDK selects ancestors of a canonical transaction and excludes descendants of its
/// conflicts. Only a conflicting spender or its descendants can select a side
#[derive(Debug, Default)]
struct ConflictIndex {
    transactions: HashSet<Txid>,
    heights: HashSet<u32>,
}

impl ConflictIndex {
    fn new(graph: &TxGraph<ConfirmationBlockTime>) -> Self {
        let mut index = Self::default();
        for node in graph.full_txs() {
            if node.tx.input.iter().any(|input| graph.outspends(input.previous_output).len() > 1)
                && index.transactions.insert(node.txid)
            {
                graph
                    .walk_descendants(node.txid, |_, id| {
                        index.transactions.insert(id).then_some(())
                    })
                    .run_until_finished();
            }
        }

        for id in &index.transactions {
            if let Some(anchors) = graph.all_anchors().get(id) {
                index.heights.extend(anchors.iter().map(|a| a.block_id.height));
            }
        }

        index
    }

    fn affected_by(&self, graph: &TxGraph<ConfirmationBlockTime>, update: &Update) -> bool {
        let changes = &update.tx_update;

        // repeat scans report the same history. BDK unions anchors and uses only
        // the greatest sighting and eviction times for canonical selection
        if changes.anchors.iter().any(|(anchor, id)| {
            self.transactions.contains(id)
                && !graph.all_anchors().get(id).is_some_and(|known| known.contains(anchor))
        }) || changes.seen_ats.iter().any(|&(id, time)| {
            self.transactions.contains(&id)
                && graph
                    .get_tx_node(id)
                    .and_then(|node| node.last_seen)
                    .is_none_or(|last| time > last)
        }) || changes.evicted_ats.iter().any(|&(id, time)| {
            self.transactions.contains(&id)
                && graph.get_last_evicted(id).is_none_or(|last| time > last)
        }) {
            return true;
        }

        let mut spenders = HashMap::new();
        for tx in &changes.txs {
            let id = tx.compute_txid();
            if graph.get_tx(id).is_some() {
                // another witness for the same transaction cannot change its inputs
                continue;
            }

            for input in &tx.input {
                let point = input.previous_output;
                if point.is_null() {
                    continue;
                }

                // the first new edge into a conflict's descendants also covers a
                // missing parent arriving after its children, in any batch order
                if self.transactions.contains(&point.txid)
                    || !graph.outspends(point).is_empty()
                    || spenders.insert(point, id).is_some_and(|other| other != id)
                {
                    return true;
                }
            }
        }

        false
    }
}
