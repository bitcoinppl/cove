use std::sync::Arc;

use cove_types::address::{Address, AddressWithNetwork, PayJoinParams};
use tracing::{debug, warn};

use super::{
    Message, RustSendFlowManager, SendFlowError, SetAmountFocusField, state::RecipientDropped,
    validation::AmountAlert,
};
use crate::{
    manager::deferred_sender::DeferredSender,
    transfer_destination::{
        ReservedTransferAddress, TransferAddressError, TransferRecipient, reserve_transfer_address,
    },
    wallet::metadata::WalletId,
};

/// Where a payment request reached the send screen from, which decides how its amount is checked
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaymentRequestOrigin {
    /// The request Send opened with: the balance may still be loading, so its amount is checked
    /// quietly here and the screen checks it once it shows
    Opened,

    /// Scanned in the send screen: an amount it carries alerts once the fee total lands, so an
    /// amount that fits the balance alone but not with the fee still alerts
    Scanned,
}

impl PaymentRequestOrigin {
    const fn amount_alert(self, took_amount: bool) -> AmountAlert {
        match self {
            Self::Opened => AmountAlert::Silent,
            Self::Scanned => AmountAlert::shown_once_fee_loads_if(took_amount),
        }
    }
}

impl RustSendFlowManager {
    /// Point the send at `address`; every change to the send's address goes through here
    ///
    /// A different address clears the warnings the user acknowledged for the old one and starts
    /// checking whether the new one is the user's own. The caller tells the apps when the picked
    /// wallet was dropped, so the message stays in order with its own
    pub(crate) fn replace_address(
        self: &Arc<Self>,
        address: Option<Arc<Address>>,
        payjoin: Option<PayJoinParams>,
        sender: &mut DeferredSender<Message>,
    ) -> RecipientDropped {
        let (needs_check, dropped) = {
            let mut state = self.state.lock();
            let changed = state.address != address;
            let dropped = state.set_address(address.clone(), payjoin);
            if let Some(selection) = state.invalidate_stale_quote() {
                sender.queue(Message::UpdateFeeSelection(selection));
            }

            // a wallet picked from Send between wallets shows on its own card, which already names
            // it, so the apps hide its note and there is nothing to look up
            (changed && state.transfer_recipient.is_none(), dropped)
        };

        if let Some(address) = address.filter(|_| needs_check) {
            self.check_address_ownership(address);
        }

        dropped
    }

    /// Called when the user types or pastes into the address field.
    /// Handles plain addresses and full bitcoin: URIs (extracts amount if present).
    pub(crate) fn handle_entering_address_changed(self: &Arc<Self>, address: String) {
        // only the length, since a mistaken paste can be a recovery phrase
        debug!("handle_entering_address_changed: {} chars", address.len());

        let mut sender = self.reconciler.deferred_sender();

        self.state.lock().entering_address = address.clone();

        let network = self.state.lock().wallet.network;
        let parsed = AddressWithNetwork::try_new(&address).ok();
        let parsed = parsed
            .filter(|address_with_network| address_with_network.is_valid_for_network(network));

        // if input was a URI, show just the address in the text field
        if let Some(address_with_network) = &parsed {
            let clean = address_with_network.address.to_string();
            if clean != address {
                self.state.lock().entering_address = clean.clone();
                sender.queue(Message::UpdateEnteringAddress(clean));
            }
        }

        let is_coin_control = self.state.lock().mode.is_coin_control();
        if let Some(amount) =
            parsed.as_ref().and_then(|address_with_network| address_with_network.amount)
            && !is_coin_control
        {
            let max_was_selected = self.state.lock().max_selected.take().is_some();
            if max_was_selected {
                sender.queue(Message::UnsetMaxSelected);
            }
            self.handle_amount_changed(amount);
        }

        let payjoin =
            parsed.as_ref().and_then(|address_with_network| address_with_network.payjoin.clone());
        let address = parsed.map(|address_with_network| Arc::new(address_with_network.address));
        let dropped = self.replace_address(address.clone(), payjoin, &mut sender);
        sender.queue(Message::UpdateAddress(address));
        if dropped == RecipientDropped::Yes {
            sender.queue(Message::UpdateTransferRecipient(None));
        }

        // if both address and amount are valid, then clear the focus field, if amount is invalid, then focus on amount
        if self.validate_address_internal(false) {
            let focus_field = if self.validate_amount_internal(AmountAlert::Silent) {
                None
            } else {
                Some(SetAmountFocusField::Amount)
            };

            self.state.lock().focus_field = focus_field;
            sender.queue(Message::UpdateFocusField(focus_field));
        }

        // when we have a valid address, use that to get the fee rate options
        let me = self.clone();
        if self.state.lock().has_current_estimate() {
            return;
        }
        let is_max_selected = self.state.lock().max_selected.is_some();
        cove_tokio::task::spawn(async move {
            me.get_or_update_fee_rate_options().await;

            if is_max_selected {
                me.refresh_max_send_report_error().await;
            }
        });
    }

    pub(crate) fn clear_address(self: &Arc<Self>) {
        let mut sender = self.reconciler.deferred_sender();
        let dropped = self.replace_address(None, None, &mut sender);
        sender.queue(Message::UpdateAddress(None));
        if dropped == RecipientDropped::Yes {
            sender.queue(Message::UpdateTransferRecipient(None));
        }

        self.state.lock().entering_address = String::new();
        if !self.state.lock().has_current_estimate() {
            self.schedule_fee_rate_update();
        }
        sender.queue(Message::UpdateEnteringAddress(String::new()));
    }

