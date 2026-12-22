use std::sync::Arc;

use act_zero::send;
use bitcoin::Transaction;

use crate::{
    app::AppAction,
    database::unsigned_transactions::DraftId,
    manager::{
        deferred_dispatch::DeferredDispatch,
        wallet_manager::{
            DraftSave, RustWalletManager,
            payjoin::{PayjoinFeeContribution, PayjoinIntent},
        },
    },
    router::{RouteFactory, UnsignedPaymentMode},
    transaction::{FeeRate, TxId},
    wallet::{Address, metadata::WalletType},
};
use cove_types::{amount::Amount, confirm::ConfirmDetails, fees::FeeRateOptionWithTotalFee};
use tokio::sync::OwnedMutexGuard;
use tracing::{debug, warn};

use super::{
    CoinControlMode, EnterMode, Message, RustSendFlowManager, SendFlowAlertState, SendFlowError,
    amount_input::MaxTrigger,
    state::{FeeRequest, SendFlowManagerState, WarningFee},
    validation::AmountAlert,
};

/// A hot Payjoin build owns its change until it reaches confirmation
struct PayjoinChange<'a> {
    wallet: &'a RustWalletManager,
    transaction: Option<&'a Transaction>,
}

impl<'a> PayjoinChange<'a> {
    fn new(wallet: &'a RustWalletManager, details: &'a ConfirmDetails) -> Self {
        Self { wallet, transaction: Some(&details.psbt.0.unsigned_tx) }
    }

    fn keep_for_confirmation(mut self) {
        self.transaction = None;
    }
}

impl Drop for PayjoinChange<'_> {
    fn drop(&mut self) {
        if let Some(transaction) = self.transaction {
            let discarded = transaction.clone();
            send!(self.wallet.actor.cancel_txn(discarded));
        }
    }
}

/// What a send spends, so Max is never built as a plain amount that can leave coins or change
#[derive(Debug, Clone, PartialEq)]
enum Spend {
    /// The wallet picks the coins that pay this amount
    Amount(Amount),

    /// Every coin the wallet may spend, which leaves this amount after this fee
    Max { amount: Amount, fee: Amount },

    /// Only the coins the user picked
    Coins { mode: CoinControlMode, amount: Amount },
}

/// What a send built its hardware draft from, so Next can tell whether the send changed since
#[derive(Debug, Clone, PartialEq)]
struct DraftRequest {
    spend: Spend,
    address: Arc<Address>,
    fee_rate: FeeRate,
}

#[derive(Debug)]
enum DraftOwnership {
    Owned(DraftId),
    Shared,
}

/// A send may reopen any draft it showed, but only replace one it created
#[derive(Debug)]
pub(crate) struct SessionDraft {
    request: DraftRequest,
    tx_id: TxId,
    ownership: DraftOwnership,
}

#[derive(Clone)]
struct FinalizeSnapshot {
    spend: Spend,
    address: Arc<Address>,
    selected_fee_rate: Arc<FeeRateOptionWithTotalFee>,
}

impl Spend {
    /// What the send screen shows, `None` while it has no amount
    fn current(state: &SendFlowManagerState) -> Option<Self> {
        let amount = Amount::from_sat(state.amount_sats?);
        let max = state.max_selected.as_ref().filter(|max| *max.amount == amount);

        Some(match &state.mode {
            EnterMode::CoinControl(mode) => Self::Coins { mode: mode.clone(), amount },
            EnterMode::SetAmount => match max {
                Some(max) => Self::Max { amount, fee: max.fee },
                None => Self::Amount(amount),
            },
        })
    }

    const fn amount(&self) -> Amount {
        match self {
            Self::Amount(amount) | Self::Max { amount, .. } | Self::Coins { amount, .. } => *amount,
        }
    }

    /// Whether the wallet's coins or locks changed since the Max shown was drained
    fn is_outdated_max(&self, built: &ConfirmDetails) -> bool {
        // coins worth exactly their own input fee change the fee and not the amount
        matches!(self, Self::Max { amount, fee }
            if *amount != built.sending_amount || *fee != built.fee_total)
    }
}

