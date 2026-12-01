mod address_input;
pub mod address_ownership;
pub mod alert_state;
mod amount_input;
pub mod amount_or_max;
pub mod btc_on_change;
mod coin_control;
mod display_preferences;
pub mod error;
mod fee_selection;
pub mod fiat_on_change;
mod finalize;
mod psbt_builder;
mod read_api;
mod sanitize;
pub mod state;
mod validation;

#[cfg(test)]
mod coin_control_lock_tests;
#[cfg(test)]
mod test_support;

use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use cove_tokio::{AbortableTask, DebouncedTask};

use crate::{
    app::App,
    fee_client::{FEE_CLIENT, FeeResponse},
    fiat::client::PriceResponse,
    transfer_destination::TransferRecipient,
    wallet::{
        Address,
        balance::Balance,
        metadata::{FiatOrBtc, WalletId},
    },
};
use act_zero::WeakAddr;
use address_input::PaymentRequestOrigin;
use alert_state::{SendFlowAlertState, SendFlowWarningKind};
use amount_or_max::AmountOrMax;
use backon::{ExponentialBuilder, Retryable};
use btc_on_change::BtcOnChangeHandler;
use cove_common::consts::LOW_SEND_WARNING_SATS;
use cove_types::{
    address::AddressWithNetwork,
    amount::Amount,
    fees::{FeeRateOptionWithTotalFee, FeeRateOptions, FeeRateOptionsWithTotalFee},
    unit::BitcoinUnit,
    utxo::Utxo,
};
use error::SendFlowError;
use fiat_on_change::FiatOnChangeHandler;
use parking_lot::Mutex;
use state::{
    AmountEntryMode, CoinControlMode, EnterMode, FeeSelection, SendFlowManagerState,
    SendFlowWallet, State,
};
use tracing::{debug, error, trace, warn};
use validation::AmountAlert;

use super::{
    deferred_sender,
    reconcile_channel::ReconcileChannel,
    wallet_manager::{RustWalletManager, actor::WalletActor},
};

pub type Error = error::SendFlowError;

fn remote_fee_rate_options(fees: FeeResponse) -> Option<FeeRateOptions> {
    match fees.fee_rate_options() {
        Ok(options) => Some(options),
        Err(error) => {
            warn!("ignoring invalid remote fee rates: {error}");
            None
        }
    }
}
type Result<T, E = Error> = std::result::Result<T, E>;

type Action = SendFlowManagerAction;
type Message = SendFlowManagerReconcileMessage;
type Reconciler = dyn SendFlowManagerReconciler;
type DeferredSender = deferred_sender::DeferredSender<Message>;

const LOCK_STATE_LOAD_FAILED_ERROR_ID: &str = "send_flow_lock_state_load_failed";
const HIGH_FEE_WARNING_PERCENT: f64 = 5.0;
const VERY_HIGH_FEE_WARNING_PERCENT: f64 = 20.0;

#[derive(Debug, Copy, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum SetAmountFocusField {
    Amount,
    Address,
}

#[uniffi::export(callback_interface)]
pub trait SendFlowManagerReconciler: Send + Sync + std::fmt::Debug + 'static {
    /// tells the frontend to reconcile the manager changes
    fn reconcile(&self, message: Message);
    fn reconcile_many(&self, messages: Vec<Message>);
}

crate::manager::reconcile_channel::impl_reconcile_sink!(
    dyn SendFlowManagerReconciler,
    Message,
    many
);

#[derive(Debug, uniffi::Object)]
pub struct RustSendFlowManager {
    app: App,

    wallet_manager: Arc<RustWalletManager>,
    pub state: Arc<Mutex<SendFlowManagerState>>,

    reconciler: ReconcileChannel<Message>,

    fee_check_task: DebouncedTask<()>,

    /// Follows the wallet's display preferences, aborted when the send flow is dropped
    display_preferences_task: OnceLock<AbortableTask<()>>,

    /// Taken by each action that puts an address in the send and by a picked wallet's address
    /// when it lands from its task, so they apply one at a time and the latest one wins
    address_entry: Arc<Mutex<()>>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Enum)]
pub enum SendFlowManagerReconcileMessage {
    // reconcile state with swift
    UpdateEnteringBtcAmount(String),
    UpdateEnteringFiatAmount(String),
    UpdateEnteringAddress(String),
    UpdateAddress(Option<Arc<Address>>),
    UpdateAddressOwnership(address_ownership::SendFlowAddressOwnership),

    /// The wallet the user picked to pay, or `None` once the address is no longer its own
    UpdateTransferRecipient(Option<TransferRecipient>),

    SetMaxSelected(Arc<Amount>),
    UnsetMaxSelected,

    UpdateAmountSats(u64),
    UpdateAmountFiat(f64),

    UpdateFocusField(Option<SetAmountFocusField>),

    /// The unit or entry field changed, sent with any entered text rewritten for it
    UpdateAmountEntryMode(AmountEntryMode),

    UpdateFeeSelection(FeeSelection),

    RefreshPresenters,

    // side effects
    SetAlert(SendFlowAlertState),
    ClearAlert,
}

#[derive(Debug, Clone, PartialEq, strum::IntoStaticStr, uniffi::Enum)]
pub enum SendFlowManagerAction {
    ChangeEnteringAddress(String),

    /// Pay another of the user's wallets, filling in its next receive address
    SelectTransferDestination(WalletId),

    ChangeSetAmountFocusField(Option<SetAmountFocusField>),

    SelectMaxSend,
    ClearSendAmount,
    ClearAddress,
    RefreshWalletBalance,

    SetCoinControlMode(Vec<Utxo>),
    DisableCoinControlMode,

    SelectFeeRate(Arc<FeeRateOptionWithTotalFee>),

    // front end changing text fields
    /// The bitcoin amount field's text, with the unit the field showed when it was typed, so an
    /// edit still on its way when the unit changes is never parsed in the new unit
    NotifyEnteringBtcAmountChanged {
        text: String,
        unit: BitcoinUnit,
    },

    /// The fiat amount field's text, which only means a fiat value while amounts are typed in fiat
    NotifyEnteringFiatAmountChanged(String),
    NotifyEnteringAddressChanged(String),

    // front end lets the one of the values were changed
    NotifyPricesChanged(Arc<PriceResponse>),
    NotifyFocusFieldChanged {
        old: Option<SetAmountFocusField>,
        new: Option<SetAmountFocusField>,
    },

    /// Pay the address or BIP 21 payment request the send screen opened with, taking its amount
    /// and Payjoin endpoint
    SetPaymentRequest(Arc<AddressWithNetwork>),

    /// Pay an address or BIP 21 payment request scanned in the send screen, taking its amount and
    /// Payjoin endpoint
    SetScannedPaymentRequest(Arc<AddressWithNetwork>),

    // notify coin control custom amount changed
    NotifyCoinControlAmountChanged(Arc<Amount>),

    /// The custom amount sheet's text, with the unit the sheet showed when it was typed
    NotifyCoinControlEnteredAmountChanged {
        text: String,
        unit: BitcoinUnit,
    },

    // custom fee selection
    ChangeFeeRateOptions(Arc<FeeRateOptionsWithTotalFee>),

    FinalizeAndGoToNextScreen,
    AcknowledgeWarningAndFinalize(SendFlowWarningKind),
}

impl SendFlowManagerAction {
    /// Whether the action puts a new address in the send, or clears it
    const fn enters_address(&self) -> bool {
        matches!(
            self,
            Self::ChangeEnteringAddress(_)
                | Self::SelectTransferDestination(_)
                | Self::NotifyEnteringAddressChanged(_)
                | Self::SetPaymentRequest(_)
                | Self::SetScannedPaymentRequest(_)
                | Self::ClearAddress
        )
    }
}

impl RustSendFlowManager {
    pub fn new(balance: Arc<Balance>, wallet_manager: Arc<RustWalletManager>) -> Arc<Self> {
        let me = Self::with_wallet(wallet_manager, balance);

        // immediately populate cached values if available
        let has_base_fees =
            if let Some(base_options) = FEE_CLIENT.fees().and_then(remote_fee_rate_options) {
                let fee_options = FeeRateOptionsWithTotalFee::without_totals(base_options);
                let selected = Arc::new(fee_options.medium);
                let fee_selection = FeeSelection::new(Arc::new(fee_options), selected);

                let mut state = me.state.lock();
                state.fee_rate_options_base = Some(Arc::new(base_options));
                state.fee_selection = Some(fee_selection);
                state.has_base_fees = true;
                true
            } else {
                false
            };

        debug!(
            "SendFlowManager::new - has_base_fees: {}, balance: {:?}",
            has_base_fees,
            me.state.lock().wallet_balance
        );

        // run all init tasks in background (parallel)
        me.background_init_tasks();
        me
    }

    /// A send flow over the wallet, following its display preferences, with no fees or balance
    /// loaded yet
    ///
    /// The flow subscribes before it reads the starting preferences, so no change can land
    /// between the two and be missed
    pub(crate) fn with_wallet(
        wallet_manager: Arc<RustWalletManager>,
        balance: Arc<Balance>,
    ) -> Arc<Self> {
        let mut display_preferences = wallet_manager.metadata.subscribe_display_preferences();
        let mode = AmountEntryMode::from(*display_preferences.borrow_and_update());
        let wallet = SendFlowWallet::from(&*wallet_manager.metadata.read());
        let state = State::new(wallet, mode, balance);

        let me = Arc::new(Self {
            app: App::global().clone(),
            state: state.into_inner(),
            wallet_manager,
            reconciler: ReconcileChannel::new(50),
            fee_check_task: DebouncedTask::new("fee_check", Duration::from_millis(200)),
            display_preferences_task: OnceLock::new(),
            address_entry: Arc::default(),
        });

        // spawned once the manager exists, so the task can always reach it while it lives
        let follow = Self::follow_display_preferences(Arc::downgrade(&me), display_preferences);
        let _ = me.display_preferences_task.set(AbortableTask::spawn(follow));
        me
    }

    fn wallet_actor(&self) -> WeakAddr<WalletActor> {
        self.wallet_manager.actor.downgrade()
    }
}

#[uniffi::export]
impl RustSendFlowManager {
    #[uniffi::method]
    pub fn listen_for_updates(&self, reconciler: Box<Reconciler>) {
        self.reconciler.listen_sink_async(reconciler);
    }

    // MARK: Validators
    #[uniffi::method(default(display_alert = false))]
    pub fn validate_address(self: &Arc<Self>, display_alert: bool) -> bool {
        self.validate_address_internal(display_alert)
    }

    #[uniffi::method(default(display_alert = false))]
    pub fn validate_amount(self: &Arc<Self>, display_alert: bool) -> bool {
        self.validate_amount_internal(display_alert.into())
    }

    /// Checks an amount Send opened with, such as one from a scanned payment request, and alerts
    /// on what is wrong with it
    ///
    /// The screen can open before the fee total is calculated, so while it is still loading the
    /// check waits for it and runs when it lands, instead of alerting that the fee is still loading
    #[uniffi::method]
    pub fn check_prefilled_amount(self: &Arc<Self>) -> bool {
        self.validate_amount_internal(AmountAlert::ShownOnceFeeLoads)
    }
}

impl RustSendFlowManager {
    pub(crate) fn validate_address_internal(self: &Arc<Self>, display_alert: bool) -> bool {
        if self.state.lock().address.is_none() {
            if display_alert {
                let error =
                    SendFlowError::InvalidAddress(self.state.lock().entering_address.clone());
                self.reconciler.send(Message::SetAlert(error.into()));
            }

            return false;
        }

        true
    }

    pub(crate) fn validate_amount_internal(self: &Arc<Self>, alert: AmountAlert) -> bool {
        let mut sender = self.reconciler.deferred_sender();
        self.validate_amount_with(alert, &mut sender)
    }

