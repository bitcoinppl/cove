use std::sync::Arc;

use crate::wallet::metadata::FiatOrBtc;
use cove_types::{amount::Amount, unit::BitcoinUnit};
use cove_util::format::{self, NumberFormatter as _};
use tracing::debug;

use super::{
    sanitize,
    state::{AmountEntryMode, SendFlowManagerState},
};

#[derive(Debug, Clone)]
pub struct BtcOnChangeHandler {
    mode: AmountEntryMode,
    max_selected: Option<Arc<Amount>>,
    btc_price_in_fiat: Option<u64>,
}

#[derive(Debug, Default)]
pub struct Changeset {
    pub entering_amount_btc: Option<String>,
    pub amount_btc: Option<Amount>,
    pub amount_fiat: Option<f64>,
    pub clear_max_selected: bool,
}

impl BtcOnChangeHandler {
    /// A handler that parses in the state's entry mode, against its Max and price
    pub fn new(state: &SendFlowManagerState) -> Self {
        let mode = state.amount_entry.mode;
        let max_selected = state.max_selected.as_ref().map(|max| max.amount.clone());
        let btc_price_in_fiat = state.btc_price_in_fiat;

        Self { mode, max_selected, btc_price_in_fiat }
    }

    /// A handler that parses bitcoin text typed in `unit`, whatever the state's entry mode is now
    pub fn typed_in(state: &SendFlowManagerState, unit: BitcoinUnit) -> Self {
        let mode = AmountEntryMode { unit, fiat_or_btc: FiatOrBtc::Btc };
        Self { mode, ..Self::new(state) }
    }

    /// Parses text on its own, with no earlier text to compare it to, as an edit that arrived
    /// after the field was rewritten for another unit; cleared text is a zero amount
    pub fn parse_fresh(&self, text: &str) -> Changeset {
        if text.trim().is_empty() {
            return Changeset {
                amount_btc: Some(Amount::from_sat(0)),
                amount_fiat: Some(0.0),
                ..Default::default()
            };
        }

        self.on_change("", text)
    }

