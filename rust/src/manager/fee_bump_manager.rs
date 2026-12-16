//! Speeding up a pending transaction this wallet sent, by replacing it with one that pays a
//! higher fee (BIP 125 RBF)
//!
//! The frontend opens it from a transaction's details. It loads the rates a replacement can pay
//! as the same fast, medium and slow options the send flow shows, each with its total fee, and
//! on continue builds the replacement and hands the frontend the send flow's confirm route for a
//! hot wallet, or its hardware export route for one whose keys live elsewhere

use std::{collections::HashMap, sync::Arc, time::Duration};

use act_zero::{call, send};
use cove_types::{
    TxId,
    amount::Amount,
    confirm::ConfirmDetails,
    fees::{
        FeeRateOption, FeeRateOptionWithTotalFee, FeeRateOptions, FeeRateOptionsWithTotalFee,
        FeeSpeed,
    },
};
use parking_lot::Mutex;
use tracing::{debug, warn};

use crate::{
    fee_client::FEE_CLIENT,
    loading_popup::{LoadingIndicatorTiming, with_delayed_indicator},
    manager::{
        send_flow_manager::alert_state::{FeeShare, FeeWarningLevel},
        wallet_manager::{
            RustWalletManager,
            actor::fee_bump::{FeePreview, FeePricing, PaymentBasis, Plan},
        },
    },
    router::{Route, RouteFactory},
    transaction::{
        FeeRate,
        fee_bump::{
            FeeBumpBlocker, FeeBumpConfirmContext, FeeBumpError, INSUFFICIENT_FUNDS_MESSAGE,
            ReplacementFunding,
        },
    },
    wallet::metadata::WalletType,
};

use super::reconcile_channel::ReconcileChannel;

type Message = FeeBumpManagerReconcileMessage;
type Action = FeeBumpManagerAction;
type Reconciler = dyn FeeBumpManagerReconciler;

/// When the screens show a spinner while the options load: a load quicker than the delay
/// shows its options without one, so opening the screens doesn't flash a spinner
const LOADING_SPINNER_TIMING: LoadingIndicatorTiming = LoadingIndicatorTiming {
    delay: Duration::from_millis(300),
    minimum_display: Duration::from_millis(500),
};

#[uniffi::export(callback_interface)]
pub trait FeeBumpManagerReconciler: Send + Sync + std::fmt::Debug + 'static {
    /// Tells the frontend to reconcile the manager changes
    fn reconcile(&self, message: Message);
    fn reconcile_many(&self, messages: Vec<Message>);
}

crate::manager::reconcile_channel::impl_reconcile_sink!(
    dyn FeeBumpManagerReconciler,
    Message,
    many
);

#[derive(Debug, Clone, uniffi::Enum)]
pub enum FeeBumpManagerReconcileMessage {
    UpdateStatus(FeeBumpStatus),
    UpdateSelectedFeeRate(Arc<FeeRateOptionWithTotalFee>),

    /// Building the replacement failed after the user picked a rate, the message is for an alert
    ContinueFailed(String),

    /// The package changed and the new quote needs approval
    QuoteChanged,

    /// The replacement's fee is high for the amount it sends, continuing needs
    /// [`FeeBumpManagerAction::AcknowledgeFeeWarning`] with this warning
    FeeWarning(FeeBumpFeeWarning),

    /// The replacement is built, and the route confirms or exports it
    ///
    /// The screen pushes it itself once it has closed: a sheet still sliding away while a push
    /// animates can leave the navigation stack out of step with the router, after which it shows
    /// no later push
    ReadyToConfirm(Route),
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum FeeBumpManagerAction {
    /// Select a preset, or a custom option from [`RustFeeBumpManager::custom_fee_option`],
    /// which then joins the options as their custom row
    SelectFeeRate(Arc<FeeRateOptionWithTotalFee>),
    Continue,

    /// The screen is showing again, such as after the user came back from the confirm screen,
    /// so continue can build a new replacement
    ScreenAppeared,

    /// The user accepted a [`FeeBumpManagerReconcileMessage::FeeWarning`], so continue again
    ///
    /// Ignored when the warning was for a rate other than the one now selected
    AcknowledgeFeeWarning(FeeBumpFeeWarning),
}

/// A replacement fee the user should confirm before signing, as a new send warns
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FeeBumpFeeWarning {
    /// The rate of the replacement it warns about, so accepting it can't approve another rate
    pub fee_rate: Arc<FeeRate>,
    pub level: FeeWarningLevel,
    /// Share of the payment being accelerated, for a separate fee transaction
    pub child_percentage: Option<String>,
    pub title: String,
    pub message: String,
}

impl FeeBumpFeeWarning {
    /// The warning for a replacement at `fee_rate` that pays `fee` to send `amount`, unless the
    /// user already accepted one at least as severe for that rate
    fn check(
        fee_rate: FeeRate,
        fee: Amount,
        amount: Amount,
        acknowledged: Option<FeeWarningLevel>,
        is_child: bool,
    ) -> Option<Self> {
        let share = FeeShare::of(fee.as_sats(), amount.as_sats())?;
        let level = share.warning_level()?;
        if acknowledged.is_some_and(|acknowledged| acknowledged >= level) {
            return None;
        }

        let percent = share.display_percent();
        let (title, message) = match level {
            FeeWarningLevel::High => (
                "High Network Fee",
                format!("The new network fee is {percent}% of the amount you are sending."),
            ),
            FeeWarningLevel::VeryHigh => (
                "Very High Network Fee",
                format!(
                    "The new network fee is {percent}% of the amount you are sending. That is \
                     unusually high for an on-chain payment, check the fee rate before \
                     continuing."
                ),
            ),
        };

        Some(Self {
            fee_rate: Arc::new(fee_rate),
            child_percentage: is_child.then_some(percent),
            level,
            title: title.to_string(),
            message,
        })
    }
}

/// Whether the transaction can be sped up, and at which rates
#[derive(Debug, Clone, uniffi::Enum)]
pub enum FeeBumpStatus {
    /// Loading, too briefly for a spinner, so a fast load never flashes one
    Loading,

