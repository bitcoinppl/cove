//! An unobserved ancestor must enter the portfolio with a winning descendant

use super::{OutPoint, Pending, TestPayment, assert_winners, output, spend};

fn observed(id: OutPoint, time: u64, inputs: &[OutPoint]) -> TestPayment {
    spend(id, Pending { last_seen: Some(time) }, inputs)
}

fn ancestor(id: OutPoint, inputs: &[OutPoint]) -> TestPayment {
    spend(id, Pending { last_seen: None }, inputs)
}

#[test]
fn only_observed_spends_can_break_a_dependency_tie() {
    let [x, y, z, w, a, p, q, c, b, e] = [1, 2, 3, 4, 10, 6, 7, 8, 9, 5].map(output);
    assert_winners(
        vec![
            ancestor(a, &[x]),
            ancestor(p, &[z]),
            ancestor(q, &[w]),
            observed(c, 30, &[a, y, z]),
            observed(b, 40, &[q, y]),
            observed(e, 50, &[p, x, w]),
        ],
        &[e, p],
        1,
    );
}

#[test]
fn losing_the_last_child_releases_the_ancestor_input() {
    let [x, y, a, q, c, b, e] = [1, 2, 4, 3, 5, 6, 7].map(output);
    assert_winners(
        vec![
            ancestor(a, &[x]),
            ancestor(q, &[x]),
            observed(c, 30, &[a, y]),
            observed(b, 40, &[y]),
            observed(e, 25, &[q]),
        ],
        &[b, q, e],
        2,
    );
}

#[test]
fn newer_package_beats_older_independent_spend_in_a_tie() {
    let [x, y, a, q, c, b, e] = [1, 2, 4, 3, 5, 6, 7].map(output);
    assert_winners(
        vec![
            ancestor(a, &[x]),
            ancestor(q, &[x]),
            observed(c, 30, &[a, y]),
            observed(b, 20, &[y]),
            observed(e, 25, &[q]),
        ],
        &[a, c],
        1,
    );
}

#[test]
fn newer_child_wins_between_unobserved_parents_regardless_of_parent_id() {
    let [x, a, q, c, e] = [1, 3, 2, 4, 5].map(output);
    for (older, newer) in [(a, q), (q, a)] {
        assert_winners(
            vec![
                ancestor(older, &[x]),
                ancestor(newer, &[x]),
                observed(c, 30, &[older]),
                observed(e, 50, &[newer]),
            ],
            &[e, newer],
            1,
        );
    }
}

#[test]
fn observed_replacement_beats_an_unobserved_parent_with_a_newer_child() {
    let [x, m, r, c] = [1, 2, 3, 4].map(output);
    assert_winners(vec![ancestor(m, &[x]), observed(r, 20, &[x]), observed(c, 30, &[m])], &[r], 1);
}

#[test]
fn a_shared_ancestor_survives_with_either_one_or_two_winning_children() {
    let [x, y, u, first, second, b] = [1, 2, 3, 4, 5, 6].map(output);
    let other = OutPoint::new(u.txid, 1);
    assert_winners(
        vec![ancestor(u, &[x]), observed(first, 30, &[u]), observed(second, 40, &[other])],
        &[u, first, second],
        2,
    );

    assert_winners(
        vec![
            ancestor(u, &[x]),
            observed(first, 30, &[u]),
            observed(second, 40, &[other, y]),
            observed(b, 50, &[y]),
        ],
        &[b, u, first],
        2,
    );
}

#[test]
fn incompatible_unobserved_parents_do_not_reject_a_valid_sibling() {
    let [x, u1, u2, bad, good] = [1, 2, 3, 4, 5].map(output);
    assert_winners(
        vec![
            ancestor(u1, &[x]),
            ancestor(u2, &[x]),
            observed(bad, 30, &[u1, u2]),
            observed(good, 20, &[OutPoint::new(u1.txid, 1)]),
        ],
        &[u1, good],
        2,
    );
}

