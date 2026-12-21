use cove_verus::portfolio_balance::{
    Category::{Confirmed, Immature, TrustedPending, UntrustedPending},
    Coin,
    Freshness::{Stale, Synced, Unsynced},
    PortfolioBalance,
    Wallet::{Hidden, Unavailable, Visible},
    build,
};
use cove_verus::portfolio_graph::{Observation, Position, collect_package, resolve_canonical};

fn balance(
    confirmed: u64,
    trusted_pending: u64,
    untrusted_pending: u64,
    immature: u64,
) -> PortfolioBalance {
    PortfolioBalance { confirmed, trusted_pending, untrusted_pending, immature }
}

#[test]
fn shared_outputs_count_once_in_either_wallet_order() {
    let shared = Coin { point: 0, sats: 30_000, category: TrustedPending };
    let external = Coin { category: UntrustedPending, ..shared };
    let change = Coin { point: 1, sats: 17_000, category: TrustedPending };
    let spent = Coin { point: 2, sats: 49_000, category: Confirmed };
    let reward = Coin { point: 3, sats: 100, category: Immature };
    let mut rows = [
        Visible(Synced, vec![shared, change, spent]),
        Visible(Stale, vec![external, spent, reward]),
        Hidden(Stale),
        Unavailable { hidden: true },
        Unavailable { hidden: false },
        Hidden(Unsynced),
    ];

    let mask = [false, false, true, false, false];
    let view = build(&rows, &mask);
    assert_eq!(view.owned, [Some(external), Some(change), Some(spent), Some(reward), None]);
    assert_eq!(view.visible_balance, balance(0, 17_000, 30_000, 100));
    assert_eq!(view.balances[0], balance(0, 47_000, 0, 0));
    assert_eq!(view.balances[1], balance(0, 0, 30_000, 100));
    assert_eq!(view.balances[2..], [balance(0, 0, 0, 0); 4]);
    assert_eq!((view.hidden_wallets, view.stale_wallets, view.unsynced_wallets), (3, 2, 3));

    rows.reverse();
    let reversed = build(&rows, &mask);
    assert_eq!(reversed.visible_balance, view.visible_balance);
    assert_eq!(reversed.owned, view.owned);
    assert_eq!(reversed.balances[5], view.balances[0]);
}

#[test]
fn maximum_balance_can_be_shared_without_adding_it_twice() {
    let c = Coin { point: 0, sats: u64::MAX, category: Confirmed };
    let rows = [Visible(Synced, vec![c]), Visible(Synced, vec![c])];
    assert_eq!(build(&rows, &[false]).visible_balance, balance(u64::MAX, 0, 0, 0));
    assert_eq!(build(&rows, &[true]).visible_balance, balance(0, 0, 0, 0));
    assert_eq!(Confirmed.merge(Immature), Immature);
}

#[test]
fn confirmation_beats_eviction_and_detached_anchors() {
    let pending =
        Observation { confirmation: None, detached: true, last_seen: Some(24), last_evicted: None };
    let evicted = Observation { last_evicted: Some(25), ..pending };
    let confirmed = Observation { confirmation: Some((10, 40)), ..pending };
    let later_block = Observation { confirmation: Some((11, 50)), ..pending };

    assert_eq!(pending.merge(evicted).position(false), None);
    let seen = Observation { last_seen: Some(26), ..pending };
    assert_eq!(evicted.merge(seen).position(false), Some(Position::Pending(Some(26))));
    assert_eq!(seen.position(true), None);
    assert_eq!(confirmed.merge(evicted).position(true), Some(Position::Confirmed((10, 40))));
    assert_eq!(later_block.merge(confirmed).confirmation, Some((10, 40)));
    assert_eq!(confirmed.merge(evicted), evicted.merge(confirmed));
}

#[test]
fn six_transactions_with_cycle_and_competing_spends() {
    let txs = [
        vec![(1, 0), (6, 0)],
        vec![(0, 0)],
        vec![(6, 0)],
        vec![(6, 0), (7, 0)],
        vec![(3, 0), (7, 0)],
        vec![(7, 0)],
    ];

    let result = resolve_canonical(&txs, &[0, 2], &[1, 3, 4, 5]);
    assert_eq!(result.confirmed.accepted, [2]);
    assert_eq!(result.confirmed.claimed_inputs, [(6, 0)]);
    assert_eq!(result.complete.accepted, [2, 5]);
    assert_eq!(result.complete.claimed_inputs, [(6, 0), (7, 0)]);
    assert_eq!(result.complete.rejected, [0, 1, 3, 4]);
}

#[test]
fn confirmed_diamond_accepts_one_shared_ancestor_and_blocks_a_replacement() {
    let txs = [
        vec![(6, 0)],
        vec![(0, 0)],
        vec![(0, 1)],
        vec![(1, 0), (2, 0)],
        vec![(6, 0)],
        vec![(3, 0)],
    ];

    let result = resolve_canonical(&txs, &[3], &[4, 5]);
    assert_eq!(result.confirmed.accepted, [0, 1, 2, 3]);
    assert_eq!(result.complete.accepted, [0, 1, 2, 3, 5]);
    assert_eq!(result.complete.rejected, [4]);
    assert_eq!(result.complete.claimed_inputs, [(6, 0), (0, 0), (0, 1), (1, 0), (2, 0), (3, 0)]);
}

#[test]
fn failed_child_does_not_reserve_its_parent_or_other_inputs() {
    let txs = [
        vec![(6, 0)],
        vec![(7, 0)],
        vec![(1, 0), (0, 0), (6, 0)],
        vec![(3, 0)],
        vec![(7, 0), (7, 0)],
        vec![(7, 0)],
    ];

    let mut result = resolve_canonical(&txs, &[0], &[]);
    for id in [2, 3, 4] {
        assert!(!collect_package(&txs, id, &mut result.complete));
        assert_eq!(result.complete, result.confirmed);
    }

    assert!(collect_package(&txs, 5, &mut result.complete));
    assert_eq!(result.complete.accepted, [0, 5]);
    assert_eq!(result.complete.claimed_inputs, [(6, 0), (7, 0)]);
}
