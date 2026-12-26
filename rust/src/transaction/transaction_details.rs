use std::{num::NonZeroU32, sync::Arc};

use bdk_wallet::Wallet as BdkWallet;
use bdk_wallet::bitcoin::Transaction as BdkTransaction;
use bdk_wallet::chain::{
    ChainPosition as BdkChainPosition, ConfirmationBlockTime,
    tx_graph::{CalculateFeeError, CanonicalTx},
};
use bip329::{Label, Labels, TransactionRecord};
use bitcoin::params::Params;
use cove_types::Network;
use jiff::Timestamp;

use crate::{
    database::{Database, wallet_data::label::accounting::WalletFee},
    fee_client::FEE_CLIENT,
    fiat::{FiatCurrency, client::FIAT_CLIENT, historical::HistoricalPrice},
    historical_price_service::HistoricalPriceService,
    transaction::{
        TransactionDirection, Unit,
        fee_bump::{self, PreviousFee},
        pending_send::PendingSendStatus,
    },
};
use cove_tokio::task;

use crate::wallet::{Address, address, amount_display, metadata::WalletMetadata};
use cove_util::{format::NumberFormatter as _, result_ext::ResultExt as _};
use tap::TapFallible;

use super::{Amount, FeeRate, SentAndReceived, TxId};

#[derive(Debug, PartialEq, Eq, thiserror::Error, uniffi::Error)]
#[uniffi::export(Display)]
pub enum TransactionDetailError {
    #[error("Unable to determine fee: {0}")]
    Fee(String),

    #[error("Unable to determine fee rate: {0}")]
    FeeRate(String),

    #[error("Unable to determine address: {0}")]
    Address(#[from] address::AddressError),

    #[error("Unable to get fiat amount: {0}")]
    FiatAmount(String),

    #[error("Unable to get change address: {0}")]
    ChangeAddress(String),

    #[error("Unsupported network: {0}")]
    UnsupportedNetwork(String),

    #[error("Transaction not found")]
    NotFound,
}

type Error = TransactionDetailError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum RecipientAmount {
    DebitLessFee,
    Requested(Amount),
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Object)]
pub struct TransactionDetails {
    pub tx_id: TxId,
    pub address: Option<Address>,
    pub sent_and_received: SentAndReceived,
    pub fee: Option<Amount>,
    recipient: RecipientAmount,
    pub fee_rate: Option<FeeRate>,
    pub pending_or_confirmed: PendingOrConfirmed,
    pub labels: Labels,
    pub input_indexes: Vec<u32>,
    pub output_indexes: Vec<u32>,
    pub network: Network,
    // for outgoing transactions we might have a change address
    pub change_address: Option<Address>,
    /// Whether the transaction signals opt-in RBF (BIP 125).
    ///
    /// `true` when at least one input has `nSequence < 0xFFFFFFFE`,
    /// meaning the transaction can be replaced while unconfirmed.
    pub is_rbf_signaling: bool,