    /// Pay a payment request scanned in the send screen or passed in when it opened
    pub(crate) fn handle_payment_request(
        self: &Arc<Self>,
        request: &AddressWithNetwork,
        origin: PaymentRequestOrigin,
    ) {
        if let Err(error) = self.check_request_network(request) {
            return self.send_alert(error);
        }

        let mut sender = self.reconciler.deferred_sender();
        {
            let mut state = self.state.lock();
            state.amount_check_awaiting_fee = None;
        }

        let took_amount = self.apply_payment_request(request, &mut sender);
        let amount_alert = origin.amount_alert(took_amount);

        // go to the amount field while it still needs one, and leave the fields once both are set
        if self.validate_address_internal(false) {
            let focus_field = if self.validate_amount_internal(amount_alert) {
                None
            } else {
                Some(SetAmountFocusField::Amount)
            };

            self.state.lock().focus_field = focus_field;
            sender.queue(Message::UpdateFocusField(focus_field));
        }

        // a new address changes the fee, and a new amount can change a Max send
        let me = self.clone();
        if self.state.lock().has_current_estimate() {
            return;
        }
        let is_max_selected = self.state.lock().max_selected.is_some();
        cove_tokio::task::spawn(async move {
            me.get_or_update_fee_rate_options().await;
            if is_max_selected {
                me.refresh_max_send_report_error().await;
            }
        });
    }

    /// Fills the address with the next receive address of another of the user's wallets
    ///
    /// Picking the same wallet again while its address is still entered reuses that address,
    /// so going back and forth in the picker doesn't take a new address each time. Runs inside
    /// `dispatch`'s address turn, which already started this pick's generation
    pub(crate) fn select_transfer_destination(self: &Arc<Self>, destination: WalletId) {
        // the wallet manager owns the wallet's metadata, which carries the mode the destinations
        // must share; the send flow state keeps only the wallet's id, network and type
        let source = self.wallet_manager.metadata.read().clone();
        let (generation, reusable) = {
            let state = self.state.lock();
            // the address setter drops a recipient whose address left the field, so one still
            // here is still entered
            let reusable = state
                .transfer_recipient
                .as_ref()
                .filter(|recipient| recipient.wallet_id == destination)
                .map(|recipient| recipient.address.to_string());

            (state.address_generation, reusable)
        };

        if let Some(address) = reusable {
            return self.enter_address(address);
        }

        // the previous recipient must not stay valid while the address is on its way, or Next
        // could confirm a send to it
        self.enter_address(String::new());

        let me = self.clone();
        cove_tokio::task::spawn(async move {
            let reserved = reserve_transfer_address(&source, &destination).await;
            me.finish_transfer_destination(generation, reserved);
        });
    }

    /// Applies a picked wallet's address, or its error, unless another address was entered or
    /// another wallet picked since
    fn finish_transfer_destination(
        self: &Arc<Self>,
        generation: u64,
        reserved: Result<ReservedTransferAddress, TransferAddressError>,
    ) {
        let address_entry = self.address_entry.clone();
        let _address_turn = address_entry.lock();

        if self.state.lock().address_generation != generation {
            debug!("dropping a transfer address the user moved on from");
            return;
        }

        let reserved = match reserved {
            Ok(reserved) => reserved,
            Err(error) => {
                warn!("unable to reserve a transfer address: {error}");
                return self.send_alert(error.alert());
            }
        };

        // set before the address goes in, so the address setter sees the recipient's own
        // address and keeps it
        let recipient = TransferRecipient::from(reserved);
        let entered = recipient.address.to_string();
        self.state.lock().transfer_recipient = Some(recipient.clone());

        self.enter_address(entered);
        self.reconciler.send(Message::UpdateTransferRecipient(Some(recipient)));
    }

    /// Puts an address in the field the same way a paste does, so validation, fees and the
    /// ownership indicator all run
    fn enter_address(self: &Arc<Self>, address: String) {
        self.reconciler.send(Message::UpdateEnteringAddress(address.clone()));
        self.handle_entering_address_changed(address);
    }

    fn check_request_network(&self, request: &AddressWithNetwork) -> Result<(), SendFlowError> {
        let network = self.state.lock().wallet.network;
        if request.is_valid_for_network(network) {
            return Ok(());
        }

        Err(SendFlowError::WrongNetwork {
            address: request.address.to_string(),
            valid_for: request.network,
            current: network,
        })
    }