impl RustSendFlowManager {
    /// Create the PSBT and everything is valid go to the next screen
    pub(crate) fn finalize_and_go_to_next_screen(self: &Arc<Self>) {
        // one Next at a time, from its first check until the send is built, so a second tap
        // while fees or Max are still being prepared can't build and save another draft
        let Ok(saved_draft) = self.saved_draft.clone().try_lock_owned() else {
            debug!("ignoring Next while the send is still being built");
            return;
        };

        // an immediate Next after an edit must check the new amount and any newly locked coins
        let reprice = {
            let state = self.state.lock();
            matches!(state.fee_pricing, super::state::FeePricing::Repricing { .. })
                .then(|| state.fee_request())
        };
        if let Some(request) = reprice {
            let me = self.clone();
            cove_tokio::task::spawn(async move {
                me.get_or_update_fee_rate_options().await;
                if me.state.lock().fee_request() == request {
                    me.finalize_holding(saved_draft);
                }
            });
            return;
        }

        self.finalize_holding(saved_draft);
    }

    fn finalize_holding(self: &Arc<Self>, saved_draft: OwnedMutexGuard<Option<SessionDraft>>) {
        if !self.validate_amount_internal(AmountAlert::Shown)
            || !self.validate_address_internal(true)
        {
            return;
        }

        // read in one lock, so a Max amount is never paired with a fee rate set after its check
        let (max_is_stale, spend, address, selected_fee_rate, entering_address) = {
            let state = self.state.lock();
            (
                state.max_is_stale(),
                Spend::current(&state),
                state.address.clone(),
                state.fee_selection.as_ref().map(|selection| selection.selected.clone()),
                state.entering_address.clone(),
            )
        };

        // a Max amount drained at an older fee rate or address would be sent as a plain amount
        // with change, so drain again first and finalize with the fresh amount
        if max_is_stale {
            let me = self.clone();
            cove_tokio::task::spawn(
                async move { me.finalize_with_refreshed_max(saved_draft).await },
            );
            return;
        }

        let Some(spend) = spend else {
            return self.send_alert(SendFlowError::InvalidNumber);
        };

        let Some(address) = address else {
            return self.send_alert(SendFlowError::InvalidAddress(entering_address));
        };

        let Some(selected_fee_rate) = selected_fee_rate else {
            return self.send_alert(SendFlowError::UnableToGetFeeRate);
        };

        // a selection with a known total confirms without building a PSBT here, so the floor
        // that build_psbt enforces must also hold before confirming
        if selected_fee_rate.fee_rate.is_below_minimum() {
            return self.send_alert(SendFlowError::FeeRateBelowMinimum);
        }

        let Some(total_fee) = selected_fee_rate.total_fee else {
            let me = self.clone();
            let snapshot = FinalizeSnapshot {
                spend,
                address: address.clone(),
                selected_fee_rate: selected_fee_rate.clone(),
            };
            let address_for_psbt = address.as_ref().clone();
            let fee_rate = selected_fee_rate.fee_rate;
            cove_tokio::task::spawn(async move {
                me.get_or_update_fee_rate_options().await;

                if !me.finalize_snapshot_matches(&snapshot) {
                    return;
                }

                if me.selected_fee_rate().and_then(|fee| fee.total_fee).is_none() {
                    let amount = snapshot.spend.amount();
                    let psbt = me.build_psbt(Some(address_for_psbt), Some(amount), fee_rate).await;
                    if !me.finalize_snapshot_matches(&snapshot) {
                        return;
                    }

                    match psbt {
                        Ok(psbt) => {
                            let total_fee = match psbt.fee() {
                                Ok(total_fee) => total_fee,
                                Err(error) => {
                                    return me
                                        .send_alert_async(SendFlowError::unable_to_get_fee_details(
                                            format!("selected fee total unavailable: {error}"),
                                        ))
                                        .await;
                                }
                            };
                            let mut selected_fee_rate =
                                Arc::unwrap_or_clone(snapshot.selected_fee_rate.clone());
                            selected_fee_rate.total_fee = Some(total_fee);

                            me.continue_with_selected_fee(
                                saved_draft,
                                snapshot.spend.clone(),
                                snapshot.address.clone(),
                                Arc::new(selected_fee_rate),
                                Some(total_fee),
                            );
                            return;
                        }
                        Err(
                            error @ (SendFlowError::SendBelowDustLimit
                            | SendFlowError::InsufficientFunds),
                        ) => {
                            return me.send_alert_async(error).await;
                        }
                        Err(error) => {
                            return me
                                .send_alert_async(SendFlowError::unable_to_get_fee_details(
                                    format!("selected fee total unavailable: {error}"),
                                ))
                                .await;
                        }
                    }
                }

                me.finalize_holding(saved_draft);
            });
            return;
        };

        self.continue_with_selected_fee(
            saved_draft,
            spend,
            address,
            selected_fee_rate,
            Some(total_fee),
        );
    }

