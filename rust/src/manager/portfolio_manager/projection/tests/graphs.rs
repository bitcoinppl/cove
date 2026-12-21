//! Portfolio decisions across disagreeing BDK transaction graphs

use std::sync::Arc;

use bdk_wallet::{
    KeychainKind, Update, Wallet,
    chain::{BlockId, ConfirmationBlockTime},
    test_utils::{
        get_test_tr_single_sig_xprv_and_change_desc, get_test_wpkh_and_change_desc, new_tx,
    },
};
use bitcoin::{
    Amount, BlockHash, Network, OutPoint, Transaction, TxIn, TxOut, Txid, hashes::Hash as _,
};

use super::super::{PortfolioPosition, PortfolioView, Projection, WalletMetadata};

fn wallets() -> [Wallet; 2] {
    [get_test_wpkh_and_change_desc(), get_test_tr_single_sig_xprv_and_change_desc()].map(
        |(receive, change)| {
            Wallet::create(receive, change)
                .network(Network::Regtest)
                .create_wallet_no_persist()
                .unwrap()
        },
    )
}

fn input(id: u8) -> OutPoint {
    OutPoint::new(Txid::from_byte_array([id; 32]), 0)
}

fn output(wallet: &Wallet, keychain: KeychainKind, sats: u64) -> TxOut {
    TxOut {
        value: Amount::from_sat(sats),
        script_pubkey: wallet.peek_address(keychain, 0).script_pubkey(),
    }
}

fn payment(inputs: &[OutPoint], outputs: Vec<TxOut>) -> Transaction {
    let mut tx = new_tx(0);
    tx.input = inputs
        .iter()
        .map(|&previous_output| TxIn { previous_output, ..Default::default() })
        .collect();
    tx.output = outputs;
    tx
}

fn confirm(wallet: &mut Wallet, tx: Transaction, height: u32) {
    let block_id = BlockId { height, hash: BlockHash::from_byte_array([1; 32]) };
    let anchor = ConfirmationBlockTime { block_id, confirmation_time: u64::from(height) };
    let mut update = Update {
        chain: Some(wallet.latest_checkpoint().push(block_id).unwrap()),
        ..Default::default()
    };

    update.tx_update.anchors.insert((anchor, tx.compute_txid()));
    update.tx_update.txs.push(Arc::new(tx));
    wallet.apply_update(update).unwrap();
}

fn views(wallets: &[&Wallet]) -> [PortfolioView; 2] {
    let mut rows: Vec<_> = wallets
        .iter()
        .map(|wallet| (WalletMetadata::preview_new(), Some(Projection::extract(wallet))))
        .collect();

    let first = PortfolioView::build(&rows, 100);
    rows.reverse();
    [first, PortfolioView::build(&rows, 100)]
}

#[test]
fn locally_losing_replacement_keeps_its_change_and_recipient() {
    let [mut sender, mut receiver] = wallets();
    let parent = payment(&[input(1)], vec![output(&sender, KeychainKind::External, 49_000)]);
    let child = payment(
        &[OutPoint::new(parent.compute_txid(), 0)],
        vec![output(&sender, KeychainKind::External, 48_000)],
    );
    let replacement = payment(
        &[input(1)],
        vec![
            output(&sender, KeychainKind::Internal, 17_000),
            output(&receiver, KeychainKind::External, 30_000),
        ],
    );
    let id = replacement.compute_txid();
    sender.apply_unconfirmed_txs([(parent, 10), (replacement.clone(), 20), (child, 30)]);
    receiver.apply_unconfirmed_txs([(replacement, 20)]);
    assert!(sender.get_tx(id).is_none());
    assert!(sender.tx_graph().get_tx(id).is_some());

    for view in views(&[&sender, &receiver]) {
        assert_eq!(view.summary.visible_total_sats, 47_000);
        assert_eq!(view.summary.visible_balance.trusted_pending, 17_000);
        assert_eq!(view.activity.len(), 1);
        assert_eq!(view.activity[0].txid.0, id);
        assert_eq!(view.activity[0].owned_outputs_sats, 47_000);
    }

    let [view, _] = views(&[&sender]);
    assert_eq!(view.summary.visible_total_sats, 17_000);
    assert_eq!(view.activity[0].txid.0, id);
}

