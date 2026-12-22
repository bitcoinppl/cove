//! What a user approved on the confirmation screen, and the signed transaction that makes it
//!
//! [`ApprovedPayment`] and [`SignedPayment`] have no public constructors. An ordinary payment can
//! reach the node only after its confirmation matched its PSBT, and its signed transaction
//! matched the approved one with valid signatures over the whole payment
//!
//! A Payjoin proposal is a different transaction that the receiver built, so it never becomes a
//! [`SignedPayment`]. The payjoin crate checks it against the signed original

use bdk_wallet::{
    bitcoin::{
        Psbt, Transaction, TxIn, TxOut,
        sighash::{EcdsaSighashType, Prevouts, TapSighashType},
    },
    miniscript::interpreter::{Interpreter, KeySigPair, SatisfiedConstraint},
};
use cove_approval::{PaymentChange, ReviewMismatch, ReviewedPayment, check_signing_only};
use cove_types::confirm::ConfirmDetails;
use tracing::warn;

use super::{Wallet, finalize::PsbtFinalizeFailure};

/// Why a payment is not the one the user approved
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error, uniffi::Enum)]
pub enum PaymentApprovalFailure {
    #[error("This payment doesn't match the amounts and address you reviewed. Create it again")]
    ReviewMismatch,

    #[error(
        "The signed transaction isn't the payment you reviewed. Export the payment to your signer again"
    )]
    TransactionChanged,
}

impl From<ReviewMismatch> for PaymentApprovalFailure {
    fn from(mismatch: ReviewMismatch) -> Self {
        warn!(?mismatch, "payment does not match its confirmation");
        Self::ReviewMismatch
    }
}

impl From<PaymentChange> for PaymentApprovalFailure {
    fn from(change: PaymentChange) -> Self {
        warn!(?change, "signed transaction differs from the approved payment");
        Self::TransactionChanged
    }
}