    fn validate_amount_with(
        self: &Arc<Self>,
        alert: AmountAlert,
        sender: &mut DeferredSender,
    ) -> bool {
        let Some(amount) = self.state.lock().amount_sats else {
            Self::report_amount_failure(alert, SendFlowError::InvalidNumber.into(), sender);
            return false;
        };

        if amount == 0 {
            Self::report_amount_failure(alert, SendFlowError::ZeroAmount.into(), sender);
            return false;
        }

        let (
            spendable_balance,
            unavailable_balance_alert,
            is_max_selected,
            total_fee_sats,
            fee_consumes_coin_control_balance,
        ) = {
            let state = self.state.lock();

            let spendable_balance =
                validation::spendable_balance_limit(state.unlocked_spendable_sats, &state.mode);

            let spendable_balance_for_validation =
                validation::spendable_balance_for_validation(spendable_balance);

            let total_fee_sats = state.balance_check_fee_sats();

            let fee_consumes_coin_control_balance = state.mode.is_coin_control()
                && spendable_balance_for_validation > 0
                && total_fee_sats.is_some_and(|fee| fee >= spendable_balance_for_validation);

            (
                spendable_balance_for_validation,
                validation::unavailable_spendable_balance_alert(
                    state.unlocked_spendable_sats,
                    state.lock_state_load_failed,
                    &state.mode,
                ),
                state.max_selected.is_some(),
                total_fee_sats,
                fee_consumes_coin_control_balance,
            )
        };

        match validation::spendable_balance_check(amount, total_fee_sats, spendable_balance) {
            validation::SpendableBalanceCheck::WithinBalance => true,
            validation::SpendableBalanceCheck::ExceedsBalance => {
                // fee-only coin-control failures are handled by finalization so users get the fee-specific alert
                if fee_consumes_coin_control_balance {
                    return true;
                }

                if let Some(unavailable_balance_alert) = unavailable_balance_alert {
                    Self::report_amount_failure(alert, unavailable_balance_alert, sender);
                    return false;
                }

                if is_max_selected {
                    let me = self.clone();
                    cove_tokio::task::spawn(
                        async move { me.refresh_max_send_report_error().await },
                    );
                    return false;
                }

                let error =
                    validation::spend_over_balance_error(amount, total_fee_sats, spendable_balance);
                Self::report_amount_failure(alert, error.into(), sender);

                false
            }

            validation::SpendableBalanceCheck::MissingFeeTotal => {
                self.schedule_fee_rate_update();

                // apply_fee_selection runs the check again once the total lands
                if alert == AmountAlert::ShownOnceFeeLoads {
                    self.state.lock().amount_check_awaiting_fee = Some(amount);
                    debug!("validate_amount waits for the fee total");
                    return false;
                }

                Self::report_amount_failure(alert, validation::missing_fee_total_alert(), sender);

                false
            }
        }
    }

    /// Runs an amount check that waited for the fee total, if the amount it checked is still the
    /// one entered; a different amount had its own check when it was entered
    fn run_amount_check_awaiting_fee(self: &Arc<Self>, sender: &mut DeferredSender) {
        let awaiting_amount_is_current = {
            let mut state = self.state.lock();
            let awaiting = state.amount_check_awaiting_fee.take();
            awaiting.is_some() && awaiting == state.amount_sats
        };

        if awaiting_amount_is_current {
            self.validate_amount_with(AmountAlert::ShownOnceFeeLoads, sender);
        }
    }

    fn report_amount_failure(
        alert: AmountAlert,
        failure: SendFlowAlertState,
        sender: &mut DeferredSender,
    ) {
        let msg = Message::SetAlert(failure);
        match alert {
            AmountAlert::Silent => debug!("validate_amount_failed: {msg:?}"),
            AmountAlert::Shown | AmountAlert::ShownOnceFeeLoads => sender.queue(msg),
        }
    }

    fn pending_send_warning(&self) -> Option<SendFlowAlertState> {
        let (
            amount_sats,
            fee_sats,
            small_amount_acknowledged,
            high_fee_acknowledged,
            very_high_fee_acknowledged,
        ) = {
            let state = self.state.lock();
            let amount_sats = state.amount_sats?;
            let fee_sats = state
                .fee_selection
                .as_ref()
                .and_then(|selection| selection.selected.total_fee)
                .map(|fee| fee.as_sats());

            (
                amount_sats,
                fee_sats,
                state.has_acknowledged_warning(SendFlowWarningKind::SmallAmount),
                state.has_acknowledged_warning(SendFlowWarningKind::HighFee),
                state.has_acknowledged_warning(SendFlowWarningKind::VeryHighFee),
            )
        };

        if amount_sats > 0 && amount_sats < LOW_SEND_WARNING_SATS && !small_amount_acknowledged {
            return Some(SendFlowAlertState::Warning {
                kind: SendFlowWarningKind::SmallAmount,
                title: "Small On-chain Payment".to_string(),
                message: "On-chain payments always pay a network fee, so they are usually best for larger amounts. If you are making lots of small payments, Lightning may be a better fit outside Cove because it is built for fast, low-fee microtransactions.".to_string(),
            });
        }

        let fee_sats = fee_sats?;
        if amount_sats == 0 {
            return None;
        }

        let fee_percentage = fee_sats as f64 / amount_sats as f64 * 100.0;
        let display_fee_percentage = format!("{fee_percentage:.0}");

        if fee_percentage >= VERY_HIGH_FEE_WARNING_PERCENT {
            if !very_high_fee_acknowledged {
                return Some(SendFlowAlertState::Warning {
                    kind: SendFlowWarningKind::VeryHighFee,
                    title: "Very High Network Fee".to_string(),
                    message: format!(
                        "The network fee is {display_fee_percentage}% of the amount you are sending. That is unusually high for an on-chain payment. Consider sending a larger amount, lowering the fee rate if timing allows, or using an external Lightning option for small payments."
                    ),
                });
            }

            return None;
        }

        if fee_percentage >= HIGH_FEE_WARNING_PERCENT && !high_fee_acknowledged {
            return Some(SendFlowAlertState::Warning {
                kind: SendFlowWarningKind::HighFee,
                title: "High Network Fee".to_string(),
                message: format!(
                    "The network fee is {display_fee_percentage}% of the amount you are sending. On-chain fees are per transaction, so they take a bigger bite out of small payments. Consider a larger amount or an external Lightning option."
                ),
            });
        }

        None
    }

    fn acknowledge_warning_and_finalize(self: &Arc<Self>, kind: SendFlowWarningKind) {
        if let Some(SendFlowAlertState::Warning { kind: pending_kind, .. }) =
            self.pending_send_warning()
            && pending_kind == kind
        {
            self.state.lock().acknowledge_warning(kind);
        }

        self.reconciler.send(Message::ClearAlert);
        self.finalize_and_go_to_next_screen();
    }
}

#[uniffi::export]
impl RustSendFlowManager {
    /// The bitcoin field's text cleaned up for `unit`, the unit the field shows, or nothing when
    /// it needs no change
    ///
    /// The platform's unit, not Rust's, decides, since a display preference change reaches Rust
    /// before the screen, and a keystroke such as a decimal point is only valid in the unit the
    /// user typed it in
    #[uniffi::method]
    fn sanitize_btc_entering_amount(
        self: &Arc<Self>,
        old_value: &str,
        new_value: &str,
        unit: BitcoinUnit,
    ) -> Option<String> {
        let on_change_handler = BtcOnChangeHandler::typed_in(&self.state.lock(), unit);
        let changeset = on_change_handler.on_change(old_value, new_value);
        let entering_amount_btc = changeset.entering_amount_btc?;

        if entering_amount_btc == new_value {
            return None;
        }

        Some(entering_amount_btc)
    }

    #[uniffi::method]
    fn sanitize_fiat_entering_amount(
        self: &Arc<Self>,
        old_value: &str,
        new_value: &str,
    ) -> Option<String> {
        let prices = self.app.prices()?;
        let selected_currency = self.state.lock().selected_fiat_currency;
        let max_selected = self.state.lock().max_selected.as_ref().map(|max| *max.amount);

        let handler = FiatOnChangeHandler::new(prices, selected_currency, max_selected);
        let changed = handler.on_change(old_value, new_value).ok()?.entering_fiat_amount?;

        if changed == new_value {
            return None;
        }

        Some(changed)
    }

    // MARK: Action handler
    /// action from the frontend to change the state of the view model
    #[uniffi::method]
    pub fn dispatch(self: Arc<Self>, action: Action) {
        // only the variant name: actions carry typed or scanned text, which can be a pasted seed
        trace!("dispatch: {}", <&'static str>::from(&action));

        // each new address starts a generation, which drops any picked wallet's address that
        // is still on its way
        let address_entry = self.address_entry.clone();
        let _address_turn = action.enters_address().then(|| {
            let turn = address_entry.lock();
            self.state.lock().address_generation += 1;
            turn
        });

        match action {
            Action::NotifyEnteringBtcAmountChanged { text, unit } => {
                self.handle_btc_field_changed(text, unit);
            }

            Action::NotifyEnteringFiatAmountChanged(text) => self.handle_fiat_field_changed(text),

            Action::NotifyEnteringAddressChanged(address) => {
                // a platform echoing back the text rust set, such as the bare address it shows for
                // a payment request, is not an edit, and re-parsing it would drop the request's
                // Payjoin endpoint
                if self.state.lock().entering_address != address {
                    self.handle_entering_address_changed(address);
                }
            }

            Action::ChangeSetAmountFocusField(set_amount_focus_field) => {
                self.state.lock().focus_field = set_amount_focus_field;
                self.reconciler.send(Message::UpdateFocusField(set_amount_focus_field));
            }

            Action::SelectFeeRate(fee_rate) => self.selected_fee_rate_changed(fee_rate),

            Action::SelectMaxSend => {
                let me = self;
                cove_tokio::task::spawn(async move { me.select_max_send_report_error().await });
            }

            Action::ClearSendAmount => self.clear_send_amount(),
            Action::ClearAddress => self.clear_address(),
            Action::RefreshWalletBalance => {
                let me = self;
                cove_tokio::task::spawn(async move {
                    me.get_wallet_balance().await;
                    me.get_or_update_fee_rate_options().await;
                    me.reconciler.send(Message::RefreshPresenters);
                });
            }

            Action::NotifyPricesChanged(prices) => self.handle_prices_changed(prices),

            Action::FinalizeAndGoToNextScreen => self.finalize_and_go_to_next_screen(),
            Action::AcknowledgeWarningAndFinalize(kind) => {
                self.acknowledge_warning_and_finalize(kind);
            }

            Action::SetPaymentRequest(request) => {
                self.handle_payment_request(&request, PaymentRequestOrigin::Opened);
            }

            Action::SetScannedPaymentRequest(request) => {
                self.handle_payment_request(&request, PaymentRequestOrigin::Scanned);
            }

            Action::NotifyFocusFieldChanged { old, new } => {
                self.handle_focus_field_changed(old, new);
            }

            Action::ChangeFeeRateOptions(fee_options) => {
                let selection = self.fee_selection_for_options(fee_options);
                let mut sender = self.reconciler.deferred_sender();
                self.apply_fee_selection(selection, &mut sender);
            }

            Action::ChangeEnteringAddress(string) => {
                self.reconciler.send(Message::UpdateEnteringAddress(string.clone()));
                self.handle_entering_address_changed(string);
            }

            Action::SelectTransferDestination(wallet_id) => {
                self.select_transfer_destination(wallet_id);
            }

            Action::DisableCoinControlMode => self.disable_coin_control_mode(),
            Action::SetCoinControlMode(utxos) => self.set_coin_control_mode(utxos),
            Action::NotifyCoinControlAmountChanged(amount) => {
                self.handle_coin_control_amount_changed(*amount);
            }
            Action::NotifyCoinControlEnteredAmountChanged { text, unit } => {
                self.handle_coin_control_entered_amount_changed(text, unit);
            }
        }
    }
}

// MARK: Private getters
impl RustSendFlowManager {
    pub fn send_amount(&self) -> Option<Amount> {
        let amount_sats = self.state.lock().amount_sats?;
        Some(Amount::from_sat(amount_sats))
    }