#[test]
fn eviction_without_a_body_cancels_another_wallets_observation() {
    let [mut first, mut second] = wallets();
    let original = payment(&[input(1)], vec![output(&first, KeychainKind::External, 49_000)]);
    let id = original.compute_txid();
    let replacement = payment(&[input(1)], vec![output(&second, KeychainKind::External, 47_000)]);
    let winner = replacement.compute_txid();
    first.apply_unconfirmed_txs([(original, 24)]);
    let mut update = Update::default();
    update.tx_update.evicted_ats.insert((id, 25));
    second.apply_update(update).unwrap();
    assert!(second.tx_graph().get_tx(id).is_none());

    for view in views(&[&first, &second]) {
        assert!(view.activity.is_empty());
        assert_eq!(view.summary.visible_total_sats, 0);
    }

    second.apply_unconfirmed_txs([(replacement, 20)]);
    for view in views(&[&first, &second]) {
        assert_eq!(view.activity.len(), 1);
        assert_eq!(view.activity[0].txid.0, winner);
        assert_eq!(view.summary.visible_total_sats, 47_000);
    }

    let mut update = Update::default();
    update.tx_update.seen_ats.insert((id, 26));
    first.apply_update(update).unwrap();
    assert_eq!(views(&[&first, &second])[0].summary.visible_total_sats, 49_000);
}

#[test]
fn rejected_child_cannot_confirm_its_parent() {
    let [mut first, mut second] = wallets();
    let parent = payment(&[input(1)], vec![output(&first, KeychainKind::External, 49_000)]);
    let id = parent.compute_txid();
    let child = payment(
        &[OutPoint::new(id, 0), input(2)],
        vec![output(&first, KeychainKind::External, 51_000)],
    );
    let other = payment(&[input(2)], vec![output(&second, KeychainKind::External, 3_000)]);
    let replacement = payment(&[input(1)], vec![output(&second, KeychainKind::External, 47_000)]);
    let winner = replacement.compute_txid();
    first.apply_unconfirmed_txs([(parent, 10)]);
    confirm(&mut first, child, 20);
    second.apply_unconfirmed_txs([(replacement, 20)]);
    assert!(first.get_tx(id).unwrap().chain_position.is_confirmed());

    let [before, _] = views(&[&first, &second]);
    assert_eq!(before.summary.visible_balance.confirmed, 51_000);
    assert!(before.activity.iter().any(|tx| tx.txid.0 == id
        && matches!(tx.position, PortfolioPosition::Confirmed { height: 20, .. })));

    confirm(&mut second, other, 10);
    for view in views(&[&first, &second]) {
        assert_eq!(view.summary.visible_total_sats, 50_000);
        assert_eq!(view.summary.visible_balance.confirmed, 3_000);
        assert_eq!(view.activity.len(), 2);
        assert_eq!(view.activity[0].txid.0, winner);
    }
}

