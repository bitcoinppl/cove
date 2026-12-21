//! Check contested inputs before walking a fallback candidate's complete package

use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};

use bitcoin::{OutPoint, Txid};

use super::super::test_support;
use super::PendingGraph;

enum AncestorSummary {
    Empty,
    Alias(Txid),
    Owned(OwnerMap),
}

/// Only a fallback spend with unaccepted parents can need a conflict check
#[derive(Default)]
pub(crate) struct Conflicts {
    summaries: HashMap<Txid, AncestorSummary>,
    incompatible_by_root: HashMap<Txid, HashSet<Txid>>,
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
                .filter_map(|p| match conflicts.summaries[p] {
                    AncestorSummary::Empty => None,
                    AncestorSummary::Alias(root) => nodes.contains_key(&root).then_some(root),
                    AncestorSummary::Owned(_) => Some(*p),
                })
                .collect();

            roots.sort_unstable_by_key(|root| (conflicts.owners(root).len, *root));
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

            let Some(base) = roots.pop() else {
                if id != candidate {
                    let mut owners = OwnerMap::default();
                    for key in own {
                        owners.insert(key, id);
                    }

                    let summary = if owners.len == 0 {
                        AncestorSummary::Empty
                    } else {
                        AncestorSummary::Owned(owners)
                    };

                    conflicts.summaries.insert(id, summary);
                }

                continue;
            };

            // a repeated invalid child can often fail on one input before a large join
            let merge_work: usize = roots.iter().map(|root| conflicts.owners(root).len).sum();
            let check_first =
                !own.is_empty() && own.len().saturating_mul(roots.len() + 1) <= merge_work;

            if check_first
                && own.iter().any(|&key| {
                    conflicts.owners(&base).get(key).is_some()
                        || roots.iter().any(|root| conflicts.owners(root).get(key).is_some())
                })
            {
                return Err(id);
            }

            let mut extra = match conflicts.merge_smaller(base, &roots) {
                Ok(extra) => extra,
                Err((a, b)) => {
                    conflicts.incompatible_by_root.entry(a).or_default().insert(b);
                    conflicts.incompatible_by_root.entry(b).or_default().insert(a);
                    return Err(id);
                }
            };

            for key in own {
                if !check_first
                    && (conflicts.owners(&base).get(key).is_some() || extra.contains_key(&key))
                {
                    return Err(id);
                }

                extra.insert(key, id);
            }

            if id != candidate {
                let summary = conflicts.extend(base, extra);
                conflicts.summaries.insert(id, summary);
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

    fn owners(&self, root: &Txid) -> &OwnerMap {
        let AncestorSummary::Owned(owners) = &self.summaries[root] else {
            unreachable!("aliases point directly to an owner map");
        };

        owners
    }

    /// Release a resolved root and its links without leaving empty peer sets
    pub(crate) fn remove(&mut self, id: Txid) {
        self.summaries.remove(&id);
        let Some(peers) = self.incompatible_by_root.remove(&id) else { return };

        for peer in peers {
            if let Some(others) = self.incompatible_by_root.get_mut(&peer) {
                others.remove(&id);
                if others.is_empty() {
                    self.incompatible_by_root.remove(&peer);
                }
            }
        }
    }

    fn incompatible(&self, roots: &[Txid]) -> bool {
        test_support::visit(roots.len());
        if !roots.iter().any(|id| self.incompatible_by_root.contains_key(id)) {
            return false;
        }

        let root_set: HashSet<_> = roots.iter().copied().collect();

        for id in roots {
            test_support::visit(1);
            let Some(peers) = self.incompatible_by_root.get(id) else { continue };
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
        base: Txid,
        roots: &[Txid],
    ) -> Result<HashMap<u32, Txid>, (Txid, Txid)> {
        let mut sources = HashMap::new();

        for &root in roots {
            for (key, owner) in self.owners(&root).iter() {
                let (other, previous) = if let Some(previous) = self.owners(&base).get(key) {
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

    fn extend(&self, base: Txid, extra: HashMap<u32, Txid>) -> AncestorSummary {
        if extra.is_empty() {
            return AncestorSummary::Alias(base);
        }

        let mut owners = self.owners(&base).clone();

        for (key, owner) in extra {
            owners.insert(key, owner);
        }

        AncestorSummary::Owned(owners)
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