    pub fn on_change(&self, old_value: &str, new_value: &str) -> Changeset {
        // ---------------------------------------------------------------------
        // 1. early exits and sanitization
        // ---------------------------------------------------------------------
        if self.mode.fiat_or_btc == FiatOrBtc::Fiat {
            return Changeset::default();
        }

        let old = old_value.trim();
        let new_value_trimmed = new_value.trim();

        // strip BTC-unit tokens from pasted input (e.g. "100 SATS" → "100"). #314
        let Some(new) = sanitize::sanitize_btc_amount(new_value_trimmed) else {
            return Changeset { entering_amount_btc: Some(old.into()), ..Default::default() };
        };

        // If sanitization stripped tokens (e.g. "100 BTC" → "100"), early exits must still
        // emit the cleaned string so the raw pasted text doesn't stay visible in the UI.
        let sanitization_changed = new != new_value_trimmed;

        let allows_point = self.mode.unit == BitcoinUnit::Btc;
        if let Some(text) = sanitize::replace_typed_comma(old, &new, allows_point) {
            return Changeset { entering_amount_btc: Some(text), ..Default::default() };
        }

        // early exit if nothing changed
        if old == new {
            return Changeset {
                entering_amount_btc: sanitization_changed.then_some(old.into()),
                ..Default::default()
            };
        }

        if new == "00" {
            return Changeset {
                entering_amount_btc: Some("0".into()),
                amount_btc: Some(Amount::from_sat(0)),
                amount_fiat: Some(0.0),
                ..Default::default()
            };
        }

        if new.is_empty() {
            return Changeset {
                amount_btc: Some(Amount::from_sat(0)),
                amount_fiat: Some(0.0),
                ..Default::default()
            };
        }

        let unit = self.mode.unit;

        // decimal points `.` count
        let number_of_periods = new.chars().filter(|c| *c == '.').count();

        if unit == BitcoinUnit::Sat && number_of_periods > 0 {
            return Changeset { entering_amount_btc: Some(old.to_string()), ..Default::default() };
        }

        if number_of_periods > 1 {
            return Changeset { entering_amount_btc: Some(old.to_string()), ..Default::default() };
        }

        // starting to enter decimal point values, no changes for now
        if new.ends_with('.') {
            return Changeset::default();
        }

        // ---------------------------------------------------------------------
        // 2. normalize for parsing
        // ---------------------------------------------------------------------
        let mut changeset = Changeset::default();
        let mut unformatted = new.replace(',', "");

        if unformatted == "." {
            unformatted = "0.".into();
            changeset.entering_amount_btc = Some("0.".into());
        }

        // if the unformatted is the same as the old value, then we don't need to do anything
        if old.replace(',', "") == unformatted {
            return Changeset {
                entering_amount_btc: sanitization_changed.then_some(old.into()),
                ..Default::default()
            };
        }

        // ---------------------------------------------------------------------
        // 3. parse to `Amount`
        // ---------------------------------------------------------------------

        let amount = match unit {
            BitcoinUnit::Sat => unformatted.parse::<u64>().ok().map(Amount::from_sat),
            BitcoinUnit::Btc => {
                unformatted.parse::<f64>().ok().and_then(|v| Amount::from_btc(v).ok())
            }
        };

        let amount = if let Some(a) = amount {
            a
        } else {
            // the unparsed text is raw user input, so it stays out of the log
            debug!("unable to parse amount, {} chars", unformatted.len());
            return Changeset { entering_amount_btc: Some(old.into()), ..Default::default() };
        };

        // check if its over the max
        if amount > Amount::MAX_MONEY {
            return Changeset { entering_amount_btc: Some(old.into()), ..Default::default() };
        }

        // ---------------------------------------------------------------------
        // 4. apply rules
        // ---------------------------------------------------------------------
        if let Some(max) = &self.max_selected
            && &amount < max
        {
            // clear the max selected
            changeset.clear_max_selected = true;
        }

        // set the amount
        changeset.amount_btc = Some(amount);

        // set the fiat amount display
        if let Some(price) = self.btc_price_in_fiat {
            changeset.amount_fiat = Some(amount.as_btc() * (price as f64));
        }

        let entering_amount_btc = match unit {
            BitcoinUnit::Sat => Some(amount.as_sats().thousands_int()),
            BitcoinUnit::Btc => format::btc_typing(&unformatted),
        };

        if let Some(entering_amount_btc) = entering_amount_btc
            && entering_amount_btc != new_value
        {
            changeset.entering_amount_btc = Some(entering_amount_btc);
        }

        changeset
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handler(unit: BitcoinUnit) -> BtcOnChangeHandler {
        let mode = AmountEntryMode { unit, fiat_or_btc: FiatOrBtc::Btc };
        BtcOnChangeHandler { mode, max_selected: None, btc_price_in_fiat: None }
    }

    #[test]
    fn typed_comma_enters_a_decimal_point() {
        let handler = handler(BitcoinUnit::Btc);
        let text = |old, new| handler.on_change(old, new).entering_amount_btc;

        assert_eq!(text("0", "0,").as_deref(), Some("0."));
        assert_eq!(text("0.5", "0.5,").as_deref(), Some("0.5"));
        assert_eq!(handler.on_change("0.00", "0.001").amount_btc, Some(Amount::from_sat(100_000)));
    }

    #[test]
    fn typed_comma_is_rejected_for_sats() {
        let result = handler(BitcoinUnit::Sat).on_change("12", "12,");
        assert_eq!(result.entering_amount_btc.as_deref(), Some("12"));
    }

    #[test]
    fn thousands_separator_is_not_a_decimal_point() {
        let result = handler(BitcoinUnit::Btc).on_change("1000", "1,000");
        assert_eq!(result.entering_amount_btc, None);
        assert_eq!(result.amount_btc, None);
    }
}