    /// Still loading after [`LOADING_SPINNER_TIMING`]'s delay, so screens show a spinner
    LoadingWithSpinner,

    Ready(FeeBumpOptions),
    Unavailable(FeeBumpUnavailable),
}

/// The rates a replacement can pay
#[derive(Debug, Clone, uniffi::Record)]
pub struct FeeBumpOptions {
    /// What the transaction being replaced pays
    pub original_fee: Arc<Amount>,
    pub original_fee_rate: Arc<FeeRate>,

    /// The lowest rate a node accepts the replacement at, a custom rate can't go below it
    pub minimum_fee_rate: Arc<FeeRate>,

    /// Network rates raised to at least [`Self::minimum_fee_rate`], with the replacement's total
    /// fee at each the wallet can pay. When it can pay none of them, the custom row holds the
    /// minimum rate instead
    pub fee_options: Arc<FeeRateOptionsWithTotalFee>,

    /// Unadjusted network rates for estimating confirmation times, not for selection
    pub network_rates: Arc<FeeRateOptionsWithTotalFee>,

    /// Where the higher fee comes from, which the screens explain
    pub payment: FeeBumpPayment,
}

/// Where a replacement's higher fee comes from
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FeeBumpPayment {
    /// A separate fee paid by moving a wallet output back to this wallet
    Child,
    /// A replacement that sends the funds back to this wallet without a separate payment
    WalletReturn,
    /// The change pays it, so the recipient receives the same amount
    FromChange,

    /// The amount sent pays it, as a send with no change, such as a Max send, has nothing else
    /// to take it from, so the recipient receives less by the extra fee
    FromAmount {
        /// What the pending transaction pays the recipient
        original_amount: Arc<Amount>,

        /// What the pending transaction pays in fees, which the replacement's total exceeds
        original_fee: Arc<Amount>,
    },
}

impl FeeBumpPayment {
    fn new(funding: ReplacementFunding, original_fee: bitcoin::Amount) -> Self {
        match funding {
            ReplacementFunding::Change => Self::FromChange,
            ReplacementFunding::Wallet => Self::WalletReturn,
            ReplacementFunding::Amount { sent } => Self::FromAmount {
                original_amount: Arc::new(sent.into()),
                original_fee: Arc::new(original_fee.into()),
            },
        }
    }

    /// How much less the recipient receives at `option`
    ///
    /// `None` when the change pays, or when the wallet can't pay `option`
    pub fn amount_taken(&self, option: &FeeRateOptionWithTotalFee) -> Option<Amount> {
        let Self::FromAmount { original_fee, .. } = self else { return None };
        let total = option.total_fee?;

        total.0.checked_sub(original_fee.0).map(Amount::from)
    }

    /// What the recipient receives at `option`
    ///
    /// `None` when the change pays, as the recipient then receives what the pending transaction
    /// pays them, or when the wallet can't pay `option`
    pub fn recipient_amount(&self, option: &FeeRateOptionWithTotalFee) -> Option<Amount> {
        let Self::FromAmount { original_amount, .. } = self else { return None };
        let taken = self.amount_taken(option)?;

        original_amount.0.checked_sub(taken.0).map(Amount::from)
    }
}

#[uniffi::export]
impl FeeBumpPayment {
    #[uniffi::method(name = "isChild")]
    fn is_child(&self) -> bool {
        matches!(self, Self::Child)
    }

    #[uniffi::method(name = "amountTaken")]
    fn ffi_amount_taken(&self, option: Arc<FeeRateOptionWithTotalFee>) -> Option<Arc<Amount>> {
        self.amount_taken(&option).map(Arc::new)
    }

