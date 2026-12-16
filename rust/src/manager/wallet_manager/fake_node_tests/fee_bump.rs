//! Speeding up a pending payment by replacing it with one that pays a higher fee, against a fake
//! node that enforces Bitcoin Core's replacement rules

use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use act_zero::call;
use bdk_wallet::{KeychainKind, SignOptions, Wallet as BdkWallet};
use bip39::Mnemonic;
use bitcoin::{
    Amount, FeeRate as BdkFeeRate, OutPoint, ScriptBuf, Sequence, Transaction as BdkTransaction,
    TxIn, TxOut, Txid, Witness, absolute::LockTime, transaction::Version,
};
use cove_fake_node::TxLocation;

use super::{
    Fixture, Msg, ScreenUpdates, fresh_mnemonic, listed_label, paste_hardware_export,
    receive_script, transaction_list, tx_id, wait_for_refresh_to_settle,
};
use crate::manager::fee_bump_manager::{
    FeeBumpManagerAction as Action, FeeBumpManagerReconcileMessage as Message,
    FeeBumpManagerReconciler, FeeBumpPayment, FeeBumpStatus, RustFeeBumpManager,
};
use crate::{
    database::Database,
    label_manager::LabelManager,
    manager::{
        import_wallet_manager::import_mnemonic_with_target,
        wallet_manager::{Error, RustWalletManager, TransactionLockState},
    },
    mnemonic::MnemonicExt as _,
    network::Network,
    transaction::{
        FeeRate, Transaction, TxId,
        fee_bump::{
            FeeBumpBlocker, FeeBumpConfirmContext, FeeBumpError, PreviousFee, ReplacementFunding,
        },
        ffi::BitcoinTransaction,
        pending_send::PendingSendStatus,
    },
    wallet::{
        Address, Wallet, WalletAddressType,
        metadata::{WalletId, WalletMode, WalletType},
    },
};

/// Signs as the hot wallet does, or as a hardware wallet holding `mnemonic` would
fn signer(mnemonic: &Mnemonic, network: Network) -> BdkWallet {
    mnemonic
        .clone()
        .into_descriptors(None, network, WalletAddressType::NativeSegwit)
        .into_create_params()
        .network(network.into())
        .create_wallet_no_persist()
        .expect("the signer wallet builds")
}

fn sign(signer: &BdkWallet, mut psbt: bitcoin::Psbt) -> BdkTransaction {
    assert!(signer.sign(&mut psbt, SignOptions::default()).unwrap(), "fully signed");
    psbt.extract_tx().expect("the signed transaction extracts")
}

/// Someone else's first address
fn outside_address(network: Network) -> Address {
    let script = fresh_mnemonic()
        .into_descriptors(None, network, WalletAddressType::NativeSegwit)
        .external
        .extended_descriptor
        .at_derivation_index(0)
        .unwrap()
        .script_pubkey();

    Address::new(bitcoin::Address::from_script(&script, bitcoin::Network::Signet).unwrap())
}

fn sat_per_vb(sat_per_vb: u32) -> BdkFeeRate {
    BdkFeeRate::from_sat_per_vb_u32(sat_per_vb)
}

/// A hot wallet whose receive addresses 0.. were paid `amounts` in confirmed transactions
async fn funded_wallet(
    fx: &mut Fixture,
    amounts: &[u64],
) -> (Mnemonic, RustWalletManager, ScreenUpdates, Vec<Txid>) {
    let mnemonic = fresh_mnemonic();
    let wallet =
        import_mnemonic_with_target(mnemonic.clone(), fx.network, WalletMode::Main).unwrap();

    let (manager, mut screen) = fx.open(wallet.id.clone());
    let mut fundings = Vec::new();
    for (index, amount) in (0..).zip(amounts) {
        let script = receive_script(&manager, index).await;
        fundings.push(fx.node.chain().pay(&script, Amount::from_sat(*amount)));
    }

    fx.node.chain().confirm_together(&fundings);
    manager.start_wallet_scan().await.expect("the scan starts");
    screen.until_scan_settles().await;

    (mnemonic, manager, screen, fundings)
}

/// Builds, signs and broadcasts a payment as Send does, and waits for the refresh after it
async fn pay(
    manager: &RustWalletManager,
    screen: &mut ScreenUpdates,
    signer: &BdkWallet,
    to: &Address,
    amount: u64,
    fee_rate: BdkFeeRate,
) -> Txid {
    let psbt = call!(manager.actor.build_tx(Amount::from_sat(amount), to.clone(), fee_rate))
        .await
        .expect("the wallet actor answers")
        .expect("the payment builds");

    broadcast(manager, screen, sign(signer, psbt)).await
}

async fn broadcast(
    manager: &RustWalletManager,
    screen: &mut ScreenUpdates,
    tx: BdkTransaction,
) -> Txid {
    let txid = tx.compute_txid();
    screen.seen.clear();
    manager
        .broadcast_transaction(Arc::new(BitcoinTransaction(tx)))
        .await
        .expect("the node accepts the transaction");

    wait_for_refresh_to_settle(screen).await;
    txid
}

async fn refresh(manager: &RustWalletManager, screen: &mut ScreenUpdates) {
    screen.seen.clear();
    manager.force_wallet_scan().await.expect("the refresh starts");
    wait_for_refresh_to_settle(screen).await;
}

/// Waits for the wall clock to pass the second the wallet last saw `txid` in: it counts seen times
/// in whole seconds and keeps whichever of two double spends it saw last, so a replacement a sync
/// finds within that same second ties with `txid` and only the txids decide which one it lists
async fn wait_past_last_seen(manager: &RustWalletManager, txid: Txid) {
    let last_seen = transaction_list(manager)
        .await
        .into_iter()
        .find_map(|listed| match listed {
            Transaction::Unconfirmed(pending) if pending.txid.0 == txid => Some(pending.last_seen),
            _ => None,
        })
        .expect("the transaction is pending");

    while SystemTime::now().duration_since(UNIX_EPOCH).expect("the clock is past 1970").as_secs()
        <= last_seen
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn blocker(manager: &RustWalletManager, txid: Txid) -> FeeBumpBlocker {
    match manager.fee_bump_target(txid).await {
        Err(FeeBumpError::Blocked(blocker)) => blocker,
        other => panic!("expected {txid} to be blocked, got {other:?}"),
    }
}

/// An unsigned transaction the fake node takes into its mempool without checking scripts, for
/// shapes this wallet never builds itself
fn unchecked_spend(inputs: &[OutPoint], outputs: Vec<TxOut>) -> BdkTransaction {
    let input = inputs
        .iter()
        .map(|outpoint| TxIn {
            previous_output: *outpoint,
            script_sig: ScriptBuf::new(),
            sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
            witness: Witness::new(),
        })
        .collect();

    BdkTransaction { version: Version::TWO, lock_time: LockTime::ZERO, input, output: outputs }
}

fn output(to: &Address, amount: u64) -> TxOut {
    TxOut { value: Amount::from_sat(amount), script_pubkey: to.script_pubkey() }
}

/// The pending send status the home screen's row for `txid` shows
async fn listed_pending_send(manager: &RustWalletManager, txid: Txid) -> Option<PendingSendStatus> {
    let listed = transaction_list(manager)
        .await
        .into_iter()
        .find(|transaction| transaction.id().0 == txid)
        .expect("the transaction is listed");

    match listed {
        Transaction::Unconfirmed(unconfirmed) => unconfirmed.pending_send(),
        Transaction::Confirmed(_) => panic!("{txid} is confirmed"),
    }
}

async fn details_pending_send(
    manager: &RustWalletManager,
    txid: Txid,
) -> Option<PendingSendStatus> {
    manager.transaction_details(tx_id(txid)).await.expect("the details load").pending_send()
}

/// The fee `txid` paid, as the fee history lists it
async fn paid(manager: &RustWalletManager, txid: Txid) -> PreviousFee {
    let details = manager.transaction_details(tx_id(txid)).await.unwrap().details();

    PreviousFee {
        tx_id: tx_id(txid),
        fee: Arc::new(details.fee.expect("a send's fee is known")),
        fee_rate: Arc::new(details.fee_rate.expect("a send's fee rate is known")),
    }
}

/// The confirm context of a bump of a payment with change, which `previous` paid before
fn bump_of(previous: &PreviousFee) -> FeeBumpConfirmContext {
    FeeBumpConfirmContext {
        package: None,
        child: None,
        original: previous.tx_id.clone(),
        previous_fee: previous.fee.clone(),
        previous_fee_rate: previous.fee_rate.clone(),
        recipient_receives_less: None,
    }
}

/// Shortens how long a send stays recent and becomes delayed while it lives
struct PendingSendDelay;

impl PendingSendDelay {
    fn set(secs: u64) -> Self {
        // SAFETY: tests that read the variable hold the global state test lock
        unsafe { std::env::set_var("COVE_UI_TEST_PENDING_SEND_DELAY_SECS", secs.to_string()) };
        Self
    }
}

impl Drop for PendingSendDelay {
    fn drop(&mut self) {
        // SAFETY: as in `set`
        unsafe { std::env::remove_var("COVE_UI_TEST_PENDING_SEND_DELAY_SECS") };
    }
}

#[tokio::test(flavor = "current_thread")]
async fn speeding_up_a_payment_replaces_it_at_the_lowest_rate_a_node_accepts() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[100_000]).await;
    let signer = signer(&mnemonic, fx.network);
    let destination = outside_address(fx.network);

    let sent = pay(&manager, &mut screen, &signer, &destination, 10_000, sat_per_vb(2)).await;
    let details = manager.transaction_details(tx_id(sent)).await.unwrap().details();
    manager
        .label_manager()
        .insert_or_update_labels_for_txn(details, "Rent".into(), None)
        .expect("the label saves");

    // one step above the original's 2 sat/vB at least
    let target = manager.fee_bump_target(sent).await.expect("the payment can be sped up");
    let crate::manager::wallet_manager::actor::fee_bump::Plan::Replace(original) =
        target.basis.plan
    else {
        panic!("expected a replacement")
    };
    assert!(target.minimum_fee_rate >= sat_per_vb(3), "{target:?}");

    // the minimum is rounded up to a 0.1 sat/vB step, so only the original's own rate is
    // certain to be refused
    let refused = manager.confirm_fee_bump_txn(sent, FeeRate::from(original.fee_rate())).await;
    assert!(matches!(refused, Err(FeeBumpError::FeeRateTooLow { .. })), "{refused:?}");

    // the replacement keeps the recipient and amount, and the node takes it at the minimum
    let confirm = manager
        .confirm_fee_bump_txn(sent, FeeRate::from(target.minimum_fee_rate))
        .await
        .expect("the replacement builds");

    assert_eq!(confirm.sending_amount().to_sat(), 10_000);
    assert_eq!(confirm.sending_to().to_string(), destination.to_string());
    assert!(confirm.fee_total.to_sat() > original.fee.to_sat());

    let replacement = broadcast(&manager, &mut screen, sign(&signer, confirm.psbt().0)).await;
    assert_eq!(fx.node.chain().location(sent), None, "the node dropped the original");
    assert_eq!(fx.node.chain().location(replacement), Some(TxLocation::Mempool));

    // the list shows the replacement in the original's place, with its label
    let listed = transaction_list(&manager).await;
    assert!(listed.iter().any(|transaction| transaction.id().0 == replacement));
    assert!(listed.iter().all(|transaction| transaction.id().0 != sent));
    assert_eq!(listed_label(&manager, replacement).await.as_deref(), Some("Rent"));
    assert_eq!(blocker(&manager, sent).await, FeeBumpBlocker::Replaced);

    // the replacement can be sped up again, from its own higher rate
    let again = manager.fee_bump_target(replacement).await.expect("the replacement can be sped up");
    assert!(again.minimum_fee_rate > target.minimum_fee_rate);

    fx.node.chain().confirm(replacement);
    refresh(&manager, &mut screen).await;
    assert_eq!(blocker(&manager, replacement).await, FeeBumpBlocker::Confirmed);
}

