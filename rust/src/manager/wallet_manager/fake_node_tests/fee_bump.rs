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
use cove_types::confirm::ConfirmDetails;

use super::{
    Fixture, Msg, ScreenUpdates, fresh_mnemonic, listed_label, paste_hardware_export,
    receive_script, transaction_list, tx_id, wait_for_refresh_to_settle,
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
    let confirm = manager
        .confirm_txn(
            crate::transaction::Amount::from_sat(amount),
            Arc::new(to.clone()),
            FeeRate::from(fee_rate),
        )
        .await
        .expect("the payment builds");

    broadcast(manager, screen, signer, &confirm).await
}

/// What the confirm screen shows for a payment built outside the send flow
async fn confirm_details(manager: &RustWalletManager, psbt: bitcoin::Psbt) -> ConfirmDetails {
    call!(manager.actor.get_confirm_details(psbt, sat_per_vb(2)))
        .await
        .expect("the wallet actor answers")
        .expect("the confirm details build")
}

/// Signs and broadcasts the confirmed payment as Send does, and waits for the refresh after it
async fn broadcast(
    manager: &RustWalletManager,
    screen: &mut ScreenUpdates,
    signer: &BdkWallet,
    confirm: &ConfirmDetails,
) -> Txid {
    let tx = sign(signer, confirm.psbt().0);
    let txid = tx.compute_txid();
    screen.seen.clear();
    manager
        .broadcast_transaction(Arc::new(confirm.clone()), Arc::new(BitcoinTransaction(tx)))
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
        replaces: previous.tx_id.clone(),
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
    assert!(target.minimum_fee_rate >= sat_per_vb(3), "{target:?}");

    // the minimum is rounded up to a 0.1 sat/vB step, so only the original's own rate is
    // certain to be refused
    let refused =
        manager.confirm_fee_bump_txn(sent, FeeRate::from(target.original.fee_rate())).await;
    assert!(matches!(refused, Err(FeeBumpError::FeeRateTooLow { .. })), "{refused:?}");

    // the replacement keeps the recipient and amount, and the node takes it at the minimum
    let confirm = manager
        .confirm_fee_bump_txn(sent, FeeRate::from(target.minimum_fee_rate))
        .await
        .expect("the replacement builds");

    assert_eq!(confirm.sending_amount().to_sat(), 10_000);
    assert_eq!(confirm.sending_to().to_string(), destination.to_string());
    assert!(confirm.fee_total.to_sat() > target.original.fee.to_sat());

    let replacement = broadcast(&manager, &mut screen, &signer, &confirm).await;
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
    assert_eq!(blocker(&manager, received).await, FeeBumpBlocker::NotSentByWallet);

    // spending a payment's change pends behind it, so the later payment is the one to speed up
    let first = pay(&manager, &mut screen, &signer, &destination, 90_000, sat_per_vb(2)).await;
    let draft = manager.confirm_fee_bump_txn(first, FeeRate::from(sat_per_vb(20))).await.unwrap();
    let second = pay(&manager, &mut screen, &signer, &destination, 5_000, sat_per_vb(2)).await;
    let second_tx = fx.node.chain().tx(second).unwrap().tx;
    assert!(second_tx.input.iter().any(|input| input.previous_output.txid == first));
    assert_eq!(blocker(&manager, first).await, FeeBumpBlocker::PendingDescendant);
    manager.fee_bump_target(second).await.expect("the later payment can be sped up");

    // the original gained a dependent payment while the replacement was out for signing
    let signed = sign(&signer, draft.psbt().0);
    let result =
        manager.broadcast_transaction(Arc::new(draft), Arc::new(BitcoinTransaction(signed))).await;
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
    let bumped = broadcast(&manager, &mut screen, &signer, &first).await;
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
    let drain = confirm_details(&manager, drain).await;
    let sent = broadcast(&manager, &mut screen, &signer, &drain).await;

    // a confirmed coin received since must stay out of the replacement
    let script = receive_script(&manager, 3).await;
    let funding = fx.node.chain().pay(&script, Amount::from_sat(20_000));
    fx.node.chain().confirm(funding);
    refresh(&manager, &mut screen).await;

    let target = manager.fee_bump_target(sent).await.expect("the amount sent pays for the bump");
    assert_eq!(target.original.funding, ReplacementFunding::Amount { sent: sent_amount });

    let confirm = manager
        .confirm_fee_bump_txn(sent, FeeRate::from(target.minimum_fee_rate))
        .await
        .expect("the replacement builds");

    // the recipient receives less by exactly the extra fee
    let extra_fee = confirm.fee_total.0.checked_sub(target.original.fee).unwrap();
    assert!(extra_fee > Amount::ZERO);
    assert_eq!(confirm.sending_amount().0, sent_amount.checked_sub(extra_fee).unwrap());

    let replacement = broadcast(&manager, &mut screen, &signer, &confirm).await;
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
    let too_high = manager.fee_bump_total_fee(replacement, FeeRate::from(sat_per_vb(500))).await;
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
    let replacement_txid = fx.node.chain().broadcast(replacement).unwrap();
    refresh(&manager, &mut screen).await;
    assert!(transaction_list(&manager).await.iter().all(|listed| listed.id().0 != sent));

    assert_eq!(
        manager.transaction_lock_state(tx_id(replacement_txid)).await.unwrap(),
        TransactionLockState::Locked
    );

    assert_eq!(listed_label(&manager, replacement_txid).await.as_deref(), Some("Rent"));

    // the late result must not undo an explicit unlock after the scan
    manager.toggle_transaction_lock_state(tx_id(replacement_txid)).await.unwrap();
    broadcast(&manager, &mut screen, &signer, &confirm).await;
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

    let double_spend = confirm_details(&manager, psbt).await;
    let double_spend = broadcast(&manager, &mut screen, &signer, &double_spend).await;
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

    let first = broadcast(&manager, &mut screen, &signer, &confirm).await;
    assert_eq!(listed_label(&manager, first).await.as_deref(), Some("Rent"));

    manager.label_manager().delete_labels_for_txn(tx_id(first)).expect("the label deletes");
    assert_eq!(listed_label(&manager, first).await, None);

    // the original still holds the label, but the user removed it from the payment since
    let target = manager.fee_bump_target(first).await.expect("the replacement can be sped up");
    let confirm = manager
        .confirm_fee_bump_txn(first, FeeRate::from(target.minimum_fee_rate))
        .await
        .expect("the second replacement builds");

    let second = broadcast(&manager, &mut screen, &signer, &confirm).await;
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
    let to_savings = Wallet::load_for_test(savings.id.clone())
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

    let bumped = broadcast(&manager, &mut screen, &signer, &confirm).await;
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

    // the original spent this input before it was locked, so its verified bump may reuse it
    let original_input = confirm.psbt().0.unsigned_tx.input[0].previous_output;
    manager
        .label_manager()
        .set_output_spendability_for_outpoints(vec![original_input], false)
        .unwrap();

    let replacement = broadcast(&manager, &mut screen, &signer, &confirm).await;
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

    let second = broadcast(&manager, &mut screen, &signer, &confirm).await;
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

    let replacement = broadcast(&manager, &mut screen, &hardware, &confirm).await;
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

    let sent = broadcast(&manager, &mut screen, &signer, &confirm).await;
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

    let first = broadcast(&manager, &mut screen, &signer, &first).await;
    let first_fee = paid(&manager, first).await;

    let target = manager.fee_bump_target(first).await.expect("the replacement can be sped up");
    let second = manager
        .confirm_fee_bump_txn(first, FeeRate::from(target.minimum_fee_rate))
        .await
        .map(Arc::new)
        .expect("the second replacement builds");

    assert_eq!(manager.fee_bump_context(second.clone()).await, Some(bump_of(&first_fee)));

    let second = broadcast(&manager, &mut screen, &signer, &second).await;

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
async fn only_a_pending_send_has_a_status_and_only_a_replaceable_one_is_bumpable() {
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
    assert_eq!(listed_pending_send(&manager, received).await, None);

    // details show the same status as the row
    assert_eq!(details_pending_send(&manager, sent).await, bumpable);
    assert_eq!(details_pending_send(&manager, batch).await, blocked);
    assert_eq!(details_pending_send(&manager, received).await, None);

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
