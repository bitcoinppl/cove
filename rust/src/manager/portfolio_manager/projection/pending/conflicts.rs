//! Check contested inputs before walking a fallback candidate's complete package

use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};

use bitcoin::{OutPoint, Txid};

use super::super::test_support;
use super::PendingGraph;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct SummaryId(usize);

/// Only a fallback spend with unaccepted parents can need a conflict check
#[derive(Default)]
pub(crate) struct Conflicts {
    maps: Vec<OwnerMap>,
    live_refs: Vec<usize>,
    summaries: HashMap<Txid, Option<SummaryId>>,
    joins: HashMap<Vec<SummaryId>, SummaryId>,
    incompatible_by_summary: HashMap<SummaryId, HashSet<SummaryId>>,
    input_ids: HashMap<OutPoint, u32>,
}

impl PendingGraph<'_> {
    /// Return the first inconsistent ancestor so all its descendants can be rejected together
    pub(crate) fn check_package(&mut self, candidate: Txid) -> Result<(), Txid> {
        let Self { nodes, inputs, conflicts, .. } = self;

        // cycles have already been removed. Visit parents first without recursion
        let mut stack = vec![(candidate, false)];
        while let Some((id, expanded)) = stack.pop() {
            if conflicts.summaries.contains_key(&id) {
                continue;
            }

            let node = &nodes[&id];
            if !expanded {
                stack.push((id, true));
                stack.extend(
                    node.parents.iter().filter(|&p| nodes.contains_key(p)).map(|&p| (p, false)),
                );

                continue;
            }

            test_support::visit(node.parents.len() + node.tx.inputs.len());
            let mut roots: Vec<_> = node
                .parents
                .iter()
                .filter(|&p| nodes.contains_key(p))
                .filter_map(|p| conflicts.summaries[p])
                .collect();

            roots.sort_unstable_by_key(|&sid| (conflicts.owners(sid).len, sid));
            roots.dedup();

            if conflicts.incompatible(&roots) {
                return Err(id);
            }

            // live counts only decrease. An accepted owner removes every competing
            // spender, so its cached entries cannot invalidate a surviving package
            let own: Vec<_> = node
                .tx
                .inputs
                .iter()
                .filter(|&input| inputs[input].live_count > 1)
                .map(|&input| conflicts.input_id(input))
                .collect();

            if roots.is_empty() {
                if id != candidate {
                    let summary = (!own.is_empty()).then(|| {
                        let mut owners = OwnerMap::default();
                        for key in own {
                            owners.insert(key, id);
                        }
                        conflicts.push_map(owners)
                    });
                    conflicts.set_summary(id, summary);
                }

                continue;
            }

            // reuse an existing single root or cached multi-root join directly
            let existing = if roots.len() == 1 {
                Some(roots[0])
            } else {
                conflicts.joins.get(&roots).copied()
            };

            if let Some(joined) = existing {
                if own.iter().any(|&key| conflicts.owners(joined).get(key).is_some()) {
                    return Err(id);
                }

                if id != candidate {
                    let summary = if own.is_empty() {
                        joined
                    } else {
                        let mut owners = conflicts.owners(joined).clone();
                        for key in own {
                            owners.insert(key, id);
                        }
                        conflicts.push_map(owners)
                    };
                    conflicts.set_summary(id, Some(summary));
                }

                continue;
            }

            let join_key = (id != candidate).then(|| roots.clone());
            let base = roots.pop().expect("at least two roots");

            // a repeated invalid child can often fail on one input before a large join
            let merge_work: usize = roots.iter().map(|&sid| conflicts.owners(sid).len).sum();
            let check_first =
                !own.is_empty() && own.len().saturating_mul(roots.len() + 1) <= merge_work;

            if check_first
                && own.iter().any(|&key| {
                    conflicts.owners(base).get(key).is_some()
                        || roots.iter().any(|&sid| conflicts.owners(sid).get(key).is_some())
                })
            {
                return Err(id);
            }

            let extra = match conflicts.merge_smaller(base, &roots) {
                Ok(extra) => extra,
                Err((a, b)) => {
                    conflicts.incompatible_by_summary.entry(a).or_default().insert(b);
                    conflicts.incompatible_by_summary.entry(b).or_default().insert(a);
                    return Err(id);
                }
            };

            if !check_first
                && own.iter().any(|&key| {
                    conflicts.owners(base).get(key).is_some() || extra.contains_key(&key)
                })
            {
                return Err(id);
            }

            if let Some(join_key) = join_key {
                let joined = if extra.is_empty() {
                    base
                } else {
                    let mut joined_owners = conflicts.owners(base).clone();
                    for (key, owner) in extra {
                        joined_owners.insert(key, owner);
                    }
                    conflicts.push_map(joined_owners)
                };
                conflicts.joins.insert(join_key, joined);

                let summary = if own.is_empty() {
                    joined
                } else {
                    let mut owners = conflicts.owners(joined).clone();
                    for key in own {
                        owners.insert(key, id);
                    }
                    conflicts.push_map(owners)
                };
                conflicts.set_summary(id, Some(summary));
            }
        }

        Ok(())
    }
}