#[tokio::test(flavor = "current_thread")]
async fn transactions_that_cannot_be_sped_up_say_why() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[100_000]).await;

    let signer = signer(&mnemonic, fx.network);
    let destination = outside_address(fx.network);
    let other = outside_address(fx.network);

    // a payment received, still pending
    let script = receive_script(&manager, 5).await;
    let received = fx.node.chain().pay(&script, Amount::from_sat(5_000));
    refresh(&manager, &mut screen).await;
    assert_eq!(blocker(&manager, received).await, FeeBumpBlocker::UnknownPackage);

    // spending a payment's change pends behind it, so the later payment is the one to speed up
    let first = pay(&manager, &mut screen, &signer, &destination, 90_000, sat_per_vb(2)).await;
    let draft = manager.confirm_fee_bump_txn(first, FeeRate::from(sat_per_vb(20))).await.unwrap();
    let second = pay(&manager, &mut screen, &signer, &destination, 5_000, sat_per_vb(2)).await;
    let second_tx = fx.node.chain().tx(second).unwrap().tx;
    assert!(second_tx.input.iter().any(|input| input.previous_output.txid == first));
    assert_eq!(
        manager.fee_bump_target(first).await.unwrap(),
        manager.fee_bump_target(second).await.unwrap()
    );
    manager.fee_bump_target(second).await.expect("the later payment can be sped up");

    // the original gained a dependent payment while the replacement was out for signing
    let signed = sign(&signer, draft.psbt().0);
    let result = manager.broadcast_transaction(Arc::new(BitcoinTransaction(signed))).await;
    assert!(matches!(result, Err(Error::BroadcastError(message))
        if message == FeeBumpBlocker::PendingDescendant.user_message()));
    assert_eq!(fx.node.chain().location(second), Some(TxLocation::Mempool));

    // two more confirmed coins for the spends below, funded after the payments so neither
    // payment spends them, since a double spend would replace a payment in the wallet's view
    let mut coins = Vec::new();
    for index in [6, 7] {
        let script = receive_script(&manager, index).await;
        coins.push(fx.node.chain().pay(&script, Amount::from_sat(30_000)));
    }

    fx.node.chain().confirm_together(&coins);

    // a payjoin-like spend of this wallet's coin together with someone else's
    let foreign = fx.node.chain().pay(&other.script_pubkey(), Amount::from_sat(10_000));
    let coin = OutPoint { txid: coins[0], vout: 0 };
    let foreign_coin = OutPoint { txid: foreign, vout: 0 };
    let mixed = unchecked_spend(&[coin, foreign_coin], vec![output(&destination, 38_000)]);
    let mixed = fx.node.chain().add_to_mempool(mixed);

    // a batch paying two people
    let coin = OutPoint { txid: coins[1], vout: 0 };
    let batch =
        unchecked_spend(&[coin], vec![output(&destination, 10_000), output(&other, 19_000)]);
    let batch = fx.node.chain().add_to_mempool(batch);

    refresh(&manager, &mut screen).await;
    assert_eq!(blocker(&manager, mixed).await, FeeBumpBlocker::ForeignInputs);
    assert_eq!(blocker(&manager, batch).await, FeeBumpBlocker::MultipleRecipients);

    // a watch-only wallet can't sign a replacement
    manager.set_wallet_type(WalletType::WatchOnly).await.expect("the wallet type changes");
    assert_eq!(blocker(&manager, second).await, FeeBumpBlocker::WatchOnly);
    manager.set_wallet_type(WalletType::Hot).await.expect("the wallet type changes");

    fx.node.chain().confirm_together(&[first, second]);
    refresh(&manager, &mut screen).await;
    assert_eq!(blocker(&manager, second).await, FeeBumpBlocker::Confirmed);
}

#[tokio::test(flavor = "current_thread")]
async fn a_second_bump_preserves_the_payment_after_change_becomes_dust() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[100_000]).await;
    let signer = signer(&mnemonic, fx.network);
    let destination = outside_address(fx.network);

    let sent = pay(&manager, &mut screen, &signer, &destination, 99_000, sat_per_vb(2)).await;
    assert_eq!(fx.node.chain().tx(sent).unwrap().tx.output.len(), 2);

    let first = manager.confirm_fee_bump_txn(sent, FeeRate::from(sat_per_vb(6))).await.unwrap();
    let bumped = broadcast(&manager, &mut screen, sign(&signer, first.psbt().0)).await;
    assert_eq!(fx.node.chain().tx(bumped).unwrap().tx.output.len(), 1);

    let rate = FeeRate::from(sat_per_vb(15));
    let unfunded = manager.confirm_fee_bump_txn(bumped, rate).await;
    assert!(matches!(unfunded, Err(FeeBumpError::InsufficientFunds { .. })));

    let script = receive_script(&manager, 3).await;
    let funding = fx.node.chain().pay(&script, Amount::from_sat(20_000));
    fx.node.chain().confirm(funding);
    refresh(&manager, &mut screen).await;

    let second = manager.confirm_fee_bump_txn(bumped, rate).await.unwrap();
    assert_eq!(second.sending_amount().to_sat(), 99_000);
    assert_eq!(second.sending_to().to_string(), destination.to_string());
}

#[tokio::test(flavor = "current_thread")]
async fn a_max_send_is_sped_up_from_the_amount_sent() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (mnemonic, manager, mut screen, fundings) = funded_wallet(&mut fx, &[50_000]).await;
    let signer = signer(&mnemonic, fx.network);
    let destination = outside_address(fx.network);

    // sending everything leaves no change to pay a higher fee from
    let drain =
        call!(manager.actor.build_ephemeral_drain_tx(destination.clone(), sat_per_vb(2).into()))
            .await
            .unwrap()
            .expect("the max send builds");

    let sent_amount = drain.unsigned_tx.output[0].value;
    let sent = broadcast(&manager, &mut screen, sign(&signer, drain)).await;

    // a confirmed coin received since must stay out of the replacement
    let script = receive_script(&manager, 3).await;
    let funding = fx.node.chain().pay(&script, Amount::from_sat(20_000));
    fx.node.chain().confirm(funding);
    refresh(&manager, &mut screen).await;

    let target = manager.fee_bump_target(sent).await.expect("the amount sent pays for the bump");
    let crate::manager::wallet_manager::actor::fee_bump::Plan::Replace(original) =
        target.basis.plan
    else {
        panic!("expected a replacement")
    };
    assert_eq!(original.funding, ReplacementFunding::Amount { sent: sent_amount });

    let confirm = manager
        .confirm_fee_bump_txn(sent, FeeRate::from(target.minimum_fee_rate))
        .await
        .expect("the replacement builds");

    // the recipient receives less by exactly the extra fee
    let extra_fee = confirm.fee_total.0.checked_sub(original.fee).unwrap();
    assert!(extra_fee > Amount::ZERO);
    assert_eq!(confirm.sending_amount().0, sent_amount.checked_sub(extra_fee).unwrap());

    let replacement = broadcast(&manager, &mut screen, sign(&signer, confirm.psbt().0)).await;
    assert_eq!(fx.node.chain().location(sent), None, "the node dropped the original");
    assert_eq!(fx.node.chain().location(replacement), Some(TxLocation::Mempool));

    let replacement_tx = fx.node.chain().tx(replacement).unwrap().tx;
    let inputs = replacement_tx.input.iter().map(|input| input.previous_output).collect::<Vec<_>>();
    assert_eq!(
        inputs,
        vec![OutPoint { txid: fundings[0], vout: 0 }],
        "the same inputs, no new coin"
    );
    assert_eq!(replacement_tx.output.len(), 1);
    assert_eq!(replacement_tx.output[0].script_pubkey, destination.script_pubkey());
    assert_eq!(replacement_tx.output[0].value, sent_amount.checked_sub(extra_fee).unwrap());

    // a rate that would shrink the one output below dust has nothing left to pay it from
    let too_high = manager.fee_bump_preview(replacement, FeeRate::from(sat_per_vb(500))).await;
    assert!(matches!(too_high, Err(FeeBumpError::InsufficientFunds { .. })), "{too_high:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_pending_send_is_judged_again_when_the_medium_rate_moves() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();

    // a Medium of 1.5 sat/vB, under the send's 2
    let _fees = crate::fee_client::test_support::cache_fees(fee_response(1.0, 1.2, 1.5, 2.0));
    let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[100_000]).await;
    let signer = signer(&mnemonic, fx.network);
    let destination = outside_address(fx.network);

    // waiting after a second and past the delay after 2, but paying above Medium it waits
    let _delay = PendingSendDelay::set(2);
    let sent = pay(&manager, &mut screen, &signer, &destination, 10_000, sat_per_vb(2)).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        matches!(
            listed_pending_send(&manager, sent).await,
            Some(PendingSendStatus::Waiting { bumpable: true, .. })
        ),
        "a send paying above Medium is never delayed"
    );

    // Medium rising above the send's rate makes it late, with no sync and no threshold crossed
    screen.seen.clear();
    let _fees = crate::fee_client::test_support::cache_fees(fee_response(2.0, 3.0, 5.0, 8.0));
    screen
        .until("the pending send's details to count as delayed", |message| {
            matches!(
                message,
                Msg::TransactionDetailsUpdated(presentation)
                    if presentation.tx_id().0 == sent
                        && matches!(presentation.pending_send(), Some(PendingSendStatus::Delayed { .. }))
            )
        })
        .await;
}

