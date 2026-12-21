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