    /// The fees earlier versions of this payment paid before fee bumps replaced them, oldest
    /// first, see [`fee_bump::fee_history`]
    pub fee_history: Vec<PreviousFee>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum PendingOrConfirmed {
    Pending(PendingDetails),
    Confirmed(ConfirmedDetails),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum TransactionConfirmationPresentation {
    Pending,
    Confirmed(NonZeroU32),
}

/// Transaction details and their current confirmation presentation
#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Object)]
pub struct TransactionDetailsPresentation {
    details: Arc<TransactionDetails>,
    confirmation: TransactionConfirmationPresentation,
    pending_send: Option<PendingSendStatus>,
}

impl TransactionDetailsPresentation {
    pub(crate) fn new(
        details: TransactionDetails,
        current_height: u32,
        pending_send: Option<PendingSendStatus>,
    ) -> Self {
        Self::from_arc(Arc::new(details), current_height, pending_send)
    }

    fn from_arc(
        details: Arc<TransactionDetails>,
        current_height: u32,
        pending_send: Option<PendingSendStatus>,
    ) -> Self {
        let confirmation = match details.block_number() {
            Some(block_height) => TransactionConfirmationPresentation::Confirmed(
                confirmed_transaction_confirmation_count(block_height, current_height),
            ),
            None => TransactionConfirmationPresentation::Pending,
        };

        Self { details, confirmation, pending_send }
    }

    pub(crate) fn with_current_height(&self, current_height: u32) -> Self {
        Self::from_arc(self.details.clone(), current_height, self.pending_send.clone())
    }
}

pub(crate) fn confirmed_transaction_confirmation_count(
    block_height: u32,
    current_height: u32,
) -> NonZeroU32 {
    let confirmations = current_height.saturating_sub(block_height).saturating_add(1);
    NonZeroU32::new(confirmations).expect("saturating confirmation count is always non-zero")
}

#[uniffi::export]
impl TransactionDetailsPresentation {
    /// Creates a confirmed received preview presentation
    #[uniffi::constructor]
    pub fn preview_confirmed_received() -> Self {
        Self::new(TransactionDetails::preview_confirmed_received(), 840_002, None)
    }

    /// Creates a confirmed sent preview presentation
    #[uniffi::constructor]
    pub fn preview_confirmed_sent() -> Self {
        Self::new(TransactionDetails::preview_confirmed_sent(), 840_002, None)
    }

    /// Creates a pending received preview presentation
    #[uniffi::constructor]
    pub fn preview_pending_received() -> Self {
        Self::new(TransactionDetails::preview_pending_received(), 840_002, None)
    }

    /// Creates a pending sent preview presentation
    #[uniffi::constructor]
    pub fn preview_pending_sent() -> Self {
        Self::new(TransactionDetails::preview_pending_sent(), 840_002, None)
    }

    /// Returns the transaction details
    #[uniffi::method]
    pub fn details(&self) -> Arc<TransactionDetails> {
        self.details.clone()
    }

    /// Returns confirmations for confirmed transactions
    #[uniffi::method]
    pub fn confirmations(&self) -> Option<u32> {
        match self.confirmation {
            TransactionConfirmationPresentation::Pending => None,
            TransactionConfirmationPresentation::Confirmed(confirmations) => {
                Some(confirmations.get())
            }
        }
    }

    /// Returns the transaction identifier
    #[uniffi::method]
    pub fn tx_id(&self) -> TxId {
        self.details.tx_id()
    }

    /// How the transaction is doing when it is a pending payment this wallet sent
    #[uniffi::method]
    pub fn pending_send(&self) -> Option<PendingSendStatus> {
        self.pending_send.clone()
    }
}

impl TransactionDetails {
    /// Uses local proposal amounts when the transaction alone cannot separate the two shares
    pub(crate) fn try_new(
        wallet: &BdkWallet,
        tx: CanonicalTx<Arc<BdkTransaction>, ConfirmationBlockTime>,
        labels: Labels,
        wallet_fee: WalletFee,
    ) -> Result<Self, Error> {
        let txid = tx.tx_node.txid;
        let sent_and_received: SentAndReceived = wallet.sent_and_received(&tx.tx_node.tx).into();
        let chain_postition = &tx.chain_position;
        let tx_details = wallet.get_tx(txid).ok_or(Error::NotFound)?.tx_node.tx;
        let network = Network::try_from(wallet.network()).map_err(Error::UnsupportedNetwork)?;

        // a scan can supply external previous outputs without identifying who paid the fee
        let mut expected_missing = Vec::new();
        let mut unexpected_missing = Vec::new();
        let mut note_fee_error = |part: &str, error: &CalculateFeeError| match error {
            CalculateFeeError::MissingTxOut(outpoints) => {
                expected_missing.push(format!("{part}: {} input txouts unknown", outpoints.len()));
            }
            CalculateFeeError::NegativeFee(_) => {
                unexpected_missing.push(format!("{part}: {error}"))
            }
        };

        let bdk_fee = wallet.calculate_fee(&tx_details).tap_err(|e| note_fee_error("fee", e)).ok();
        let (fee, recipient) = match wallet_fee {
            WalletFee::Verified(amounts) => (
                Some(amounts.sender_fee.into()),
                RecipientAmount::Requested(amounts.requested.into()),
            ),

            // extra change can reduce the debit even when the sender paid no fee
            WalletFee::Share(fee) => (Some(fee.into()), RecipientAmount::Unknown),
            WalletFee::UnknownShare => (None, RecipientAmount::Unknown),
            WalletFee::Network => (bdk_fee.map(Into::into), RecipientAmount::DebitLessFee),
        };

        let fee_rate = wallet
            .calculate_fee_rate(&tx_details)
            .tap_err(|e| note_fee_error("fee rate", e))
            .ok()
            .map(Into::into);

        // every received or sent transaction should have an address output to show
        let address = Address::try_new(&tx, wallet)
            .tap_err(|e| unexpected_missing.push(format!("address: {e}")))
            .ok();

        // one line per load names every missing part
        if !unexpected_missing.is_empty() {
            unexpected_missing.extend(expected_missing);
            tracing::warn!(
                "transaction details for {txid} are missing {}",
                unexpected_missing.join("; ")
            );
        } else if !expected_missing.is_empty() {
            tracing::debug!(
                "transaction details for {txid} are missing {}",
                expected_missing.join("; ")
            );
        }

        let pending_or_confirmed = PendingOrConfirmed::new(chain_postition);

        let change_address = match sent_and_received.direction {
            TransactionDirection::Incoming => None,
            TransactionDirection::Outgoing => {
                let outputs = tx.tx_node.tx.output.iter();
                let script = outputs.map(|o| o.script_pubkey.clone()).find_map(|pubkey| {
                    if wallet.is_mine(pubkey.clone()) {
                        Some(pubkey.into_boxed_script())
                    } else {
                        None
                    }
                });

                match script {
                    Some(script) => {
                        let network = wallet.network();
                        let address = bitcoin::Address::from_script(&script, Params::from(network))
                            .map_err_str(Error::ChangeAddress)?;

                        Some(address)
                    }
                    None => None,
                }
            }
        }
        .map(Address::new);

        let input_indexes = tx
            .tx_node
            .tx
            .input
            .iter()
            .enumerate()
            .filter_map(|(vin, input)| {
                let spent = wallet.tx_graph().get_txout(input.previous_output)?;
                wallet.is_mine(spent.script_pubkey.clone()).then_some(vin as u32)
            })
            .collect();

        let output_indexes = tx
            .tx_node
            .tx
            .output
            .iter()
            .enumerate()
            .filter(|(_index, output)| wallet.is_mine(output.script_pubkey.clone()))
            .map(|(index, _output)| index as u32)
            .collect();

        // BIP 125: a transaction signals RBF if any input has nSequence < 0xFFFFFFFE
        let is_rbf_signaling = tx.tx_node.tx.input.iter().any(|input| input.sequence.is_rbf());

        // only this wallet's own payments are ones it could have sped up
        let fee_history = match (sent_and_received.direction, bdk_fee) {
            (TransactionDirection::Outgoing, Some(fee)) => {
                fee_bump::fee_history(wallet, &tx_details, fee)
            }
            (TransactionDirection::Outgoing, None) | (TransactionDirection::Incoming, _) => {
                Vec::new()
            }
        };

        let me = Self {
            tx_id: txid.into(),
            network,
            address,
            sent_and_received,
            fee,
            recipient,
            pending_or_confirmed,
            fee_rate,
            labels,
            input_indexes,
            output_indexes,
            change_address,
            is_rbf_signaling,
            fee_history,
        };

        Ok(me)
    }

    /// Returns the recipient amount only when the wallet can determine it
    pub fn sent_sans_fee(&self) -> Option<Amount> {
        match self.recipient {
            RecipientAmount::Requested(amount) => Some(amount),
            RecipientAmount::Unknown => None,
            RecipientAmount::DebitLessFee if self.is_received() => None,
            RecipientAmount::DebitLessFee => self.amount().checked_sub(self.fee?.0).map(Into::into),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Record)]
pub struct PendingDetails {
    last_seen: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Record)]
pub struct ConfirmedDetails {
    block_number: u32,
    confirmation_time: u64,
}

impl PendingOrConfirmed {
    pub fn new(chain_position: &BdkChainPosition<ConfirmationBlockTime>) -> Self {
        match chain_position {
            BdkChainPosition::Unconfirmed { last_seen, .. } => {
                Self::Pending(PendingDetails { last_seen: (*last_seen).unwrap_or_default() })
            }
            BdkChainPosition::Confirmed { anchor: confirmation_blocktime, .. } => {
                Self::Confirmed(ConfirmedDetails {
                    block_number: confirmation_blocktime.block_id.height,
                    confirmation_time: confirmation_blocktime.confirmation_time,
                })
            }
        }
    }

    const fn is_confirmed(&self) -> bool {
        matches!(self, Self::Confirmed(_))
    }
}

#[uniffi::export]
impl TransactionDetails {
    #[uniffi::method]
    pub const fn tx_id(&self) -> TxId {
        self.tx_id
    }

    #[uniffi::method]
    pub fn address(&self) -> Option<Arc<Address>> {
        self.address.clone().map(Arc::new)
    }

    #[uniffi::method]
    pub fn amount(&self) -> Amount {
        self.sent_and_received.amount()
    }

    #[uniffi::method(default(show_unit = true))]
    pub fn display_amount(&self, metadata: WalletMetadata, show_unit: bool) -> String {
        amount_display::display_amount(
            metadata.sensitive_visible,
            metadata.selected_unit,
            self.amount(),
            show_unit,
        )
    }

    #[uniffi::method]
    pub async fn amount_fiat(&self) -> Result<f64, Error> {
        let amount = self.amount();

        let currency = selected_currency();
        task::spawn(async move {
            FIAT_CLIENT
                .current_value_in_currency(amount, currency)
                .await
                .map_err_str(Error::FiatAmount)
        })
        .await
        .map_err_prefix("task failed", Error::FiatAmount)?
    }

    #[uniffi::method]
    pub async fn amount_fiat_fmt(&self) -> Result<String, Error> {
        let amount = self.amount_fiat().await?;
        Ok(fiat_amount_fmt(amount, selected_currency()))
    }

    #[uniffi::method]
    pub fn amount_fiat_fmt_cached(&self) -> Option<String> {
        let amount = self.amount();
        let currency = selected_currency();
        let fiat = FIAT_CLIENT.value_in_currency_cached(amount, currency)?;
        Some(fiat_amount_fmt(fiat, currency))
    }

    /// The fee it pays, `None` when the wallet can't work it out
    #[uniffi::method]
    pub fn fee(&self) -> Option<Arc<Amount>> {
        self.fee.map(Arc::new)
    }

    /// The rate it pays, `None` when the wallet can't work it out
    #[uniffi::method]
    pub fn fee_rate(&self) -> Option<Arc<FeeRate>> {
        self.fee_rate.map(Arc::new)
    }

    #[uniffi::method]
    pub fn fee_fmt(&self, unit: Unit) -> Option<String> {
        let fee = self.fee?;
        Some(fee.fmt_string_with_unit(unit))
    }

    #[uniffi::method]
    pub async fn fee_fiat_fmt(&self) -> Result<String, Error> {
        let fee = self.fee.ok_or_else(|| Error::Fee("No fee".to_string()))?;
        let currency = selected_currency();
        let fiat = task::spawn(async move {
            FIAT_CLIENT
                .current_value_in_currency(fee, currency)
                .await
                .map_err_str(Error::FiatAmount)
        })
        .await
        .map_err_prefix("task failed", Error::FiatAmount)??;

        Ok(fiat_amount_fmt(fiat, currency))
    }

    #[uniffi::method]
    pub fn fee_fiat_fmt_cached(&self) -> Option<String> {
        let fee = self.fee?;
        let currency = selected_currency();
        let fiat = FIAT_CLIENT.value_in_currency_cached(fee, currency)?;
        Some(fiat_amount_fmt(fiat, currency))
    }

    #[uniffi::method]
    pub fn amount_fmt(&self, unit: Unit) -> String {
        self.sent_and_received.amount_fmt(unit)
    }

    #[uniffi::method]
    pub fn is_received(&self) -> bool {
        self.sent_and_received.direction() == TransactionDirection::Incoming
    }

    #[uniffi::method]
    pub fn is_sent(&self) -> bool {
        !self.is_received()
    }

    #[uniffi::method]
    pub fn sent_sans_fee_fmt(&self, unit: Unit) -> Option<String> {
        let amount = self.sent_sans_fee()?;
        Some(amount.fmt_string_with_unit(unit))
    }

    #[uniffi::method]
    pub async fn sent_sans_fee_fiat_fmt(&self) -> Result<String, Error> {
        let amount = self.sent_sans_fee().ok_or_else(|| Error::Fee("No fee".to_string()))?;

        let currency = selected_currency();

        let fiat = task::spawn(async move {
            FIAT_CLIENT
                .current_value_in_currency(amount, currency)
                .await
                .map_err_str(Error::FiatAmount)
        })
        .await
        .map_err_prefix("task failed", Error::FiatAmount)??;

        Ok(fiat_amount_fmt(fiat, currency))
    }

    #[uniffi::method]
    pub fn sent_sans_fee_fiat_fmt_cached(&self) -> Option<String> {
        let amount = self.sent_sans_fee()?;
        let currency = selected_currency();
        let fiat = FIAT_CLIENT.value_in_currency_cached(amount, currency)?;
        Some(fiat_amount_fmt(fiat, currency))
    }

    #[uniffi::method]
    pub fn is_confirmed(&self) -> bool {
        self.pending_or_confirmed.is_confirmed()
    }

    /// Whether the transaction signals opt-in Replace-By-Fee (BIP 125).
    ///
    /// Returns `true` when at least one input has `nSequence < 0xFFFFFFFE`,
    /// indicating the sender opted in to fee replacement while unconfirmed.
    #[uniffi::method]
    pub fn is_rbf_signaling(&self) -> bool {
        self.is_rbf_signaling
    }

    /// Every fee this payment paid before fee bumps replaced it, oldest first, kept once it
    /// confirms
    #[uniffi::method]
    pub fn fee_history(&self) -> Vec<PreviousFee> {
        self.fee_history.clone()
    }

    /// The fee it paid just before the current one, `None` when it was never fee bumped
    #[uniffi::method]
    pub fn previous_fee(&self) -> Option<PreviousFee> {
        self.fee_history.last().cloned()
    }

    /// When the pending transaction should confirm at its rate, as "Estimated to confirm
    /// within 30 minutes", from the cached network rates
    ///
    /// `None` once it confirms, or with no rate or cached network rates
    #[uniffi::method]
    pub fn confirmation_estimate(&self) -> Option<String> {
        if self.is_confirmed() {
            return None;
        }

        FEE_CLIENT.confirmation_estimate(self.fee_rate?)
    }

    #[uniffi::method]
    pub fn confirmation_date_time(&self) -> Option<String> {
        let confirm_time = match &self.pending_or_confirmed {
            PendingOrConfirmed::Pending(_) => None,
            PendingOrConfirmed::Confirmed(confirmed) => Some(confirmed.confirmation_time),
        }? as i64;

        let confirmed_at = Timestamp::from_second(confirm_time).ok()?;
        Some(super::local_time::local_date_time(confirmed_at))
    }

    #[uniffi::method]
    pub fn transaction_url(&self) -> String {
        Database::global()
            .global_config
            .custom_block_explorer_transaction_url(self.network, self.tx_id.0.to_string())
    }

    #[uniffi::method]
    pub fn transaction_label(&self) -> Option<String> {
        super::non_empty_transaction_label(&self.labels)
    }

    #[uniffi::method]
    pub const fn block_number(&self) -> Option<u32> {
        match &self.pending_or_confirmed {
            PendingOrConfirmed::Pending(_) => None,
            PendingOrConfirmed::Confirmed(confirmed) => Some(confirmed.block_number),
        }
    }

    #[uniffi::method]
    pub fn block_number_fmt(&self) -> Option<String> {
        let block_number = self.block_number()?;
        Some(block_number.thousands_int())
    }
    #[uniffi::method]
    pub fn address_spaced_out(&self) -> Option<String> {
        self.address.as_ref().map(cove_types::address::Address::spaced_out)
    }

    /// Historical fiat value at time of transaction - cached version (no network calls)
    #[uniffi::method]
    pub fn historical_fiat_fmt_cached(&self) -> Option<String> {
        let block_number = self.block_number()?;
        let db = Database::global().historical_prices();
        let price_record = db.get_price_for_block(self.network, block_number).ok()??;
        let price = HistoricalPrice::from(price_record);
        let currency = selected_currency();
        let currency_price = price.for_currency(currency)?;

        let fiat_value = self.amount().as_btc() * currency_price as f64;
        Some(fmt_historical_fiat(fiat_value, currency))
    }

    /// Historical fiat value at time of transaction - async version (fetches from API if not cached)
    #[uniffi::method]
    pub async fn historical_fiat_fmt(&self) -> Result<String, Error> {
        let block_number = self.block_number().ok_or_else(|| {
            Error::FiatAmount("pending transaction has no historical price".into())
        })?;

        let confirmed_at = match &self.pending_or_confirmed {
            PendingOrConfirmed::Confirmed(c) => c.confirmation_time,
            PendingOrConfirmed::Pending(_) => {
                return Err(Error::FiatAmount("pending".into()));
            }
        };

        let network = self.network;
        let amount_btc = self.amount().as_btc();
        let currency = selected_currency();

        let currency_price = task::spawn(async move {
            let service = HistoricalPriceService::new();
            service.get_price_for_block(network, block_number, confirmed_at, currency).await
        })
        .await
        .map_err_prefix("task failed", Error::FiatAmount)?
        .map_err_str(Error::FiatAmount)?
        .ok_or_else(|| Error::FiatAmount("no price for currency".into()))?;

        let fiat_value = amount_btc * currency_price as f64;
        Ok(fmt_historical_fiat(fiat_value, currency))
    }
}

#[uniffi::export]
impl TransactionDetails {
    #[uniffi::constructor]
    pub fn preview_new_confirmed() -> Self {
        Self {
            tx_id: TxId::preview_new(),
            address: Some(Address::preview_new()),
            sent_and_received: SentAndReceived::preview_new(),
            fee: Some(Amount::from_sat(880_303)),
            recipient: RecipientAmount::DebitLessFee,
            fee_rate: Some(FeeRate::preview_new()),
            pending_or_confirmed: PendingOrConfirmed::Confirmed(ConfirmedDetails {
                block_number: 840_000,
                confirmation_time: 1_677_721_600,
            }),
            network: Network::Bitcoin,
            labels: Default::default(),
            input_indexes: vec![],
            output_indexes: vec![],
            change_address: None,
            is_rbf_signaling: false,
            fee_history: Vec::new(),
        }
    }

    #[uniffi::constructor]
    pub fn preview_confirmed_received() -> Self {
        let mut me = Self::preview_new_confirmed();
        me.sent_and_received = SentAndReceived::preview_incoming();
        me
    }

    #[uniffi::constructor]
    pub fn preview_confirmed_sent() -> Self {
        let mut me = Self::preview_new_confirmed();
        me.sent_and_received = SentAndReceived::preview_outgoing();
        me
    }

    #[uniffi::constructor]
    pub fn preview_pending_received() -> Self {
        let mut me = Self::preview_new_confirmed();
        me.sent_and_received = SentAndReceived::preview_incoming();
        me.pending_or_confirmed =
            PendingOrConfirmed::Pending(PendingDetails { last_seen: 1_677_721_600 });

        me
    }

    #[uniffi::constructor]
    pub fn preview_pending_sent() -> Self {
        let mut me = Self::preview_new_confirmed();
        me.sent_and_received = SentAndReceived::preview_outgoing();
        me.pending_or_confirmed =
            PendingOrConfirmed::Pending(PendingDetails { last_seen: 1_677_721_600 });

        me
    }

    #[uniffi::constructor(default(label = "bike payment"))]
    pub fn preview_new_with_label(label: String) -> Self {
        let mut me = Self::preview_new_confirmed();
        me.labels = vec![Label::from(TransactionRecord {
            ref_: *TxId::preview_new(),
            label: Some(label),
            origin: None,
        })]
        .into();

        me
    }
}

fn selected_currency() -> FiatCurrency {
    Database::global().global_config.selected_fiat_currency()
}

fn fiat_amount_fmt(amount: f64, currency: FiatCurrency) -> String {
    format!("≈ {}", fmt_historical_fiat(amount, currency))
}

fn fmt_historical_fiat(amount: f64, currency: FiatCurrency) -> String {
    let amount_fmt = amount.thousands_fiat();
    let symbol = currency.symbol();
    let suffix = currency.suffix();

    format!("{symbol}{amount_fmt} {suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use cove_types::unit::BitcoinUnit;

    use crate::{
        custom_block_explorer::BlockExplorerOption, database::global_config::GlobalConfigKey,
    };
    use strum::IntoEnumIterator as _;

    // the first bitcoin payment, so the url points at a transaction that really exists
    const MAINNET_TXID: &str = "f4184fc596403b9d638783cf57adfe4c75c605f6356fbc91338530e9831e9e16";

    /// Puts back every network's stored explorer override and the selected network when
    /// dropped, since both live in the process-global database
    struct RestoreExplorerConfig {
        selected_network: Network,
        explorers: Vec<(Network, Option<String>)>,
    }

    impl RestoreExplorerConfig {
        fn capture() -> Self {
            let config = &Database::global().global_config;
            let explorers = Network::iter()
                .map(|network| {
                    let key = GlobalConfigKey::CustomBlockExplorer(network);
                    (network, config.get(key).expect("the explorer override reads"))
                })
                .collect();

            Self { selected_network: config.selected_network(), explorers }
        }
    }

    impl Drop for RestoreExplorerConfig {
        fn drop(&mut self) {
            let config = &Database::global().global_config;
            for (network, explorer) in &self.explorers {
                let key = GlobalConfigKey::CustomBlockExplorer(*network);
                let _ = match explorer {
                    Some(explorer) => config.set(key, explorer.clone()),
                    None => config.delete(key),
                };
            }

            let _ = config.set_selected_network(self.selected_network);
        }
    }

    fn mainnet_details_on(network: Network) -> TransactionDetails {
        TransactionDetails {
            network,
            tx_id: cove_types::TxId(MAINNET_TXID.parse().unwrap()),
            ..TransactionDetails::preview_new_confirmed()
        }
    }

    // both apps open this url, so it must follow the transaction's network, not the selected one
    #[test]
    fn transaction_url_uses_the_transaction_network_explorer() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::database::test_support::init_test_database();
        let config = &Database::global().global_config;
        let _restore = RestoreExplorerConfig::capture();

        config.set_selected_network(Network::Bitcoin).unwrap();
        config
            .set_custom_block_explorer(
                Network::Bitcoin,
                "https://example.com/tx/{txid}".to_string(),
            )
            .unwrap();

        let bitcoin = TransactionDetails::preview_new_confirmed();
        let txid = bitcoin.tx_id.0.to_string();

        assert_eq!(bitcoin.transaction_url(), format!("https://example.com/tx/{txid}"));

        for (network, prefix) in [
            (Network::Testnet, "https://mempool.space/testnet/tx/"),
            (Network::Testnet4, "https://mempool.space/testnet4/tx/"),
            (Network::Signet, "https://mutinynet.com/tx/"),
        ] {
            let details = TransactionDetails { network, ..bitcoin.clone() };

            assert_eq!(details.transaction_url(), format!("{prefix}{txid}"), "{network:?}");
        }
    }

    // both apps open transaction_url() as is, so each saved placeholder spelling must put the
    // transaction's own txid exactly where the template says, once, with no placeholder left
    #[test]
    fn transaction_url_substitutes_each_placeholder_spelling_once() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::database::test_support::init_test_database();
        let config = &Database::global().global_config;
        let _restore = RestoreExplorerConfig::capture();

        for placeholder in ["{txid}", "{0}", "{tx_id}"] {
            for network in [Network::Bitcoin, Network::Signet] {
                config
                    .set_custom_block_explorer(
                        network,
                        format!("https://explorer.example.com/tx/{placeholder}?view=full"),
                    )
                    .unwrap();

                let url = mainnet_details_on(network).transaction_url();

                assert_eq!(
                    url,
                    format!("https://explorer.example.com/tx/{MAINNET_TXID}?view=full"),
                    "{placeholder} on {network:?}"
                );
                assert_eq!(url.matches(MAINNET_TXID).count(), 1, "{placeholder} on {network:?}");
            }
        }
    }

    // the preset picked in settings is what the transaction details link opens, per network
    #[test]
    fn transaction_url_follows_each_saved_preset() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::database::test_support::init_test_database();
        let config = &Database::global().global_config;
        let _restore = RestoreExplorerConfig::capture();

        let cases = [
            (BlockExplorerOption::MempoolSpace, Network::Bitcoin, "https://mempool.space/tx/"),
            (
                BlockExplorerOption::MempoolSpace,
                Network::Testnet,
                "https://mempool.space/testnet/tx/",
            ),
            (
                BlockExplorerOption::MempoolSpace,
                Network::Testnet4,
                "https://mempool.space/testnet4/tx/",
            ),
            (BlockExplorerOption::MempoolSpace, Network::Signet, "https://mutinynet.com/tx/"),
            (BlockExplorerOption::MempoolGuide, Network::Bitcoin, "https://mempool.guide/tx/"),
            (
                BlockExplorerOption::BullBitcoin,
                Network::Bitcoin,
                "https://mempool.bullbitcoin.com/tx/",
            ),
            (BlockExplorerOption::Blockstream, Network::Bitcoin, "https://blockstream.info/tx/"),
            (
                BlockExplorerOption::Blockstream,
                Network::Testnet,
                "https://blockstream.info/testnet/tx/",
            ),
            (
                BlockExplorerOption::Blockstream,
                Network::Signet,
                "https://blockstream.info/signet/tx/",
            ),
        ];

        for (option, network, prefix) in cases {
            // start from a custom explorer so Default must actually clear the saved override
            config
                .set_custom_block_explorer(network, "https://explorer.example.com".to_string())
                .unwrap();

            config.set_block_explorer_option(network, option).unwrap();

            let url = mainnet_details_on(network).transaction_url();

            assert_eq!(url, format!("{prefix}{MAINNET_TXID}"), "{option:?} on {network:?}");
            assert_eq!(url.matches(MAINNET_TXID).count(), 1, "{option:?} on {network:?}");
        }
    }

