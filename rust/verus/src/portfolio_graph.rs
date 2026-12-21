use vstd::prelude::*;

verus! {

/// Block height and confirmation time
pub type Anchor = (u32, u64);

/// Evidence for one transaction, possibly from several wallets
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Observation {
    /// Best anchor on the active chain
    pub confirmation: Option<Anchor>,
    /// An anchor was detached from the active chain
    pub detached: bool,
    /// Most recent mempool sighting
    pub last_seen: Option<u64>,
    /// Most recent eviction
    pub last_evicted: Option<u64>,
}

/// Effective evidence after confirmation and eviction precedence
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Position {
    Confirmed(Anchor),
    Pending(Option<u64>),
}

spec fn newer(a: Option<u64>, b: Option<u64>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x > y,
        (Some(_), None) => true,
        _ => false,
    }
}

fn later(a: Option<u64>, b: Option<u64>) -> (r: bool)
    ensures r == newer(a, b),
{
    match (a, b) {
        (Some(x), Some(y)) => x > y,
        (Some(_), None) => true,
        _ => false,
    }
}

spec fn best(a: Option<Anchor>, b: Option<Anchor>) -> Option<Anchor> {
    match (a, b) {
        (Some((h, t)), Some((k, u))) => if h < k || (h == k && t >= u) { a } else { b },
        (Some(_), _) => a,
        _ => b,
    }
}

impl Observation {
    /// Componentwise join with lower heights preferred, then later timestamps
    pub closed spec fn join(self, b: Self) -> Self {
        Self {
            confirmation: best(self.confirmation, b.confirmation),
            detached: self.detached || b.detached,
            last_seen: if newer(self.last_seen, b.last_seen) { self.last_seen } else { b.last_seen },
            last_evicted: if newer(self.last_evicted, b.last_evicted) {
                self.last_evicted
            } else {
                b.last_evicted
            },
        }
    }

    /// Merge evidence from two wallet projections
    pub fn merge(self, b: Self) -> (out: Self)
        ensures out == self.join(b),
    {
        let confirmation = match (self.confirmation, b.confirmation) {
            (Some((h, t)), Some((k, u))) => {
                if h < k || (h == k && t >= u) { self.confirmation } else { b.confirmation }
            },
            (Some(_), _) => self.confirmation,
            _ => b.confirmation,
        };

        Self {
            confirmation,
            detached: self.detached || b.detached,
            last_seen: if later(self.last_seen, b.last_seen) { self.last_seen } else { b.last_seen },
            last_evicted: if later(self.last_evicted, b.last_evicted) {
                self.last_evicted
            } else {
                b.last_evicted
            },
        }
    }

    /// Confirmation overrides both an eviction and the coinbase restriction
    pub closed spec fn effective(self, coinbase: bool) -> Option<Position> {
        if let Some(anchor) = self.confirmation {
            Some(Position::Confirmed(anchor))
        } else if !coinbase && (newer(self.last_seen, self.last_evicted)
            || (self.detached && self.last_evicted == None)) {
            Some(Position::Pending(self.last_seen))
        } else {
            None
        }
    }

    /// Resolve direct evidence before candidate ordering
    pub fn position(self, coinbase: bool) -> (p: Option<Position>)
        ensures p == self.effective(coinbase),
    {
        if let Some(anchor) = self.confirmation {
            return Some(Position::Confirmed(anchor));
        }

        if coinbase {
            return None;
        }

        if later(self.last_seen, self.last_evicted) {
            Some(Position::Pending(self.last_seen))
        } else if self.detached && self.last_evicted.is_none() {
            Some(Position::Pending(None))
        } else {
            None
        }
    }
}

/// The merge is a join and a confirmed observation beats any unconfirmed evidence
pub proof fn observation_laws(a: Observation, b: Observation, c: Observation, coinbase: bool)
    ensures
        a.join(b) == b.join(a),
        a.join(b).join(c) == a.join(b.join(c)),
        a.join(a) == a,
        forall|anchor: Anchor| a.confirmation == Some(anchor) && b.confirmation == None ==>
            a.join(b).effective(coinbase) == Some(Position::Confirmed(anchor)),
{
}

/// Parent transaction index and output number, with external parents indexed beyond the graph
pub type OutPoint = (usize, u32);

/// Transaction bodies indexed by transaction identity
pub type Transaction = Vec<OutPoint>;

/// Accepted order is a topological order, with all claims recorded exactly once
#[derive(Debug, PartialEq, Eq)]
pub struct Resolution {
    /// Parents precede children
    pub accepted: Vec<usize>,
    /// Inputs spent by the accepted transactions
    pub claimed_inputs: Vec<OutPoint>,
    /// Failed candidates
    pub rejected: Vec<usize>,
}

