//! BIP 125 replacement floors in satoshis, weight units and satoshis per kwu
//!
//! Only final results saturate. A rate above u64::MAX cannot be quoted or aligned.
//! An empty transaction uses one weight unit when deriving a rate.

/// Use the older Bitcoin Core relay floor of 1 sat/vB for compatibility
const RELAY: u64 = 250;

/// The fee screens can represent 0.1 sat/vB steps exactly
const STEP: u64 = 25;

// both conversions round fractions up and saturate only the final quote
fn rounded_quotient(whole: u128, remainder: u128) -> u64 {
    let floor = u64::try_from(whole).unwrap_or(u64::MAX);
    floor.saturating_add(u64::from(remainder != 0))
}

fn fee_for_rate_wide(rate: u64, weight: u64) -> u128 {
    let product = u128::from(rate) * u128::from(weight);
    product / 1000 + u128::from(product % 1000 != 0)
}

fn fee_rate_covering_wide(fee: u128, weight: u64) -> u64 {
    let divisor = u128::from(weight.max(1));
    let Some(scaled) = fee.checked_mul(1000) else {
        return u64::MAX;
    };
    rounded_quotient(scaled / divisor, scaled % divisor)
}

/// The fee for a rate in sat/kwu, rounded up to whole satoshis
pub fn fee_for_rate(rate: u64, weight: u64) -> u64 {
    u64::try_from(fee_for_rate_wide(rate, weight)).unwrap_or(u64::MAX)
}

/// The fee per kwu rounded up to cover the requested fee
pub fn fee_rate_covering(fee: u64, weight: u64) -> u64 {
    fee_rate_covering_wide(u128::from(fee), weight)
}

/// Round up to a displayable rate, saturating if the next step is out of range
pub fn round_up_to_step(rate: u64) -> u64 {
    rate.checked_next_multiple_of(STEP).unwrap_or(u64::MAX)
}

fn minimum_fee_wide(fee: u64, replacement_weight: u64) -> u128 {
    u128::from(fee) + fee_for_rate_wide(RELAY, replacement_weight)
}

/// The original fee plus relay for the replacement
pub fn minimum_fee(fee: u64, replacement_weight: u64) -> u64 {
    u64::try_from(minimum_fee_wide(fee, replacement_weight)).unwrap_or(u64::MAX)
}

/// The first displayable rate at least one relay increment above the original
pub fn starting_fee_rate(fee: u64, weight: u64) -> u64 {
    starting_from_rate(fee_rate_covering(fee, weight))
}

fn starting_from_rate(original: u64) -> u64 {
    round_up_to_step(original.saturating_add(RELAY))
}

/// Meet both the original rate increment and the replacement's absolute fee floor
pub fn minimum_fee_rate(fee: u64, weight: u64, replacement_weight: u64) -> u64 {
    let required = minimum_fee_wide(fee, replacement_weight);
    let covering = fee_rate_covering_wide(required, replacement_weight);
    replacement_floor(starting_fee_rate(fee, weight), covering)
}

fn replacement_floor(start: u64, covering: u64) -> u64 {
    start.max(round_up_to_step(covering))
}

#[cfg(kani)]
mod proofs {
    use super::*;

    // at 1 sat/vB each group of up to four weight units costs one satoshi
    fn expected_fee(fee: u64, weight: u64) -> u128 {
        u128::from(fee) + u128::from(weight) / 4 + u128::from(weight % 4 != 0)
    }

    #[kani::proof]
    fn replacement_bounds() {
        let fee: u64 = kani::any();
        let original: u64 = kani::any();
        let weight: u64 = kani::any();
        let rate = minimum_fee_rate(fee, original, weight);
        assert!(rate >= RELAY);
        kani::cover!(fee == 1410 && original == 564 && weight == 440 && rate == 3475);
        kani::cover!(fee == 1410 && original == 440 && weight == 564 && rate == 3475);
        kani::cover!(
            fee == u64::MAX && original == u64::MAX && weight == (1 << 63) && rate == 2250
        );
        kani::cover!(fee == u64::MAX && original == 0 && weight == u64::MAX && rate == u64::MAX);
    }