impl Conflicts {
    fn input_id(&mut self, input: OutPoint) -> u32 {
        let next = self.input_ids.len();
        *self
            .input_ids
            .entry(input)
            .or_insert_with(|| u32::try_from(next).expect("contested input count exceeds u32"))
    }

    fn owners(&self, sid: SummaryId) -> &OwnerMap {
        &self.maps[sid.0]
    }

    fn push_map(&mut self, owners: OwnerMap) -> SummaryId {
        let sid = SummaryId(self.maps.len());
        self.maps.push(owners);
        self.live_refs.push(0);
        sid
    }

    fn set_summary(&mut self, id: Txid, summary: Option<SummaryId>) {
        if let Some(sid) = summary {
            self.live_refs[sid.0] += 1;
        }
        let previous = self.summaries.insert(id, summary);
        debug_assert!(previous.is_none());
    }

    /// Release a resolved node and prune incompatibility links once no live node uses its summary
    pub(crate) fn remove(&mut self, id: Txid) {
        let Some(Some(sid)) = self.summaries.remove(&id) else { return };
        self.live_refs[sid.0] -= 1;
        if self.live_refs[sid.0] != 0 {
            return;
        }

        let Some(peers) = self.incompatible_by_summary.remove(&sid) else { return };
        for peer in peers {
            if let Some(others) = self.incompatible_by_summary.get_mut(&peer) {
                others.remove(&sid);
                if others.is_empty() {
                    self.incompatible_by_summary.remove(&peer);
                }
            }
        }
    }

    fn incompatible(&self, roots: &[SummaryId]) -> bool {
        test_support::visit(roots.len());
        if !roots.iter().any(|sid| self.incompatible_by_summary.contains_key(sid)) {
            return false;
        }

        let root_set: HashSet<_> = roots.iter().copied().collect();

        for sid in roots {
            test_support::visit(1);
            let Some(peers) = self.incompatible_by_summary.get(sid) else { continue };
            let (smaller, larger) =
                if peers.len() < roots.len() { (peers, &root_set) } else { (&root_set, peers) };

            if smaller.iter().any(|peer| {
                test_support::visit(1);
                larger.contains(peer)
            }) {
                return true;
            }
        }

        false
    }

    /// Compare each smaller map against the largest and the other inputs seen so far
    fn merge_smaller(
        &self,
        base: SummaryId,
        roots: &[SummaryId],
    ) -> Result<HashMap<u32, Txid>, (SummaryId, SummaryId)> {
        let mut sources = HashMap::new();

        for &root in roots {
            for (key, owner) in self.owners(root).iter() {
                let (other, previous) = if let Some(previous) = self.owners(base).get(key) {
                    (base, previous)
                } else if let Some(&source) = sources.get(&key) {
                    source
                } else {
                    sources.insert(key, (root, owner));
                    continue;
                };

                // two branches can refer to the very same spender in a diamond
                if previous != owner {
                    return Err((other, root));
                }
            }
        }

        Ok(sources.into_iter().map(|(key, (_, owner))| (key, owner)).collect())
    }
}

