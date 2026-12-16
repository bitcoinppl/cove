//! Fee groups for a dependency graph, ordered from first to last to clear

use std::{collections::VecDeque, sync::Arc};

use bitcoin::FeeRate;

use super::{MAX_ANCESTORS, Package};

/// One pending transaction and the indices of its distinct pending inputs' transactions
#[derive(Debug)]
pub(crate) struct Entry {
    pub(crate) cost: Package,
    pub(crate) parents: Vec<usize>,
}

/// Groups that can confirm separately, in decreasing order of fee rate
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MiningFees(Arc<[Package]>);

impl MiningFees {
    /// Partition the pending graph into independently mineable groups
    pub(crate) fn new(entries: &[Entry]) -> Self {
        let mut groups = Vec::new();
        let mut work = vec![(0..entries.len()).collect::<Vec<_>>()];

        while let Some(ids) = work.pop() {
            if ids.is_empty() {
                continue;
            }

            let total =
                ids.iter().map(|&id| entries[id].cost).fold(Package::default(), Package::plus);
            let remaining = unfunded_at_average(entries, &ids, total);
            let (slow, fast): (Vec<_>, Vec<_>) = ids.into_iter().partition(|&id| remaining[id]);
            if slow.is_empty() {
                groups.push(total);
            } else {
                work.push(slow);
                work.push(fast);
            }
        }

        Self(groups.into())
    }

    /// Only the deficit of groups that cannot already clear this target needs funding
    pub(crate) fn at_target(&self, rate: FeeRate) -> Package {
        self.0
            .iter()
            .copied()
            .filter(|group| {
                u128::from(group.fee.to_sat()) * 250
                    < u128::from(rate.to_sat_per_kwu()) * u128::from(group.vbytes)
            })
            .fold(Package::default(), Package::plus)
    }

    /// Include the proposed last spend only with groups that slow it down
    pub(crate) fn effective(&self, mut last: Package) -> Package {
        for group in self.0.iter().rev() {
            if last.vbytes > 0 && group.scaled_fee(last) >= last.scaled_fee(*group) {
                break;
            }

            last = last.plus(*group);
        }

        last
    }
}

impl Package {
    fn plus(self, other: Self) -> Self {
        Self { fee: self.fee + other.fee, vbytes: self.vbytes + other.vbytes }
    }

    fn scaled_fee(self, other: Self) -> u128 {
        u128::from(self.fee.to_sat()) * u128::from(other.vbytes)
    }
}

/// Split at the group's average rate. The largest deficit left after an independently
/// mineable prefix separates the slower transactions from the faster ones. Each split
/// removes at least one transaction from both subproblems, so at most 24 splits
fn unfunded_at_average(entries: &[Entry], ids: &[usize], total: Package) -> [bool; N] {
    let mut flow = FeeFlow::default();

    for &id in ids {
        let entry = &entries[id];
        let needed = total.scaled_fee(entry.cost);
        let paid = entry.cost.scaled_fee(total);
        if needed > paid {
            flow.0[SOURCE][id] = needed - paid;
        } else {
            flow.0[id][SINK] = paid - needed;
        }

        // a deficit left on a parent also holds back every descendant
        for &parent in &entry.parents {
            if ids.contains(&parent) {
                flow.0[parent][id] = u128::MAX;
            }
        }
    }

    flow.unfunded()
}

const SOURCE: usize = MAX_ANCESTORS;
const SINK: usize = SOURCE + 1;
const N: usize = SINK + 1;

/// Residual capacities of a minimum cut, bounded to 25 transactions and two endpoints
#[derive(Default)]
struct FeeFlow([[u128; N]; N]);

impl FeeFlow {
    /// Breadth-first augmenting paths let descendants fund shared parents without
    /// counting a satoshi twice or enumerating every subset of the graph
    fn unfunded(&mut self) -> [bool; N] {
        loop {
            let mut previous = [None; N];
            previous[SOURCE] = Some(SOURCE);
            let mut queue = VecDeque::from([SOURCE]);

            while let Some(from) = queue.pop_front() {
                for (to, &capacity) in self.0[from].iter().enumerate() {
                    if capacity > 0 && previous[to].is_none() {
                        previous[to] = Some(from);
                        queue.push_back(to);
                    }
                }
            }

            if previous[SINK].is_none() {
                return previous.map(|vertex| vertex.is_some());
            }

            let mut amount = u128::MAX;
            let mut to = SINK;
            while to != SOURCE {
                let from = previous[to].expect("path reaches the source");
                amount = amount.min(self.0[from][to]);
                to = from;
            }

            let mut to = SINK;
            while to != SOURCE {
                let from = previous[to].expect("path reaches the source");
                self.0[from][to] -= amount;
                self.0[to][from] += amount;
                to = from;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::Amount;

    fn cost(sats: u64, vbytes: u64) -> Package {
        Package { fee: Amount::from_sat(sats), vbytes }
    }

    #[test]
    fn pricing_matches_every_mineable_prefix_of_a_branched_package() {
        // both branches share an expensive dependency; neither branch may use the other's fee twice
        let graph = [
            Entry { cost: cost(900, 100), parents: vec![] },
            Entry { cost: cost(50, 200), parents: vec![] },
            Entry { cost: cost(450, 80), parents: vec![0, 1] },
            Entry { cost: cost(600, 90), parents: vec![1] },
            Entry { cost: cost(300, 95), parents: vec![2] },
            Entry { cost: cost(100, 110), parents: vec![3, 4] },
        ];
        let mining = MiningFees::new(&graph);

        // a six-transaction oracle only: production must handle 25 without subset enumeration
        let mut remaining = Vec::new();
        for mask in 0..(1 << graph.len()) {
            let mined = |id: usize| mask & (1 << id) != 0;
            if graph
                .iter()
                .enumerate()
                .any(|(id, entry)| mined(id) && entry.parents.iter().any(|&parent| !mined(parent)))
            {
                continue;
            }

            let rest = graph
                .iter()
                .enumerate()
                .filter(|(id, _)| !mined(*id))
                .map(|(_, entry)| entry.cost)
                .fold(Package::default(), Package::plus);
            remaining.push(rest);
        }

        for step in 1..=100 {
            let rate = FeeRate::from_sat_per_kwu(step * 25);
            let required = |group: &Package| group.required_fee(rate, 110).unwrap();
            assert_eq!(
                required(&mining.at_target(rate)),
                remaining.iter().map(required).max().unwrap()
            );
        }

        for sats in [150, 275, 320, 450, 1_200] {
            let original = cost(sats, 110);
            let effective = mining.effective(original);
            for rest in &remaining {
                let other = rest.plus(original);
                assert!(effective.scaled_fee(other) <= other.scaled_fee(effective));
            }
        }
    }

    #[test]
    fn a_full_chain_can_clear_one_group_at_a_time() {
        let entries = (0..MAX_ANCESTORS)
            .map(|id| Entry {
                cost: cost(100 * (MAX_ANCESTORS - id) as u64, 100),
                parents: id.checked_sub(1).into_iter().collect(),
            })
            .collect::<Vec<_>>();
        let mining = MiningFees::new(&entries);

        assert_eq!(mining.effective(Package::default()), cost(100, 100));
        assert_eq!(mining.at_target(FeeRate::from_sat_per_vb_u32(3)), cost(300, 200));
        assert_eq!(mining.at_target(FeeRate::from_sat_per_vb_u32(26)), cost(32_500, 2_500));
    }
}