    fn continue_with_selected_fee(
        self: &Arc<Self>,
        mut saved_draft: OwnedMutexGuard<Option<SessionDraft>>,
        spend: Spend,
        address: Arc<Address>,
        selected_fee_rate: Arc<FeeRateOptionWithTotalFee>,
        total_fee: Option<Amount>,
    ) {
        let amount_sats = spend.amount().to_sat();
        if self.total_fee_blocks_send(amount_sats, total_fee) {
            return self.send_alert(SendFlowAlertState::FeeTooHigh);
        }

        self.update_selected_fee_total_if_current(selected_fee_rate.clone());

        let (wallet_type, wallet_id, payjoin, fee_request) = {
            let state = self.state.lock();
            (
                state.wallet.wallet_type,
                state.wallet.id.clone(),
                state.payjoin.clone(),
                state.fee_request(),
            )
        };

        // only a hot Payjoin can add a contribution to the selected fee
        if wallet_type != WalletType::Hot || payjoin.is_none() {
            self.state.lock().set_warning_fee(WarningFee::Selected);
            if let Some(warning) = self.pending_send_warning() {
                return self.reconciler.send(Message::SetAlert(warning));
            }

            self.reconciler.send(Message::UpdateFocusField(None));
        }

        let me = self.clone();
        let is_hardware = matches!(wallet_type, WalletType::Cold | WalletType::XpubOnly);
        let request = DraftRequest { spend, address, fee_rate: selected_fee_rate.fee_rate };

        cove_tokio::task::spawn(async move {
            // Back then Next with the send unchanged reopens its draft, so a signature for the
            // transaction already exported still imports
            let reopened = match saved_draft.as_ref().filter(|draft| draft.request == request) {
                Some(draft) => match me.wallet_manager.reopen_draft(draft.tx_id).await {
                    Ok(details) => details.map(Arc::new),
                    Err(error) => return me.send_alert_async(SendFlowError::from(error)).await,
                },
                None => None,
            };

            let details = match reopened {
                Some(details) => details,
                None => {
                    let details = match me.build_send(&request).await {
                        Ok(details) => Arc::new(details),
                        Err(error) => return me.send_alert_async(error).await,
                    };

                    // approve the Max the wallet can send now rather than an amount never shown
                    if request.spend.is_outdated_max(&details) {
                        return me.finalize_with_refreshed_max(saved_draft).await;
                    }

                    // the checks above ran on the quote, and other coins can cost more to spend
                    if selected_fee_rate.total_fee.is_none_or(|checked| details.fee_total > checked)
                    {
                        return me
                            .check_raised_fee(
                                saved_draft,
                                request,
                                selected_fee_rate,
                                &fee_request,
                                &details,
                            )
                            .await;
                    }

                    if is_hardware
                        && me
                            .save_hardware_draft(&mut saved_draft, request, details.clone())
                            .await
                            .is_err()
                    {
                        return;
                    }

                    details
                }
            };

            // update the route send the frontend to the proper next screen
            let next_route = match wallet_type {
                // only a hot wallet signs in the app, so only it can answer a receiver's proposal;
                // parsing keeps only a BIP 77 v2 endpoint, so a BIP 78 request is paid normally
                WalletType::Hot => {
                    let mode = match payjoin {
                        Some(payjoin) => {
                            let change = PayjoinChange::new(&me.wallet_manager, &details);

                            // fixed now, so the confirm screen shows exactly what is offered
                            let fee_contribution = match me
                                .wallet_manager
                                .payjoin_fee_contribution(details.clone())
                                .await
                            {
                                Ok(fee_contribution) => fee_contribution,
                                Err(error) => {
                                    let error = SendFlowError::from(error);
                                    return me.send_alert_async(error).await;
                                }
                            };

                            let maximum = fee_contribution
                                .as_ref()
                                .map_or(details.fee_total, PayjoinFeeContribution::max_fee_total);

                            let warning = {
                                let mut state = me.state.lock();
                                if state.fee_request() != fee_request
                                    || state
                                        .fee_selection
                                        .as_ref()
                                        .map(|selection| selection.selected.as_ref())
                                        != Some(selected_fee_rate.as_ref())
                                {
                                    return;
                                }

                                state.set_warning_fee(WarningFee::Payjoin(maximum));
                                Self::warning_for(&state)
                            };

                            if me.total_fee_blocks_send(amount_sats, Some(maximum)) {
                                return me.send_alert_async(SendFlowAlertState::FeeTooHigh).await;
                            }

                            if let Some(warning) = warning {
                                return me.send_alert_async(warning).await;
                            }

                            me.reconciler.send(Message::UpdateFocusField(None));

                            change.keep_for_confirmation();
                            let intent = PayjoinIntent::new(payjoin.endpoint, fee_contribution);
                            UnsignedPaymentMode::Payjoin { intent }
                        }
                        None => UnsignedPaymentMode::Standard,
                    };

                    RouteFactory::new().send_confirm(wallet_id, details, mode, None)
                }
                WalletType::Cold | WalletType::XpubOnly => {
                    RouteFactory::new().send_hardware_export(wallet_id, details)
                }
                WalletType::WatchOnly => {
                    return me
                        .send_alert_async(SendFlowError::unable_to_build_txn("watch only"))
                        .await;
                }
            };

            let mut deferred = DeferredDispatch::<AppAction>::new();
            deferred.queue(AppAction::PushRoute(next_route));
        });
    }

