//! Proofs over transactions with up to two inputs and outputs, or three outputs for a review

use bitcoin::{
    OutPoint, ScriptBuf, Sequence, TxIn, Txid, Witness, absolute::LockTime, hashes::Hash as _,
    transaction::Version,
};

use super::*;

/// A list of up to two items, built without a loop because growing a list is costly to check
fn up_to_two<T>(mut item: impl FnMut() -> T) -> Vec<T> {
    match kani::any_where(|len: &u8| *len <= 2) {
        0 => vec![],
        1 => vec![item()],
        _ => vec![item(), item()],
    }
}

fn up_to_three<T>(mut item: impl FnMut() -> T) -> Vec<T> {
    if kani::any() { vec![item(), item(), item()] } else { up_to_two(item) }
}

fn any_script() -> ScriptBuf {
    ScriptBuf::from_bytes(up_to_two(kani::any::<u8>))
}

fn any_output() -> TxOut {
    TxOut { value: Amount::from_sat(kani::any()), script_pubkey: any_script() }
}

fn any_witness() -> Witness {
    if kani::any() { Witness::from_slice(&[[kani::any::<u8>()]]) } else { Witness::new() }
}

fn any_input() -> TxIn {
    TxIn {
        previous_output: OutPoint { txid: Txid::from_byte_array(kani::any()), vout: kani::any() },
        script_sig: any_script(),
        sequence: Sequence(kani::any()),
        witness: any_witness(),
    }
}

fn any_transaction() -> Transaction {
    Transaction {
        version: Version(kani::any()),
        lock_time: LockTime::from_consensus(kani::any()),
        input: up_to_two(any_input),
        output: up_to_two(any_output),
    }
}

/// Two arbitrary transactions are accepted exactly when each committed field is equal, whatever
/// their script signatures and witnesses hold
#[kani::proof]
#[kani::unwind(4)]
fn signing_only_is_exact() {
    let approved = any_transaction();
    let signed = any_transaction();

    let mut same_inputs = approved.input.len() == signed.input.len();
    if same_inputs {
        for index in 0..approved.input.len() {
            let (a, s) = (&approved.input[index], &signed.input[index]);
            same_inputs &=
                a.previous_output.txid.to_byte_array() == s.previous_output.txid.to_byte_array();
            same_inputs &= a.previous_output.vout == s.previous_output.vout;
            same_inputs &= a.sequence.0 == s.sequence.0;
        }
    }

    let mut same_outputs = approved.output.len() == signed.output.len();
    if same_outputs {
        for index in 0..approved.output.len() {
            let (a, s) = (&approved.output[index], &signed.output[index]);
            same_outputs &= a.value.to_sat() == s.value.to_sat();
            same_outputs &= a.script_pubkey.as_bytes() == s.script_pubkey.as_bytes();
        }
    }

    let same_version = approved.version.0 == signed.version.0;
    let same_lock = approved.lock_time.to_consensus_u32() == signed.lock_time.to_consensus_u32();
    let result = check_signing_only(&approved, &signed);

    assert!(
        result.is_ok() == (same_version && same_lock && same_inputs && same_outputs),
        "a signed transaction is accepted exactly when its payment is unchanged"
    );

    kani::cover!(result.is_ok() && approved.input.len() == 2 && approved.output.len() == 2);
    kani::cover!(
        result.is_ok()
            && approved.input.iter().any(|input| input.script_sig.is_empty())
            && signed.input.iter().any(|input| !input.script_sig.is_empty())
    );
    kani::cover!(
        result.is_ok()
            && approved.input.iter().all(|input| input.witness.is_empty())
            && signed.input.iter().any(|input| !input.witness.is_empty())
    );
    kani::cover!(result == Err(PaymentChange::Version));
    kani::cover!(result == Err(PaymentChange::LockTime));
    kani::cover!(result == Err(PaymentChange::Inputs));
    kani::cover!(result == Err(PaymentChange::Outputs));

    // freeing the transactions is not part of the rule, and its loops slow the proof
    std::mem::forget((approved, signed));
}

/// A review passes exactly when one output pays the recipient, the rest belong to the wallet and
/// the totals agree in 128 bits
#[kani::proof]
#[kani::unwind(4)]
fn review_is_exact() {
    let inputs = up_to_two(kani::any::<u64>);
    let outputs = up_to_three(|| TxOut {
        value: Amount::from_sat(kani::any()),
        script_pubkey: ScriptBuf::from_bytes(vec![kani::any()]),
    });

    let recipient = ScriptBuf::from_bytes(vec![kani::any()]);
    let [amount, fee, total] = kani::any::<[u64; 3]>();
    let reviewed = ReviewedPayment {
        recipient: &recipient,
        amount: Amount::from_sat(amount),
        fee: Amount::from_sat(fee),
        total: Amount::from_sat(total),
    };

    // one bit of an arbitrary script gives every possible split of ownership between scripts
    let owned = |script: &Script| script.as_bytes()[0] & 1 == 1;
    let result = reviewed.check(inputs.iter().copied().map(Amount::from_sat), &outputs, owned);

    let mut spent = 0u128;
    for value in &inputs {
        spent += u128::from(*value);
    }

    let mut paid = 0u128;
    let mut foreign = 0;
    let mut pays_recipient = false;
    for output in &outputs {
        let matches = output.value.to_sat() == amount
            && output.script_pubkey.as_bytes() == recipient.as_bytes();
        paid += u128::from(output.value.to_sat());
        pays_recipient |= matches;
        foreign += usize::from(!owned(&output.script_pubkey));
    }

    // the recipient is the only script that may be outside the wallet, and it is paid once
    let allowed_foreign = usize::from(!owned(&recipient));
    let fits = spent <= u128::from(u64::MAX);
    let expected = pays_recipient
        && foreign == allowed_foreign
        && fits
        && spent == paid + u128::from(fee)
        && u128::from(total) == u128::from(amount) + u128::from(fee);

    assert!(
        result.is_ok() == expected,
        "a review passes exactly when the transaction makes the payment shown"
    );

    kani::cover!(result.is_ok() && !owned(&recipient) && outputs.len() == 2);
    kani::cover!(result.is_ok() && owned(&recipient) && outputs.len() == 3);
    kani::cover!(result.is_ok() && fee > 0 && inputs.len() == 2);
    kani::cover!(result == Err(ReviewMismatch::Recipient));
    kani::cover!(result == Err(ReviewMismatch::Change));
    kani::cover!(result == Err(ReviewMismatch::Fee));
    kani::cover!(result == Err(ReviewMismatch::Fee) && !fits);
    kani::cover!(result == Err(ReviewMismatch::Total));
}