/// Network rates as the fee server returns them
fn fee_response(
    economy: f32,
    hour: f32,
    half_hour: f32,
    fastest: f32,
) -> crate::fee_client::FeeResponse {
    crate::fee_client::FeeResponse {
        fastest_fee: fastest,
        half_hour_fee: half_hour,
        hour_fee: hour,
        economy_fee: economy,
        minimum_fee: economy,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_replacement_a_sync_finds_first_still_takes_over_from_the_original() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[100_000]).await;
    let signer = signer(&mnemonic, fx.network);
    let destination = outside_address(fx.network);

    let sent = pay(&manager, &mut screen, &signer, &destination, 10_000, sat_per_vb(2)).await;
    let details = manager.transaction_details(tx_id(sent)).await.unwrap().details();
    manager
        .label_manager()
        .insert_or_update_labels_for_txn(details, "Rent".into(), None)
        .expect("the label saves");

    let target = manager.fee_bump_target(sent).await.expect("the payment can be sped up");
    let confirm = manager
        .confirm_fee_bump_txn(sent, FeeRate::from(target.minimum_fee_rate))
        .await
        .expect("the replacement builds");

    manager.toggle_transaction_lock_state(tx_id(sent)).await.unwrap();

    // the node takes the replacement and a sync finds it before the broadcast result arrives,
    // so the wallet already shows it in the original's place. A real replacement comes seconds
    // after the original was last seen, so the sync happens after that second here too
    wait_past_last_seen(&manager, sent).await;
    let replacement = sign(&signer, confirm.psbt().0);
    let replacement_txid = fx.node.chain().broadcast(replacement.clone()).unwrap();
    refresh(&manager, &mut screen).await;
    assert!(transaction_list(&manager).await.iter().all(|listed| listed.id().0 != sent));

    assert_eq!(
        manager.transaction_lock_state(tx_id(replacement_txid)).await.unwrap(),
        TransactionLockState::Locked
    );

    assert_eq!(listed_label(&manager, replacement_txid).await.as_deref(), Some("Rent"));

    // the late result must not undo an explicit unlock after the scan
    manager.toggle_transaction_lock_state(tx_id(replacement_txid)).await.unwrap();
    broadcast(&manager, &mut screen, replacement).await;
    assert_eq!(
        manager.transaction_lock_state(tx_id(replacement_txid)).await.unwrap(),
        TransactionLockState::Unlocked
    );

    assert_eq!(listed_label(&manager, replacement_txid).await.as_deref(), Some("Rent"));
    assert_eq!(blocker(&manager, sent).await, FeeBumpBlocker::Replaced);
}

#[tokio::test(flavor = "current_thread")]
async fn a_double_spend_paying_someone_else_keeps_no_label() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[100_000]).await;
    let signer = signer(&mnemonic, fx.network);
    let destination = outside_address(fx.network);

    let sent = pay(&manager, &mut screen, &signer, &destination, 10_000, sat_per_vb(2)).await;
    let details = manager.transaction_details(tx_id(sent)).await.unwrap().details();
    manager
        .label_manager()
        .insert_or_update_labels_for_txn(details, "Rent".into(), None)
        .expect("the label saves");

    // another device spends the same coin at a higher fee, but pays someone else
    let target = manager.fee_bump_target(sent).await.expect("the payment can be sped up");
    let confirm = manager
        .confirm_fee_bump_txn(sent, FeeRate::from(target.minimum_fee_rate))
        .await
        .expect("the replacement builds");

    let mut psbt = confirm.psbt().0;
    let someone_else = outside_address(fx.network).script_pubkey();
    let recipient = psbt
        .unsigned_tx
        .output
        .iter_mut()
        .find(|output| !signer.is_mine(output.script_pubkey.clone()))
        .expect("the payment has a recipient");

    recipient.script_pubkey = someone_else;

    let double_spend = broadcast(&manager, &mut screen, sign(&signer, psbt)).await;
    assert_eq!(listed_label(&manager, double_spend).await, None);
    assert_eq!(blocker(&manager, sent).await, FeeBumpBlocker::Replaced);
}

#[tokio::test(flavor = "current_thread")]
async fn a_label_deleted_from_a_replacement_stays_deleted_on_the_next_bump() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[100_000]).await;
    let signer = signer(&mnemonic, fx.network);
    let destination = outside_address(fx.network);

    let sent = pay(&manager, &mut screen, &signer, &destination, 10_000, sat_per_vb(2)).await;
    let details = manager.transaction_details(tx_id(sent)).await.unwrap().details();
    manager
        .label_manager()
        .insert_or_update_labels_for_txn(details, "Rent".into(), None)
        .expect("the label saves");

    let target = manager.fee_bump_target(sent).await.expect("the payment can be sped up");
    let confirm = manager
        .confirm_fee_bump_txn(sent, FeeRate::from(target.minimum_fee_rate))
        .await
        .expect("the replacement builds");

    let first = broadcast(&manager, &mut screen, sign(&signer, confirm.psbt().0)).await;
    assert_eq!(listed_label(&manager, first).await.as_deref(), Some("Rent"));

    manager.label_manager().delete_labels_for_txn(tx_id(first)).expect("the label deletes");
    assert_eq!(listed_label(&manager, first).await, None);

    // the original still holds the label, but the user removed it from the payment since
    let target = manager.fee_bump_target(first).await.expect("the replacement can be sped up");
    let confirm = manager
        .confirm_fee_bump_txn(first, FeeRate::from(target.minimum_fee_rate))
        .await
        .expect("the second replacement builds");

    let second = broadcast(&manager, &mut screen, sign(&signer, confirm.psbt().0)).await;
    assert_eq!(listed_label(&manager, second).await, None);
}

/// Removes a second test wallet when the test ends, since the fixture removes only the one it
/// opened
struct RemoveWallet(WalletId);

impl Drop for RemoveWallet {
    fn drop(&mut self) {
        crate::wallet::test_support::remove_wallet(&self.0);
    }
}

/// Waits for transfer labelling, which runs off the wallet actor, to label `txid` in `wallet`
async fn transfer_label(wallet: &WalletId, txid: Txid) -> String {
    let labels = LabelManager::try_new(wallet.clone()).expect("the wallet's labels open");
    let written = async {
        loop {
            if let Some(label) = labels.transaction_label(tx_id(txid)).expect("the label reads") {
                return label;
            }

            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };

    tokio::time::timeout(Duration::from_secs(10), written).await.expect("the label was written")
}

#[tokio::test(flavor = "current_thread")]
async fn a_sped_up_transfer_keeps_the_labels_the_user_left_on_each_side() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[100_000]).await;
    let signer = signer(&mnemonic, fx.network);

    let savings =
        import_mnemonic_with_target(fresh_mnemonic(), fx.network, WalletMode::Main).unwrap();
    let _savings = RemoveWallet(savings.id.clone());
    let to_savings = Wallet::try_load_persisted(savings.id.clone())
        .expect("the savings wallet loads")
        .bdk
        .peek_address(KeychainKind::External, 0)
        .address;

    let to_savings = Address::new(to_savings);
    let sent = pay(&manager, &mut screen, &signer, &to_savings, 10_000, sat_per_vb(2)).await;
    let sender_id = manager.id.clone();
    assert_eq!(transfer_label(&sender_id, sent).await, format!("Transfer to {}", savings.name));
    assert!(transfer_label(&savings.id, sent).await.starts_with("Transfer from "));

    // the sender drops its label and savings renames its own
    let savings_labels = LabelManager::try_new(savings.id.clone()).unwrap();
    manager.label_manager().delete_labels_for_txn(tx_id(sent)).expect("the label deletes");
    savings_labels.delete_labels_for_txn(tx_id(sent)).expect("the label deletes");
    savings_labels
        .label_transaction_if_unlabeled(TxId::from(sent), "Tax reserve".into())
        .expect("the label saves");

    let target = manager.fee_bump_target(sent).await.expect("the payment can be sped up");
    let confirm = manager
        .confirm_fee_bump_txn(sent, FeeRate::from(target.minimum_fee_rate))
        .await
        .expect("the replacement builds");

    let bumped = broadcast(&manager, &mut screen, sign(&signer, confirm.psbt().0)).await;
    assert_eq!(transfer_label(&savings.id, bumped).await, "Tax reserve");
    assert_eq!(listed_label(&manager, bumped).await, None);
    assert_eq!(manager.label_manager().transaction_label(tx_id(bumped)).unwrap(), None);
}

#[tokio::test(flavor = "current_thread")]
async fn locked_change_stays_locked_in_the_replacement() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[100_000]).await;
    let signer = signer(&mnemonic, fx.network);
    let destination = outside_address(fx.network);

    let sent = pay(&manager, &mut screen, &signer, &destination, 10_000, sat_per_vb(2)).await;
    let locked = manager.toggle_transaction_lock_state(tx_id(sent)).await.unwrap();
    assert_eq!(locked, TransactionLockState::Locked);

    let target = manager.fee_bump_target(sent).await.expect("the payment can be sped up");
    let confirm = manager
        .confirm_fee_bump_txn(sent, FeeRate::from(target.minimum_fee_rate))
        .await
        .expect("the replacement builds");

    let replacement = broadcast(&manager, &mut screen, sign(&signer, confirm.psbt().0)).await;
    let state = manager.transaction_lock_state(tx_id(replacement)).await.unwrap();
    assert_eq!(state, TransactionLockState::Locked, "the replacement's change keeps the lock");

    // the original's change is still locked, but the user unlocked the payment since
    let unlocked = manager.toggle_transaction_lock_state(tx_id(replacement)).await.unwrap();
    assert_eq!(unlocked, TransactionLockState::Unlocked);

    let target =
        manager.fee_bump_target(replacement).await.expect("the replacement can be sped up");
    let confirm = manager
        .confirm_fee_bump_txn(replacement, FeeRate::from(target.minimum_fee_rate))
        .await
        .expect("the second replacement builds");

    let second = broadcast(&manager, &mut screen, sign(&signer, confirm.psbt().0)).await;
    let state = manager.transaction_lock_state(tx_id(second)).await.unwrap();
    assert_eq!(state, TransactionLockState::Unlocked, "an unlock isn't undone by the next bump");
}