    /// Runs the fee checks and warnings again on the higher fee a built send pays, unless the user
    /// changed the send meanwhile
    async fn check_raised_fee(
        self: &Arc<Self>,
        saved_draft: OwnedMutexGuard<Option<SessionDraft>>,
        request: DraftRequest,
        checked: Arc<FeeRateOptionWithTotalFee>,
        fee_request: &FeeRequest,
        built: &ConfirmDetails,
    ) {
        send!(self.wallet_manager.actor.cancel_txn(built.psbt.0.unsigned_tx.clone()));

        // the coins that raised the fee can also take it past the balance this screen loaded
        self.get_wallet_balance().await;

        let raised = Arc::new(FeeRateOptionWithTotalFee {
            total_fee: Some(built.fee_total),
            ..Arc::unwrap_or_clone(checked.clone())
        });

        let is_current = self.update_state(|state, sender| {
            if state.fee_request() != *fee_request {
                return false;
            }

            let Some(selection) = &mut state.fee_selection else { return false };
            if selection.selected != checked {
                return false;
            }

            selection.selected = raised.clone();
            sender.queue(Message::UpdateFeeSelection(selection.clone()));

            // Send Anyway answered a warning about a lower fee
            state.clear_warning_acknowledgements();
            true
        });

        if is_current {
            let DraftRequest { spend, address, .. } = request;
            self.continue_with_selected_fee(
                saved_draft,
                spend,
                address,
                raised,
                Some(built.fee_total),
            );
        }
    }

    /// Drains Max again after its rate, address or coins changed, then goes on with the new amount
    async fn finalize_with_refreshed_max(
        self: &Arc<Self>,
        saved_draft: OwnedMutexGuard<Option<SessionDraft>>,
    ) {
        // new coins can take Max past the balance this screen loaded
        self.get_wallet_balance().await;

        match self.drain_max_send(MaxTrigger::Refresh).await {
            Ok(Some(_)) => self.finalize_holding(saved_draft),

            // the user cleared Max meanwhile, so the next Next sends what they entered
            Ok(None) => {}
            Err(error) => self.report_max_send_error(Err(error)),
        }
    }

