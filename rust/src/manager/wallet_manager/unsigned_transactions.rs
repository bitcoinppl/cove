use std::sync::Arc;

use act_zero::send;
use tracing::{debug, error, info, warn};

use crate::{
    database::{
        Database, error::DatabaseError, unsigned_transactions::UnsignedTransactionsTableError,
    },
    transaction::{TxId, unsigned_transaction::UnsignedTransaction},
};
use cove_types::confirm::ConfirmDetails;

use super::{Error, Message, RustWalletManager, unsigned_transactions_for_wallet};

/// What saving a draft did
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DraftSave {
    /// Stored the transaction as a new draft, or nothing for a wallet that keeps no drafts
    New,

    /// Found the same transaction already saved, such as by an earlier send of the same coins
    Existing,
}

impl RustWalletManager {
    /// Saves a draft for a hardware wallet to sign, telling a send whether the draft is its own
    pub(crate) fn save_draft(&self, details: Arc<ConfirmDetails>) -> Result<DraftSave, Error> {
        self.ensure_active()?;
        self.save_unsigned_transaction_internal(details)
    }

    pub(crate) fn save_unsigned_transaction_internal(
        &self,
        details: Arc<ConfirmDetails>,
    ) -> Result<DraftSave, Error> {
        if self.unsigned_transactions.is_in_memory() {
            return Ok(DraftSave::New);
        }

        let wallet_id = self.id.clone();
        let tx_id = details.psbt.tx_id();
        let db = Database::global();

        let confirm_details = Arc::unwrap_or_clone(details);

        let db = db.unsigned_transactions();

        let existing = db.get_tx(&tx_id).map_err(|error| {
            error!("failed to check for an existing unsigned transaction: {error}");
            Error::SaveUnsignedTransactionError(error)
        })?;

        if existing.is_some() {
            warn!("tx {} already exists", tx_id.0.to_raw_hash().to_string());
            return Ok(DraftSave::Existing);
        }

        // save the tx to the database
        db.save_tx(
            tx_id,
            UnsignedTransaction {
                wallet_id,
                tx_id,
                confirm_details,
                created_at: jiff::Timestamp::now().as_second() as u64,
            }
            .into(),
        )
        .map_err(|error| {
            error!("failed to save unsigned transaction: {error}");
            Error::SaveUnsignedTransactionError(error)
        })?;

        self.reconciler.send(Message::UnsignedTransactionsChanged);

        Ok(DraftSave::New)
    }

    /// Whether a draft is still saved, as it isn't once deleted or settled by a confirmation
    ///
    /// A draft that can't be read counts as gone, so the send builds a new one rather than
    /// reopening a draft that may not exist
    pub(crate) fn unsigned_transaction_is_saved(&self, tx_id: &TxId) -> bool {
        if self.unsigned_transactions.is_in_memory() {
            return false;
        }

        match Database::global().unsigned_transactions().get_tx(tx_id) {
            Ok(saved) => saved.is_some(),
            Err(error) => {
                warn!("unable to check for a saved draft {tx_id}: {error}");
                false
            }
        }
    }

    pub(crate) fn get_unsigned_transactions_internal(
        &self,
    ) -> Result<Vec<Arc<UnsignedTransaction>>, Error> {
        if self.unsigned_transactions.is_in_memory() {
            return Ok(Vec::new());
        }

        unsigned_transactions_for_wallet(&self.id)
    }

    /// Delete a draft that a newer build of the same send replaced, unless it is already gone,
    /// such as after the user deleted it from the hardware screen before building again
    pub(crate) fn delete_replaced_unsigned_transaction(&self, tx_id: TxId) -> Result<(), Error> {
        if self.unsigned_transactions.is_in_memory() {
            return Ok(());
        }

        let saved = Database::global()
            .unsigned_transactions()
            .get_tx(&tx_id)
            .map_err(Error::DeleteUnsignedTransactionError)?;

        if saved.is_none() {
            return Ok(());
        }

        info!("deleting a draft its send replaced: {tx_id}");
        self.delete_unsigned_transaction_internal(Arc::new(tx_id))
    }

    pub(crate) fn delete_unsigned_transaction_internal(
        &self,
        tx_id: Arc<TxId>,
    ) -> Result<(), Error> {
        if self.unsigned_transactions.is_in_memory() {
            return Ok(());
        }

        debug!("deleting unsigned transaction: {tx_id:?}");
        let db = Database::global();

        let txn = db.unsigned_transactions().delete_tx(tx_id.as_ref()).map_err(|error| {
            // a draft already deleted by another screen is a user race, not a storage fault
            match &error {
                DatabaseError::UnsignedTransactions(
                    UnsignedTransactionsTableError::NoRecordFound,
                ) => {
                    warn!("unsigned transaction to delete was already gone");
                }
                _ => error!("failed to delete unsigned transaction: {error}"),
            }

            Error::DeleteUnsignedTransactionError(error)
        })?;

        send!(self.actor.cancel_txn(txn.confirm_details.psbt.0.unsigned_tx));

        self.reconciler.send(Message::UnsignedTransactionsChanged);

        Ok(())
    }
}
