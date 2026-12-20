use std::collections::HashSet;

use bdk_wallet::{
    KeychainKind, LocalOutput, Utxo, WeightedUtxo,
    bitcoin::{
        Amount, FeeRate, OutPoint, ScriptBuf, TxOut, Txid, WPubkeyHash, Weight, hashes::Hash as _,
        key::rand::rngs::mock::StepRng,
    },
    chain::ChainPosition,
    coin_selection::{CoinSelectionAlgorithm, Excess},
};

use super::{CoveDefaultCoinSelection, DeterministicRandomDraw};

fn coin(vout: u32, sats: u64) -> WeightedUtxo {
    WeightedUtxo {
        satisfaction_weight: Weight::from_wu(107),
        utxo: Utxo::Local(LocalOutput {
            outpoint: OutPoint { txid: Txid::from_byte_array([7; 32]), vout },
            txout: TxOut { value: Amount::from_sat(sats), script_pubkey: ScriptBuf::new() },
            keychain: KeychainKind::External,
            is_spent: false,
            derivation_index: vout,
            chain_position: ChainPosition::Unconfirmed { first_seen: Some(1), last_seen: Some(1) },
        }),
    }
}

fn check_selection(selector: impl CoinSelectionAlgorithm) {
    let script = ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([1; 20]));
    let coins = [coin(0, 1_000), coin(1, 2_000), coin(2, 4_000)];
    let mut rng = StepRng::new(1, 13);
    let mut outcomes = [0; 3];

    // each coin can be absent, optional, required or in both lists
    for pattern in 0u32..64 {
        let candidates = |bit: u32| {
            coins
                .iter()
                .enumerate()
                .filter(|(i, _)| pattern & (bit << (2 * i)) != 0)
                .map(|(_, coin)| coin.clone())
                .collect::<Vec<_>>()
        };

        let required = candidates(1);
        let optional = candidates(2);
        let present = coins
            .iter()
            .enumerate()
            .filter(|(i, _)| pattern & (3u32 << (2 * i)) != 0)
            .map(|(_, coin)| coin.utxo.txout().value.to_sat())
            .collect::<Vec<_>>();
        let available: u64 = present.iter().sum();

        for rate in [0, 1, 2, 10] {
            let fee_rate = FeeRate::from_sat_per_vb(rate).unwrap();

            for target in [500, 606, 607, 608, 1_001, 2_500, 6_000, 7_000, 7_001] {
                for copies in 1..=2 {
                    let selection = selector.coin_select(
                        required.iter().cycle().take(required.len() * copies).cloned().collect(),
                        optional.iter().cycle().take(optional.len() * copies).cloned().collect(),
                        fee_rate,
                        Amount::from_sat(target),
                        &script,
                        &mut rng,
                    );

                    let Ok(selection) = selection else {
                        outcomes[0] += 1;
                        assert!(available < target + rate * 68 * present.len() as u64);
                        continue;
                    };

                    let used: HashSet<_> = selection.selected.iter().map(Utxo::outpoint).collect();
                    assert_eq!(
                        used.len(),
                        selection.selected.len(),
                        "pattern {pattern}, copies {copies}"
                    );
                    assert!(required.iter().all(|coin| used.contains(&coin.utxo.outpoint())));
                    let inputs: u64 =
                        selection.selected.iter().map(|u| u.txout().value.to_sat()).sum();
                    assert!(inputs <= available);
                    assert_eq!(selection.fee_amount.to_sat(), rate * 68 * used.len() as u64);

                    let (change, extra_fee) = match selection.excess {
                        Excess::Change { amount, fee } => {
                            outcomes[1] += 1;
                            assert!(amount >= script.minimal_non_dust());
                            assert_eq!(fee.to_sat(), rate * 31);
                            (amount.to_sat(), fee.to_sat())
                        }

                        Excess::NoChange { remaining_amount, change_fee, dust_threshold } => {
                            outcomes[2] += 1;
                            assert_eq!(dust_threshold, script.minimal_non_dust());
                            assert!(remaining_amount < dust_threshold + change_fee);
                            (0, remaining_amount.to_sat())
                        }
                    };

                    assert_eq!(inputs, target + change + selection.fee_amount.to_sat() + extra_fee);
                }
            }
        }
    }

    assert!(outcomes.iter().all(|count| *count > 0));
}

#[test]
fn formal_default_selection() {
    for seed in [0, 1, 42, u64::MAX] {
        check_selection(CoveDefaultCoinSelection::new(seed));
    }
}

#[test]
fn formal_random_draw() {
    for seed in [0, 1, 42, u64::MAX] {
        check_selection(DeterministicRandomDraw::new(seed));
    }
}