    #[test]
    fn confirmed_transaction_always_has_at_least_one_confirmation() {
        assert_eq!(confirmed_transaction_confirmation_count(840_000, 839_999).get(), 1);
        assert_eq!(confirmed_transaction_confirmation_count(840_000, 840_000).get(), 1);
        assert_eq!(confirmed_transaction_confirmation_count(840_000, 840_002).get(), 3);
    }

    #[test]
    fn confirmation_count_saturates_at_u32_max() {
        assert_eq!(confirmed_transaction_confirmation_count(0, u32::MAX).get(), u32::MAX);
    }

    #[test]
    fn pending_presentation_has_no_confirmation_count() {
        let presentation = TransactionDetailsPresentation::new(
            TransactionDetails::preview_pending_received(),
            840_002,
            None,
        );

        assert_eq!(presentation.confirmations(), None);
    }

    #[test]
    fn confirmed_presentation_never_has_zero_confirmations() {
        let mut details = TransactionDetails::preview_confirmed_received();
        details.pending_or_confirmed = PendingOrConfirmed::Confirmed(ConfirmedDetails {
            block_number: 840_000,
            confirmation_time: 0,
        });

        let presentation = TransactionDetailsPresentation::new(details, 839_999, None);

        assert_eq!(presentation.confirmations(), Some(1));
    }

