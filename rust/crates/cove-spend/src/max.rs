//! The most a selection of coins can pay after its network fee, in satoshis

/// Coin control sends everything rather than leave less than this as change
pub const MINIMUM_CHANGE: u64 = 600;

/// The selection and its fees could not fund an estimate of the most it can send
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct Unfunded {
    /// The estimate with every fee added
    pub needed: u64,
    /// The value of the selected coins
    pub available: u64,
}

/// What the selected coins leave to send, `None` when the fee takes more than their value
pub fn after_fee(selected: u64, fee: u64) -> Option<u64> {
    selected.checked_sub(fee)
}

/// Lower an estimate by exactly what it was short
///
/// `None` when the shortfall exceeds the estimate, or when there was none, so a caller that
/// retries with the result always makes progress
pub fn lower_estimate(estimate: u64, unfunded: Unfunded) -> Option<u64> {
    match unfunded.needed.checked_sub(unfunded.available) {
        None | Some(0) => None,
        Some(short) => estimate.checked_sub(short),
    }
}

/// The recipient amount for a request, which can ask for the whole selection
pub fn recipient_amount(requested: u64, maximum: u64) -> u64 {
    requested.min(maximum)
}

/// The largest amount that still leaves [`MINIMUM_CHANGE`], `None` when no amount does
pub fn soft_maximum(maximum: u64) -> Option<u64> {
    maximum.checked_sub(MINIMUM_CHANGE).filter(|limit| *limit > 0)
}

/// An amount picked for a selection of coins
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoinEntry {
    /// Pay this amount and keep the change
    Amount(u64),
    /// Pay everything the selection leaves after its fee
    Max(u64),
}

/// Whether an amount leaves worthwhile change or becomes Max
pub fn coin_entry(amount: u64, maximum: u64) -> CoinEntry {
    let is_max = match soft_maximum(maximum) {
        Some(limit) => amount > limit,
        None => maximum > 0 && amount >= maximum,
    };

    if is_max { CoinEntry::Max(maximum) } else { CoinEntry::Amount(amount) }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// The wallet builder funds an estimate only when the coins cover it and both fees
    ///
    /// `input_fee` pays for the selected inputs, `base_fee` for the rest of the transaction.
    /// This states the `bdk_wallet` contract the estimate relies on, which its own source holds
    fn fund(selected: u64, estimate: u64, input_fee: u64, base_fee: u64) -> Result<u64, Unfunded> {
        let needed = u128::from(estimate) + u128::from(input_fee) + u128::from(base_fee);
        kani::assume(needed <= u128::from(u64::MAX));
        let needed = needed as u64;
        if needed <= selected {
            Ok(selected - needed)
        } else {
            Err(Unfunded { needed, available: selected })
        }
    }

    #[kani::proof]
    fn max_spends_the_whole_selection() {
        let selected: u64 = kani::any();
        let input_fee: u64 = kani::any();
        let base_fee: u64 = kani::any();
        let total_fee = u128::from(input_fee) + u128::from(base_fee);
        let payable = total_fee <= u128::from(selected);

        let Some(first) = after_fee(selected, input_fee) else {
            assert!(!payable);
            kani::cover!(true);
            return;
        };

        let maximum = match fund(selected, first, input_fee, base_fee) {
            Ok(change) => {
                assert!(change == 0 && base_fee == 0);
                kani::cover!(true);
                first
            }

            Err(unfunded) => {
                let Some(lowered) = lower_estimate(first, unfunded) else {
                    assert!(!payable);
                    kani::cover!(true);
                    return;
                };

                // one retry is always enough, and it leaves nothing for change
                assert!(lowered < first);
                assert!(fund(selected, lowered, input_fee, base_fee) == Ok(0));
                kani::cover!(lowered == 0);
                kani::cover!(lowered > 0);
                lowered
            }
        };

        assert!(payable);
        assert!(u128::from(maximum) + total_fee == u128::from(selected));
    }

    #[kani::proof]
    fn retries_always_lower_the_estimate() {
        let estimate = kani::any();
        let unfunded: Unfunded = kani::any();
        match lower_estimate(estimate, unfunded) {
            Some(lowered) => {
                assert!(lowered < estimate);
                assert!(
                    u128::from(lowered) + u128::from(unfunded.needed)
                        == u128::from(estimate) + u128::from(unfunded.available)
                );
                kani::cover!(lowered == 0);
            }

            None => {
                assert!(
                    unfunded.needed <= unfunded.available
                        || unfunded.needed - unfunded.available > estimate
                );
                kani::cover!(unfunded.needed == unfunded.available);
                kani::cover!(unfunded.needed > unfunded.available);
            }
        }
    }

    #[kani::proof]
    fn request_never_exceeds_the_selection() {
        let requested: u64 = kani::any();
        let selected: u64 = kani::any();
        let fee: u64 = kani::any();
        let Some(maximum) = after_fee(selected, fee) else {
            assert!(fee > selected);
            kani::cover!(true);
            return;
        };

        let amount = recipient_amount(requested, maximum);
        assert!(u128::from(amount) + u128::from(fee) <= u128::from(selected));
        assert!(amount == requested || (amount == maximum && requested > maximum));
        kani::cover!(amount == requested && amount < maximum);
        kani::cover!(requested > maximum);
    }

    #[kani::proof]
    fn coin_entry_keeps_worthwhile_change() {
        let amount: u64 = kani::any();
        let maximum: u64 = kani::any();
        match coin_entry(amount, maximum) {
            CoinEntry::Max(sent) => {
                assert!(sent == maximum && sent > 0);
                // only change too small to keep, or an amount past the maximum, becomes Max
                assert!(u128::from(amount) + u128::from(MINIMUM_CHANGE) > u128::from(maximum));
                kani::cover!(amount < maximum);
                kani::cover!(amount > maximum);
                kani::cover!(maximum <= MINIMUM_CHANGE);
            }

            CoinEntry::Amount(sent) => {
                assert!(sent == amount);
                assert!(maximum == 0 || sent < maximum);
                assert!(maximum <= MINIMUM_CHANGE || maximum - sent >= MINIMUM_CHANGE);
                kani::cover!(maximum == 0 && amount > 0);
                kani::cover!(maximum > MINIMUM_CHANGE && maximum - sent == MINIMUM_CHANGE);
                kani::cover!(maximum > 0 && maximum <= MINIMUM_CHANGE);
            }
        }
    }
}
