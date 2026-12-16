use std::sync::Arc;

use act_zero::call;
use tracing::debug;

use crate::{
    manager::wallet_manager::actor::fee_bump::{
        FeeBumpTarget, FeePricing, PackageQuote, PaymentBasis, QuoteUse,
    },
    transaction::{Amount, FeeRate, fee_bump::FeeBumpError},
    wallet::Address,
};
use cove_types::confirm::ConfirmDetails;

use super::{Error, RustWalletManager};

impl RustWalletManager {
    pub async fn confirm_txn(
        &self,
        amount: Amount,
        address: Arc<Address>,
        fee_rate: FeeRate,
    ) -> Result<ConfirmDetails, Error> {
        let actor = self.actor.clone();

        let amount = amount.into();
        let address = Arc::unwrap_or_clone(address);
        let fee_rate = fee_rate.into();

        let psbt = call!(actor.build_tx(amount, address, fee_rate))
            .await
            .map_err(|_| Error::ActorNotFound)??;
        let details = call!(self.actor.get_confirm_details(psbt, fee_rate))
            .await
            .map_err(|_| Error::ActorNotFound)??;

        Ok(details)
    }

    pub async fn confirm_manual_txn(
        &self,
        outpoints: Vec<bitcoin::OutPoint>,
        amount: Amount,
        address: Arc<Address>,
        fee_rate: FeeRate,
    ) -> Result<ConfirmDetails, Error> {
        debug!("confirm_manual_txn amount: {amount:?}  fee_rate: {:?}", fee_rate.sat_per_vb());
        let actor = self.actor.clone();

        let amount = amount.into();
        let fee_rate = fee_rate.into();
        let address = Arc::unwrap_or_clone(address);

        let psbt = call!(actor.build_manual_tx(outpoints, amount, address, fee_rate))
            .await
            .map_err(|_| Error::ActorNotFound)??;

        let details = call!(self.actor.get_confirm_details(psbt, fee_rate))
            .await
            .map_err(|_| Error::ActorNotFound)??;
        Ok(details)
    }

    async fn speed_up_quote(
        &self,
        txid: bitcoin::Txid,
        purpose: QuoteUse,
    ) -> Result<PackageQuote, FeeBumpError> {
        let lookup = call!(self.actor.prepare_speed_up(txid, purpose))
            .await
            .map_err(|_| Error::ActorNotFound)??;
        lookup.resolve().await
    }

    /// Whether the pending transaction `txid` can be fee bumped, and its lowest replacement rate
    pub async fn fee_bump_target(
        &self,
        txid: bitcoin::Txid,
    ) -> Result<FeeBumpTarget, FeeBumpError> {
        self.ensure_ledger_ready_for_spend()?;
        let quote = self.speed_up_quote(txid, QuoteUse::Fresh).await?;
        call!(self.actor.fee_bump_target(quote)).await.map_err(|_| Error::ActorNotFound)?
    }

    /// What the replacement for `txid` would pay in total at `fee_rate`, without reserving
    /// its change address
    pub(crate) async fn fee_bump_pricing(
        &self,
        txid: bitcoin::Txid,
        fee_rate: FeeRate,
    ) -> Result<FeePricing, FeeBumpError> {
        self.ensure_ledger_ready_for_spend()?;
        let quote = self.speed_up_quote(txid, QuoteUse::Preview).await?;
        call!(self.actor.build_ephemeral_fee_bump(quote, fee_rate.into()))
            .await
            .map_err(|_| Error::ActorNotFound)?
    }

    /// Build the replacement for `txid` at `fee_rate`, ready to sign like any other send
    pub(crate) async fn confirm_fee_bump_with_basis(
        &self,
        txid: bitcoin::Txid,
        fee_rate: FeeRate,
    ) -> Result<(ConfirmDetails, PaymentBasis), FeeBumpError> {
        debug!("confirm_fee_bump_txn {txid} fee_rate: {:?}", fee_rate.sat_per_vb());
        self.ensure_ledger_ready_for_spend()?;
        let fee_rate = fee_rate.into();

        let quote = self.speed_up_quote(txid, QuoteUse::Fresh).await?;
        let (psbt, basis) = call!(self.actor.build_fee_bump(quote, fee_rate))
            .await
            .map_err(|_| Error::ActorNotFound)??;

        let details = call!(self.actor.get_confirm_details(psbt, fee_rate))
            .await
            .map_err(|_| Error::ActorNotFound)??;

        Ok((details, basis))
    }
}
