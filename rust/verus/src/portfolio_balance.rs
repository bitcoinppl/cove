use vstd::prelude::*;

verus! {

/// Display order from least to most restrictive
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Confirmed,
    TrustedPending,
    UntrustedPending,
    Immature,
}

impl Category {
    /// Conservative display rank
    pub open spec fn rank(self) -> nat {
        match self {
            Self::Confirmed => 0,
            Self::TrustedPending => 1,
            Self::UntrustedPending => 2,
            Self::Immature => 3,
        }
    }

    fn rank_exec(self) -> (n: u8)
        ensures n == self.rank(),
    {
        match self {
            Self::Confirmed => 0,
            Self::TrustedPending => 1,
            Self::UntrustedPending => 2,
            Self::Immature => 3,
        }
    }

    fn supersedes(self, other: Self) -> (higher: bool)
        ensures higher == (self.rank() > other.rank()),
    {
        self.rank_exec() > other.rank_exec()
    }

    /// Most restrictive of two observations
    pub open spec fn join(self, b: Self) -> Self {
        if self.rank() < b.rank() { b } else { self }
    }

    /// Keep the more restrictive classification of a shared output
    pub fn merge(self, b: Self) -> (result: Self)
        ensures result == self.join(b), (result != self) == (self.rank() < b.rank()),
    {
        if b.supersedes(self) { b } else { self }
    }
}

/// Repeated classification is independent of order and grouping
pub proof fn category_laws(a: Category, b: Category, c: Category)
    ensures
        a.join(b) == b.join(a),
        a.join(b).join(c) == a.join(b.join(c)),
        a.join(a) == a,
{
    assert(a.rank() == b.rank() ==> a == b);
}

/// Canonical output before spent filtering
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Coin {
    /// Dense index shared by all owners
    pub point: usize,
    /// Output amount
    pub sats: u64,
    /// Classification at this owner's tip
    pub category: Category,
}

/// Each occupied slot has a visible witness and dominates all observations of that key
pub open spec fn represents(owned: Seq<Option<Coin>>, seen: ISet<Coin>) -> bool {
    &&& forall|k: int| 0 <= k < owned.len() ==> match #[trigger] owned[k] {
        Some(c) => c.point == k && seen.contains(c),
        None => true,
    }
    &&& forall|c: Coin| seen.contains(c) ==> c.point < owned.len() &&
        match owned[c.point as int] {
            Some(best) => best.category.rank() >= c.category.rank(),
            None => false,
        }
}

fn record(owned: &mut [Option<Coin>], coin: Coin, Ghost(seen): Ghost<ISet<Coin>>)
    requires represents(old(owned)@, seen), coin.point < old(owned).len(),
    ensures
        final(owned).len() == old(owned).len(),
        represents(final(owned)@, seen.insert(coin)),
{
    let k = coin.point;
    let replace = match owned[k] {
        None => true,
        Some(old_coin) => coin.category.supersedes(old_coin.category),
    };

    if replace {
        owned[k] = Some(coin);
    }

    assert forall|c: Coin| seen.insert(coin).contains(c) implies c.point < owned.len() &&
        match owned@[c.point as int] {
            Some(best) => best.category.rank() >= c.category.rank(),
            None => false,
        } by {
        if c != coin { assert(seen.contains(c)); }
    }
}

/// Availability of an existing projection
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Freshness {
    Synced,
    Stale,
    Unsynced,
}

/// Hidden and unavailable rows carry no visible amounts
#[derive(Debug)]
pub enum Wallet {
    Visible(Freshness, Vec<Coin>),
    Hidden(Freshness),
    Unavailable { hidden: bool },
}

impl Wallet {
    /// Only visible canonical outputs enter accounting
    pub open spec fn coins(&self) -> Seq<Coin> {
        match self {
            Self::Visible(_, coins) => coins@,
            _ => seq![],
        }
    }