/// Every observed parent of the processed input prefix is already present
pub open spec fn ready(inputs: Seq<OutPoint>, end: int, n: nat, accepted: Seq<usize>) -> bool {
    forall|k: int| 0 <= k < end && inputs[k].0 < n ==> accepted.contains(inputs[k].0)
}

/// Exact union of the inputs belonging to accepted transaction IDs
pub open spec fn spends(txs: Seq<Transaction>, ids: Seq<usize>, p: OutPoint) -> bool {
    exists|id: usize| ids.contains(id) && txs[id as int]@.contains(p)
}

/// A topological certificate excludes self-spends and cycles of every length
pub open spec fn canonical(txs: Seq<Transaction>, r: &Resolution) -> bool {
    let ids = r.accepted@;
    &&& ids.no_duplicates()
    &&& r.claimed_inputs@.no_duplicates()
    &&& forall|i: int| 0 <= i < ids.len() ==> {
        let id = #[trigger] ids[i];
        let inputs = txs[id as int]@;
        &&& id < txs.len()
        &&& !r.rejected@.contains(id)
        &&& inputs.no_duplicates()
        &&& ready(inputs, inputs.len() as int, txs.len(), ids.take(i))
    }
    &&& forall|p: OutPoint| r.claimed_inputs@.contains(p) <==> spends(txs, ids, p)
    &&& forall|a: usize, b: usize| ids.contains(a) && ids.contains(b) && a != b ==>
        txs[a as int]@.disjoint(txs[b as int]@)
}

fn member(ids: &[usize], id: usize) -> (found: bool)
    ensures found == ids@.contains(id),
{
    let mut i = 0;
    while i < ids.len()
        invariant i <= ids.len(), forall|j: int| 0 <= j < i ==> ids@[j] != id,
        decreases ids.len() - i,
    {
        if ids[i] == id {
            return true;
        }

        i += 1;
    }

    false
}

fn claimed(points: &[OutPoint], p: OutPoint) -> (found: bool)
    ensures found == points@.contains(p),
{
    let mut i = 0;
    while i < points.len()
        invariant i <= points.len(), forall|j: int| 0 <= j < i ==> points@[j] != p,
        decreases points.len() - i,
    {
        if points[i].0 == p.0 && points[i].1 == p.1 {
            return true;
        }

        i += 1;
    }

    false
}

// a failed reservation is discarded with the entire tentative package
fn reserve(points: &mut Vec<OutPoint>, inputs: &[OutPoint]) -> (ok: bool)
    requires old(points)@.no_duplicates(),
    ensures ok ==> {
        &&& final(points)@ == old(points)@ + inputs@
        &&& final(points)@.no_duplicates()
        &&& inputs@.no_duplicates()
        &&& inputs@.disjoint(old(points)@)
    },
{
    let mut i = 0;
    while i < inputs.len()
        invariant
            i <= inputs.len(), points@.no_duplicates(),
            points@ == old(points)@ + inputs@.take(i as int),
        decreases inputs.len() - i,
    {
        let p = inputs[i];
        if claimed(points, p) {
            return false;
        }

        points.push(p);
        assert(points@ =~= old(points)@ + inputs@.take(i + 1));
        i += 1;
    }

    assert(inputs@.take(i as int) =~= inputs@);
    proof {
        let n = old(points).len();
        assert forall|j: int, k: int| 0 <= j < inputs.len() && 0 <= k < inputs.len()
            && j != k implies inputs@[j] != inputs@[k] by {
            assert(points@[n + j] != points@[n + k]);
        }
        assert forall|j: int, k: int| 0 <= j < inputs.len() && 0 <= k < n
            implies inputs@[j] != old(points)@[k] by {
            assert(points@[n + j] != points@[k]);
        }
    }
    true
}

