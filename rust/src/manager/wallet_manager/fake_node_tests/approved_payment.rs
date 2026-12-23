//! Checks that only the payment a user reviewed is signed, finalized and sent to the node

use std::sync::Arc;

use bdk_wallet::Wallet as BdkWallet;
use bitcoin::{
    Amount, OutPoint, Psbt, ScriptBuf, Sequence, Transaction as BdkTransaction, Witness,
    absolute::LockTime, consensus::encode::serialize_hex, sighash::EcdsaSighashType,
    transaction::Version,
};
use cove_types::confirm::ConfirmDetails;

use super::{
    Fixture, HardwareSend, Msg, ScannerResponse, fresh_mnemonic, hardware_screen_draft,
    hardware_send, receive_script,
};
use crate::{
    manager::{
        import_wallet_manager::import_mnemonic_with_target,
        wallet_manager::{Error, RustWalletManager},
    },
    mnemonic::MnemonicExt as _,
    network::Network,
    router::UnsignedPaymentMode,
    signed_import::SignedTransactionOrPsbt,
    transaction::ffi::BitcoinTransaction,
    wallet::{
        Address, WalletAddressType, approved_payment::PaymentApprovalFailure,
        finalize::PsbtFinalizeFailure, metadata::WalletMode,
    },
};

/// The wallet of a hardware signer, which signs whatever it is given
fn signer(hardware: &HardwareSend) -> BdkWallet {
    hardware
        .mnemonic
        .clone()
        .into_descriptors(None, Network::Signet, WalletAddressType::NativeSegwit)
        .into_create_params()
        .network(bitcoin::Network::Signet)
        .create_wallet_no_persist()
        .unwrap()
}

/// Returns `psbt` with partial signatures, as a hardware signer does
#[allow(deprecated)] // `SignOptions` is the only signing API bdk_wallet offers
fn sign(signer: &BdkWallet, mut psbt: Psbt) -> Psbt {
    let options = bdk_wallet::SignOptions {
        try_finalize: false,
        allow_all_sighashes: true,
        ..Default::default()
    };

    signer.sign(&mut psbt, options).unwrap();
    assert!(psbt.inputs.iter().all(|input| !input.partial_sigs.is_empty()), "every input signs");
    psbt
}

/// Finalizes `psbt` without any of Cove's checks, as a signer that returns a raw transaction does
#[allow(deprecated)]
fn finalized_by_signer(signer: &BdkWallet, psbt: Psbt) -> BdkTransaction {
    let options = bdk_wallet::SignOptions { allow_all_sighashes: true, ..Default::default() };
    let mut psbt = sign(signer, psbt);
    assert!(signer.finalize_psbt(&mut psbt, options).unwrap(), "the signer finalizes");

    psbt.extract_tx_unchecked_fee_rate()
}

async fn reviewed_draft(hardware: &HardwareSend) -> Arc<ConfirmDetails> {
    hardware.send.finalize_and_go_to_next_screen();
    Arc::new(hardware_screen_draft(hardware).await)
}

/// Changes a signer could make to a payment before signing it
fn changed_payments(draft: &Psbt) -> Vec<(&'static str, Psbt)> {
    let change = |label, edit: fn(&mut BdkTransaction)| {
        let mut psbt = draft.clone();
        edit(&mut psbt.unsigned_tx);
        (label, psbt)
    };

    vec![
        change("amount moved between outputs", |tx| {
            tx.output[0].value += Amount::from_sat(1_000);
            tx.output[1].value -= Amount::from_sat(1_000);
        }),
        change("outputs pay each other's scripts", |tx| {
            let first = tx.output[0].script_pubkey.clone();
            tx.output[0].script_pubkey = tx.output[1].script_pubkey.clone();
            tx.output[1].script_pubkey = first;
        }),
        change("another recipient", |tx| {
            tx.output[0].script_pubkey = ScriptBuf::new_op_return([1]);
        }),
        change("outputs reordered", |tx| tx.output.swap(0, 1)),
        change("higher fee", |tx| tx.output[1].value -= Amount::from_sat(1)),
        change("replacement signaling removed", |tx| tx.input[0].sequence = Sequence::MAX),
        change("lock time", |tx| tx.lock_time = LockTime::from_height(1).unwrap()),
        change("version", |tx| tx.version = Version::ONE),
    ]
}