#[test]
fn observed_ancestors_block_and_release_a_child_through_unobserved_parents() {
    let [x, y, p, u, c, b, r] = [1, 2, 3, 4, 5, 6, 7].map(output);
    let chain = || {
        vec![
            observed(p, 10, &[x]),
            ancestor(u, &[p]),
            observed(c, 30, &[u, y]),
            observed(b, 25, &[y]),
        ]
    };
    assert_winners(chain(), &[p, u, c], 1);

    let mut replaced = chain();
    replaced.push(observed(r, 20, &[x]));
    assert_winners(replaced, &[r, b], 2);
}

#[test]
fn accepting_a_shared_parent_promotes_the_remaining_sibling_in_a_tie() {
    let [x, y, z, u, first, sibling, b, d, e] = [1, 2, 3, 4, 5, 6, 7, 8, 9].map(output);
    let other = OutPoint::new(u.txid, 1);

    // once first wins, sibling and b are both independent and their children block each other
    assert_winners(
        vec![
            ancestor(u, &[x]),
            observed(first, 100, &[u]),
            observed(sibling, 60, &[other, y]),
            observed(b, 50, &[z]),
            observed(d, 90, &[b, y]),
            observed(e, 80, &[sibling, z]),
        ],
        &[u, first, sibling, e],
        2,
    );
}

mod scaling {
    use std::collections::HashSet;

    use bitcoin::{OutPoint, Txid, hashes::Hash as _};

    use super::super::{WalletMetadata, canonical_payments, projection, test_support};
    use super::{TestPayment, ancestor, observed};

    fn point(id: u32) -> OutPoint {
        let mut bytes = [0; 32];
        bytes[..4].copy_from_slice(&id.to_le_bytes());
        OutPoint::new(Txid::from_byte_array(bytes), 0)
    }

    fn check(transactions: Vec<TestPayment>, expected: Vec<OutPoint>) -> usize {
        let size = transactions.len();
        let rows = [(WalletMetadata::preview_new(), Some(projection(transactions)))];
        let expected: HashSet<_> = expected.into_iter().map(|point| point.txid).collect();

        test_support::take_work();
        test_support::take_allocations();
        let actual: HashSet<_> = canonical_payments(&rows).into_keys().collect();
        let work = test_support::take_work();
        let allocations = test_support::take_allocations();

        assert_eq!(actual, expected);

        // bound storage separately so copying prefixes cannot raise the traversal budget
        assert!(
            (1..=4 * size).contains(&allocations),
            "{allocations} trie nodes for {size} transactions"
        );
        assert!(work <= 12 * size + 4 * allocations, "{work} steps for {size} transactions");
        work
    }

    fn shared_chain(contested: bool) {
        let length = 1_000;
        let x = point(0);
        let mut transactions = Vec::new();
        let mut expected = Vec::new();

        for i in 1..=length {
            let mut inputs = vec![point(i - 1)];
            if contested {
                // the parallel chain keeps every extra input contested until the last bad child loses
                let extra = point(2 * length + i);
                inputs.push(extra);
                let previous = if i == 1 { point(6_000) } else { point(length + i - 1) };
                transactions.push(ancestor(point(length + i), &[previous, extra]));
            }

            transactions.push(ancestor(point(i), &inputs));
            expected.push(point(i));
            transactions.push(observed(point(3 * length + i), 3, &[point(length), x]));
        }

        if contested {
            transactions.push(observed(point(5_000), 1, &[point(2 * length)]));
        }

        let good = point(5_001);
        transactions.push(observed(good, 2, &[OutPoint::new(point(length).txid, 1)]));
        expected.push(good);
        check(transactions, expected);
    }

    #[test]
    fn repeated_child_conflicts_share_a_long_chain() {
        shared_chain(false);
    }

    #[test]
    fn repeated_child_conflicts_share_a_chain_with_every_input_contested() {
        shared_chain(true);
    }

