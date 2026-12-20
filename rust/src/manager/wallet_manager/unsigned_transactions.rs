use std::sync::Arc;

use crate::{
    database::unsigned_transactions::DraftId, wallet_lifecycle::WalletLifecycleCoordinator,
};
use act_zero::{call, send};
use tracing::{debug, error, warn};

use crate::{
    database::{
        Database, error::DatabaseError, unsigned_transactions::UnsignedTransactionsTableError,
    },
    transaction::{
        TxId, fee_bump::FeeBumpConfirmContext, unsigned_transaction::UnsignedTransaction,
    },
};
use cove_types::confirm::ConfirmDetails;

use super::{Error, Message, RustWalletManager, unsigned_transactions_for_wallet};

pub(crate) use crate::database::unsigned_transactions::DraftSave;

impl RustWalletManager {
    /// Saves a draft for a hardware wallet to sign, telling a send whether the draft is its own
    pub(crate) fn save_draft(&self, details: Arc<ConfirmDetails>) -> Result<DraftSave, Error> {
        self.save_unsigned_transaction_internal(details, None)
    }

    pub(crate) fn save_unsigned_transaction_internal(
        &self,
        details: Arc<ConfirmDetails>,
        fee_bump: Option<FeeBumpConfirmContext>,
    ) -> Result<DraftSave, Error> {
        // deletion waits for this operation even when an actor already owns the open store
        let _operation = WalletLifecycleCoordinator::global()
            .begin_persistence_operation(self.id.clone())
            .map_err(|error| Error::SaveUnsignedTransactionError(error.into()))?;
        self.ensure_active()?;
        if self.unsigned_transactions.is_in_memory() {
            return Ok(DraftSave::New(DraftId::new()));
        }

        let wallet_id = self.id.clone();
        let tx_id = details.psbt.tx_id();
        let db = Database::global();

        let confirm_details = Arc::unwrap_or_clone(details);

        let db = db.unsigned_transactions();

        let saved = db
            .save_tx(
                UnsignedTransaction {
                    wallet_id,
                    tx_id,
                    confirm_details,
                    created_at: jiff::Timestamp::now().as_second() as u64,
                    fee_bump,
                }
                .into(),
            )
            .map_err(|error| {
                error!("failed to save unsigned transaction: {error}");
                Error::SaveUnsignedTransactionError(error.into())
            })?;

        if matches!(saved, DraftSave::New(_)) {
            self.reconciler.send(Message::UnsignedTransactionsChanged);
        }

        Ok(saved)
    }

    /// Reopens a saved send only while its inputs remain available
    pub(crate) async fn reopen_draft(&self, tx_id: TxId) -> Result<Option<ConfirmDetails>, Error> {
        self.ensure_ledger_ready_for_spend()?;
        call!(self.actor.reopen_draft(tx_id)).await.map_err(|_| Error::ManagerClosed)?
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
    pub(crate) fn delete_replaced_unsigned_transaction(
        &self,
        tx_id: TxId,
        draft_id: DraftId,
    ) -> Result<(), Error> {
        if self.unsigned_transactions.is_in_memory() {
            return Ok(());
        }

        let removed = Database::global()
            .unsigned_transactions()
            .delete_draft(&self.id, &tx_id, Some(draft_id))
            .map_err(Error::DeleteUnsignedTransactionError)?;

        if let Some(txn) = removed {
            send!(self.actor.cancel_txn(txn.confirm_details.psbt.0.unsigned_tx));
            self.reconciler.send(Message::UnsignedTransactionsChanged);
        }

        Ok(())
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

        let txn = db.unsigned_transactions().delete_for_wallet(&self.id, tx_id.as_ref()).map_err(
            |error| {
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
            },
        )?;

        send!(self.actor.cancel_txn(txn.confirm_details.psbt.0.unsigned_tx));

        self.reconciler.send(Message::UnsignedTransactionsChanged);

        Ok(())
    }
}
