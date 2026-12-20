use std::sync::Arc;

use cove_types::{
    amount::Amount,
    unit::BitcoinUnit,
    utxo::{Utxo, UtxoList},
};
use tracing::debug;

use super::{RustSendFlowManager, amount_input::apply_amount, state::EnterMode};

enum CoinAmount {
    Entered(Amount),
    Max(Amount),
}

impl CoinAmount {
    fn priced(amount: Amount, maximum: Amount) -> Self {
        let select_max = match soft_maximum(maximum) {
            Some(limit) => amount > limit,
            None => maximum > Amount::ZERO && amount >= maximum,
        };
        if select_max { Self::Max(maximum) } else { Self::Entered(amount) }
    }

    fn apply(
        self,
        state: &mut super::SendFlowManagerState,
        sender: &mut super::DeferredSender,
    ) -> Option<bool> {
        let EnterMode::CoinControl(mode) = &mut state.mode else { return None };
        mode.is_max_selected = matches!(self, Self::Max(_));
        let amount = match self {
            Self::Entered(amount) => amount.min(mode.max_send()),
            Self::Max(maximum) => maximum,
        };

        Some(apply_amount(state, amount, sender))
    }
}

pub(crate) fn soft_maximum(maximum: Amount) -> Option<Amount> {
    let minimum_change = Amount::from_sat(600);
    (maximum > minimum_change).then(|| maximum - minimum_change)
}

impl RustSendFlowManager {
    pub(crate) fn handle_coin_control_amount_changed(
        self: &Arc<Self>,
        amount: Amount,
    ) -> Option<()> {
        // the slider can explicitly select the displayed Max
        let intent = match self.max_send_minus_fees() {
            Some(maximum) => CoinAmount::priced(amount, maximum),
            None => CoinAmount::Entered(amount),
        };
        self.apply_coin_amount(intent)
    }

    fn apply_coin_amount(self: &Arc<Self>, intent: CoinAmount) -> Option<()> {
        let changed = self.update_state(|state, sender| intent.apply(state, sender))?;
        if changed {
            self.schedule_fee_rate_update();
        }
        Some(())
    }

    pub(crate) fn reconcile_coin_control_amount_for_selected_fee(
        self: &Arc<Self>,
        sender: &mut super::DeferredSender,
    ) {
        let mut state = self.state.lock();
        let EnterMode::CoinControl(mode) = &state.mode else { return };
        let Some(rate) = state.fee_selection.as_ref().map(|fees| fees.selected.fee_rate_options())
        else {
            return;
        };
        let Some(fee) = state
            .current_quote()
            .and_then(|quote| quote.option(rate))
            .and_then(|option| option.total_fee)
        else {
            return;
        };
        let maximum = Amount::from_sat(mode.max_send().to_sat().saturating_sub(fee.to_sat()));
        if maximum == Amount::ZERO {
            return;
        }

        let intent = if mode.is_max_selected {
            if state.amount_sats == Some(maximum.to_sat()) {
                return;
            }
            CoinAmount::Max(maximum)
        } else {
            let Some(sats) = state.amount_sats else { return };
            let intent = CoinAmount::priced(Amount::from_sat(sats), maximum);
            if matches!(intent, CoinAmount::Entered(_)) {
                return;
            }
            intent
        };

        if intent.apply(&mut state, sender) == Some(true) {
            self.schedule_fee_rate_update();
        }
    }

    /// Applies the custom amount typed while the sheet showed `unit`
    ///
    /// The text is parsed in the unit it was typed in rather than the entry mode's, which a
    /// display preference change can move on before the edit arrives; Rust keeps only the amount,
    /// and renders it in the current mode
    pub(crate) fn handle_coin_control_entered_amount_changed(
        self: &Arc<Self>,
        amount: String,
        unit: BitcoinUnit,
    ) -> Option<()> {
        // the text is raw user input and can hold a pasted PIN, so only its length is logged
        debug!("handle_coin_control_entered_amount_changed: {} chars", amount.len());
        let amount = amount.chars().filter(|c| c.is_numeric() || *c == '.').collect::<String>();
        let amount = match unit {
            BitcoinUnit::Sat => Amount::from_sat(amount.parse::<u64>().ok()?),
            BitcoinUnit::Btc => Amount::from_btc_str(&amount).ok()?,
        };

        self.apply_coin_amount(CoinAmount::Entered(amount))
    }

    pub(crate) fn set_coin_control_mode(self: &Arc<Self>, utxos: Vec<Utxo>) {
        if utxos.is_empty() {
            return;
        }

        let utxo_list = Arc::new(UtxoList::from(utxos));
        match self.state.lock().mode.clone() {
            // already in coin control mode with the same coins, so the amount typed for them stays
            EnterMode::CoinControl(cc) if cc.utxo_list.has_same_coins(&utxo_list.utxos) => {
                return;
            }
            _ => {}
        }

        self.update_state(|state, sender| {
            state.clear_warning_acknowledgements();
            state.mode = EnterMode::coin_control_max(utxo_list.clone());
            if let Some(selection) = state.invalidate_stale_quote() {
                sender.queue(super::Message::UpdateFeeSelection(selection));
            }
            super::amount_input::apply_amount(state, utxo_list.total, sender);
        });

        let me = self.clone();
        cove_tokio::task::spawn(async move {
            me.get_or_update_fee_rate_options().await;
        });
    }

    pub(crate) fn disable_coin_control_mode(self: &Arc<Self>) {
        if !self.state.lock().mode.is_coin_control() {
            debug!("coin control mode is already disabled");
            return;
        }

        self.update_state(|state, sender| {
            state.clear_warning_acknowledgements();
            state.mode = EnterMode::SetAmount;
            if let Some(selection) = state.invalidate_stale_quote() {
                sender.queue(super::Message::UpdateFeeSelection(selection));
            }
        });

        let me = self.clone();
        cove_tokio::task::spawn(async move {
            me.get_or_update_fee_rate_options().await;
        });
    }
}