#[tokio::test(flavor = "current_thread")]
async fn a_signer_cannot_change_the_reviewed_payment() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let hardware = hardware_send(&mut fx).await;
    let draft = reviewed_draft(&hardware).await;
    let signer = signer(&hardware);
    let changed = Error::PaymentNotApproved(PaymentApprovalFailure::TransactionChanged);

    for (label, psbt) in changed_payments(&draft.psbt.0) {
        let signed = Arc::new(sign(&signer, psbt.clone()).into());
        let finalized = hardware.manager.finalize_psbt(draft.clone(), signed).await;
        assert_eq!(finalized.err(), Some(changed.clone()), "signed PSBT: {label}");

        // a raw transaction skips finalizing, so sending checks it again
        let raw = Arc::new(BitcoinTransaction(finalized_by_signer(&signer, psbt)));
        let sent = hardware.manager.broadcast_transaction(draft.clone(), raw).await;
        assert_eq!(sent, Err(changed.clone()), "raw transaction: {label}");
    }

    assert!(fx.node.esplora_broadcast_attempts().is_empty(), "nothing reached the node");
}

#[tokio::test(flavor = "current_thread")]
async fn a_raw_transaction_needs_valid_signatures_over_the_whole_payment() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let hardware = hardware_send(&mut fx).await;
    let draft = reviewed_draft(&hardware).await;
    let signer = signer(&hardware);

    // an unsigned import has the same unsigned ID as the draft, so it opens the draft
    let hex = serialize_hex(&draft.psbt.0.unsigned_tx);
    let imported = SignedTransactionOrPsbt::try_parse(&hex).unwrap();
    assert_eq!(imported.unsigned_tx_id(), draft.id());
    let unsigned = imported.transaction().unwrap();

    let signed = finalized_by_signer(&signer, draft.psbt.0.clone());
    let mut half_signed = signed.clone();
    half_signed.input[0].witness = Witness::new();

    let mut wrong_signature = signed;
    let witness = &wrong_signature.input[0].witness;
    let (mut signature, key) = (witness[0].to_vec(), witness[1].to_vec());
    signature[20] ^= 1;
    wrong_signature.input[0].witness = Witness::from_slice(&[signature, key]);

    let cases = [
        ("unsigned", unsigned, PsbtFinalizeFailure::MissingSignatures),
        (
            "one input unsigned",
            Arc::new(half_signed.into()),
            PsbtFinalizeFailure::MissingSignatures,
        ),
        ("invalid", Arc::new(wrong_signature.into()), PsbtFinalizeFailure::InvalidSignatures),
    ];

    for (label, transaction, expected) in cases {
        let sent = hardware.manager.broadcast_transaction(draft.clone(), transaction).await;
        assert_eq!(sent, Err(expected.into()), "{label}");
    }

    let open_ended = [
        EcdsaSighashType::None,
        EcdsaSighashType::Single,
        EcdsaSighashType::AllPlusAnyoneCanPay,
        EcdsaSighashType::NonePlusAnyoneCanPay,
        EcdsaSighashType::SinglePlusAnyoneCanPay,
    ];

    for sighash in open_ended {
        let mut psbt = draft.psbt.0.clone();
        psbt.inputs[0].sighash_type = Some(sighash.into());
        let expected = Error::from(PsbtFinalizeFailure::IncompleteSignatures);

        let signed = Arc::new(sign(&signer, psbt.clone()).into());
        let finalized = hardware.manager.finalize_psbt(draft.clone(), signed).await;
        assert_eq!(finalized.err(), Some(expected.clone()), "signed PSBT: {sighash}");

        let raw = Arc::new(finalized_by_signer(&signer, psbt).into());
        let sent = hardware.manager.broadcast_transaction(draft.clone(), raw).await;
        assert_eq!(sent, Err(expected), "raw transaction: {sighash}");
    }

    assert!(fx.node.esplora_broadcast_attempts().is_empty(), "nothing reached the node");
}

#[tokio::test(flavor = "current_thread")]
async fn a_signed_psbt_and_a_signed_transaction_send_the_reviewed_payment() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;

    for raw in [false, true] {
        let mut fx = Fixture::signet();
        let hardware = hardware_send(&mut fx).await;
        let draft = reviewed_draft(&hardware).await;
        let signer = signer(&hardware);

        let transaction = if raw {
            finalized_by_signer(&signer, draft.psbt.0.clone()).into()
        } else {
            let signed = Arc::new(sign(&signer, draft.psbt.0.clone()).into());
            hardware.manager.finalize_psbt(draft.clone(), signed).await.unwrap()
        };

        hardware
            .manager
            .broadcast_transaction(draft.clone(), Arc::new(transaction))
            .await
            .expect("the reviewed payment broadcasts");

        let attempts = fx.node.esplora_broadcast_attempts();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].output, draft.psbt.0.unsigned_tx.output);
        assert_eq!(attempts[0].compute_txid(), draft.psbt.0.unsigned_tx.compute_txid());
    }
}

