//! End-to-end tests of the watch-only hardware wallet PSBT loop over animated QR codes
//!
//! Cove builds and saves a draft, exports it as UR and BBQr frames, and an independent signer
//! decodes, signs and re-encodes it. The signed frames then come back one at a time through
//! the scanner, the draft lookup and the finalize call the hardware send screen uses, so a
//! regression anywhere in that loop fails here instead of in a camera session

use std::{sync::Arc, time::Duration};

use bbqr::{
    continuous_join::{ContinuousJoinResult, ContinuousJoiner},
    encode::Encoding,
    file_type::FileType,
    qr::Version,
    split::{Split, SplitOptions},
};
use bdk_wallet::{
    bitcoin::{self, Psbt as BdkPsbt},
    miniscript::interpreter::Interpreter,
    psbt::PsbtUtils as _,
};
use cove_tokio::FutureTimeoutExt as _;
use cove_ur::UrFountain;
use foundation_ur::{Decoder as UrDecoder, Encoder as UrEncoder, UR};

use crate::{
    database::{
        Database, test_support::RestoreWalletTarget,
        unsigned_transactions::UnsignedTransactionsTableError,
    },
    manager::wallet_manager::{RustWalletManager, WalletManagerError},
    multi_format::{MultiFormat, StringOrData},
    qr_scanner::{QrScannerFFI, ScanProgress, ScanResult},
    test_support::hardware_signing::{
        FEE_RATE_SAT_PER_VB, FUNDING_SATS, SEND_SATS, SIGNER_MNEMONIC, SignerScript, TestSigner,
        UNRELATED_SIGNER_MNEMONIC, assert_matches_draft, external_address, external_recipient,
        fund_offline, init_signet_globals, save_hardware_draft,
    },
    transaction::{Amount, FeeRate},
    wallet::{
        Address, Wallet,
        approved_payment::PaymentApprovalFailure,
        finalize::PsbtFinalizeFailure,
        metadata::{WalletId, WalletType},
    },
    wallet_lifecycle::WalletLifecycleFailure,
};
use cove_types::{
    BbqrAnimation,
    confirm::{ConfirmDetails, QrDensity},
    psbt::Psbt,
};

/// Fragment length for the signer's UR frames, small enough to need many frames
const SIGNED_UR_FRAGMENT_LEN: usize = 60;

struct Fixture {
    manager: RustWalletManager,
    signer: TestSigner,
    recipient: Address,
    details: ConfirmDetails,
    // dropped last so the network is restored after the manager shuts down
    _restore: RestoreWalletTarget,
}

/// A funded Signet watch-only wallet imported from the signer's public descriptor, with one
/// saved hardware draft
async fn hardware_wallet_with_draft() -> Fixture {
    hardware_wallet_with_draft_for(SignerScript::NativeSegwit).await
}

/// [`hardware_wallet_with_draft`] for a signer that exports the given script type
async fn hardware_wallet_with_draft_for(script: SignerScript) -> Fixture {
    let restore = init_signet_globals();
    let signer = TestSigner::with_script(SIGNER_MNEMONIC, bitcoin::Network::Signet, script);
    let id = {
        let wallet = Wallet::try_new_persisted_from_xpub(signer.public_descriptor().to_string())
            .expect("watch-only wallet imports");

        // the hardware send screen only saves drafts for cold and xpub-only wallets
        assert_eq!(wallet.metadata.wallet_type, WalletType::Cold);
        wallet.id.clone()
    };

    fund_offline(&id, &FUNDING_SATS);

    let manager = RustWalletManager::try_new(id).expect("wallet manager loads");
    let recipient = external_recipient();
    let details = save_hardware_draft(&manager, &recipient).await;

    Fixture { manager, signer, recipient, details, _restore: restore }
}

/// Smaller QR codes than the default, as a user picks on the export screen, so both
/// formats animate over several frames
fn low_density() -> QrDensity {
    (0..5).fold(QrDensity::new(), |density, _| density.decrease())
}

