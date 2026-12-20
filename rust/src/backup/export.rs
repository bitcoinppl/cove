use std::{collections::BTreeMap, sync::Arc};

use strum::IntoEnumIterator as _;
use tracing::warn;
use zeroize::Zeroizing;

use cove_device::keychain::{Keychain, WalletSecret as KeychainWalletSecret};
use cove_types::{WalletId, network::Network};
use cove_util::result_ext::ResultExt as _;

use crate::custom_block_explorer::CustomBlockExplorerTemplate;
use crate::database::Database;
use crate::database::global_config::GlobalConfigKey;
use crate::database::global_config::GlobalConfigTable;
use crate::label_manager::LabelManager;
use crate::wallet::{
    addressing::authoritative_public_descriptor_mirror,
    metadata::{WalletMode, WalletType},
};

use super::crypto;
use super::error::BackupError;
use super::model::{
    AppSettings, BackupPayload, BackupResult, DescriptorPair, WalletBackup, WalletSecret,
};

/// Why an export left part of a wallet out
///
/// The log names only the wallet id and this reason; the warning the user sees names the wallet,
/// which is raw user input and stays out of logs
#[derive(Debug, Clone, Copy, strum::Display)]
enum WalletExportWarning {
    #[strum(to_string = "TAPSIGNER backup missing, exported without it")]
    TapSignerBackupMissing,
    #[strum(to_string = "labels could not be exported")]
    LabelsNotExported,
}

struct BackupExporter {
    db: Arc<Database>,
    keychain: &'static Keychain,
    warnings: Vec<String>,
}

impl BackupExporter {
    fn new() -> Self {
        Self { db: Database::global(), keychain: Keychain::global(), warnings: Vec::new() }
    }

    /// Records a warning for the user and logs it without the wallet name
    fn warn_wallet(&mut self, id: &WalletId, warning: WalletExportWarning, user_message: String) {
        warn!("backup export for wallet id={id}: {warning}");
        self.warnings.push(user_message);
    }

    async fn gather_wallets(&mut self) -> Result<Vec<WalletBackup>, BackupError> {
        let mut backups = Vec::new();

        for network in Network::iter() {
            for mode in [WalletMode::Main, WalletMode::Decoy] {
                let wallets =
                    self.db.wallets.get_all(network, mode).map_err_str(BackupError::Database)?;

                for metadata in wallets {
                    let id = &metadata.id;
                    let name = &metadata.name;
                    let mode_tag = if mode == WalletMode::Decoy { " (Decoy)" } else { "" };

                    // serialize metadata to JSON value for forward compatibility
                    let metadata_value =
                        serde_json::to_value(metadata.clone_without_local_scan_state())
                            .map_err_str(BackupError::Serialization)?;

                    // gather secret material based on wallet type
                    let secret = match metadata.wallet_type {
                        WalletType::Hot => match self.keychain.get_wallet_secret(id) {
                            Ok(Some(KeychainWalletSecret::Mnemonic(mnemonic))) => {
                                WalletSecret::Mnemonic(mnemonic.to_string())
                            }
                            // a wallet restored before #988 can hold the other network's form
                            Ok(Some(KeychainWalletSecret::Xpriv(xpriv))) => WalletSecret::Xprv(
                                xpriv
                                    .into_network_kind(metadata.network.into())
                                    .expose()
                                    .to_string(),
                            ),
                            Ok(None) => {
                                return Err(BackupError::Gather(format!(
                                    "hot wallet id={id} ({network}){mode_tag} has no private key in keychain"
                                )));
                            }
                            Err(e) => {
                                return Err(BackupError::Keychain(format!(
                                    "failed to get private key for wallet id={id} ({network}){mode_tag}: {e}"
                                )));
                            }
                        },
                        WalletType::Cold => {
                            let is_tap_signer = metadata.hardware_metadata.as_ref().is_some_and(
                                crate::wallet::metadata::HardwareWalletMetadata::is_tap_signer,
                            );

                            if is_tap_signer {
                                match self.keychain.get_tap_signer_backup(id) {
                                    Ok(Some(backup)) => {
                                        WalletSecret::TapSignerBackup(backup.to_vec())
                                    }
                                    Ok(None) => {
                                        self.warn_wallet(
                                            id,
                                            WalletExportWarning::TapSignerBackupMissing,
                                            format!("Tap signer wallet '{name}' ({network}){mode_tag} has no backup, exporting without it"),
                                        );
                                        WalletSecret::None
                                    }
                                    Err(e) => {
                                        return Err(BackupError::Keychain(format!(
                                            "failed to read tap signer backup for wallet id={id} ({network}){mode_tag}: {e}"
                                        )));
                                    }
                                }
                            } else {
                                WalletSecret::None
                            }
                        }
                        WalletType::XpubOnly | WalletType::WatchOnly => WalletSecret::None,
                    };

                    let xpub = match self.keychain.get_wallet_xpub(id) {
                        Ok(Some(x)) => Some(x.to_string()),
                        Ok(None) => None,
                        Err(e) => {
                            return Err(BackupError::Keychain(format!(
                                "failed to read xpub for wallet id={id} ({network}){mode_tag}: {e}"
                            )));
                        }
                    };

                    let descriptors = manual_backup_descriptors(&metadata).map_err(|e| {
                        BackupError::Gather(format!(
                            "failed to load authoritative descriptors for wallet id={id} ({network}){mode_tag}: {e}"
                        ))
                    })?;

                    // gather labels (non-fatal)
                    let labels_jsonl = match export_labels(id.clone()).await {
                        Ok(labels) => Some(labels),
                        Err(e) => {
                            self.warn_wallet(
                                id,
                                WalletExportWarning::LabelsNotExported,
                                format!("Failed to export labels for wallet '{name}' ({network}){mode_tag}: {e}"),
                            );
                            None
                        }
                    };

                    backups.push(WalletBackup {
                        metadata: metadata_value,
                        secret,
                        descriptors,
                        xpub,
                        labels_jsonl,
                    });
                }
            }
        }

        Ok(backups)
    }