    pub fn max_send_minus_fees(&self) -> Option<Amount> {
        let max_send = match self.state.lock().mode {
            EnterMode::SetAmount => return None,
            EnterMode::CoinControl(ref mode) => mode.max_send(),
        };

        let total_fee_sats = self
            .selected_fee_rate()
            .as_ref()
            .and_then(|f| f.total_fee.map(|fee| fee.as_sats()))
            .unwrap_or(1000);

        let max_send_without_fees = max_send.as_sats().saturating_sub(total_fee_sats);
        Some(Amount::from_sat(max_send_without_fees))
    }

    pub fn max_send_minus_fees_and_small_utxo(&self) -> Option<Amount> {
        static SMALL_UTXO: u64 = 600;
        let max_send = self.max_send_minus_fees()?;

        let small_utxo_amount = Amount::from_sat(SMALL_UTXO);
        if max_send <= small_utxo_amount {
            return None;
        }

        let amount = max_send - small_utxo_amount;
        Some(amount)
    }
}

/// MARK: State mutating impl
impl RustSendFlowManager {}

/// MARK: helper method impls
impl RustSendFlowManager {
    fn send_alert(self: &Arc<Self>, alert: impl Into<SendFlowAlertState>) {
        self.reconciler.send(Message::SetAlert(alert.into()));
    }

    async fn send_alert_async(self: &Arc<Self>, alert: impl Into<SendFlowAlertState>) {
        self.reconciler.send_async(Message::SetAlert(alert.into())).await;
    }

    fn total_spent_btc_amount(self: &Arc<Self>) -> Option<Amount> {
        let send_amount = self.send_amount()?;
        let total_fee = self.selected_fee_rate()?.total_fee?;
        Some(send_amount + total_fee)
    }

    /// Background refresh tasks that run in parallel
    /// If no cached fees exist, fetches fees first and sets has_base_fees
    fn background_init_tasks(self: &Arc<Self>) {
        let me = self.clone();
        cove_tokio::task::spawn(async move {
            // run all refreshes concurrently
            // the fee update below records a first address failure when it blocks fees
            let _ = tokio::join!(
                me.get_first_address(),
                me.get_or_update_fee_rate_options(),
                me.get_wallet_balance(),
            );
        });

        let me = self.clone();
        cove_tokio::task::spawn(async move {
            let result = (|| crate::fee_client::get_and_update_fees()).retry(
                ExponentialBuilder::default()
                    .with_min_delay(std::time::Duration::from_millis(100))
                    .with_max_delay(std::time::Duration::from_secs(3))
                    .with_total_delay(Some(std::time::Duration::from_secs(18))),
            );

            if let Err(e) = result.await {
                return error!("failed to fetch fees: error={e:?}");
            }

            let Some(fee_response) = crate::fee_client::FEE_CLIENT.fees() else {
                return;
            };

            let Some(base_options) = remote_fee_rate_options(fee_response) else {
                return;
            };

            me.apply_fetched_fee_rates(base_options);
        });
    }

    async fn get_first_address(
        self: &Arc<Self>,
    ) -> Result<(), crate::manager::wallet_manager::WalletManagerError> {
        let first_address = self.wallet_manager.first_address().await?;
        let address = first_address.address.clone().into();
        self.state.lock().first_address = Some(Arc::new(address));

        Ok(())
    }

    /// Applies a change to the state and sends the reconcile messages it queues before the lock
    /// is released
    ///
    /// Each message is a delta the platform applies over the last one, so changes made on
    /// different threads, such as a display preference change and an amount edit, must reach it
    /// in the order they were made, or an older amount text overwrites a newer one. Sending
    /// never blocks, since a full channel queues in order, so it is safe under the lock
    fn update_state<R>(
        &self,
        change: impl FnOnce(&mut SendFlowManagerState, &mut DeferredSender) -> R,
    ) -> R {
        let mut state = self.state.lock();
        let mut sender = self.reconciler.deferred_sender();
        let result = change(&mut state, &mut sender);

        // the sender flushes on drop, which must happen while the state is still locked
        drop(sender);
        result
    }

    fn schedule_fee_rate_update(self: &Arc<Self>) {
        let me = self.clone();
        self.fee_check_task.replace(async move {
            me.get_or_update_fee_rate_options().await;
        });
    }

