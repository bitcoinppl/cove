//! Trusted wallet outputs and coinbase maturity

/// Bitcoin counts the confirmation block as the first of 100
pub const COINBASE_MATURITY: u32 = 100;

/// The wallet balance category before applying output locks
#[derive(Debug, Clone, Copy)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub enum Output {
    /// A regular confirmed payment
    Confirmed,
    /// Change can be trusted before confirmation
    Unconfirmed {
        /// Whether the output belongs to the internal keychain
        internal: bool,
    },
    /// A mining reward, with its confirmation height if known
    Coinbase {
        /// Height of the block that paid the reward
        height: Option<u32>,
        /// Height of the current chain tip
        tip: u32,
    },
}

/// A stale tip cannot establish maturity
pub fn is_coinbase_mature(height: u32, tip: u32) -> bool {
    tip.checked_sub(height).is_some_and(|age| age >= COINBASE_MATURITY - 1)
}

impl Output {
    /// Whether this output contributes to the trusted balance before locks
    pub fn trusted(self) -> bool {
        match self {
            Self::Confirmed => true,
            Self::Unconfirmed { internal } => internal,
            Self::Coinbase { height: Some(height), tip } => is_coinbase_mature(height, tip),
            Self::Coinbase { height: None, .. } => false,
        }
    }

    /// Whether automatic spending may use this output
    pub fn is_spendable(self, locked: bool) -> bool {
        !locked && self.trusted()
    }
}

/// Remove locked trusted funds without underflow if the snapshots differ
pub fn unlocked_balance(spendable: u64, locked: u64) -> u64 {
    spendable.saturating_sub(locked)
}

#[cfg(kani)]
mod proofs {
    use super::*;

    #[kani::proof]
    fn output_spendability() {
        let output: Output = kani::any();
        let locked = kani::any();
        let trusted = match output {
            Output::Coinbase { height: Some(height), tip } => {
                let confirmations = (u64::from(tip) + 1).saturating_sub(u64::from(height));
                kani::cover!(confirmations == 1 << 32);
                kani::cover!(tip < height);
                confirmations >= 100
            }

            Output::Coinbase { height: None, .. } => false,
            Output::Confirmed => true,
            Output::Unconfirmed { internal } => internal,
        };

        assert!(output.trusted() == trusted);
        assert!(output.is_spendable(locked) == (trusted && !locked));
        kani::cover!(trusted && locked);
        kani::cover!(trusted && !locked);
    }

    #[kani::proof]
    fn locked_balance() {
        let total = kani::any();
        let locked = kani::any();
        let remaining = unlocked_balance(total, locked);
        assert!(remaining + locked == total.max(locked));
        kani::cover!(locked > total);
        kani::cover!(remaining > 0);
    }
}