/// What a signer reads from Cove's animated UR export, decoded without Cove's UR code
///
/// The signer misses the export's second frame, so the fountain parts after the first pass
/// must make up for it, as they do for a camera that can't read one frame
fn read_cove_ur_export(fountain: &UrFountain) -> BdkPsbt {
    let count = fountain.sequence_count();
    assert!(count > 2, "export animates over several frames, got {count}");

    // the signer never reads fragment 2, so a fountain-mixed part has to fill it in
    let missed = format!("UR:CRYPTO-PSBT/2-{count}/");

    let mut decoder = UrDecoder::default();
    for index in 0..3 * count {
        let frame = fountain.frame(index);
        assert!(
            frame.starts_with("UR:CRYPTO-PSBT/"),
            "frame is an uppercase crypto-psbt UR: {frame}"
        );

        if frame.starts_with(&missed) {
            continue;
        }

        // a UR is case-insensitive, and foundation-ur parses the lowercase form
        let frame = frame.to_ascii_lowercase();
        decoder.receive(UR::parse(&frame).expect("frame parses")).expect("frame decodes");

        if decoder.is_complete() {
            break;
        }
    }

    assert!(decoder.is_complete(), "fountain parts make up for the missed frame");
    let cbor = decoder.message().expect("message decodes").expect("message is complete");

    // crypto-psbt is an untagged CBOR byte string holding the PSBT
    let ciborium::Value::Bytes(psbt) = ciborium::from_reader(cbor).expect("CBOR decodes") else {
        panic!("crypto-psbt payload is a CBOR byte string");
    };

    BdkPsbt::deserialize(&psbt).expect("PSBT parses")
}

/// What a signer reads from Cove's animated BBQr export, joined by the bbqr crate alone
fn read_cove_bbqr_export(plan: &BbqrAnimation, expected: &BdkPsbt) -> BdkPsbt {
    let n = plan.sequence_count();
    assert!(n > 2, "export animates over several frames, got {n}");

    let read = |ticks: &mut dyn Iterator<Item = u32>| {
        let mut joiner = ContinuousJoiner::new();

        for tick in ticks {
            if let ContinuousJoinResult::Complete(joined) =
                joiner.add_part(plan.frame(tick)).unwrap()
            {
                assert_eq!(joined.file_type, FileType::Psbt);
                assert_eq!(joined.data, expected.serialize());
                return BdkPsbt::deserialize(&joined.data).expect("PSBT parses");
            }
        }

        panic!("BBQr frames did not join");
    };

    let reversed = read(&mut (0..n).rev().flat_map(|tick| [tick, tick]));
    let period = if n > 12 { 2 } else { n + 1 };
    let periodic = read(&mut (1..=4 * n).filter(|tick| tick % period != 1));
    assert_eq!(reversed, periodic);
    periodic
}

/// The signer's UR frames: every pure part, then fountain parts a scanner can use to fill gaps
fn signed_ur_frames(psbt: &BdkPsbt, fountain_parts: usize) -> (Vec<String>, Vec<String>) {
    let mut cbor = Vec::new();
    ciborium::into_writer(&ciborium::Value::Bytes(psbt.serialize()), &mut cbor)
        .expect("CBOR encodes");

    let mut encoder = UrEncoder::new();
    encoder.start("crypto-psbt", &cbor, SIGNED_UR_FRAGMENT_LEN);

    let pure_count = encoder.sequence_count() as usize;
    let pure = (0..pure_count).map(|_| encoder.next_part().to_string()).collect();
    let fountain = (0..fountain_parts).map(|_| encoder.next_part().to_string()).collect();

    (pure, fountain)
}

/// The signer's BBQr frames, split by the bbqr crate at the smallest common QR size
fn signed_bbqr_frames(psbt: &BdkPsbt) -> Vec<String> {
    let options = SplitOptions {
        encoding: Encoding::Zlib,
        min_split_number: 1,
        max_split_number: 100,
        min_version: Version::V01,
        max_version: Version::V05,
    };

    Split::try_from_data(&psbt.serialize(), FileType::Psbt, options).expect("BBQr splits").parts
}

/// Reversed, with frames the camera saw twice, as a scanner meets a looping animation
/// joined midway
fn camera_order(frames: &[String]) -> Vec<String> {
    let mut order: Vec<String> = frames.iter().rev().cloned().collect();
    order.insert(1, order[0].clone());
    order.insert(4, order[2].clone());

    order
}

