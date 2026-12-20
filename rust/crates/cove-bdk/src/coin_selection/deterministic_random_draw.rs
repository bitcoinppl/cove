use bdk_wallet::{
    WeightedUtxo,
    bitcoin::{Amount, FeeRate, Script, key::rand::RngCore},
    coin_selection::{CoinSelectionAlgorithm, CoinSelectionResult, InsufficientFunds},
};
use rand::{Rng as _, SeedableRng as _};

use crate::util::select_sorted_utxos;

/// Pull UTXOs at random until we have enough to meet the target.
#[derive(Debug, Clone, Copy, Default)]
pub struct DeterministicRandomDraw {
    seed: u64,
}

impl CoinSelectionAlgorithm for DeterministicRandomDraw {
    fn coin_select<R: RngCore>(
        &self,
        required_utxos: Vec<WeightedUtxo>,
        optional_utxos: Vec<WeightedUtxo>,
        fee_rate: FeeRate,
        target_amount: Amount,
        drain_script: &Script,
        _rand: &mut R,
    ) -> Result<CoinSelectionResult, InsufficientFunds> {
        let mut candidates = super::Candidates::new(required_utxos, optional_utxos);
        self.shuffle_slice(&mut candidates.optional);

        let utxos = candidates
            .required
            .into_iter()
            .map(|utxo| (true, utxo))
            .chain(candidates.optional.into_iter().map(|utxo| (false, utxo)));

        select_sorted_utxos(utxos, fee_rate, target_amount, drain_script)
    }
}

impl DeterministicRandomDraw {
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self { seed }
    }

    // Modified version of the Fisher-Yates algorithm from BDK to use a custom RNG
    // The Knuth shuffling algorithm based on the original [Fisher-Yates method](https://en.wikipedia.org/wiki/Fisher%E2%80%93Yates_shuffle)
    pub fn shuffle_slice<T>(&self, list: &mut [T]) {
        let mut rng = rand::rngs::StdRng::seed_from_u64(self.seed);

        if list.is_empty() {
            return;
        }

        let mut current_index = list.len() - 1;
        while current_index > 0 {
            let random_index = rng.next_u32() as usize % (current_index + 1);
            list.swap(current_index, random_index);
            current_index -= 1;
        }
    }
}
