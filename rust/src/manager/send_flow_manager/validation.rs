use cove_spend::balance::{Shortfall, shortfall};
pub(crate) use cove_spend::balance::{
    SpendableBalanceCheck, amount_exceeds_spendable_balance, spendable_balance_check,
};

use super::{EnterMode, SendFlowAlertState, SendFlowError};

/// How a failed amount check reaches the user
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum AmountAlert {
    /// Logged only, for checks that decide focus or whether Next is enabled
    Silent,

    /// Alerted, since the user asked to go on, such as by tapping Next
    Shown,

    /// Alerted, except that a fee total still being calculated holds the check until the total
    /// lands, for checks the user didn't ask for, such as on an amount Send opened with; the fee
    /// shows a moment later, so alerting that it is still loading would only cover Next
    ShownOnceFeeLoads,
}

impl AmountAlert {
    pub(crate) const fn shown_once_fee_loads_if(show: bool) -> Self {
        if show { Self::ShownOnceFeeLoads } else { Self::Silent }
    }
}

impl From<bool> for AmountAlert {
    fn from(display_alert: bool) -> Self {
        if display_alert { Self::Shown } else { Self::Silent }
    }
}

pub(crate) fn spendable_balance_limit(
    unlocked_spendable_sats: Option<u64>,
    mode: &EnterMode,
) -> Option<u64> {
    match mode {
        EnterMode::SetAmount => unlocked_spendable_sats,
        EnterMode::CoinControl(coin_control) => Some(coin_control.max_send().as_sats()),
    }
}

pub(crate) fn spendable_balance_for_validation(spendable_balance: Option<u64>) -> u64 {
    // fail closed so amount validation cannot overspend locked or unknown UTXOs
    spendable_balance.unwrap_or(0)
}

pub(crate) fn unavailable_spendable_balance_alert(
    unlocked_spendable_sats: Option<u64>,
    lock_state_load_failed: bool,
    mode: &EnterMode,
) -> Option<SendFlowAlertState> {
    if mode.is_coin_control() {
        return None;
    }

    if lock_state_load_failed {
        return Some(SendFlowAlertState::UnableToReadLockedCoins);
    }

    if unlocked_spendable_sats.is_none() {
        return Some(SendFlowAlertState::BalanceStillLoading);
    }

    None
}

pub(crate) fn missing_fee_total_alert() -> SendFlowAlertState {
    SendFlowAlertState::FeeEstimateStillLoading
}

/// Only the displayed deficit is limited to the UniFFI field width
pub(crate) fn spend_over_balance_error(
    amount: u64,
    total_fee_sats: Option<u64>,
    spendable_balance: u64,
) -> SendFlowError {
    match shortfall(amount, total_fee_sats, spendable_balance) {
        Shortfall::Spend(sats) => SendFlowError::SpendExceedsBalance {
            shortfall_sats: u64::try_from(sats).unwrap_or(u64::MAX),
        },
        Shortfall::Amount(excess_sats) => SendFlowError::AmountExceedsBalance { excess_sats },
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reports_the_exact_deficit_when_the_total_exceeds_u64() {
        assert!(matches!(
            super::spend_over_balance_error(u64::MAX, Some(1), u64::MAX),
            super::SendFlowError::SpendExceedsBalance { shortfall_sats: 1 }
        ));
    }

    #[test]
    fn amount_exceeds_spendable_balance_uses_unlocked_balance() {
        assert!(super::amount_exceeds_spendable_balance(Some(6_000), Some(1), Some(5_000)));
        assert!(!super::amount_exceeds_spendable_balance(Some(5_000), Some(0), Some(5_000)));
        assert!(!super::amount_exceeds_spendable_balance(Some(0), None, Some(0)));
        assert!(!super::amount_exceeds_spendable_balance(Some(1), None, None));
        assert!(!super::amount_exceeds_spendable_balance(Some(0), None, None));
    }

    #[test]
    fn amount_exceeds_spendable_balance_includes_fee_when_available() {
        assert!(super::amount_exceeds_spendable_balance(Some(5_000), Some(156), Some(5_001)));
        assert!(!super::amount_exceeds_spendable_balance(Some(5_000), Some(1), Some(5_001)));
    }

    #[test]
    fn amount_exceeds_spendable_balance_treats_missing_fee_as_exceeding_at_limit() {
        assert!(super::amount_exceeds_spendable_balance(Some(5_000), None, Some(5_000)));
        assert!(!super::amount_exceeds_spendable_balance(Some(4_999), None, Some(5_000)));
    }

    #[test]
    fn zero_amount_does_not_exceed_spendable_balance_even_with_fee() {
        assert!(!super::amount_exceeds_spendable_balance(Some(0), Some(1), Some(0)));
    }

    #[test]
    fn spendable_balance_check_tracks_missing_fee_total() {
        assert_eq!(
            super::spendable_balance_check(5_000, None, 5_001),
            super::SpendableBalanceCheck::MissingFeeTotal
        );
        assert_eq!(
            super::spendable_balance_check(5_002, None, 5_001),
            super::SpendableBalanceCheck::ExceedsBalance
        );
        assert_eq!(
            super::spendable_balance_check(5_000, Some(1), 5_001),
            super::SpendableBalanceCheck::WithinBalance
        );
    }

    #[test]
    fn validation_spendable_balance_uses_zero_when_unlocked_balance_is_unknown() {
        let spendable = super::spendable_balance_limit(Some(5_000), &super::EnterMode::SetAmount);
        assert_eq!(super::spendable_balance_for_validation(spendable), 5_000);

        let spendable = super::spendable_balance_limit(None, &super::EnterMode::SetAmount);
        assert_eq!(super::spendable_balance_for_validation(spendable), 0);
    }

    #[test]
    fn unavailable_balance_alert_distinguishes_lock_state_failures() {
        let alert =
            super::unavailable_spendable_balance_alert(None, true, &super::EnterMode::SetAmount);

        assert!(matches!(alert, Some(super::SendFlowAlertState::UnableToReadLockedCoins)));
    }

    #[test]
    fn unavailable_balance_alert_distinguishes_loading_state() {
        let alert =
            super::unavailable_spendable_balance_alert(None, false, &super::EnterMode::SetAmount);

        assert!(matches!(alert, Some(super::SendFlowAlertState::BalanceStillLoading)));
        assert_eq!(
            super::unavailable_spendable_balance_alert(
                Some(5_000),
                false,
                &super::EnterMode::SetAmount
            ),
            None
        );
    }
}
