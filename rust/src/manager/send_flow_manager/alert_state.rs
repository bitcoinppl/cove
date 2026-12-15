use cove_types::address::AddressError;

use super::error::SendFlowError;

#[derive(Debug, Copy, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum SendFlowWarningKind {
    SmallAmount,
    HighFee,
    VeryHighFee,
}

/// A warning with only the values needed for its localized explanation
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum SendFlowWarning {
    SmallAmount,
    HighFee { percentage: String },
    VeryHighFee { percentage: String },
}

#[uniffi::export]
impl SendFlowWarning {
    /// The acknowledgement applies to the warning category, not the displayed percentage
    pub fn kind(&self) -> SendFlowWarningKind {
        match self {
            Self::SmallAmount => SendFlowWarningKind::SmallAmount,
            Self::HighFee { .. } => SendFlowWarningKind::HighFee,
            Self::VeryHighFee { .. } => SendFlowWarningKind::VeryHighFee,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum SendFlowAlertState {
    Error(SendFlowError),
    General { title: String, message: String },
    UnableToLoadFees,
    FeeTooHigh,
    FeeEstimateStillLoading,
    UnableToReadLockedCoins,
    BalanceStillLoading,
    Warning(SendFlowWarning),
}

impl SendFlowAlertState {
    pub fn from_address_error(error: AddressError, address: String) -> Self {
        Self::Error(SendFlowError::from_address_error(error, address))
    }
}

#[uniffi::export]
fn send_flow_alert_state_from_address_error(
    error: AddressError,
    address: String,
) -> SendFlowAlertState {
    SendFlowAlertState::from_address_error(error, address)
}

impl From<SendFlowError> for SendFlowAlertState {
    fn from(error: SendFlowError) -> Self {
        Self::Error(error)
    }
}