#[test]
fn a_second_confirmed_child_can_still_establish_the_parent() {
    let [mut first, mut second] = wallets();
    let parent = payment(
        &[input(1)],
        vec![
            output(&first, KeychainKind::External, 24_000),
            output(&first, KeychainKind::Internal, 25_000),
        ],
    );
    let id = parent.compute_txid();
    let lost = payment(
        &[OutPoint::new(id, 0), input(2)],
        vec![output(&first, KeychainKind::External, 26_000)],
    );
    let kept =
        payment(&[OutPoint::new(id, 1)], vec![output(&first, KeychainKind::External, 23_000)]);
    let other = payment(&[input(2)], vec![output(&second, KeychainKind::External, 3_000)]);
    let replacement = payment(&[input(1)], vec![output(&second, KeychainKind::External, 47_000)]);
    first.apply_unconfirmed_txs([(parent, 10)]);
    confirm(&mut first, lost, 20);
    confirm(&mut first, kept, 30);
    second.apply_unconfirmed_txs([(replacement, 20)]);
    confirm(&mut second, other, 10);

    for view in views(&[&first, &second]) {
        assert_eq!(view.summary.visible_balance.confirmed, 50_000);
        assert_eq!(view.activity.len(), 3);
        let parent = view.activity.iter().find(|tx| tx.txid.0 == id).unwrap();
        assert_eq!(parent.position, PortfolioPosition::Confirmed { height: 30, confirmed_at: 30 });
    }
}

#[test]
fn eviction_cancels_a_detached_anchor_across_wallets() {
    let [mut first, mut second] = wallets();
    let tx = payment(&[input(1)], vec![output(&first, KeychainKind::External, 49_000)]);
    let id = tx.compute_txid();

    let fork_block = BlockId { height: 10, hash: BlockHash::from_byte_array([9; 32]) };
    let anchor = ConfirmationBlockTime { block_id: fork_block, confirmation_time: 10 };
    let mut detached = Update::default();
    detached.tx_update.anchors.insert((anchor, id));
    detached.tx_update.txs.push(Arc::new(tx));
    first.apply_update(detached).unwrap();

    // detached without eviction remains visible as pending
    for view in views(&[&first, &second]) {
        assert_eq!(view.summary.visible_total_sats, 49_000);
        assert_eq!(view.activity.len(), 1);
    }

    // eviction reported by another wallet cancels the detached anchor
    let mut evicted = Update::default();
    evicted.tx_update.evicted_ats.insert((id, 25));
    second.apply_update(evicted).unwrap();

    for view in views(&[&first, &second]) {
        assert_eq!(view.summary.visible_total_sats, 0);
        assert!(view.activity.is_empty());
    }

    // a sighting strictly after the eviction restores the payment
    let mut seen_again = Update::default();
    seen_again.tx_update.seen_ats.insert((id, 26));
    first.apply_update(seen_again).unwrap();

    for view in views(&[&first, &second]) {
        assert_eq!(view.summary.visible_total_sats, 49_000);
        assert_eq!(view.activity.len(), 1);
    }
}

#[test]
fn floating_txout_survives_when_another_wallet_has_the_full_payment() {
    let [mut first, mut second] = wallets();
    let shared_output = output(&first, KeychainKind::External, 40_000);
    let funding = payment(
        &[input(1)],
        vec![shared_output.clone(), output(&second, KeychainKind::External, 10_000)],
    );
    let funding_id = funding.compute_txid();
    let owned_point = OutPoint::new(funding_id, 0);

    // wallet A knows its output only as a floating prevout while wallet B has the full funding tx
    let mut prevout_only = Update::default();
    prevout_only.tx_update.txouts.insert(owned_point, shared_output);
    first.apply_update(prevout_only).unwrap();
    confirm(&mut second, funding, 10);

    // wallet A's spend of that output loses to a competing spend on a second input
    let losing_spend =
        payment(&[owned_point, input(2)], vec![output(&first, KeychainKind::External, 39_000)]);
    let winning_conflict =
        payment(&[input(2)], vec![output(&second, KeychainKind::External, 5_000)]);
    first.apply_unconfirmed_txs([(losing_spend, 10)]);
    confirm(&mut second, winning_conflict, 11);

    assert!(first.tx_graph().get_tx(funding_id).is_none());
    for view in views(&[&first, &second]) {
        assert_eq!(view.summary.visible_total_sats, 55_000);
        assert_eq!(view.summary.visible_balance.confirmed, 55_000);
        assert!(view.activity.iter().any(|tx| tx.txid.0 == funding_id));
    }
}