    /// Take the request's address and Payjoin endpoint, and its amount unless coin control fixes
    /// the amount, returning whether the amount was taken
    fn apply_payment_request(
        self: &Arc<Self>,
        request: &AddressWithNetwork,
        sender: &mut DeferredSender<Message>,
    ) -> bool {
        let address = Arc::new(request.address.clone());
        let dropped = self.replace_address(Some(address.clone()), request.payjoin.clone(), sender);
        sender.queue(Message::UpdateAddress(Some(address.clone())));
        if dropped == RecipientDropped::Yes {
            sender.queue(Message::UpdateTransferRecipient(None));
        }

        self.state.lock().entering_address = address.to_string();
        sender.queue(Message::UpdateEnteringAddress(address.to_string()));

        let is_coin_control = self.state.lock().mode.is_coin_control();
        let Some(amount) = request.amount.filter(|_| !is_coin_control) else {
            return false;
        };

        let max_was_selected = self.state.lock().max_selected.take().is_some();
        if max_was_selected {
            sender.queue(Message::UnsetMaxSelected);
        }

        self.handle_amount_changed(amount);
        true
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use act_zero::call;
    use bdk_wallet::KeychainKind;
    use bitcoin::{FeeRate as BdkFeeRate, Weight};
    use cove_tokio::FutureTimeoutExt as _;
    use cove_types::address::AddressWithNetwork;

    use crate::{
        app::{App, AppAction},
        manager::{
            import_wallet_manager::import_mnemonic_with_target,
            wallet_manager::{
                payjoin::PayjoinFeeHelp, test_support::funded_preview_wallet_manager_with_metadata,
            },
        },
        network::Network,
        router::{
            Route, SendConfirmationInput, SendRoute, SendRouteConfirmArgs, UnsignedPaymentMode,
        },
        test_support::{
            bip84_keys::{address_at, random_mnemonic},
            hardware_signing::external_address,
            wallet_target::WalletTargetGuard,
        },
        transfer_destination::test_support::{import, mark_scanned},
        wallet::{
            Address, Wallet,
            metadata::{WalletMetadata, WalletMode},
        },
        wallet_lifecycle::{WalletConstructionPermit, WalletLifecycleCoordinator},
    };

    use super::super::{
        Action, Message, RustSendFlowManager, SetAmountFocusField,
        address_ownership::SendFlowAddressOwnership, test_support::drain_reconcile_messages,
    };

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_maximum_sets_the_fee_limit_and_warning_level() {
        use super::super::{SendFlowAlertState as Alert, SendFlowWarningKind as Warning};
        use cove_types::{
            amount::Amount,
            fees::{FeeRateOption, FeeRateOptionWithTotalFee, FeeSpeed},
        };

        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::test_support::ensure_tokio_runtime();
        crate::test_support::init_test_keychain();
        crate::database::test_support::init_test_database();
        let _restore = crate::database::test_support::RestorePayjoinFeeHelp::capture();
        App::global().handle_action(AppAction::ChangePayjoinFeeHelp(PayjoinFeeHelp::UpToOneInput));

        #[derive(Debug, PartialEq)]
        enum Decision {
            Block,
            Warn(Warning),
            Confirm,
        }

        // the wallet builds a 1,405 sat fee and offers 680 more at 10 sat/vB
        for (amount, expected) in [
            (1_800, Decision::Block),
            (10_425, Decision::Warn(Warning::VeryHighFee)),
            (10_426, Decision::Warn(Warning::HighFee)),
            (41_700, Decision::Warn(Warning::HighFee)),
            (41_701, Decision::Confirm),
        ] {
            App::global().handle_action(AppAction::UpdateRoute { routes: Vec::new() });
            let manager = funded_send_flow(Network::Bitcoin);
            let uri = format!("bitcoin:{MAINNET_ADDRESS}?pj={PJ_V2_ENDPOINT}");
            let parsed = AddressWithNetwork::try_new(&uri).unwrap();
            let fee = FeeRateOption::new(FeeSpeed::Custom { duration_mins: 10 }, 10.0);
            let selected = FeeRateOptionWithTotalFee::new(fee, Amount::from_sat(1_410));
            {
                let mut state = manager.state.lock();
                state.entering_address = uri;
                state.amount_sats = Some(amount);
                let _ = state
                    .set_address(Some(Arc::new(Address::from(parsed.address))), parsed.payjoin);
                let options = cove_types::fees::FeeRateOptionsWithTotalFee::without_totals(
                    cove_types::fees::FeeRateOptions::_ffi_preview_new(),
                );
                state.fee_selection =
                    Some(super::super::FeeSelection::new(Arc::new(options), Arc::new(selected)));
            }

            manager.finalize_and_go_to_next_screen();
            let mut decision = Decision::Confirm;
            for attempt in 0..=1 {
                let mut alert = None;
                wait_for("a fee decision", || {
                    alert =
                        drain_reconcile_messages(&manager).into_iter().find_map(|msg| match msg {
                            Message::SetAlert(alert) => Some(alert),
                            _ => None,
                        });

                    alert.is_some() || pushed_confirm_route().is_some()
                })
                .await;

                // the alert can arrive just before the build releases its change
                wait_for("the build to finish", || manager.saved_draft.try_lock().is_ok()).await;
                let actor = manager.wallet_actor();
                let reserved = call!(actor.reserved_change_for_test()).await.unwrap();
                let expected_change = if alert.is_some() { vec![] } else { vec![0] };
                assert_eq!(reserved, expected_change, "amount {amount}, attempt {attempt}");

                match alert {
                    Some(Alert::FeeTooHigh) => {
                        assert_eq!(expected, Decision::Block);
                        assert_eq!(attempt, 0);
                        assert!(pushed_confirm_route().is_none());
                        break;
                    }
                    Some(Alert::Warning(w)) => {
                        assert_eq!(attempt, 0);
                        decision = Decision::Warn(w.kind());
                        assert_eq!(decision, expected);
                        manager.acknowledge_warning_and_finalize(w.kind());
                    }
                    None => {
                        let confirm = pushed_confirm_route().unwrap();
                        let SendConfirmationInput::Unsigned {
                            mode: UnsignedPaymentMode::Payjoin { intent },
                        } = confirm.input
                        else {
                            panic!("expected a Payjoin")
                        };
                        let offer = intent.fee_contribution.unwrap();
                        assert_eq!(confirm.details.fee_total.as_sats(), 1_405);
                        assert_eq!(offer.max().as_sats(), 680);
                        assert_eq!(offer.max_fee_total().as_sats(), 2_085);
                        assert_eq!(decision, expected);
                        break;
                    }
                    other => panic!("unexpected decision {other:?}"),
                }
            }
        }

        App::global().handle_action(AppAction::UpdateRoute { routes: Vec::new() });
    }

    const MAINNET_ADDRESS: &str = "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm";
    const P2PKH_MAINNET_ADDRESS: &str = "1A1zP1eP5QGefi2DMPTfTL5SLmv7DivfNa";
    const AMOUNT_SATS: u64 = 50_000;

    // a BIP 77 v2 endpoint from the payjoin crate's own session test vectors
    const PJ_V2_ENDPOINT: &str = "HTTPS://PAYJO.IN/TXJCGKTKXLUUZ%23EX1C4UC6ES-OH1QYPM5JXYNS754Y4R45QWE336QFX6ZR8DQGVQCULVZTV20TFVEYDMFQC-RK1Q0DJS3VVDXWQQTLQ8022QGXSX7ML9PHZ6EDSF6AKEWQG758JPS2EV";

    /// A send flow over a hot wallet on `network` holding one confirmed output, with fee rates
    /// already fetched so nothing in the test reaches the network
    fn funded_send_flow(network: Network) -> Arc<RustSendFlowManager> {
        let mut metadata = WalletMetadata::preview_new();
        metadata.network = network;
        funded_send_flow_for(metadata)
    }

    /// A funded send flow, as in [`funded_send_flow`], sending from the wallet `metadata` names
    fn funded_send_flow_for(metadata: WalletMetadata) -> Arc<RustSendFlowManager> {
        let wallet_manager =
            Arc::new(funded_preview_wallet_manager_with_metadata(metadata, &[100_000]));

        let manager = RustSendFlowManager::with_preview_fees(wallet_manager);
        manager.state.lock().unlocked_spendable_sats = Some(100_000);

        manager
    }

    async fn wait_for(description: &str, mut done: impl FnMut() -> bool) {
        async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        .with_timeout(crate::test_support::loaded_host_wait(Duration::from_secs(2)))
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {description}"));
    }

    /// Take `wallet`'s store the way another loader would, once a pick that is still saving the
    /// address it took lets go of it
    async fn hold_store(wallet: &WalletMetadata) -> WalletConstructionPermit {
        let coordinator = WalletLifecycleCoordinator::global();
        let mut permit = None;

        wait_for("the store to be free", || {
            permit = coordinator.begin_construction(wallet.id.clone()).ok();
            permit.is_some()
        })
        .await;

        permit.expect("the store was taken")
    }

    fn pushed_confirm_route() -> Option<SendRouteConfirmArgs> {
        crate::app::test_support::routes().into_iter().find_map(|route| match route {
            Route::Send(SendRoute::Confirm(args)) => Some(args),
            _ => None,
        })
    }

    /// Picking another wallet fills the address field with that wallet's next receive address,
    /// picking it again keeps that address, and picking it after typing something else takes
    /// the wallet's next address instead of reusing one a different send may still pay
    #[tokio::test(flavor = "current_thread")]
    async fn picking_another_wallet_fills_its_next_receive_address() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::test_support::ensure_tokio_runtime();
        crate::test_support::init_test_keychain();
        crate::database::test_support::init_test_database();
        crate::app::reconcile::test_support::init_noop_updater();
        let _target = WalletTargetGuard::new(Network::Signet, WalletMode::Main);

        let destination = import(Network::Signet, WalletMode::Main);
        mark_scanned(&destination);

        let receive_address = |index| {
            let wallet = Wallet::try_load_persisted(destination.id.clone()).unwrap();
            wallet.bdk.peek_address(KeychainKind::External, index).address.to_string()
        };
        let first = receive_address(0);
        let second = receive_address(1);

        let manager = funded_send_flow(Network::Signet);
        let entered = || {
            let state = manager.state.lock();
            (state.entering_address.clone(), state.address.as_deref().map(ToString::to_string))
        };

        let recipient = || manager.state.lock().transfer_recipient.clone();
        let paying = |address: &str| {
            let address = Address::from_string(address, Network::Signet).unwrap();
            manager.transfer_recipient_paying(Arc::new(address))
        };

        manager.clone().dispatch(Action::SelectTransferDestination(destination.id.clone()));
        wait_for("the first address", || entered().1.as_deref() == Some(first.as_str())).await;
        assert_eq!(entered().0, first, "the field shows the wallet's address");

        let picked = recipient().expect("the picked wallet is the recipient");
        assert_eq!(picked.wallet_id, destination.id);
        assert_eq!(picked.name, destination.name);
        assert_eq!(picked.address.to_string(), first);
        assert_eq!(paying(&first), Some(picked.clone()), "Confirm finds the picked wallet");

        // the pick's message follows the address on the reservation's runtime, so it can land
        // after the address shows in state
        let mut messages = Vec::new();
        wait_for("the pick's message", || {
            messages.extend(drain_reconcile_messages(&manager));
            messages
                .iter()
                .any(|message| matches!(message, Message::UpdateTransferRecipient(Some(_))))
        })
        .await;

        assert!(
            messages.contains(&Message::UpdateEnteringAddress(first.clone())),
            "the apps' field was not set to the wallet's address"
        );
        let position = |wanted: &Message| messages.iter().position(|message| message == wanted);
        let filled = position(&Message::UpdateEnteringAddress(first.clone()));
        let picked_at = position(&Message::UpdateTransferRecipient(Some(picked.clone())));
        assert!(
            picked_at.is_some() && picked_at > filled,
            "the apps did not hear of the pick after its address: {messages:?}"
        );

        // going back and forth in the picker keeps the same address, and picking again after
        // Edit moves on from the address field as the first pick did
        manager.state.lock().focus_field = Some(SetAmountFocusField::Address);
        manager.clone().dispatch(Action::SelectTransferDestination(destination.id.clone()));
        assert_eq!(entered().1.as_deref(), Some(first.as_str()));
        assert_eq!(
            manager.state.lock().focus_field,
            Some(SetAmountFocusField::Amount),
            "picking the same wallet again left the address field focused"
        );
        let wallet = Wallet::try_load_persisted(destination.id.clone()).unwrap();
        assert_eq!(wallet.bdk.derivation_index(KeychainKind::External), Some(0));

        // the field writing back the same text keeps the pick
        manager.clone().dispatch(Action::NotifyEnteringAddressChanged(first.clone()));
        assert_eq!(recipient(), Some(picked.clone()), "an echo dropped the pick");
        assert!(
            !drain_reconcile_messages(&manager).contains(&Message::UpdateTransferRecipient(None)),
            "an echo told the apps the pick was dropped"
        );

        // another address entered in between means the first may be paid by that other send
        let other = external_address(bitcoin::Network::Signet).to_string();
        manager.clone().dispatch(Action::NotifyEnteringAddressChanged(other.clone()));
        assert_eq!(entered().1.as_deref(), Some(other.as_str()));
        assert_eq!(recipient(), None, "the pick outlived its address");
        assert_eq!(paying(&first), None, "Confirm still found a dropped pick");
        assert!(
            drain_reconcile_messages(&manager).contains(&Message::UpdateTransferRecipient(None)),
            "the apps were not told the pick was dropped"
        );

        // entering the picked address again by hand does not bring the pick back
        manager.clone().dispatch(Action::NotifyEnteringAddressChanged(first.clone()));
        assert_eq!(recipient(), None, "a typed address became a pick");
        manager.clone().dispatch(Action::NotifyEnteringAddressChanged(other.clone()));

        manager.clone().dispatch(Action::SelectTransferDestination(destination.id.clone()));
        wait_for("the second address", || entered().1.as_deref() == Some(second.as_str())).await;
    }