    #[test]
    fn repeated_diamonds_check_two_incompatible_chains_once() {
        let length = 500;
        let x = point(0);
        let mut transactions = Vec::new();
        let mut expected = Vec::new();

        for i in 1..=length {
            let other = if i == 1 { x } else { point(length + i - 1) };
            transactions.push(ancestor(point(i), &[point(i - 1)]));
            transactions.push(ancestor(point(length + i), &[other]));
            expected.push(point(i));
            transactions.push(observed(
                point(2 * length + i),
                3,
                &[point(length), point(2 * length)],
            ));
        }

        let good = point(3 * length + 1);
        transactions.push(observed(good, 2, &[OutPoint::new(point(length).txid, 1)]));
        expected.push(good);
        check(transactions, expected);
    }

    #[test]
    fn one_inconsistent_parent_rejects_all_its_children() {
        let [x, left, right, parent, good] = [0, 1, 2, 3, 4].map(point);
        let mut transactions = vec![
            ancestor(left, &[x]),
            ancestor(right, &[x]),
            ancestor(parent, &[left, right]),
            observed(good, 2, &[OutPoint::new(left.txid, 1)]),
        ];

        transactions.extend((5..505).map(|id| observed(point(id), 3, &[parent])));
        let work = check(transactions, vec![left, good]);

        // one failed parent check rejects all 500 children before they can be collected
        assert!(work < 20, "{work} steps for one inconsistent parent");
    }

    #[test]
    fn a_shared_owner_in_both_branches_is_one_spend() {
        let [x, y, z, root, left, right, rival, good, other] =
            [0, 1, 2, 3, 4, 5, 6, 7, 8].map(point);
        let transactions = vec![
            ancestor(root, &[x]),
            ancestor(left, &[root, y]),
            ancestor(right, &[OutPoint::new(root.txid, 1), z]),
            ancestor(rival, &[x, y, z]),
            observed(good, 20, &[left, right]),
            observed(other, 10, &[rival]),
        ];

        check(transactions, vec![root, left, right, good]);
    }

    #[test]
    fn cached_ancestry_stops_at_a_parent_accepted_by_a_sibling() {
        let [x, y, root, branch, rival, first, second, bad, left, right, a, b] =
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11].map(point);
        let transactions = vec![
            ancestor(root, &[x]),
            ancestor(branch, &[root]),
            ancestor(rival, &[x]),
            ancestor(left, &[y]),
            ancestor(right, &[y]),
            observed(bad, 50, &[branch, x]),
            observed(first, 40, &[OutPoint::new(root.txid, 1)]),
            observed(second, 30, &[branch, left]),
            observed(a, 10, &[rival]),
            observed(b, 10, &[right]),
        ];

