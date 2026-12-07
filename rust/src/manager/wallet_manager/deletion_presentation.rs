//! Delete-confirmation presentation for the wallet manager

use crate::wallet::metadata::WalletType;

use super::{Error, RustWalletManager};

/// Returns the number of confirmation steps required to delete this wallet
/// - 2: Cold wallets, xpub-only wallets, or verified hot wallets
/// - 3: Hot wallets that are NOT verified (highest risk)
pub(crate) fn required_deletion_confirmations_for(wallet_type: WalletType, verified: bool) -> u8 {
    // cold wallets and xpub-only don't need backup, treat as "verified"
    if wallet_type != WalletType::Hot {
        return 2;
    }

    // hot wallets: verified → 2, not verified → 3
    if verified { 2 } else { 3 }
}

#[uniffi::export]
impl RustWalletManager {
    #[uniffi::method]
    pub fn required_deletion_confirmations(&self) -> u8 {
        let (wallet_type, verified) = {
            let metadata = self.metadata.read();
            (metadata.wallet_type, metadata.verified)
        };
        required_deletion_confirmations_for(wallet_type, verified)
    }

    /// Returns the warning message for the first delete confirmation dialog
    #[uniffi::method]
    pub fn deletion_warning_message(&self) -> Result<String, Error> {
        self.ensure_active()?;
        let (wallet_type, verified) = {
            let metadata = self.metadata.read();
            (metadata.wallet_type, metadata.verified)
        };

        if wallet_type == WalletType::Hot && !verified {
            let message = if self.has_recovery_words()? {
                "This wallet is not backed up. Make sure you have your secret words saved before deleting."
                    .to_string()
            } else {
                "This wallet is not backed up. Make sure you have your extended private key saved before deleting."
                    .to_string()
            };

            return Ok(message);
        }

        Ok("This action cannot be undone.".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_or_non_hot_wallets_need_two_confirmations() {
        assert_eq!(required_deletion_confirmations_for(WalletType::Hot, true), 2);
        assert_eq!(required_deletion_confirmations_for(WalletType::Cold, false), 2);
        assert_eq!(required_deletion_confirmations_for(WalletType::XpubOnly, false), 2);
        assert_eq!(required_deletion_confirmations_for(WalletType::WatchOnly, false), 2);
    }

    #[test]
    fn unverified_hot_wallets_need_three_confirmations() {
        assert_eq!(required_deletion_confirmations_for(WalletType::Hot, false), 3);
    }
}