/// Feeds frames one at a time and returns the scanned data, checking that the scan completes
/// exactly on the last frame and reports progress, not an error, on every earlier one
fn scan_frames(scanner: &QrScannerFFI, frames: &[String]) -> MultiFormat {
    let (last, earlier) = frames.split_last().expect("at least one frame");

    for (index, frame) in earlier.iter().enumerate() {
        match scanner.scan(StringOrData::String(frame.clone())) {
            Ok(ScanResult::InProgress { .. }) => {}
            other => panic!("frame {index} of {} should be in progress: {other:?}", frames.len()),
        }
    }

    match scanner.scan(StringOrData::String(last.clone())) {
        Ok(ScanResult::Complete { data, .. }) => data,
        other => panic!("last frame should complete the scan: {other:?}"),
    }
}

/// Feeds frames that never add up to the whole message and checks the scan stays incomplete
fn assert_scan_stays_incomplete(scanner: &QrScannerFFI, frames: &[String]) -> ScanProgress {
    let mut progress = None;

    for (index, frame) in frames.iter().enumerate() {
        match scanner.scan(StringOrData::String(frame.clone())) {
            Ok(ScanResult::InProgress { progress: current, .. }) => progress = Some(current),
            other => panic!("truncated frame {index} must not complete the scan: {other:?}"),
        }
    }

    progress.expect("at least one frame")
}

fn scanned_psbt(data: MultiFormat) -> Psbt {
    match data {
        MultiFormat::SignedPsbt(psbt) => Arc::unwrap_or_clone(psbt),
        other => panic!("scan should produce a signed PSBT, got {other:?}"),
    }
}

/// Runs the import half of the hardware send screen: find the saved draft for the scanned
/// PSBT, then finalize it through the draft's wallet
async fn import_and_finalize(fixture: &Fixture, scanned: Psbt) -> bitcoin::Transaction {
    let record = Database::global()
        .unsigned_transactions()
        .get_tx(&scanned.tx_id())
        .expect("draft lookup reads")
        .expect("scanned PSBT matches the saved draft");

    assert_eq!(record.wallet_id, fixture.manager.id);
    assert_eq!(record.confirm_details, fixture.details, "draft shows what the user reviewed");

    let transaction = fixture
        .manager
        .finalize_psbt(Arc::new(fixture.details.clone()), Arc::new(scanned))
        .await
        .expect("signed draft finalizes");

    transaction.0
}

#[tokio::test(flavor = "current_thread")]
async fn signed_animated_ur_and_bbqr_from_an_external_signer_finalize_the_saved_draft() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let fixture = hardware_wallet_with_draft().await;
    let density = low_density();

    let from_ur = read_cove_ur_export(
        &fixture.details.psbt_to_ur_with_density(&density).expect("UR export encodes"),
    );

    let from_bbqr = read_cove_bbqr_export(
        &fixture.details.psbt_to_bbqr_with_density(&density).expect("BBQr export encodes"),
        &fixture.details.psbt.0,
    );

    assert_eq!(from_ur, fixture.details.psbt.0, "UR export carries the draft PSBT");
    assert_eq!(from_bbqr, fixture.details.psbt.0, "BBQr export carries the draft PSBT");

    let signed = fixture.signer.sign(&from_ur);
    let scanner = QrScannerFFI::new();

    // UR: every pure part out of order, with repeats
    let (pure, fountain) = signed_ur_frames(&signed, 0);
    assert!(pure.len() > 3, "signed PSBT animates over several UR frames");

    let scanned = scanned_psbt(scan_frames(&scanner, &camera_order(&pure)));
    assert_eq!(scanned.0, signed, "UR scan returns the signed PSBT unchanged");
    assert!(fountain.is_empty());

    let transaction = import_and_finalize(&fixture, scanned).await;
    assert_matches_draft(&transaction, &fixture.details, &fixture.recipient, |script| {
        fixture.signer.is_mine(script)
    });

    // UR: a missed frame stays incomplete until fountain parts make up for it
    scanner.reset();
    let (pure, fountain) = signed_ur_frames(&signed, 2 * pure.len());
    let missing_one: Vec<String> = pure.iter().skip(1).cloned().collect();

    let ScanProgress::Ur { percentage } = assert_scan_stays_incomplete(&scanner, &missing_one)
    else {
        panic!("UR scan reports UR progress");
    };

    assert!(percentage < 1.0, "a scan missing a frame is not complete: {percentage}");

    let completing = fountain
        .iter()
        .position(|frame| {
            matches!(
                scanner.scan(StringOrData::String(frame.clone())),
                Ok(ScanResult::Complete { .. })
            )
        })
        .expect("fountain parts complete the scan");

    let Ok(ScanResult::Complete { data, .. }) =
        scanner.scan(StringOrData::String(fountain[completing].clone()))
    else {
        panic!("a completed scan keeps returning its result until reset");
    };

    assert_eq!(scanned_psbt(data).0, signed, "fountain-recovered scan returns the signed PSBT");

    // BBQr: out of order, with repeats
    scanner.reset();
    let bbqr = signed_bbqr_frames(&fixture.signer.sign(&from_bbqr));
    assert!(bbqr.len() > 3, "signed PSBT animates over several BBQr frames");

    let scanned = scanned_psbt(scan_frames(&scanner, &camera_order(&bbqr)));
    assert_eq!(scanned.0, signed, "BBQr scan returns the signed PSBT unchanged");

    let transaction = import_and_finalize(&fixture, scanned).await;
    assert_matches_draft(&transaction, &fixture.details, &fixture.recipient, |script| {
        fixture.signer.is_mine(script)
    });
}

