use cove_verus::coin_selection::{
    Coin, Excess, InsufficientFunds, dedup_candidates, select_sorted_utxos, shuffle_coins,
};

fn coin(point: usize, sats: u64) -> Coin {
    Coin { point, sats, weight: 165 + 107 }
}

#[test]
fn p2wpkh_change_and_dust() {
    let inputs = [coin(0, 1_000)];
    let select = |target| select_sorted_utxos(&inputs, 0, 250, target, 31, 294);
    let funded = select(607).unwrap();
    assert_eq!(funded.selected, inputs);
    assert_eq!((funded.selected_sum, funded.fee_amount), (1_000, 68));
    assert_eq!(funded.excess, Excess::Change { amount: 294, fee: 31 });
    assert_eq!(
        select(608).unwrap().excess,
        Excess::NoChange { remaining_amount: 324, change_fee: 31, dust_threshold: 294 }
    );
    assert_eq!(select(933), Err(InsufficientFunds { needed: 1_001, available: 1_000 }));
}

#[test]
fn first_copy_wins_and_required_inputs_survive_early_funding() {
    let a = coin(7, 1_000);
    let b = coin(8, 2_000);
    let c = coin(9, 4_000);
    let (mut required, optional) =
        dedup_candidates(&[a, coin(7, 200), b, b], &[c, a, b, coin(9, 400)]);

    assert_eq!(required, [a, b]);
    assert_eq!(optional, [c]);
    required.extend(optional);
    let result = select_sorted_utxos(&required, 2, 251, 500, 32, 294).unwrap();
    assert_eq!(result.selected, [a, b]);
    assert_eq!(result.fee_amount, 138);
    assert_eq!(result.excess, Excess::Change { amount: 2_330, fee: 32 });
}

#[test]
fn fisher_yates_uses_descending_indices_including_self_swaps() {
    let [a, b, c, d] = [0, 1, 2, 3].map(|point| coin(point, 100));
    let mut list = vec![a, b, c, d];
    assert_eq!(shuffle_coins(&mut list, &[0, 1, 0, 1]), 3);
    assert_eq!(list, [c, d, a, b]);
    assert_eq!(shuffle_coins(&mut [], &[]), 0);
    assert_eq!(shuffle_coins(&mut [a], &[0]), 0);
}

#[test]
fn all_required_and_optional_patterns_match_the_three_coin_fixture() {
    let coins = [coin(0, 1_000), coin(1, 2_000), coin(2, 4_000)];

    for pattern in 0u32..64 {
        let present = |c: &Coin, mask: u32| pattern & (mask << (2 * c.point)) != 0;
        let copies = |mask| {
            let list = coins.into_iter().filter(|c| present(c, mask)).collect::<Vec<_>>();
            list.repeat(2)
        };

        let (mut inputs, optional) = dedup_candidates(&copies(1), &copies(2));
        let required = inputs.len();
        inputs.extend(optional);
        let available: u64 = coins.iter().filter(|c| present(c, 3)).map(|c| c.sats).sum();

        assert_eq!(inputs.len(), coins.iter().filter(|c| present(c, 3)).count());
        for rate in [0, 1, 2, 10] {
            for target in [500, 606, 607, 608, 1_001, 2_500, 6_000, 7_000, 7_001] {
                let result =
                    select_sorted_utxos(&inputs, required, rate * 250, target, rate * 31, 294);
                let needed = target + 68 * rate * inputs.len() as u64;

                if needed > available {
                    assert_eq!(result, Err(InsufficientFunds { needed, available }));
                    continue;
                }

                let result = result.unwrap();
                assert!(
                    coins.iter().filter(|c| present(c, 1)).all(|c| result.selected.contains(c))
                );
                assert_eq!(result.fee_amount, 68 * rate * result.selected.len() as u64);
                let total: u64 = result.selected.iter().map(|c| c.sats).sum();
                let remaining = total - target - result.fee_amount;
                let expected = if remaining >= rate * 31 + 294 {
                    Excess::Change { amount: remaining - rate * 31, fee: rate * 31 }
                } else {
                    Excess::NoChange {
                        remaining_amount: remaining,
                        change_fee: rate * 31,
                        dust_threshold: 294,
                    }
                };

                assert_eq!(result.selected_sum, total);
                assert_eq!(result.excess, expected);
            }
        }
    }
}
