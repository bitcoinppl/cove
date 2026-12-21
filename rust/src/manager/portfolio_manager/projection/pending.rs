//! Pending spends compete by their own observations and claim their ancestors together

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet},
};

use bitcoin::{OutPoint, Txid};

use super::{Candidate, PaymentPackage, PortfolioPosition, Priority};
use conflicts::Conflicts;

mod conflicts;

/// Select only observed spends whose observed ancestors have already won
pub(crate) fn resolve_pending_payments(
    payments: &HashMap<Txid, Candidate>,
    accepted: &mut HashMap<Txid, PortfolioPosition>,
    rejected: &mut HashSet<Txid>,
    claimed_inputs: &mut HashSet<OutPoint>,
) {
    let mut graph = PendingGraph::new(payments, accepted, rejected, claimed_inputs);
    let mut package = PaymentPackage::default();

    while let Some(id) = graph.next_candidate() {
        let node = &graph.nodes[&id];
        let mut losers = Vec::new();
        let mut progress = Vec::new();

        if node.remaining_parents == 0 {
            // duplicate, rejected and already claimed inputs were removed before selection
            accepted.insert(id, node.tx.direct.expect("only observed payments can be ready"));
            graph.accept(id, &mut progress);
            graph.claim(payments[&id].inputs.iter().copied(), claimed_inputs, &mut losers);
        } else {
            // a dominant package already owns every input of every unobserved ancestor
            if node.missing_wins != 0
                && let Err(invalid) = graph.check_package(id)
            {
                graph.reject(vec![invalid], rejected);
                continue;
            }

            if !package.collect(&payments[&id], payments, accepted, rejected, claimed_inputs) {
                // leave other branches eligible if collection adds a stricter check
                graph.reject(vec![id], rejected);
                continue;
            }

            for (member, tx) in package.payments.drain() {
                debug_assert!(member == id || tx.direct.is_none());
                let position = tx.direct.unwrap_or(PortfolioPosition::Pending { last_seen: None });
                accepted.insert(member, position);
                graph.accept(member, &mut progress);
            }

            graph.claim(package.inputs.drain(), claimed_inputs, &mut losers);
        }

        graph.reject(losers, rejected);
        graph.propagate(progress);
    }

    debug_assert!(graph.nodes.is_empty());
}

struct Node<'a> {
    tx: &'a Candidate<'a>,
    parents: Vec<Txid>,
    children: Vec<Txid>,
    live_children: usize,
    remaining_parents: usize,
    // a child must wait for observed parents even through unobserved intermediates
    unready_parents: usize,
    // one per contested input or unobserved parent whose package is still contested
    missing_wins: usize,
}

#[derive(Default)]
struct InputQueue {
    spenders: Vec<Txid>,
    top: usize,
    live_count: usize,
    winner: Option<Txid>,
}

impl InputQueue {
    /// Return a new winner only when a surviving spender gains this input
    fn advance(&mut self, nodes: &HashMap<Txid, Node>) -> Option<Txid> {
        while let Some(&id) = self.spenders.get(self.top) {
            if let Some(node) = nodes.get(&id) {
                // conflicting unobserved parents must defer to their observed children
                let winner = (node.tx.direct.is_some() || self.live_count == 1).then_some(id);
                if self.winner == winner {
                    return None;
                }

                self.winner = winner;
                return winner;
            }

            self.top += 1;
        }

        self.winner = None;
        None
    }
}

#[derive(Default)]
struct PendingGraph<'a> {
    nodes: HashMap<Txid, Node<'a>>,
    inputs: HashMap<OutPoint, InputQueue>,
    conflicts: Conflicts,
    dominant_ready: BinaryHeap<(Priority, Txid)>,
    all_ready: BinaryHeap<(bool, (Priority, Txid))>,
}

#[derive(Clone, Copy)]
enum Progress {
    ParentReady,
    InputOrPackageWon,
}