    /// Hidden status and freshness are independent
    pub open spec fn status(&self) -> (bool, Freshness) {
        match self {
            Self::Visible(f, _) => (false, *f),
            Self::Hidden(f) => (true, *f),
            Self::Unavailable { hidden } => (*hidden, Freshness::Unsynced),
        }
    }

    fn parts(&self) -> (r: (bool, Freshness, &[Coin]))
        ensures (r.0, r.1) == self.status(), r.2@ == self.coins(),
    {
        match self {
            Self::Visible(f, coins) => (false, *f, coins.as_slice()),
            Self::Hidden(f) => (true, *f, &[]),
            Self::Unavailable { hidden } => (*hidden, Freshness::Unsynced, &[]),
        }
    }
}

/// All reports by visible owners, including reports of spent outputs
pub open spec fn visible(rows: Seq<Wallet>) -> ISet<Coin> {
    ISet::new(|c: Coin| exists|w: Wallet| rows.contains(w) && w.coins().contains(c))
}

proof fn append_wallet(rows: Seq<Wallet>, w: Wallet)
    ensures visible(rows.push(w)) == visible(rows).union(w.coins().to_iset()),
{
    broadcast use vstd::seq_lib::lemma_seq_contains_after_push;
    assert forall|c: Coin| visible(rows.push(w)).contains(c) <==>
        visible(rows).contains(c) || w.coins().contains(c) by {
        if visible(rows.push(w)).contains(c) {
            let v = choose|v: Wallet| rows.push(w).contains(v) && v.coins().contains(c);
            if v != w { assert(rows.contains(v)); }
        }
        if visible(rows).contains(c) {
            let v = choose|v: Wallet| rows.contains(v) && v.coins().contains(c);
            assert(rows.push(w).contains(v));
        }
        assert(rows.push(w).contains(w));
    }
    assert(visible(rows.push(w)) =~= visible(rows).union(w.coins().to_iset()));
}

/// Embed a wallet list in the same summation domain as the portfolio
pub open spec fn entries(coins: Seq<Coin>) -> Seq<Option<Coin>> {
    Seq::new(coins.len(), |i: int| Some(coins[i]))
}

fn include_wallet(
    owned: &mut [Option<Coin>], coins: &[Coin], Ghost(seen): Ghost<ISet<Coin>>,
) -> (row: Vec<Option<Coin>>)
    requires
        represents(old(owned)@, seen),
        forall|k: int| 0 <= k < coins.len() ==> coins@[k].point < old(owned).len(),
    ensures
        final(owned).len() == old(owned).len(),
        represents(final(owned)@, seen.union(coins@.to_iset())),
        row@ == entries(coins@),
{
    let mut row = Vec::new();
    let mut i = 0;
    while i < coins.len()
        invariant
            i <= coins.len(), owned.len() == old(owned).len(),
            forall|k: int| 0 <= k < coins.len() ==> coins@[k].point < owned.len(),
            represents(owned@, seen.union(coins@.take(i as int).to_iset())),
            row@ == entries(coins@.take(i as int)),
        decreases coins.len() - i,
    {
        let coin = coins[i];
        let ghost prefix = coins@.take(i as int);
        record(owned, coin, Ghost(seen.union(prefix.to_iset())));
        row.push(Some(coin));

        proof {
            let next = coins@.take(i + 1);
            assert(next =~= prefix.push(coin));
            assert(next =~= prefix + seq![coin]);
            Seq::lemma_to_iset_insert_commutes(prefix, coin);
            assert(next.to_iset() =~= prefix.to_iset().insert(coin));
            assert(seen.union(next.to_iset()) =~= seen.union(prefix.to_iset()).insert(coin));
            assert(row@ =~= entries(next));
        }
        i += 1;
    }

    assert(coins@.take(i as int) =~= coins@);
    row
}

/// Four disjoint buckets of unspent outputs
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortfolioBalance {
    /// Confirmed funds
    pub confirmed: u64,
    /// Pending change
    pub trusted_pending: u64,
    /// Other pending outputs
    pub untrusted_pending: u64,
    /// Immature rewards
    pub immature: u64,
}