    async fn get_wallet_balance(self: &Arc<Self>) {
        let balance = match self.wallet_manager.balance().await {
            Ok(balance) => balance,
            Err(error) => {
                error!("failed to get wallet balance: {error}");
                return;
            }
        };
        let unlocked_spendable_sats =
            self.wallet_manager.unlocked_spendable_balance().await.map(|amount| amount.as_sats());
        if let Err(error) = &unlocked_spendable_sats {
            error!(
                error_id = LOCK_STATE_LOAD_FAILED_ERROR_ID,
                "failed to get unlocked spendable balance: {error}"
            );
        }

        let wallet_balance = Arc::new(balance);
        let mut state = self.state.lock();
        state.wallet_balance = Some(wallet_balance);
        match unlocked_spendable_sats {
            Ok(unlocked_spendable_sats) => {
                state.unlocked_spendable_sats = Some(unlocked_spendable_sats);
                state.lock_state_load_failed = false;
            }
            Err(_) => {
                state.unlocked_spendable_sats = None;
                state.lock_state_load_failed = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cove_types::{
        address::AddressWithNetwork,
        fees::{
            FeeRate, FeeRateOption, FeeRateOptionWithTotalFee, FeeRateOptions,
            FeeRateOptionsWithTotalFee, FeeSpeed,
        },
        unit::BitcoinUnit,
        utxo::{UtxoList, ffi_preview::preview_new_utxo_list},
    };

    use crate::{
        manager::{
            deferred_sender::SingleOrMany,
            wallet_manager::{RustWalletManager, test_support::funded_preview_wallet_manager},
        },
        wallet::Address,
    };

    use super::test_support::{drain_reconcile_messages, show_bitcoin_unit};

    fn manager_for_validation() -> Arc<super::RustSendFlowManager> {
        crate::test_support::ensure_tokio_runtime();

        // the wallet actor reads the global database on startup, so it must exist first
        crate::database::test_support::init_test_database();
        manager_with_wallet(RustWalletManager::preview_new_wallet())
    }

    /// Send flow over a wallet holding one confirmed output per amount, so PSBTs really build
    fn manager_for_spending(amounts_sats: &[u64]) -> Arc<super::RustSendFlowManager> {
        crate::test_support::ensure_tokio_runtime();
        crate::test_support::init_test_keychain();
        crate::database::test_support::init_test_database();
        manager_with_wallet(funded_preview_wallet_manager(amounts_sats))
    }

    fn manager_with_wallet(wallet_manager: RustWalletManager) -> Arc<super::RustSendFlowManager> {
        super::RustSendFlowManager::with_wallet(Arc::new(wallet_manager), Arc::default())
    }

    fn custom_fee_speed() -> FeeSpeed {
        FeeSpeed::Custom { duration_mins: 10 }
    }

    fn fee_rate_option_with_total_fee(
        fee_speed: FeeSpeed,
        total_fee_sats: u64,
    ) -> FeeRateOptionWithTotalFee {
        let fee_option = FeeRateOption::new(fee_speed, 1.0);
        FeeRateOptionWithTotalFee::new(fee_option, super::Amount::from_sat(total_fee_sats))
    }

    fn set_selected_fee_total(
        manager: &super::RustSendFlowManager,
        total_fee_sats: u64,
    ) -> Arc<FeeRateOptionWithTotalFee> {
        let selected =
            fee_rate_option_with_total_fee(FeeSpeed::Custom { duration_mins: 10 }, total_fee_sats);
        let options = FeeRateOptionsWithTotalFee {
            fast: fee_rate_option_with_total_fee(FeeSpeed::Fast, total_fee_sats),
            medium: fee_rate_option_with_total_fee(FeeSpeed::Medium, total_fee_sats),
            slow: fee_rate_option_with_total_fee(FeeSpeed::Slow, total_fee_sats),
            custom: Some(selected),
        };
        let selected = Arc::new(selected);

        manager.state.lock().fee_selection =
            Some(super::FeeSelection::new(Arc::new(options), selected.clone()));

        selected
    }

    fn set_selected_fee_without_total(manager: &super::RustSendFlowManager) {
        let base_options = FeeRateOptions::_ffi_preview_new();
        let fee_option = FeeRateOption::new(FeeSpeed::Custom { duration_mins: 10 }, 1.0);
        let selected = FeeRateOptionWithTotalFee::without_total(fee_option);
        let options = FeeRateOptionsWithTotalFee::without_totals(base_options);

        let mut state = manager.state.lock();
        state.fee_rate_options_base = Some(Arc::new(base_options));
        state.fee_selection = Some(super::FeeSelection::new(Arc::new(options), Arc::new(selected)));
    }

    fn set_valid_amount_and_address(manager: &super::RustSendFlowManager, amount_sats: u64) {
        let mut state = manager.state.lock();
        state.amount_sats = Some(amount_sats);
        state.unlocked_spendable_sats = Some(50_000);
        state.address = Some(Arc::new(Address::preview_new()));
    }

    #[test]
    fn unit_change_keeps_the_amount_and_fee_and_only_changes_their_display() {
        let manager = manager_for_validation();
        set_valid_amount_and_address(&manager, 150_000);
        set_selected_fee_total(&manager, 1_234);
        show_bitcoin_unit(&manager, BitcoinUnit::Sat);

        assert_eq!(manager.state.lock().amount_entry.btc_text, "150,000");
        assert_eq!(manager.send_amount_btc(), "150,000");
        assert_eq!(manager.total_fee_string().as_deref(), Some("1,234 sats"));

        show_bitcoin_unit(&manager, BitcoinUnit::Btc);

        assert_eq!(manager.amount_sats(), 150_000);
        assert_eq!(manager.state.lock().amount_entry.btc_text, "0.0015");
        assert_eq!(manager.send_amount_btc(), "0.0015");
        assert_eq!(manager.total_fee_string().as_deref(), Some("0.00001234 BTC"));

        show_bitcoin_unit(&manager, BitcoinUnit::Sat);

        assert_eq!(manager.amount_sats(), 150_000);
        assert_eq!(manager.state.lock().amount_entry.btc_text, "150,000");
        assert_eq!(manager.send_amount_btc(), "150,000");
        assert_eq!(manager.total_fee_string().as_deref(), Some("1,234 sats"));
    }

    fn set_coin_control_mode_with_total(manager: &super::RustSendFlowManager, total_sats: u64) {
        let mut utxos = preview_new_utxo_list(1, 0);
        utxos[0].amount = Arc::new(super::Amount::from_sat(total_sats));
        let utxo_list = Arc::new(UtxoList::from(utxos));

        show_bitcoin_unit(manager, BitcoinUnit::Sat);
        manager.state.lock().mode = super::EnterMode::coin_control_max(utxo_list);
    }

    fn set_coin_control_mode(manager: &super::RustSendFlowManager) {
        set_coin_control_mode_with_total(manager, 10_000);
    }

    fn next_reconcile_message(manager: &super::RustSendFlowManager) -> super::Message {
        let message = manager.reconciler.receiver().try_recv().expect("message is reconciled");
        let SingleOrMany::Single(message) = message else {
            panic!("expected a single reconcile message");
        };

        message
    }

    fn pending_warning_kind(
        manager: &super::RustSendFlowManager,
    ) -> Option<super::SendFlowWarningKind> {
        match manager.pending_send_warning()? {
            super::SendFlowAlertState::Warning { kind, .. } => Some(kind),
            _ => None,
        }
    }

    fn warning_message_kind(message: &super::Message) -> Option<super::SendFlowWarningKind> {
        match message {
            super::Message::SetAlert(super::SendFlowAlertState::Warning { kind, .. }) => {
                Some(*kind)
            }
            _ => None,
        }
    }

    #[test]
    fn validate_amount_allows_low_nonzero_amount() {
        let manager = manager_for_validation();
        {
            let mut state = manager.state.lock();
            state.amount_sats = Some(1_000);
            state.unlocked_spendable_sats = Some(50_000);
        }

        assert!(manager.validate_amount(false));
    }

    #[test]
    fn coin_control_amount_change_preserves_below_conservative_dust_amount() {
        let manager = manager_for_validation();
        set_coin_control_mode(&manager);

        assert!(manager.handle_coin_control_amount_changed(super::Amount::from_sat(300)).is_some());

        let state = manager.state.lock();
        assert_eq!(state.amount_sats, Some(300));
        assert!(
            matches!(&state.mode, super::EnterMode::CoinControl(mode) if !mode.is_max_selected)
        );
    }

    #[test]
    fn focused_coin_control_entry_preserves_below_conservative_dust_amount() {
        let manager = manager_for_validation();
        set_coin_control_mode(&manager);

        assert!(
            manager
                .handle_coin_control_entered_amount_changed("300".to_string(), BitcoinUnit::Sat)
                .is_some()
        );

        let state = manager.state.lock();
        assert_eq!(state.amount_sats, Some(300));
        assert!(
            matches!(&state.mode, super::EnterMode::CoinControl(mode) if !mode.is_max_selected)
        );
    }

    #[test]
    fn coin_control_amount_change_accepts_typed_amount_in_btc_mode() {
        let manager = manager_for_validation();
        set_coin_control_mode_with_total(&manager, 435_558);
        show_bitcoin_unit(&manager, BitcoinUnit::Btc);

        let amount = super::Amount::from_sat(117_716);
        assert!(manager.handle_coin_control_amount_changed(amount).is_some());

        let state = manager.state.lock();
        assert_eq!(state.amount_sats, Some(117_716));
        assert!(
            matches!(&state.mode, super::EnterMode::CoinControl(mode) if !mode.is_max_selected)
        );
    }

    #[test]
    fn coin_control_amount_change_preserves_soft_maximum() {
        let manager = manager_for_validation();
        set_coin_control_mode(&manager);
        let soft_maximum =
            manager.max_send_minus_fees_and_small_utxo().expect("soft maximum is available");

        assert_eq!(soft_maximum.as_sats(), 8_400);
        assert!(manager.handle_coin_control_amount_changed(soft_maximum).is_some());

        let state = manager.state.lock();
        assert_eq!(state.amount_sats, Some(8_400));
        assert!(
            matches!(&state.mode, super::EnterMode::CoinControl(mode) if !mode.is_max_selected)
        );
    }

    #[test]
    fn coin_control_amount_change_snaps_above_soft_maximum() {
        let manager = manager_for_validation();
        set_coin_control_mode(&manager);
        let amount =
            manager.max_send_minus_fees_and_small_utxo().expect("soft maximum is available")
                + super::Amount::ONE_SAT;

        assert!(manager.handle_coin_control_amount_changed(amount).is_some());

        let state = manager.state.lock();
        assert_eq!(state.amount_sats, Some(9_000));
        assert!(matches!(&state.mode, super::EnterMode::CoinControl(mode) if mode.is_max_selected));
    }

    #[test]
    fn coin_control_entered_btc_text_parses_exactly_to_sats() {
        let manager = manager_for_validation();
        set_coin_control_mode_with_total(&manager, 435_558);
        show_bitcoin_unit(&manager, BitcoinUnit::Btc);

        assert!(
            manager
                .handle_coin_control_entered_amount_changed(
                    "0.00117716".to_string(),
                    BitcoinUnit::Btc
                )
                .is_some()
        );

        let state = manager.state.lock();
        assert_eq!(state.amount_sats, Some(117_716));
    }

    /// A display preference change can land between a keystroke in the custom amount sheet and
    /// Rust handling it, so the text is parsed in the unit the sheet showed, not the new one, and
    /// sats text keeps its thousands separators
    #[test]
    fn coin_control_entered_sats_text_is_parsed_in_the_unit_it_was_typed_in() {
        let manager = manager_for_validation();
        set_coin_control_mode_with_total(&manager, 435_558);
        show_bitcoin_unit(&manager, BitcoinUnit::Btc);

        assert!(
            manager
                .handle_coin_control_entered_amount_changed("117,716".to_string(), BitcoinUnit::Sat)
                .is_some()
        );

        assert_eq!(manager.state.lock().amount_sats, Some(117_716));
    }

    /// Continue from a coin list sorted another way hands over the same coins in a new order,
    /// which keeps the amount typed for them instead of starting over at Max
    #[tokio::test(flavor = "current_thread")]
    async fn the_same_coins_in_another_order_keep_the_custom_amount() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let manager = manager_for_validation();
        show_bitcoin_unit(&manager, BitcoinUnit::Sat);

        let mut utxos = preview_new_utxo_list(2, 0);
        utxos[0].amount = Arc::new(super::Amount::from_sat(300_000));
        utxos[1].amount = Arc::new(super::Amount::from_sat(200_000));
        manager.set_coin_control_mode(utxos.clone());
        assert!(
            manager.handle_coin_control_amount_changed(super::Amount::from_sat(100_000)).is_some()
        );
        assert_eq!(manager.state.lock().amount_sats, Some(100_000));

        utxos.reverse();
        manager.set_coin_control_mode(utxos.clone());
        assert_eq!(manager.state.lock().amount_sats, Some(100_000));
        let super::EnterMode::CoinControl(mode) = manager.state.lock().mode.clone() else {
            panic!("the send stays in coin control");
        };
        assert!(!mode.is_max_selected);

        // other coins start over at their Max
        manager.set_coin_control_mode(utxos[..1].to_vec());
        assert_ne!(manager.state.lock().amount_sats, Some(100_000));
    }

    #[test]
    fn coin_control_entered_btc_text_rejects_over_precision() {
        let manager = manager_for_validation();
        set_coin_control_mode_with_total(&manager, 435_558);
        show_bitcoin_unit(&manager, BitcoinUnit::Btc);
        assert!(
            manager.handle_coin_control_amount_changed(super::Amount::from_sat(100_000)).is_some()
        );

        assert!(
            manager
                .handle_coin_control_entered_amount_changed(
                    "0.001177161".to_string(),
                    BitcoinUnit::Btc
                )
                .is_none()
        );

        let state = manager.state.lock();
        assert_eq!(state.amount_sats, Some(100_000));
    }

    #[test]
    fn coin_control_amount_change_preserves_amount_when_snap_threshold_unavailable() {
        let manager = manager_for_validation();
        set_coin_control_mode_with_total(&manager, 1_500);

        assert!(manager.handle_coin_control_amount_changed(super::Amount::from_sat(300)).is_some());

        let state = manager.state.lock();
        assert_eq!(state.amount_sats, Some(300));
        assert!(
            matches!(&state.mode, super::EnterMode::CoinControl(mode) if !mode.is_max_selected)
        );
    }

    #[test]
    fn coin_control_amount_change_selects_exact_fallback_maximum() {
        for max_send_sats in [1, 500, 600] {
            let manager = manager_for_validation();
            set_coin_control_mode_with_total(&manager, max_send_sats + 100);
            set_selected_fee_total(&manager, 100);

            assert!(manager.max_send_minus_fees_and_small_utxo().is_none());
            assert!(
                manager
                    .handle_coin_control_amount_changed(super::Amount::from_sat(max_send_sats))
                    .is_some()
            );

            let state = manager.state.lock();
            assert_eq!(state.amount_sats, Some(max_send_sats));
            assert!(
                matches!(&state.mode, super::EnterMode::CoinControl(mode) if mode.is_max_selected)
            );
        }
    }

    #[test]
    fn coin_control_exact_fallback_maximum_follows_fee_change() {
        let manager = manager_for_validation();
        set_coin_control_mode_with_total(&manager, 700);
        set_selected_fee_total(&manager, 100);

        assert!(manager.handle_coin_control_amount_changed(super::Amount::from_sat(600)).is_some());

        let selected = fee_rate_option_with_total_fee(FeeSpeed::Custom { duration_mins: 20 }, 200);
        manager.selected_fee_rate_changed(Arc::new(selected));

        let state = manager.state.lock();
        assert_eq!(state.amount_sats, Some(500));
        assert!(matches!(&state.mode, super::EnterMode::CoinControl(mode) if mode.is_max_selected));
    }

    #[test]
    fn coin_control_amount_change_preserves_amount_when_fallback_max_is_zero() {
        let manager = manager_for_validation();
        set_coin_control_mode_with_total(&manager, 900);

        assert!(manager.handle_coin_control_amount_changed(super::Amount::from_sat(600)).is_some());

        let state = manager.state.lock();
        assert_eq!(state.amount_sats, Some(600));
        assert!(
            matches!(&state.mode, super::EnterMode::CoinControl(mode) if !mode.is_max_selected)
        );
    }

    #[test]
    fn coin_control_amount_change_caps_to_selected_total_when_fee_max_unavailable() {
        let manager = manager_for_validation();
        set_coin_control_mode_with_total(&manager, 900);

        assert!(
            manager.handle_coin_control_amount_changed(super::Amount::from_sat(1_546)).is_some()
        );

        let state = manager.state.lock();
        assert_eq!(state.amount_sats, Some(900));
        assert!(
            matches!(&state.mode, super::EnterMode::CoinControl(mode) if !mode.is_max_selected)
        );
    }

    #[test]
    fn coin_control_fee_update_caps_preserved_amount_to_real_max() {
        let manager = manager_for_validation();
        set_coin_control_mode_with_total(&manager, 900);
        set_selected_fee_without_total(&manager);

        assert!(manager.handle_coin_control_amount_changed(super::Amount::from_sat(850)).is_some());

        let selected = fee_rate_option_with_total_fee(FeeSpeed::Custom { duration_mins: 20 }, 100);
        manager.selected_fee_rate_changed(Arc::new(selected));

        let state = manager.state.lock();
        assert_eq!(state.amount_sats, Some(800));
        assert!(matches!(&state.mode, super::EnterMode::CoinControl(mode) if mode.is_max_selected));
    }

    #[test]
    fn coin_control_fee_update_preserves_amount_when_real_max_is_zero() {
        let manager = manager_for_validation();
        set_coin_control_mode_with_total(&manager, 900);
        set_selected_fee_without_total(&manager);
        {
            let mut state = manager.state.lock();
            state.address = Some(Arc::new(Address::preview_new()));
            state.unlocked_spendable_sats = Some(50_000);
        }

        assert!(manager.handle_coin_control_amount_changed(super::Amount::from_sat(850)).is_some());

        let selected =
            fee_rate_option_with_total_fee(FeeSpeed::Custom { duration_mins: 20 }, 1_000);
        manager.selected_fee_rate_changed(Arc::new(selected));

        {
            let state = manager.state.lock();
            assert_eq!(state.amount_sats, Some(850));
            assert!(
                matches!(&state.mode, super::EnterMode::CoinControl(mode) if !mode.is_max_selected)
            );
        }

        drain_reconcile_messages(&manager);

        manager.finalize_and_go_to_next_screen();

        assert!(matches!(
            next_reconcile_message(&manager),
            super::Message::SetAlert(super::SendFlowAlertState::General { title, .. })
                if title == "Fee Too High!"
        ));
    }

    #[test]
    fn coin_control_fee_update_blocks_when_fee_equals_selected_total() {
        let manager = manager_for_validation();
        set_coin_control_mode_with_total(&manager, 900);
        set_selected_fee_without_total(&manager);
        {
            let mut state = manager.state.lock();
            state.address = Some(Arc::new(Address::preview_new()));
            state.unlocked_spendable_sats = Some(50_000);
        }

        assert!(manager.handle_coin_control_amount_changed(super::Amount::from_sat(900)).is_some());

        let selected = fee_rate_option_with_total_fee(FeeSpeed::Custom { duration_mins: 20 }, 900);
        manager.selected_fee_rate_changed(Arc::new(selected));
        drain_reconcile_messages(&manager);

        manager.finalize_and_go_to_next_screen();

        assert!(matches!(
            next_reconcile_message(&manager),
            super::Message::SetAlert(super::SendFlowAlertState::General { title, .. })
                if title == "Fee Too High!"
        ));
    }

    #[test]
    fn coin_control_amount_change_snaps_to_max_when_fee_adjusted_max_exceeded() {
        let manager = manager_for_validation();
        set_coin_control_mode_with_total(&manager, 1_500);

        assert!(manager.handle_coin_control_amount_changed(super::Amount::from_sat(600)).is_some());

        let state = manager.state.lock();
        assert_eq!(state.amount_sats, Some(500));
        assert!(matches!(&state.mode, super::EnterMode::CoinControl(mode) if mode.is_max_selected));
    }

    #[test]
    fn coin_control_max_snap_blocks_when_fee_exceeds_recipient_amount() {
        let manager = manager_for_validation();
        set_coin_control_mode_with_total(&manager, 1_500);
        set_selected_fee_total(&manager, 1_000);
        {
            let mut state = manager.state.lock();
            state.address = Some(Arc::new(Address::preview_new()));
            state.unlocked_spendable_sats = Some(50_000);
        }

        assert!(manager.handle_coin_control_amount_changed(super::Amount::from_sat(600)).is_some());
        drain_reconcile_messages(&manager);

        manager.finalize_and_go_to_next_screen();

        assert!(matches!(
            next_reconcile_message(&manager),
            super::Message::SetAlert(super::SendFlowAlertState::General { title, .. })
                if title == "Fee Too High!"
        ));
    }

    #[test]
    fn pending_warning_returns_small_amount_before_high_fee() {
        let manager = manager_for_validation();
        set_valid_amount_and_address(&manager, 1_000);
        set_selected_fee_total(&manager, 60);

        assert_eq!(pending_warning_kind(&manager), Some(super::SendFlowWarningKind::SmallAmount));
    }

    #[test]
    fn pending_warning_returns_very_high_fee_for_20_percent_or_more() {
        let manager = manager_for_validation();
        set_valid_amount_and_address(&manager, 10_000);
        set_selected_fee_total(&manager, 2_000);

        assert_eq!(pending_warning_kind(&manager), Some(super::SendFlowWarningKind::VeryHighFee));
    }

    #[test]
    fn pending_warning_returns_high_fee_for_5_to_20_percent() {
        let manager = manager_for_validation();
        set_valid_amount_and_address(&manager, 10_000);
        set_selected_fee_total(&manager, 500);

        assert_eq!(pending_warning_kind(&manager), Some(super::SendFlowWarningKind::HighFee));
    }

    #[test]
    fn acknowledging_very_high_fee_does_not_reveal_high_fee_for_same_fee() {
        let manager = manager_for_validation();
        set_valid_amount_and_address(&manager, 10_000);
        set_selected_fee_total(&manager, 2_000);

        assert_eq!(pending_warning_kind(&manager), Some(super::SendFlowWarningKind::VeryHighFee));

        manager.state.lock().acknowledge_warning(super::SendFlowWarningKind::VeryHighFee);

        assert_eq!(pending_warning_kind(&manager), None);
    }

    #[test]
    fn acknowledging_small_amount_through_finalize_reveals_high_fee() {
        let manager = manager_for_validation();
        set_valid_amount_and_address(&manager, 1_000);
        set_selected_fee_total(&manager, 60);

        manager.finalize_and_go_to_next_screen();

        let message = next_reconcile_message(&manager);
        assert_eq!(warning_message_kind(&message), Some(super::SendFlowWarningKind::SmallAmount));

        manager.clone().dispatch(super::Action::AcknowledgeWarningAndFinalize(
            super::SendFlowWarningKind::SmallAmount,
        ));

        let messages = drain_reconcile_messages(&manager);
        assert!(messages.contains(&super::Message::ClearAlert));
        assert!(
            messages.iter().any(|message| warning_message_kind(message)
                == Some(super::SendFlowWarningKind::HighFee))
        );
    }

    #[test]
    fn acknowledging_final_warning_through_finalize_proceeds_past_warning_gate() {
        let manager = manager_for_validation();
        set_valid_amount_and_address(&manager, 1_000);
        set_selected_fee_total(&manager, 60);

        manager.finalize_and_go_to_next_screen();
        assert_eq!(
            warning_message_kind(&next_reconcile_message(&manager)),
            Some(super::SendFlowWarningKind::SmallAmount)
        );

        manager.clone().dispatch(super::Action::AcknowledgeWarningAndFinalize(
            super::SendFlowWarningKind::SmallAmount,
        ));
        let messages = drain_reconcile_messages(&manager);
        assert!(
            messages.iter().any(|message| warning_message_kind(message)
                == Some(super::SendFlowWarningKind::HighFee))
        );

        manager.clone().dispatch(super::Action::AcknowledgeWarningAndFinalize(
            super::SendFlowWarningKind::HighFee,
        ));

        let messages = drain_reconcile_messages(&manager);
        let focus_update_index = messages
            .iter()
            .position(|message| matches!(message, super::Message::UpdateFocusField(None)));
        let alert_index =
            messages.iter().position(|message| matches!(message, super::Message::SetAlert(_)));

        assert!(messages.contains(&super::Message::ClearAlert));
        assert!(focus_update_index.is_some());
        assert!(alert_index.is_none_or(|alert_index| {
            focus_update_index.is_some_and(|focus_update_index| focus_update_index < alert_index)
        }));
    }

    #[test]
    fn acknowledged_small_amount_rearms_when_amount_changes_through_dispatch() {
        let manager = manager_for_validation();
        set_valid_amount_and_address(&manager, 1_000);
        set_selected_fee_total(&manager, 60);

        manager.finalize_and_go_to_next_screen();
        assert_eq!(
            warning_message_kind(&next_reconcile_message(&manager)),
            Some(super::SendFlowWarningKind::SmallAmount)
        );

        manager.clone().dispatch(super::Action::AcknowledgeWarningAndFinalize(
            super::SendFlowWarningKind::SmallAmount,
        ));
        assert!(drain_reconcile_messages(&manager).iter().any(|message| warning_message_kind(
            message
        ) == Some(
            super::SendFlowWarningKind::HighFee
        )));

        manager.handle_amount_changed(super::Amount::from_sat(2_000));

        assert_eq!(pending_warning_kind(&manager), Some(super::SendFlowWarningKind::SmallAmount));
    }

    #[test]
    fn stale_warning_acknowledgement_does_not_record() {
        let manager = manager_for_validation();
        set_valid_amount_and_address(&manager, 1_000);
        set_selected_fee_total(&manager, 60);

        manager.acknowledge_warning_and_finalize(super::SendFlowWarningKind::HighFee);

        let state = manager.state.lock();
        assert!(!state.has_acknowledged_warning(super::SendFlowWarningKind::SmallAmount));
        assert!(!state.has_acknowledged_warning(super::SendFlowWarningKind::HighFee));
    }

    #[test]
    fn warning_acknowledgements_reset_on_amount_change() {
        let manager = manager_for_validation();
        manager.state.lock().acknowledge_warning(super::SendFlowWarningKind::SmallAmount);

        manager.handle_amount_changed(super::Amount::from_sat(1_000));

        assert!(
            !manager.state.lock().has_acknowledged_warning(super::SendFlowWarningKind::SmallAmount)
        );
    }

    #[test]
    fn warning_acknowledgements_reset_on_address_change() {
        let manager = manager_for_validation();
        manager.state.lock().acknowledge_warning(super::SendFlowWarningKind::SmallAmount);

        let request = AddressWithNetwork::try_new(&Address::preview_new().to_string())
            .expect("the preview address parses");
        manager.clone().dispatch(super::Action::SetPaymentRequest(Arc::new(request)));

        assert!(
            !manager.state.lock().has_acknowledged_warning(super::SendFlowWarningKind::SmallAmount)
        );
    }

    #[test]
    fn warning_acknowledgements_reset_on_fee_change() {
        let manager = manager_for_validation();
        set_selected_fee_total(&manager, 500);
        manager.state.lock().acknowledge_warning(super::SendFlowWarningKind::HighFee);

        let selected = fee_rate_option_with_total_fee(FeeSpeed::Custom { duration_mins: 20 }, 750);
        manager.selected_fee_rate_changed(Arc::new(selected));

        assert!(
            !manager.state.lock().has_acknowledged_warning(super::SendFlowWarningKind::HighFee)
        );
    }

    #[test]
    fn fee_greater_than_amount_hard_blocks_before_warnings() {
        let manager = manager_for_validation();
        set_valid_amount_and_address(&manager, 1_000);
        set_selected_fee_total(&manager, 1_001);

        manager.finalize_and_go_to_next_screen();

        assert!(matches!(
            next_reconcile_message(&manager),
            super::Message::SetAlert(super::SendFlowAlertState::General { title, .. })
                if title == "Fee Too High!"
        ));
    }

    #[test]
    fn finalize_blocks_when_selected_fee_total_is_missing() {
        let manager = manager_for_validation();
        set_valid_amount_and_address(&manager, 1_000);
        set_selected_fee_without_total(&manager);

        manager.finalize_and_go_to_next_screen();

        assert!(matches!(
            next_reconcile_message(&manager),
            super::Message::SetAlert(super::SendFlowAlertState::General { title, .. })
                if title == "Fee Estimate Still Loading"
        ));
    }

    #[test]
    fn finalize_reports_missing_fee_before_dust_when_fee_total_is_unavailable() {
        let manager = manager_for_validation();
        set_valid_amount_and_address(&manager, 1);
        set_selected_fee_without_total(&manager);

        manager.finalize_and_go_to_next_screen();

        assert!(matches!(
            next_reconcile_message(&manager),
            super::Message::SetAlert(super::SendFlowAlertState::General { title, .. })
                if title == "Fee Estimate Still Loading"
        ));
    }

    #[test]
    fn validate_amount_blocks_send_when_lock_state_load_failed() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let manager = manager_for_validation();
        {
            let mut state = manager.state.lock();
            state.amount_sats = Some(50_000);
            state.unlocked_spendable_sats = None;
            state.lock_state_load_failed = true;
        }

        assert!(!manager.validate_amount(true));

        let super::Message::SetAlert(alert) = next_reconcile_message(&manager) else {
            panic!("expected a single lock-state load failure alert");
        };

        assert!(matches!(
            alert,
            super::SendFlowAlertState::General { title, .. } if title.contains("Locked")
        ));
    }

    #[test]
    fn validate_amount_blocks_send_when_amount_plus_fee_exceeds_balance() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let manager = manager_for_validation();
        {
            let mut state = manager.state.lock();
            state.amount_sats = Some(5_000);
            state.unlocked_spendable_sats = Some(5_001);
        }
        set_selected_fee_total(&manager, 156);

        assert!(!manager.validate_amount(true));

        let super::Message::SetAlert(alert) = next_reconcile_message(&manager) else {
            panic!("expected a single insufficient funds alert");
        };

        assert_eq!(
            alert,
            super::SendFlowAlertState::Error(super::SendFlowError::SpendExceedsBalance {
                shortfall_sats: 155
            })
        );
    }