/// What SeedSigner exports after signing: the unsigned transaction and each input's signatures,
/// with every UTXO, derivation and output field dropped to shrink the QR
fn trimmed_like_seedsigner(signed: &BdkPsbt) -> BdkPsbt {
    let mut trimmed =
        BdkPsbt::from_unsigned_tx(signed.unsigned_tx.clone()).expect("unsigned tx has no scripts");

    for (trimmed_input, input) in trimmed.inputs.iter_mut().zip(&signed.inputs) {
        trimmed_input.partial_sigs = input.partial_sigs.clone();
    }

    trimmed
}

#[tokio::test(flavor = "current_thread")]
async fn a_signed_psbt_trimmed_to_its_signatures_finalizes_the_saved_draft() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let fixture = hardware_wallet_with_draft().await;

    let trimmed = trimmed_like_seedsigner(&fixture.signer.sign(&fixture.details.psbt.0));
    assert!(
        trimmed.inputs.iter().all(|input| input.witness_utxo.is_none()
            && input.non_witness_utxo.is_none()
            && input.bip32_derivation.is_empty()),
        "the export carries no UTXO or derivation for any input"
    );

    // SeedSigner exports only animated crypto-psbt URs
    let (pure, _) = signed_ur_frames(&trimmed, 0);
    let scanned = scanned_psbt(scan_frames(&QrScannerFFI::new(), &pure));
    assert_eq!(scanned.0, trimmed, "UR scan returns the trimmed PSBT unchanged");

    let transaction = import_and_finalize(&fixture, scanned).await;
    assert_matches_draft(&transaction, &fixture.details, &fixture.recipient, |script| {
        fixture.signer.is_mine(script)
    });
}