impl<'a> PendingGraph<'a> {
    fn new(
        payments: &'a HashMap<Txid, Candidate<'a>>,
        accepted: &HashMap<Txid, PortfolioPosition>,
        rejected: &mut HashSet<Txid>,
        claimed: &HashSet<OutPoint>,
    ) -> Self {
        let mut graph = Self::default();
        let mut invalid = Vec::new();
        let mut children = HashMap::<Txid, Vec<Txid>>::new();

        for (&id, tx) in payments {
            if accepted.contains_key(&id) || rejected.contains(&id) {
                continue;
            }

            let mut inputs = HashSet::new();
            let mut parents = HashSet::new();

            for &input in tx.inputs {
                if !inputs.insert(input)
                    || claimed.contains(&input)
                    || rejected.contains(&input.txid)
                {
                    invalid.push(id);
                }

                if payments.contains_key(&input.txid)
                    && !accepted.contains_key(&input.txid)
                    && parents.insert(input.txid)
                {
                    children.entry(input.txid).or_default().push(id);
                }
            }

            graph.nodes.insert(
                id,
                Node {
                    tx,
                    remaining_parents: parents.len(),
                    parents: parents.into_iter().collect(),
                    children: Vec::new(),
                    live_children: 0,
                    unready_parents: 0,
                    missing_wins: tx.inputs.len(),
                },
            );
        }

        for (&id, node) in &mut graph.nodes {
            node.children = children.remove(&id).unwrap_or_default();
            node.live_children = node.children.len();

            if node.live_children == 0 && node.tx.direct.is_none() {
                invalid.push(id);
            }
        }

        graph.reject(invalid, rejected);
        graph.initialize_dependencies(rejected);
        graph.initialize_inputs();
        graph
    }

    /// Count waiting parents in dependency order and exclude cycles and their descendants
    fn initialize_dependencies(&mut self, rejected: &mut HashSet<Txid>) {
        let mut remaining: HashMap<_, _> =
            self.nodes.iter().map(|(&id, node)| (id, node.remaining_parents)).collect();
        let mut roots: Vec<_> =
            remaining.iter().filter_map(|(&id, &count)| (count == 0).then_some(id)).collect();

        while let Some(id) = roots.pop() {
            remaining.remove(&id);
            let node = &self.nodes[&id];

            for child in &node.children {
                let Some(count) = remaining.get_mut(child) else { continue };
                *count -= 1;
                if *count == 0 {
                    roots.push(*child);
                }
            }

            let mut unready = 0;
            let mut unobserved = 0;
            for parent in &node.parents {
                let parent = &self.nodes[parent];
                unready += usize::from(parent.tx.direct.is_some() || parent.unready_parents != 0);
                unobserved += usize::from(parent.tx.direct.is_none());
            }

            let node = self.nodes.get_mut(&id).expect("a root is pending");
            node.unready_parents = unready;
            node.missing_wins += unobserved;
        }

        self.reject(remaining.into_keys().collect(), rejected);
    }

    fn initialize_inputs(&mut self) {
        for (&id, node) in &self.nodes {
            for &input in node.tx.inputs {
                self.inputs.entry(input).or_default().spenders.push(id);
            }
        }

        for queue in self.inputs.values_mut() {
            queue.spenders.sort_unstable_by_key(|id| Reverse(self.nodes[id].tx.priority()));
            queue.live_count = queue.spenders.len();

            if let Some(id) = queue.advance(&self.nodes) {
                self.nodes.get_mut(&id).expect("a winner is pending").missing_wins -= 1;
            }
        }

        let mut progress = Vec::new();

        for node in self.nodes.values() {
            if node.tx.direct.is_some() && node.unready_parents == 0 {
                self.all_ready.push((node.remaining_parents == 0, node.tx.priority()));
                if node.missing_wins == 0 {
                    self.dominant_ready.push(node.tx.priority());
                }
            } else if node.tx.direct.is_none() && node.missing_wins == 0 {
                progress.extend(
                    node.children.iter().map(|&child| (child, Progress::InputOrPackageWon)),
                );
            }
        }

        self.propagate(progress);
    }