    #[test]
    fn validate_amount_reports_only_the_amount_excess_while_the_fee_is_unknown() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let manager = manager_for_validation();
        {
            let mut state = manager.state.lock();
            state.amount_sats = Some(10_100);
            state.unlocked_spendable_sats = Some(10_000);
        }
        set_selected_fee_without_total(&manager);

        assert!(!manager.validate_amount(true));

        let super::Message::SetAlert(alert) = next_reconcile_message(&manager) else {
            panic!("expected a single insufficient funds alert");
        };

        // a 100-sat shortfall "including the fee" would undercount once the fee is known
        assert_eq!(
            alert,
            super::SendFlowAlertState::Error(super::SendFlowError::AmountExceedsBalance {
                excess_sats: 100
            })
        );
    }

    #[test]
    fn validate_amount_blocks_send_when_selected_fee_total_is_missing() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let manager = manager_for_validation();
        {
            let mut state = manager.state.lock();
            state.amount_sats = Some(5_000);
            state.unlocked_spendable_sats = Some(5_001);
            state.address = Some(Arc::new(Address::preview_new()));
        }
        set_selected_fee_without_total(&manager);

        assert!(!manager.validate_amount(true));

        let super::Message::SetAlert(alert) = next_reconcile_message(&manager) else {
            panic!("expected a single missing fee alert");
        };