    #[uniffi::method(name = "recipientAmount")]
    fn ffi_recipient_amount(&self, option: Arc<FeeRateOptionWithTotalFee>) -> Option<Arc<Amount>> {
        self.recipient_amount(&option).map(Arc::new)
    }
}

/// Why a custom rate can't pay for the replacement
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
#[uniffi::export(Display)]
pub enum FeeBumpRateError {
    /// With a message safe to show the user, which `Display` gives too
    #[error("{0}")]
    Unavailable(String),
}

impl From<FeeBumpError> for FeeBumpRateError {
    fn from(error: FeeBumpError) -> Self {
        Self::Unavailable(error.user_message())
    }
}

/// Why the transaction can't be sped up
#[derive(Debug, Clone, uniffi::Enum)]
pub enum FeeBumpUnavailable {
    Blocked(FeeBumpBlocker),

    /// No confirmed coin is left to pay even the lowest replacement rate
    InsufficientFunds {
        needed: Arc<Amount>,
        available: Arc<Amount>,
    },

    /// The fee server can't be reached, and the confirm screens need its rates as a new send
    /// does
    FeeRatesUnavailable,

    /// Anything else, with a message safe to show the user
    Failed {
        message: String,
    },
}

impl From<FeeBumpError> for FeeBumpUnavailable {
    fn from(error: FeeBumpError) -> Self {
        match error {
            FeeBumpError::Blocked(blocker) => Self::Blocked(blocker),
            FeeBumpError::InsufficientFunds { needed, available } => Self::InsufficientFunds {
                needed: Arc::new(needed.into()),
                available: Arc::new(available.into()),
            },
            error => Self::Failed { message: error.user_message() },
        }
    }
}

impl FeeBumpUnavailable {
    pub fn user_message(&self) -> String {
        match self {
            Self::Blocked(blocker) => blocker.user_message(),
            Self::InsufficientFunds { .. } => INSUFFICIENT_FUNDS_MESSAGE.to_string(),
            Self::FeeRatesUnavailable => {
                "Unable to load the current network fees. Check your connection and try again."
                    .to_string()
            }
            Self::Failed { message } => message.clone(),
        }
    }
}

#[uniffi::export]
impl FeeBumpUnavailable {
    #[uniffi::method(name = "userMessage")]
    fn ffi_user_message(&self) -> String {
        self.user_message()
    }
}

/// A fee bump's replacement once it was broadcast, which the Sped Up screen shows
///
/// The confirm screen shows it in place rather than pushing another route: a push made as the
/// broadcast's wallet updates redraw the screens below can be dropped by the navigation stack,
/// leaving the user on a confirm screen that already sent
#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Record)]
pub struct FeeBumpBroadcast {
    pub tx_id: Arc<TxId>,
    pub fee: Arc<Amount>,
    pub fee_rate: Arc<FeeRate>,
}

#[uniffi::export]
impl FeeBumpBroadcast {
    /// Estimated speed for the replacement, absent until network rates are available
    #[uniffi::method]
    pub fn confirmation_speed(&self) -> Option<FeeSpeed> {
        FEE_CLIENT.confirmation_speed(*self.fee_rate)
    }

    /// When the replacement should confirm, as "Estimated to confirm within 30 minutes", from
    /// the current network rates, `None` while none are cached
    #[uniffi::method]
    pub fn confirmation_estimate(&self) -> Option<String> {
        FEE_CLIENT.confirmation_estimate(*self.fee_rate)
    }
}

/// The replacement `tx_id` the wallet broadcast, built from the confirm screen's `details`
#[uniffi::export]
pub fn fee_bump_broadcast(tx_id: Arc<TxId>, details: Arc<ConfirmDetails>) -> FeeBumpBroadcast {
    FeeBumpBroadcast {
        tx_id,
        fee: Arc::new(details.fee_total),
        fee_rate: Arc::new(details.fee_rate),
    }
}

/// Where continue is, so a second tap can't build or push a second replacement
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContinueState {
    Idle,
    Building,

    /// The confirm route went to the screen, and stays the only one until this screen shows
    /// again
    Ready,
}

#[derive(Debug)]
struct State {
    sheet: Sheet,
    selected: Option<Arc<FeeRateOptionWithTotalFee>>,
    continue_state: ContinueState,
    pending_warning: Option<Arc<FeeRate>>,

    /// The most severe fee warning the user accepted for the selected rate
    acknowledged_fee_warning: Option<FeeWarningLevel>,
}

impl State {
    fn start_reload(&mut self) {
        self.sheet = Sheet::Loading;
        self.selected = None;
        self.pending_warning = None;
        self.acknowledged_fee_warning = None;
    }

    fn select(&mut self, option: Arc<FeeRateOptionWithTotalFee>) -> bool {
        if self.continue_state != ContinueState::Idle {
            return false;
        }

        self.selected = Some(option);
        self.pending_warning = None;
        self.acknowledged_fee_warning = None;
        true
    }