    // regression for #915: 2026-01-21 01:57:04 UTC is the evening of January 20 in Chicago
    #[test]
    fn transaction_list_date_matches_detail_date_in_the_device_time_zone() {
        crate::test_support::init_test_device();
        let confirmed_at = 1_768_960_624;

        let mut details = TransactionDetails::preview_confirmed_received();
        details.pending_or_confirmed = PendingOrConfirmed::Confirmed(ConfirmedDetails {
            block_number: 933_151,
            confirmation_time: confirmed_at,
        });
        let list_row = crate::transaction::ConfirmedTransaction {
            txid: crate::transaction::TxId::preview_new(),
            block_height: 933_151,
            confirmed_at: jiff::Timestamp::from_second(confirmed_at as i64).unwrap(),
            sent_and_received: SentAndReceived::preview_new(),
            fiat: None,
            labels: Default::default(),
        };

        let detail_date_time = details.confirmation_date_time().expect("confirmed details");
        let (detail_date, _time) = detail_date_time.split_once(" at ").expect("date and time");

        assert_eq!(list_row.confirmed_at_fmt(), detail_date);
        assert_eq!(detail_date, "January 20, 2026");
    }

    #[test]
    fn display_amount_uses_metadata_without_exporting_amount() {
        let mut details = TransactionDetails::preview_new_confirmed();
        details.sent_and_received = SentAndReceived {
            direction: TransactionDirection::Incoming,
            sent: Amount::ZERO,
            received: Amount::from_sat(12_000),
        };

        let mut metadata = WalletMetadata::preview_new();
        metadata.selected_unit = BitcoinUnit::Sat;

        assert_eq!(details.display_amount(metadata.clone(), true), "12,000 SATS");

        metadata.sensitive_visible = false;
        assert_eq!(details.display_amount(metadata, true), "••••••");
    }

    #[test]
    fn block_number_formats_with_grouping() {
        let mut details = TransactionDetails::preview_new_confirmed();

        details.pending_or_confirmed = PendingOrConfirmed::Confirmed(ConfirmedDetails {
            block_number: 0,
            confirmation_time: 0,
        });
        assert_eq!(details.block_number_fmt(), Some("0".to_string()));

        details.pending_or_confirmed = PendingOrConfirmed::Confirmed(ConfirmedDetails {
            block_number: 1,
            confirmation_time: 0,
        });
        assert_eq!(details.block_number_fmt(), Some("1".to_string()));

        details.pending_or_confirmed = PendingOrConfirmed::Confirmed(ConfirmedDetails {
            block_number: 1_000_000,
            confirmation_time: 0,
        });
        assert_eq!(details.block_number_fmt(), Some("1,000,000".to_string()));
    }
}