    fn next_candidate(&mut self) -> Option<Txid> {
        while let Some((_, id)) = self.dominant_ready.pop() {
            if self.nodes.contains_key(&id) {
                return Some(id);
            }
        }

        // break dependency ties with independent spends first, then observed package priority
        while let Some((_, (_, id))) = self.all_ready.pop() {
            if self.nodes.contains_key(&id) {
                return Some(id);
            }
        }

        None
    }

    /// Remove losing descendants and release ancestors when their last live child leaves
    fn reject(&mut self, mut stack: Vec<Txid>, rejected: &mut HashSet<Txid>) {
        let mut progress = Vec::new();

        while let Some(id) = stack.pop() {
            let Some(node) = self.nodes.remove(&id) else { continue };
            self.conflicts.remove(id);
            rejected.insert(id);
            stack.extend(node.children);

            for parent in node.parents {
                let Some(ancestor) = self.nodes.get_mut(&parent) else { continue };
                ancestor.live_children -= 1;
                if ancestor.live_children == 0 && ancestor.tx.direct.is_none() {
                    stack.push(parent);
                }
            }

            for input in node.tx.inputs {
                let Some(queue) = self.inputs.get_mut(input) else { continue };
                queue.live_count -= 1;
                if let Some(winner) = queue.advance(&self.nodes) {
                    progress.push((winner, Progress::InputOrPackageWon));
                }
            }
        }

        self.propagate(progress);
    }

    fn claim(
        &mut self,
        inputs: impl Iterator<Item = OutPoint>,
        claimed: &mut HashSet<OutPoint>,
        losers: &mut Vec<Txid>,
    ) {
        for input in inputs {
            claimed.insert(input);
            let queue = self.inputs.remove(&input).expect("a pending input has a queue");
            losers.extend(queue.spenders.into_iter().filter(|id| self.nodes.contains_key(id)));
        }
    }

    fn accept(&mut self, id: Txid, progress: &mut Vec<(Txid, Progress)>) {
        let node = self.nodes.remove(&id).expect("each package member is pending");
        self.conflicts.remove(id);
        debug_assert_eq!(node.unready_parents, 0);

        for child in node.children {
            let Some(dependent) = self.nodes.get_mut(&child) else { continue };
            dependent.remaining_parents -= 1;

            // accepting a shared ancestor promotes an already ready sibling in the fallback heap
            if dependent.remaining_parents == 0
                && dependent.unready_parents == 0
                && dependent.tx.direct.is_some()
            {
                self.all_ready.push((true, dependent.tx.priority()));
            }

            if node.tx.direct.is_some() {
                progress.push((child, Progress::ParentReady));
            } else if node.missing_wins != 0 {
                progress.push((child, Progress::InputOrPackageWon));
            }
        }
    }

    /// Each dependency can become ready and win its inputs at most once
    fn propagate(&mut self, mut progress: Vec<(Txid, Progress)>) {
        while let Some((id, change)) = progress.pop() {
            let Some(node) = self.nodes.get_mut(&id) else { continue };
            let count = match change {
                Progress::ParentReady => &mut node.unready_parents,
                Progress::InputOrPackageWon => &mut node.missing_wins,
            };

            *count -= 1;
            if *count != 0 {
                continue;
            }

            if node.tx.direct.is_none() {
                progress.extend(node.children.iter().map(|&child| (child, change)));
            } else if node.unready_parents == 0 {
                if matches!(change, Progress::ParentReady) {
                    self.all_ready.push((node.remaining_parents == 0, node.tx.priority()));
                }

                if node.missing_wins == 0 {
                    self.dominant_ready.push(node.tx.priority());
                }
            }
        }
    }
}