/// Why a transaction returned by a signer cannot be sent as the approved payment
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum SignedPaymentError {
    #[error(transparent)]
    Approval(#[from] PaymentApprovalFailure),

    #[error(transparent)]
    Finalize(#[from] PsbtFinalizeFailure),
}

/// An unsigned payment whose PSBT does what its confirmation showed
#[derive(Debug, Clone)]
pub(crate) struct ApprovedPayment {
    psbt: Psbt,

    /// The output each input spends, in input order
    prevouts: Vec<TxOut>,
}

/// A fully signed transaction that makes an [`ApprovedPayment`]
#[derive(Debug, Clone)]
pub(crate) struct SignedPayment(Transaction);

impl ApprovedPayment {
    pub(crate) fn psbt(&self) -> &Psbt {
        &self.psbt
    }

    /// Accept what Cove's own signer returned for this payment
    ///
    /// The caller has finalized every input, so only the payment itself is compared
    pub(crate) fn signed_by_wallet(
        &self,
        signed: Transaction,
    ) -> Result<SignedPayment, PaymentApprovalFailure> {
        check_signing_only(&self.psbt.unsigned_tx, &signed)?;
        Ok(SignedPayment(signed))
    }
}

impl SignedPayment {
    pub(crate) fn transaction(&self) -> &Transaction {
        &self.0
    }

    pub(crate) fn into_transaction(self) -> Transaction {
        self.0
    }
}

impl Wallet {
    /// Check that the PSBT behind a confirmation makes the payment the user saw
    ///
    /// Every output other than the recipient's must belong to this wallet
    pub(crate) fn approve_payment(
        &self,
        details: &ConfirmDetails,
    ) -> Result<ApprovedPayment, PaymentApprovalFailure> {
        let psbt = details.psbt.0.clone();

        // this also bounds the output indexes that the lookup below uses
        if !self.input_utxos_are_consistent(&psbt) {
            warn!("payment carries previous outputs that its inputs do not spend");
            return Err(PaymentApprovalFailure::ReviewMismatch);
        }

        let prevouts = psbt
            .iter_funding_utxos()
            .map(Result::<&TxOut, _>::cloned)
            .collect::<Result<Vec<_>, _>>();

        let prevouts = prevouts.map_err(|_| {
            warn!("payment is missing the previous output of an input");
            PaymentApprovalFailure::ReviewMismatch
        })?;

        let recipient = details.sending_to.script_pubkey();
        let reviewed = ReviewedPayment {
            recipient: &recipient,
            amount: details.sending_amount.into(),
            fee: details.fee_total.into(),
            total: details.spending_amount.into(),
        };

        reviewed.check(
            prevouts.iter().map(|prevout| prevout.value),
            &psbt.unsigned_tx.output,
            |script| self.bdk.is_mine(script.to_owned()),
        )?;

        Ok(ApprovedPayment { psbt, prevouts })
    }

    /// Finalize the PSBT a signer returned for `approved`
    pub(crate) fn finalize_signed_payment(
        &self,
        approved: &ApprovedPayment,
        signed: Psbt,
    ) -> Result<SignedPayment, SignedPaymentError> {
        // compare first, so a PSBT for another payment is never described as badly signed
        check_signing_only(&approved.psbt.unsigned_tx, &signed.unsigned_tx)
            .map_err(PaymentApprovalFailure::from)?;

        let transaction = self.finalize_signed_psbt(signed)?;
        self.verify_signed_payment(approved, transaction)
    }

    /// Accept a finalized transaction only if it makes the approved payment and every signature
    /// is valid and covers all of it
    pub(crate) fn verify_signed_payment(
        &self,
        approved: &ApprovedPayment,
        transaction: Transaction,
    ) -> Result<SignedPayment, SignedPaymentError> {
        check_signing_only(&approved.psbt.unsigned_tx, &transaction)
            .map_err(PaymentApprovalFailure::from)?;

        self.verify_signatures(&transaction, &approved.prevouts)?;
        Ok(SignedPayment(transaction))
    }

    fn verify_signatures(
        &self,
        transaction: &Transaction,
        prevouts: &[TxOut],
    ) -> Result<(), PsbtFinalizeFailure> {
        let is_unsigned = |input: &TxIn| input.script_sig.is_empty() && input.witness.is_empty();

        if transaction.input.iter().any(is_unsigned) {
            return Err(PsbtFinalizeFailure::MissingSignatures);
        }

        let all_prevouts = Prevouts::All(prevouts);
        for (index, (input, prevout)) in transaction.input.iter().zip(prevouts).enumerate() {
            let interpreter = Interpreter::from_txdata(
                &prevout.script_pubkey,
                &input.script_sig,
                &input.witness,
                input.sequence,
                transaction.lock_time,
            )
            .map_err(|error| invalid_signature(index, &error))?;

            let constraints =
                interpreter.iter(self.bdk.secp_ctx(), transaction, index, &all_prevouts);

            for constraint in constraints {
                let constraint = constraint.map_err(|error| invalid_signature(index, &error))?;
                if !covers_whole_payment(&constraint) {
                    warn!(index, "signature leaves part of the payment open to change");
                    return Err(PsbtFinalizeFailure::IncompleteSignatures);
                }
            }
        }

        Ok(())
    }
}

fn invalid_signature(index: usize, error: &impl std::fmt::Display) -> PsbtFinalizeFailure {
    warn!(index, %error, "signed transaction failed signature verification");
    PsbtFinalizeFailure::InvalidSignatures
}

/// Other signature types would let someone replace inputs or outputs after the user approved them
fn covers_whole_payment(constraint: &SatisfiedConstraint) -> bool {
    let (SatisfiedConstraint::PublicKey { key_sig }
    | SatisfiedConstraint::PublicKeyHash { key_sig, .. }) = constraint
    else {
        return true;
    };

    match key_sig {
        KeySigPair::Ecdsa(_, signature) => signature.sighash_type == EcdsaSighashType::All,
        KeySigPair::Schnorr(_, signature) => {
            matches!(signature.sighash_type, TapSighashType::Default | TapSighashType::All)
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::{ApprovedPayment, Psbt, SignedPayment, Transaction};

    impl ApprovedPayment {
        /// Skips the review for actor tests that are about what happens after it
        pub(crate) fn trusted(psbt: Psbt) -> Self {
            Self { psbt, prevouts: Vec::new() }
        }
    }

    impl SignedPayment {
        /// Skips verification for actor tests that are about what happens after it
        pub(crate) fn trusted(transaction: Transaction) -> Self {
            Self(transaction)
        }
    }
}