    fn is_selected(&self, fee_rate: FeeRate) -> bool {
        self.selected.as_ref().is_some_and(|selected| selected.fee_rate == fee_rate)
    }

    /// Records that the user accepted `warning`, unless it came from a build started before
    /// they picked another rate, which approves nothing
    fn acknowledge(&mut self, warning: &FeeBumpFeeWarning) -> bool {
        if !self.pending_warning.as_ref().is_some_and(|rate| Arc::ptr_eq(rate, &warning.fee_rate)) {
            return false;
        }

        self.pending_warning = None;
        self.acknowledged_fee_warning = self.acknowledged_fee_warning.max(Some(warning.level));
        true
    }
}

/// Where continue ended up once the replacement was built
enum ContinueOutcome {
    Ready(Route),
    NeedsAcknowledgement(FeeBumpFeeWarning),
    QuoteChanged,
}

#[derive(Debug)]
enum Sheet {
    Loading,
    LoadingWithSpinner,
    Ready(Quote),
    Unavailable(FeeBumpUnavailable),
}

#[derive(Debug)]
struct Quote {
    basis: Arc<PaymentBasis>,
    options: FeeBumpOptions,
    previews: HashMap<Arc<FeeRateOptionWithTotalFee>, FeePreview>,
}

impl Sheet {
    fn status(&self) -> FeeBumpStatus {
        match self {
            Self::Loading => FeeBumpStatus::Loading,
            Self::LoadingWithSpinner => FeeBumpStatus::LoadingWithSpinner,
            Self::Ready(quote) => FeeBumpStatus::Ready(quote.options.clone()),
            Self::Unavailable(reason) => FeeBumpStatus::Unavailable(reason.clone()),
        }
    }