proof fn extend_order(txs: Seq<Transaction>, r: &Resolution, id: usize, out: &Resolution)
    requires
        canonical(txs, r), id < txs.len(),
        !r.accepted@.contains(id), !r.rejected@.contains(id),
        ready(txs[id as int]@, txs[id as int].len() as int, txs.len(), r.accepted@),
        txs[id as int]@.no_duplicates(),
        txs[id as int]@.disjoint(r.claimed_inputs@),
        (r.claimed_inputs@ + txs[id as int]@).no_duplicates(),
        out.accepted@ == r.accepted@.push(id),
        out.claimed_inputs@ == r.claimed_inputs@ + txs[id as int]@,
        out.rejected@ == r.rejected@,
    ensures canonical(txs, out),
{
    broadcast use vstd::seq_lib::lemma_seq_contains_after_push;
    let ids = r.accepted@;
    let next = ids.push(id);
    let inputs = txs[id as int]@;
    let claims = r.claimed_inputs@;
    assert forall|i: int| 0 <= i < next.len() implies
        ready(txs[next[i] as int]@, txs[next[i] as int].len() as int, txs.len(), next.take(i)) by {
        if i < ids.len() {
            assert(next.take(i) =~= ids.take(i));
        } else {
            assert(next.take(i) =~= ids);
        }
    }
    assert forall|p: OutPoint| (claims + inputs).contains(p) <==> spends(txs, next, p) by {
        vstd::seq_lib::lemma_seq_concat_contains_all_elements(claims, inputs, p);
        assert(claims.contains(p) == spends(txs, ids, p));
        if spends(txs, next, p) {
            let a = choose|a: usize| next.contains(a) && txs[a as int]@.contains(p);
            if a != id { assert(ids.contains(a)); }
        }
        if spends(txs, ids, p) {
            let a = choose|a: usize| ids.contains(a) && txs[a as int]@.contains(p);
            assert(next.contains(a));
        }
        assert(next.contains(id));
    }
    assert forall|a: usize| ids.contains(a) implies
        inputs.disjoint(txs[a as int]@) && txs[a as int]@.disjoint(inputs) by {
        assert forall|i: int, j: int| 0 <= i < inputs.len() && 0 <= j < txs[a as int].len()
            implies inputs[i] != txs[a as int]@[j] by {
            let p = txs[a as int]@[j];
            assert(txs[a as int]@.contains(p));
            assert(spends(txs, ids, p));
            assert(claims.contains(p));
            let k = choose|k: int| 0 <= k < claims.len() && claims[k] == p;
            assert(inputs[i] != claims[k]);
        }
    }
}

type Frame = (usize, usize);

spec fn active(
    stack: Seq<Frame>, seen: Seq<usize>, txs: Seq<Transaction>, r: &Resolution,
) -> bool {
    &&& forall|i: int| 0 <= i < stack.len() ==> {
        let (id, k) = #[trigger] stack[i];
        &&& id < txs.len()
        &&& seen.contains(id)
        &&& !r.accepted@.contains(id)
        &&& !r.rejected@.contains(id)
        &&& k <= txs[id as int].len()
        &&& ready(txs[id as int]@, k as int, txs.len(), r.accepted@)
    }
    &&& forall|i: int, j: int| 0 <= i < j < stack.len() ==> stack[i].0 != stack[j].0
}

spec fn unseen(n: nat, seen: Seq<usize>) -> Set<usize> {
    Seq::new(n, |i: int| i as usize).to_set().difference(seen.to_set())
}

proof fn discover(n: nat, seen: Seq<usize>, parent: usize)
    requires parent < n, !seen.contains(parent),
    ensures unseen(n, seen.push(parent)).len() < unseen(n, seen).len(),
{
    let all = Seq::new(n, |i: int| i as usize);
    assert(all[parent as int] == parent);
    assert(all.to_set().contains(parent));
    seen.lemma_push_to_set_commute(parent);
    unseen(n, seen.push(parent)).lemma_subset_not_in_lt(unseen(n, seen), parent);
}

spec fn remaining(txs: Seq<Transaction>, stack: Seq<Frame>) -> int {
    if stack.len() == 0 { 0 } else {
        let (id, k) = stack.last();
        txs[id as int].len() - k
    }
}

/// Accepted transactions and their input claims can only grow by appending
pub open spec fn extends(old_state: &Resolution, new_state: &Resolution) -> bool {
    &&& old_state.accepted@.is_prefix_of(new_state.accepted@)
    &&& old_state.claimed_inputs@.is_prefix_of(new_state.claimed_inputs@)
}

/// Each observed parent is accepted strictly earlier and cannot have been rejected
pub proof fn ancestor_closure(txs: Seq<Transaction>, r: &Resolution, i: int, k: int)
    requires
        canonical(txs, r),
        0 <= i < r.accepted.len(),
        0 <= k < txs[r.accepted@[i] as int].len(),
        txs[r.accepted@[i] as int]@[k].0 < txs.len(),
    ensures ({
        let parent = txs[r.accepted@[i] as int]@[k].0;
        &&& r.accepted@.contains(parent)
        &&& !r.rejected@.contains(parent)
        &&& parent != r.accepted@[i]
        &&& exists|j: int| 0 <= j < i && r.accepted@[j] == parent
    }),
{
    let parent = txs[r.accepted@[i] as int]@[k].0;
    let prefix = r.accepted@.take(i);
    assert(prefix.contains(parent));
    let j = choose|j: int| 0 <= j < prefix.len() && prefix[j] == parent;
    assert(r.accepted@[j] == parent);
}

