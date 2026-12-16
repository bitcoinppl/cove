//! A wallet return is mandatory, not optional change

use bdk_wallet::{
    WeightedUtxo,
    coin_selection::{
        CoinSelectionAlgorithm, CoinSelectionResult, Excess, InsufficientFunds, decide_change,
    },
};
use bitcoin::{Amount, FeeRate, Script, key::rand::RngCore};
use cove_bdk::coin_selection::CoveDefaultCoinSelection;

#[derive(Debug)]
pub(crate) struct ReturnSelection(pub(crate) CoveDefaultCoinSelection);

impl CoinSelectionAlgorithm for ReturnSelection {
    fn coin_select<R: RngCore>(
        &self,
        required: Vec<WeightedUtxo>,
        optional: Vec<WeightedUtxo>,
        rate: FeeRate,
        target: Amount,
        script: &Script,
        rng: &mut R,
    ) -> Result<CoinSelectionResult, InsufficientFunds> {
        // BDK omits the drain output from its target, but here it is the only output
        let output_fee = match decide_change(Amount::ZERO, rate, script) {
            Excess::NoChange { change_fee, .. } => change_fee,
            Excess::Change { fee, .. } => fee,
        };
        let needed = target + script.minimal_non_dust() + output_fee;
        let mut selection = self.0.coin_select(required, optional, rate, needed, script, rng)?;

        // give the reserved output value back before BDK creates the drain
        let remaining = selection.selected_amount() - selection.fee_amount - target;
        selection.excess = decide_change(remaining, rate, script);
        Ok(selection)
    }
}
