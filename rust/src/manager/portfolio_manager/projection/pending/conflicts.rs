//! Check contested inputs before walking a fallback candidate's complete package

use std::collections::{HashMap, HashSet};

use bitcoin::{OutPoint, Txid};
use itertools::Itertools as _;

use super::super::test_support;
use super::PendingGraph;

type Owners = HashMap<OutPoint, Txid>;

enum AncestorSummary {
    Empty,
    Alias(Txid),
    Owned(Owners),
}

/// Only a fallback spend with unaccepted parents can need a conflict check
#[derive(Default)]
pub(crate) struct Conflicts {
    summaries: HashMap<Txid, AncestorSummary>,
    incompatible_pairs: HashSet<(Txid, Txid)>,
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

            roots.sort_unstable_by_key(|root| (conflicts.owners(root).len(), *root));
            roots.dedup();

            if !conflicts.incompatible_pairs.is_empty()
                && roots
                    .iter()
                    .copied()
                    .tuple_combinations()
                    .any(|(a, b)| conflicts.incompatible_pairs.contains(&pair(a, b)))
            {
                return Err(id);
            }

            // live counts only decrease. An accepted owner removes every competing
            // spender, so its cached entries cannot invalidate a surviving package
            let contested = node.tx.inputs.iter().filter(|&input| inputs[input].live_count > 1);

            let Some(base) = roots.pop() else {
                if id != candidate {
                    let own: Owners = contested.map(|&input| (input, id)).collect();
                    let summary = if own.is_empty() {
                        AncestorSummary::Empty
                    } else {
                        AncestorSummary::Owned(own)
                    };

                    conflicts.summaries.insert(id, summary);
                }

                continue;
            };

            let Some(mut extra) = conflicts.merge_smaller(base, &roots) else { return Err(id) };

            for &input in contested {
                if conflicts.owners(&base).contains_key(&input) || extra.contains_key(&input) {
                    return Err(id);
                }

                extra.insert(input, id);
            }

            if id != candidate {
                let single_use = nodes[&base].live_children == 1 && node.parents.contains(&base);
                let summary = conflicts.extend(base, extra, single_use);
                conflicts.summaries.insert(id, summary);
            }
        }

        Ok(())
    }
}

impl Conflicts {
    fn owners(&self, root: &Txid) -> &Owners {
        let AncestorSummary::Owned(owners) = &self.summaries[root] else {
            unreachable!("aliases point directly to an owner map");
        };

        owners
    }

    /// Compare each smaller map against the largest and the other inputs seen so far
    fn merge_smaller(&mut self, base: Txid, roots: &[Txid]) -> Option<Owners> {
        let mut sources = HashMap::new();

        for &root in roots {
            test_support::visit(self.owners(&root).len());
            for (&input, &owner) in self.owners(&root) {
                let other = if self.owners(&base).contains_key(&input) {
                    base
                } else if let Some(&source) = sources.get(&input) {
                    source
                } else {
                    sources.insert(input, root);
                    continue;
                };

                // two branches can refer to the very same spender in a diamond
                if self.owners(&other)[&input] != owner {
                    self.incompatible_pairs.insert(pair(other, root));
                    return None;
                }
            }
        }

        Some(sources.into_iter().map(|(input, root)| (input, self.owners(&root)[&input])).collect())
    }

    fn extend(&mut self, base: Txid, extra: Owners, single_use: bool) -> AncestorSummary {
        // move the map along a contested chain so we never copy every prefix
        let mut owners = if single_use {
            let Some(AncestorSummary::Owned(owners)) = self.summaries.remove(&base) else {
                unreachable!("only a summary root can be moved");
            };

            owners
        } else if extra.is_empty() {
            return AncestorSummary::Alias(base);
        } else {
            let parent = self.owners(&base);
            test_support::visit(parent.len());
            parent.clone()
        };

        test_support::visit(extra.len());
        owners.extend(extra);
        AncestorSummary::Owned(owners)
    }
}

fn pair(a: Txid, b: Txid) -> (Txid, Txid) {
    (a.min(b), a.max(b))
}
