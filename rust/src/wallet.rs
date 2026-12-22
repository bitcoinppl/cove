pub(crate) mod addressing;
pub mod amount_display;
pub mod approved_payment;
pub mod balance;
pub(crate) mod builder;
pub(crate) mod deletion;
pub mod ffi;
pub mod finalize;
pub mod fingerprint;
pub mod metadata;
pub(crate) mod secret_upgrade;

use crate::database::{
    global_config::SelectedWalletTarget, wallet::WalletMetadataPatch, wallet_data::WalletDataDb,
};
use crate::manager::cloud_backup_manager::CLOUD_BACKUP_MANAGER;
use std::{str::FromStr as _, sync::Arc};

use crate::{
    bdk_store::BdkStore,
    database::{self, Database},
    keychain::KeychainError,
    keys::Descriptor,
    multi_format::MultiFormatError,
    tap_card::tap_signer_reader::DeriveInfo,
    transaction::{fee_bump::FeeBumpWallet, pending_send::PendingSendContext},
    xpub::XpubError,
};
use balance::Balance;
use bdk_wallet::KeychainKind;
use bdk_wallet::chain::rusqlite::Connection;
use bip39::Mnemonic;
use cove_device::keychain::WalletXprv;
use cove_types::Network;
use cove_util::result_ext::ResultExt as _;
use eyre::Context as _;
use metadata::{WalletBirthday, WalletId, WalletMetadata, WalletType};
use parking_lot::Mutex;
use tracing::warn;

use builder::{WalletBuilder, WalletSource};

pub use cove_types::address;

pub type Address = address::Address;
pub type AddressWithNetwork = address::AddressWithNetwork;
pub type AddressInfo = address::AddressInfo;

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Error, thiserror::Error)]
#[uniffi::export(Display)]
pub enum WalletError {
    #[error("failed to create wallet: {0}")]
    BdkError(String),

    #[error("unsupported wallet: {0}")]
    UnsupportedWallet(String),

    #[error("failed to save wallet: {0}")]
    PersistError(String),

    #[error("failed to load wallet: {0}")]
    LoadError(String),