/// Dense input IDs separate near the root when read two low bits at a time
#[derive(Clone, Default)]
struct OwnerMap {
    root: Option<Rc<TrieNode>>,
    len: usize,
}

#[derive(Clone)]
enum TrieNode {
    Leaf { key: u32, owner: Txid },
    Branch([Option<Rc<TrieNode>>; 4]),
}

impl TrieNode {
    fn shared(self) -> Rc<Self> {
        test_support::allocate(1);
        Rc::new(self)
    }

    fn index(key: u32, shift: u32) -> usize {
        ((key >> shift) & 3) as usize
    }
}

impl OwnerMap {
    fn get(&self, key: u32) -> Option<Txid> {
        let mut current = self.root.as_deref();
        let mut shift = 0;

        while let Some(node) = current {
            test_support::visit(1);
            match node {
                TrieNode::Leaf { key: stored, owner } => return (*stored == key).then_some(*owner),
                TrieNode::Branch(children) => {
                    current = children[TrieNode::index(key, shift)].as_deref();
                    shift += 2;
                }
            }
        }

        None
    }

    fn insert(&mut self, key: u32, owner: Txid) {
        let mut slot = &mut self.root;
        let mut shift = 0;

        loop {
            test_support::visit(1);
            let Some(node) = slot else {
                *slot = Some(TrieNode::Leaf { key, owner }.shared());
                self.len += 1;
                return;
            };

            // distinct keys diverge within sixteen branches. Keep the old leaf shared
            if let TrieNode::Leaf { key: old, owner: previous } = node.as_ref() {
                if *old == key {
                    debug_assert_eq!(*previous, owner);
                    return;
                }

                let mut children: [Option<Rc<TrieNode>>; 4] = Default::default();
                children[TrieNode::index(*old, shift)] = Some(Rc::clone(node));
                *node = TrieNode::Branch(children).shared();
            }

            // only the insertion path can need copies of shared branches
            test_support::allocate(usize::from(Rc::strong_count(node) > 1));
            let TrieNode::Branch(children) = Rc::make_mut(node) else {
                unreachable!("a colliding leaf has been split");
            };

            slot = &mut children[TrieNode::index(key, shift)];
            shift += 2;
        }
    }

    fn iter(&self) -> impl Iterator<Item = (u32, Txid)> {
        let mut stack: Vec<_> = self.root.as_deref().into_iter().collect();
        std::iter::from_fn(move || {
            while let Some(node) = stack.pop() {
                test_support::visit(1);
                match node {
                    TrieNode::Leaf { key, owner } => return Some((*key, *owner)),
                    TrieNode::Branch(children) => {
                        stack.extend(children.iter().filter_map(Option::as_deref))
                    }
                }
            }

            None
        })
    }
}

#[cfg(test)]
mod tests {
    use bitcoin::{Txid, hashes::Hash as _};

    use super::OwnerMap;

    #[test]
    fn keys_that_differ_only_in_the_top_bits_keep_independent_snapshots() {
        let [a, b, c] = [1, 2, 3].map(|byte| Txid::from_byte_array([byte; 32]));
        let mut first = OwnerMap::default();
        first.insert(0, a);
        first.insert(1 << 30, b);

        let mut second = first.clone();
        second.insert(1 << 31, c);

        assert_eq!(first.get(1 << 31), None);
        assert_eq!(first.get(1 << 30), Some(b));
        assert_eq!(second.get(1 << 31), Some(c));
        assert_eq!(second.get(0), Some(a));
        assert_eq!(second.len, 3);

        let mut entries: Vec<_> = second.iter().collect();
        entries.sort_unstable();
        assert_eq!(entries, [(0, a), (1 << 30, b), (1 << 31, c)]);
    }
}
