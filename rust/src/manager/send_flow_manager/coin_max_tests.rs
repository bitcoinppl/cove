//! Coins a send may spend, from the send screen to the transaction shown for approval

use std::{collections::HashSet, sync::Arc, time::Duration};

use act_zero::call;
use bitcoin::OutPoint;
use cove_types::{
    TxId,
    address::AddressWithNetwork,
    amount::Amount,
    confirm::ConfirmDetails,
    fees::{FeeRate, FeeRateOption, FeeRateOptions, FeeSpeed},
};

use super::{
    Action, App, Message, RustSendFlowManager, SendFlowAlertState, SendFlowError, SendFlowWarning,
    amount_input::{MaxCommit, MaxTrigger},
    test_support::drain_reconcile_messages,
};
use crate::{
    app::AppAction,
    manager::{
        coin_control_manager::CoinControlManagerAction,
        wallet_manager::{TransactionLockState, WalletManagerError as Error},
    },
    router::{Route, SendRoute},
    test_support::{
        LoadedHostDeadline,
        hardware_signing::external_recipient,
        utxo_locks::{LockTestWallet, OfflineChain},
    },
};

fn fee_rates(sat_per_vb: f32) -> FeeRateOptions {
    FeeRateOptions {
        fast: FeeRateOption::new(FeeSpeed::Fast, sat_per_vb),
        medium: FeeRateOption::new(FeeSpeed::Medium, sat_per_vb),
        slow: FeeRateOption::new(FeeSpeed::Slow, sat_per_vb),
    }
}

async fn send_flow(wallet: &LockTestWallet, sat_per_vb: f32) -> Arc<RustSendFlowManager> {
    let send = RustSendFlowManager::with_wallet(wallet.manager.clone(), Arc::default());
    {
        let mut state = send.state.lock();
        state.fee_rate_options_base = Some(Arc::new(fee_rates(sat_per_vb)));
        state.has_base_fees = true;
        state.address = Some(Arc::new(external_recipient()));
    }
    send.load_wallet_for_test().await;
    send.get_or_update_fee_rate_options().await;
    send
}

fn pushed_details() -> Option<Arc<ConfirmDetails>> {
    crate::app::test_support::routes().into_iter().rev().find_map(|route| match route {
        Route::Send(SendRoute::HardwareExport { details, .. }) => Some(details),
        Route::Send(SendRoute::Confirm(args)) => Some(args.details),
        _ => None,
    })
}

/// Taps Next and waits for the transaction or the first alert it shows
async fn first_answer(
    send: &Arc<RustSendFlowManager>,
) -> Result<Arc<ConfirmDetails>, SendFlowAlertState> {
    App::global().handle_action(AppAction::UpdateRoute { routes: Vec::new() });
    drain_reconcile_messages(send);
    send.finalize_and_go_to_next_screen();
    answer(send).await
}

/// Taps Next, answering Send Anyway to each warning, until it shows a transaction or an error
async fn next(send: &Arc<RustSendFlowManager>) -> Result<Arc<ConfirmDetails>, SendFlowAlertState> {
    let mut answered = first_answer(send).await;
    while let Err(SendFlowAlertState::Warning(warning)) = &answered {
        send.clone().dispatch(Action::AcknowledgeWarningAndFinalize(warning.kind()));
        answered = answer(send).await;
    }

    answered
}

