use std::sync::Arc;

use cove_types::{fees::FeeRateOptions, unit::BitcoinUnit};

use crate::{
    manager::{deferred_sender::SingleOrMany, wallet_manager::RustWalletManager},
    wallet::metadata::FiatOrBtc,
};

use super::{Message, RustSendFlowManager};

impl RustSendFlowManager {
    /// The send flow over `wallet_manager` with the preview fee rates in place of the fee
    /// server's, which tests can't reach
    pub(crate) fn with_preview_fees(wallet_manager: Arc<RustWalletManager>) -> Arc<Self> {
        let manager = Self::with_wallet(wallet_manager, Arc::default());
        let fees = Arc::new(FeeRateOptions::_ffi_preview_new());
        manager.state.lock().fee_rate_options_base = Some(fees);
        manager
    }

    /// Wait for Next to release its draft guard after dispatching or reporting an error
    pub(crate) async fn finish_next_for_test(&self) -> Vec<Message> {
        let _draft = self.saved_draft.lock().await;
        drain_reconcile_messages(self)
    }

    /// Loads the wallet's balance and first address, as opening the send screen does
    pub(crate) async fn load_wallet_for_test(self: &Arc<Self>) {
        self.get_wallet_balance().await;
        self.get_first_address().await.expect("the wallet's first address loads");
    }
}

/// Shows amounts in `unit`, typed in bitcoin, applied the way the wallet manager's push applies it
///
/// This is test setup, so it discards the reconcile messages it causes and a test reads only the
/// ones its own steps send
pub(crate) fn show_bitcoin_unit(manager: &RustSendFlowManager, unit: BitcoinUnit) {
    let mut preferences = manager.wallet_manager.metadata.display_preferences();
    preferences.selected_unit = unit;
    preferences.fiat_or_btc = FiatOrBtc::Btc;
    manager.apply_display_preferences(preferences);

    drain_reconcile_messages(manager);
}

/// Takes every reconcile message already sent, in order, with batches flattened
pub(crate) fn drain_reconcile_messages(manager: &RustSendFlowManager) -> Vec<Message> {
    std::iter::from_fn(|| manager.reconciler.receiver().try_recv().ok())
        .flat_map(|message| match message {
            SingleOrMany::Single(message) => vec![message],
            SingleOrMany::Many(batch) => batch,
        })
        .collect()
}
