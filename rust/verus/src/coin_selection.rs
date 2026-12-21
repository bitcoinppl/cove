use vstd::prelude::*;

verus! {

/// One input with its complete segwit weight in weight units
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Coin {
    /// Unique index of the previous output
    pub point: usize,
    /// Input amount
    pub sats: u64,
    /// Base input and satisfaction weight
    pub weight: u64,
}

/// No two positions refer to the same previous output
pub open spec fn distinct(s: Seq<Coin>) -> bool {
    forall|i: int, j: int| 0 <= i < j < s.len() ==> s[i].point != s[j].point
}

/// Membership by outpoint only
pub open spec fn has_point(s: Seq<Coin>, p: usize) -> bool {
    exists|i: int| 0 <= i < s.len() && s[i].point == p
}

fn contains(s: &[Coin], point: usize) -> (found: bool)
    ensures found == has_point(s@, point),
{
    let mut i = 0;
    while i < s.len()
        invariant
            i <= s.len(),
            forall|k: int| 0 <= k < i ==> s@[k].point != point,
        decreases s.len() - i,
    {
        if s[i].point == point {
            assert(s@[i as int].point == point);
            return true;
        }

        i += 1;
    }

    false
}

/// Sequence obtained by retaining eligible first occurrences in encounter order
pub open spec fn first_copies(s: Seq<Coin>, blocked: Seq<Coin>) -> Seq<Coin>
    decreases s.len(),
{
    if s.len() == 0 {
        seq![]
    } else {
        let prefix = first_copies(s.drop_last(), blocked);
        let p = s.last().point;
        if has_point(blocked, p) || has_point(s.drop_last(), p) {
            prefix
        } else {
            prefix.push(s.last())
        }
    }
}

/// Every eligible first occurrence survives and only input coins survive
pub open spec fn retained(s: Seq<Coin>, blocked: Seq<Coin>, out: Seq<Coin>) -> bool {
    &&& distinct(out)
    &&& out == first_copies(s, blocked)
    &&& forall|i: int| 0 <= i < out.len() ==>
        s.contains(out[i]) && !has_point(blocked, out[i].point)
    &&& forall|i: int| 0 <= i < s.len() && !has_point(blocked, s[i].point)
        && !has_point(s.take(i), s[i].point) ==> out.contains(s[i])
    &&& forall|p: usize| has_point(out, p) <==> has_point(s, p) && !has_point(blocked, p)
}

proof fn push_point(s: Seq<Coin>, c: Coin, p: usize)
    ensures has_point(s.push(c), p) == (has_point(s, p) || c.point == p),
{
    assert(s.push(c)[s.len() as int] == c);
    if has_point(s, p) {
        let k = choose|k: int| 0 <= k < s.len() && s[k].point == p;
        assert(s.push(c)[k].point == p);
    }
    if has_point(s.push(c), p) {
        let k = choose|k: int| 0 <= k < s.len() + 1 && s.push(c)[k].point == p;
        if k < s.len() { assert(s[k].point == p); }
    }
}

fn retain_first(s: &[Coin], blocked: &[Coin]) -> (out: Vec<Coin>)
    ensures retained(s@, blocked@, out@),
{
    let mut out = Vec::<Coin>::new();
    let mut i = 0;
    while i < s.len()
        invariant i <= s.len(), retained(s@.take(i as int), blocked@, out@),
        decreases s.len() - i,
    {
        let coin = s[i];
        let ghost before = out@;
        let ghost prefix = s@.take(i as int);
        if !contains(blocked, coin.point) && !contains(&out, coin.point) {
            out.push(coin);
        }

        proof {
            let next = s@.take(i + 1);
            assert(next =~= prefix.push(coin));
            assert(next.drop_last() =~= prefix);
            assert(has_point(before, coin.point) ==
                (has_point(prefix, coin.point) && !has_point(blocked@, coin.point)));
            assert(out@ == first_copies(next, blocked@));
            assert forall|p: usize| has_point(out@, p) <==> has_point(next, p) && !has_point(blocked@, p) by {
                push_point(prefix, coin, p);
                push_point(before, coin, p);
                assert(has_point(before, p) == (has_point(prefix, p) && !has_point(blocked@, p)));
                if out@ != before {
                    assert(out@[before.len() as int] == coin);
                }
            }
            assert forall|k: int| 0 <= k < next.len() && !has_point(blocked@, next[k].point)
                && !has_point(next.take(k), next[k].point) implies out@.contains(next[k]) by {
                if k < i {
                    assert(next.take(k) =~= prefix.take(k));
                    assert(before.contains(prefix[k]));
                    let j = choose|j: int| 0 <= j < before.len() && before[j] == prefix[k];
                    assert(out@[j] == next[k]);
                } else {
                    assert(next.take(k) =~= prefix);
                    assert(out@[before.len() as int] == coin);
                }
            }
            assert forall|k: int| 0 <= k < out.len() implies
                next.contains(out@[k]) && !has_point(blocked@, out@[k].point) by {
                if k < before.len() { assert(prefix.contains(before[k])); }
                else { assert(next[i as int] == coin); }
            }
        }
        i += 1;
    }

    assert(s@.take(i as int) =~= s@);
    out
}

/// Keep the first occurrence in required order, then in optional order
pub fn dedup_candidates(required: &[Coin], optional: &[Coin]) -> (out: (Vec<Coin>, Vec<Coin>))
    ensures
        retained(required@, seq![], out.0@),
        retained(optional@, required@, out.1@),
        distinct(out.0@ + out.1@),
{
    let empty: &[Coin] = &[];
    assert(empty@ =~= seq![]);
    let r = retain_first(required, empty);
    let o = retain_first(optional, required);

    assert forall|i: int, j: int| 0 <= i < j < (r@ + o@).len()
        implies (r@ + o@)[i].point != (r@ + o@)[j].point by {
        if i < r.len() && j >= r.len() {
            assert(has_point(r@, r@[i].point));
            assert(!has_point(required@, o@[j - r.len()].point));
        }
    }

    (r, o)
}

proof fn swap_preserves(s: Seq<Coin>, i: int, j: int)
    requires 0 <= j <= i < s.len(),
    ensures ({
        let t = s.update(i, s[j]).update(j, s[i]);
        &&& t.to_multiset() == s.to_multiset()
        &&& distinct(s) ==> distinct(t)
    }),
{
    let t = s.update(i, s[j]).update(j, s[i]);
    if i == j {
        assert(t =~= s);
        return;
    }

    vstd::seq_lib::to_multiset_update(s, i, s[j]);
    vstd::seq_lib::to_multiset_update(s.update(i, s[j]), j, s[i]);
    assert(t.to_multiset() =~= s.to_multiset()) by {
        assert(s.to_multiset().count(s[i]) > 0) by {
            vstd::seq_lib::to_multiset_contains(s, s[i]);
        }
    }
    if distinct(s) {
        let index = |x: int| if x == i { j } else if x == j { i } else { x };
        assert forall|a: int, b: int| 0 <= a < b < s.len() implies t[a].point != t[b].point by {
            assert(t[a] == s[index(a)]);
            assert(t[b] == s[index(b)]);
            assert(index(a) != index(b));
        }
    }
}

/// Apply the bounded draws in descending index order and return the swap count
pub fn shuffle_coins(list: &mut [Coin], indices: &[usize]) -> (swaps: usize)
    requires
        indices.len() == old(list).len(),
        forall|i: int| 0 < i < indices.len() ==> indices@[i] <= i,
    ensures
        swaps == if indices.len() == 0 { 0 } else { indices.len() - 1 },
        final(list).len() == old(list).len(),
        final(list)@.to_multiset() == old(list)@.to_multiset(),
        distinct(old(list)@) ==> distinct(final(list)@),
{
    if list.is_empty() {
        return 0;
    }

    let mut current_index = list.len() - 1;
    let mut swaps = 0;
    while current_index > 0
        invariant
            current_index + swaps + 1 == list.len(),
            list.len() == indices.len() == old(list).len(),
            list@.to_multiset() == old(list)@.to_multiset(),
            distinct(old(list)@) ==> distinct(list@),
            forall|i: int| 0 < i < indices.len() ==> indices@[i] <= i,
        decreases current_index,
    {
        let j = indices[current_index];
        let a = list[current_index];
        let b = list[j];
        proof { swap_preserves(list@, current_index as int, j as int); }

        list[current_index] = b;
        list[j] = a;
        current_index -= 1;
        swaps += 1;
    }

    swaps
}

/// Exact input value in satoshis
pub open spec fn sum_values(s: Seq<Coin>) -> nat
    decreases s.len(),
{
    if s.len() == 0 { 0 } else { sum_values(s.drop_last()) + s.last().sats as nat }
}

/// Sum of individually rounded input fees at a rate in satoshis per kwu
pub open spec fn sum_fees(s: Seq<Coin>, rate: u64) -> nat
    decreases s.len(),
{
    if s.len() == 0 { 0 } else {
        sum_fees(s.drop_last(), rate) + (s.last().weight as nat * rate as nat + 999) / 1000
    }
}

proof fn prefix_bounds(s: Seq<Coin>, n: int, rate: u64)
    requires 0 <= n <= s.len(),
    ensures
        sum_values(s.take(n)) <= sum_values(s),
        sum_fees(s.take(n), rate) <= sum_fees(s, rate),
    decreases s.len() - n,
{
    if n == s.len() {
        assert(s.take(n) =~= s);
    } else {
        assert(s.drop_last().take(n) =~= s.take(n));
        prefix_bounds(s.drop_last(), n, rate);
    }
}

/// Disposition of all funds left after the target and input fees
#[derive(Debug, PartialEq, Eq)]
pub enum Excess {
    /// Spendable change after paying the output fee
    Change { amount: u64, fee: u64 },
    /// Remainder added to the transaction fee
    NoChange { remaining_amount: u64, change_fee: u64, dust_threshold: u64 },
}

/// Exact partition of a funded remainder
pub open spec fn accounts_for(e: Excess, remaining: nat, fee: u64, dust: u64) -> bool {
    match e {
        Excess::Change { amount, fee: paid } =>
            amount >= dust && paid == fee && remaining == amount + paid,
        Excess::NoChange { remaining_amount, change_fee, dust_threshold } =>
            remaining_amount == remaining && remaining < fee + dust
                && change_fee == fee && dust_threshold == dust,
    }
}

/// Apply the minimum non-dust amount of a spendable drain script
pub fn decide_change(remaining: u64, fee: u64, dust: u64) -> (e: Excess)
    requires dust > 0,
    ensures accounts_for(e, remaining as nat, fee, dust),
{
    let amount = remaining.saturating_sub(fee);
    if amount < dust {
        Excess::NoChange { remaining_amount: remaining, change_fee: fee, dust_threshold: dust }
    } else {
        Excess::Change { amount, fee }
    }
}

/// Successful funding of the target
#[derive(Debug, PartialEq, Eq)]
pub struct SelectionResult {
    /// Required inputs followed by the shortest sufficient optional prefix
    pub selected: Vec<Coin>,
    /// Value of all selected inputs
    pub selected_sum: u64,
    /// Input fees only
    pub fee_amount: u64,
    /// Change or extra fee
    pub excess: Excess,
}

/// Exhaustion of all candidates
#[derive(Debug, PartialEq, Eq)]
pub struct InsufficientFunds {
    /// Target plus all input fees
    pub needed: u64,
    /// Total input value
    pub available: u64,
}


/// A funded scan may stop at any optional position without losing a required coin
/// exactly when the required flags form a prefix
pub proof fn scan_order(flags: Seq<bool>, value: nat, needed: nat)
    requires value >= needed,
    ensures
        (forall|i: int, j: int| 0 <= i < j < flags.len() && flags[j] ==> flags[i])
        <==> (forall|stop: int, k: int| 0 <= stop < flags.len() && 0 <= k < flags.len()
            && !(flags[stop] || value < needed) && flags[k] ==> k < stop),
{
}

/// Scan a required prefix followed by optional inputs until funded
pub fn select_sorted_utxos(
    inputs: &[Coin], required_len: usize, rate: u64, target: u64, change_fee: u64, dust: u64,
) -> (result: Result<SelectionResult, InsufficientFunds>)
    requires
        required_len <= inputs.len(),
        dust > 0,
        sum_values(inputs@) <= u64::MAX,
        target + sum_fees(inputs@, rate) <= u64::MAX,
        forall|k: int| 0 <= k < inputs.len() ==> inputs@[k].weight * rate + 999 <= u64::MAX,
    ensures
        match result {
            Ok(r) => {
                &&& required_len <= r.selected.len() <= inputs.len()
                &&& r.selected@ == inputs@.take(r.selected.len() as int)
                &&& forall|k: int| 0 <= k < required_len ==> r.selected@[k] == inputs@[k]
                &&& distinct(inputs@) ==> distinct(r.selected@)
                &&& forall|k: int| required_len <= k < r.selected.len() ==>
                    sum_values(inputs@.take(k)) < target + sum_fees(inputs@.take(k), rate)
                &&& r.selected_sum == sum_values(r.selected@)
                &&& r.fee_amount == sum_fees(r.selected@, rate)
                &&& r.selected_sum >= target + r.fee_amount
                &&& accounts_for(r.excess, (r.selected_sum - target - r.fee_amount) as nat,
                    change_fee, dust)
            },
            Err(e) => e.available == sum_values(inputs@) && e.available < e.needed
                && e.needed == target + sum_fees(inputs@, rate),
        },
{
    let mut selected = Vec::<Coin>::new();
    let mut selected_sum = 0u64;
    let mut fee_amount = 0u64;
    let mut i = 0;

    // the first false scan result ends collection, so all mandatory positions must precede it
    while i < inputs.len() && (i < required_len || selected_sum < target + fee_amount)
        invariant
            i <= inputs.len(), required_len <= inputs.len(), dust > 0,
            selected@ == inputs@.take(i as int), selected.len() == i,
            selected_sum == sum_values(selected@), fee_amount == sum_fees(selected@, rate),
            sum_values(inputs@) <= u64::MAX,
            target + sum_fees(inputs@, rate) <= u64::MAX,
            target + fee_amount <= u64::MAX,
            forall|k: int| 0 <= k < inputs.len() ==> inputs@[k].weight * rate + 999 <= u64::MAX,
            forall|k: int| required_len <= k < i ==>
                sum_values(inputs@.take(k)) < target + sum_fees(inputs@.take(k), rate),
        decreases inputs.len() - i,
    {
        let coin = inputs[i];
        selected.push(coin);
        proof {
            assert(selected@ =~= inputs@.take(i + 1));
            assert(selected@.drop_last() =~= inputs@.take(i as int));
            prefix_bounds(inputs@, i + 1, rate);
            assert(sum_values(selected@) == selected_sum + coin.sats);
            assert(sum_fees(selected@, rate) == fee_amount + (coin.weight * rate + 999) / 1000);
        }

        let rounded_weight_fee = coin.weight * rate + 999;
        fee_amount += rounded_weight_fee / 1000;
        selected_sum += coin.sats;
        i += 1;
    }

    let needed = target + fee_amount;
    if selected_sum < needed {
        assert(selected@ =~= inputs@);
        return Err(InsufficientFunds { needed, available: selected_sum });
    }

    let excess = decide_change(selected_sum - needed, change_fee, dust);
    Ok(SelectionResult { selected, selected_sum, fee_amount, excess })
}

}