/// Every input of a finalized transaction satisfies the script of the output it spends, checked
/// by the miniscript interpreter so legacy, wrapped and native segwit spends verify alike
fn assert_inputs_verify(transaction: &bitcoin::Transaction, prevouts: &[bitcoin::TxOut]) {
    let secp = bitcoin::secp256k1::Secp256k1::verification_only();
    let all_prevouts = bitcoin::sighash::Prevouts::All(prevouts);

    for (index, (input, prevout)) in transaction.input.iter().zip(prevouts).enumerate() {
        let interpreter = Interpreter::from_txdata(
            &prevout.script_pubkey,
            &input.script_sig,
            &input.witness,
            input.sequence,
            transaction.lock_time,
        )
        .unwrap_or_else(|error| panic!("input {index} parses: {error}"));

        let errors: Vec<_> = interpreter
            .iter(&secp, transaction, index, &all_prevouts)
            .filter_map(Result::err)
            .collect();

        assert!(errors.is_empty(), "input {index} verifies: {errors:?}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn trimmed_signed_psbts_finalize_for_every_address_type() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;

    for script in SignerScript::ALL {
        let fixture = hardware_wallet_with_draft_for(script).await;
        let draft = &fixture.details.psbt.0;

        let trimmed = trimmed_like_seedsigner(&fixture.signer.sign(draft));
        let (pure, _) = signed_ur_frames(&trimmed, 0);
        let scanned = scanned_psbt(scan_frames(&QrScannerFFI::new(), &pure));

        let transaction = import_and_finalize(&fixture, scanned).await;

        // a legacy signature changes the txid, so compare what the transaction spends and pays
        let spent: Vec<_> = transaction.input.iter().map(|input| input.previous_output).collect();
        let drafted: Vec<_> =
            draft.unsigned_tx.input.iter().map(|input| input.previous_output).collect();
        assert_eq!(spent, drafted, "{script:?}: spends the drafted inputs");
        assert_eq!(
            transaction.output, draft.unsigned_tx.output,
            "{script:?}: pays the drafted outputs"
        );

        let prevouts: Vec<_> = (0..draft.inputs.len())
            .map(|index| draft.get_utxo_for(index).expect("draft carries previous outputs"))
            .collect();
        assert_inputs_verify(&transaction, &prevouts);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn signed_psbts_that_cannot_finalize_say_why() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let fixture = hardware_wallet_with_draft().await;
    let signed = fixture.signer.sign(&fixture.details.psbt.0);

    // a signer that holds only some of the keys signs only some inputs
    let mut half_signed = trimmed_like_seedsigner(&signed);
    half_signed.inputs[1].partial_sigs.clear();

    // a signature filed under a key this wallet doesn't have, as a signer with another seed or
    // passphrase returns it
    let mut wrong_key = trimmed_like_seedsigner(&signed);
    let (_, signature) = wrong_key.inputs[0].partial_sigs.pop_first().expect("input 0 is signed");
    let secp = bitcoin::secp256k1::Secp256k1::new();
    let other_key = bitcoin::secp256k1::SecretKey::from_slice(&[9; 32]).expect("valid key");
    wrong_key.inputs[0]
        .partial_sigs
        .insert(bitcoin::PublicKey::new(other_key.public_key(&secp)), signature);

    // a signature under the right key, but over another input, as a signer bug could return it
    let mut misplaced = trimmed_like_seedsigner(&signed);
    let other_signature =
        *misplaced.inputs[1].partial_sigs.values().next().expect("input 1 is signed");
    for signature in misplaced.inputs[0].partial_sigs.values_mut() {
        *signature = other_signature;
    }

    // a previous transaction that isn't the one the input spends, so it lacks the spent output
    let mut mismatched = trimmed_like_seedsigner(&signed);
    let mut unrelated = signed.unsigned_tx.clone();
    unrelated.output.clear();
    mismatched.inputs[1].non_witness_utxo = Some(unrelated);

    // the right previous transaction, but an output index past its end
    let draft = &fixture.details.psbt.0;
    let mut out_of_range = trimmed_like_seedsigner(&signed);
    out_of_range.unsigned_tx.input[1].previous_output.vout = 99;
    out_of_range.inputs[1].non_witness_utxo =
        Some(draft.inputs[1].non_witness_utxo.clone().expect("draft carries previous txs"));

    // a segwit input whose output claims another amount, which a signature can commit to
    let mut wrong_amount = trimmed_like_seedsigner(&signed);
    let mut claimed = draft.inputs[0].witness_utxo.clone().expect("draft carries witness UTXOs");
    claimed.value -= bitcoin::Amount::from_sat(1_000);
    wrong_amount.inputs[0].witness_utxo = Some(claimed);

    let cases: [(_, _, WalletManagerError); 7] = [
        ("misplaced signature", misplaced, PsbtFinalizeFailure::InvalidSignatures.into()),
        (
            "output index out of range",
            out_of_range,
            PaymentApprovalFailure::TransactionChanged.into(),
        ),
        (
            "mismatched previous transaction",
            mismatched,
            PsbtFinalizeFailure::MalformedInputs.into(),
        ),
        ("conflicting witness UTXO", wrong_amount, PsbtFinalizeFailure::MalformedInputs.into()),
        (
            "unsigned draft",
            fixture.details.psbt.0.clone(),
            PsbtFinalizeFailure::MissingSignatures.into(),
        ),
        ("one input unsigned", half_signed, PsbtFinalizeFailure::MissingSignatures.into()),
        ("signature from another key", wrong_key, PsbtFinalizeFailure::SignaturesDoNotMatch.into()),
    ];

    for (label, psbt, expected) in cases {
        let finalized = fixture
            .manager
            .finalize_psbt(Arc::new(fixture.details.clone()), Arc::new(Psbt::from(psbt)))
            .await;
        assert_eq!(finalized.err(), Some(expected), "{label}");
    }
}

/// The draft's change script, the one output that does not pay the recipient
fn change_script(details: &ConfirmDetails, recipient: &Address) -> bitcoin::ScriptBuf {
    let recipient_script = recipient.script_pubkey();
    let change: Vec<_> = details
        .psbt
        .0
        .unsigned_tx
        .output
        .iter()
        .filter(|output| output.script_pubkey != recipient_script)
        .collect();

    assert_eq!(change.len(), 1, "the draft has one change output");
    change[0].script_pubkey.clone()
}

/// Closes a wallet manager the way leaving the wallet screen does, after its actor has
/// handled every message queued before the close
async fn close_manager(manager: RustWalletManager) {
    // the actor handles messages in order, so a reply here means earlier sends have run
    manager.balance().await.expect("wallet actor answers before closing");
    drop(manager);
}

/// Opens the wallet again as a relaunch does, once the previous manager has finished closing
async fn reopen_manager(id: &WalletId) -> RustWalletManager {
    async {
        loop {
            match RustWalletManager::try_new(id.clone()) {
                Err(WalletManagerError::WalletLifecycle(
                    WalletLifecycleFailure::ManagerClosing { .. },
                )) => tokio::time::sleep(Duration::from_millis(10)).await,
                result => return result.expect("wallet manager reopens"),
            }
        }
    }
    .with_timeout(crate::test_support::loaded_host_wait(Duration::from_secs(2)))
    .await
    .expect("the previous wallet manager finishes closing")
}

#[tokio::test(flavor = "current_thread")]
async fn a_saved_draft_resumes_after_relaunch_and_deleting_it_releases_its_change_address() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;

    // the wallet's node client builds a TLS config when the wallet opens
    let _ = rustls::crypto::ring::default_provider().install_default();
    let Fixture { manager, signer, recipient, details, _restore } =
        hardware_wallet_with_draft().await;

    let draft_id = details.psbt.tx_id();
    let id = manager.id.clone();
    close_manager(manager).await;

    // a relaunch opens the wallet with the draft listed exactly as the user reviewed it
    let manager = reopen_manager(&id).await;
    let listed = manager.initial_state().unsigned_transactions;
    assert_eq!(listed.len(), 1, "the saved draft is listed after a relaunch");
    assert_eq!(listed[0].id(), draft_id);
    assert_eq!(listed[0].details(), details, "resuming shows the draft the user reviewed");

    // and its signature still finalizes the resumed draft
    let signed = Psbt::from(signer.sign(&listed[0].details().psbt.0));
    let finalized = manager
        .finalize_psbt(Arc::new(listed[0].details()), Arc::new(signed.clone()))
        .await
        .expect("resumed draft finalizes");

    assert_matches_draft(&finalized.0, &details, &recipient, |script| signer.is_mine(script));

    // deleting it removes the record, so its signature now matches nothing
    manager.delete_unsigned_transaction(Arc::new(draft_id)).expect("draft deletes");
    assert!(manager.get_unsigned_transactions().expect("drafts list").is_empty());
    assert_eq!(
        Database::global().unsigned_transactions()._get_tx_throw(Arc::new(signed.tx_id())).err(),
        Some(UnsignedTransactionsTableError::NoRecordFound),
        "a signature for the deleted draft reports the missing draft"
    );

    // a draft holds its change address until it is deleted, then the next draft reuses it
    let held = save_hardware_draft(&manager, &recipient).await;
    let held_change = change_script(&held, &recipient);

    let while_held = save_hardware_draft(&manager, &recipient).await;
    assert_ne!(
        change_script(&while_held, &recipient),
        held_change,
        "a saved draft keeps its change address from the next draft"
    );

    manager.delete_unsigned_transaction(Arc::new(while_held.psbt.tx_id())).expect("draft deletes");
    manager.delete_unsigned_transaction(Arc::new(held.psbt.tx_id())).expect("draft deletes");

    let next = save_hardware_draft(&manager, &recipient).await;
    assert_eq!(
        change_script(&next, &recipient),
        held_change,
        "deleting a draft releases the change address it reserved"
    );

    // after another relaunch only the draft that was never deleted is listed
    close_manager(manager).await;
    let manager = reopen_manager(&id).await;
    let listed: Vec<_> =
        manager.initial_state().unsigned_transactions.iter().map(|draft| draft.id()).collect();

    assert_eq!(listed, vec![next.psbt.tx_id()]);
}

#[tokio::test(flavor = "current_thread")]
async fn a_saved_draft_keeps_its_change_address_across_a_relaunch() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;

    // the wallet's node client builds a TLS config when the wallet opens
    let _ = rustls::crypto::ring::default_provider().install_default();
    let Fixture { manager, recipient, details: saved, _restore, .. } =
        hardware_wallet_with_draft().await;

    let saved_change = change_script(&saved, &recipient);
    let id = manager.id.clone();
    close_manager(manager).await;

    // the relaunched wallet must not hand the saved draft's change address to a new draft
    let manager = reopen_manager(&id).await;
    let after_relaunch = save_hardware_draft(&manager, &recipient).await;
    assert_ne!(
        change_script(&after_relaunch, &recipient),
        saved_change,
        "a saved draft keeps its change address after a relaunch"
    );

    let listed = manager.get_unsigned_transactions().expect("drafts list");
    assert_eq!(listed.len(), 2, "both drafts stay saved");

    // deleting the saved draft after a relaunch still frees its change address
    manager.delete_unsigned_transaction(Arc::new(saved.psbt.tx_id())).expect("draft deletes");
    manager
        .delete_unsigned_transaction(Arc::new(after_relaunch.psbt.tx_id()))
        .expect("draft deletes");

    let next = save_hardware_draft(&manager, &recipient).await;
    assert_eq!(
        change_script(&next, &recipient),
        saved_change,
        "deleting a draft after a relaunch releases the change address it reserved"
    );

    manager.delete_unsigned_transaction(Arc::new(next.psbt.tx_id())).expect("draft deletes");
    close_manager(manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn deleting_one_of_two_drafts_that_share_change_keeps_it_reserved() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;

    // the wallet's node client builds a TLS config when the wallet opens
    let _ = rustls::crypto::ring::default_provider().install_default();
    let Fixture { manager, recipient, details: first, _restore, .. } =
        hardware_wallet_with_draft().await;

    let shared_change = change_script(&first, &recipient);
    let id = manager.id.clone();
    close_manager(manager).await;

    // recreate what builds before this fix left behind: two saved drafts with one change
    // address, by hiding the first draft while the second is built after a relaunch
    let drafts = Database::global().unsigned_transactions();
    let first_record =
        drafts.get_tx(&first.psbt.tx_id()).expect("draft reads").expect("first draft is saved");
    drafts.delete_for_wallet(&id, &first.psbt.tx_id()).expect("first draft hides");

    let manager = reopen_manager(&id).await;
    let second = manager
        .confirm_txn(
            Amount::from_sat(SEND_SATS + 1_000),
            Arc::new(recipient.clone()),
            FeeRate::from_sat_per_vb(FEE_RATE_SAT_PER_VB),
        )
        .await
        .expect("second draft builds");

    manager.save_unsigned_transaction(Arc::new(second.clone())).expect("second draft saves");
    drafts.save_tx(first_record).expect("first draft returns");
    assert_eq!(change_script(&second, &recipient), shared_change, "the drafts share change");
    close_manager(manager).await;

    // deleting one of them must leave the shared change address reserved for the other
    let manager = reopen_manager(&id).await;
    manager.delete_unsigned_transaction(Arc::new(first.psbt.tx_id())).expect("draft deletes");

    let next = save_hardware_draft(&manager, &recipient).await;
    assert_ne!(
        change_script(&next, &recipient),
        shared_change,
        "the remaining draft keeps the change address it shares"
    );

    for draft in [&second, &next] {
        manager.delete_unsigned_transaction(Arc::new(draft.psbt.tx_id())).expect("draft deletes");
    }

    close_manager(manager).await;
}

#[tokio::test(flavor = "current_thread")]
async fn signed_psbts_that_match_no_saved_draft_are_rejected() {
    let _guard = crate::test_support::global_state_test_lock().lock().await;
    let fixture = hardware_wallet_with_draft().await;
    let drafts = Database::global().unsigned_transactions();

    // truncated BBQr: one frame short never yields a PSBT
    let signed = fixture.signer.sign(&fixture.details.psbt.0);
    let bbqr = signed_bbqr_frames(&signed);
    let scanner = QrScannerFFI::new();

    let ScanProgress::Bbqr { scanned, total } =
        assert_scan_stays_incomplete(&scanner, &bbqr[..bbqr.len() - 1])
    else {
        panic!("BBQr scan reports BBQr progress");
    };

    assert_eq!((scanned, total), (bbqr.len() as u32 - 1, bbqr.len() as u32));

    // another signer's PSBT, and a PSBT the same seed signed on mainnet, match no draft and
    // cannot be finalized by this wallet
    let foreign = [
        ("unrelated signer", UNRELATED_SIGNER_MNEMONIC, bitcoin::Network::Signet),
        ("mainnet signer", SIGNER_MNEMONIC, bitcoin::Network::Bitcoin),
    ];

    for (label, words, network) in foreign {
        let mut signer = TestSigner::new(words, network);
        let signed = signer.signed_spend_of_its_own_funds(&external_address(network));
        let (pure, _) = signed_ur_frames(&signed, 0);

        scanner.reset();
        let scanned = scanned_psbt(scan_frames(&scanner, &pure));

        assert_eq!(drafts.get_tx(&scanned.tx_id()).expect("lookup reads"), None, "{label}");
        assert_eq!(
            drafts._get_tx_throw(Arc::new(scanned.tx_id())).err(),
            Some(UnsignedTransactionsTableError::NoRecordFound),
            "{label}: file, paste and NFC imports report the missing draft"
        );

        let finalized = fixture
            .manager
            .finalize_psbt(Arc::new(fixture.details.clone()), Arc::new(scanned))
            .await;
        assert_eq!(
            finalized.err(),
            Some(WalletManagerError::PaymentNotApproved(
                PaymentApprovalFailure::TransactionChanged
            )),
            "{label}: this wallet must not finalize a PSBT it did not draft"
        );
    }

    let draft_id = fixture.details.psbt.tx_id();

    // a correctly signed PSBT for a draft the user deleted
    fixture.manager.delete_unsigned_transaction(Arc::new(draft_id)).expect("draft deletes");
    assert!(fixture.manager.get_unsigned_transactions().expect("drafts list").is_empty());

    // a failed draft delete names the delete and keeps the database cause
    let deleted_again = fixture.manager.delete_unsigned_transaction(Arc::new(draft_id));
    assert!(
        matches!(
            deleted_again,
            Err(WalletManagerError::DeleteUnsignedTransactionError(ref error))
                if error.to_string().contains("no record found")
        ),
        "deleting a missing draft reports the delete: {deleted_again:?}"
    );

    scanner.reset();
    let scanned = scanned_psbt(scan_frames(&scanner, &bbqr));
    assert_eq!(scanned.tx_id(), draft_id, "the scan itself still succeeds");

    assert_eq!(drafts.get_tx(&draft_id).expect("lookup reads"), None);
    assert_eq!(
        drafts._get_tx_throw(Arc::new(draft_id)).err(),
        Some(UnsignedTransactionsTableError::NoRecordFound),
        "importing a signature for a deleted draft reports the missing draft"
    );
}