    fn gather_settings(&mut self) -> AppSettings {
        let selected_network = self.get_config(GlobalConfigKey::SelectedNetwork);
        let selected_fiat_currency = self.get_config(GlobalConfigKey::SelectedFiatCurrency);
        let color_scheme = self.get_config(GlobalConfigKey::ColorScheme);
        let payjoin_fee_help = self.get_config(GlobalConfigKey::PayjoinFeeHelp);

        let mut selected_nodes = Vec::new();
        for network in Network::iter() {
            if let Some(node_json) = self.get_config(GlobalConfigKey::SelectedNode(network)) {
                selected_nodes.push((network.to_string(), node_json));
            }
        }

        let custom_block_explorers = gather_custom_block_explorers(&self.db.global_config);
        let ohttp_relay_urls = self.db.global_config.ohttp_relay_urls();

        AppSettings {
            selected_network,
            selected_fiat_currency,
            color_scheme,
            selected_nodes,
            custom_block_explorers,
            ohttp_relay_urls,
            payjoin_fee_help,
        }
    }

    fn get_config(&mut self, key: GlobalConfigKey) -> Option<String> {
        match self.db.global_config.get(key) {
            Ok(value) => value,
            Err(e) => {
                warn!("failed to read config key {key:?}: {e}");
                self.warnings.push(format!("Failed to read the {key} setting, using the default"));
                None
            }
        }
    }
}

fn manual_backup_descriptors(
    metadata: &crate::wallet::metadata::WalletMetadata,
) -> Result<Option<DescriptorPair>, crate::wallet::WalletError> {
    authoritative_public_descriptor_mirror(metadata).map(|descriptors| {
        descriptors.map(|(external, internal)| DescriptorPair {
            external: external.to_string(),
            internal: internal.to_string(),
        })
    })
}

fn gather_custom_block_explorers(config: &GlobalConfigTable) -> BTreeMap<String, String> {
    let mut explorers = BTreeMap::new();

    for network in Network::iter() {
        let Some(stored_template) = config.custom_block_explorer(network) else {
            continue;
        };

        let Ok(template) = CustomBlockExplorerTemplate::parse_stored(&stored_template) else {
            warn!("skipping invalid custom block explorer for {network}");
            continue;
        };

        explorers.insert(network.to_string(), template.as_str().to_string());
    }

    explorers
}

pub async fn export_all(password: String) -> Result<BackupResult, BackupError> {
    let password = Zeroizing::new(password);
    let password = crypto::clean_password(&password)?;

    let mut exporter = BackupExporter::new();
    let wallets = exporter.gather_wallets().await?;
    let settings = exporter.gather_settings();

    let payload = BackupPayload::try_new(wallets, settings)?;

    let json = serde_json::to_vec(&payload).map_err_str(BackupError::Serialization)?;
    let json = Zeroizing::new(json);

    let compressed = crypto::compress(&json);
    let compressed = Zeroizing::new(compressed);

    let encrypted = crypto::encrypt(&compressed, &password)?;

    let timestamp = jiff::Timestamp::now().strftime("%Y%m%d_%H%M%S");
    let filename = format!("cove_backup_{timestamp}.covb");

    Ok(BackupResult { data: encrypted, filename, warnings: exporter.warnings })
}