        check(transactions, vec![root, branch, first, second, left]);
    }

    #[test]
    fn branching_chain_shares_its_contested_prefixes() {
        let length = 1_000;
        let mut transactions = Vec::new();
        let mut expected = Vec::new();

        for i in 1..=length {
            let input = point(2 * length + i);
            let previous = if i == 1 { point(5_000) } else { point(length + i - 1) };
            let parent = point(i);
            let side = point(3 * length + i);
            transactions.push(ancestor(parent, &[point(i - 1), input]));
            transactions.push(ancestor(point(length + i), &[previous, input]));
            transactions.push(observed(side, 2, &[OutPoint::new(parent.txid, 1)]));
            expected.extend([parent, side]);
        }

        // each side payment keeps an earlier version of the summary alive
        let tip = point(5_001);
        transactions.push(observed(point(5_002), 1, &[point(2 * length)]));
        transactions.push(observed(tip, 3, &[point(length)]));
        expected.push(tip);
        check(transactions, expected);
    }

    fn wide_package(keep_peers: bool) {
        let [x, a, b, bad, left, right, rival, other, good] =
            [0, 1, 2, 3, 4, 5, 6, 7, 8].map(point);
        let mut transactions =
            vec![ancestor(a, &[x]), ancestor(b, &[x]), observed(bad, 50, &[a, b])];
        let mut expected = vec![good];

        if keep_peers {
            transactions.push(observed(left, 20, &[a]));
            transactions.push(observed(right, 10, &[b]));
            expected.extend([a, left]);
        }

        let inputs: Vec<_> = (1_000..1_500).map(point).collect();
        let parents: Vec<_> = (2_000..2_500).map(point).collect();

        for (&parent, &input) in parents.iter().zip(&inputs) {
            transactions.push(ancestor(parent, &[input]));
        }

        // the rival forces a check of all parents after the unrelated bad spend fails
        transactions.push(ancestor(rival, &inputs));
        transactions.push(observed(other, 1, &[rival]));
        transactions.push(observed(good, 40, &parents));
        expected.extend(parents);
        check(transactions, expected);
    }

    #[test]
    fn wide_package_skips_unrelated_live_conflicts() {
        wide_package(true);
    }

    #[test]
    fn wide_package_skips_pruned_conflicts() {
        wide_package(false);
    }

    #[test]
    fn child_conflict_precedes_merging_compatible_chains() {
        let length = 500;
        let mut transactions = Vec::new();
        let mut expected = Vec::new();
        let mut contested = Vec::new();

        for i in 1..=2 * length {
            let previous = if i == length + 1 { point(5_000) } else { point(i - 1) };
            let input = point(2 * length + i);
            contested.push(input);
            transactions.push(ancestor(point(i), &[previous, input]));
            expected.push(point(i));
        }

        let parents = [point(length), point(2 * length)];
        let [rival, other, good] = [5_001, 5_002, 5_003].map(point);
        transactions.push(ancestor(rival, &contested));
        transactions.push(observed(other, 1, &[rival]));
        transactions.push(observed(good, 2, &parents));
        expected.push(good);

        for i in 1..=length {
            transactions.push(observed(
                point(4 * length + i),
                3,
                &[parents[0], parents[1], contested[0]],
            ));
        }

        check(transactions, expected);
    }

    #[test]
    fn repeated_joins_reuse_cached_ancestor_maps() {
        let count = 256u32;
        let left_inputs: Vec<_> = (1..=count).map(point).collect();
        let right_inputs: Vec<_> = (count + 1..=2 * count).map(point).collect();
        let all_inputs: Vec<_> = left_inputs.iter().chain(&right_inputs).copied().collect();

        let left = point(10_000);
        let right = point(10_001);
        let rival = point(10_002);
        let other = point(10_003);
        let good = point(10_004);

        let mut transactions = vec![
            ancestor(left, &left_inputs),
            ancestor(right, &right_inputs),
            ancestor(rival, &all_inputs),
            observed(other, 1, &[rival]),
        ];
        let mut expected = vec![left, right, good];
        let mut children = Vec::with_capacity(count as usize);

        for i in 0..count {
            let child = point(20_000 + i);
            transactions.push(ancestor(
                child,
                &[OutPoint::new(left.txid, i), OutPoint::new(right.txid, i)],
            ));
            children.push(child);
            expected.push(child);
        }

        transactions.push(observed(good, 2, &children));
        let rows = [(WalletMetadata::preview_new(), Some(projection(transactions)))];
        let expected: HashSet<_> = expected.into_iter().map(|point| point.txid).collect();

        test_support::take_work();
        test_support::take_allocations();
        let actual: HashSet<_> = canonical_payments(&rows).into_keys().collect();
        let work = test_support::take_work();
        let allocations = test_support::take_allocations();

        assert_eq!(actual, expected);
        // without join caching, N children merging N-input parents allocate Theta(N^2) nodes
        assert!(
            allocations <= 8 * count as usize,
            "{allocations} trie nodes for {count} repeated joins"
        );
        assert!(work <= 64 * count as usize, "{work} steps for {count} repeated joins");
    }
}