    async fn build_send(&self, request: &DraftRequest) -> Result<ConfirmDetails, SendFlowError> {
        let DraftRequest { spend, address, fee_rate } = request.clone();
        let confirm_details = match spend {
            Spend::Amount(amount) => {
                self.wallet_manager.confirm_txn(amount, address, fee_rate).await
            }
            Spend::Max { .. } => self.wallet_manager.confirm_max_txn(address, fee_rate).await,
            Spend::Coins { mode, amount } => {
                let amount = if mode.is_max_selected { mode.max_send() } else { amount };

                self.wallet_manager
                    .confirm_manual_txn(mode.outpoints(), amount, address, fee_rate)
                    .await
            }
        };

        confirm_details.map_err(SendFlowError::from)
    }

    /// Saves the send for a hardware wallet to sign, replacing the draft an earlier Next saved,
    /// so going back and changing the send leaves one draft rather than one per build
    async fn save_hardware_draft(
        self: &Arc<Self>,
        saved_draft: &mut Option<SessionDraft>,
        request: DraftRequest,
        details: Arc<ConfirmDetails>,
    ) -> Result<(), ()> {
        let tx_id = details.psbt.tx_id();
        let save = match self.wallet_manager.save_draft(details.clone()) {
            Ok(save) => save,
            Err(error) => {
                let abandoned = details.psbt.0.unsigned_tx.clone();
                send!(self.wallet_manager.actor.cancel_txn(abandoned));
                let error = SendFlowError::unable_to_save_unsigned_transaction(error);
                self.send_alert_async(error).await;
                return Err(());
            }
        };

        let previous = saved_draft.as_ref().and_then(|draft| match draft.ownership {
            DraftOwnership::Owned(id) => Some((draft.tx_id, id)),
            DraftOwnership::Shared => None,
        });

        let ownership = match save {
            DraftSave::New(id) => DraftOwnership::Owned(id),
            DraftSave::Existing(Some(id)) if previous == Some((tx_id, id)) => {
                DraftOwnership::Owned(id)
            }
            DraftSave::Existing(_) => DraftOwnership::Shared,
        };

        *saved_draft = Some(SessionDraft { request, tx_id, ownership });

        if let Some((replaced, id)) = previous.filter(|(old, _)| *old != tx_id)
            && let Err(error) =
                self.wallet_manager.delete_replaced_unsigned_transaction(replaced, id)
        {
            warn!("failed to delete the draft a rebuilt send replaced: {error}");
        }

        Ok(())
    }

    fn finalize_snapshot_matches(&self, snapshot: &FinalizeSnapshot) -> bool {
        let (spend, address, selected_fee_rate) = {
            let state = self.state.lock();
            let selected_fee_rate =
                state.fee_selection.as_ref().map(|selection| selection.selected.clone());

            (Spend::current(&state), state.address.clone(), selected_fee_rate)
        };

        if spend.as_ref() != Some(&snapshot.spend) {
            return false;
        }

        if address.as_deref() != Some(snapshot.address.as_ref()) {
            return false;
        }

        selected_fee_rate.as_deref().is_some_and(|current| {
            current.fee_speed == snapshot.selected_fee_rate.fee_speed
                && current.fee_rate == snapshot.selected_fee_rate.fee_rate
        })
    }

    fn total_fee_blocks_send(&self, amount_sats: u64, total_fee: Option<Amount>) -> bool {
        let Some(total_fee) = total_fee else {
            return false;
        };

        if total_fee.as_sats() > amount_sats {
            return true;
        }

        let mode = self.state.lock().mode.clone();
        let EnterMode::CoinControl(coin_control) = mode else {
            return false;
        };

        total_fee.as_sats() >= coin_control.max_send().as_sats()
    }