impl PortfolioBalance {
    /// Mathematical sum before any machine arithmetic
    pub open spec fn total(self) -> nat {
        self.confirmed as nat + self.trusted_pending as nat
            + self.untrusted_pending as nat + self.immature as nat
    }

    /// Value in a single category
    pub open spec fn bucket(self, k: Category) -> nat {
        match k {
            Category::Confirmed => self.confirmed as nat,
            Category::TrustedPending => self.trusted_pending as nat,
            Category::UntrustedPending => self.untrusted_pending as nat,
            Category::Immature => self.immature as nat,
        }
    }

    fn add(&mut self, c: Coin)
        requires old(self).total() + c.sats <= u64::MAX,
        ensures
            final(self).total() == old(self).total() + c.sats,
            forall|k: Category| final(self).bucket(k) == old(self).bucket(k)
                + if k == c.category { c.sats as nat } else { 0nat },
    {
        match c.category {
            Category::Confirmed => self.confirmed += c.sats,
            Category::TrustedPending => self.trusted_pending += c.sats,
            Category::UntrustedPending => self.untrusted_pending += c.sats,
            Category::Immature => self.immature += c.sats,
        }
    }
}

/// Sum of unspent slots, optionally restricted to one category
pub open spec fn unspent(s: Seq<Option<Coin>>, spent: Seq<bool>, category: Option<Category>) -> nat
    decreases s.len(),
{
    if s.len() == 0 {
        0
    } else {
        let prefix = unspent(s.drop_last(), spent, category);
        match s.last() {
            Some(c) if !spent[c.point as int] && (category == None || category == Some(c.category))
                => prefix + c.sats as nat,
            _ => prefix,
        }
    }
}

/// Exact total and separate bucket sums
pub open spec fn accounts(b: PortfolioBalance, s: Seq<Option<Coin>>, spent: Seq<bool>) -> bool {
    &&& b.total() == unspent(s, spent, None)
    &&& forall|k: Category| b.bucket(k) == unspent(s, spent, Some(k))
}

proof fn prefix_bound(s: Seq<Option<Coin>>, spent: Seq<bool>, n: int)
    requires 0 <= n <= s.len(),
    ensures unspent(s.take(n), spent, None) <= unspent(s, spent, None),
    decreases s.len() - n,
{
    if n == s.len() {
        assert(s.take(n) =~= s);
    } else {
        assert(s.drop_last().take(n) =~= s.take(n));
        prefix_bound(s.drop_last(), spent, n);
    }
}

fn tally(s: &[Option<Coin>], spent: &[bool]) -> (b: PortfolioBalance)
    requires
        unspent(s@, spent@, None) <= u64::MAX,
        forall|i: int| 0 <= i < s.len() ==> match #[trigger] s@[i] {
            Some(c) => c.point < spent.len(),
            None => true,
        },
    ensures accounts(b, s@, spent@),
{
    let mut b = PortfolioBalance {
        confirmed: 0, trusted_pending: 0, untrusted_pending: 0, immature: 0,
    };

    let mut i = 0;
    while i < s.len()
        invariant
            i <= s.len(), accounts(b, s@.take(i as int), spent@),
            unspent(s@, spent@, None) <= u64::MAX,
            forall|k: int| 0 <= k < s.len() ==> match #[trigger] s@[k] {
                Some(c) => c.point < spent.len(),
                None => true,
            },
        decreases s.len() - i,
    {
        let ghost next = s@.take(i + 1);
        proof {
            assert(next.drop_last() =~= s@.take(i as int));
            assert(next.last() == s@[i as int]);
            prefix_bound(s@, spent@, i + 1);
        }

        match s[i] {
            Some(c) if !spent[c.point] => b.add(c),
            _ => {},
        }

        assert forall|k: Category| b.bucket(k) == unspent(next, spent@, Some(k)) by {}
        i += 1;
    }

    assert(s@.take(i as int) =~= s@);
    b
}

