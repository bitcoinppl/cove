//! Rules that tie a signed transaction to the payment a user reviewed
//!
//! Cove calls these functions before it signs, finalizes or broadcasts an ordinary payment.
//! Kani checks them on the same `bitcoin` types that Cove uses
#![deny(missing_docs)]

use bitcoin::{Amount, Script, Transaction, TxOut};

#[cfg(kani)]
mod proofs;

/// A part of the approved transaction that a signer must return unchanged
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaymentChange {
    /// The transaction version
    Version,
    /// The earliest block or time the transaction can confirm
    LockTime,
    /// The coins spent, their order or their sequence numbers
    Inputs,
    /// The scripts paid, their amounts or their order
    Outputs,
}

/// Check that `signed` differs from `approved` only in its script signatures and witnesses
///
/// This compares every field that the unsigned transaction ID commits to, so equal payments also
/// have equal unsigned IDs
///
/// # Errors
/// Returns the first part that changed
pub fn check_signing_only(
    approved: &Transaction,
    signed: &Transaction,
) -> Result<(), PaymentChange> {
    if approved.version != signed.version {
        return Err(PaymentChange::Version);
    }

    if approved.lock_time != signed.lock_time {
        return Err(PaymentChange::LockTime);
    }

    let same_inputs = approved.input.len() == signed.input.len()
        && approved.input.iter().zip(&signed.input).all(|(approved, signed)| {
            approved.previous_output == signed.previous_output
                && approved.sequence == signed.sequence
        });

    if !same_inputs {
        return Err(PaymentChange::Inputs);
    }

    if approved.output != signed.output {
        return Err(PaymentChange::Outputs);
    }

    Ok(())
}

/// The payment shown on the confirmation screen
#[derive(Debug, Clone, Copy)]
pub struct ReviewedPayment<'a> {
    /// Script of the address shown as the recipient
    pub recipient: &'a Script,
    /// Amount shown as going to the recipient
    pub amount: Amount,
    /// Network fee shown
    pub fee: Amount,
    /// Amount and fee together
    pub total: Amount,
}

/// Why a transaction does not make the payment that was shown
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewMismatch {
    /// No output pays the recipient exactly the amount shown
    Recipient,
    /// Another output pays a script outside the wallet
    Change,
    /// The inputs less the outputs are not the fee shown
    Fee,
    /// The amount and fee do not add up to the total shown
    Total,
}

impl ReviewedPayment<'_> {
    /// Check that a transaction pays the recipient the amount shown, returns every other output
    /// to the wallet and leaves exactly the fee shown
    ///
    /// `input_values` holds the value of each coin spent
    ///
    /// # Errors
    /// Returns the first shown value that the transaction does not match
    pub fn check(
        &self,
        input_values: impl IntoIterator<Item = Amount>,
        outputs: &[TxOut],
        is_owned: impl Fn(&Script) -> bool,
    ) -> Result<(), ReviewMismatch> {
        let recipient = outputs
            .iter()
            .position(|output| {
                output.value == self.amount && output.script_pubkey.as_script() == self.recipient
            })
            .ok_or(ReviewMismatch::Recipient)?;

        let returns_the_rest = outputs
            .iter()
            .enumerate()
            .all(|(index, output)| index == recipient || is_owned(&output.script_pubkey));

        if !returns_the_rest {
            return Err(ReviewMismatch::Change);
        }

        let spent = checked_total(input_values);
        let paid = checked_total(outputs.iter().map(|output| output.value));
        let fee = spent.zip(paid).and_then(|(spent, paid)| spent.checked_sub(paid));
        if fee != Some(self.fee) {
            return Err(ReviewMismatch::Fee);
        }

        if self.amount.checked_add(self.fee) != Some(self.total) {
            return Err(ReviewMismatch::Total);
        }

        Ok(())
    }
}

fn checked_total(values: impl IntoIterator<Item = Amount>) -> Option<Amount> {
    values.into_iter().try_fold(Amount::ZERO, Amount::checked_add)
}