/// An extension can never spend an input from an earlier package
pub proof fn fresh_claims(txs: Seq<Transaction>, before: &Resolution, after: &Resolution, id: usize)
    requires
        canonical(txs, before), canonical(txs, after), extends(before, after),
        after.accepted@.contains(id), !before.accepted@.contains(id),
    ensures txs[id as int]@.disjoint(before.claimed_inputs@),
{
    preserve(before.accepted@, after.accepted@);
    assert forall|i: int, j: int| 0 <= i < txs[id as int].len()
        && 0 <= j < before.claimed_inputs.len() implies
        txs[id as int]@[i] != before.claimed_inputs@[j] by {
        let p = before.claimed_inputs@[j];
        assert(before.claimed_inputs@.contains(p));
        assert(spends(txs, before.accepted@, p));
        let prev = choose|a: usize| before.accepted@.contains(a) && txs[a as int]@.contains(p);
        assert(txs[id as int]@.disjoint(txs[prev as int]@));
        let k = choose|k: int| 0 <= k < txs[prev as int].len() && txs[prev as int]@[k] == p;
        assert(txs[id as int]@[i] != txs[prev as int]@[k]);
    }
}

fn copy_points(points: &[OutPoint]) -> (out: Vec<OutPoint>)
    ensures out@ == points@,
{
    let mut out = Vec::new();
    while out.len() < points.len()
        invariant out@.is_prefix_of(points@),
        decreases points.len() - out.len(),
    {
        out.push(points[out.len()]);
        assert(out@ =~= points@.take(out.len() as int));
    }

    assert(out@ =~= points@);
    out
}

/// Collect one candidate and its unaccepted ancestors, committing only a complete package
pub fn collect_package(txs: &[Transaction], root: usize, state: &mut Resolution) -> (ok: bool)
    requires canonical(txs@, old(state)),
    ensures
        canonical(txs@, final(state)),
        extends(old(state), final(state)),
        final(state).rejected@ == old(state).rejected@,
        ok ==> final(state).accepted@.contains(root),
        !ok ==> *final(state) == *old(state),
{
    if root >= txs.len() || member(&state.rejected, root) {
        return false;
    }

    if member(&state.accepted, root) {
        return true;
    }

    let mut tentative = state.snapshot();

    let mut stack = Vec::<Frame>::new();
    let mut seen = Vec::<usize>::new();
    stack.push((root, 0));
    seen.push(root);
    assert(seen@[0] == root);
    assert(seen@.contains(root));
    assert(stack@[0] == (root, 0usize));

    // a push discovers a new vertex, a pop shortens the stack, otherwise the cursor advances
    while !stack.is_empty()
        invariant
            *state == *old(state),
            canonical(txs@, state), canonical(txs@, &tentative),
            extends(state, &tentative), tentative.rejected@ == state.rejected@,
            active(stack@, seen@, txs@, &tentative),
            if stack.len() > 0 { stack@[0].0 == root } else { tentative.accepted@.contains(root) },
        decreases unseen(txs@.len(), seen@).len(), stack.len(), remaining(txs@, stack@),
    {
        let top = stack.len() - 1;
        let (id, k) = stack[top];
        let inputs = &txs[id];

        if k == inputs.len() {
            // postorder reservation checks all prior claims, including completed siblings
            let ghost before = tentative;
            if !reserve(&mut tentative.claimed_inputs, inputs) {
                return false;
            }

            tentative.accepted.push(id);
            stack.pop();
            proof {
                broadcast use vstd::seq_lib::lemma_seq_contains_after_push;
                extend_order(txs@, &before, id, &tentative);
                assert(tentative.accepted@.contains(id));
                assert forall|i: int| 0 <= i < stack.len() implies
                    ready(txs[stack@[i].0 as int]@, stack@[i].1 as int,
                        txs@.len(), tentative.accepted@) by {
                    let (tx, cursor) = stack@[i];
                    assert(ready(txs[tx as int]@, cursor as int, txs@.len(), before.accepted@));
                }
            }
        } else {
            let parent = inputs[k].0;
            if parent >= txs.len() || member(&tentative.accepted, parent) {
                stack[top] = (id, k + 1);
            } else {
                // a discovered but unfinished parent lies on the active path
                if member(&tentative.rejected, parent) || member(&seen, parent) {
                    return false;
                }

                proof {
                    discover(txs@.len(), seen@, parent);
                    broadcast use vstd::seq_lib::lemma_seq_contains_after_push;
                    assert forall|a: usize| seen@.contains(a) || a == parent implies
                        seen@.push(parent).contains(a) by {}
                }
                seen.push(parent);
                stack.push((parent, 0));
            }
        }
    }

    *state = tentative;
    true
}