    fn update_selected_fee_total_if_current(
        self: &Arc<Self>,
        selected_fee_rate: Arc<FeeRateOptionWithTotalFee>,
    ) {
        let Some(total_fee) = selected_fee_rate.total_fee else {
            return;
        };

        let mut state = self.state.lock();
        let Some(selection) = &mut state.fee_selection else {
            return;
        };

        let current = &selection.selected;
        if current.fee_speed == selected_fee_rate.fee_speed
            && current.fee_rate == selected_fee_rate.fee_rate
            && current.total_fee != Some(total_fee)
        {
            selection.selected = selected_fee_rate;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cove_types::fees::{
        FeeRateOption, FeeRateOptionWithTotalFee, FeeRateOptions, FeeRateOptionsWithTotalFee,
        FeeSpeed,
    };

    use crate::{
        manager::{deferred_sender::SingleOrMany, wallet_manager::RustWalletManager},
        wallet::Address,
    };

    use super::super::{FeeSelection, RustSendFlowManager, SendFlowAlertState, SendFlowWarning};
    use super::*;

    fn manager_for_finalize() -> Arc<RustSendFlowManager> {
        crate::database::test_support::init_test_database();
        crate::test_support::ensure_tokio_runtime();

        let wallet_manager = Arc::new(RustWalletManager::preview_new_wallet());
        RustSendFlowManager::with_wallet(wallet_manager, Arc::default())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discarding_a_payjoin_build_keeps_the_newer_reservation() {
        use crate::manager::wallet_manager::test_support::funded_preview_wallet_manager;
        use act_zero::call;

        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::test_support::ensure_tokio_runtime();
        crate::test_support::init_test_keychain();
        crate::database::test_support::init_test_database();
        let wallet = funded_preview_wallet_manager(&[100_000]);
        let address = Arc::new(Address::preview_new());
        let rate = FeeRate::from_sat_per_vb(2.0);
        let first =
            wallet.confirm_txn(Amount::from_sat(40_000), address.clone(), rate).await.unwrap();

        {
            let _abandoned = PayjoinChange::new(&wallet, &first);
            let second = wallet.confirm_txn(Amount::from_sat(45_000), address, rate).await.unwrap();
            PayjoinChange::new(&wallet, &second).keep_for_confirmation();
            assert_eq!(call!(wallet.actor.reserved_change_for_test()).await.unwrap(), [0, 1]);
        }

        assert_eq!(call!(wallet.actor.reserved_change_for_test()).await.unwrap(), [1]);
    }

    #[test]
    fn payjoin_fee_limit_includes_the_offer_at_each_boundary() {
        use super::super::{FeeShare, FeeWarningLevel};

        let manager = manager_for_finalize();
        let maximum = Amount::from_sat(1_410 + 680);
        assert!(!manager.total_fee_blocks_send(1_800, Some(Amount::from_sat(1_410))));
        assert!(manager.total_fee_blocks_send(1_800, Some(maximum)));
        assert!(!manager.total_fee_blocks_send(2_090, Some(maximum)));
        let warning = |amount| FeeShare::of(maximum.as_sats(), amount).unwrap().warning_level();
        assert_eq!(warning(10_450), Some(FeeWarningLevel::VeryHigh));
        assert_eq!(warning(10_451), Some(FeeWarningLevel::High));
        assert_eq!(warning(41_800), Some(FeeWarningLevel::High));
        assert_eq!(warning(41_801), None);
    }

    fn selected_fee_without_total() -> FeeRateOptionWithTotalFee {
        let fee_option = FeeRateOption::new(FeeSpeed::Custom { duration_mins: 10 }, 1.0);
        FeeRateOptionWithTotalFee::without_total(fee_option)
    }

    fn finalize_snapshot(
        address: Arc<Address>,
        selected_fee_rate: Arc<FeeRateOptionWithTotalFee>,
    ) -> FinalizeSnapshot {
        FinalizeSnapshot {
            spend: Spend::Amount(Amount::from_sat(10_000)),
            address,
            selected_fee_rate,
        }
    }

    fn set_finalize_snapshot_state(
        manager: &RustSendFlowManager,
        address: Arc<Address>,
        selected_fee_rate: Arc<FeeRateOptionWithTotalFee>,
    ) {
        let options =
            FeeRateOptionsWithTotalFee::without_totals(FeeRateOptions::_ffi_preview_new());
        let mut state = manager.state.lock();
        state.amount_sats = Some(10_000);
        state.unlocked_spendable_sats = Some(50_000);
        state.address = Some(address);
        state.fee_selection = Some(FeeSelection::new(Arc::new(options), selected_fee_rate));
    }

    #[test]
    fn finalize_snapshot_allows_selected_fee_total_to_populate() {
        let manager = manager_for_finalize();
        let address = Arc::new(Address::preview_new());
        let selected_fee_rate = Arc::new(selected_fee_without_total());
        let snapshot = finalize_snapshot(address.clone(), selected_fee_rate.clone());
        set_finalize_snapshot_state(&manager, address, selected_fee_rate);

        let mut selected_with_total = selected_fee_without_total();
        selected_with_total.total_fee = Some(Amount::from_sat(2_000));
        manager.state.lock().fee_selection = Some(FeeSelection::new(
            Arc::new(
                FeeRateOptionsWithTotalFee::without_totals(FeeRateOptions::_ffi_preview_new()),
            ),
            Arc::new(selected_with_total),
        ));

        assert!(manager.finalize_snapshot_matches(&snapshot));
    }

    #[test]
    fn finalize_snapshot_rejects_changed_amount() {
        let manager = manager_for_finalize();
        let address = Arc::new(Address::preview_new());
        let selected_fee_rate = Arc::new(selected_fee_without_total());
        let snapshot = finalize_snapshot(address.clone(), selected_fee_rate.clone());
        set_finalize_snapshot_state(&manager, address, selected_fee_rate);

        manager.state.lock().amount_sats = Some(20_000);

        assert!(!manager.finalize_snapshot_matches(&snapshot));
    }

    #[test]
    fn finalize_snapshot_rejects_changed_fee_choice() {
        let manager = manager_for_finalize();
        let address = Arc::new(Address::preview_new());
        let selected_fee_rate = Arc::new(selected_fee_without_total());
        let snapshot = finalize_snapshot(address.clone(), selected_fee_rate.clone());
        set_finalize_snapshot_state(&manager, address, selected_fee_rate);

        let fee_option = FeeRateOption::new(FeeSpeed::Custom { duration_mins: 20 }, 2.0);
        let selected = Arc::new(FeeRateOptionWithTotalFee::without_total(fee_option));
        let options =
            FeeRateOptionsWithTotalFee::without_totals(FeeRateOptions::_ffi_preview_new());
        manager.state.lock().fee_selection = Some(FeeSelection::new(Arc::new(options), selected));

        assert!(!manager.finalize_snapshot_matches(&snapshot));
    }

    #[test]
    fn fallback_total_fee_populates_selected_fee_before_warning_detection() {
        let manager = manager_for_finalize();
        let address = Arc::new(Address::preview_new());
        let selected = selected_fee_without_total();
        {
            let options =
                FeeRateOptionsWithTotalFee::without_totals(FeeRateOptions::_ffi_preview_new());
            let mut state = manager.state.lock();
            state.amount_sats = Some(10_000);
            state.unlocked_spendable_sats = Some(50_000);
            state.address = Some(address.clone());
            state.fee_selection = Some(FeeSelection::new(Arc::new(options), Arc::new(selected)));
        }

        let total_fee = Amount::from_sat(2_000);
        let mut selected = selected_fee_without_total();
        selected.total_fee = Some(total_fee);

        let saved_draft = manager.saved_draft.clone().try_lock_owned().unwrap();
        manager.continue_with_selected_fee(
            saved_draft,
            Spend::Amount(Amount::from_sat(10_000)),
            address,
            Arc::new(selected),
            Some(total_fee),
        );

        let message = manager.reconciler.receiver().try_recv().expect("warning is reconciled");
        let SingleOrMany::Single(message) = message else {
            panic!("expected a single reconcile message");
        };

        assert!(matches!(
            message,
            super::super::SendFlowManagerReconcileMessage::SetAlert(SendFlowAlertState::Warning(
                SendFlowWarning::VeryHighFee { .. }
            ))
        ));

        assert_eq!(manager.selected_fee_rate().and_then(|fee| fee.total_fee), Some(total_fee));
    }
}
