use std::sync::Arc;

use cove_tap_card::TapSigner;
use cove_types::{
    Network, TxId, WalletId,
    address::{Address, AddressWithNetwork},
    amount::Amount,
};
use tracing::warn;

use crate::{
    address_ownership::{AddressOwnershipError, AddressOwnershipLookup},
    database::Database,
    router::AfterPinAction,
    wallet::metadata::WalletMode,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum AlertDisplayType {
    FullAlert,
    Toast,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AppAlertState {
    // success
    ImportedSuccessfully,
    ImportedLabelsSuccessfully,

    // warn
    DuplicateWallet {
        wallet_id: WalletId,
    },
    HotWalletKeyMissing {
        wallet_id: WalletId,
    },

    // errors
    InvalidWordGroup,
    ErrorImportingHotWallet {
        message: String,
    },
    AddressWrongNetwork {
        address: Arc<Address>,
        network: Network,
        current_network: Network,
    },
    // `owner` is the user's wallet that owns the address, when one does
    FoundAddress {
        address: Arc<Address>,
        amount: Option<Arc<Amount>>,
        owner: Option<FoundAddressOwner>,
    },
    UnableToSelectWallet,
    ErrorImportingHardwareWallet {
        message: String,
    },
    InvalidFileFormat {
        message: String,
    },
    NoWalletSelected {
        address: Arc<Address>,
    },
    InvalidFormat {
        message: String,
    },
    NoUnsignedTransactionFound {
        tx_id: Arc<TxId>,
    },
    UnableToGetAddress {
        error: String,
    },
    NoCameraPermission,
    FailedToScanQr {
        error: String,
    },
    CantSendOnWatchOnlyWallet,
    TapSignerSetupFailed {
        message: String,
    },
    TapSignerDeriveFailed {
        message: String,
    },
    TapSignerInvalidAuth,
    TapSignerNoBackup {
        tap_signer: Arc<TapSigner>,
    },
    TapSignerWrongPin {
        tap_signer: Arc<TapSigner>,
        action: AfterPinAction,
    },

    // database corruption
    WalletDatabaseCorrupted {
        wallet_id: WalletId,
        error: String,
    },

    // generic message or error
    General {
        title: String,
        message: String,
    },

    // loading popup with progress indicator
    Loading,

    // confirmation
    ConfirmWatchOnly,

    // watch-only import sub-alerts
    WatchOnlyImportHardware,
    WatchOnlyImportWords,

    // action
    UninitializedTapSigner {
        tap_signer: Arc<TapSigner>,
    },
    TapSignerWalletFound {
        wallet_id: WalletId,
    },
    InitializedTapSigner {
        tap_signer: Arc<TapSigner>,
    },
}

/// Which of the user's wallets owns a scanned address, as the found address alert names it
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FoundAddressOwner {
    /// One line telling the user the address is theirs, worded for the selected wallet
    pub description: String,

    /// The owning wallet when it is not the selected one, which the alert offers to open; the
    /// selected wallet's own address would only lead back to the screen the user is on
    pub wallet_to_open: Option<WalletId>,
}

/// The alert for a scanned address that is valid on the selected network
///
/// It names which of the user's wallets owns the address when one does. The lookup searches only
/// wallets on the selected wallet's network and in its wallet mode, and nothing leaves the device
#[uniffi::export(async_runtime = "tokio")]
pub async fn found_address_alert(address: Arc<AddressWithNetwork>) -> AppAlertState {
    AppAlertState::FoundAddress {
        address: Arc::new(address.address.clone()),
        amount: address.amount.map(Arc::new),
        owner: selected_wallet_owner(&address.address).await,
    }
}

/// Which of the user's wallets owns `address`, worded for someone looking at the selected wallet
async fn selected_wallet_owner(address: &Address) -> Option<FoundAddressOwner> {
    let database = Database::global();
    let config = &database.global_config;
    let selected = config.selected_wallet()?;
    let metadata = database
        .wallets
        .get(&selected, config.selected_network(), config.wallet_mode())
        .ok()
        .flatten()?;

    let lookup = AddressOwnershipLookup::for_wallet(&metadata);
    let script = address.script_pubkey();
    let found = cove_tokio::unblock::run_blocking(move || lookup.find_script_owners(&script))
        .await
        // the mode can switch while this task waits to resume
        .and_then(|ownership| lookup.ensure_mode_is_active().map(|()| ownership));

    match found {
        Ok(ownership) => ownership.owner_to_name(&selected).map(|owner| FoundAddressOwner {
            description: owner.describe(&selected),
            wallet_to_open: (owner.wallet_id != selected).then(|| owner.wallet_id.clone()),
        }),

        // the alert belongs to a mode the app has left
        Err(AddressOwnershipError::WalletModeChanged) => None,

        Err(error) => {
            warn!(id = %selected, %error, "unable to check whether the scanned address is owned");
            None
        }
    }
}

#[uniffi::export]
impl AppAlertState {
    /// Whether the missing-key recovery instructions may offer Cloud Backup
    pub fn can_offer_cloud_recovery(&self) -> bool {
        matches!(self, Self::HotWalletKeyMissing { .. })
            && Database::global().global_config.wallet_mode() == WalletMode::Main
    }

    pub fn is_equal(&self, rhs: &Self) -> bool {
        self == rhs
    }

    pub fn display_type(&self) -> AlertDisplayType {
        match self {
            Self::ImportedLabelsSuccessfully
            | Self::UnableToGetAddress { .. }
            | Self::FailedToScanQr { .. } => AlertDisplayType::Toast,
            _ => AlertDisplayType::FullAlert,
        }
    }
}

#[cfg(test)]
mod tests {
    use cove_types::WalletId;

    use super::{AppAlertState, Database};

    // decoy mode hides Cloud Backup, so the missing-key alert must not send the user there
    #[test]
    fn decoy_mode_missing_key_alert_never_mentions_cloud_backup() {
        let _lock = crate::test_support::global_state_test_lock().blocking_lock();
        crate::database::test_support::init_test_database();
        let config = &Database::global().global_config;

        config.set_decoy_mode().expect("enter decoy mode");
        let alert = AppAlertState::HotWalletKeyMissing { wallet_id: WalletId::preview_new() };
        let can_offer_cloud_recovery = alert.can_offer_cloud_recovery();
        config.set_main_mode().expect("leave decoy mode");

        assert!(!can_offer_cloud_recovery);
    }
}