    /// A pick still on its way never sends to the old recipient or replaces what the user did
    /// next: the old address goes the moment the wallet is picked, and an address entered, or
    /// another wallet picked, while the pick waits stays when the pick lands
    #[tokio::test(flavor = "current_thread")]
    async fn a_pick_on_its_way_never_replaces_a_newer_address() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::test_support::ensure_tokio_runtime();
        crate::test_support::init_test_keychain();
        crate::database::test_support::init_test_database();
        crate::app::reconcile::test_support::init_noop_updater();
        let _target = WalletTargetGuard::new(Network::Signet, WalletMode::Main);

        let slow = import(Network::Signet, WalletMode::Main);
        let quick = import(Network::Signet, WalletMode::Main);
        mark_scanned(&slow);
        mark_scanned(&quick);

        let stored_index = |wallet: &WalletMetadata| {
            let wallet = Wallet::try_load_persisted(wallet.id.clone()).unwrap();
            wallet.bdk.derivation_index(KeychainKind::External)
        };
        let receive_address = |wallet: &WalletMetadata, index| {
            let wallet = Wallet::try_load_persisted(wallet.id.clone()).unwrap();
            wallet.bdk.peek_address(KeychainKind::External, index).address.to_string()
        };

        let manager = funded_send_flow(Network::Signet);
        let entered = || {
            let state = manager.state.lock();
            (state.entering_address.clone(), state.address.as_deref().map(ToString::to_string))
        };