async fn answer(
    send: &Arc<RustSendFlowManager>,
) -> Result<Arc<ConfirmDetails>, SendFlowAlertState> {
    let deadline = LoadedHostDeadline::after(Duration::from_secs(5));
    loop {
        for message in drain_reconcile_messages(send) {
            if let Message::SetAlert(alert) = message {
                return Err(alert);
            }
        }
        if let Some(details) = pushed_details() {
            return Ok(details);
        }
        assert!(!deadline.has_passed(), "Next neither showed a transaction nor raised an alert");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn inputs(details: &ConfirmDetails) -> HashSet<OutPoint> {
    details.psbt.0.unsigned_tx.input.iter().map(|input| input.previous_output).collect()
}

fn outputs(details: &ConfirmDetails) -> Vec<u64> {
    details.psbt.0.unsigned_tx.output.iter().map(|output| output.value.to_sat()).collect()
}

fn fee_rate(sat_per_vb: f32) -> FeeRate {
    FeeRate::from_sat_per_vb(sat_per_vb)
}

fn coins(outpoints: &[OutPoint]) -> HashSet<OutPoint> {
    outpoints.iter().copied().collect()
}

/// The Max on the send screen and the fee it was drained with
fn shown_max(send: &RustSendFlowManager) -> (u64, u64) {
    let state = send.state.lock();
    let max = state.max_selected.as_ref().expect("Max is selected");
    assert_eq!(state.amount_sats, Some(max.amount.to_sat()), "the screen shows the Max amount");

    (max.amount.to_sat(), max.fee.to_sat())
}

fn shown_fee(send: &RustSendFlowManager) -> Option<u64> {
    send.selected_fee_rate()?.total_fee.map(|fee| fee.to_sat())
}

/// Picks coins in coin control and continues to the send screen
async fn pick_coins(wallet: &LockTestWallet, send: &Arc<RustSendFlowManager>, picked: &[OutPoint]) {
    let control = wallet.manager.new_coin_control_manager().await.expect("coin control opens");
    let picked = picked.iter().map(|coin| Arc::new((*coin).into())).collect();
    control.clone().dispatch(CoinControlManagerAction::NotifySelectedUtxosChanged(picked));

    send.set_coin_control_mode(control.selected_utxos());
    send.get_or_update_fee_rate_options().await;
}

#[tokio::test(flavor = "current_thread")]
async fn max_spends_coins_worth_less_than_their_own_input_fee() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;

    for (sat_per_vb, small) in [(2.0, 100), (20.0, 700), (100.0, 1_000)] {
        let mut chain = OfflineChain::new();
        let amounts = [vec![small; 12], vec![600_000, 400_000]].concat();
        let total: u64 = amounts.iter().sum();
        let all = chain.receive(&amounts);
        let wallet = chain.open();

        let send = send_flow(&wallet, sat_per_vb).await;
        send.select_max_send().await.expect("the wallet can pay the fee");
        let (max, fee) = shown_max(&send);
        assert_eq!(max + fee, total);

        let details = next(&send).await.expect("Max reaches approval");
        assert_eq!(inputs(&details), coins(&all), "at {sat_per_vb} sat/vB");
        assert_eq!(outputs(&details), vec![max], "Max leaves no change at {sat_per_vb} sat/vB");
        assert_eq!(details.fee_total.to_sat(), fee, "the approved fee is the one shown");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn next_after_a_lock_change_sends_the_max_of_the_unlocked_coins() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;

    for starts_locked in [false, true] {
        let mut chain = OfflineChain::new();
        let all = chain.receive(&[60_000, 40_000, 70_000]);
        let wallet = chain.open();
        let set_spendable = |spendable| {
            wallet
                .labels
                .labels
                .set_output_spendability_for_outpoints([all[2]], spendable)
                .expect("the lock saves");
        };

        set_spendable(!starts_locked);
        let send = send_flow(&wallet, 2.0).await;
        send.select_max_send().await.expect("Max is selected");
        let (before, _) = shown_max(&send);

        set_spendable(starts_locked);
        let details = next(&send).await.expect("the new Max reaches approval");
        let (max, fee) = shown_max(&send);

        let (spent, total) = if starts_locked { (&all[..], 170_000) } else { (&all[..2], 100_000) };
        assert_eq!(inputs(&details), coins(spent), "starts locked: {starts_locked}");
        assert_eq!(outputs(&details), vec![max], "the approved amount is the one shown");
        assert_eq!(details.fee_total.to_sat(), fee);
        assert_eq!(max + fee, total);
        assert_eq!(max > before, starts_locked);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn next_with_every_coin_of_max_locked_shows_no_transaction() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut chain = OfflineChain::new();
    let all = chain.receive(&[60_000, 40_000]);
    let wallet = chain.open();
    let send = send_flow(&wallet, 2.0).await;
    send.select_max_send().await.expect("Max is selected");

    wallet.lock(&all);
    let alert = next(&send).await.expect_err("nothing is left to send");
    assert_eq!(alert, SendFlowAlertState::Error(SendFlowError::InsufficientFunds));
    assert!(pushed_details().is_none());
}

/// Each way to build a send, over a wallet of one coin
#[derive(Debug, Clone, Copy)]
enum Build {
    Amount,
    Max,
    Coins,
}

impl Build {
    async fn run(self, wallet: &LockTestWallet, coin: OutPoint) -> Result<ConfirmDetails, Error> {
        let manager = &wallet.manager;
        let to = Arc::new(external_recipient());
        let amount = Amount::from_sat(30_000);

        match self {
            Self::Amount => manager.confirm_txn(amount, to, fee_rate(2.0)).await,
            Self::Max => manager.confirm_max_txn(to, fee_rate(2.0)).await,
            Self::Coins => manager.confirm_manual_txn(vec![coin], amount, to, fee_rate(2.0)).await,
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_coin_locked_while_a_send_is_built_never_reaches_approval() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;

    for build in [Build::Amount, Build::Max, Build::Coins] {
        let mut chain = OfflineChain::new();
        let coin = chain.receive(&[60_000])[0];
        let wallet = chain.open();
        let tx_id = Arc::new(TxId::from(coin.txid));

        // the first poll of each queues its actor message, so the lock lands after the wallet
        // picked the coin and before it answers with what to approve
        let (built, locked) = tokio::join!(
            build.run(&wallet, coin),
            wallet.manager.toggle_transaction_lock_state(tx_id.clone()),
        );

        assert_eq!(locked.expect("the lock saves"), TransactionLockState::Locked);
        assert!(
            matches!(built, Err(Error::LockedOutputsSelected)),
            "{build:?} approved a locked coin: {built:?}"
        );

        let reserved = call!(wallet.manager.actor.reserved_change_for_test()).await.unwrap();
        assert_eq!(reserved, Vec::<u32>::new(), "{build:?} kept the change of a refused send");

        // the same build goes through once the coin is unlocked again
        wallet.manager.unlock_transaction_outputs(tx_id).await.expect("the coin unlocks");
        let details = build.run(&wallet, coin).await.expect("the unlocked coin pays");
        assert_eq!(inputs(&details), HashSet::from([coin]), "{build:?}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn picking_coins_after_max_prices_only_those_coins() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut chain = OfflineChain::new();
    let all = chain.receive(&[600_000, 400_000]);
    let wallet = chain.open();
    let send = send_flow(&wallet, 2.0).await;
    send.select_max_send().await.expect("Max is selected");
    let wallet_max = send.state.lock().max_selected.clone().expect("Max is selected");

    pick_coins(&wallet, &send, &all[1..]).await;
    let fee = shown_fee(&send).expect("the picked coin is priced");
    assert!(fee < wallet_max.fee.to_sat(), "one input costs less than two");
    assert_eq!(send.amount_sats(), 400_000 - fee);

    // a drain of the wallet that was still being built when the coins were picked is dropped
    for trigger in [MaxTrigger::Tap, MaxTrigger::Refresh] {
        assert_eq!(send.commit_max_drain(trigger, wallet_max.clone()), MaxCommit::Dropped);
    }

    let details = next(&send).await.expect("the picked coin reaches approval");
    assert_eq!(inputs(&details), HashSet::from([all[1]]));
    assert_eq!(outputs(&details), vec![400_000 - fee]);
    assert_eq!(details.fee_total.to_sat(), fee);
}

#[tokio::test(flavor = "current_thread")]
async fn a_request_for_more_bitcoin_than_exists_leaves_the_wallet_working() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut chain = OfflineChain::new();
    chain.receive(&[60_000]);
    let wallet = chain.open();
    let send = send_flow(&wallet, 2.0).await;
    let scan = |amount: &str| {
        let uri = format!("bitcoin:{}?amount={amount}", external_recipient());
        let request = AddressWithNetwork::try_new(&uri).expect("the address is valid");
        send.clone().dispatch(Action::SetScannedPaymentRequest(Arc::new(request)));
    };

    for amount in ["21000000.00000001", "184467440737.09551615"] {
        scan(amount);
        send.get_or_update_fee_rate_options().await;

        let state = send.state.lock();
        assert_eq!(state.address.as_deref(), Some(&external_recipient()));
        assert_eq!(state.amount_sats, None);
        assert_eq!(state.last_fee_failure, None, "{amount} BTC stopped the wallet");
    }

    scan("0.0003");
    send.get_or_update_fee_rate_options().await;
    let details = next(&send).await.expect("a payable request reaches approval");
    assert_eq!(details.sending_amount.to_sat(), 30_000);
}

/// The most BDK keeps out of change: the change it would add is dust after paying for its output
fn dropped_change_limit(rate: FeeRate) -> u64 {
    // a P2WPKH change output is 31 vbytes and its dust limit is 294 sats
    rate.fee_vb(31).expect("the fee fits").to_sat() + 294
}

#[tokio::test(flavor = "current_thread")]
async fn coin_control_accounts_for_every_sat_of_each_selection() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut chain = OfflineChain::new();
    let amounts = [60_000, 40_000, 5_000, 900];
    let all = chain.receive(&amounts);
    let wallet = chain.open();
    let to = Arc::new(external_recipient());
    let dust = to.script_pubkey().minimal_non_dust().to_sat();

    let mut seen = HashSet::new();
    for sat_per_vb in [1.0, 2.5, 25.0, 100.0] {
        let rate = fee_rate(sat_per_vb);
        for selection in 1_usize..1 << amounts.len() {
            let is_picked = |index: &usize| selection & (1 << index) != 0;
            let picked: Vec<_> = (0..all.len()).filter(is_picked).map(|index| all[index]).collect();
            let total: u64 = (0..all.len()).filter(is_picked).map(|index| amounts[index]).sum();
            let build = |amount| {
                let picked = picked.clone();
                let to = to.clone();
                let manager = &wallet.manager;
                async move {
                    manager.confirm_manual_txn(picked, Amount::from_sat(amount), to, rate).await
                }
            };

            // Max asks for the whole selection
            let max = match build(total).await {
                Ok(details) => {
                    assert_eq!(outputs(&details).len(), 1, "Max of {selection:b} left change");
                    assert_eq!(outputs(&details)[0] + details.fee_total.to_sat(), total);
                    Some(outputs(&details)[0])
                }
                Err(Error::InsufficientFunds(_)) => None,
                Err(Error::OutputBelowDustLimit) => None,
                Err(error) => panic!("Max of {selection:b} at {sat_per_vb}: {error}"),
            };

            assert!(matches!(build(total + 1).await, Err(Error::InsufficientFunds(_))));
            let Some(max) = max else {
                seen.insert("unpayable");
                assert!(build(dust).await.is_err(), "a coin that can't pay Max can't pay dust");
                continue;
            };

            assert!(max >= dust);

            // a Max that adds up can still be too low, so compare it with a drain of the wallet, whose
            // output fee BDK rounds up on its own and which can therefore send one sat less
            if picked.len() == all.len() {
                let drain = wallet.manager.confirm_max_txn(to.clone(), rate).await.unwrap();
                let drained = outputs(&drain)[0];
                assert!(
                    max == drained || max == drained + 1,
                    "{max} and {drained} at {sat_per_vb}"
                );
            }

            for amount in [dust - 1, dust, max / 2, max - 1, max, max + 1] {
                if amount < dust {
                    assert!(matches!(build(amount).await, Err(Error::OutputBelowDustLimit)));
                    continue;
                }

                let details = build(amount).await.expect("an amount up to the total is payable");
                let paid = outputs(&details);
                let fee = details.fee_total.to_sat();
                let context =
                    format!("{amount} from {selection:b} at {sat_per_vb}: {paid:?}+{fee}");

                assert_eq!(inputs(&details), coins(&picked), "{context}");
                assert_eq!(paid.iter().sum::<u64>() + fee, total, "{context}");
                assert_eq!(paid[0], amount.min(max), "{context}");

                let minimum = total - max;
                match paid[1..] {
                    // only leftover too small to be change goes to the fee
                    [] => {
                        let dropped = fee - minimum;
                        assert!(dropped < dropped_change_limit(rate), "{context}");
                        seen.insert(if dropped > 0 { "dropped dust" } else { "exact" });
                    }

                    [change] => {
                        assert!(change >= 294, "{context}");
                        assert!(fee - minimum <= rate.fee_vb(31).unwrap().to_sat(), "{context}");
                        seen.insert("change");
                    }

                    _ => panic!("more than one change output: {context}"),
                }
            }
        }
    }

    assert_eq!(seen, HashSet::from(["unpayable", "exact", "dropped dust", "change"]));
}

#[tokio::test(flavor = "current_thread")]
async fn max_stops_exactly_at_the_recipient_dust_limit() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let to = Arc::new(external_recipient());
    let dust = to.script_pubkey().minimal_non_dust().to_sat();
    let rate = fee_rate(2.0);

    // the fee of one input and one output doesn't depend on the coin's value
    let fee = {
        let mut chain = OfflineChain::new();
        chain.receive(&[60_000]);
        let wallet = chain.open();
        let details = wallet.manager.confirm_max_txn(to.clone(), rate).await.unwrap();
        details.fee_total.to_sat()
    };

    for (value, payable) in [(fee + dust, true), (fee + dust - 1, false), (fee, false)] {
        let mut chain = OfflineChain::new();
        let coin = chain.receive(&[value])[0];
        let wallet = chain.open();
        let manager = &wallet.manager;
        let whole = manager.confirm_max_txn(to.clone(), rate).await;
        let picked =
            manager.confirm_manual_txn(vec![coin], Amount::from_sat(value), to.clone(), rate).await;

        for (name, built) in [("wallet", whole), ("coin control", picked)] {
            match built {
                Ok(details) => {
                    assert!(payable, "{name} Max sent {:?} from {value}", outputs(&details));
                    assert_eq!(outputs(&details), vec![dust], "{name}");
                }
                Err(error) => assert!(!payable, "{name} Max of {value} failed: {error}"),
            }
        }
    }
}

fn very_high_fee(percentage: &str) -> SendFlowAlertState {
    let percentage = percentage.to_string();
    SendFlowAlertState::Warning(SendFlowWarning::VeryHighFee { percentage })
}

#[tokio::test(flavor = "current_thread")]
async fn a_higher_fee_of_an_unchanged_max_is_checked_before_approval() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;

    // each coin of 1,360 sats pays exactly its own input fee at 20 sat/vB, so it raises the fee of
    // Max and leaves its amount alone
    let too_high = SendFlowAlertState::FeeTooHigh;
    check_raised_fees(None, [(1_360, 8, very_high_fee("21")), (1_360, 50, too_high)]).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_higher_fee_of_an_unchanged_amount_is_checked_before_approval() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;

    // locking the large coin leaves only small ones to pay the amount
    let too_high = SendFlowAlertState::FeeTooHigh;
    let cases = [(6_000, 20, very_high_fee("34")), (2_000, 100, too_high)];
    check_raised_fees(Some(60_000), cases).await;
}

/// Prices a send of one large coin, makes it spend small ones, then checks what Next answers
async fn check_raised_fees(amount: Option<u64>, cases: [(u64, usize, SendFlowAlertState); 2]) {
    for (small, count, expected) in cases {
        let context = format!("{amount:?} with {count} coins of {small} sats");
        let mut chain = OfflineChain::new();
        let all = chain.receive(&[vec![65_000], vec![small; count]].concat());
        let wallet = chain.open();
        let set_spendable = |coins: &[OutPoint], spendable| {
            let coins = coins.to_vec();
            wallet.labels.labels.set_output_spendability_for_outpoints(coins, spendable).unwrap();
        };

        set_spendable(&all[1..], false);
        let send = send_flow(&wallet, 20.0).await;
        match amount {
            Some(amount) => send.state.lock().amount_sats = Some(amount),
            None => send.select_max_send().await.expect("Max is selected"),
        }
        send.get_or_update_fee_rate_options().await;
        let quoted = shown_fee(&send).expect("the send is priced");
        let sending = send.amount_sats();
        assert!(quoted * 20 < sending, "{context}: a fee of {quoted} already warns");

        set_spendable(&all[1..], true);
        if amount.is_some() {
            set_spendable(&all[..1], false);
        }

        let alert = first_answer(&send).await.expect_err("the higher fee needs an answer");
        assert_eq!(alert, expected, "{context}");
        assert_eq!(send.amount_sats(), sending, "{context}");
        assert!(pushed_details().is_none(), "{context}");
        let shown = shown_fee(&send).expect("the higher fee is shown");
        assert!(shown > quoted, "{context}: {shown} after {quoted}");
        if amount.is_none() {
            assert_eq!(shown_max(&send), (sending, shown), "{context}");
        }

        let reserved = call!(wallet.manager.actor.reserved_change_for_test()).await.unwrap();
        assert_eq!(reserved, Vec::<u32>::new(), "{context}: a build nobody saw kept its change");

        // Send Anyway approves the fee the warning was about
        if let SendFlowAlertState::Warning(_) = expected {
            let details = next(&send).await.expect("the answered warning lets the send through");
            assert_eq!(details.fee_total.to_sat(), shown, "{context}");
            assert_eq!(details.sending_amount.to_sat(), sending, "{context}");
        }
    }
}

/// Every fee the picker shows, and the fee of the selected speed
fn picker_fees(send: &RustSendFlowManager) -> ([Option<u64>; 3], Option<u64>) {
    let options = send.fee_rate_options().expect("the picker has speeds");
    let fees = [options.fast, options.medium, options.slow];

    (fees.map(|option| option.total_fee.map(|fee| fee.to_sat())), shown_fee(send))
}

/// What the wallet pays now for the same send at each speed, from transactions it builds
async fn built_fees(wallet: &LockTestWallet, amount: Option<u64>) -> [Option<u64>; 3] {
    let mut fees = [None; 3];
    for (fee, sat_per_vb) in fees.iter_mut().zip(PICKER_RATES) {
        let to = Arc::new(external_recipient());
        let rate = fee_rate(sat_per_vb);
        let built = match amount {
            Some(amount) => wallet.manager.confirm_txn(Amount::from_sat(amount), to, rate).await,
            None => wallet.manager.confirm_max_txn(to, rate).await,
        };

        *fee = Some(built.expect("each speed is payable").fee_total.to_sat());
    }

    fees
}

/// Fast, medium and slow, with medium selected
const PICKER_RATES: [f32; 3] = [22.0, 20.0, 18.0];

/// Prices a send of 60,000 sats or Max, then changes which coins are locked so that the same send
/// costs more, or less, than the quote
async fn send_with_an_old_quote(
    amount: Option<u64>,
    costs_more: bool,
) -> (LockTestWallet, Arc<RustSendFlowManager>) {
    // coins no other test uses, since wallets that share a database can't save the same draft
    let large = 64_000;

    // Max keeps its amount when each coin it gains or loses pays exactly its own input fee
    let small = if amount.is_some() { vec![6_000; 20] } else { vec![1_360; 8] };
    let mut chain = OfflineChain::new();
    let all = chain.receive(&[vec![large], small].concat());
    let wallet = chain.open();
    let set_costly = |costly: bool| {
        let labels = &wallet.labels.labels;
        labels.set_output_spendability_for_outpoints(all[1..].to_vec(), costly).unwrap();
        if amount.is_some() {
            labels.set_output_spendability_for_outpoints([all[0]], !costly).unwrap();
        }
    };

    set_costly(!costs_more);
    let send = send_flow(&wallet, 20.0).await;
    let [fast, medium, slow] = PICKER_RATES;
    send.state.lock().fee_rate_options_base = Some(Arc::new(FeeRateOptions {
        fast: FeeRateOption::new(FeeSpeed::Fast, fast),
        medium: FeeRateOption::new(FeeSpeed::Medium, medium),
        slow: FeeRateOption::new(FeeSpeed::Slow, slow),
    }));

    match amount {
        Some(amount) => send.state.lock().amount_sats = Some(amount),
        None => send.select_max_send().await.expect("Max is selected"),
    }
    send.get_or_update_fee_rate_options().await;

    let quoted = built_fees(&wallet, amount).await;
    assert_eq!(picker_fees(&send), (quoted, quoted[1]), "{amount:?} starts with a good quote");
    set_costly(costs_more);
    (wallet, send)
}

#[tokio::test(flavor = "current_thread")]
async fn the_fee_picker_keeps_the_raised_fees_after_the_warning_is_closed() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;

    for amount in [None, Some(60_000)] {
        let (wallet, send) = send_with_an_old_quote(amount, true).await;
        let (quoted, _) = picker_fees(&send);
        let warning = first_answer(&send).await.expect_err("the raised fee needs an answer");
        assert!(matches!(warning, SendFlowAlertState::Warning(_)), "{amount:?}: {warning:?}");

        let raised = built_fees(&wallet, amount).await;
        assert!(raised.iter().zip(quoted).all(|(raised, quoted)| *raised > quoted));
        assert_eq!(picker_fees(&send), (raised, raised[1]), "{amount:?} behind the warning");

        // the warning is closed, and the picker sends back the speed that was already selected
        let medium = send.fee_rate_options().expect("the picker has speeds").medium;
        send.clone().dispatch(Action::SelectFeeRate(Arc::new(medium)));
        assert_eq!(picker_fees(&send), (raised, raised[1]), "{amount:?} after selecting again");

        send.get_or_update_fee_rate_options().await;
        assert_eq!(picker_fees(&send), (raised, raised[1]), "{amount:?} after pricing again");

        // one Send Anyway is enough, so nothing priced after the warning took the answer back
        let again = first_answer(&send).await.expect_err("the raised fee still warns");
        assert_eq!(again, warning, "{amount:?}");
        let SendFlowAlertState::Warning(warning) = again else { unreachable!() };
        send.clone().dispatch(Action::AcknowledgeWarningAndFinalize(warning.kind()));
        let details = answer(&send).await.expect("the answered warning lets the send through");
        assert_eq!(Some(details.fee_total.to_sat()), raised[1], "{amount:?}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn the_fee_picker_follows_a_send_that_costs_less_than_its_quote() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;

    for amount in [None, Some(60_000)] {
        let (wallet, send) = send_with_an_old_quote(amount, false).await;
        let (quoted, _) = picker_fees(&send);
        let details = next(&send).await.expect("the cheaper send reaches approval");

        let lowered = built_fees(&wallet, amount).await;
        assert!(lowered.iter().zip(quoted).all(|(lowered, quoted)| *lowered < quoted));
        assert_eq!(Some(details.fee_total.to_sat()), lowered[1], "{amount:?}");
        assert_eq!(picker_fees(&send), (lowered, lowered[1]), "{amount:?}");
    }
}
