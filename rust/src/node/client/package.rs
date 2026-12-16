//! Exact pending ancestry for a proposed spend, scoped to one node lookup

mod mining;

use std::collections::{BTreeSet, HashMap};

use super::{NodeClient, NodeClientBackend};
use bitcoin::{Amount, FeeRate, OutPoint, Transaction, Txid};
use mining::Entry;
pub(crate) use mining::MiningFees;

const MAX_ANCESTORS: usize = 25;

#[derive(Debug, thiserror::Error)]
pub(crate) enum PackageError {
    #[error("The node could not verify all pending transactions. Refresh and try again.")]
    Unknown,
    #[error("This payment depends on more than 25 pending transactions. Wait for a confirmation.")]
    TooMany,
    #[error(transparent)]
    Node(#[from] super::Error),
}

#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub(crate) struct Package {
    pub(crate) fee: Amount,
    pub(crate) vbytes: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) struct ResolvedPackage {
    pub(crate) totals: Package,
    pub(crate) pending: BTreeSet<Txid>,
}

impl Package {
    /// Charge only the shortfall, rounding once over the combined virtual size
    pub(crate) fn required_fee(self, target: FeeRate, child_vbytes: u64) -> Option<Amount> {
        let total = target.fee_vb(self.vbytes.checked_add(child_vbytes)?)?;
        Some(total.checked_sub(self.fee).unwrap_or(Amount::ZERO))
    }
}

/// Only full membership is persisted with a draft. Pricing selects groups at each target
#[derive(Debug, Default, Clone)]
pub(crate) struct PackageGraph {
    pub(crate) membership: ResolvedPackage,
    pub(crate) mining: MiningFees,
}

/// What the node established about a transaction and its inputs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PackageStatus {
    Confirmed,
    Pending,
    AllInputsConfirmed,
    PendingInputs,
}

#[derive(Clone, Copy)]
enum Lookup {
    Status(OutPoint),
    ConfirmedPrevout(OutPoint),
}

impl Lookup {
    fn outpoint(self) -> OutPoint {
        match self {
            Self::Status(outpoint) | Self::ConfirmedPrevout(outpoint) => outpoint,
        }
    }
}

impl NodeClient {
    async fn lookup_status(
        &self,
        id: Txid,
        output: &bitcoin::TxOut,
    ) -> Result<PackageStatus, PackageError> {
        self.on_route(async {
            match &self.backend {
                NodeClientBackend::Esplora(client) => client.package_status(id).await,
                NodeClientBackend::Electrum(client) => {
                    client.package_status(id, output.script_pubkey.clone()).await
                }
            }
        })
        .await?
        .ok_or(PackageError::Unknown)
    }

    /// Resolve the union of pending ancestors without treating missing history as confirmed
    pub(crate) async fn package(&self, roots: Vec<OutPoint>) -> Result<PackageGraph, PackageError> {
        let mut known = HashMap::<Txid, (Transaction, PackageStatus)>::new();
        let mut pending = BTreeSet::new();
        let mut work = roots.into_iter().map(Lookup::Status).collect::<Vec<_>>();

        while let Some(lookup) = work.pop() {
            let outpoint = lookup.outpoint();
            let id = outpoint.txid;
            if let Some((tx, status)) = known.get(&id) {
                tx.output.get(outpoint.vout as usize).ok_or(PackageError::Unknown)?;
                if matches!(lookup, Lookup::ConfirmedPrevout(_))
                    && *status != PackageStatus::Confirmed
                {
                    return Err(PackageError::Unknown);
                }

                continue;
            }

            let tx = self
                .get_transaction(id)
                .await?
                .filter(|tx| tx.compute_txid() == id)
                .ok_or(PackageError::Unknown)?;
            let output = tx.output.get(outpoint.vout as usize).ok_or(PackageError::Unknown)?;
            let status = match lookup {
                Lookup::ConfirmedPrevout(_) => PackageStatus::Confirmed,
                Lookup::Status(_) => self.lookup_status(id, output).await?,
            };

            if status != PackageStatus::Confirmed {
                pending.insert(id);
                if pending.len() > MAX_ANCESTORS {
                    return Err(PackageError::TooMany);
                }

                // Electrum height zero proves input confirmation, not the input values
                work.extend(tx.input.iter().map(|input| match status {
                    PackageStatus::AllInputsConfirmed => {
                        Lookup::ConfirmedPrevout(input.previous_output)
                    }
                    _ => Lookup::Status(input.previous_output),
                }));
            }

            known.insert(id, (tx, status));
        }

        let mut totals = Package::default();
        let mut entries = Vec::with_capacity(pending.len());
        let indices =
            pending.iter().enumerate().map(|(index, &id)| (id, index)).collect::<HashMap<_, _>>();

        for id in &pending {
            let (tx, status) = &known[id];
            let mut fee = Amount::ZERO;
            let mut parents = BTreeSet::new();
            for input in &tx.input {
                let prev = input.previous_output;
                let value = known[&prev.txid].0.output[prev.vout as usize].value;
                fee = fee.checked_add(value).ok_or(PackageError::Unknown)?;
                if let Some(&parent) = indices.get(&prev.txid) {
                    parents.insert(parent);
                }
            }

            // a -1 reply followed by all confirmed parents is not one coherent snapshot
            if *status == PackageStatus::PendingInputs && parents.is_empty() {
                return Err(PackageError::Unknown);
            }

            for output in &tx.output {
                fee = fee.checked_sub(output.value).ok_or(PackageError::Unknown)?;
            }

            let cost = Package { fee, vbytes: tx.vsize() as u64 };
            totals.fee = totals
                .fee
                .checked_add(fee)
                .filter(|fee| *fee <= Amount::MAX_MONEY)
                .ok_or(PackageError::Unknown)?;
            totals.vbytes += cost.vbytes;
            entries.push(Entry { cost, parents: parents.into_iter().collect() });
        }

        Ok(PackageGraph {
            membership: ResolvedPackage { totals, pending },
            mining: MiningFees::new(&entries),
        })
    }
}