impl Resolution {
    fn snapshot(&self) -> (r: Self)
        ensures
            r.accepted@ == self.accepted@,
            r.claimed_inputs@ == self.claimed_inputs@,
            r.rejected@ == self.rejected@,
    {
        let r = Self {
            accepted: self.accepted.clone(),
            claimed_inputs: copy_points(&self.claimed_inputs),
            rejected: self.rejected.clone(),
        };

        assert(r.accepted@ =~= self.accepted@);
        assert(r.rejected@ =~= self.rejected@);
        r
    }
}

/// All candidates in the supplied order have a decision
pub open spec fn decided(order: Seq<usize>, r: &Resolution) -> bool {
    forall|i: int| 0 <= i < order.len() ==>
        r.accepted@.contains(order[i]) || r.rejected@.contains(order[i])
}

proof fn preserve<T>(a: Seq<T>, b: Seq<T>)
    requires a.is_prefix_of(b),
    ensures forall|x: T| a.contains(x) ==> b.contains(x),
{
    assert forall|x: T| a.contains(x) implies b.contains(x) by {
        let i = choose|i: int| 0 <= i < a.len() && a[i] == x;
        assert(b[i] == x);
    }
}

fn resolve_phase(txs: &[Transaction], order: &[usize], state: &mut Resolution)
    requires canonical(txs@, old(state)),
    ensures
        canonical(txs@, final(state)), decided(order@, final(state)),
        extends(old(state), final(state)),
        old(state).rejected@.is_prefix_of(final(state).rejected@),
{
    let mut i = 0;
    while i < order.len()
        invariant
            i <= order.len(), canonical(txs@, state),
            extends(old(state), state), old(state).rejected@.is_prefix_of(state.rejected@),
            decided(order@.take(i as int), state),
        decreases order.len() - i,
    {
        let id = order[i];
        let ghost before = *state;
        if !member(&state.accepted, id) && !member(&state.rejected, id)
            && !collect_package(txs, id, state) {
            state.rejected.push(id);
            proof {
                broadcast use vstd::seq_lib::lemma_seq_contains_after_push;
                assert(state.rejected@.contains(id));
                assert forall|k: int| 0 <= k < state.accepted.len() implies
                    !state.rejected@.contains(state.accepted@[k]) by {
                    assert(state.accepted@[k] != id);
                }
            }
        }

        proof {
            preserve(before.accepted@, state.accepted@);
            preserve(before.rejected@, state.rejected@);
            assert forall|k: int| 0 <= k < i + 1 implies
                state.accepted@.contains(order@[k]) || state.rejected@.contains(order@[k]) by {
                if k < i { assert(order@.take(i as int)[k] == order@[k]); }
            }
        }
        i += 1;
    }

    assert(order@.take(i as int) =~= order@);
}

/// Snapshot after confirmations and final result after pending candidates
#[derive(Debug)]
pub struct Canonical {
    /// Winning confirmed packages including their ancestors
    pub confirmed: Resolution,
    /// All winning packages
    pub complete: Resolution,
}

/// Resolve confirmed candidates first, then any pending candidate order
pub fn resolve_canonical(
    txs: &[Transaction], confirmed: &[usize], pending: &[usize],
) -> (result: Canonical)
    ensures
        canonical(txs@, &result.confirmed), canonical(txs@, &result.complete),
        decided(confirmed@, &result.confirmed), decided(confirmed@, &result.complete),
        decided(pending@, &result.complete),
        extends(&result.confirmed, &result.complete),
        result.confirmed.rejected@.is_prefix_of(result.complete.rejected@),
        forall|p: OutPoint| result.confirmed.claimed_inputs@.contains(p) ==>
            result.complete.claimed_inputs@.contains(p),
{
    let mut complete = Resolution {
        accepted: Vec::new(), claimed_inputs: Vec::new(), rejected: Vec::new(),
    };

    resolve_phase(txs, confirmed, &mut complete);
    let confirmed = complete.snapshot();
    resolve_phase(txs, pending, &mut complete);
    proof {
        preserve(confirmed.accepted@, complete.accepted@);
        preserve(confirmed.claimed_inputs@, complete.claimed_inputs@);
        preserve(confirmed.rejected@, complete.rejected@);
    }

    Canonical { confirmed, complete }
}

}