#[tokio::test(flavor = "current_thread")]
async fn a_hardware_wallet_signs_the_replacement_it_exports() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();

    let mnemonic = fresh_mnemonic();
    let descriptor =
        mnemonic.clone().into_descriptors(None, fx.network, WalletAddressType::NativeSegwit);
    let script = descriptor.external.extended_descriptor.at_derivation_index(0).unwrap();
    let funding = fx.node.chain().pay(&script.script_pubkey(), Amount::from_sat(100_000));
    fx.node.chain().confirm(funding);

    let wallet = paste_hardware_export(&mnemonic, fx.network);
    assert_eq!(wallet.metadata.wallet_type, WalletType::Cold);
    let id = wallet.metadata.id.clone();
    drop(wallet);

    let (manager, mut screen) = fx.open(id);
    manager.start_wallet_scan().await.expect("the scan starts");
    screen.until_scan_settles().await;

    // the hardware wallet signs what the app exports, here and for the replacement
    let hardware = signer(&mnemonic, fx.network);
    let destination = outside_address(fx.network);
    let sent = pay(&manager, &mut screen, &hardware, &destination, 10_000, sat_per_vb(2)).await;

    let sent_fee = paid(&manager, sent).await;
    let target = manager.fee_bump_target(sent).await.expect("the payment can be sped up");
    let confirm = manager
        .confirm_fee_bump_txn(sent, FeeRate::from(target.minimum_fee_rate))
        .await
        .expect("the replacement builds");

    // Continue saves the draft with what it replaces before showing the export, and the
    // broadcast settles it
    let confirm = Arc::new(confirm);
    let fee_bump = manager.fee_bump_context(confirm.clone()).await;
    manager.save_unsigned_transaction_internal(confirm.clone(), fee_bump).expect("the draft saves");

    assert_eq!(manager.get_unsigned_transactions().unwrap().len(), 1);

    // every way the signed replacement comes back reads this record to open the confirm screen
    let draft = Database::global()
        .unsigned_transactions()
        .get_tx(&confirm.psbt.tx_id())
        .unwrap()
        .expect("the draft is saved");

    assert_eq!(draft.fee_bump(), Some(bump_of(&sent_fee)), "it returns to confirm as a fee bump");

    let psbt = confirm.psbt().0;
    assert!(
        psbt.inputs.iter().all(|input| !input.bip32_derivation.is_empty()),
        "every input says which key signs it"
    );

    let replacement = broadcast(&manager, &mut screen, sign(&hardware, psbt)).await;
    assert_eq!(fx.node.chain().location(sent), None);
    assert_eq!(fx.node.chain().location(replacement), Some(TxLocation::Mempool));
    assert!(manager.get_unsigned_transactions().unwrap().is_empty(), "the draft was settled");
}

#[tokio::test(flavor = "current_thread")]
async fn a_payment_bumped_twice_keeps_every_earlier_fee_oldest_first() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[100_000]).await;
    let signer = signer(&mnemonic, fx.network);
    let destination = outside_address(fx.network);

    // a new payment replaces nothing, so its confirm screen shows it as a normal send
    let confirm = manager
        .confirm_txn(
            crate::transaction::Amount::from_sat(10_000),
            Arc::new(destination.clone()),
            FeeRate::from(sat_per_vb(2)),
        )
        .await
        .expect("the payment builds");

    let confirm = Arc::new(confirm);
    assert_eq!(manager.fee_bump_context(confirm.clone()).await, None);

    let sent = broadcast(&manager, &mut screen, sign(&signer, confirm.psbt().0)).await;
    let sent_fee = paid(&manager, sent).await;
    assert_eq!(manager.transaction_details(tx_id(sent)).await.unwrap().details().fee_history(), []);

    // each bump's confirm screen knows what it replaces and the fee that one paid
    let target = manager.fee_bump_target(sent).await.expect("the payment can be sped up");
    let first = manager
        .confirm_fee_bump_txn(sent, FeeRate::from(target.minimum_fee_rate))
        .await
        .map(Arc::new)
        .expect("the first replacement builds");

    assert_eq!(manager.fee_bump_context(first.clone()).await, Some(bump_of(&sent_fee)));

    let first = broadcast(&manager, &mut screen, sign(&signer, first.psbt().0)).await;
    let first_fee = paid(&manager, first).await;

    let target = manager.fee_bump_target(first).await.expect("the replacement can be sped up");
    let second = manager
        .confirm_fee_bump_txn(first, FeeRate::from(target.minimum_fee_rate))
        .await
        .map(Arc::new)
        .expect("the second replacement builds");

    assert_eq!(manager.fee_bump_context(second.clone()).await, Some(bump_of(&first_fee)));

    let second = broadcast(&manager, &mut screen, sign(&signer, second.psbt().0)).await;

    // the details list both earlier fees, and the one just before the current is the first bump
    let details = manager.transaction_details(tx_id(second)).await.unwrap().details();
    assert_eq!(details.fee_history(), [sent_fee.clone(), first_fee.clone()]);
    assert_eq!(details.previous_fee(), Some(first_fee.clone()));
    assert!(*first_fee.fee < details.fee.unwrap() && *sent_fee.fee < *first_fee.fee);

    // the history stays once the payment confirms
    fx.node.chain().confirm(second);
    refresh(&manager, &mut screen).await;

    let details = manager.transaction_details(tx_id(second)).await.unwrap().details();
    assert!(details.is_confirmed());
    assert_eq!(details.fee_history(), [sent_fee, first_fee.clone()]);
    assert_eq!(details.previous_fee(), Some(first_fee));
}

#[tokio::test(flavor = "current_thread")]
async fn pending_receipts_and_sends_share_speed_up_without_receipt_delay_warnings() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (mnemonic, manager, mut screen, fundings) =
        funded_wallet(&mut fx, &[100_000, 30_000]).await;

    let signer = signer(&mnemonic, fx.network);
    let destination = outside_address(fx.network);
    let other = outside_address(fx.network);

    // a batch paying two people, which the wallet can't bump, spending the smaller coin before
    // the payment below can pick it
    let coin = OutPoint { txid: fundings[1], vout: 0 };
    let batch =
        unchecked_spend(&[coin], vec![output(&destination, 10_000), output(&other, 19_000)]);
    let batch = fx.node.chain().add_to_mempool(batch);

    let script = receive_script(&manager, 5).await;
    let received = fx.node.chain().pay(&script, Amount::from_sat(5_000));
    refresh(&manager, &mut screen).await;

    let sent = pay(&manager, &mut screen, &signer, &destination, 10_000, sat_per_vb(2)).await;

    let bumpable = Some(PendingSendStatus::Recent { bumpable: true });
    let blocked = Some(PendingSendStatus::Recent { bumpable: false });
    assert_eq!(listed_pending_send(&manager, sent).await, bumpable);
    assert_eq!(listed_pending_send(&manager, batch).await, blocked);
    assert_eq!(listed_pending_send(&manager, received).await, bumpable);

    // details show the same status as the row
    assert_eq!(details_pending_send(&manager, sent).await, bumpable);
    assert_eq!(details_pending_send(&manager, batch).await, blocked);
    assert_eq!(details_pending_send(&manager, received).await, bumpable);

    // a watch-only wallet can't sign a replacement, so nothing it sent is bumpable
    manager.set_wallet_type(WalletType::WatchOnly).await.expect("the wallet type changes");
    assert_eq!(listed_pending_send(&manager, sent).await, blocked);
    manager.set_wallet_type(WalletType::Hot).await.expect("the wallet type changes");

    // a confirmed send has no status
    fx.node.chain().confirm(sent);
    refresh(&manager, &mut screen).await;
    assert_eq!(details_pending_send(&manager, sent).await, None);
}

#[tokio::test(flavor = "current_thread")]
async fn a_pending_send_moves_on_from_recent_without_a_sync() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[100_000]).await;
    let signer = signer(&mnemonic, fx.network);
    let destination = outside_address(fx.network);

    // waiting after 2 seconds, delayed after 4
    let _delay = PendingSendDelay::set(4);
    let sent = pay(&manager, &mut screen, &signer, &destination, 10_000, sat_per_vb(2)).await;

    // only the scheduled rebuild sends a pending send's details along with the list, and by
    // then the send is past recent, delayed too when the cached medium rate is above its rate
    screen
        .until("the pending send's details to move on from recent", |message| {
            matches!(
                message,
                Msg::TransactionDetailsUpdated(presentation)
                    if presentation.tx_id().0 == sent
                        && matches!(
                            presentation.pending_send(),
                            Some(
                                PendingSendStatus::Waiting { bumpable: true, .. }
                                    | PendingSendStatus::Delayed { .. }
                            )
                        )
            )
        })
        .await;

    let listed = screen
        .seen
        .iter()
        .rev()
        .find_map(|message| match message {
            Msg::UpdatedTransactions(transactions) => Some(transactions),
            _ => None,
        })
        .expect("the rebuilt list was sent");

    let row = listed.iter().find(|transaction| transaction.id().0 == sent).unwrap();
    let Transaction::Unconfirmed(row) = row else { panic!("{sent} is pending") };
    let status = row.pending_send().expect("a pending send has a status");
    assert!(status.is_bumpable());
    assert!(status.elapsed_fmt_at(row.first_seen + 2).is_some(), "{status:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn cpfp_receipt_signs_and_replaces_the_child_on_both_protocols() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    for electrum in [false, true] {
        let mut fx = Fixture::signet();
        if electrum {
            fx.node.select_electrum();
        }

        let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[100_000]).await;
        let signer = signer(&mnemonic, fx.network);
        let script = receive_script(&manager, 1).await;
        let chain = fx.node.chain();
        let parent = chain.pay_with_fee(&script, Amount::from_sat(50_000), Amount::from_sat(90));
        refresh(&manager, &mut screen).await;

        manager.toggle_transaction_lock_state(tx_id(parent)).await.unwrap();
        assert_eq!(blocker(&manager, parent).await, FeeBumpBlocker::LockedCoin);
        manager.toggle_transaction_lock_state(tx_id(parent)).await.unwrap();

        let rate = FeeRate::from(sat_per_vb(5));
        let preview = manager.fee_bump_preview(parent, rate).await.unwrap().fee;
        let confirm = manager.confirm_fee_bump_txn(parent, rate).await.unwrap();
        assert_eq!(confirm.fee_total, preview);
        let signed = sign(&signer, confirm.psbt().0);
        assert_eq!(signed.input.len(), 1);
        assert_eq!(signed.input[0].previous_output, OutPoint::new(parent, 0));
        assert_eq!(signed.output.len(), 1);
        assert_ne!(signed.output[0].script_pubkey, script);
        let size = (chain.tx(parent).unwrap().tx.vsize() + signed.vsize()) as u64;
        assert!((5 * size..=5 * (size + 1)).contains(&(preview.to_sat() + 90)));

        let child = broadcast(&manager, &mut screen, signed).await;
        assert_eq!(
            listed_label(&manager, child).await,
            Some(format!("Speed Up for {}", &parent.to_string()[..12]))
        );
        let row =
            transaction_list(&manager).await.into_iter().find(|row| row.id().0 == child).unwrap();
        assert_eq!(row.sent_and_received().amount(), preview);
        let parent_details = manager.transaction_details(tx_id(parent)).await.unwrap().details();
        assert_eq!(parent_details.pending_child_fee().as_deref(), Some(&preview));
        chain.mine_at_rate(1, 6);
        assert_eq!(chain.location(child), Some(TxLocation::Mempool));
        let again =
            manager.confirm_fee_bump_txn(parent, FeeRate::from(sat_per_vb(9))).await.unwrap();
        let replacement = sign(&signer, again.psbt().0);
        assert_eq!(replacement.input[0].previous_output, OutPoint::new(parent, 0));
        let next = broadcast(&manager, &mut screen, replacement).await;
        assert_eq!(chain.location(child), None);
        let height = chain.mine_at_rate(1, 9);
        assert_eq!(chain.location(next), Some(TxLocation::Confirmed { height }));
        assert_eq!(chain.location(parent), Some(TxLocation::Confirmed { height }));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn cpfp_supplements_dust_only_with_unlocked_confirmed_coins() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (_, manager, mut screen, coins) = funded_wallet(&mut fx, &[20_000]).await;
    let script = receive_script(&manager, 1).await;
    let parent = fx.node.chain().pay_with_fee(&script, Amount::from_sat(500), Amount::from_sat(90));
    refresh(&manager, &mut screen).await;

    let rate = FeeRate::from(sat_per_vb(5));
    manager.toggle_transaction_lock_state(tx_id(coins[0])).await.unwrap();
    assert!(matches!(
        manager.confirm_fee_bump_txn(parent, rate).await,
        Err(FeeBumpError::InsufficientFunds { .. })
    ));
    manager.toggle_transaction_lock_state(tx_id(coins[0])).await.unwrap();
    let confirm = manager.confirm_fee_bump_txn(parent, rate).await.unwrap();
    let tx = confirm.psbt().0.unsigned_tx;
    assert_eq!(tx.input.len(), 2);
    assert!(tx.input.iter().any(|input| input.previous_output.txid == coins[0]));
    assert_eq!(tx.output[0].value.to_sat() + confirm.fee_total.to_sat(), 20_500);
}