async fn export_labels(id: cove_types::WalletId) -> Result<String, BackupError> {
    use crate::database::wallet_data::WalletDataError;

    let manager = LabelManager::try_new(id.clone()).map_err(|e| {
        if matches!(&e, WalletDataError::UnsupportedVersion { .. }) {
            tracing::error!("deleting unsupported v1 wallet database for {id}: {e}");
            if let Err(err) = crate::database::wallet_data::delete_database(&id) {
                tracing::error!("failed to delete v1 wallet database for {id}: {err}");
            }
        } else {
            tracing::error!("failed to open wallet database for {id}: {e}");
        }

        BackupError::Gather(e.to_string())
    })?;

    manager.export().await.map_err_str(BackupError::Gather)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::wallet_manager::payjoin::PayjoinFeeHelp;

    #[test]
    fn manual_backup_allows_missing_descriptor_mirrors() {
        // the descriptor lookup opens a persistence operation on the process-global lifecycle
        // coordinator, which reports busy while another cargo test holds it for a full wipe; those
        // tests hold this lock for the length of the wipe
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();

        crate::test_support::init_test_keychain();
        let metadata = crate::wallet::metadata::WalletMetadata::preview_new();

        let descriptors = manual_backup_descriptors(&metadata)
            .expect("missing descriptor mirrors remain compatible with manual backup");

        assert!(descriptors.is_none());
    }

    #[test]
    fn backup_export_gathers_only_normalized_custom_block_explorers() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, config) = test_config();

        config
            .set_custom_block_explorer(Network::Bitcoin, "https://example.com".to_string())
            .unwrap();
        config
            .set(
                GlobalConfigKey::CustomBlockExplorer(Network::Signet),
                "https://invalid.example".to_string(),
            )
            .unwrap();

        let explorers = gather_custom_block_explorers(&config);

        assert_eq!(explorers.len(), 1);
        assert_eq!(
            explorers.get("Bitcoin").map(String::as_str),
            Some("https://example.com/tx/{txid}")
        );
    }

    #[test]
    fn backup_export_carries_the_payjoin_fee_help_choice() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::database::test_support::delete_database();
        let _restore = crate::database::test_support::RestorePayjoinFeeHelp::capture();
        crate::app::reconcile::test_support::init_noop_updater();
        crate::test_support::init_test_keychain();

        // delete_database keeps the open handle, so another test's choice can outlive it
        let config = &Database::global().global_config;
        config.delete(GlobalConfigKey::PayjoinFeeHelp).unwrap();

        let unset = BackupExporter::new().gather_settings();
        assert_eq!(unset.payjoin_fee_help, None, "a setting never chosen isn't backed up");

        config.set_payjoin_fee_help(PayjoinFeeHelp::DontHelp).unwrap();
        let chosen = BackupExporter::new().gather_settings();

        assert_eq!(chosen.payjoin_fee_help.as_deref(), Some("dont_help"));
    }

    // regression for #988: a wallet restored before the fix can hold its key in the backup's form,
    // and a file backup of it carries the wallet's own form
    #[tokio::test(flavor = "current_thread")]
    async fn backup_export_writes_master_keys_in_the_wallet_network_form() {
        use bdk_wallet::bitcoin::{NetworkKind, bip32::Xpriv};
        use cove_device::keychain::WalletXprv;

        use crate::wallet::metadata::WalletMetadata;

        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::test_support::ensure_tokio_runtime();
        crate::database::test_support::delete_database();
        crate::app::reconcile::test_support::init_noop_updater();
        crate::test_support::init_test_keychain();
        crate::test_support::shared_mock_keychain().reset();

        // cargo test shares one open database across tests, and the export gathers every
        // wallet, including ones other tests left behind whose secrets the keychain reset removed
        for network in Network::iter() {
            for mode in [WalletMode::Main, WalletMode::Decoy] {
                let wallets = &Database::global().wallets;
                for leftover in wallets.get_all(network, mode).unwrap() {
                    // delete by this scope, since remove_wallet deletes from the selected one
                    wallets.remove_wallet_metadata(network, mode, &leftover.id).unwrap();
                }
            }
        }

        let tprv = Xpriv::new_master(NetworkKind::Test, &[95; 32]).unwrap();
        let mut legacy_xprv = tprv;
        legacy_xprv.network = NetworkKind::Main;

        let mut metadata = WalletMetadata::preview_new();
        metadata.network = Network::Signet;
        metadata.wallet_type = WalletType::Hot;
        Database::global()
            .wallets
            .save_all_wallets(Network::Signet, metadata.wallet_mode, vec![metadata.clone()])
            .unwrap();

        let secret = KeychainWalletSecret::Xpriv(WalletXprv::try_from(legacy_xprv).unwrap());
        Keychain::global().save_wallet_secret(&metadata.id, secret).unwrap();

        let backups = BackupExporter::new().gather_wallets().await;
        crate::wallet::test_support::remove_wallet(&metadata.id);

        let [backup] = backups.unwrap().try_into().unwrap();
        let WalletSecret::Xprv(exported) = &backup.secret else {
            panic!("a hot xprv wallet exports its master key")
        };

        assert_eq!(*exported, tprv.to_string());
    }

    fn test_config() -> (tempfile::TempDir, GlobalConfigTable) {
        let tmp = tempfile::tempdir().unwrap();
        let db = Arc::new(redb::Database::create(tmp.path().join("test.redb")).unwrap());
        let write_txn = db.begin_write().unwrap();
        let table = GlobalConfigTable::new(db, &write_txn);
        write_txn.commit().unwrap();

        (tmp, table)
    }
}
