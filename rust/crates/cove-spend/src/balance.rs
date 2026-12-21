//! Spend validation in satoshis

/// Whether the amount and its fee fit in the unlocked balance
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum SpendableBalanceCheck {
    /// The complete spend fits
    WithinBalance,
    /// The amount or the complete spend exceeds the balance
    ExceedsBalance,
    /// The amount fits but the fee is pending
    MissingFeeTotal,
}

/// The exact sum can require 65 bits
pub fn total_spend_sats(amount: u64, fee: u64) -> u128 {
    u128::from(amount) + u128::from(fee)
}

/// Check the known cost before returning a pending result
pub fn spendable_balance_check(
    amount: u64,
    fee: Option<u64>,
    balance: u64,
) -> SpendableBalanceCheck {
    use SpendableBalanceCheck::*;

    match fee {
        Some(fee) if total_spend_sats(amount, fee) <= u128::from(balance) => WithinBalance,
        None if amount <= balance => MissingFeeTotal,
        _ => ExceedsBalance,
    }
}

/// Warn on a nonempty entry that leaves no room for a pending fee
pub fn amount_exceeds_spendable_balance(
    amount: Option<u64>,
    fee: Option<u64>,
    balance: Option<u64>,
) -> bool {
    let (Some(amount), Some(balance)) = (amount, balance) else { return false };
    if amount == 0 {
        return false;
    }

    match spendable_balance_check(amount, fee, balance) {
        SpendableBalanceCheck::WithinBalance => false,
        SpendableBalanceCheck::ExceedsBalance => true,
        SpendableBalanceCheck::MissingFeeTotal => amount == balance,
    }
}

/// The exact deficit, keeping the pending fee distinct from a known zero fee
#[derive(Debug, PartialEq, Eq)]
pub enum Shortfall {
    /// Amount only, while the fee is pending
    Amount(u64),
    /// Amount and fee, before conversion to the display type
    Spend(u128),
}

/// Compute the deficit without truncating the total before subtraction
pub fn shortfall(amount: u64, fee: Option<u64>, balance: u64) -> Shortfall {
    match fee {
        Some(fee) => Shortfall::Spend(total_spend_sats(amount, fee).saturating_sub(balance.into())),
        None => Shortfall::Amount(amount.saturating_sub(balance)),
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;
    use SpendableBalanceCheck::*;

    #[kani::proof]
    fn spend_and_shortfall() {
        let amount = kani::any();
        let fee = kani::any();
        let balance = kani::any();
        let result = spendable_balance_check(amount, fee, balance);
        let deficit = shortfall(amount, fee, balance);

        match fee {
            Some(fee) => {
                let total = u128::from(amount) + u128::from(fee);
                let available = u128::from(balance);
                assert!((result == WithinBalance) == (total <= available));
                assert!((result == ExceedsBalance) == (total > available));
                assert!(deficit == Shortfall::Spend(total.max(available) - available));
                kani::cover!(balance == u64::MAX && total > available);
                kani::cover!(total == available);
            }

            None => {
                assert!((result == MissingFeeTotal) == (amount <= balance));
                assert!((result == ExceedsBalance) == (amount > balance));
                assert!(deficit == Shortfall::Amount(amount.max(balance) - balance));
                kani::cover!(result == MissingFeeTotal);
            }
        }
    }

    #[kani::proof]
    fn entry_warning() {
        let amount = kani::any();
        let fee = kani::any();
        let balance = kani::any();
        let warning = amount_exceeds_spendable_balance(amount, fee, balance);
        let expected = match (amount, balance) {
            (Some(a), Some(b)) if a > 0 => match fee {
                Some(f) => a > b || f > b.saturating_sub(a),
                None => a >= b,
            },
            _ => false,
        };

        assert!(warning == expected);
        kani::cover!(warning && fee.is_none());
        kani::cover!(!warning && amount == Some(0));
    }
}