#[tokio::test(flavor = "current_thread")]
async fn cpfp_uses_change_when_replacement_is_not_possible() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    for electrum in [false, true] {
        let mut fx = Fixture::signet();
        if electrum {
            fx.node.select_electrum();
        }

        let (mnemonic, manager, mut screen, coins) = funded_wallet(&mut fx, &[100_000; 3]).await;
        let wallet = signer(&mnemonic, fx.network);
        let destination = outside_address(fx.network);
        let chain = fx.node.chain();
        let foreign = chain.pay(&destination.script_pubkey(), Amount::from_sat(10_000));
        chain.confirm(foreign);

        for (index, coin) in coins.into_iter().enumerate() {
            let mut inputs = vec![OutPoint::new(coin, 0)];
            let mut outputs = vec![output(&destination, 50_000)];
            match index {
                1 => outputs.push(output(&outside_address(fx.network), 10_000)),
                2 => inputs.push(OutPoint::new(foreign, 0)),
                _ => {}
            }

            let change = wallet.peek_address(KeychainKind::Internal, index as u32);
            let value = [49_800, 39_800, 59_800][index];
            outputs.push(TxOut {
                script_pubkey: change.script_pubkey(),
                value: Amount::from_sat(value),
            });
            let mut send = unchecked_spend(&inputs, outputs);
            if index == 0 {
                send.input[0].sequence = Sequence::MAX;
            }

            let vout = send.output.len() as u32 - 1;
            let parent = chain.add_to_mempool(send);
            refresh(&manager, &mut screen).await;
            let confirm =
                manager.confirm_fee_bump_txn(parent, FeeRate::from(sat_per_vb(8))).await.unwrap();
            let child = sign(&wallet, confirm.psbt().0);
            assert_eq!(child.input.len(), 1);
            assert_eq!(child.input[0].previous_output, OutPoint::new(parent, vout));
            let id = broadcast(&manager, &mut screen, child).await;
            let height = chain.mine_at_rate(1, 8);
            assert_eq!(chain.location(id), Some(TxLocation::Confirmed { height }));
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn cpfp_hardware_draft_preserves_cost_and_rejects_a_confirmed_parent() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let mnemonic = fresh_mnemonic();
    let hardware = signer(&mnemonic, fx.network);
    let script = hardware.peek_address(KeychainKind::External, 0).script_pubkey();
    let parent =
        fx.node.chain().pay_with_fee(&script, Amount::from_sat(50_000), Amount::from_sat(90));
    let id = paste_hardware_export(&mnemonic, fx.network).metadata.id.clone();
    let (manager, mut screen) = fx.open(id);
    manager.start_wallet_scan().await.unwrap();
    screen.until_scan_settles().await;

    let details =
        Arc::new(manager.confirm_fee_bump_txn(parent, FeeRate::from(sat_per_vb(5))).await.unwrap());
    let context = manager.fee_bump_context(details.clone()).await.unwrap();
    manager.save_unsigned_transaction_internal(details.clone(), Some(context.clone())).unwrap();
    assert_eq!(blocker(&manager, parent).await, FeeBumpBlocker::DraftCoin);
    let draft =
        Database::global().unsigned_transactions().get_tx(&details.psbt.tx_id()).unwrap().unwrap();
    assert_eq!(draft.fee_bump(), Some(context));
    let child = draft.fee_bump().unwrap().child.unwrap();
    assert_eq!(child.parent.0, parent);
    assert_eq!(child.amount.to_sat(), 50_000);
    assert_eq!(child.confirmed_funds.to_sat(), 0);
    let signed = sign(&hardware, details.psbt().0);
    fx.node.chain().confirm(parent);
    let result = manager.broadcast_transaction(Arc::new(BitcoinTransaction(signed))).await;
    assert!(result.unwrap_err().to_string().contains("already confirmed"));
    assert!(fx.node.chain().broadcasts().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn cpfp_sender_replacement_drops_the_child_and_releases_confirmed_funds() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    for electrum in [false, true] {
        let mut fx = Fixture::signet();
        if electrum {
            fx.node.select_electrum();
        }

        let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[20_000]).await;
        let script = receive_script(&manager, 1).await;
        let chain = fx.node.chain();
        let parent = chain.pay_with_fee(&script, Amount::from_sat(500), Amount::from_sat(90));
        refresh(&manager, &mut screen).await;

        let confirm =
            manager.confirm_fee_bump_txn(parent, FeeRate::from(sat_per_vb(5))).await.unwrap();
        let child = broadcast(
            &manager,
            &mut screen,
            sign(&signer(&mnemonic, fx.network), confirm.psbt().0),
        )
        .await;
        let mut replacement = chain.tx(parent).unwrap().tx;
        let extra = chain.pay(&ScriptBuf::from_bytes(vec![0x51]), Amount::from_sat(10_000));
        chain.confirm(extra);
        replacement
            .input
            .push(TxIn { previous_output: OutPoint::new(extra, 0), ..TxIn::default() });
        replacement.output[0].value = Amount::from_sat(6_000);
        wait_past_last_seen(&manager, child).await;
        let new_id = chain.broadcast(replacement).unwrap();
        assert_eq!(chain.location(child), None);
        refresh(&manager, &mut screen).await;

        let listed = transaction_list(&manager).await;
        assert!(listed.iter().any(|row| row.id().0 == new_id));
        assert!(!listed.iter().any(|row| [parent, child].contains(&row.id().0)));
        assert_eq!(manager.balance().await.unwrap().0.confirmed.to_sat(), 20_000);
        assert_eq!(blocker(&manager, parent).await, FeeBumpBlocker::Replaced);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn cpfp_external_dependency_and_hardware_draft_survive_reopening() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    for electrum in [false, true] {
        let mut fx = Fixture::signet();
        if electrum {
            fx.node.select_electrum();
        }

        let mnemonic = fresh_mnemonic();
        let hardware = signer(&mnemonic, fx.network);
        let script = hardware.peek_address(KeychainKind::External, 0).script_pubkey();
        let chain = fx.node.chain().clone();
        let grandparent = chain.pay_with_fee(
            &ScriptBuf::from_bytes(vec![0x51]),
            Amount::from_sat(50_100),
            Amount::from_sat(65),
        );
        let incoming = unchecked_spend(
            &[OutPoint::new(grandparent, 0)],
            vec![TxOut { value: Amount::from_sat(50_000), script_pubkey: script }],
        );
        let parent = chain.broadcast(incoming).unwrap();
        let id = paste_hardware_export(&mnemonic, fx.network).metadata.id.clone();
        let draft_id = {
            let (manager, mut screen) = fx.open(id.clone());
            manager.start_wallet_scan().await.unwrap();
            screen.until_scan_settles().await;
            let confirm = Arc::new(
                manager.confirm_fee_bump_txn(parent, FeeRate::from(sat_per_vb(7))).await.unwrap(),
            );
            let context = manager.fee_bump_context(confirm.clone()).await.unwrap();
            let child = context.child.as_ref().unwrap();
            assert_eq!(child.ancestor_fee.to_sat(), 165);
            assert_eq!(
                confirm.fee_total.to_sat() + 165,
                (child.ancestor_vbytes + child.child_vbytes) * 7
            );
            manager.save_unsigned_transaction_internal(confirm.clone(), Some(context)).unwrap();
            confirm.psbt.tx_id()
        };

        let manager = crate::hardware_signing_tests::reopen_manager(&id).await;
        let mut screen = ScreenUpdates::listen(&manager);
        manager.force_wallet_scan().await.unwrap();
        screen.until_scan_settles().await;
        let draft = Database::global().unsigned_transactions().get_tx(&draft_id).unwrap().unwrap();
        assert_eq!(draft.fee_bump().unwrap().child.unwrap().parent.0, parent);
        let signed = sign(&hardware, draft.confirm_details.psbt().0);
        let child = broadcast(&manager, &mut screen, signed).await;
        assert!(manager.get_unsigned_transactions().unwrap().is_empty());
        assert_eq!(
            listed_label(&manager, child).await,
            Some(format!("Speed Up for {}", &parent.to_string()[..12]))
        );
        chain.mine_at_rate(1, 8);
        assert_eq!(chain.location(child), Some(TxLocation::Mempool));
        let height = chain.mine_at_rate(1, 7);
        for txid in [grandparent, parent, child] {
            assert_eq!(chain.location(txid), Some(TxLocation::Confirmed { height }));
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn repricing_accepts_a_smaller_replacement_when_change_becomes_dust() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[50_000]).await;
    let wallet = signer(&mnemonic, fx.network);
    let script = receive_script(&manager, 1).await;
    let chain = fx.node.chain();
    let parent = chain.pay_with_fee(&script, Amount::from_sat(50_000), Amount::from_sat(90));
    let mut send = unchecked_spend(
        &[OutPoint::new(parent, 0)],
        vec![
            output(&outside_address(fx.network), 49_200),
            TxOut {
                value: Amount::from_sat(600),
                script_pubkey: wallet.peek_address(KeychainKind::Internal, 0).script_pubkey(),
            },
        ],
    );
    send.input[0].witness.push([0; 106]);
    let id = chain.add_to_mempool(send);
    refresh(&manager, &mut screen).await;

    let lower = manager
        .fee_bump_preview(id, FeeRate::from(BdkFeeRate::from_sat_per_kwu(625)))
        .await
        .unwrap();
    assert_eq!(lower.fee.to_sat(), 468);

    let confirm = manager.confirm_fee_bump_txn(id, FeeRate::from(sat_per_vb(3))).await.unwrap();
    assert_eq!(confirm.fee_total.to_sat(), 800);
    assert_eq!(confirm.psbt().0.unsigned_tx.output.len(), 1);
    chain.confirm(parent);
    let signed = sign(&wallet, confirm.psbt().0);
    let error =
        manager.broadcast_transaction(Arc::new(BitcoinTransaction(signed))).await.unwrap_err();
    assert!(error.to_string().contains("A parent transaction confirmed"), "{error}");
    assert!(chain.broadcasts().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn repricing_supplements_a_dust_return_with_a_confirmed_coin() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (mnemonic, manager, mut screen, coins) = funded_wallet(&mut fx, &[50_000]).await;
    let wallet = signer(&mnemonic, fx.network);
    let script = receive_script(&manager, 1).await;
    let chain = fx.node.chain();
    let parent = chain.pay_with_fee(&script, Amount::from_sat(1_500), Amount::from_sat(90));
    let send = unchecked_spend(
        &[OutPoint::new(parent, 0)],
        vec![TxOut {
            value: Amount::from_sat(1_300),
            script_pubkey: wallet.peek_address(KeychainKind::Internal, 0).script_pubkey(),
        }],
    );
    let id = chain.add_to_mempool(send);
    refresh(&manager, &mut screen).await;

    let lower = manager.fee_bump_preview(id, FeeRate::from(sat_per_vb(6))).await.unwrap();
    assert_eq!(lower.context.child.unwrap().confirmed_funds.to_sat(), 0);
    assert_eq!(lower.fee.to_sat(), 1_062);

    let rate = FeeRate::from(sat_per_vb(7));
    manager.toggle_transaction_lock_state(tx_id(coins[0])).await.unwrap();
    assert!(matches!(
        manager.confirm_fee_bump_txn(id, rate).await,
        Err(FeeBumpError::InsufficientFunds { .. })
    ));
    manager.toggle_transaction_lock_state(tx_id(coins[0])).await.unwrap();
    let confirm = manager.confirm_fee_bump_txn(id, rate).await.unwrap();
    let tx = sign(&wallet, confirm.psbt().0);
    assert_eq!(tx.input.len(), 2);
    assert_eq!(tx.output[0].value.to_sat() + confirm.fee_total.to_sat(), 51_500);
    assert!(confirm.fee_total.to_sat() + 90 >= (tx.vsize() as u64 + 82) * 7);
    broadcast(&manager, &mut screen, tx).await;
}

#[tokio::test(flavor = "current_thread")]
async fn repricing_preserves_self_send_outputs_and_checks_all_pending_inputs() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    for electrum in [false, true] {
        let mut fx = Fixture::signet();
        if electrum {
            fx.node.select_electrum();
        }

        let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[50_000]).await;
        let wallet = signer(&mnemonic, fx.network);
        let chain = fx.node.chain();
        let mut inputs = Vec::new();
        for index in [1, 2] {
            let script = receive_script(&manager, index).await;
            let parent =
                chain.pay_with_fee(&script, Amount::from_sat(25_000), Amount::from_sat(90));
            inputs.push(OutPoint::new(parent, 0));
        }

        let recipient = TxOut {
            value: Amount::from_sat(10_000),
            script_pubkey: receive_script(&manager, 3).await,
        };
        let change = TxOut {
            value: Amount::from_sat(39_500),
            script_pubkey: wallet.peek_address(KeychainKind::Internal, 0).script_pubkey(),
        };
        let id = chain.add_to_mempool(unchecked_spend(&inputs, vec![recipient.clone(), change]));
        refresh(&manager, &mut screen).await;

        let confirm =
            Arc::new(manager.confirm_fee_bump_txn(id, FeeRate::from(sat_per_vb(8))).await.unwrap());
        assert!(manager.fee_bump_context(confirm.clone()).await.unwrap().child.is_none());
        let tx = sign(&wallet, confirm.psbt().0);
        assert!(tx.output.contains(&recipient));
        assert_eq!(tx.input.len(), 2);
        broadcast(&manager, &mut screen, tx).await;
        assert_eq!(chain.location(id), None);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn repricing_does_not_block_the_wallet_and_discards_a_previous_node_quote() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (_, manager, mut screen, _) = funded_wallet(&mut fx, &[50_000]).await;
    let script = receive_script(&manager, 1).await;
    let parent =
        fx.node.chain().pay_with_fee(&script, Amount::from_sat(50_000), Amount::from_sat(90));
    refresh(&manager, &mut screen).await;

    let (gate, _rule) = fx.node.on(&format!("/tx/{parent}/raw")).hold();
    let switch = async {
        super::wait_until("the package request", || gate.waiting() > 0).await;
        let rows = tokio::time::timeout(Duration::from_secs(2), transaction_list(&manager)).await;
        fx.node.select_electrum();
        gate.open();
        rows
    };
    let (result, rows) = tokio::join!(manager.fee_bump_target(parent), switch);
    assert!(rows.expect("the actor still answers").iter().any(|row| row.id().0 == parent));
    assert!(matches!(result, Err(FeeBumpError::Blocked(FeeBumpBlocker::UnknownPackage))));
    assert!(manager.fee_bump_target(parent).await.unwrap().minimum_fee_rate > BdkFeeRate::ZERO);
}

#[tokio::test(flavor = "current_thread")]
async fn cpfp_prices_25_ancestors_and_reports_a_stricter_node_rejection() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    fx.node.select_electrum();
    let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[50_000]).await;
    let wallet = signer(&mnemonic, fx.network);
    let chain = fx.node.chain();
    let foreign = ScriptBuf::from_bytes(vec![0x51]);
    let mut prev = chain.pay_with_fee(&foreign, Amount::from_sat(60_000), Amount::from_sat(100));
    for index in 1..=24 {
        let script_pubkey =
            if index == 24 { receive_script(&manager, 1).await } else { foreign.clone() };
        let next = unchecked_spend(
            &[OutPoint::new(prev, 0)],
            vec![TxOut { value: Amount::from_sat(60_000 - index * 100), script_pubkey }],
        );
        prev = chain.add_to_mempool(next);
    }
    refresh(&manager, &mut screen).await;

    let confirm =
        Arc::new(manager.confirm_fee_bump_txn(prev, FeeRate::from(sat_per_vb(5))).await.unwrap());
    let context = manager.fee_bump_context(confirm.clone()).await.unwrap();
    assert_eq!(context.child.unwrap().ancestor_fee.to_sat(), 2_500);
    let _rule = fx.node.on("blockchain.transaction.broadcast").fail(400, "too-long-mempool-chain");
    let signed = sign(&wallet, confirm.psbt().0);
    let error =
        manager.broadcast_transaction(Arc::new(BitcoinTransaction(signed))).await.unwrap_err();
    assert!(error.to_string().contains("too-long-mempool-chain"), "{error}");
    assert!(chain.broadcasts().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn repricing_reopens_a_consolidation_and_rechecks_both_parents_before_broadcast() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    for confirm_one in [false, true] {
        let mut fx = Fixture::signet();
        let mnemonic = fresh_mnemonic();
        let hardware = signer(&mnemonic, fx.network);
        let chain = fx.node.chain().clone();
        let inputs = [0, 1].map(|index| {
            let script = hardware.peek_address(KeychainKind::External, index).script_pubkey();
            let parent =
                chain.pay_with_fee(&script, Amount::from_sat(25_000), Amount::from_sat(90));
            OutPoint::new(parent, 0)
        });
        let to = hardware.peek_address(KeychainKind::External, 2).script_pubkey();
        let original = chain.add_to_mempool(unchecked_spend(
            &inputs,
            vec![TxOut { value: Amount::from_sat(49_500), script_pubkey: to }],
        ));
        let id = paste_hardware_export(&mnemonic, fx.network).metadata.id.clone();
        let (draft_id, approved) = {
            let (manager, mut screen) = fx.open(id.clone());
            manager.start_wallet_scan().await.unwrap();
            screen.until_scan_settles().await;
            let rate = FeeRate::from(sat_per_vb(8));
            let preview = manager.fee_bump_preview(original, rate).await.unwrap();
            let confirm = Arc::new(manager.confirm_fee_bump_txn(original, rate).await.unwrap());
            let context = manager.fee_bump_context(confirm.clone()).await.unwrap();
            assert_eq!(preview.context, context);
            assert!(context.child.is_none());
            let approval = context.package.as_ref().unwrap();
            assert_eq!(approval.roots().len(), 2);
            assert_eq!(approval.package.totals.fee.to_sat(), 180);
            manager
                .save_unsigned_transaction_internal(confirm.clone(), Some(context.clone()))
                .unwrap();
            (confirm.psbt.tx_id(), context)
        };

        let manager = crate::hardware_signing_tests::reopen_manager(&id).await;
        let mut screen = ScreenUpdates::listen(&manager);
        let draft = Database::global().unsigned_transactions().get_tx(&draft_id).unwrap().unwrap();
        assert_eq!(draft.fee_bump(), Some(approved.clone()));
        assert_eq!(
            manager.fee_bump_context(Arc::new(draft.confirm_details.clone())).await,
            Some(approved)
        );
        let signed = sign(&hardware, draft.confirm_details.psbt().0);
        fx.node.select_electrum();

        if confirm_one {
            chain.confirm(inputs[1].txid);
            let error = manager
                .broadcast_transaction(Arc::new(BitcoinTransaction(signed)))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("A parent transaction confirmed"), "{error}");
            assert!(chain.broadcasts().is_empty());
            assert_eq!(manager.get_unsigned_transactions().unwrap().len(), 1);
        } else {
            let accepted = broadcast(&manager, &mut screen, signed).await;
            assert_eq!(chain.location(accepted), Some(TxLocation::Mempool));
            assert_eq!(chain.location(original), None);
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn cpfp_broadcast_discards_a_package_if_its_coin_was_locked_during_lookup() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[50_000]).await;
    let script = receive_script(&manager, 1).await;
    let parent =
        fx.node.chain().pay_with_fee(&script, Amount::from_sat(50_000), Amount::from_sat(90));
    refresh(&manager, &mut screen).await;
    let details = manager.confirm_fee_bump_txn(parent, FeeRate::from(sat_per_vb(5))).await.unwrap();
    let tx = sign(&signer(&mnemonic, fx.network), details.psbt().0);
    let (gate, _rule) = fx.node.on(&format!("/tx/{parent}/raw")).hold();
    let lock = async {
        super::wait_until("the broadcast package request", || gate.waiting() > 0).await;
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            manager.toggle_transaction_lock_state(tx_id(parent)),
        )
        .await;
        gate.open();
        result
    };

    let (result, locked) =
        tokio::join!(manager.broadcast_transaction(Arc::new(BitcoinTransaction(tx))), lock);
    locked.expect("the wallet answered before the node did").unwrap();
    assert!(result.unwrap_err().to_string().contains("Unlock this coin"));
    assert!(fx.node.chain().broadcasts().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn a_wallet_return_replaces_the_transfer_without_reducing_a_recipient_payment() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (mnemonic, manager, mut screen, coins) = funded_wallet(&mut fx, &[50_000]).await;
    let wallet = signer(&mnemonic, fx.network);
    let to = receive_script(&manager, 1).await;
    let send = unchecked_spend(
        &[OutPoint::new(coins[0], 0)],
        vec![TxOut { value: Amount::from_sat(49_800), script_pubkey: to.clone() }],
    );
    let id = fx.node.chain().add_to_mempool(send);
    refresh(&manager, &mut screen).await;

    let confirm =
        Arc::new(manager.confirm_fee_bump_txn(id, FeeRate::from(sat_per_vb(8))).await.unwrap());
    let context = manager.fee_bump_context(confirm.clone()).await.unwrap();
    assert_eq!(context.original.0, id);
    assert_eq!(context.previous_fee.to_sat(), 200);
    assert_eq!(context.recipient_receives_less, None);
    assert!(context.child.is_none() && context.package.is_none());

    let signed = sign(&wallet, confirm.psbt().0);
    assert_eq!(signed.output.len(), 1);
    assert_eq!(signed.output[0].script_pubkey, to);
    assert_eq!(signed.output[0].value.to_sat() + confirm.fee_total.to_sat(), 50_000);
    let accepted = broadcast(&manager, &mut screen, signed).await;
    assert_eq!(fx.node.chain().location(id), None);
    assert_eq!(fx.node.chain().location(accepted), Some(TxLocation::Mempool));
}

#[tokio::test(flavor = "current_thread")]
async fn cpfp_high_fee_ancestor_can_mine_before_the_receipt_and_repeat_bump() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    for electrum in [false, true] {
        let mut fx = Fixture::signet();
        if electrum {
            fx.node.select_electrum();
        }

        let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[50_000]).await;
        let manager = Arc::new(manager);
        let _fees = crate::fee_client::test_support::cache_fees(fee_response(2.0, 3.0, 4.0, 12.0));
        let wallet = signer(&mnemonic, fx.network);
        let chain = fx.node.chain();
        let grandparent = chain.pay_with_fee(
            &ScriptBuf::from_bytes(vec![0x51]),
            Amount::from_sat(50_090),
            Amount::from_sat(5_000),
        );
        let parent = chain
            .broadcast(unchecked_spend(
                &[OutPoint::new(grandparent, 0)],
                vec![TxOut {
                    value: Amount::from_sat(50_000),
                    script_pubkey: receive_script(&manager, 1).await,
                }],
            ))
            .unwrap();
        refresh(&manager, &mut screen).await;

        let target = manager.fee_bump_target(parent).await.unwrap();
        assert_eq!(target.minimum_fee_rate, BdkFeeRate::from_sat_per_kwu(275));
        let mut last = None;
        for rate in [5, 9] {
            let target = FeeRate::from(sat_per_vb(rate));
            let preview = manager.fee_bump_preview(parent, target).await.unwrap();
            let details = Arc::new(manager.confirm_fee_bump_txn(parent, target).await.unwrap());
            let context = manager.fee_bump_context(details.clone()).await.unwrap();
            assert_eq!(preview.context, context);
            assert_eq!(preview.fee, details.fee_total);
            assert_eq!(details.fee_rate, target);
            let child = context.child.unwrap();
            assert_eq!((child.ancestor_fee.to_sat(), child.ancestor_vbytes), (90, 82));
            assert_eq!(
                details.fee_total.to_sat(),
                u64::from(rate) * (82 + child.child_vbytes) - 90
            );
            let approval = context.package.unwrap();
            assert_eq!(approval.package.pending, [parent, grandparent].into());
            assert_eq!(approval.package.totals.fee.to_sat(), 5_090);
            let signed = sign(&wallet, details.psbt().0);
            let id = broadcast(&manager, &mut screen, signed).await;
            if let Some(prior) = last {
                assert_eq!(chain.location(prior), None);
            }
            last = Some(id);
        }

        // removing a separately mineable transaction changes approval even when the price is identical
        let rate = FeeRate::from(sat_per_vb(14));
        let stale = manager.confirm_fee_bump_txn(parent, rate).await.unwrap();
        let signed = sign(&wallet, stale.psbt().0);
        let (bump, updates) =
            open_quote(manager.clone(), last.unwrap(), FeeBumpPayment::Child).await;
        let old = bump.clone().custom_fee_option(Arc::new(rate)).await.unwrap();
        assert_eq!(old.total_fee, Some(stale.fee_total));
        chain.confirm(grandparent);
        refresh(&manager, &mut screen).await;
        assert!(bump.clone().custom_fee_option(Arc::new(rate)).await.is_err());
        expect_review(&updates).await;
        let repriced = bump.clone().custom_fee_option(Arc::new(rate)).await.unwrap();
        assert_eq!(repriced.total_fee, old.total_fee);
        let default = bump.selected_fee_rate().unwrap();
        bump.clone().dispatch(Action::SelectFeeRate(old));
        assert_eq!(bump.selected_fee_rate().unwrap(), default);
        bump.clone().dispatch(Action::SelectFeeRate(repriced.clone()));
        assert_eq!(bump.selected_fee_rate().unwrap(), repriced);

        let error =
            manager.broadcast_transaction(Arc::new(BitcoinTransaction(signed))).await.unwrap_err();
        assert!(error.to_string().contains("A parent transaction confirmed"), "{error}");
        let fresh = manager.confirm_fee_bump_txn(parent, rate).await.unwrap();
        assert_eq!(fresh.fee_total, stale.fee_total);
        chain.mine_at_rate(1, 10);
        assert_eq!(chain.location(last.unwrap()), Some(TxLocation::Mempool));
        let height = chain.mine_at_rate(1, 9);
        assert_eq!(chain.location(last.unwrap()), Some(TxLocation::Confirmed { height }));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn cpfp_replacement_does_not_claim_a_child_confirmed_with_its_parent() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[50_000]).await;
    let wallet = signer(&mnemonic, fx.network);
    let chain = fx.node.chain();
    let parent = chain.pay_with_fee(
        &receive_script(&manager, 1).await,
        Amount::from_sat(50_000),
        Amount::from_sat(90),
    );
    refresh(&manager, &mut screen).await;

    let first = manager.confirm_fee_bump_txn(parent, FeeRate::from(sat_per_vb(3))).await.unwrap();
    let child = broadcast(&manager, &mut screen, sign(&wallet, first.psbt().0)).await;
    let rate = FeeRate::from(sat_per_vb(8));
    let bump = manager.confirm_fee_bump_txn(child, rate).await.unwrap();
    chain.confirm(parent);
    let signed = sign(&wallet, bump.psbt().0);
    let error =
        manager.broadcast_transaction(Arc::new(BitcoinTransaction(signed))).await.unwrap_err();
    assert!(error.to_string().contains("A parent transaction confirmed"), "{error}");
    assert_eq!(chain.location(child), Some(TxLocation::Mempool));

    refresh(&manager, &mut screen).await;
    let replacement = manager.confirm_fee_bump_txn(child, rate).await.unwrap();
    let txid = broadcast(&manager, &mut screen, sign(&wallet, replacement.psbt().0)).await;
    assert_eq!(chain.location(child), None);
    assert_eq!(chain.location(txid), Some(TxLocation::Mempool));
}

