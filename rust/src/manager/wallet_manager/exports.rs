use std::sync::Arc;

use act_zero::call;
use cove_util::result_ext::ResultExt as _;
use tracing::warn;

use crate::{
    database::Database,
    label_manager::LabelManagerError,
    loading_popup::with_loading_popup,
    reporting::HistoricalFiatPriceReport,
    wallet::{addressing::authoritative_public_descriptors, metadata::WalletMetadata},
};

use cove_types::confirm::QrDensity;

use super::{Error, RustWalletManager};

#[derive(Debug, Clone, uniffi::Record)]
pub struct LabelExportResult {
    pub content: String,
    pub filename: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct TransactionExportResult {
    pub content: String,
    pub filename: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct XpubExportResult {
    pub content: String,
    pub filename: String,
}

#[uniffi::export(async_runtime = "tokio")]
impl RustWalletManager {
    /// Export labels for share with conditional loading popup
    #[uniffi::method]
    pub async fn export_labels_for_share(&self) -> Result<LabelExportResult, LabelManagerError> {
        let lm = self.label_manager.clone();
        let name = self.metadata.read().name.clone();

        with_loading_popup(async move {
            let content = lm.export().await?;
            let filename = format!("{}.jsonl", lm.export_default_file_name(name));
            Ok(LabelExportResult { content, filename })
        })
        .await
        .inspect_err(|error| warn!("failed to export labels for share: {error}"))
    }

    /// Export labels as QR codes with conditional loading popup
    #[uniffi::method]
    pub async fn export_labels_for_qr(
        &self,
        density: Arc<QrDensity>,
    ) -> Result<Vec<String>, LabelManagerError> {
        let lm = self.label_manager.clone();

        with_loading_popup(async move { lm.export_to_bbqr_with_density(&density).await })
            .await
            .inspect_err(|error| warn!("failed to export labels as QR: {error}"))
    }

    /// Export public descriptors (xpub) for share
    #[uniffi::method]
    pub async fn export_xpub_for_share(&self) -> Result<XpubExportResult, Error> {
        self.ensure_active()?;
        if !self.uses_persistent_storage() {
            return Err(Error::PreviewOperationUnavailable);
        }

        let metadata = self.metadata.read().clone();
        let name = metadata.name.clone();

        with_loading_popup(async move {
            let content = get_public_descriptor_content(&metadata)?;

            let sanitized_name = name
                .replace(' ', "_")
                .replace(|c: char| !c.is_alphanumeric() && c != '_', "")
                .to_ascii_lowercase();

            let sanitized_name =
                if sanitized_name.is_empty() { "wallet".to_string() } else { sanitized_name };

            let filename = format!("{sanitized_name}_descriptors.txt");

            Ok(XpubExportResult { content, filename })
        })
        .await
        .inspect_err(|error| warn!("failed to export xpub for share: {error}"))
    }

    /// Export public descriptors (xpub) as QR codes
    #[uniffi::method]
    pub async fn export_xpub_for_qr(&self, density: Arc<QrDensity>) -> Result<Vec<String>, Error> {
        self.ensure_active()?;
        if !self.uses_persistent_storage() {
            return Err(Error::PreviewOperationUnavailable);
        }

        use bbqr::{
            encode::Encoding,
            file_type::FileType,
            qr::Version,
            split::{Split, SplitOptions},
        };

        let metadata = self.metadata.read().clone();

        with_loading_popup(async move {
            let content = get_public_descriptor_content(&metadata)?;
            let max_version = density.bbqr_max_version();

            cove_tokio::task::spawn_blocking(move || {
                let data = content.as_bytes();
                let version = Version::try_from(max_version).unwrap_or(Version::V15);

                let split = Split::try_from_data(
                    data,
                    FileType::UnicodeText,
                    SplitOptions {
                        encoding: Encoding::Zlib,
                        min_split_number: 1,
                        max_split_number: 100,
                        min_version: Version::V01,
                        max_version: version,
                    },
                )
                .map_err_prefix("BBQr encoding failed", Error::UnknownError)?;

                Ok(split.parts)
            })
            .await
            .map_err_str(Error::UnknownError)?
        })
        .await
        .inspect_err(|error| warn!("failed to export xpub as QR: {error}"))
    }

    /// Export transactions as CSV with conditional loading popup
    #[uniffi::method]
    pub async fn export_transactions_csv(&self) -> Result<TransactionExportResult, Error> {
        self.ensure_active()?;
        let name = self.metadata.read().name.clone();
        let actor = self.actor.clone();

        with_loading_popup(async move {
            let txns_with_prices = call!(actor.txns_with_prices())
                .await
                .map_err_str(Error::TransactionsRetrievalError)?
                .map_err_str(Error::GetHistoricalPricesError)?;

            cove_tokio::task::spawn_blocking(move || {
                let fiat_currency = Database::global().global_config.selected_fiat_currency();
                let report = HistoricalFiatPriceReport::new(fiat_currency, txns_with_prices);
                let csv = report.create_csv().map_err_str(Error::CsvCreationError)?;

                let sanitized_name = name
                    .replace(' ', "_")
                    .replace(|c: char| !c.is_alphanumeric() && c != '_', "")
                    .to_ascii_lowercase();

                let sanitized_name =
                    if sanitized_name.is_empty() { "wallet".to_string() } else { sanitized_name };

                let filename = format!("{sanitized_name}_transactions.csv");
                Ok(TransactionExportResult { content: csv.into_string(), filename })
            })
            .await
            .map_err_str(Error::CsvCreationError)?
        })
        .await
        .inspect_err(|error| warn!("failed to export transactions CSV: {error}"))
    }
}

/// Get the public descriptor content for export
///
/// Tries single-line BIP-389 multipath `<0;1>` format first,
/// falls back to two normalized descriptors on separate lines
fn get_public_descriptor_content(metadata: &WalletMetadata) -> Result<String, Error> {
    use cove_bdk::descriptor_ext::DescriptorExt;

    let (external, internal) = authoritative_public_descriptors(metadata)
        .map_err_prefix("failed to load wallet", Error::UnknownError)?;

    Ok(DescriptorExt::to_export_string(&external, &internal))
}
