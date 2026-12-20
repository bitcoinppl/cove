mod cove_default;
mod deterministic_random_draw;

pub use cove_default::CoveDefaultCoinSelection;
pub use deterministic_random_draw::DeterministicRandomDraw;

use std::collections::HashSet;

use bdk_wallet::WeightedUtxo;

/// Each outpoint contributes its value once, with required coins taking precedence
struct Candidates {
    required: Vec<WeightedUtxo>,
    optional: Vec<WeightedUtxo>,
}

impl Candidates {
    fn new(mut required: Vec<WeightedUtxo>, mut optional: Vec<WeightedUtxo>) -> Self {
        let mut seen = HashSet::with_capacity(required.len() + optional.len());
        required.retain(|coin| seen.insert(coin.utxo.outpoint()));
        optional.retain(|coin| seen.insert(coin.utxo.outpoint()));

        Self { required, optional }
    }
}

#[cfg(test)]
mod tests;