#[tokio::test(flavor = "current_thread")]
async fn plain_replacement_requires_approval_when_a_rate_becomes_payable() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let _fees = crate::fee_client::test_support::cache_fees(fee_response(2.0, 3.0, 4.0, 12.0));
    let (mnemonic, manager, mut screen, coins) = funded_wallet(&mut fx, &[50_000, 50_000]).await;
    let manager = Arc::new(manager);
    let wallet = signer(&mnemonic, fx.network);
    manager.toggle_transaction_lock_state(tx_id(coins[1])).await.unwrap();
    let sent =
        pay(&manager, &mut screen, &wallet, &outside_address(fx.network), 49_000, sat_per_vb(1))
            .await;
    let bump = manager.clone().new_fee_bump_manager(tx_id(sent));
    let (tx, rx) = flume::unbounded();
    bump.listen_for_updates(Box::new(Updates(tx)));
    let next = || async {
        tokio::time::timeout(Duration::from_secs(10), rx.recv_async()).await.unwrap().unwrap()
    };
    let fast = loop {
        match next().await {
            Message::UpdateStatus(FeeBumpStatus::Ready(options)) => break options.fee_options.fast,
            Message::UpdateStatus(FeeBumpStatus::LoadingWithSpinner) => {}
            other => panic!("expected rates, got {other:?}"),
        }
    };
    assert_eq!(fast.total_fee, None);
    bump.clone().dispatch(Action::SelectFeeRate(Arc::new(fast)));
    manager.toggle_transaction_lock_state(tx_id(coins[1])).await.unwrap();
    bump.clone().dispatch(Action::Continue);
    loop {
        match next().await {
            Message::QuoteChanged => break,
            Message::UpdateSelectedFeeRate(_) | Message::UpdateStatus(_) => {}
            other => panic!("unapproved route: {other:?}"),
        }
    }

    let FeeBumpStatus::Ready(options) = bump.status() else { panic!("expected new quote") };
    let fresh = options.fee_options.fast;
    assert!(fresh.total_fee.unwrap().to_sat() > 1_000);
    assert_eq!(fx.node.chain().broadcasts().len(), 1);
    bump.clone().dispatch(Action::SelectFeeRate(Arc::new(fresh)));
    bump.clone().dispatch(Action::Continue);
    let warning = loop {
        match next().await {
            Message::FeeWarning(warning) => break warning,
            Message::UpdateSelectedFeeRate(_) | Message::UpdateStatus(_) => {}
            other => panic!("expected a fresh fee warning, got {other:?}"),
        }
    };

    assert_eq!(*warning.fee_rate, fresh.fee_rate);
    assert!(warning.message.contains("5%"));
    bump.dispatch(Action::AcknowledgeFeeWarning(warning));
    assert!(matches!(next().await, Message::ReadyToConfirm(_)));
}