/// Independent summary counters
pub enum Counter {
    Hidden,
    Unsynced,
    Stale,
}

/// Exact multiplicity of matching rows
pub open spec fn count(rows: Seq<Wallet>, kind: Counter) -> nat
    decreases rows.len(),
{
    if rows.len() == 0 {
        0
    } else {
        let (hidden, freshness) = rows.last().status();
        let matches = match kind {
            Counter::Hidden => hidden,
            Counter::Unsynced => freshness == Freshness::Unsynced,
            Counter::Stale => freshness == Freshness::Stale,
        };
        count(rows.drop_last(), kind) + if matches { 1nat } else { 0nat }
    }
}

proof fn count_bound(rows: Seq<Wallet>, n: int, kind: Counter)
    requires 0 <= n <= rows.len(),
    ensures count(rows.take(n), kind) <= count(rows, kind),
    decreases rows.len() - n,
{
    if n == rows.len() {
        assert(rows.take(n) =~= rows);
    } else {
        assert(rows.drop_last().take(n) =~= rows.take(n));
        count_bound(rows.drop_last(), n, kind);
    }
}

/// Portfolio totals and individual wallet contributions in sidebar order
#[derive(Debug)]
pub struct PortfolioView {
    /// One entry per outpoint in the shared index
    pub owned: Vec<Option<Coin>>,
    /// Unspent amounts before cross-wallet deduplication
    pub balances: Vec<PortfolioBalance>,
    /// Unspent amounts after cross-wallet deduplication
    pub visible_balance: PortfolioBalance,
    /// Rows with hidden amounts
    pub hidden_wallets: u32,
    /// Rows without a complete sync, including unavailable rows
    pub unsynced_wallets: u32,
    /// Rows with outdated data
    pub stale_wallets: u32,
}

/// Exact specification for a fully built portfolio
pub open spec fn projects(v: &PortfolioView, rows: Seq<Wallet>, spent: Seq<bool>) -> bool {
    &&& v.owned.len() == spent.len()
    &&& represents(v.owned@, visible(rows))
    &&& accounts(v.visible_balance, v.owned@, spent)
    &&& v.balances.len() == rows.len()
    &&& forall|k: int| 0 <= k < rows.len() ==>
        accounts(v.balances@[k], entries(rows[k].coins()), spent)
    &&& v.hidden_wallets == count(rows, Counter::Hidden)
    &&& v.unsynced_wallets == count(rows, Counter::Unsynced)
    &&& v.stale_wallets == count(rows, Counter::Stale)
}

/// Index validity and representable per-wallet totals
pub open spec fn valid_rows(rows: Seq<Wallet>, spent: Seq<bool>) -> bool {
    forall|i: int| 0 <= i < rows.len() ==> {
        let coins = #[trigger] rows[i].coins();
        &&& unspent(entries(coins), spent, None) <= u64::MAX
        &&& forall|k: int| 0 <= k < coins.len() ==> coins[k].point < spent.len()
    }
}

