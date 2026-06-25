use std::fmt::Display;

use cove_types::{Network, address::AddressError};
use tracing::warn;

use crate::manager::wallet_manager::WalletManagerError;

#[derive(Debug, Clone, Eq, PartialEq, uniffi::Error, thiserror::Error)]
#[uniffi::export(Display)]
pub enum SendFlowError {
    #[error("empty address")]
    EmptyAddress,

    #[error("invalid number")]
    InvalidNumber,

    /// The entered text is kept for the alert but left out of Display, since a mistaken paste
    /// can be a recovery phrase and Display text reaches logs
    #[error("invalid address")]
    InvalidAddress(String),

    #[error("wrong network: address is for {valid_for}, current network: {current}")]
    WrongNetwork { address: String, valid_for: Network, current: Network },

    #[error("no balance")]
    NoBalance,

    #[error("zero amount")]
    ZeroAmount,

    #[error("unable to get max send")]
    UnableToGetMaxSend,

    #[error("insufficient funds")]
    InsufficientFunds,

    /// The amount plus the selected network fee is more than the wallet can spend
    #[error("amount plus network fee exceeds the spendable balance by {shortfall_sats} sats")]
    SpendExceedsBalance { shortfall_sats: u64 },

    /// The amount alone is more than the wallet can spend, before the network fee is known
    #[error("amount exceeds the spendable balance by {excess_sats} sats before the network fee")]
    AmountExceedsBalance { excess_sats: u64 },

    #[error("send amount is below the dust limit")]
    SendBelowDustLimit,

    #[error("unable to get fee rate")]
    UnableToGetFeeRate,

    /// A custom rate under the relay floor, including zero, negative, and NaN input
    #[error("fee rate is below the minimum of 1 sat/vB")]
    FeeRateBelowMinimum,

    #[error("unable to build txn")]
    UnableToBuildTxn,

    #[error("unable to save unsigned transaction")]
    UnableToSaveUnsignedTransaction,

    #[error("selected outputs are locked")]
    LockedOutputsSelected,

    #[error("wallet manager error")]
    WalletManager,

    #[error("unable to get fee details")]
    UnableToGetFeeDetails,
}

impl From<WalletManagerError> for SendFlowError {
    fn from(error: WalletManagerError) -> Self {
        match error {
            WalletManagerError::OutputBelowDustLimit => Self::SendBelowDustLimit,
            WalletManagerError::InsufficientFunds(_) => Self::InsufficientFunds,
            WalletManagerError::LockedOutputsSelected => Self::LockedOutputsSelected,
            error => {
                warn!("Wallet manager send flow error: {error}");
                Self::WalletManager
            }
        }
    }
}

impl SendFlowError {
    pub(crate) fn unable_to_get_max_send(error: impl Display) -> Self {
        warn!("Unable to calculate max send: {error}");
        Self::UnableToGetMaxSend
    }

    pub(crate) fn unable_to_build_txn(error: impl Display) -> Self {
        warn!("Unable to build transaction: {error}");
        Self::UnableToBuildTxn
    }

    pub(crate) fn unable_to_save_unsigned_transaction(error: impl Display) -> Self {
        warn!("Unable to save unsigned transaction: {error}");
        Self::UnableToSaveUnsignedTransaction
    }

    pub(crate) fn unable_to_get_fee_details(error: impl Display) -> Self {
        warn!("Unable to get fee details: {error}");
        Self::UnableToGetFeeDetails
    }

    pub fn from_address_error(error: AddressError, address: String) -> Self {
        match error {
            AddressError::EmptyAddress => Self::EmptyAddress,
            AddressError::InvalidAddress => Self::InvalidAddress(address),
            AddressError::WrongNetwork { current, valid_for } => {
                Self::WrongNetwork { address, valid_for, current }
            }

            _ => Self::InvalidAddress(address),
        }
    }

}

#[cfg(test)]
mod tests {
    use super::{SendFlowError, WalletManagerError};

    #[test]
    fn wallet_output_below_dust_maps_to_send_below_dust() {
        let error = SendFlowError::from(WalletManagerError::OutputBelowDustLimit);

        assert!(matches!(error, SendFlowError::SendBelowDustLimit));
    }

    #[test]
    fn wallet_insufficient_funds_maps_to_send_insufficient_funds() {
        let error = SendFlowError::from(WalletManagerError::InsufficientFunds(
            "not enough funds".to_string(),
        ));

        assert!(matches!(error, SendFlowError::InsufficientFunds));
    }
}