        assert!(matches!(
            alert,
            super::SendFlowAlertState::General { title, .. }
                if title == "Fee Estimate Still Loading"
        ));
    }

    /// Lands a fee selection with a total the way a fee refresh does, returning the alerts it sent
    fn land_fee_total(
        manager: &Arc<super::RustSendFlowManager>,
        total_fee_sats: u64,
    ) -> Vec<super::SendFlowAlertState> {
        let selected = fee_rate_option_with_total_fee(custom_fee_speed(), total_fee_sats);
        let options = FeeRateOptionsWithTotalFee {
            fast: fee_rate_option_with_total_fee(FeeSpeed::Fast, total_fee_sats),
            medium: fee_rate_option_with_total_fee(FeeSpeed::Medium, total_fee_sats),
            slow: fee_rate_option_with_total_fee(FeeSpeed::Slow, total_fee_sats),
            custom: Some(selected),
        };
        let selection = super::FeeSelection::new(Arc::new(options), Arc::new(selected));

        {
            let mut sender = manager.reconciler.deferred_sender();
            manager.apply_fee_selection(selection, &mut sender);
        }

        alerts(manager)
    }

    fn alerts(manager: &super::RustSendFlowManager) -> Vec<super::SendFlowAlertState> {
        drain_reconcile_messages(manager)
            .into_iter()
            .filter_map(|message| match message {
                super::Message::SetAlert(alert) => Some(alert),
                _ => None,
            })
            .collect()
    }

    fn prefilled_amount_awaiting_fee(amount_sats: u64) -> Arc<super::RustSendFlowManager> {
        let manager = manager_for_validation();
        set_valid_amount_and_address(&manager, amount_sats);
        set_selected_fee_without_total(&manager);
        manager
    }

    #[test]
    fn prefilled_amount_check_does_not_alert_while_the_fee_total_loads() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let manager = prefilled_amount_awaiting_fee(5_000);

        assert!(!manager.check_prefilled_amount());
        assert_eq!(alerts(&manager), vec![]);

        // a fee that fits leaves nothing to alert once it lands
        assert_eq!(land_fee_total(&manager, 156), vec![]);
        assert!(manager.validate_amount(false));
    }

    #[test]
    fn prefilled_amount_check_alerts_once_the_fee_total_shows_the_spend_is_over_balance() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let manager = prefilled_amount_awaiting_fee(49_900);

        assert!(!manager.check_prefilled_amount());
        assert_eq!(alerts(&manager), vec![]);

        // 49,900 sats plus a 156 sat fee is 56 sats over the 50,000 spendable
        let expected =
            super::SendFlowAlertState::Error(super::SendFlowError::SpendExceedsBalance {
                shortfall_sats: 56,
            });
        assert_eq!(land_fee_total(&manager, 156), vec![expected]);

        // the held check runs once, so a later fee refresh doesn't alert again
        assert_eq!(land_fee_total(&manager, 156), vec![]);
    }

    #[test]
    fn prefilled_amount_check_is_dropped_when_the_amount_changes_before_the_fee_lands() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let manager = prefilled_amount_awaiting_fee(5_000);

        assert!(!manager.check_prefilled_amount());
        manager.state.lock().amount_sats = Some(49_900);

        assert_eq!(land_fee_total(&manager, 156), vec![]);
    }

    #[test]
    fn prefilled_amount_check_still_alerts_an_amount_over_balance_before_the_fee_loads() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let manager = prefilled_amount_awaiting_fee(50_100);

        assert!(!manager.check_prefilled_amount());
        assert_eq!(
            alerts(&manager),
            vec![super::SendFlowAlertState::Error(super::SendFlowError::AmountExceedsBalance {
                excess_sats: 100
            })]
        );
    }

    /// A send flow with 50,000 sats spendable and a fee rate chosen but no fee total yet, paying
    /// a BIP 21 request for `amount_sats` that `action` delivers
    fn request_paid_before_the_fee_total_loads(
        amount_sats: u64,
        action: fn(Arc<AddressWithNetwork>) -> super::Action,
    ) -> Arc<super::RustSendFlowManager> {
        let manager = manager_for_validation();
        manager.state.lock().unlocked_spendable_sats = Some(50_000);
        set_selected_fee_without_total(&manager);
        drain_reconcile_messages(&manager);

        let btc = super::Amount::from_sat(amount_sats).as_btc();
        let uri = format!("bitcoin:{}?amount={btc}", Address::preview_new());
        let request = AddressWithNetwork::try_new(&uri).expect("the BIP 21 request parses");
        manager.clone().dispatch(action(Arc::new(request)));
        manager
    }

    #[test]
    fn scanned_request_alerts_once_the_fee_total_shows_the_spend_is_over_balance() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let manager = request_paid_before_the_fee_total_loads(
            49_900,
            super::Action::SetScannedPaymentRequest,
        );

        assert_eq!(manager.amount_sats(), 49_900);
        assert_eq!(alerts(&manager), vec![]);

        // 49,900 sats fits the 50,000 spendable alone, but not with a 156 sat fee
        let expected =
            super::SendFlowAlertState::Error(super::SendFlowError::SpendExceedsBalance {
                shortfall_sats: 56,
            });
        assert_eq!(land_fee_total(&manager, 156), vec![expected]);
    }

    #[test]
    fn opened_request_leaves_its_amount_check_to_the_screen() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let manager =
            request_paid_before_the_fee_total_loads(49_900, super::Action::SetPaymentRequest);

        assert_eq!(manager.amount_sats(), 49_900);
        assert_eq!(alerts(&manager), vec![]);
        assert_eq!(land_fee_total(&manager, 156), vec![]);
    }

    #[test]
    fn prefilled_coin_control_max_check_uses_the_max_the_landed_fee_leaves() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let manager = prefilled_amount_awaiting_fee(9_900);
        set_coin_control_mode_with_total(&manager, 10_000);

        assert!(!manager.check_prefilled_amount());
        assert_eq!(alerts(&manager), vec![]);

        // a 156 sat fee lowers Max from 9,900 to 9,844 sats, which fits the 10,000 selected
        assert_eq!(land_fee_total(&manager, 156), vec![]);
        assert_eq!(manager.amount_sats(), 9_844);
    }

    #[test]
    fn validate_amount_blocks_coin_control_send_when_amount_plus_fee_exceeds_selected_total() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let manager = manager_for_validation();
        set_coin_control_mode_with_total(&manager, 10_000);
        {
            let mut state = manager.state.lock();
            state.amount_sats = Some(9_900);
            state.unlocked_spendable_sats = Some(50_000);
        }
        set_selected_fee_total(&manager, 156);

        assert!(!manager.validate_amount(true));

        let super::Message::SetAlert(alert) = next_reconcile_message(&manager) else {
            panic!("expected a single insufficient funds alert");
        };

        assert_eq!(
            alert,
            super::SendFlowAlertState::Error(super::SendFlowError::SpendExceedsBalance {
                shortfall_sats: 56
            })
        );
    }

    #[test]
    fn validate_amount_allows_total_equal_to_spendable_balance() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let manager = manager_for_validation();
        {
            let mut state = manager.state.lock();
            state.amount_sats = Some(5_000);
            state.unlocked_spendable_sats = Some(5_156);
        }
        set_selected_fee_total(&manager, 156);

        assert!(manager.validate_amount(true));
        assert!(manager.reconciler.receiver().try_recv().is_err());
    }

    #[test]
    fn amount_exceeds_balance_includes_selected_fee_total() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let manager = manager_for_validation();
        {
            let mut state = manager.state.lock();
            state.amount_sats = Some(5_000);
            state.unlocked_spendable_sats = Some(5_001);
        }
        set_selected_fee_total(&manager, 156);

        assert!(manager.amount_exceeds_balance());
    }

    #[test]
    fn amount_exceeds_balance_uses_coin_control_selected_total() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let manager = manager_for_validation();
        set_coin_control_mode_with_total(&manager, 10_000);
        {
            let mut state = manager.state.lock();
            state.amount_sats = Some(9_900);
            state.unlocked_spendable_sats = Some(50_000);
        }
        set_selected_fee_total(&manager, 156);

        assert!(manager.amount_exceeds_balance());
    }

    #[test]
    fn amount_exceeds_balance_treats_missing_fee_as_exceeding_at_spendable_limit() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let manager = manager_for_validation();
        {
            let mut state = manager.state.lock();
            state.amount_sats = Some(5_000);
            state.unlocked_spendable_sats = Some(5_000);
        }
        set_selected_fee_without_total(&manager);

        assert!(manager.amount_exceeds_balance());
    }

    // regression for #911: a typed custom rate below the relay floor must never reach a PSBT
    #[tokio::test(flavor = "current_thread")]
    async fn custom_fee_option_rejects_rates_below_minimum_relay_floor() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let manager = manager_for_spending(&[100_000]);
        set_valid_amount_and_address(&manager, 10_000);

        let floor = manager
            .get_custom_fee_option(Arc::new(FeeRate::from_sat_per_vb(1.0)), custom_fee_speed())
            .await
            .expect("a rate at the floor builds a transaction");

        let floor_fee = floor.total_fee().map(|fee| fee.as_sats());
        assert!(floor_fee.is_some_and(|fee| fee > 0), "a funded wallet pays a fee at the floor");

        for sat_per_vb in [0.0, -1.0, f32::NAN, 0.5] {
            let result = manager
                .get_custom_fee_option(
                    Arc::new(FeeRate::from_sat_per_vb(sat_per_vb)),
                    custom_fee_speed(),
                )
                .await;

            match result {
                Ok(option) => panic!(
                    "custom rate {sat_per_vb} sat/vB was accepted with a {:?} sat fee",
                    option.total_fee().map(|fee| fee.as_sats())
                ),
                Err(error) => assert!(
                    error.to_string().contains("fee rate"),
                    "custom rate {sat_per_vb} sat/vB failed for an unrelated reason: {error}"
                ),
            }
        }
    }

    #[test]
    fn finalize_rejects_a_selected_rate_below_the_minimum_even_with_a_known_total() {
        let manager = manager_for_validation();
        set_valid_amount_and_address(&manager, 10_000);
        set_selected_fee_total(&manager, 200);

        let below_minimum = FeeRateOptionWithTotalFee::new(
            FeeRateOption::new(custom_fee_speed(), 0.5),
            super::Amount::from_sat(100),
        );
        manager.selected_fee_rate_changed(Arc::new(below_minimum));
        drain_reconcile_messages(&manager);

        manager.finalize_and_go_to_next_screen();

        assert_eq!(
            next_reconcile_message(&manager),
            super::Message::SetAlert(super::SendFlowAlertState::Error(
                super::SendFlowError::FeeRateBelowMinimum
            ))
        );
    }

    // regression for #912: the alert must explain that the fee causes the shortfall, and by how much
    #[test]
    fn validate_amount_names_the_shortfall_when_amount_plus_fee_exceeds_balance() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let manager = manager_for_validation();
        {
            let mut state = manager.state.lock();
            state.amount_sats = Some(1_436_722);
            state.unlocked_spendable_sats = Some(1_436_900);
            state.address = Some(Arc::new(Address::preview_new()));
        }

        set_selected_fee_total(&manager, 646);

        assert!(!manager.validate_amount(true));

        let super::Message::SetAlert(super::SendFlowAlertState::Error(error)) =
            next_reconcile_message(&manager)
        else {
            panic!("expected a send flow error alert");
        };

        let message = error.to_string();
        // 1,436,722 + 646 - 1,436,900
        assert!(message.contains("468"), "alert does not name the shortfall: {message}");
    }

    /// What tapping Next led to: the confirm screen, or an alert that kept the user on Set Amount
    #[derive(Debug)]
    enum NextOutcome {
        Confirm(Arc<cove_types::confirm::ConfirmDetails>),
        Alert(super::SendFlowAlertState),
    }

    fn clear_routes() {
        super::App::global().handle_action(crate::app::AppAction::UpdateRoute { routes: vec![] });
    }

    fn pushed_confirm_details() -> Option<Arc<cove_types::confirm::ConfirmDetails>> {
        use crate::router::{Route, SendRoute};

        crate::app::test_support::routes().into_iter().rev().find_map(|route| match route {
            Route::Send(SendRoute::Confirm(args)) => Some(args.details),
            _ => None,
        })
    }

    /// Waits for the result of Next, which builds the transaction on a background task
    async fn next_outcome(manager: &super::RustSendFlowManager) -> NextOutcome {
        let deadline =
            crate::test_support::LoadedHostDeadline::after(std::time::Duration::from_secs(5));

        loop {
            let alert =
                drain_reconcile_messages(manager).into_iter().find_map(|message| match message {
                    super::Message::SetAlert(alert) => Some(alert),
                    _ => None,
                });

            if let Some(alert) = alert {
                return NextOutcome::Alert(alert);
            }

            if let Some(details) = pushed_confirm_details() {
                return NextOutcome::Confirm(details);
            }

            assert!(!deadline.has_passed(), "Next neither confirmed nor raised an alert");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Taps Next and answers Send Anyway to every fee or amount warning on the way
    async fn next_past_warnings(manager: &Arc<super::RustSendFlowManager>) -> NextOutcome {
        manager.finalize_and_go_to_next_screen();

        for _ in 0..3 {
            match next_outcome(manager).await {
                NextOutcome::Alert(super::SendFlowAlertState::Warning { kind, .. }) => {
                    manager.clone().dispatch(super::Action::AcknowledgeWarningAndFinalize(kind));
                }

                outcome => return outcome,
            }
        }

        panic!("Next kept raising warnings after each one was acknowledged");
    }

    /// The fee server's rates, with every speed at one rate
    fn base_fee_rates(sat_per_vb: f32) -> FeeRateOptions {
        FeeRateOptions {
            fast: FeeRateOption::new(FeeSpeed::Fast, sat_per_vb),
            medium: FeeRateOption::new(FeeSpeed::Medium, sat_per_vb),
            slow: FeeRateOption::new(FeeSpeed::Slow, sat_per_vb),
        }
    }

    /// Fee rates loaded from the fee server, before any total fee is estimated for this send
    fn set_base_fee_rates(manager: &super::RustSendFlowManager, sat_per_vb: f32) {
        let base = base_fee_rates(sat_per_vb);
        let options = FeeRateOptionsWithTotalFee::without_totals(base);
        let selected = Arc::new(options.medium);

        let mut state = manager.state.lock();
        state.fee_rate_options_base = Some(Arc::new(base));
        state.fee_selection = Some(super::FeeSelection::new(Arc::new(options), selected));
        state.has_base_fees = true;
    }

    fn selected_total_fee_sats(manager: &super::RustSendFlowManager) -> Option<u64> {
        manager.selected_fee_rate()?.total_fee.map(|fee| fee.as_sats())
    }

    fn spent_outpoints(details: &cove_types::confirm::ConfirmDetails) -> Vec<bitcoin::OutPoint> {
        details.psbt.0.unsigned_tx.input.iter().map(|input| input.previous_output).collect()
    }

    fn output_values(details: &cove_types::confirm::ConfirmDetails) -> Vec<u64> {
        details.psbt.0.unsigned_tx.output.iter().map(|output| output.value.to_sat()).collect()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn below_dust_amount_is_blocked_before_confirm_and_the_dust_limit_is_not() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let manager = manager_for_spending(&[100_000]);
        clear_routes();

        let address = Address::preview_new();
        let dust_limit = address.script_pubkey().minimal_non_dust().to_sat();
        set_base_fee_rates(&manager, 1.0);
        {
            let mut state = manager.state.lock();
            state.address = Some(Arc::new(address));
            state.unlocked_spendable_sats = Some(100_000);
        }

        // totals are estimated for a default amount when Set Amount opens
        manager.get_or_update_fee_rate_options().await;
        let fee = selected_total_fee_sats(&manager).expect("fee total is estimated");
        assert!(fee < dust_limit, "the fee alone must not be what blocks the send");

        manager.handle_amount_changed(super::Amount::from_sat(dust_limit - 1));

        let outcome = next_past_warnings(&manager).await;
        assert!(
            matches!(
                outcome,
                NextOutcome::Alert(super::SendFlowAlertState::Error(
                    super::SendFlowError::SendBelowDustLimit
                ))
            ),
            "a below-dust amount must stop at the dust alert, got {outcome:?}"
        );

        assert!(pushed_confirm_details().is_none(), "a below-dust send reached confirm");

        manager.handle_amount_changed(super::Amount::from_sat(dust_limit));

        let NextOutcome::Confirm(details) = next_past_warnings(&manager).await else {
            panic!("an amount at the dust limit must reach confirm");
        };

        assert_eq!(details.sending_amount.as_sats(), dust_limit);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn small_payment_warning_holds_the_send_until_send_anyway() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let manager = manager_for_spending(&[100_000]);
        clear_routes();

        // small enough for the warning, large enough that the fee stays under the high fee warning
        let amount_sats = super::LOW_SEND_WARNING_SATS - 1_000;
        set_base_fee_rates(&manager, 1.0);
        {
            let mut state = manager.state.lock();
            state.address = Some(Arc::new(Address::preview_new()));
            state.unlocked_spendable_sats = Some(100_000);
            state.amount_sats = Some(amount_sats);
        }

        manager.get_or_update_fee_rate_options().await;
        assert!(selected_total_fee_sats(&manager).is_some(), "fee total is estimated");

        manager.finalize_and_go_to_next_screen();
        let outcome = next_outcome(&manager).await;
        assert!(
            matches!(
                outcome,
                NextOutcome::Alert(super::SendFlowAlertState::Warning {
                    kind: super::SendFlowWarningKind::SmallAmount,
                    ..
                })
            ),
            "Next must warn about a small payment first, got {outcome:?}"
        );

        // Cancel only dismisses the alert in both apps, so rust sees no further action and the
        // send must stay unconfirmed and warn again on the next tap
        assert!(pushed_confirm_details().is_none(), "the send confirmed behind the warning");
        assert!(
            !manager.state.lock().has_acknowledged_warning(super::SendFlowWarningKind::SmallAmount)
        );

        manager.finalize_and_go_to_next_screen();
        assert_eq!(
            warning_message_kind(&next_reconcile_message(&manager)),
            Some(super::SendFlowWarningKind::SmallAmount)
        );

        assert!(pushed_confirm_details().is_none(), "the send confirmed behind the warning");

        manager.clone().dispatch(super::Action::AcknowledgeWarningAndFinalize(
            super::SendFlowWarningKind::SmallAmount,
        ));

        let NextOutcome::Confirm(details) = next_outcome(&manager).await else {
            panic!("Send Anyway must reach confirm");
        };

        assert_eq!(details.sending_amount.as_sats(), amount_sats);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coin_control_send_never_adds_unselected_coins_to_pay_a_high_fee() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let manager = manager_for_spending(&[50_000, 80_000]);
        clear_routes();

        let network = manager.state.lock().wallet.network;
        let unspent = act_zero::call!(manager.wallet_manager.actor.list_unspent())
            .await
            .expect("wallet actor responds")
            .expect("wallet lists its outputs");

        let (selected, unselected): (Vec<_>, Vec<_>) = unspent
            .into_iter()
            .filter_map(|output| super::Utxo::try_from_local(output, network).ok())
            .partition(|utxo| utxo.amount.as_sats() == 50_000);

        let selected_outpoint = bitcoin::OutPoint::from(selected[0].outpoint.as_ref());
        let unselected_outpoint = bitcoin::OutPoint::from(unselected[0].outpoint.as_ref());

        set_base_fee_rates(&manager, 100.0);
        manager.state.lock().address = Some(Arc::new(Address::preview_new()));
        manager.clone().dispatch(super::Action::SetCoinControlMode(selected));
        manager.get_or_update_fee_rate_options().await;

        // at 500 sat/vB the selected coin alone cannot pay the fee, but both coins could, so a
        // fee sheet that quietly added inputs would price this rate instead of refusing it
        let unpayable = manager
            .get_custom_fee_option(Arc::new(FeeRate::from_sat_per_vb(500.0)), custom_fee_speed())
            .await;

        assert!(
            unpayable.is_err(),
            "a fee the selected coin cannot pay was priced: {:?}",
            unpayable.map(|option| option.total_fee().map(|fee| fee.as_sats()))
        );

        let fee = selected_total_fee_sats(&manager).expect("fee total is estimated");
        let NextOutcome::Confirm(details) = next_past_warnings(&manager).await else {
            panic!("a 100 sat/vB fee the selected coin can pay must reach confirm");
        };

        assert_eq!(spent_outpoints(&details), vec![selected_outpoint]);
        assert!(!spent_outpoints(&details).contains(&unselected_outpoint));
        assert_eq!(details.fee_total.as_sats(), fee);
        assert_eq!(output_values(&details), vec![50_000 - fee]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn max_selected_while_fees_and_balance_load_waits_then_sends_the_full_balance() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let manager = manager_for_spending(&[60_000, 40_000]);
        clear_routes();

        // fee rates are in but no total fee yet, and the unlocked balance has not loaded
        set_base_fee_rates(&manager, 2.0);
        manager.state.lock().address = Some(Arc::new(Address::preview_new()));
        assert_eq!(selected_total_fee_sats(&manager), None);
        assert_eq!(manager.state.lock().unlocked_spendable_sats, None);

        manager.select_max_send().await.expect("max is selected from the wallet itself");
        let max_sats = {
            let state = manager.state.lock();
            let max_sats = state.max_selected.as_ref().expect("max is selected").amount.as_sats();
            assert_eq!(state.amount_sats, Some(max_sats));
            max_sats
        };

        assert!(max_sats < 100_000 && max_sats > 99_000, "max is the balance minus a fee");

        manager.finalize_and_go_to_next_screen();
        let outcome = next_outcome(&manager).await;
        assert!(
            matches!(
                &outcome,
                NextOutcome::Alert(super::SendFlowAlertState::General { title, .. })
                    if title == "Balance Still Loading"
            ),
            "Next must wait for the balance, got {outcome:?}"
        );

        assert!(pushed_confirm_details().is_none(), "max confirmed before the balance loaded");

        manager.get_wallet_balance().await;
        manager.get_or_update_fee_rate_options().await;
        assert_eq!(manager.state.lock().unlocked_spendable_sats, Some(100_000));
        assert_eq!(selected_total_fee_sats(&manager), Some(100_000 - max_sats));

        let NextOutcome::Confirm(details) = next_past_warnings(&manager).await else {
            panic!("max must reach confirm once fees and balance load");
        };

        assert_eq!(details.sending_amount.as_sats(), max_sats);
        assert_eq!(details.fee_total.as_sats(), 100_000 - max_sats);
        assert_eq!(spent_outpoints(&details).len(), 2);
        assert_eq!(output_values(&details), vec![max_sats]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn max_follows_refreshed_fee_rates_for_the_same_speed_and_sends_the_full_balance() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let manager = manager_for_spending(&[60_000, 40_000]);
        clear_routes();

        set_base_fee_rates(&manager, 5.0);
        manager.state.lock().address = Some(Arc::new(Address::preview_new()));
        manager.get_wallet_balance().await;
        manager.get_or_update_fee_rate_options().await;

        manager.select_max_send().await.expect("max is selected at 5 sat/vB");
        let stale_max_sats =
            manager.state.lock().max_selected.as_ref().map(|max| max.amount.as_sats());
        assert_eq!(stale_max_sats, Some(99_112));

        // the fee server now reports 2 sat/vB for the same Medium speed, before Next is tapped
        manager.apply_fetched_fee_rates(base_fee_rates(2.0));

        // Max drains again at the new rate, then the fee total for that amount follows
        let deadline =
            crate::test_support::LoadedHostDeadline::after(std::time::Duration::from_secs(5));

        let max_sats = loop {
            let settled = {
                let state = manager.state.lock();
                let selected = state.fee_selection.as_ref().map(|fee| fee.selected.clone());
                let max_sats = state.max_selected.as_ref().map(|max| max.amount.as_sats());
                let fee_sats = selected
                    .filter(|fee| fee.fee_rate.sat_per_vb() == 2.0)
                    .and_then(|fee| fee.total_fee)
                    .map(|fee| fee.as_sats());

                match (max_sats, fee_sats) {
                    (Some(max_sats), Some(fee_sats))
                        if state.amount_sats == Some(max_sats)
                            && max_sats + fee_sats == 100_000 =>
                    {
                        Some(max_sats)
                    }
                    _ => None,
                }
            };

            if let Some(max_sats) = settled {
                break max_sats;
            }

            assert!(
                !deadline.has_passed(),
                "Max stayed at {:?} after the rate dropped to 2 sat/vB",
                manager.state.lock().max_selected
            );

            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };

        assert!(max_sats > 99_112, "a lower rate leaves more to send");

        let NextOutcome::Confirm(details) = next_past_warnings(&manager).await else {
            panic!("Max at the refreshed rate must reach confirm");
        };

        assert_eq!(details.sending_amount.as_sats(), max_sats);
        assert_eq!(details.fee_total.as_sats(), 100_000 - max_sats);
        assert_eq!(spent_outpoints(&details).len(), 2);
        assert_eq!(output_values(&details), vec![max_sats], "Max sends with no change output");
    }

    /// Waits for the selected fee rate's total fee to satisfy `accept`, returning it
    async fn wait_for_selected_total_fee(
        manager: &super::RustSendFlowManager,
        accept: impl Fn(u64) -> bool,
    ) -> u64 {
        let deadline =
            crate::test_support::LoadedHostDeadline::after(std::time::Duration::from_secs(5));

        loop {
            if let Some(fee) = selected_total_fee_sats(manager).filter(|fee| accept(*fee)) {
                return fee;
            }

            assert!(
                !deadline.has_passed(),
                "the selected fee total stayed at {:?}",
                selected_total_fee_sats(manager)
            );

            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Set amount in sats with Max drained at 5 sat/vB over a wallet of 60,000 and 40,000 sats
    async fn manager_with_max_at_5_sat_per_vb() -> Arc<super::RustSendFlowManager> {
        let manager = manager_for_spending(&[60_000, 40_000]);
        clear_routes();

        set_base_fee_rates(&manager, 5.0);
        {
            let mut state = manager.state.lock();
            state.address = Some(Arc::new(Address::preview_new()));
        }

        show_bitcoin_unit(&manager, BitcoinUnit::Sat);

        manager.get_wallet_balance().await;
        manager.get_or_update_fee_rate_options().await;
        manager.select_max_send().await.expect("max is selected at 5 sat/vB");
        assert_eq!(manager.state.lock().amount_sats, Some(99_112));

        manager
    }

    #[tokio::test(flavor = "current_thread")]
    async fn next_while_max_trails_a_new_fee_rate_drains_again_and_sends_the_full_balance() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let manager = manager_with_max_at_5_sat_per_vb().await;

        // a 2 sat/vB rate with its total already known lands, and Next is tapped before any
        // refresh of Max runs; written directly so no refresh starts, with the base rates moved
        // too so the fee update Max left pending can't bring back 5 sat/vB
        {
            let mut options = FeeRateOptionsWithTotalFee::without_totals(base_fee_rates(2.0));
            options.medium.total_fee = Some(cove_types::amount::Amount::from_sat(355));
            let selected = Arc::new(options.medium);

            let mut state = manager.state.lock();
            state.fee_rate_options_base = Some(Arc::new(base_fee_rates(2.0)));
            state.fee_selection = Some(super::FeeSelection::new(Arc::new(options), selected));
        }

        let NextOutcome::Confirm(details) = next_past_warnings(&manager).await else {
            panic!("Max at the new rate must reach confirm");
        };

        let max_sats = manager.state.lock().max_selected.as_ref().map(|max| max.amount.as_sats());
        assert_eq!(max_sats, Some(99_645), "Next drained Max again at 2 sat/vB");
        assert_eq!(details.sending_amount.as_sats(), 99_645);
        assert_eq!(output_values(&details), vec![99_645], "Max sends with no change output");
    }

    // Max closes the keyboard, and the screen reports the amount field losing focus before the fee
    // update Max scheduled reprices the selection, which can still hold a total built for another
    // amount; the iOS nightly caught that total pushing Max over the balance and focus going back
    // to the amount behind an "Exceeds available balance" warning
    #[tokio::test(flavor = "current_thread")]
    async fn max_closes_the_keyboard_before_its_fee_total_is_repriced() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let manager = manager_with_max_at_5_sat_per_vb().await;

        // the same 5 sat/vB rate, with a total priced for a send with change rather than the drain
        {
            let mut options = FeeRateOptionsWithTotalFee::without_totals(base_fee_rates(5.0));
            options.medium.total_fee = Some(cove_types::amount::Amount::from_sat(1_100));
            let selected = Arc::new(options.medium);

            let mut state = manager.state.lock();
            state.fee_selection = Some(super::FeeSelection::new(Arc::new(options), selected));
        }

        drain_reconcile_messages(&manager);
        assert!(!manager.amount_exceeds_balance(), "Max must not warn that it exceeds the balance");

        manager.handle_focus_field_changed(Some(super::SetAmountFocusField::Amount), None);

        let messages = drain_reconcile_messages(&manager);
        assert_eq!(manager.state.lock().focus_field, None, "the keyboard must stay closed");
        assert!(
            !messages.iter().any(|message| matches!(
                message,
                super::Message::UpdateFocusField(Some(_)) | super::Message::SetAlert(_)
            )),
            "leaving the amount after Max must neither refocus nor alert: {messages:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn max_drains_that_finish_after_newer_edits_yield_to_them() {
        use super::{
            amount_input::{MaxCommit, MaxTrigger},
            state::MaxSelection,
        };

        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let manager = manager_with_max_at_5_sat_per_vb().await;
        let drain_at_5 = manager.state.lock().max_selected.clone().expect("max is selected");

        // the rate moves to 2 sat/vB while a drain at 5 sat/vB is still being built, so it has
        // to be built again
        set_base_fee_rates(&manager, 2.0);
        assert_eq!(manager.commit_max_drain(MaxTrigger::Refresh, drain_at_5), MaxCommit::Stale);
        assert_eq!(manager.state.lock().amount_sats, Some(99_112));

        // while the drain at 2 sat/vB is built, the user types more than the old Max, which keeps
        // Max selected, but less than the new Max of 99,645 sats
        let drain_at_2 = MaxSelection {
            amount: Arc::new(cove_types::amount::Amount::from_sat(99_645)),
            fee: cove_types::amount::Amount::from_sat(355),
            request: manager.state.lock().max_send_request().expect("address and rate are set"),
        };

        manager.clone().dispatch(super::Action::NotifyEnteringBtcAmountChanged {
            text: "99500".into(),
            unit: BitcoinUnit::Sat,
        });
        assert_eq!(manager.state.lock().amount_sats, Some(99_500));

        // the fee update typing schedules runs while Max is still selected, so it prices a drain
        let drain_fee_sats = wait_for_selected_total_fee(&manager, |_| true).await;

        // the drain lands after the edit, so the typed amount stands and Max is cleared, and a
        // second late drain finds Max cleared
        for _ in 0..2 {
            let commit = manager.commit_max_drain(MaxTrigger::Refresh, drain_at_2.clone());
            assert_eq!(commit, MaxCommit::Dropped);

            let state = manager.state.lock();
            assert_eq!((state.amount_sats, state.max_selected.clone()), (Some(99_500), None));
        }

        // with Max cleared, the typed amount is priced again rather than keeping the drain's fee
        let fee_sats = wait_for_selected_total_fee(&manager, |fee| fee != drain_fee_sats).await;

        let outcome = next_past_warnings(&manager).await;
        let NextOutcome::Confirm(details) = outcome else {
            panic!("the typed amount must reach confirm, got {outcome:?}");
        };

        assert_eq!(details.sending_amount.as_sats(), 99_500);
        assert_eq!(details.fee_total.as_sats(), fee_sats, "Next priced what it confirmed");
    }

    // the fee server override is compiled out of release builds
    #[cfg(debug_assertions)]
    #[tokio::test(flavor = "current_thread")]
    async fn max_picked_before_any_fee_rates_drains_at_the_rate_that_loads() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let node = crate::test_support::fake_node::FakeNode::start(bitcoin::Network::Signet);
        let manager = manager_for_spending(&[60_000, 40_000]);
        clear_routes();

        manager.state.lock().address = Some(Arc::new(Address::preview_new()));
        manager.get_wallet_balance().await;
        assert!(manager.state.lock().fee_selection.is_none());
        assert!(manager.state.lock().fee_rate_options_base.is_none());

        // tests hold global_state_test_lock while mutating process environment
        let url = format!("{}/api/v1/fees/recommended", node.esplora_url());
        unsafe { std::env::set_var("COVE_FEE_URL", &url) };
        let selected = manager.select_max_send().await;
        unsafe { std::env::remove_var("COVE_FEE_URL") };
        selected.expect("max is selected once fee rates load");

        let state = manager.state.lock();
        let max = state.max_selected.clone().expect("max is selected");
        let loaded_rate = state.fee_selection.as_ref().map(|fee| fee.selected.fee_rate);

        // the 50 sat/vB fallback would leave about 91,000 sats
        assert_eq!(Some(max.request.fee_rate), loaded_rate, "Max drained at the loaded rate");
        assert!(max.request.fee_rate.sat_per_vb() < 10.0);
        assert!(max.amount.as_sats() > 98_000, "max is {:?}", max.amount);
        assert_eq!(state.amount_sats, Some(max.amount.as_sats()));
    }
}
