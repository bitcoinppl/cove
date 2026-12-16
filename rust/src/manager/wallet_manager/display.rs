use std::sync::Arc;

use cove_util::format::NumberFormatter as _;

use crate::{
    database::Database,
    fiat::{FiatCurrency, client::PriceResponse},
    transaction::{Amount, SentAndReceived, TransactionDirection},
    wallet::amount_display,
};

use super::RustWalletManager;

#[uniffi::export]
impl RustWalletManager {
    #[uniffi::method]
    pub fn selected_fiat_currency(&self) -> FiatCurrency {
        Database::global().global_config.selected_fiat_currency()
    }

    /// Sync method using cached prices, returns None if no cached prices
    #[uniffi::method]
    pub fn amount_in_fiat(&self, amount: Arc<Amount>) -> Option<f64> {
        amount_display::wallet_amount_in_fiat_cached(amount)
    }

    /// Formats a raw amount for display (e.g., "0.00050000 BTC")
    ///
    /// Use this for absolute amounts like balances or input values.
    /// Does NOT include direction prefix - use `display_sent_and_received_amount`
    /// for transaction amounts that need +/- indicators.
    #[uniffi::method(default(show_unit = true))]
    pub fn display_amount(&self, amount: Arc<Amount>, show_unit: bool) -> String {
        let metadata = self.metadata.read().clone();
        amount_display::wallet_display_amount(metadata, amount, show_unit)
    }

    /// Formats a pending BTC amount (e.g. "+ 0.00050000 BTC pending")
    /// Returns None if the amount is zero.
    #[uniffi::method]
    pub fn display_amount_pending_fmt(&self, amount: Arc<Amount>) -> Option<String> {
        let metadata = self.metadata.read().clone();
        amount_display::wallet_display_amount_pending_fmt(metadata, amount)
    }

    /// Formats a BTC amount with direction prefix (e.g., "-0.00050000 BTC")
    ///
    /// Includes "-" prefix for outgoing transactions, no prefix for incoming.
    /// Use this for displaying unsigned transaction BTC amounts in lists.
    #[uniffi::method]
    pub fn display_amount_with_direction(
        &self,
        amount: Arc<Amount>,
        direction: TransactionDirection,
    ) -> String {
        let metadata = self.metadata.read().clone();
        amount_display::wallet_display_amount_with_direction(metadata, amount, direction)
    }

    /// Formats a transaction amount with direction prefix (e.g., "-0.00050000 BTC")
    ///
    /// Includes "-" prefix for outgoing transactions, no prefix for incoming.
    /// Use this for displaying confirmed/unconfirmed transaction amounts in lists.
    #[uniffi::method]
    pub fn display_sent_and_received_amount(
        &self,
        sent_and_received: Arc<SentAndReceived>,
    ) -> String {
        let metadata = self.metadata.read().clone();
        amount_display::wallet_display_sent_and_received_amount(metadata, sent_and_received)
    }

    #[uniffi::method(default(with_suffix = true))]
    pub fn display_fiat_amount(&self, amount: f64, with_suffix: bool) -> String {
        let metadata = self.metadata.read().clone();
        amount_display::wallet_display_fiat_amount(metadata, amount, with_suffix)
    }

    /// Formats a pending fiat amount (e.g. "+ $50.00 pending")
    /// Returns None if the amount is zero.
    #[uniffi::method(default(with_suffix = true))]
    pub fn display_fiat_amount_pending_fmt(
        &self,
        amount: f64,
        with_suffix: bool,
    ) -> Option<String> {
        let metadata = self.metadata.read().clone();
        amount_display::wallet_display_fiat_amount_pending_fmt(metadata, amount, with_suffix)
    }

    /// Formats a fiat amount with direction prefix (e.g., "-$50.00")
    ///
    /// Includes "-" prefix for outgoing transactions, no prefix for incoming.
    /// Use this for displaying confirmed/unconfirmed transaction fiat amounts in lists.
    #[uniffi::method(default(with_suffix = true))]
    pub fn display_fiat_amount_with_direction(
        &self,
        amount: f64,
        direction: TransactionDirection,
        with_suffix: bool,
    ) -> String {
        let metadata = self.metadata.read().clone();
        amount_display::wallet_display_fiat_amount_with_direction(
            metadata,
            amount,
            direction,
            with_suffix,
        )
    }