/// A hot wallet of `address_type` with two confirmed coins
async fn hot_wallet(fx: &mut Fixture, address_type: WalletAddressType) -> RustWalletManager {
    let mnemonic = fresh_mnemonic();
    let external = mnemonic
        .clone()
        .into_descriptors(None, fx.network, address_type)
        .external
        .extended_descriptor;

    for index in 0..2 {
        let script = external.at_derivation_index(index).unwrap().script_pubkey();
        let funding = fx.node.chain().pay(&script, Amount::from_sat(60_000));
        fx.node.chain().confirm(funding);
    }

    let wallet = import_mnemonic_with_target(mnemonic, fx.network, WalletMode::Main).unwrap();
    let (manager, mut screen) = fx.open(wallet.id.clone());
    manager.start_wallet_scan().await.unwrap();

    // imported words open as native segwit, and discovery then offers the type that has coins
    if address_type != WalletAddressType::NativeSegwit {
        screen
            .until("discovery to offer the funded address type", |message| {
                matches!(message, Msg::WalletScannerResponse(ScannerResponse::FoundAddresses(_)))
            })
            .await;

        manager.switch_to_different_wallet_address_type(address_type).await.unwrap();
    }

    screen.until_scan_settles().await;
    manager.force_wallet_scan().await.unwrap();
    screen.until_scan_settles().await;
    assert_eq!(manager.balance().await.unwrap().0.confirmed, Amount::from_sat(120_000));

    manager
}

async fn confirm(manager: &RustWalletManager, to: Address, sats: u64) -> ConfirmDetails {
    let amount = crate::transaction::Amount::from_sat(sats);
    let fee_rate = bitcoin::FeeRate::from_sat_per_vb(2).unwrap().into();
    manager.confirm_txn(amount, Arc::new(to), fee_rate).await.expect("the payment builds")
}