    #[kani::proof]
    #[kani::solver(cvc5)]
    fn wide_minimum_fee() {
        let fee: u64 = kani::any();
        let weight: u64 = kani::any();
        let required = minimum_fee_wide(fee, weight);
        assert!(required == expected_fee(fee, weight));
        kani::cover!(required > u128::from(u64::MAX));
        kani::cover!(weight == 0 && required == u128::from(fee));
        kani::cover!(weight != 0 && weight % 4 == 0);
        kani::cover!(weight % 4 != 0);
    }

    #[kani::proof]
    fn replacement_floors_exact() {
        let fee = u64::from(kani::any::<u8>());
        let original = u64::from(kani::any::<u8>());
        let weight = u64::from(kani::any::<u8>());
        kani::assume(fee <= 15 && original <= 15 && weight <= 15);
        let rate = minimum_fee_rate(fee, original, weight);
        let orig_w = original.max(1);
        let rep_w = weight.max(1);
        let required = fee + weight.div_ceil(4);

        assert!(rate >= RELAY);
        assert!((rate - RELAY) * orig_w >= fee * 1000);
        assert!(rate * rep_w >= required * 1000);
        kani::cover!(fee == 15 && original == 15 && weight == 1);
        kani::cover!(fee == 15 && original == 1 && weight == 15);
        kani::cover!(fee == 0 && original == 0 && weight == 0 && rate == RELAY);
    }

    fn check_minimum_rate(original: u64, replacement: u64) {
        const MAX_DISPLAY_RATE: u64 = u64::MAX - u64::MAX % STEP;

        let fee: u64 = kani::any();
        let rate = minimum_fee_rate(fee, original, replacement);
        let required = expected_fee(fee, replacement);
        let meets_increment = |r: u64| {
            r >= RELAY && u128::from(r - RELAY) * u128::from(original) >= u128::from(fee) * 1000
        };

        let covers_fee = |r: u64| u128::from(r) * u128::from(replacement) >= required * 1000;

        kani::cover!(fee == 0 && rate == RELAY);
        kani::cover!(rate == MAX_DISPLAY_RATE);
        kani::cover!(rate == u64::MAX);

        if rate == u64::MAX {
            assert!(!meets_increment(MAX_DISPLAY_RATE) || !covers_fee(MAX_DISPLAY_RATE));
        } else {
            assert!(rate >= RELAY);
            assert!(rate % STEP == 0);
            assert!(meets_increment(rate));
            assert!(covers_fee(rate));

            let prev = rate.checked_sub(STEP).unwrap();
            assert!(!meets_increment(prev) || !covers_fee(prev));

            // the smaller transaction sets the binding floor when the two floors differ
            kani::cover!(
                meets_increment(prev) == (original > replacement)
                    && covers_fee(prev) == (original < replacement)
            );
        }
    }

    #[kani::proof]
    #[kani::solver(cvc5)]
    fn heavier_replacement() {
        check_minimum_rate(440, 564);
    }

    #[kani::proof]
    #[kani::solver(cvc5)]
    fn lighter_replacement() {
        check_minimum_rate(564, 440);
    }

    #[kani::proof]
    fn rate_floors() {
        let original = kani::any();
        let covering = kani::any();
        let start = starting_from_rate(original);
        let result = replacement_floor(start, covering);
        assert!(start >= original.saturating_add(RELAY));
        assert!(result >= start);
        assert!(result >= covering);
        kani::cover!(result > start);
        kani::cover!(result == start);
    }