#[tokio::test(flavor = "current_thread")]
async fn cpfp_shared_ancestor_needs_both_branches_to_clear_the_target() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    for electrum in [false, true] {
        let mut fx = Fixture::signet();
        if electrum {
            fx.node.select_electrum();
        }

        let (_, manager, mut screen, _) = funded_wallet(&mut fx, &[50_000]).await;
        let chain = fx.node.chain();
        let script = ScriptBuf::from_bytes(vec![0x51]);
        let funding = chain.pay(&script, Amount::from_sat(60_010));
        chain.confirm(funding);
        let split = chain.add_to_mempool(unchecked_spend(
            &[OutPoint::new(funding, 0)],
            vec![TxOut { value: Amount::from_sat(30_000), script_pubkey: script.clone() }; 2],
        ));
        let branches = [0, 1].map(|vout| {
            let branch = chain.add_to_mempool(unchecked_spend(
                &[OutPoint::new(split, vout)],
                vec![TxOut { value: Amount::from_sat(29_500), script_pubkey: script.clone() }],
            ));
            OutPoint::new(branch, 0)
        });
        let parent = chain.add_to_mempool(unchecked_spend(
            &branches,
            vec![TxOut {
                value: Amount::from_sat(58_900),
                script_pubkey: receive_script(&manager, 1).await,
            }],
        ));
        refresh(&manager, &mut screen).await;

        // each branch pays 500/61, each with the split pays 510/132, together 1010/193
        for (rate, fee, size) in [(6, 1_110, 316), (5, 100, 123)] {
            let quote =
                manager.fee_bump_preview(parent, FeeRate::from(sat_per_vb(rate))).await.unwrap();
            let child = quote.context.child.unwrap();
            assert_eq!((child.ancestor_fee.to_sat(), child.ancestor_vbytes), (fee, size));
            assert_eq!(quote.fee.to_sat(), (size + child.child_vbytes) * u64::from(rate) - fee);
            assert_eq!(quote.context.package.unwrap().package.pending.len(), 4);
        }
    }
}