        let earlier = receive_address(&quick, 5);
        manager.clone().dispatch(Action::NotifyEnteringAddressChanged(earlier.clone()));
        assert_eq!(entered().1.as_deref(), Some(earlier.as_str()));

        // another loader holding the slow wallet's store keeps its pick retrying
        let permit = hold_store(&slow).await;

        manager.clone().dispatch(Action::SelectTransferDestination(slow.id.clone()));
        assert_eq!(entered(), (String::new(), None), "the earlier recipient is still valid");

        let typed = external_address(bitcoin::Network::Signet).to_string();
        manager.clone().dispatch(Action::NotifyEnteringAddressChanged(typed.clone()));
        drop(permit);

        wait_for("the slow pick to take an address", || stored_index(&slow) == Some(0)).await;

        // the pick is done saving once it lets go of the store, and lands right after
        drop(hold_store(&slow).await);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            entered().1.as_deref(),
            Some(typed.as_str()),
            "the pick replaced a typed address"
        );

        // a slow pick that lands after a quicker one leaves the quicker one in place
        let permit = hold_store(&slow).await;

        manager.clone().dispatch(Action::SelectTransferDestination(slow.id.clone()));
        manager.clone().dispatch(Action::SelectTransferDestination(quick.id.clone()));
        let quick_address = receive_address(&quick, 0);
        wait_for("the quick pick", || entered().1.as_deref() == Some(quick_address.as_str())).await;

        drain_reconcile_messages(&manager);
        drop(permit);

        wait_for("the slow pick to take an address", || stored_index(&slow) == Some(1)).await;

        drop(hold_store(&slow).await);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(entered().1.as_deref(), Some(quick_address.as_str()), "the slow pick won");

        let messages = drain_reconcile_messages(&manager);
        assert!(
            !messages.iter().any(|message| matches!(
                message,
                Message::UpdateEnteringAddress(_) | Message::SetAlert(_)
            )),
            "the dropped pick reached the apps: {messages:?}"
        );
    }

    /// Payjoin URIs pasted into the address field become a one-recipient send: the field shows
    /// the bare address, even after the app writes it back, and the amount comes from the URI.
    /// Only a v2 endpoint reaches the confirm screen as a Payjoin; a BIP 78 endpoint or a stray
    /// pjos is paid as a normal payment
    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_uris_entered_as_the_address_confirm_only_v2_as_a_payjoin() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::test_support::ensure_tokio_runtime();
        crate::test_support::init_test_keychain();
        crate::database::test_support::init_test_database();
        crate::app::reconcile::test_support::init_noop_updater();

        let signet_address = external_address(bitcoin::Network::Signet).to_string();
        let wallets =
            [(Network::Bitcoin, MAINNET_ADDRESS.to_string()), (Network::Signet, signet_address)];

        for (network, address) in wallets {
            let uris = [
                ("pj v2", format!("bitcoin:{address}?amount=0.0005&pj={PJ_V2_ENDPOINT}"), true),
                (
                    "pj v2 with pjos",
                    format!("bitcoin:{address}?amount=0.0005&pj={PJ_V2_ENDPOINT}&pjos=0"),
                    true,
                ),
                ("pjos without pj", format!("bitcoin:{address}?amount=0.0005&pjos=0"), false),
                (
                    "BIP 78 pj",
                    format!(
                        "bitcoin:{address}?amount=0.0005&pj=https://example.com/payjoin&pjos=0"
                    ),
                    false,
                ),
            ];

            for (uri_label, uri, is_payjoin_uri) in uris {
                let label = format!("{uri_label} on {network:?}");

                // guards the fixture: the v2 URIs must really be read as payjoin requests
                let parsed = AddressWithNetwork::try_new(&uri).expect("URI parses");
                assert_eq!(parsed.payjoin.is_some(), is_payjoin_uri, "{label}");

                App::global().handle_action(AppAction::UpdateRoute { routes: Vec::new() });
                let manager = funded_send_flow(network);

                manager.clone().dispatch(Action::NotifyEnteringAddressChanged(uri.clone()));

                // iOS writes the bare address rust shows back through the field's binding, and
                // that echo must not drop the request
                manager.clone().dispatch(Action::NotifyEnteringAddressChanged(address.clone()));

                {
                    let state = manager.state.lock();
                    assert_eq!(
                        state.entering_address, address,
                        "{label}: the field shows the address"
                    );

                    assert_eq!(
                        state.address.as_deref().map(ToString::to_string),
                        Some(address.clone()),
                        "{label}"
                    );

                    assert_eq!(
                        state.amount_sats,
                        Some(AMOUNT_SATS),
                        "{label}: the URI sets the amount"
                    );
                }

                // the apps only learn the address and amount from these messages, and show Next
                // once they have them
                let mut sent = drain_reconcile_messages(&manager);
                let sent_address = sent.iter().any(|message| {
                    matches!(message, Message::UpdateAddress(Some(sent)) if sent.to_string() == address)
                });

                assert!(sent_address, "{label}: the apps were not sent the address: {sent:?}");
                assert!(
                    sent.contains(&Message::UpdateEnteringAddress(address.clone())),
                    "{label}: the apps' field was not set to the bare address: {sent:?}"
                );
                assert!(
                    sent.contains(&Message::UpdateAmountSats(AMOUNT_SATS)),
                    "{label}: the apps were not sent the URI's amount: {sent:?}"
                );

                // fee work runs on another task, so its message may already be in `sent`
                wait_for("the apps to be sent the fee total", || {
                    sent.extend(drain_reconcile_messages(&manager));
                    sent.iter().any(|message| {
                        matches!(message, Message::UpdateFeeSelection(selection) if selection.selected.total_fee.is_some())
                    })
                })
                .await;

                wait_for("the fee total for the entered address", || {
                    manager.selected_fee_rate().is_some_and(|fee| fee.total_fee.is_some())
                })
                .await;

                manager.clone().dispatch(Action::FinalizeAndGoToNextScreen);
                wait_for("the confirm screen", || pushed_confirm_route().is_some()).await;

                let confirm = pushed_confirm_route().expect("confirm route was pushed");
                let SendConfirmationInput::Unsigned { mode } = &confirm.input else {
                    panic!("{label}: a hot wallet confirms an unsigned payment");
                };

                match (mode, &parsed.payjoin) {
                    (UnsignedPaymentMode::Payjoin { intent }, Some(payjoin)) => {
                        assert_eq!(intent.endpoint, payjoin.endpoint, "{label}");
                    }
                    (UnsignedPaymentMode::Standard, None) => {}
                    (mode, _) => panic!("{label}: confirmed as {mode:?}"),
                }

                assert_eq!(confirm.details.sending_to.to_string(), address, "{label}");
                assert_eq!(confirm.details.sending_amount.as_sats(), AMOUNT_SATS, "{label}");

                let paid: Vec<_> = confirm
                    .details
                    .psbt
                    .0
                    .unsigned_tx
                    .output
                    .iter()
                    .filter(|output| {
                        output.script_pubkey == confirm.details.sending_to.script_pubkey()
                    })
                    .map(|output| output.value.to_sat())
                    .collect();

                assert_eq!(paid, vec![AMOUNT_SATS], "{label}: one output pays the URI amount");
            }
        }

        App::global().handle_action(AppAction::UpdateRoute { routes: Vec::new() });
    }

    /// Typed, scanned and handed-in addresses are all checked against the user's wallets, and the
    /// apps get a note naming the wallet that owns the address, or nothing when none does
    #[tokio::test(flavor = "current_thread")]
    async fn the_apps_are_told_which_of_the_users_wallets_owns_the_address() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::test_support::ensure_tokio_runtime();
        crate::test_support::init_test_keychain();
        crate::database::test_support::init_test_database();
        crate::app::reconcile::test_support::init_noop_updater();
        let _target = WalletTargetGuard::new(Network::Bitcoin, WalletMode::Main);

        let sending_keys = random_mnemonic();
        let sending =
            import_mnemonic_with_target(sending_keys.clone(), Network::Bitcoin, WalletMode::Main)
                .unwrap();
        let savings_keys = random_mnemonic();
        let savings =
            import_mnemonic_with_target(savings_keys.clone(), Network::Bitcoin, WalletMode::Main)
                .unwrap();

        let own = address_at(&sending_keys, Network::Bitcoin, KeychainKind::External, 3).address;
        let other = address_at(&savings_keys, Network::Bitcoin, KeychainKind::Internal, 2).address;
        let sending_name = sending.name.clone();

        // each owned address stays entered until its note arrives, as it would while the user
        // reads the screen; a note for an address that was already replaced is never sent
        let manager = funded_send_flow_for(sending);
        manager.clone().dispatch(Action::NotifyEnteringAddressChanged(MAINNET_ADDRESS.into()));
        let scanned = AddressWithNetwork::try_new(&own.to_string()).unwrap();
        manager.clone().dispatch(Action::SetScannedPaymentRequest(Arc::new(scanned)));

        // a note for the address no wallet owns would arrive here first
        assert_eq!(
            next_ownership_note(&manager).await,
            (own.to_string(), format!("This address belongs to this wallet, “{sending_name}”"))
        );

        let request = AddressWithNetwork::try_new(&other.to_string()).unwrap();
        manager.clone().dispatch(Action::SetPaymentRequest(Arc::new(request)));
        assert_eq!(
            next_ownership_note(&manager).await,
            (other.to_string(), format!("This address belongs to your wallet “{}”", savings.name))
        );
    }

    /// The address and message of the next ownership note sent to the apps
    async fn next_ownership_note(manager: &RustSendFlowManager) -> (String, String) {
        let mut note = None;
        wait_for("an address ownership note", || {
            note = note.take().or_else(|| {
                drain_reconcile_messages(manager).into_iter().find_map(|message| match message {
                    Message::UpdateAddressOwnership(note) => {
                        Some((note.address.to_string(), note.message))
                    }
                    _ => None,
                })
            });

            note.is_some()
        })
        .await;

        note.expect("a note arrived")
    }

    /// A lookup for an address the user has since replaced finishes after the new address's
    /// note, and must not send its note over the newer one
    #[test]
    fn a_note_for_a_replaced_address_is_never_sent() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::test_support::ensure_tokio_runtime();
        crate::test_support::init_test_keychain();
        crate::database::test_support::init_test_database();
        crate::app::reconcile::test_support::init_noop_updater();

        let manager = funded_send_flow(Network::Bitcoin);
        let replaced = Arc::new(Address::preview_new());
        let current =
            Arc::new(AddressWithNetwork::try_new(MAINNET_ADDRESS).expect("address parses").address);
        manager.state.lock().address = Some(current.clone());

        let note = |address: &Arc<Address>| SendFlowAddressOwnership {
            address: address.clone(),
            message: address.to_string(),
        };
        manager.send_address_ownership(note(&current));
        manager.send_address_ownership(note(&replaced));

        let sent = drain_reconcile_messages(&manager);
        assert_eq!(sent, vec![Message::UpdateAddressOwnership(note(&current))]);
    }

    /// A payment request scanned after an amount and address were typed keeps that amount,
    /// replaces the fee total for the typed address with one for its own, and confirms with its
    /// Payjoin endpoint
    #[tokio::test(flavor = "current_thread")]
    async fn a_scanned_request_without_an_amount_refreshes_the_fee_and_keeps_its_payjoin() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::test_support::ensure_tokio_runtime();
        crate::test_support::init_test_keychain();
        crate::database::test_support::init_test_database();
        crate::app::reconcile::test_support::init_noop_updater();

        App::global().handle_action(AppAction::UpdateRoute { routes: Vec::new() });

        let manager = funded_send_flow(Network::Bitcoin);
        // set directly, since typing an amount schedules its own delayed fee refresh, which
        // would refresh the fee for the scanned address on the request's behalf
        manager.state.lock().amount_sats = Some(AMOUNT_SATS);
        manager.clone().dispatch(Action::NotifyEnteringAddressChanged(MAINNET_ADDRESS.into()));

        let mut fee_before = None;
        wait_for("the fee total for the typed address", || {
            fee_before = manager.selected_fee_rate().and_then(|fee| fee.total_fee);
            fee_before.is_some()
        })
        .await;

        // a P2PKH output is larger than the typed P2WPKH one, so its fee total differs
        let uri = format!("bitcoin:{P2PKH_MAINNET_ADDRESS}?pj={PJ_V2_ENDPOINT}");
        let request = AddressWithNetwork::try_new(&uri).expect("URI parses");
        let endpoint = request.payjoin.clone().expect("the URI carries a v2 endpoint").endpoint;
        manager.clone().dispatch(Action::SetPaymentRequest(Arc::new(request)));

        wait_for("the fee total for the scanned address", || {
            manager
                .selected_fee_rate()
                .and_then(|fee| fee.total_fee)
                .is_some_and(|fee| Some(fee) != fee_before)
        })
        .await;

        assert_eq!(manager.state.lock().entering_address, P2PKH_MAINNET_ADDRESS);
        assert_eq!(manager.state.lock().amount_sats, Some(AMOUNT_SATS), "the typed amount stays");

        manager.clone().dispatch(Action::FinalizeAndGoToNextScreen);
        wait_for("the confirm screen", || pushed_confirm_route().is_some()).await;

        let confirm = pushed_confirm_route().expect("confirm route was pushed");
        App::global().handle_action(AppAction::UpdateRoute { routes: Vec::new() });

        let SendConfirmationInput::Unsigned { mode } = confirm.input else {
            panic!("a hot wallet confirms an unsigned payment");
        };
        let UnsignedPaymentMode::Payjoin { intent } = mode else {
            panic!("the scanned request confirms as a Payjoin, got {mode:?}");
        };
        assert_eq!(intent.endpoint, endpoint);
        assert_eq!(confirm.details.sending_amount.as_sats(), AMOUNT_SATS);
    }

    /// The Payjoin fee help setting decides what the confirm screen's payment offers the
    /// receiver: one P2WPKH input's fee at the payment's rate by default, with the "up to"
    /// totals the screen shows, and nothing once the user turns it off
    #[tokio::test(flavor = "current_thread")]
    async fn the_fee_help_setting_decides_the_confirmed_offer() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::test_support::ensure_tokio_runtime();
        crate::test_support::init_test_keychain();
        crate::database::test_support::init_test_database();
        let _restore = crate::database::test_support::RestorePayjoinFeeHelp::capture();
        crate::app::reconcile::test_support::init_noop_updater();

        let settings = [(PayjoinFeeHelp::UpToOneInput, true), (PayjoinFeeHelp::DontHelp, false)];
        for (fee_help, offers) in settings {
            App::global().handle_action(AppAction::ChangePayjoinFeeHelp(fee_help));
            App::global().handle_action(AppAction::UpdateRoute { routes: Vec::new() });

            let manager = funded_send_flow(Network::Bitcoin);
            let uri = format!("bitcoin:{MAINNET_ADDRESS}?amount=0.0005&pj={PJ_V2_ENDPOINT}");
            manager.clone().dispatch(Action::NotifyEnteringAddressChanged(uri));

            wait_for("the fee total", || {
                manager.selected_fee_rate().is_some_and(|fee| fee.total_fee.is_some())
            })
            .await;

            manager.clone().dispatch(Action::FinalizeAndGoToNextScreen);
            wait_for("the confirm screen", || pushed_confirm_route().is_some()).await;

            let confirm = pushed_confirm_route().expect("confirm route was pushed");
            App::global().handle_action(AppAction::UpdateRoute { routes: Vec::new() });

            let SendConfirmationInput::Unsigned { mode: UnsignedPaymentMode::Payjoin { intent } } =
                confirm.input
            else {
                panic!("{fee_help:?}: the v2 request confirms as a Payjoin");
            };

            let details = &confirm.details;
            match (intent.fee_contribution, offers) {
                (Some(offer), true) => {
                    let one_input = BdkFeeRate::from(details.fee_rate)
                        .checked_mul_by_weight(Weight::from_wu(272))
                        .expect("a small fee");
                    let max = offer.max().as_sats();

                    assert_eq!(max, one_input.to_sat(), "one 68 vB input at the payment's rate");
                    assert_eq!(offer.max_fee_total().as_sats(), details.fee_total.as_sats() + max);
                    assert_eq!(
                        offer.max_spending_amount().as_sats(),
                        details.spending_amount.as_sats() + max
                    );
                }
                (None, false) => {}
                (offer, _) => panic!("{fee_help:?} confirmed with the offer {offer:?}"),
            }
        }
    }
}