    fn quote(&self) -> Option<&Quote> {
        match self {
            Self::Ready(quote) => Some(quote),
            _ => None,
        }
    }
}

#[derive(Debug, uniffi::Object)]
pub struct RustFeeBumpManager {
    txid: bitcoin::Txid,
    wallet_manager: Arc<RustWalletManager>,
    state: Mutex<State>,
    reconciler: ReconcileChannel<Message>,
}

#[uniffi::export]
impl RustWalletManager {
    /// A manager that speeds up the pending transaction `tx_id`, loading its options right away
    #[uniffi::method]
    pub fn new_fee_bump_manager(self: Arc<Self>, tx_id: Arc<TxId>) -> Arc<RustFeeBumpManager> {
        let manager = Arc::new(RustFeeBumpManager::new(self, tx_id.0));

        let loader = manager.clone();
        cove_tokio::task::spawn(async move { loader.load().await });

        manager
    }
}

impl RustWalletManager {
    /// The pending payment the transaction in `details` replaces when it is a fee bump, with
    /// the fee that one paid, for the confirm screen to show it as a replacement
    ///
    /// Asked once, when Continue builds the replacement, and carried on its confirm route or
    /// saved with its hardware draft, since once it is broadcast nothing is left to replace
    pub(crate) async fn fee_bump_context(
        &self,
        details: Arc<ConfirmDetails>,
    ) -> Option<FeeBumpConfirmContext> {
        let tx = details.psbt.0.unsigned_tx.clone();
        let fee = details.fee_total.0;

        call!(self.actor.fee_bump_context(tx, fee))
            .await
            .inspect_err(|error| warn!("unable to check whether a send is a fee bump: {error}"))
            .ok()
            .flatten()
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl RustFeeBumpManager {
    #[uniffi::method]
    pub fn listen_for_updates(&self, reconciler: Box<Reconciler>) {
        self.reconciler.listen_sink_async(reconciler);
    }

    /// The status when the frontend first renders, later changes arrive as reconcile messages
    #[uniffi::method]
    pub fn status(&self) -> FeeBumpStatus {
        self.state.lock().sheet.status()
    }

    #[uniffi::method]
    pub fn selected_fee_rate(&self) -> Option<Arc<FeeRateOptionWithTotalFee>> {
        self.state.lock().selected.clone()
    }

    #[uniffi::method]
    pub fn dispatch(self: Arc<Self>, action: Action) {
        match action {
            Action::SelectFeeRate(fee_rate) => self.select_fee_rate(fee_rate),
            Action::Continue => self.continue_with_selected_fee_rate(),
            Action::ScreenAppeared => self.screen_appeared(),
            Action::AcknowledgeFeeWarning(warning) => self.acknowledge_fee_warning(&warning),
        }
    }

    /// The combined size and funding for this exact quoted rate and fee
    #[uniffi::method]
    pub fn child_quote(
        &self,
        option: Arc<FeeRateOptionWithTotalFee>,
    ) -> Option<crate::transaction::fee_bump::ChildPayment> {
        self.state.lock().sheet.quote()?.previews.get(&option)?.context.child.clone()
    }

    /// A custom rate with the replacement's total fee at it
    ///
    /// Fails below the rate a node would accept, and above the rate the wallet can pay
    #[uniffi::method]
    pub async fn custom_fee_option(
        self: Arc<Self>,
        fee_rate: Arc<FeeRate>,
    ) -> Result<Arc<FeeRateOptionWithTotalFee>, FeeBumpRateError> {
        let fee_rate = *fee_rate;
        let basis = {
            let state = self.state.lock();
            let Some(quote) = state.sheet.quote() else {
                return Err(FeeBumpRateError::Unavailable(
                    "The fee options are still loading.".into(),
                ));
            };

            quote.basis.clone()
        };

        let pricing = self.wallet_manager.fee_bump_pricing(self.txid, fee_rate).await;
        let changed = || FeeBumpRateError::Unavailable("Review the updated fee.".into());

        {
            let mut state = self.state.lock();
            let Sheet::Ready(quote) = &mut state.sheet else { return Err(changed()) };

            // only the load that started this request can accept it or initiate a reload
            if !Arc::ptr_eq(&quote.basis, &basis) {
                return Err(changed());
            }

            if let Ok(price) = pricing
                && price.basis == *basis
            {
                let preview = price.preview?;
                let fee_speed =
                    quote.options.network_rates.calculate_custom_fee_speed(fee_rate.sat_per_vb());
                let option =
                    FeeRateOptionWithTotalFee { fee_speed, fee_rate, total_fee: Some(preview.fee) };

                if let Some((handle, previous)) = quote.previews.get_key_value(&option) {
                    if previous.context == preview.context {
                        return Ok(handle.clone());
                    }
                } else {
                    let handle = Arc::new(option);
                    quote.previews.insert(handle.clone(), preview);
                    return Ok(handle);
                }
            }

            state.start_reload();
        }

        // the slider can cancel its request when the user types again; the reload must finish
        let _ = cove_tokio::task::spawn(self.load_options(true)).await;
        Err(changed())
    }
}

impl RustFeeBumpManager {
    fn new(wallet_manager: Arc<RustWalletManager>, txid: bitcoin::Txid) -> Self {
        let state = State {
            sheet: Sheet::Loading,
            selected: None,
            continue_state: ContinueState::Idle,
            pending_warning: None,
            acknowledged_fee_warning: None,
        };

        Self {
            txid,
            wallet_manager,
            state: Mutex::new(state),
            reconciler: ReconcileChannel::new(10),
        }
    }

    async fn load(self: Arc<Self>) {
        self.load_options(false).await;
    }

    async fn load_options(self: Arc<Self>, changed: bool) {
        let (options, _) =
            with_delayed_indicator(LOADING_SPINNER_TIMING, self.ready_options(), || {
                self.show_loading_spinner()
            })
            .await;

        let sheet = match options {
            Ok(quote) => Sheet::Ready(quote),
            Err(reason) => Sheet::Unavailable(reason),
        };

        let selected = sheet.quote().map(|quote| default_selection(&quote.options.fee_options));
        let status = sheet.status();

        {
            let mut state = self.state.lock();
            state.sheet = sheet;
            state.selected.clone_from(&selected);
            state.acknowledged_fee_warning = None;
            state.continue_state = ContinueState::Idle;
        }

        let mut messages = Vec::new();
        if changed {
            messages.push(match &status {
                FeeBumpStatus::Unavailable(reason) => {
                    Message::ContinueFailed(reason.user_message())
                }
                _ => Message::QuoteChanged,
            });
        }

        messages.push(Message::UpdateStatus(status));
        messages.extend(selected.map(Message::UpdateSelectedFeeRate));
        self.reconciler.send_async(messages).await;
    }

    /// Loading has outlasted the spinner's delay, so the screens show one
    fn show_loading_spinner(&self) {
        {
            let mut state = self.state.lock();
            if !matches!(state.sheet, Sheet::Loading) {
                return;
            }

            state.sheet = Sheet::LoadingWithSpinner;
        }

        self.reconciler.send(vec![Message::UpdateStatus(FeeBumpStatus::LoadingWithSpinner)]);
    }

    async fn ready_options(&self) -> Result<Quote, FeeBumpUnavailable> {
        let mut target = self.wallet_manager.fee_bump_target(self.txid).await?;
        let base =
            network_fee_rate_options().await.ok_or(FeeBumpUnavailable::FeeRatesUnavailable)?;

        // a scan can replace the package between any two actor calls; never publish a partial set
        for attempt in 0..2 {
            if attempt != 0 {
                target = self.wallet_manager.fee_bump_target(self.txid).await?;
            }

            let minimum = FeeRate::from(target.minimum_fee_rate);
            let network_rates = Arc::new(FeeRateOptionsWithTotalFee::without_totals(base));
            let rates = raised_to(base, minimum);
            let price = |rate| self.wallet_manager.fee_bump_pricing(self.txid, rate);
            let floor = price(minimum).await?;
            let slow = price(rates.slow.fee_rate).await?;
            let medium = price(rates.medium.fee_rate).await?;
            let fast = price(rates.fast.fee_rate).await?;

            if [&floor, &slow, &medium, &fast].iter().any(|price| price.basis != target.basis) {
                continue;
            }

            let minimum_preview = floor.preview?;
            let mut previews = HashMap::new();
            let mut row = |option: FeeRateOption, price: FeePricing| match price.preview {
                Ok(preview) => {
                    let option = FeeRateOptionWithTotalFee::new(option, preview.fee);
                    previews.insert(Arc::new(option), preview);
                    option
                }

                Err(error) => {
                    debug!("no total fee at {} sat/vB: {error}", option.sat_per_vb());
                    FeeRateOptionWithTotalFee::without_total(option)
                }
            };

            let mut fee_options = FeeRateOptionsWithTotalFee {
                slow: row(rates.slow, slow),
                medium: row(rates.medium, medium),
                fast: row(rates.fast, fast),
                custom: None,
            };

            // with no network rate payable, the minimum is the one rate offered
            if fee_options.slow.total_fee.is_none() {
                let fee_speed = network_rates.calculate_custom_fee_speed(minimum.sat_per_vb());
                let at_minimum = Arc::new(FeeRateOptionWithTotalFee {
                    fee_speed,
                    fee_rate: minimum,
                    total_fee: Some(minimum_preview.fee),
                });
                previews.insert(at_minimum.clone(), minimum_preview);
                fee_options = fee_options.add_custom_fee_rate(at_minimum);
            }

            let (original_fee, payment) = match target.basis.plan {
                Plan::Child { .. } => (bitcoin::Amount::ZERO, FeeBumpPayment::Child),
                Plan::Reprice { original, child: Some(_), .. } => {
                    (original.fee, FeeBumpPayment::Child)
                }
                Plan::Replace(original) | Plan::Reprice { original, .. } => {
                    (original.fee, FeeBumpPayment::new(original.funding, original.fee))
                }
            };

            let options = FeeBumpOptions {
                original_fee: Arc::new(original_fee.into()),
                original_fee_rate: Arc::new(target.basis.plan.current_rate().into()),
                minimum_fee_rate: Arc::new(minimum),
                fee_options: Arc::new(fee_options),
                network_rates,
                payment,
            };

            return Ok(Quote { basis: Arc::new(target.basis), options, previews });
        }

        Err(FeeBumpUnavailable::Blocked(FeeBumpBlocker::UnknownPackage))
    }

    fn select_fee_rate(&self, fee_rate: Arc<FeeRateOptionWithTotalFee>) {
        let mut messages = Vec::new();

        {
            let mut state = self.state.lock();
            let Some(quote) = state.sheet.quote() else { return };
            let rows = &quote.options.fee_options;

            if matches!(fee_rate.fee_speed, FeeSpeed::Custom { .. }) {
                // custom handles belong to one load even if a new package costs exactly as much
                if !quote
                    .previews
                    .get_key_value(&fee_rate)
                    .is_some_and(|(handle, _)| Arc::ptr_eq(handle, &fee_rate))
                {
                    if let Some(selected) = &state.selected {
                        self.reconciler.send(Message::UpdateSelectedFeeRate(selected.clone()));
                    }
                    return;
                }
            } else if ![rows.fast, rows.medium, rows.slow].contains(&fee_rate) {
                return;
            }

            if !state.select(fee_rate.clone()) {
                return;
            }

            if matches!(fee_rate.fee_speed, FeeSpeed::Custom { .. })
                && let Sheet::Ready(quote) = &mut state.sheet
            {
                quote.options.fee_options =
                    Arc::new(quote.options.fee_options.add_custom_fee_rate(fee_rate.clone()));
                messages.push(Message::UpdateStatus(state.sheet.status()));
            }
        }

        messages.push(Message::UpdateSelectedFeeRate(fee_rate));
        self.reconciler.send(messages);
    }

    fn screen_appeared(&self) {
        let mut state = self.state.lock();
        if state.continue_state == ContinueState::Ready {
            state.continue_state = ContinueState::Idle;
        }
    }

    fn acknowledge_fee_warning(self: Arc<Self>, warning: &FeeBumpFeeWarning) {
        if !self.state.lock().acknowledge(warning) {
            self.reconciler.send(Message::ContinueFailed(
                "The fee changed. Check the new fee and try again.".to_string(),
            ));
            return;
        }

        self.continue_with_selected_fee_rate();
    }

    fn continue_with_selected_fee_rate(self: Arc<Self>) {
        let (selected, quoted, acknowledged, basis) = {
            let mut state = self.state.lock();
            let Some(selected) = state.selected.clone() else { return };
            if state.continue_state != ContinueState::Idle {
                return;
            }

            state.continue_state = ContinueState::Building;
            let Some(quote) = state.sheet.quote() else { return };
            let quoted = quote.previews.get(&selected).cloned();
            (selected, quoted, state.acknowledged_fee_warning, quote.basis.clone())
        };

        cove_tokio::task::spawn(async move {
            let result = self.confirm_route(&selected, quoted, acknowledged, &basis).await;

            {
                let mut state = self.state.lock();

                if !state.sheet.quote().is_some_and(|quote| Arc::ptr_eq(&quote.basis, &basis)) {
                    return;
                }

                state.continue_state = ContinueState::Idle;

                match result {
                    Ok(ContinueOutcome::QuoteChanged) => state.start_reload(),
                    Err(
                        FeeBumpError::FeeRateTooLow { .. } | FeeBumpError::InsufficientFunds { .. },
                    ) if selected.total_fee.is_some() => state.start_reload(),

                    Ok(ContinueOutcome::Ready(route)) => {
                        state.continue_state = ContinueState::Ready;
                        return self.reconciler.send(Message::ReadyToConfirm(route));
                    }

                    Ok(ContinueOutcome::NeedsAcknowledgement(warning)) => {
                        if state.is_selected(*warning.fee_rate) {
                            state.pending_warning = Some(warning.fee_rate.clone());
                            self.reconciler.send(Message::FeeWarning(warning));
                        }

                        return;
                    }

                    Err(error) => {
                        warn!("unable to build the replacement for {}: {error:?}", self.txid);
                        let mut messages = vec![Message::ContinueFailed(error.user_message())];

                        if let FeeBumpError::Blocked(blocker) = error {
                            state.sheet = Sheet::Unavailable(FeeBumpUnavailable::Blocked(blocker));
                            state.selected = None;
                            messages.push(Message::UpdateStatus(state.sheet.status()));
                        }

                        return self.reconciler.send(messages);
                    }
                }
            }

            self.load_options(true).await;
        });
    }

    /// Builds the replacement and picks the route that signs it, the way a new send would
    ///
    /// Stops short of signing when the replacement's fee needs a warning the user hasn't accepted
    async fn confirm_route(
        &self,
        selected: &FeeRateOptionWithTotalFee,
        quoted: Option<FeePreview>,
        acknowledged: Option<FeeWarningLevel>,
        basis: &PaymentBasis,
    ) -> Result<ContinueOutcome, FeeBumpError> {
        let fee_rate = selected.fee_rate;
        let (details, current) =
            self.wallet_manager.confirm_fee_bump_with_basis(self.txid, fee_rate).await?;
        let details = Arc::new(details);
        let context = self
            .wallet_manager
            .fee_bump_context(details.clone())
            .await
            .ok_or(FeeBumpBlocker::Replaced)?;
        if current != *basis
            || selected.total_fee != Some(details.fee_total)
            || !quoted.is_some_and(|preview| {
                preview.context == context && preview.fee == details.fee_total
            })
        {
            send!(self.wallet_manager.actor.cancel_txn(details.psbt.0.unsigned_tx.clone()));
            return Ok(ContinueOutcome::QuoteChanged);
        }

        let amount = context.child.as_ref().map_or(details.sending_amount, |child| *child.amount);
        if let Some(warning) = FeeBumpFeeWarning::check(
            fee_rate,
            details.fee_total,
            amount,
            acknowledged,
            context.child.is_some(),
        ) {
            send!(self.wallet_manager.actor.cancel_txn(details.psbt.0.unsigned_tx.clone()));
            return Ok(ContinueOutcome::NeedsAcknowledgement(warning));
        }

        let fee_bump = Some(context);
        let metadata = self.wallet_manager.current_metadata();
        let route = match metadata.wallet_type {
            WalletType::Hot => {
                RouteFactory::new().send_confirm(metadata.id, details, None, fee_bump)
            }

            // the export screen signs a saved draft, which the replacement must be too, and the
            // signed transaction comes back to the confirm screen through that draft
            WalletType::Cold | WalletType::XpubOnly => {
                self.wallet_manager.ensure_active()?;
                self.wallet_manager
                    .save_unsigned_transaction_internal(details.clone(), fee_bump)?;
                RouteFactory::new().send_hardware_export(metadata.id, details)
            }

            WalletType::WatchOnly => return Err(FeeBumpBlocker::WatchOnly.into()),
        };

        Ok(ContinueOutcome::Ready(route))
    }
}

/// Medium when the wallet can pay it, as a new send starts, else the cheapest rate it can pay
fn default_selection(fee_options: &FeeRateOptionsWithTotalFee) -> Arc<FeeRateOptionWithTotalFee> {
    [fee_options.medium, fee_options.slow]
        .into_iter()
        .chain(fee_options.custom)
        .find(|option| option.total_fee.is_some())
        .map_or_else(|| Arc::new(fee_options.medium), Arc::new)
}

/// The fee server's current rates, or none when it can't be reached
async fn network_fee_rate_options() -> Option<FeeRateOptions> {
    let fees = FEE_CLIENT
        .fetch_and_get_fees()
        .await
        .inspect_err(|error| warn!("unable to fetch fee rates for a fee bump: {error}"))
        .ok()?;

    fees.fee_rate_options()
        .inspect_err(|error| warn!("ignoring invalid fee rates for a fee bump: {error}"))
        .ok()
}

/// Raises every network rate to at least `minimum`
///
/// A replacement under the minimum would be refused, so a rate the network calls fast can still
/// be raised when the original already paid more
fn raised_to(base: FeeRateOptions, minimum: FeeRate) -> FeeRateOptions {
    let raise = |option: FeeRateOption| FeeRateOption {
        fee_speed: option.fee_speed,
        fee_rate: option.fee_rate.max(minimum),
    };

    FeeRateOptions { fast: raise(base.fast), medium: raise(base.medium), slow: raise(base.slow) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn warning(fee: u64, amount: u64, acknowledged: Option<FeeWarningLevel>) -> Option<String> {
        let fee_rate = FeeRate::from_sat_per_vb(10.0);
        let warning = FeeBumpFeeWarning::check(
            fee_rate,
            Amount::from_sat(fee),
            Amount::from_sat(amount),
            acknowledged,
            false,
        );

        warning.map(|warning| format!("{:?}: {}", warning.level, warning.message))
    }

    #[test]
    fn a_high_replacement_fee_asks_once_per_level() {
        // under 5% of the amount sent needs no warning
        assert_eq!(warning(400, 10_000, None), None);

        assert_eq!(
            warning(600, 10_000, None).as_deref(),
            Some("High: The new network fee is 6% of the amount you are sending.")
        );
        assert_eq!(warning(600, 10_000, Some(FeeWarningLevel::High)), None);

        // accepting a high fee doesn't cover a very high one, but the reverse holds
        let very_high = warning(2_500, 10_000, Some(FeeWarningLevel::High)).unwrap();
        assert!(very_high.starts_with("VeryHigh: The new network fee is 25% of the amount"));
        assert_eq!(warning(600, 10_000, Some(FeeWarningLevel::VeryHigh)), None);

        // nothing sent outside the wallet leaves no share to warn about
        assert_eq!(warning(600, 0, None), None);
    }

    #[test]
    fn a_late_custom_quote_cannot_change_the_rate_being_built() {
        let option = |rate| {
            Arc::new(FeeRateOptionWithTotalFee {
                fee_speed: FeeSpeed::Custom { duration_mins: 10 },
                fee_rate: FeeRate::from_sat_per_vb(rate),
                total_fee: Some(Amount::from_sat(2_500)),
            })
        };

        let mut state = State {
            sheet: Sheet::Loading,
            pending_warning: None,
            selected: Some(option(10.0)),
            continue_state: ContinueState::Building,
            acknowledged_fee_warning: None,
        };

        state.select(option(20.0));
        assert!(state.is_selected(FeeRate::from_sat_per_vb(10.0)));

        state.continue_state = ContinueState::Idle;
        state.select(option(20.0));
        assert!(state.is_selected(FeeRate::from_sat_per_vb(20.0)));
    }

    #[test]
    fn accepting_a_warning_for_another_rate_approves_nothing() {
        let selected_rate = FeeRate::from_sat_per_vb(10.0);
        let option = FeeRateOptionWithTotalFee {
            fee_speed: FeeSpeed::Custom { duration_mins: 10 },
            fee_rate: selected_rate,
            total_fee: Some(Amount::from_sat(2_500)),
        };

        let mut state = State {
            sheet: Sheet::Loading,
            selected: Some(Arc::new(option)),
            continue_state: ContinueState::Idle,
            pending_warning: None,
            acknowledged_fee_warning: None,
        };

        let warn_at = |sat_per_vb| {
            let fee_rate = FeeRate::from_sat_per_vb(sat_per_vb);
            FeeBumpFeeWarning::check(
                fee_rate,
                Amount::from_sat(2_500),
                Amount::from_sat(10_000),
                None,
                false,
            )
            .unwrap()
        };

        let current = warn_at(10.0);
        state.pending_warning = Some(current.fee_rate.clone());
        assert!(!state.acknowledge(&warn_at(10.0)));

        // a warning from a build at the rate the user just moved away from
        assert!(!state.acknowledge(&warn_at(5.0)));
        assert_eq!(state.acknowledged_fee_warning, None);

        assert!(state.acknowledge(&current));
        assert_eq!(state.acknowledged_fee_warning, Some(FeeWarningLevel::VeryHigh));
    }
}