/// Compute balances after canonical payments and spent outpoints are known
pub fn build(rows: &[Wallet], spent: &[bool]) -> (v: PortfolioView)
    requires
        valid_rows(rows@, spent@),
        forall|kind: Counter| count(rows@, kind) <= u32::MAX,
        forall|map: Seq<Option<Coin>>| map.len() == spent.len()
            && represents(map, visible(rows@)) ==> unspent(map, spent@, None) <= u64::MAX,
    ensures projects(&v, rows@, spent@),
{
    let mut owned = vec![None::<Coin>; spent.len()];
    let mut balances = Vec::new();
    let mut hidden_wallets = 0u32;
    let mut unsynced_wallets = 0u32;
    let mut stale_wallets = 0u32;
    let mut i = 0;

    while i < rows.len()
        invariant
            i <= rows.len(), valid_rows(rows@, spent@),
            forall|kind: Counter| count(rows@, kind) <= u32::MAX,
            owned.len() == spent.len(),
            represents(owned@, visible(rows@.take(i as int))),
            balances.len() == i,
            forall|k: int| 0 <= k < i ==>
                accounts(balances@[k], entries(rows@[k].coins()), spent@),
            hidden_wallets <= i, unsynced_wallets <= i, stale_wallets <= i,
            hidden_wallets == count(rows@.take(i as int), Counter::Hidden),
            unsynced_wallets == count(rows@.take(i as int), Counter::Unsynced),
            stale_wallets == count(rows@.take(i as int), Counter::Stale),
        decreases rows.len() - i,
    {
        let (hidden, freshness, coins) = rows[i].parts();
        let ghost prefix = rows@.take(i as int);
        let row = include_wallet(&mut owned, coins, Ghost(visible(prefix)));
        balances.push(tally(&row, spent));

        proof {
            let next = rows@.take(i + 1);
            assert(next =~= prefix.push(rows@[i as int]));
            assert(next.drop_last() =~= prefix);
            count_bound(rows@, i + 1, Counter::Hidden);
            count_bound(rows@, i + 1, Counter::Stale);
            count_bound(rows@, i + 1, Counter::Unsynced);
        }

        if hidden {
            hidden_wallets += 1;
        }

        match freshness {
            Freshness::Stale => stale_wallets += 1,
            Freshness::Unsynced => unsynced_wallets += 1,
            Freshness::Synced => {},
        }

        proof { append_wallet(prefix, rows@[i as int]); }
        i += 1;
    }

    assert(rows@.take(i as int) =~= rows@);
    let visible_balance = tally(&owned, spent);
    PortfolioView { owned, balances, visible_balance, hidden_wallets, unsynced_wallets, stale_wallets }
}

/// Equal outpoints have one amount, even if their categories differ
pub open spec fn agree(seen: ISet<Coin>) -> bool {
    forall|a: Coin, b: Coin| seen.contains(a) && seen.contains(b) && a.point == b.point
        ==> a.sats == b.sats
}

/// Any permutation of the wallet list has the same map and all four balances
pub proof fn permutation_invariance(
    a: Seq<Wallet>, b: Seq<Wallet>, spent: Seq<bool>, x: &PortfolioView, y: &PortfolioView,
)
    requires
        a.to_multiset() == b.to_multiset(),
        agree(visible(a)),
        projects(x, a, spent), projects(y, b, spent),
    ensures x.owned@ == y.owned@, x.visible_balance == y.visible_balance,
{
    assert forall|w: Wallet| a.contains(w) == b.contains(w) by {
        vstd::seq_lib::to_multiset_contains(a, w);
        vstd::seq_lib::to_multiset_contains(b, w);
    }
    assert(visible(a) =~= visible(b));
    assert forall|i: int| 0 <= i < spent.len() implies x.owned@[i] == y.owned@[i] by {
        if let Some(c) = x.owned@[i] {
            assert(visible(a).contains(c));
            assert(y.owned@[i] is Some);
            let d = y.owned@[i]->Some_0;
            assert(visible(a).contains(d));
            assert(c.category.rank() == d.category.rank());
            assert(c.category == d.category);
        } else if let Some(d) = y.owned@[i] {
            assert(visible(a).contains(d));
            assert(false);
        }
    }
    assert(x.owned@ =~= y.owned@);
    assert forall|k: Category| x.visible_balance.bucket(k) == y.visible_balance.bucket(k) by {}
    assert(x.visible_balance.bucket(Category::Confirmed) == y.visible_balance.bucket(Category::Confirmed));
    assert(x.visible_balance.bucket(Category::TrustedPending) == y.visible_balance.bucket(Category::TrustedPending));
    assert(x.visible_balance.bucket(Category::UntrustedPending) == y.visible_balance.bucket(Category::UntrustedPending));
    assert(x.visible_balance.bucket(Category::Immature) == y.visible_balance.bucket(Category::Immature));
}

}