/// Sends a payment with change to someone else, then one back to the wallet itself
async fn check_hot_wallet_sends(address_type: WalletAddressType) {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let manager = hot_wallet(&mut fx, address_type).await;

    let own = receive_script(&manager, 7).await;
    let own = bitcoin::Address::from_script(&own, bitcoin::Network::Signet).unwrap();
    let payments = [(Address::preview_new(), 80_000), (Address::new(own), 10_000)];

    for (sent, (to, sats)) in payments.into_iter().enumerate() {
        let details = confirm(&manager, to, sats).await;
        let expected = details.psbt.0.unsigned_tx.output.clone();
        assert_eq!(expected.len(), 2, "the payment has change");

        manager
            .initiate_payment(Arc::new(details), UnsignedPaymentMode::Standard)
            .await
            .unwrap_or_else(|error| panic!("payment {sent}: {error}"));

        let attempts = fx.node.esplora_broadcast_attempts();
        assert_eq!(attempts.len(), sent + 1);
        assert_eq!(attempts[sent].output, expected);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_native_segwit_hot_wallet_sends_reviewed_payments() {
    check_hot_wallet_sends(WalletAddressType::NativeSegwit).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_wrapped_segwit_hot_wallet_sends_reviewed_payments() {
    check_hot_wallet_sends(WalletAddressType::WrappedSegwit).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_legacy_hot_wallet_sends_reviewed_payments() {
    check_hot_wallet_sends(WalletAddressType::Legacy).await;
}

/// The confirmation holds both the values shown and the PSBT, so they must agree before a hot
/// wallet signs
#[tokio::test(flavor = "current_thread")]
async fn a_confirmation_that_does_not_match_its_transaction_is_never_signed() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let manager = hot_wallet(&mut fx, WalletAddressType::NativeSegwit).await;
    let details = confirm(&manager, Address::preview_new(), 80_000).await;

    let change = |label, edit: fn(&mut ConfirmDetails)| {
        let mut details = details.clone();
        edit(&mut details);
        (label, details)
    };

    let external = |output: &&mut bitcoin::TxOut| output.value == Amount::from_sat(80_000);
    let internal = |output: &&mut bitcoin::TxOut| output.value != Amount::from_sat(80_000);
    let mut paid_twice = details.clone();
    let outputs = &mut paid_twice.psbt.0.unsigned_tx.output;
    let recipient = outputs.iter_mut().find(external).unwrap().script_pubkey.clone();
    outputs.iter_mut().find(internal).unwrap().script_pubkey = recipient;

    let mismatched = [
        change("another recipient", |details| {
            let script = ScriptBuf::new_p2wpkh(&bitcoin::hashes::Hash::from_byte_array([7; 20]));
            let other = bitcoin::Address::from_script(&script, bitcoin::Network::Signet).unwrap();
            details.sending_to = Address::new(other);
        }),
        change("amount", |details| details.sending_amount = Amount::from_sat(79_999).into()),
        change("fee", |details| {
            let fee = Amount::from(details.fee_total) + Amount::ONE_SAT;
            details.fee_total = fee.into();
            details.spending_amount = (Amount::from_sat(80_000) + fee).into();
        }),
        change("total", |details| {
            let total = Amount::from(details.spending_amount) + Amount::ONE_SAT;
            details.spending_amount = total.into();
        }),
        change("claimed input value", |details| {
            details.psbt.0.inputs[0].witness_utxo.as_mut().unwrap().value += Amount::ONE_SAT;
        }),
        change("claimed input value and a fee that agrees with it", |details| {
            let input = &mut details.psbt.0.inputs[0];
            input.witness_utxo.as_mut().unwrap().value += Amount::ONE_SAT;

            // only the coin's real value disproves the fee shown
            let fee = Amount::from(details.fee_total) + Amount::ONE_SAT;
            details.fee_total = fee.into();
            details.spending_amount = (Amount::from_sat(80_000) + fee).into();
        }),
        change("coin the wallet does not know", |details| {
            details.psbt.0.unsigned_tx.input[0].previous_output.vout += 1;
            details.psbt.0.inputs[0].non_witness_utxo = None;
        }),
        change("fewer input records than inputs", |details| {
            details.psbt.0.inputs.pop();
        }),
        ("change paid to someone else", paid_twice),
    ];

    for (label, details) in mismatched {
        let sent = manager.initiate_payment(Arc::new(details), UnsignedPaymentMode::Standard).await;
        let expected = Error::PaymentNotApproved(PaymentApprovalFailure::ReviewMismatch);
        assert_eq!(sent, Err(expected), "{label}");
    }

    assert!(fx.node.esplora_broadcast_attempts().is_empty(), "nothing reached the node");

    // the unchanged confirmation still sends
    let payment = Arc::new(details.clone());
    manager.initiate_payment(payment, UnsignedPaymentMode::Standard).await.unwrap();
    assert_eq!(fx.node.esplora_broadcast_attempts().len(), 1);

    // the wallet now knows the coin it paid, but it belongs to the recipient
    let sent = fx.node.esplora_broadcast_attempts().remove(0);
    let paid = sent.output.iter().position(|output| output.value == Amount::from_sat(80_000));
    let paid = paid.unwrap();
    let mut spends_paid_coin = details;
    let psbt = &mut spends_paid_coin.psbt.0;
    psbt.unsigned_tx.input[0].previous_output = OutPoint::new(sent.compute_txid(), paid as u32);
    psbt.inputs[0].non_witness_utxo = None;
    psbt.inputs[0].witness_utxo = Some(sent.output[paid].clone());

    // that coin is worth 20,000 sats more than the one it replaces, which goes to the fee
    let fee = Amount::from(spends_paid_coin.fee_total) + Amount::from_sat(20_000);
    spends_paid_coin.fee_total = fee.into();
    spends_paid_coin.spending_amount = (Amount::from_sat(80_000) + fee).into();

    let payment = Arc::new(spends_paid_coin);
    let sent = manager.initiate_payment(payment, UnsignedPaymentMode::Standard).await;
    let expected = Error::PaymentNotApproved(PaymentApprovalFailure::ReviewMismatch);
    assert_eq!(sent, Err(expected), "someone else's coin");
    assert_eq!(fx.node.esplora_broadcast_attempts().len(), 1);
}

/// BDK leaves an input alone when it already has a final signature, so signing succeeds without
/// ever checking it
#[tokio::test(flavor = "current_thread")]
async fn a_hot_wallet_never_sends_a_signature_its_draft_already_had() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let mut fx = Fixture::signet();
    let manager = hot_wallet(&mut fx, WalletAddressType::NativeSegwit).await;
    let details = confirm(&manager, Address::preview_new(), 80_000).await;

    let mut signed_before = details.clone();
    let witness = Witness::from_slice(&[[1; 71].as_slice(), [2; 33].as_slice()]);
    signed_before.psbt.0.inputs[0].final_script_witness = Some(witness);

    let payment = Arc::new(signed_before);
    let sent = manager.initiate_payment(payment, UnsignedPaymentMode::Standard).await;
    assert_eq!(sent, Err(PsbtFinalizeFailure::InvalidSignatures.into()));
    assert!(fx.node.esplora_broadcast_attempts().is_empty(), "nothing reached the node");
}