    #[uniffi::method]
    pub fn convert_to_fiat(&self, amount: Arc<Amount>, prices: Arc<PriceResponse>) -> f64 {
        let price = self.selected_fiat_price(&prices);
        fiat_cents(&amount, price) as f64 / 100.0
    }

    /// Fiat values for a fee bump's cost rows, in the user's currency
    ///
    /// Each fee rounds up to the cent on its own, so the additional cost is
    /// the difference of the rounded fees: the current fee plus the additional
    /// cost then equals the new fee to the cent
    #[uniffi::method]
    pub fn fee_bump_fiat_cost(
        &self,
        original_fee: Arc<Amount>,
        new_fee: Arc<Amount>,
        prices: Arc<PriceResponse>,
    ) -> FeeBumpFiatCost {
        let price = self.selected_fiat_price(&prices);
        let cents = FeeBumpCostCents::new(&original_fee, &new_fee, price);
        let display = |cents: u64| self.display_fiat_amount(cents as f64 / 100.0, true);

        FeeBumpFiatCost {
            current_fee: display(cents.current_fee),
            additional_cost: display(cents.additional_cost),
            new_fee: display(cents.new_fee),
        }
    }

    #[uniffi::method(default(with_suffix = true))]
    pub fn convert_and_display_fiat(
        &self,
        amount: Arc<Amount>,
        prices: Arc<PriceResponse>,
        with_suffix: bool,
    ) -> String {
        let fiat = self.convert_to_fiat(amount, prices);
        self.display_fiat_amount(fiat, with_suffix)
    }

    #[uniffi::method]
    pub fn display_confirmation_count(&self, confirmations: u32) -> String {
        format_confirmation_count(confirmations)
    }
}

impl RustWalletManager {
    fn selected_fiat_price(&self, prices: &PriceResponse) -> f64 {
        prices.get_for_currency(self.selected_fiat_currency()) as f64
    }
}

/// A fee bump's cost rows in fiat, formatted for display
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FeeBumpFiatCost {
    /// What the transaction being replaced pays
    pub current_fee: String,

    /// How much more the replacement pays
    pub additional_cost: String,

    /// What the replacement pays
    pub new_fee: String,
}

/// A fee bump's cost rows in whole cents, which always add up
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FeeBumpCostCents {
    current_fee: u64,
    additional_cost: u64,
    new_fee: u64,
}

impl FeeBumpCostCents {
    fn new(original_fee: &Amount, new_fee: &Amount, price: f64) -> Self {
        let current_fee = fiat_cents(original_fee, price);
        let new_fee = fiat_cents(new_fee, price);

        Self { current_fee, additional_cost: new_fee.saturating_sub(current_fee), new_fee }
    }
}

/// The amount in fiat cents at `price` per bitcoin, rounded up
fn fiat_cents(amount: &Amount, price: f64) -> u64 {
    (amount.as_btc() * price * 100.0).ceil() as u64
}

fn format_confirmation_count(confirmations: u32) -> String {
    confirmations.thousands_int()
}

#[cfg(test)]
mod tests {
    use cove_types::amount::Amount;

    use super::{FeeBumpCostCents, format_confirmation_count};

    #[test]
    fn fee_bump_cost_cents_add_up_when_each_fee_rounds_up() {
        // rounded up on their own, 617 sats is 37¢ and 2,557 sats is 152¢, a cent more
        // than the 188¢ the 3,174 sat total rounds to
        let cents =
            FeeBumpCostCents::new(&Amount::from_sat(617), &Amount::from_sat(3_174), 59_200.0);

        assert_eq!(cents, FeeBumpCostCents { current_fee: 37, additional_cost: 151, new_fee: 188 });
    }

    #[test]
    fn confirmation_count_formats_with_grouping() {
        assert_eq!(format_confirmation_count(0), "0");
        assert_eq!(format_confirmation_count(1), "1");
        assert_eq!(format_confirmation_count(1_000_000), "1,000,000");
    }
}