#[derive(Debug)]
struct Updates(flume::Sender<Message>);

impl FeeBumpManagerReconciler for Updates {
    fn reconcile(&self, message: Message) {
        let _ = self.0.send(message);
    }

    fn reconcile_many(&self, messages: Vec<Message>) {
        for message in messages {
            self.reconcile(message);
        }
    }
}

async fn open_quote(
    manager: Arc<RustWalletManager>,
    id: Txid,
    payment: FeeBumpPayment,
) -> (Arc<RustFeeBumpManager>, flume::Receiver<Message>) {
    let bump = manager.new_fee_bump_manager(tx_id(id));
    let (tx, rx) = flume::unbounded();
    bump.listen_for_updates(Box::new(Updates(tx)));

    loop {
        match tokio::time::timeout(Duration::from_secs(10), rx.recv_async()).await.unwrap().unwrap()
        {
            Message::UpdateStatus(FeeBumpStatus::Ready(options)) => {
                assert_eq!(options.payment, payment);
                return (bump, rx);
            }
            Message::UpdateStatus(FeeBumpStatus::LoadingWithSpinner) => {}
            other => panic!("expected rates, got {other:?}"),
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn overlapping_custom_rates_share_the_same_payment() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let _fees = crate::fee_client::test_support::cache_fees(fee_response(2.0, 3.0, 4.0, 12.0));
    let (_, manager, mut screen, _) = funded_wallet(&mut fx, &[50_000]).await;
    let manager = Arc::new(manager);
    let parent = fx.node.chain().pay_with_fee(
        &receive_script(&manager, 1).await,
        Amount::from_sat(50_000),
        Amount::from_sat(90),
    );
    refresh(&manager, &mut screen).await;
    let (bump, updates) = open_quote(manager.clone(), parent, FeeBumpPayment::Child).await;
    let first = bump.clone().custom_fee_option(Arc::new(sat_per_vb(7).into())).await.unwrap();
    refresh(&manager, &mut screen).await;

    let mut second = std::pin::pin!(bump.clone().custom_fee_option(Arc::new(sat_per_vb(9).into())));
    assert!(futures::poll!(&mut second).is_pending());
    bump.clone().dispatch(Action::SelectFeeRate(first.clone()));
    let second = second.await.unwrap();

    assert!(second.total_fee > first.total_fee);
    assert_eq!(bump.selected_fee_rate().unwrap(), first);
    assert!(bump.child_quote(second).is_some());
    assert!(
        !updates
            .try_iter()
            .any(|msg| matches!(msg, Message::ContinueFailed(_) | Message::QuoteChanged))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn custom_rate_requires_new_approval_after_parent_confirmation() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    for electrum in [false, true] {
        let mut fx = Fixture::signet();
        if electrum {
            fx.node.select_electrum();
        }

        let _fees = crate::fee_client::test_support::cache_fees(fee_response(2.0, 3.0, 4.0, 12.0));
        let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[50_000]).await;
        let manager = Arc::new(manager);
        let wallet = signer(&mnemonic, fx.network);
        let chain = fx.node.chain();
        let parent = chain.pay_with_fee(
            &receive_script(&manager, 1).await,
            Amount::from_sat(50_000),
            Amount::from_sat(90),
        );
        refresh(&manager, &mut screen).await;
        let first =
            manager.confirm_fee_bump_txn(parent, FeeRate::from(sat_per_vb(3))).await.unwrap();
        let child = broadcast(&manager, &mut screen, sign(&wallet, first.psbt().0)).await;
        let (bump, updates) = open_quote(manager.clone(), child, FeeBumpPayment::Child).await;
        let old = bump.clone().custom_fee_option(Arc::new(sat_per_vb(8).into())).await.unwrap();
        let mut late =
            std::pin::pin!(bump.clone().custom_fee_option(Arc::new(sat_per_vb(9).into())));
        assert!(futures::poll!(&mut late).is_pending());

        chain.confirm(parent);
        refresh(&manager, &mut screen).await;
        let changed = bump.clone().custom_fee_option(Arc::new(sat_per_vb(10).into())).await;
        assert!(changed.is_err(), "mixed standalone price into child quote: {changed:?}");
        expect_review(&updates).await;
        let FeeBumpStatus::Ready(options) = bump.status() else { panic!("expected fresh quote") };
        assert_eq!(options.payment, FeeBumpPayment::WalletReturn);
        let fresh = bump.clone().custom_fee_option(Arc::new(sat_per_vb(11).into())).await.unwrap();
        bump.clone().dispatch(Action::SelectFeeRate(fresh.clone()));
        assert!(late.await.is_err());
        bump.clone().dispatch(Action::SelectFeeRate(old.clone()));
        assert_eq!(bump.selected_fee_rate().unwrap(), fresh);
        assert!(bump.child_quote(old).is_none());
        expect_confirm(bump.clone(), &updates).await;
        assert_eq!(chain.broadcasts().len(), 1);
    }
}

async fn expect_review(updates: &flume::Receiver<Message>) {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), updates.recv_async())
            .await
            .unwrap()
            .unwrap()
        {
            Message::QuoteChanged => return,
            Message::UpdateStatus(_) | Message::UpdateSelectedFeeRate(_) => {}
            other => panic!("unexpected approval: {other:?}"),
        }
    }
}

async fn expect_confirm(bump: Arc<RustFeeBumpManager>, updates: &flume::Receiver<Message>) {
    bump.dispatch(Action::Continue);

    loop {
        match tokio::time::timeout(Duration::from_secs(10), updates.recv_async())
            .await
            .unwrap()
            .unwrap()
        {
            Message::ReadyToConfirm(_) => return,
            Message::UpdateStatus(_) | Message::UpdateSelectedFeeRate(_) => {}
            other => panic!("expected a confirmation route, got {other:?}"),
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn standalone_custom_rate_still_confirms_after_an_unchanged_scan() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let _fees = crate::fee_client::test_support::cache_fees(fee_response(2.0, 3.0, 4.0, 12.0));
    let (mnemonic, manager, mut screen, _) = funded_wallet(&mut fx, &[100_000]).await;
    let manager = Arc::new(manager);
    let wallet = signer(&mnemonic, fx.network);
    let sent =
        pay(&manager, &mut screen, &wallet, &outside_address(fx.network), 50_000, sat_per_vb(2))
            .await;
    let (bump, updates) = open_quote(manager.clone(), sent, FeeBumpPayment::FromChange).await;
    refresh(&manager, &mut screen).await;

    let option = bump.clone().custom_fee_option(Arc::new(sat_per_vb(6).into())).await.unwrap();
    assert!(option.total_fee.unwrap().to_sat() > 500);
    assert!(bump.child_quote(option.clone()).is_none());
    bump.clone().dispatch(Action::SelectFeeRate(option.clone()));
    assert_eq!(bump.selected_fee_rate().unwrap(), option);
    expect_confirm(bump, &updates).await;
}

impl RustWalletManager {
    async fn confirm_fee_bump_txn(
        &self,
        txid: Txid,
        fee_rate: FeeRate,
    ) -> Result<cove_types::confirm::ConfirmDetails, FeeBumpError> {
        self.confirm_fee_bump_with_basis(txid, fee_rate).await.map(|(details, _)| details)
    }

    async fn fee_bump_preview(
        &self,
        txid: Txid,
        rate: FeeRate,
    ) -> Result<crate::manager::wallet_manager::actor::fee_bump::FeePreview, FeeBumpError> {
        self.fee_bump_pricing(txid, rate).await?.preview
    }
}