    #[kani::proof]
    #[kani::solver(cvc5)]
    fn relay_fee_bounds() {
        let weight = kani::any();
        let fee: u64 = kani::any();
        let required = minimum_fee(fee, weight);
        let expected = expected_fee(fee, weight);
        assert!(u128::from(required) == expected.min(u128::from(u64::MAX)));
        kani::cover!(expected > u128::from(u64::MAX) && fee == u64::MAX && weight == 1);
        kani::cover!(expected < u128::from(u64::MAX) && fee == 1410 && weight == 564);
    }

    #[kani::proof]
    fn wide_rate() {
        let fee: u64 = kani::any();
        let weight: u64 = kani::any();
        let quote = fee_rate_covering(fee, weight);
        assert!(fee != 0 || quote == 0);
        assert!(fee != u64::MAX || weight != u64::MAX || quote == 1000);
        assert!(fee != u64::MAX || weight != 1 || quote == u64::MAX);
        kani::cover!(fee == u64::MAX && weight == u64::MAX);
        kani::cover!(fee == 0 && weight == 0);
    }

    #[kani::proof]
    fn wide_fee() {
        let rate = kani::any();
        let weight = kani::any();
        let paid = fee_for_rate(rate, weight);
        assert!(rate != 0 || paid == 0);
        assert!(weight != 0 || paid == 0);
        assert!(rate != u64::MAX || weight != u64::MAX || paid == u64::MAX);
        kani::cover!(rate == u64::MAX && weight == u64::MAX);
        kani::cover!(weight == 0);
    }

    #[kani::proof]
    fn rate_covers_fee() {
        let fee = u64::from(kani::any::<u8>());
        let weight = u64::from(kani::any::<u8>()).max(1);
        let rate = fee_rate_covering(fee, weight);
        assert!(fee_for_rate(rate, weight) >= fee);
        kani::cover!(fee == 141 && weight == 99);
        kani::cover!(fee == 0);
    }

    #[kani::proof]
    fn display_step() {
        let rate = kani::any();
        let rounded = round_up_to_step(rate);
        let diff = rounded - rate;
        assert!(rounded >= rate);
        assert!(diff < STEP);
        let remainder = rate % STEP;
        assert!(rounded == rate || diff + remainder == STEP || rounded == u64::MAX);
        assert!((remainder == 0) == (diff == 0 && rate != u64::MAX));
        assert!(rounded != u64::MAX || rate > u64::MAX - u64::MAX % STEP);
        kani::cover!(diff == STEP - 1);
        kani::cover!(rounded == u64::MAX && rate < rounded);
    }

    // write the numerator as q*d + r. Cancelling q*d avoids a second symbolic division
    #[kani::proof]
    fn quotient_covers_numerator() {
        let q: u128 = kani::any();
        let r = u128::from(kani::any::<u64>());
        let d = u128::from(kani::any::<u64>());
        kani::assume(r < d);
        let quote = u128::from(rounded_quotient(q, r));

        if q >= u128::from(u64::MAX) {
            assert!(quote == u128::from(u64::MAX));
            kani::cover!(q > quote);
        } else {
            let extra = quote - q;
            assert!(extra <= 1);
            let covered = extra * d;
            assert!(covered >= r);
            assert!(covered - r < d);

            // a quote covers fee * 1000 plus the excess, even when the paid fee saturates
            let fee = u128::from(kani::any::<u64>());
            let excess = covered - r;
            let paid = rounded_quotient(fee + excess / 1000, excess % 1000);
            assert!(u128::from(paid) >= fee);
            kani::cover!(covered == r);
            kani::cover!(covered > r);
        }
    }

    #[kani::proof]
    fn quotient_monotonicity() {
        let q: u128 = kani::any();
        let r: u128 = kani::any();
        let next_q = kani::any();
        let next_r = kani::any();
        kani::assume(q < next_q || (q == next_q && r <= next_r));
        let before = rounded_quotient(q, r);
        let after = rounded_quotient(next_q, next_r);
        assert!(before <= after);
        kani::cover!(before < after);
        kani::cover!(before == after && after == u64::MAX);
    }
}
