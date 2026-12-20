use std::sync::Arc;

use act_zero::call;
use cove_common::consts::LOW_SEND_WARNING_SATS;
use tracing::{debug, info, trace, warn};

use crate::{
    fee_client::FEE_CLIENT,
    manager::wallet_manager::{WalletManagerError, actor::ManualFeeError},
    transaction::FeeRate,
    wallet::Address,
};

use cove_types::{
    amount::Amount,
    fees::{
        FeeRateOption, FeeRateOptionWithTotalFee, FeeRateOptions, FeeRateOptionsWithTotalFee,
        FeeSpeed,
    },
};

use super::{
    DeferredSender, Error, Message, Result, RustSendFlowManager, SendFlowError,
    remote_fee_rate_options,
    state::{EnterMode, FeePricing, FeeQuote, FeeRequest, FeeSelection},
};

enum FeeUpdate {
    Calculated(FeeSelection, FeeQuote),
    Select(FeeRateOption),
    Refresh(FeeSelection),
}

fn selected_fee_rate_for_options(
    fee_options: &FeeRateOptionsWithTotalFee,
    selected_fee_rate: Option<&Arc<FeeRateOptionWithTotalFee>>,
) -> Arc<FeeRateOptionWithTotalFee> {
    let Some(selected_fee_rate) = selected_fee_rate else {
        return Arc::new(fee_options.medium);
    };

    match selected_fee_rate.fee_speed {
        FeeSpeed::Custom { .. } => {
            fee_options.custom().unwrap_or_else(|| fee_options.medium.into())
        }
        FeeSpeed::Fast => fee_options.fast.into(),
        FeeSpeed::Medium => fee_options.medium.into(),
        FeeSpeed::Slow => fee_options.slow.into(),
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl RustSendFlowManager {
    /// get the custom fee rate option
    #[uniffi::method]
    pub async fn get_custom_fee_option(
        self: &Arc<Self>,
        fee_rate: Arc<FeeRate>,
        fee_speed: FeeSpeed,
    ) -> Result<Arc<FeeRateOptionWithTotalFee>, Error> {
        let fee_rate = Arc::unwrap_or_clone(fee_rate);
        let psbt = self.build_psbt(None, None, fee_rate).await?;

        let total_fee = psbt.fee().map_err(Error::unable_to_get_fee_details)?;

        let fee_rate_option =
            FeeRateOptionWithTotalFee { fee_speed, fee_rate, total_fee: Some(total_fee) };

        Ok(fee_rate_option.into())
    }
}

impl RustSendFlowManager {
    pub(crate) fn selected_fee_rate(&self) -> Option<Arc<FeeRateOptionWithTotalFee>> {
        self.state.lock().fee_selection.as_ref().map(|selection| selection.selected.clone())
    }

    pub(crate) fn update_custom_rate(&self, custom: Option<FeeRateOptionWithTotalFee>) {
        let mut state = self.state.lock();
        let custom = custom.filter(FeeRateOptionWithTotalFee::is_custom).map(|option| {
            let rate = option.fee_rate_options();
            state
                .current_quote()
                .and_then(|quote| quote.option(rate))
                .unwrap_or_else(|| FeeRateOptionWithTotalFee::without_total(rate))
        });
        let Some(selection) = state.fee_selection.as_mut() else { return };
        Arc::make_mut(&mut selection.options).custom = custom;
        self.reconciler.send(Message::UpdateFeeSelection(selection.clone()));
    }

    pub(crate) async fn get_and_update_base_fee_rate_options(
        self: &Arc<Self>,
    ) -> Option<Arc<FeeRateOptions>> {
        let fee_response = match FEE_CLIENT.fetch_and_get_fees().await {
            Ok(fee_response) => fee_response,
            Err(error) => {
                self.record_fee_failure(Some(format!("unable to fetch fee rates: {error}")));
                return None;
            }
        };

        let fees = Arc::new(remote_fee_rate_options(fee_response)?);

        {
            let mut state = self.state.lock();
            state.fee_rate_options_base = Some(fees.clone());
            state.has_base_fees = true;
        }

        Some(fees)
    }

    /// Logs a fee update failure only when it differs from the last one, since fees recalculate
    /// on every amount or address edit
    pub(crate) fn record_fee_failure(&self, failure: Option<String>) {
        let previous = {
            let mut state = self.state.lock();
            if state.last_fee_failure == failure {
                return;
            }

            std::mem::replace(&mut state.last_fee_failure, failure.clone())
        };

        match (previous, failure) {
            (_, Some(failure)) => warn!("send flow fee update failed: {failure}"),
            (Some(_), None) => info!("send flow fee update recovered"),
            (None, None) => {}
        }
    }

    pub(crate) async fn get_or_update_fee_rate_options(self: &Arc<Self>) {
        trace!("get_or_update_fee_rate_options");

        let needs_rates = self.state.lock().fee_rate_options_base.is_none();
        if needs_rates {
            self.get_and_update_base_fee_rate_options().await;
        }

        let request = self.state.lock().fee_request();
        let address = request.address.clone();
        let amount_sats = request.amount_sats;

        // the address and amount come from user input, and the amount can be a pasted PIN parsed
        // as sats, so only their presence is logged
        trace!(
            "get_or_update_fee_rate_options: has address {}, has amount {}",
            address.is_some(),
            amount_sats.is_some()
        );
        let wallet_actor = self.wallet_actor();
        let state = self.state.clone();

        let Some(fee_rate_options_base) = request.rates.as_deref().copied() else {
            return;
        };

        let address = {
            let first_address = state.lock().first_address.clone();
            let first_address_result = match first_address {
                Some(_) => Ok(()),
                None => self.get_first_address().await,
            };

            match (address, first_address) {
                (Some(address), _) => address,
                (None, Some(first_address)) => first_address,
                (None, None) => {
                    // fees fall back to the first address until the user enters one
                    if let Err(error) = first_address_result {
                        self.record_fee_failure(Some(format!(
                            "unable to load first address: {error}"
                        )));
                    }

                    return;
                }
            }
        };

        let mode = &request.mode;
        let address = Arc::unwrap_or_clone(address);

        let amount_sats_for_fee_calc = match mode {
            EnterMode::CoinControl(cc) if cc.is_max_selected => cc.max_send().to_sat(),
            _ => amount_sats.unwrap_or(LOW_SEND_WARNING_SATS),
        };

        let amount_for_fee_calc = Amount::from_sat(amount_sats_for_fee_calc);

        let custom = request.selected.filter(|option| option.fee_speed.is_custom());
        let mut unavailable = Vec::new();
        let new_fee_rate_options = match (request.drain, mode) {
            (true, _) => {
                call!(wallet_actor.fee_rate_options_with_total_fee_for_drain(
                    fee_rate_options_base,
                    address.clone()
                ))
                .await
            }
            (false, EnterMode::SetAmount) => {
                call!(wallet_actor.fee_rate_options_with_total_fee(
                    fee_rate_options_base,
                    custom,
                    amount_for_fee_calc.into(),
                    address.clone()
                ))
                .await
            }
            (false, EnterMode::CoinControl(cc)) => {
                call!(wallet_actor.fee_rate_options_with_total_fee_for_manual(
                    cc.utxo_list(),
                    fee_rate_options_base,
                    custom,
                    amount_for_fee_calc.into(),
                    address.clone()
                ))
                .await
                .map(|result| {
                    result.map(|fees| {
                        unavailable = fees.unavailable();
                        fees.into()
                    })
                })
            }
        };

        let mut fee_rate_options = match new_fee_rate_options {
            Ok(Ok(fee_rate_options)) => fee_rate_options,
            // an amount below dust or above the spendable balance is an input state the screen
            // shows, and its message changes with every keystroke, so it is not a failure
            Ok(Err(WalletManagerError::OutputBelowDustLimit)) => {
                if !request.drain && matches!(mode, EnterMode::SetAmount) {
                    self.state.lock().reject_fee(request, SendFlowError::SendBelowDustLimit);
                }

                return debug!("send flow fees unavailable: amount below dust limit");
            }

            Ok(Err(WalletManagerError::LockedOutputsSelected)) => {
                self.state.lock().reject_fee(request, SendFlowError::LockedOutputsSelected);
                return;
            }

            Ok(Err(WalletManagerError::InsufficientFunds(_))) => {
                return debug!("send flow fees unavailable: insufficient funds");
            }

            Ok(Err(error)) => {
                return self.record_fee_failure(Some(format!("unable to calculate fees: {error}")));
            }

            // the wallet actor stops when the wallet closes, so this send flow is going away
            Err(_) => {
                return self.record_fee_failure(Some(
                    "wallet actor stopped during fee calculation".to_string(),
                ));
            }
        };

        self.record_fee_failure(None);

        let selected_fee_rate =
            request.selected.map(FeeRateOptionWithTotalFee::without_total).map(Arc::new);
        if custom.is_some()
            && fee_rate_options.custom.is_none()
            && let Some(updated_options) = self
                .updated_custom_fee_option(
                    address.clone(),
                    amount_for_fee_calc,
                    fee_rate_options,
                    selected_fee_rate.clone(),
                )
                .await
        {
            fee_rate_options = updated_options;
        }

        let fee_rate_options_with_total_fee = Arc::new(fee_rate_options);
        let selected = selected_fee_rate_for_options(
            &fee_rate_options_with_total_fee,
            selected_fee_rate.as_ref(),
        );

        let fee_selection = FeeSelection::new(fee_rate_options_with_total_fee, selected);
        self.apply_calculated_fee(request, fee_selection, unavailable);
    }

    /// A calculation started for an older payment cannot satisfy the new amount check
    pub(crate) fn apply_calculated_fee(
        self: &Arc<Self>,
        request: FeeRequest,
        selection: FeeSelection,
        unavailable: Vec<(FeeRateOption, ManualFeeError)>,
    ) {
        let _turn = self.address_entry.lock();
        let mut sender = self.reconciler.deferred_sender();
        let quote = FeeQuote { request, options: selection.options.clone(), unavailable };
        self.store_fee_selection(FeeUpdate::Calculated(selection, quote), &mut sender);
    }

    /// Stores a fee selection and brings along everything derived from the selected rate
    ///
    /// Every write of the fee selection goes through here, whether the user picked a rate or a
    /// refresh replaced the options, so a selected Max always matches the rate it is sent at
    fn apply_fee_selection(self: &Arc<Self>, selection: FeeSelection, sender: &mut DeferredSender) {
        self.store_fee_selection(FeeUpdate::Refresh(selection), sender);
    }

    pub(crate) fn select_rate(self: &Arc<Self>, rate: FeeRateOption, sender: &mut DeferredSender) {
        self.store_fee_selection(FeeUpdate::Select(rate), sender);
    }

    fn store_fee_selection(self: &Arc<Self>, update: FeeUpdate, sender: &mut DeferredSender) {
        let (selection, max_is_stale, unavailable) = {
            let mut state = self.state.lock();
            let selection = match update {
                FeeUpdate::Calculated(selection, quote) => {
                    if quote.request != state.fee_request() {
                        return;
                    }

                    state.fee_pricing = FeePricing::Completed(quote);
                    selection
                }
                FeeUpdate::Select(rate) => {
                    let Some(current) = state.fee_selection.as_ref() else { return };
                    let mut options = current.options.clone();

                    // a fee sheet can outlive an edit, so take only its rate
                    let priced = state.current_quote().and_then(|quote| quote.option(rate));
                    let selected =
                        priced.unwrap_or_else(|| FeeRateOptionWithTotalFee::without_total(rate));
                    if selected.is_custom() {
                        Arc::make_mut(&mut options).custom = Some(selected);
                    }

                    FeeSelection::new(options, selected)
                }
                FeeUpdate::Refresh(selection) => {
                    state.fee_pricing = FeePricing::Pending;
                    selection
                }
            };
            if state.fee_selection.as_ref() != Some(&selection) {
                state.clear_warning_acknowledgements();
            }

            state.fee_selection = Some(selection.clone());
            (selection, state.max_is_stale(), state.unavailable_fee().is_some())
        };

        let has_total_fee = selection.selected.total_fee.is_some();
        sender.queue(Message::UpdateFeeSelection(selection));

        // refreshed rates arrive without totals, and coin-control Max and the fee checks need one
        if !has_total_fee && !unavailable {
            self.schedule_fee_rate_update();
        }

        self.reconcile_coin_control_amount_for_selected_fee(sender);

        // after coin-control Max fits the new fee, so the held check never alerts on an amount
        // that reconcile just lowered
        if has_total_fee {
            self.run_amount_check_awaiting_fee(sender);
        }

        // a Max amount is drained at one rate, so at any other rate it leaves change or overspends;
        // a totals-only update keeps the rate, so it does not drain again
        if max_is_stale {
            let me = self.clone();
            cove_tokio::task::spawn(async move { me.refresh_max_send_report_error().await });
        }
    }

    /// Applies rates just fetched from the fee server, keeping the selected speed
    pub(crate) fn apply_fetched_fee_rates(self: &Arc<Self>, base_options: FeeRateOptions) {
        let mut fee_options = FeeRateOptionsWithTotalFee::without_totals(base_options);
        let manual = self.state.lock().mode.is_coin_control();
        let selected = self
            .selected_fee_rate()
            .and_then(|selected| match selected.fee_speed {
                FeeSpeed::Fast => Some(Arc::new(fee_options.fast)),
                FeeSpeed::Medium => Some(Arc::new(fee_options.medium)),
                FeeSpeed::Slow => Some(Arc::new(fee_options.slow)),
                FeeSpeed::Custom { .. } if manual => {
                    let rate =
                        FeeRateOptionWithTotalFee::without_total(selected.fee_rate_options());
                    fee_options.custom = Some(rate);
                    Some(Arc::new(rate))
                }
                FeeSpeed::Custom { .. } => {
                    fee_options.get_fee_rate_with(selected.fee_rate.sat_per_vb())
                }
            })
            .unwrap_or_else(|| Arc::new(fee_options.medium));

        let fee_selection = FeeSelection::new(Arc::new(fee_options), selected);
        self.state.lock().fee_rate_options_base = Some(Arc::new(base_options));

        let mut sender = self.reconciler.deferred_sender();
        self.apply_fee_selection(fee_selection, &mut sender);

        // set last so Set Amount, which waits on it, opens with the refreshed selection in place
        self.state.lock().has_base_fees = true;
    }

    /// Returns the fee rate options with the updated custom fee
    async fn updated_custom_fee_option(
        self: &Arc<Self>,
        address: Address,
        amount: Amount,
        fee_rate_options: FeeRateOptionsWithTotalFee,
        selected_fee_rate: Option<Arc<FeeRateOptionWithTotalFee>>,
    ) -> Option<FeeRateOptionsWithTotalFee> {
        let selected_fee_rate = selected_fee_rate?;
        if !matches!(selected_fee_rate.fee_speed, FeeSpeed::Custom { .. }) {
            return None;
        }

        let psbt =
            match self.build_psbt(Some(address), Some(amount), selected_fee_rate.fee_rate).await {
                Ok(psbt) => psbt,
                Err(SendFlowError::SendBelowDustLimit) => {
                    self.reconciler
                        .send_async(Message::SetAlert(SendFlowError::SendBelowDustLimit.into()))
                        .await;
                    return None;
                }
                Err(error) => {
                    let error = Error::unable_to_get_max_send(error);
                    self.reconciler.send_async(Message::SetAlert(error.into())).await;
                    return None;
                }
            };

        let total_fee = match psbt.fee().map_err(Error::unable_to_get_fee_details) {
            Ok(total_fee) => total_fee,
            Err(error) => {
                let error = Error::unable_to_get_max_send(error);
                self.reconciler.send_async(Message::SetAlert(error.into())).await;
                return None;
            }
        };

        let mut new_custom_with_fee = Arc::unwrap_or_clone(selected_fee_rate.clone());
        new_custom_with_fee.total_fee = Some(total_fee);

        let fee_rate_options = fee_rate_options.add_custom_fee_rate(new_custom_with_fee.into());
        Some(fee_rate_options)
    }
}