    #[error("failed to save in keychain: {0}")]
    Keychain(#[from] KeychainError),

    #[error("failed to save in database: {0}")]
    Database(#[from] database::Error),

    #[error("wallet not found")]
    WalletNotFound,

    #[error("metadata not found")]
    MetadataNotFound,

    #[error("not a valid extended public key or wallet export: {0}")]
    ParseXpubError(#[from] XpubError),

    #[error("trying to import a wallet that already exists")]
    WalletAlreadyExists(WalletId),

    #[error(transparent)]
    MultiFormat(#[from] MultiFormatError),

    #[error("failed to parse descriptor: {0}")]
    DescriptorKeyParseError(String),
}

// the descriptor parser quotes the stored descriptor it rejects, and load errors reach logs, so
// descriptor failures are named without the parser's text
impl From<bdk_wallet::LoadWithPersistError<bdk_wallet::rusqlite::Error>> for WalletError {
    fn from(error: bdk_wallet::LoadWithPersistError<bdk_wallet::rusqlite::Error>) -> Self {
        use bdk_wallet::{LoadError, LoadWithPersistError};

        let message = match error {
            LoadWithPersistError::Persist(error) => error.to_string(),
            LoadWithPersistError::InvalidChangeSet(LoadError::Descriptor(_)) => {
                "stored wallet descriptor is invalid".to_string()
            }
            LoadWithPersistError::InvalidChangeSet(LoadError::Mismatch(_)) => {
                "stored wallet does not match the expected wallet".to_string()
            }
            LoadWithPersistError::InvalidChangeSet(error) => error.to_string(),
        };

        Self::LoadError(message)
    }
}

#[derive(Debug, uniffi::Object)]
pub struct Wallet {
    pub id: WalletId,
    pub network: Network,
    pub bdk: bdk_wallet::PersistedWallet<Connection>,
    pub metadata: WalletMetadata,
    storage: WalletStorage,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct AddressTypeSwitchMetadata {
    pub master_fingerprint: Option<Arc<fingerprint::Fingerprint>>,
    pub origin: Option<String>,
}

#[derive(Debug)]
pub(crate) struct AddressTypeSwitchOutcome {
    pub metadata: AddressTypeSwitchMetadata,
    pub persistence: AddressTypeSwitchPersistence,
    pub durability_error: Option<String>,
    pub store_reload_error: Option<String>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum AddressTypeSwitchPersistence {
    InMemory,
    PublishedPersistent,
}

impl AddressTypeSwitchPersistence {
    pub(crate) const fn requires_metadata_commit(self) -> bool {
        matches!(self, Self::PublishedPersistent)
    }
}

#[derive(Debug)]
pub(crate) enum WalletStorage {
    Persistent(Mutex<Connection>),
    InMemory(Mutex<Connection>),
}

impl WalletStorage {
    pub(crate) fn persistent(connection: Connection) -> Self {
        Self::Persistent(Mutex::new(connection))
    }

    pub(crate) fn in_memory(connection: Connection) -> Self {
        Self::InMemory(Mutex::new(connection))
    }

    pub(crate) fn connection(&self) -> &Mutex<Connection> {
        match self {
            Self::Persistent(connection) | Self::InMemory(connection) => connection,
        }
    }

    pub(crate) const fn is_persistent(&self) -> bool {
        matches!(self, Self::Persistent(_))
    }
}

#[derive(
    Debug,
    Clone,
    Default,
    Eq,
    PartialEq,
    Copy,
    Hash,
    Ord,
    PartialOrd,
    derive_more::Display,
    serde::Serialize,
    serde::Deserialize,
    uniffi::Enum,
    strum::EnumIter,
)]
#[uniffi::export(Display)]
pub enum WalletAddressType {
    #[default]
    #[display("Native Segwit")]
    NativeSegwit,
    #[display("Wrapped Segwit")]
    WrappedSegwit,
    #[display("Legacy")]
    Legacy,
}

impl WalletAddressType {
    /// returns the sort order for this address type
    /// native segwit (0) < wrapped segwit (1) < legacy (2)
    pub const fn sort_order(&self) -> u8 {
        match self {
            Self::NativeSegwit => 0,
            Self::WrappedSegwit => 1,
            Self::Legacy => 2,
        }
    }
}

#[uniffi::export]
impl WalletAddressType {
    #[uniffi::method(name = "sortOrder")]
    fn ffi_sort_order(&self) -> u8 {
        self.sort_order()
    }
}

impl Wallet {
    /// Create a new wallet from the given mnemonic save the bdk wallet filestore, save in our database and select it
    pub fn try_new_persisted_and_selected(
        metadata: WalletMetadata,
        mnemonic: Mnemonic,
        passphrase: Option<String>,
    ) -> Result<Self, WalletError> {
        WalletBuilder::new(WalletSource::PersistedAndSelected { metadata, mnemonic, passphrase })
            .build()
    }

    /// Creates, persists, and selects a hot wallet backed by an extended private key
    pub fn try_new_persisted_xpriv_and_selected(
        metadata: WalletMetadata,
        xpriv: WalletXprv,
    ) -> Result<Self, WalletError> {
        WalletBuilder::new(WalletSource::PersistedXprivAndSelected { metadata, xpriv }).build()
    }

    /// Try to load an existing wallet from the persisted bdk wallet filestore
    pub fn try_load_persisted(
        id: WalletId,
        target: SelectedWalletTarget,
    ) -> Result<Self, WalletError> {
        let SelectedWalletTarget { network, mode } = target;

        // keep deletion from starting between the store load and descriptor healing
        let operation = crate::wallet_lifecycle::WalletLifecycleCoordinator::global()
            .begin_persistence_operation(id.clone())
            .map_err_str(WalletError::LoadError)?;
        let wallets = Database::global().wallets();
        wallets
            .get(&id, network, mode)?
            .filter(|m| m.target() == target)
            .ok_or(WalletError::WalletNotFound)?;

        let mut store =
            crate::bdk_store::BdkStore::try_new_with_persistence_operation(&id, target, &operation)
                .map_err_str(WalletError::LoadError)?;

        let wallet = bdk_wallet::Wallet::load()
            .check_network(network.into())
            .load_wallet(&mut store.conn)
            .map_err(WalletError::from)?
            .ok_or(WalletError::WalletNotFound)?;

        // legacy migration may have reset the durable scan state while opening the store
        let mut metadata = wallets.get(&id, network, mode)?.ok_or(WalletError::WalletNotFound)?;

        // an interrupted address-type switch replaces the store before metadata
        // commits; the store is the durable truth, so metadata follows it
        metadata = addressing::healed_metadata_for_store(metadata, &wallet);

        // the same publication can fail before its keychain mirror is updated
        addressing::heal_public_descriptors_for_store(&id, &wallet);

        metadata = metadata_with_repaired_origin(metadata, &wallet);

        let mut wallet = Self {
            id,
            network,
            metadata,
            bdk: wallet,
            storage: WalletStorage::persistent(store.conn),
        };

        // without its drafts' reservations the wallet could hand their change to a new draft
        wallet.reserve_saved_draft_change_addresses()?;
        Ok(wallet)
    }

    /// Create a new watch-only wallet from the given xpub
    pub fn try_new_persisted_from_xpub(xpub: String) -> Result<Self, WalletError> {
        WalletBuilder::new(WalletSource::Xpub(xpub)).build()
    }

    /// Import from a hardware export
    pub fn try_new_persisted_from_pubport(pubport: pubport::Format) -> Result<Self, WalletError> {
        WalletBuilder::new(WalletSource::Pubport(Box::new(pubport))).build()
    }

    pub fn try_new_persisted_from_tap_signer(
        tap_signer: Arc<cove_tap_card::TapSigner>,
        derive: DeriveInfo,
        backup: Option<Vec<u8>>,
        birthday: Option<WalletBirthday>,
    ) -> Result<Self, WalletError> {
        WalletBuilder::new(WalletSource::TapSigner { tap_signer, derive, backup, birthday }).build()
    }

    pub fn balance(&self) -> Balance {
        self.bdk.balance().into()
    }

    /// Read cached transactions from the BDK wallet
    pub fn transactions(&self) -> Vec<crate::transaction::Transaction> {
        let db = self
            .uses_persistent_storage()
            .then(|| {
                WalletDataDb::new_or_existing(self.id.clone())
                    .inspect_err(|error| warn!("failed to open wallet data for labels: {error}"))
                    .ok()
            })
            .flatten();

        let fee_bump_wallet = FeeBumpWallet::from(&self.metadata);
        let pending_send = if self.uses_persistent_storage() {
            PendingSendContext::current(fee_bump_wallet)
        } else {
            PendingSendContext::without_rates(fee_bump_wallet)
        };

        crate::transaction::Transaction::all_from_wallet(
            &self.bdk,
            db.as_ref().map(|db| &db.labels),
            &pending_send,
        )
    }

    pub fn persist(&mut self) -> Result<(), WalletError> {
        let _operation = crate::wallet_lifecycle::WalletLifecycleCoordinator::global()
            .begin_persistence_operation(self.id.clone())
            .map_err_str(WalletError::PersistError)?;
        let changed = self
            .bdk
            .persist(&mut self.storage.connection().lock())
            .map_err_str(WalletError::PersistError)?;

        if changed && self.uses_persistent_storage() {
            crate::manager::portfolio_manager::wallets_changed(self.metadata.target(), false);
        }
        Ok(())
    }

    pub(crate) const fn uses_persistent_storage(&self) -> bool {
        self.storage.is_persistent()
    }
}

impl Wallet {
    pub(crate) fn preview_new_wallet_with_metadata(metadata: WalletMetadata) -> Self {
        let mnemonic = Mnemonic::from_str("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about").unwrap();
        let passphrase = None;

        WalletBuilder::build_preview(metadata, mnemonic, passphrase)
            .expect("failed to build in-memory preview wallet")
    }
}

#[uniffi::export]
impl Wallet {
    // Create a dummy wallet for xcode previews
    #[uniffi::constructor(name = "previewNewWallet")]
    pub fn preview_new_wallet() -> Self {
        let metadata = WalletMetadata::preview_new();
        Self::preview_new_wallet_with_metadata(metadata)
    }

    pub fn id(&self) -> WalletId {
        self.id.clone()
    }
}

impl WalletAddressType {
    pub const fn index(&self) -> usize {
        match self {
            Self::NativeSegwit => 0,
            Self::WrappedSegwit => 1,
            Self::Legacy => 2,
        }
    }
}

// delete the wallet filestore / sqlite store and the wallet data database
pub fn delete_wallet_specific_data(wallet_id: &WalletId) -> eyre::Result<()> {
    BdkStore::delete_wallet_stores(wallet_id)?;
    crate::database::wallet_data::delete_database(wallet_id)
        .context("unable to delete wallet data database")?;

    Ok(())
}

#[uniffi::export]
impl Wallet {
    #[uniffi::constructor]
    pub fn new_from_xpub(xpub: String) -> Result<Self, WalletError> {
        let _construction = crate::wallet_lifecycle::WalletLifecycleCoordinator::global()
            .begin_unscoped_construction()
            .map_err_str(WalletError::PersistError)?;

        Self::try_new_persisted_from_xpub(xpub)
    }

    #[uniffi::constructor]
    pub fn new_from_export(
        export: Arc<crate::hardware_export::HardwareExport>,
    ) -> Result<Self, WalletError> {
        let _construction = crate::wallet_lifecycle::WalletLifecycleCoordinator::global()
            .begin_unscoped_construction()
            .map_err_str(WalletError::PersistError)?;

        let export = Arc::unwrap_or_clone(export);
        Self::try_new_persisted_from_pubport(export.into_format())
    }
}

/// Brings the stored origin in line with the wallet store when it is missing or stale
///
/// Rows written before origins were recorded, and backups restored from them, have none. A
/// wallet switched to wrapped segwit before that type had an origin format kept the origin of
/// its previous address type. The in-memory copy only takes the new origin once the row holds
/// it, because wallet managers refuse to open when the loaded metadata differs from the stored
/// row. A failed repair keeps the stored metadata so the wallet still opens and the next load
/// retries
fn metadata_with_repaired_origin(
    mut metadata: WalletMetadata,
    wallet: &bdk_wallet::Wallet,
) -> WalletMetadata {
    if metadata.wallet_type == WalletType::XpubOnly {
        return metadata;
    }

    // multisig descriptors and keys without origin info have no origin to compare against
    let extended_descriptor = wallet.public_descriptor(KeychainKind::External);
    let Ok(origin) = Descriptor::from(extended_descriptor.clone()).full_origin() else {
        return metadata;
    };

    if metadata.origin.as_deref() == Some(origin.as_str()) {
        return metadata;
    }

    warn!(
        id = %metadata.id,
        stored = ?metadata.origin,
        "wallet metadata origin is missing or stale; repairing it from the wallet store"
    );

    let patch = WalletMetadataPatch::Origin(origin.clone());
    let repaired = Database::global().wallets.patch_wallet_metadata(
        &metadata.id,
        metadata.network,
        metadata.wallet_mode,
        patch,
    );

    match repaired {
        Ok(result) => {
            metadata.origin = Some(origin);

            // the origin is part of the Cloud Backup revision, so a confirmed backup uploads again
            CLOUD_BACKUP_MANAGER.handle_wallet_metadata_update(&result.before, &result.after);
        }
        Err(error) => {
            warn!(%error, "unable to persist the repaired wallet origin; the next load retries")
        }
    }

    metadata
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// Persists a mainnet wallet with its metadata row and selects it, then switches to
    /// Testnet4, which has no wallets
    ///
    /// Leaves the stale selection in place, like a cold launch after a network change
    pub(crate) fn select_mainnet_wallet_then_switch_to_empty_network() -> WalletId {
        let database = Database::global();
        let global_config = &database.global_config;
        global_config.set_selected_network(Network::Bitcoin).expect("mainnet selects");

        let mnemonic = Mnemonic::from_str("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about").unwrap();
        let wallet = Wallet::try_new_persisted_from_mnemonic_segwit(
            WalletMetadata::preview_new(),
            mnemonic,
            None,
        )
        .expect("mainnet wallet persists");

        database.wallets.save_new_wallet_metadata(wallet.metadata.clone()).expect("row saves");
        global_config.select_wallet(wallet.id.clone()).expect("wallet selects");

        // the wallet is real on mainnet, so only the network switch can make it stale
        let mode = global_config.try_wallet_mode().unwrap();
        let on_mainnet = database.wallets.get(&wallet.id, Network::Bitcoin, mode);
        assert!(matches!(on_mainnet, Ok(Some(_))), "wallet row exists on mainnet");

        global_config.set_selected_network(Network::Testnet4).expect("network switches");
        let on_testnet = database.wallets.get_all(Network::Testnet4, mode).expect("wallets load");
        assert!(on_testnet.is_empty(), "testnet4 starts without wallets");

        wallet.id
    }

    /// Undoes [`select_mainnet_wallet_then_switch_to_empty_network`], including the wallet row,
    /// so later tests sharing the process-global database never see the orphaned wallet
    pub(crate) fn restore_mainnet_after_network_switch(id: &WalletId) {
        let database = Database::global();
        let _ = database.global_config.set_selected_network(Network::Bitcoin);
        let _ = database.global_config.clear_selected_wallet();

        // delete by id resolves against the active target, so it runs after mainnet is restored
        remove_wallet(id);
    }

    /// Removes a test wallet's keychain items, wallet files, and metadata row on the active
    /// target, which tests sharing the process-global database would otherwise see
    pub(crate) fn remove_wallet(id: &WalletId) {
        crate::keychain::Keychain::global().delete_wallet_items(id);
        let _ = delete_wallet_specific_data(id);
        let _ = Database::global().wallets.delete(id);
    }

    /// The public descriptor a hardware wallet exports for a mnemonic's native segwit account,
    /// in the multipath form Cove imports, so the private key never enters the app
    pub(crate) fn public_descriptor_export(mnemonic: &Mnemonic, network: Network) -> String {
        use cove_device::keychain::WalletSecret;

        use crate::wallet_secret::WalletSecretExt as _;

        let secret = WalletSecret::Mnemonic(mnemonic.clone());
        let descriptors = secret.into_descriptors(network, WalletAddressType::NativeSegwit);
        let external = descriptors.external.extended_descriptor.to_string();
        let multipath = external.split('#').next().unwrap().replace("/0/*", "/<0;1>/*");

        bdk_wallet::miniscript::Descriptor::<bdk_wallet::miniscript::DescriptorPublicKey>::from_str(
            &multipath,
        )
        .expect("the multipath descriptor parses")
        .to_string()
    }

    impl Wallet {
        pub(crate) fn load_for_test(id: WalletId) -> Result<Self, WalletError> {
            Self::try_load_persisted(id, Database::global().global_config.wallet_target()?)
        }

        pub(crate) fn try_new_persisted_from_mnemonic_segwit(
            metadata: WalletMetadata,
            mnemonic: Mnemonic,
            passphrase: Option<String>,
        ) -> Result<Self, WalletError> {
            builder::test_support::build_from_mnemonic(
                metadata,
                mnemonic,
                passphrase,
                WalletAddressType::NativeSegwit,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_wallet_uses_only_ephemeral_storage() {
        let metadata = WalletMetadata::preview_new();
        let bdk_paths = crate::bdk_store::BdkStore::wallet_store_artifact_paths(&metadata.id);
        let wallet_data_paths =
            crate::database::wallet_data::wallet_data_artifact_paths(&metadata.id);

        let wallet = Wallet::preview_new_wallet_with_metadata(metadata);

        assert!(!wallet.uses_persistent_storage());
        assert!(bdk_paths.iter().all(|path| !path.exists()));
        assert!(wallet_data_paths.iter().all(|path| !path.exists()));
    }

    #[test]
    fn persisted_wallet_transactions_include_saved_labels() {
        use bdk_wallet::test_utils::{ReceiveTo, receive_output};
        use bip329::{Label, TransactionRecord};
        use bitcoin::Amount;

        use crate::{database::record::Timestamps, transaction::Transaction};

        crate::test_support::ensure_tokio_runtime();
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::database::test_support::delete_database();

        let mnemonic = Mnemonic::parse_normalized(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about").unwrap();
        let metadata = WalletMetadata::preview_new();
        let mut wallet =
            Wallet::try_new_persisted_from_mnemonic_segwit(metadata.clone(), mnemonic, None)
                .expect("failed to build persisted wallet");

        let txids = (1..=3u64)
            .map(|seen_at| {
                let outpoint = receive_output(
                    &mut wallet.bdk,
                    Amount::from_sat(10_000 * seen_at),
                    ReceiveTo::Mempool(seen_at),
                );
                outpoint.txid
            })
            .collect::<Vec<_>>();

        let labels = txids.iter().enumerate().map(|(index, txid)| {
            Label::Transaction(TransactionRecord {
                ref_: *txid,
                label: Some(format!("label {index}")),
                origin: None,
            })
        });

        WalletDataDb::new_or_existing(wallet.id.clone())
            .expect("failed to open wallet data")
            .labels
            .insert_labels_with_timestamps(labels, Timestamps::now())
            .expect("failed to save labels");

        let transactions = wallet.transactions();
        let _ = crate::wallet::delete_wallet_specific_data(&metadata.id);

        assert_eq!(transactions.len(), 3);
        for (index, txid) in txids.iter().enumerate() {
            let tx =
                transactions.iter().find(|tx| tx.id().0 == *txid).expect("transaction is listed");
            let Transaction::Unconfirmed(unconfirmed) = tx else {
                panic!("transaction should be unconfirmed");
            };

            let labels = unconfirmed.labels.clone().into_vec();
            let expected = format!("label {index}");

            assert!(
                matches!(
                    labels.as_slice(),
                    [Label::Transaction(TransactionRecord { label: Some(label), .. })] if *label == expected
                ),
                "transaction {index} has labels {labels:?}"
            );
        }
    }
}
