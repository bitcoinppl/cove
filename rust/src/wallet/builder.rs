use std::sync::Arc;

use crate::database::global_config::SelectedWalletTarget;
use bdk_wallet::KeychainKind;
use bdk_wallet::bitcoin::bip32::Xpub;
use bdk_wallet::miniscript::descriptor::ShInner;
use bip39::Mnemonic;
use cove_device::keychain::{WalletSecret, WalletXprv};
use cove_types::Network;
use cove_util::result_ext::ResultExt as _;
use parking_lot::Mutex;
use pubport::formats::Format;
use tracing::{error, warn};

use crate::{
    app::reconcile::{Update, Updater},
    bdk_store::BdkStore,
    database::Database,
    keychain::Keychain,
    keys::{Descriptor, Descriptors},
    manager::cloud_backup_manager::CLOUD_BACKUP_MANAGER,
    mnemonic::MnemonicExt as _,
    tap_card::tap_signer_reader::DeriveInfo,
    wallet_identity::{
        PublicWalletIdentity, existing_origin_less_wallet_by_identity,
        existing_public_wallet_by_identity_strict,
    },
    wallet_secret::WalletSecretExt as _,
    xpub::{self, XpubError},
};

use super::{
    Wallet, WalletAddressType, WalletError, WalletStorage, delete_wallet_specific_data,
    fingerprint::Fingerprint,
    metadata,
    metadata::{
        DiscoveryState, HardwareWalletMetadata, WalletBirthday, WalletId, WalletMetadata,
        WalletType, tap_signer_birthday,
    },
};

/// Serializes public wallet imports, so one import's duplicate check and the save after it
/// finish before another import checks for duplicates
///
/// Without it, two imports of the same export can both find no match and each save a wallet
static PUBLIC_WALLET_IMPORT: Mutex<()> = Mutex::new(());

pub(crate) struct WalletBuilder {
    source: WalletSource,
}

pub(crate) enum WalletSource {
    PersistedAndSelected {
        metadata: WalletMetadata,
        mnemonic: Mnemonic,
        passphrase: Option<String>,
    },
    PersistedXprivAndSelected {
        metadata: WalletMetadata,
        xpriv: WalletXprv,
    },
    Xpub(String),
    Pubport(Box<pubport::Format>),
    TapSigner {
        tap_signer: Arc<cove_tap_card::TapSigner>,
        derive: DeriveInfo,
        backup: Option<Vec<u8>>,
        birthday: Option<WalletBirthday>,
    },
}

impl WalletBuilder {
    pub(crate) fn new(source: WalletSource) -> Self {
        Self { source }
    }

    pub(crate) fn build(self) -> Result<Wallet, WalletError> {
        match self.source {
            WalletSource::PersistedAndSelected { metadata, mnemonic, passphrase } => {
                Self::build_persisted_and_selected(
                    metadata,
                    WalletSecret::Mnemonic(mnemonic),
                    passphrase,
                )
            }
            WalletSource::PersistedXprivAndSelected { metadata, xpriv } => {
                Self::build_persisted_and_selected(metadata, WalletSecret::Xpriv(xpriv), None)
            }
            WalletSource::Xpub(xpub) => Self::build_from_xpub(xpub),
            WalletSource::Pubport(pubport) => Self::build_from_pubport(*pubport),
            WalletSource::TapSigner { tap_signer, derive, backup, birthday } => {
                Self::build_from_tap_signer(tap_signer, derive, backup, birthday)
            }
        }
    }

    pub(crate) fn build_preview(
        metadata: WalletMetadata,
        mnemonic: Mnemonic,
        passphrase: Option<String>,
    ) -> Result<Wallet, WalletError> {
        let id = metadata.id.clone();
        let network = metadata.network;

        Self::build_from_mnemonic_with_store(
            metadata,
            mnemonic,
            passphrase,
            WalletAddressType::NativeSegwit,
            BdkStore::in_memory(&id, network).map_err_str(WalletError::LoadError)?,
        )
    }

    fn build_persisted_and_selected(
        metadata: WalletMetadata,
        secret: WalletSecret,
        passphrase: Option<String>,
    ) -> Result<Wallet, WalletError> {
        let keychain = Keychain::global();
        let database = Database::global();
        let secret = secret.into_network_kind(metadata.network.into());

        let create_wallet = || -> Result<Wallet, WalletError> {
            let me = match secret.clone() {
                WalletSecret::Mnemonic(mnemonic) => Self::build_from_mnemonic(
                    metadata.clone(),
                    mnemonic,
                    passphrase,
                    WalletAddressType::NativeSegwit,
                ),
                WalletSecret::Xpriv(xpriv) => {
                    Self::build_from_xpriv(metadata.clone(), xpriv, WalletAddressType::NativeSegwit)
                }
            }?;

            let xpub = secret.xpub(me.network);
            keychain.save_wallet_secret(&me.id, secret.clone())?;
            keychain.save_wallet_xpub(&me.id, xpub)?;

            let (external_descriptor, internal_descriptor) = {
                let external_descriptor = me.bdk.public_descriptor(KeychainKind::External);
                let internal_descriptor = me.bdk.public_descriptor(KeychainKind::Internal);

                (external_descriptor.clone(), internal_descriptor.clone())
            };

            // save public descriptors in keychain too
            keychain.save_public_descriptor(&me.id, external_descriptor, internal_descriptor)?;

            // save wallet_metadata to database
            database.wallets.save_new_wallet_metadata(me.metadata.clone())?;

            // select last so no failure needs to roll back the previous selection
            database.global_config.select_wallet(me.id.clone())?;

            Ok(me)
        };

        // clean up if we fail to create the wallet
        let me = match create_wallet() {
            Ok(me) => me,
            Err(error) => {
                error!("failed to create wallet: {error}");

                keychain.delete_wallet_items(&metadata.id);

                if let Err(error) = delete_wallet_specific_data(&metadata.id) {
                    warn!("clean up failed, failed to delete wallet data: {error}");
                }

                if let Err(error) = database.wallets.delete(&metadata.id) {
                    warn!("clean up failed, failed to delete wallet: {error}");
                }

                return Err(error);
            }
        };

        Ok(me)
    }

    fn build_from_xpub(xpub: String) -> Result<Wallet, WalletError> {
        let xpub = xpub.trim();
        let hardware_export = pubport::Format::try_new_from_str(xpub)
            .map_err(Into::into)
            .map_err(WalletError::ParseXpubError);

        if let Ok(hardware_export) = hardware_export {
            return Self::new(WalletSource::Pubport(Box::new(hardware_export))).build();
        }

        // already returned if its a valid xpub
        Err(hardware_export.unwrap_err())
    }

    fn build_from_pubport(pubport: pubport::Format) -> Result<Wallet, WalletError> {
        let _import = PUBLIC_WALLET_IMPORT.lock();
        let keychain = Keychain::global();
        let database = Database::global();
        let target @ SelectedWalletTarget { network, mode } =
            database.global_config.wallet_target()?;

        let id = WalletId::new();
        let mut metadata = WalletMetadata::new_for_hardware(target, id.clone(), "", None);

        let pubport_descriptors = match pubport {
            Format::Descriptor(descriptors) => descriptors,
            Format::Json(json) => {
                let (descriptors, address_type) = preferred_json_descriptors(&json)?;

                if should_start_json_discovery(&json, address_type) {
                    metadata.discovery_state =
                        DiscoveryState::StartedJson(Arc::new((*json).into()));
                }

                descriptors
            }
            Format::Wasabi(descriptors) => descriptors,
            Format::Electrum(descriptors) => descriptors,
            Format::KeyExpression(descriptors) => descriptors,
        };

        // compute xpub and descriptors early so they're available for the upgrade path
        let descriptors: Descriptors = pubport_descriptors.into();
        metadata.address_type = address_type_from_descriptors(&descriptors)?;
        let fingerprint = descriptors.fingerprint();
        let xpub = xpub_from_descriptors(&descriptors)?;

        let incoming_identity = PublicWalletIdentity::from_descriptors(&descriptors);

        // check for existing wallet with same public identity, upgrade watch-only to cold
        if let Some(fingerprint) = fingerprint.as_ref() {
            let fingerprint: Fingerprint = (*fingerprint).into();
            metadata.master_fingerprint = Some(fingerprint.into());

            let existing = existing_public_wallet_by_identity_strict(
                &database,
                keychain,
                network,
                mode,
                fingerprint,
                &incoming_identity,
            )
            .map_err_str(WalletError::LoadError)?;

            if let Some(existing_metadata) = existing {
                return Self::upgrade_to_cold(
                    existing_metadata,
                    &metadata,
                    xpub,
                    descriptors,
                    keychain,
                    &database,
                );
            }
        } else {
            let existing = existing_origin_less_wallet_by_identity(
                &database,
                keychain,
                network,
                mode,
                &incoming_identity,
            )
            .map_err_str(WalletError::LoadError)?;

            if let Some(existing_metadata) = existing {
                return Err(WalletError::WalletAlreadyExists(existing_metadata.id));
            }
        }

        let mut store = BdkStore::try_new(&id, target).map_err_str(WalletError::LoadError)?;

        let fingerprint = fingerprint.map(|s| s.to_string());

        metadata.name = match &fingerprint {
            Some(fingerprint) => format!("Imported {}", fingerprint.to_ascii_uppercase()),
            None => "Imported XPub".to_string(),
        };

        metadata.wallet_type = match &fingerprint {
            Some(_) => WalletType::Cold,
            None => WalletType::XpubOnly,
        };

        // get origin only if its not a watch only wallet
        match metadata.wallet_type {
            WalletType::Hot | WalletType::Cold => {
                metadata.origin = descriptors.origin().ok();
            }
            _ => {}
        }

        let wallet = descriptors
            .clone()
            .into_create_params()
            .network(network.into())
            .create_wallet(&mut store.conn)
            .map_err_str(WalletError::BdkError)?;

        // save public key in keychain too
        keychain.save_wallet_xpub(&id, xpub)?;

        // save public descriptor in keychain too
        keychain.save_public_descriptor(
            &metadata.id,
            descriptors.external.extended_descriptor,
            descriptors.internal.extended_descriptor,
        )?;

        database.wallets.save_new_wallet_metadata(metadata.clone())?;
        CLOUD_BACKUP_MANAGER.handle_wallet_set_change();

        Ok(Wallet {
            id,
            metadata,
            network,
            bdk: wallet,
            storage: WalletStorage::persistent(store.conn),
        })
    }

    fn build_from_tap_signer(
        tap_signer: Arc<cove_tap_card::TapSigner>,
        derive: DeriveInfo,
        backup: Option<Vec<u8>>,
        birthday: Option<WalletBirthday>,
    ) -> Result<Wallet, WalletError> {
        let _import = PUBLIC_WALLET_IMPORT.lock();
        let keychain = Keychain::global();
        let database = Database::global();
        let target @ SelectedWalletTarget { network, mode } =
            database.global_config.wallet_target()?;
        assert!(network == derive.network);

        let id = WalletId::new();

        let mut store = BdkStore::try_new(&id, target).map_err_str(WalletError::LoadError)?;

        let descriptors = Descriptors::new_from_tap_signer(&derive)
            .map_err_str(WalletError::DescriptorKeyParseError)?;

        let fingerprint = Fingerprint::from(derive.master_fingerprint());

        // set metadata
        let mut metadata = WalletMetadata::new_for_hardware(target, id.clone(), "", None);
        metadata.name = "TAPSIGNER".to_string();
        metadata.hardware_metadata = Some(HardwareWalletMetadata::TapSigner(tap_signer));
        metadata.origin = descriptors.origin().ok();
        metadata.master_fingerprint = Some(Arc::new(fingerprint));
        metadata.wallet_type = WalletType::Cold;
        metadata.birthday = birthday.or_else(|| tap_signer_birthday(network, derive.birth_height));

        // make sure its not already imported
        check_for_duplicate_wallet(network, mode, fingerprint)?;

        let xpub =
            descriptors.external.xpub().expect("tap_signer descriptor always made with xpub");

        let wallet = descriptors
            .clone()
            .into_create_params()
            .network(network.into())
            .create_wallet(&mut store.conn)
            .map_err_str(WalletError::BdkError)?;

        // save public key in keychain too
        keychain.save_wallet_xpub(&id, xpub)?;

        // save public descriptor in keychain too
        keychain.save_public_descriptor(
            &metadata.id,
            descriptors.external.extended_descriptor,
            descriptors.internal.extended_descriptor,
        )?;

        // if theres a backup for this wallet, save it in the keychain
        if let Some(backup) = backup {
            keychain.save_tap_signer_backup(&id, backup.as_slice())?;
        }

        database.wallets.save_new_wallet_metadata(metadata.clone())?;
        CLOUD_BACKUP_MANAGER.handle_wallet_set_change();

        Ok(Wallet {
            id,
            metadata,
            network,
            bdk: wallet,
            storage: WalletStorage::persistent(store.conn),
        })
    }

    fn build_from_mnemonic(
        metadata: WalletMetadata,
        mnemonic: Mnemonic,
        passphrase: Option<String>,
        address_type: WalletAddressType,
    ) -> Result<Wallet, WalletError> {
        let id = metadata.id.clone();
        let store =
            BdkStore::try_new(&id, metadata.target()).map_err_str(WalletError::LoadError)?;

        Self::build_from_mnemonic_with_store(metadata, mnemonic, passphrase, address_type, store)
    }

    fn build_from_mnemonic_with_store(
        mut metadata: WalletMetadata,
        mnemonic: Mnemonic,
        passphrase: Option<String>,
        address_type: WalletAddressType,
        mut store: BdkStore,
    ) -> Result<Wallet, WalletError> {
        let id = metadata.id.clone();
        let network = metadata.network;

        let descriptors = mnemonic.into_descriptors(passphrase, network, address_type);
        let origin = descriptors.origin().ok();

        metadata.master_fingerprint = descriptors.fingerprint().map(|f| Arc::new(f.into()));
        metadata.origin = origin;

        let storage = store.is_in_memory();
        let wallet = descriptors
            .into_create_params()
            .network(network.into())
            .create_wallet(&mut store.conn)
            .map_err_str(WalletError::BdkError)?;

        Ok(Wallet {
            id,
            metadata,
            network,
            bdk: wallet,
            storage: if storage {
                WalletStorage::in_memory(store.conn)
            } else {
                WalletStorage::persistent(store.conn)
            },
        })
    }

    fn build_from_xpriv(
        mut metadata: WalletMetadata,
        xpriv: WalletXprv,
        address_type: WalletAddressType,
    ) -> Result<Wallet, WalletError> {
        let network = metadata.network;
        let id = metadata.id.clone();
        let mut store =
            BdkStore::try_new(&id, metadata.target()).map_err_str(WalletError::LoadError)?;
        let descriptors = WalletSecret::Xpriv(xpriv).into_descriptors(network, address_type);

        metadata.master_fingerprint =
            descriptors.fingerprint().map(|fingerprint| Arc::new(fingerprint.into()));
        metadata.origin = descriptors.origin().ok();

        let wallet = descriptors
            .into_create_params()
            .network(network.into())
            .create_wallet(&mut store.conn)
            .map_err_str(WalletError::BdkError)?;

        Ok(Wallet {
            id,
            metadata,
            network,
            bdk: wallet,
            storage: WalletStorage::persistent(store.conn),
        })
    }

    fn upgrade_to_cold(
        mut metadata: WalletMetadata,
        import_metadata: &WalletMetadata,
        xpub: Xpub,
        descriptors: Descriptors,
        keychain: &Keychain,
        database: &Database,
    ) -> Result<Wallet, WalletError> {
        if metadata.wallet_type != WalletType::WatchOnly {
            return Err(WalletError::WalletAlreadyExists(metadata.id));
        }

        let id = metadata.id.clone();
        keychain.save_wallet_xpub(&id, xpub)?;

        metadata = metadata_for_cold_upgrade(metadata, import_metadata, &descriptors);

        keychain.save_public_descriptor(
            &id,
            descriptors.external.extended_descriptor,
            descriptors.internal.extended_descriptor,
        )?;

        let target = metadata.target();
        database.wallets.update_wallet_metadata(metadata)?;
        database.global_config.select_wallet(id.clone())?;

        Updater::send_update(Update::ClearCachedWalletManager(id.clone()));
        CLOUD_BACKUP_MANAGER.handle_wallet_backup_change_and_reverify(id.clone());
        Wallet::try_load_persisted(id, target)
    }
}

fn check_for_duplicate_wallet(
    network: Network,
    mode: metadata::WalletMode,
    fingerprint: Fingerprint,
) -> Result<(), WalletError> {
    // an unreadable inventory fails the import, skipping the check could save a duplicate wallet
    let wallets = Database::global().wallets.get_all(network, mode).inspect_err(|error| {
        error!("unable to read wallets for the duplicate wallet check: {error}");
    })?;

    let duplicate = wallets.into_iter().find(|wallet| {
        wallet.master_fingerprint.as_deref().is_some_and(|existing| existing == &fingerprint)
    });

    match duplicate {
        Some(wallet) => Err(WalletError::WalletAlreadyExists(wallet.id)),
        None => Ok(()),
    }
}

fn metadata_for_cold_upgrade(
    mut existing_metadata: WalletMetadata,
    import_metadata: &WalletMetadata,
    descriptors: &Descriptors,
) -> WalletMetadata {
    existing_metadata.wallet_type = WalletType::Cold;

    // an import without a key origin must not erase the one the wallet already stores
    if let Ok(origin) = descriptors.origin() {
        existing_metadata.origin = Some(origin);
    }

    existing_metadata.address_type = import_metadata.address_type;

    if import_metadata.discovery_state != DiscoveryState::Single {
        existing_metadata.discovery_state = import_metadata.discovery_state.clone();
    }

    existing_metadata
}

/// Selects the JSON descriptor set that becomes the imported wallet
///
/// A JSON export can carry several standard account types. Cove imports the most modern
/// supported primary wallet and lets discovery scan any supported older alternates separately
fn preferred_json_descriptors(
    json: &pubport::formats::Json,
) -> Result<(pubport::descriptor::Descriptors, WalletAddressType), WalletError> {
    [
        (&json.bip84, WalletAddressType::NativeSegwit),
        (&json.bip49, WalletAddressType::WrappedSegwit),
        (&json.bip44, WalletAddressType::Legacy),
    ]
    .into_iter()
    .find_map(|(descriptors, address_type)| {
        descriptors.as_ref().map(|descriptors| (descriptors.clone(), address_type))
    })
    .ok_or_else(|| {
        WalletError::ParseXpubError(xpub::XpubError::MissingXpub(
            "No supported BIP44, BIP49, or BIP84 xpub found".to_string(),
        ))
    })
}

fn xpub_from_descriptors(descriptors: &Descriptors) -> Result<Xpub, WalletError> {
    descriptors.external.xpub().ok_or(WalletError::ParseXpubError(XpubError::InvalidDescriptor(
        xpub::DescriptorError::NoXpubInDescriptor,
    )))
}

fn address_type_from_descriptors(
    descriptors: &Descriptors,
) -> Result<WalletAddressType, WalletError> {
    let external = address_type_from_descriptor(&descriptors.external)?;
    let internal = address_type_from_descriptor(&descriptors.internal)?;

    if external != internal {
        return Err(WalletError::UnsupportedWallet(
            "external and internal descriptors use different address types".to_string(),
        ));
    }

    Ok(external)
}

fn address_type_from_descriptor(descriptor: &Descriptor) -> Result<WalletAddressType, WalletError> {
    match &descriptor.extended_descriptor {
        bdk_wallet::miniscript::Descriptor::Pkh(_) => Ok(WalletAddressType::Legacy),
        bdk_wallet::miniscript::Descriptor::Wpkh(_) => Ok(WalletAddressType::NativeSegwit),
        bdk_wallet::miniscript::Descriptor::Sh(sh) => match sh.as_inner() {
            ShInner::Wpkh(_) => Ok(WalletAddressType::WrappedSegwit),
            _ => Err(unsupported_descriptor_address_type("non-wrapped-SegWit P2SH")),
        },
        bdk_wallet::miniscript::Descriptor::Tr(_) => {
            Err(unsupported_descriptor_address_type("Taproot"))
        }
        _ => Err(unsupported_descriptor_address_type("this descriptor type")),
    }
}

fn unsupported_descriptor_address_type(name: &str) -> WalletError {
    WalletError::UnsupportedWallet(format!("{name} descriptors are not supported"))
}

/// Returns whether a JSON import needs alternate address-type discovery
///
/// Discovery only starts when the export has a supported alternate that differs from the
/// primary wallet, because the primary descriptor is synced by the main wallet
///
/// Native SegWit (`bip84`) is intentionally absent because it is the preferred primary
/// descriptor when present, not an alternate discovery target
fn should_start_json_discovery(
    json: &pubport::formats::Json,
    address_type: WalletAddressType,
) -> bool {
    [(&json.bip49, WalletAddressType::WrappedSegwit), (&json.bip44, WalletAddressType::Legacy)]
        .into_iter()
        .any(|(descriptors, type_)| descriptors.is_some() && type_ != address_type)
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) fn build_from_mnemonic(
        metadata: WalletMetadata,
        mnemonic: Mnemonic,
        passphrase: Option<String>,
        address_type: WalletAddressType,
    ) -> Result<Wallet, WalletError> {
        WalletBuilder::build_from_mnemonic(metadata, mnemonic, passphrase, address_type)
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr as _;

    use bip39::Mnemonic;
    use rand::RngExt as _;

    use super::*;
    use crate::database::test_support::RestoreWalletTarget;
    use crate::test_support::wallet_target::WalletTargetGuard;

    const BIP49_YPUB: &str = "ypub6Ww3ibxVfGzLrAH1PNcjyAWenMTbbAosGNB6VvmSEgytSER9azLDWCxoJwW7Ke7icmizBMXrzBx9979FfaHxHcrArf3zbeJJJUZPf663zsP";
    const BIP84_ZPUB: &str = "zpub6rFR7y4Q2AijBEqTUquhVz398htDFrtymD9xYYfG1m4wAcvPhXNfE3EfH1r1ADqtfSdVCToUG868RvUUkgDKf31mGDtKsAYz2oz2AGutZYs";

    fn pubport_descriptors(descriptor: &str) -> pubport::descriptor::Descriptors {
        pubport::descriptor::Descriptors::try_from_line(descriptor)
            .expect("descriptor fixture is valid")
    }

    fn descriptor_json(
        bip44: Option<pubport::descriptor::Descriptors>,
        bip49: Option<pubport::descriptor::Descriptors>,
        bip84: Option<pubport::descriptor::Descriptors>,
    ) -> pubport::formats::Json {
        pubport::formats::Json { bip44, bip49, bip84, bip86: None }
    }

    fn json_from_export(export: &str) -> pubport::formats::Json {
        let format = pubport::Format::try_new_from_str(export).expect("export fixture is valid");
        let pubport::Format::Json(json) = format else {
            panic!("Expected JSON export");
        };

        *json
    }

    fn bip44_descriptors() -> pubport::descriptor::Descriptors {
        pubport_descriptors(
            "pkh([817e7be0/44h/0h/0h]xpub6BoKN14JzSFN1T3cqe9FnrwnXGAsmbgETJyeazoa3F7aMXh4XndvVrJAYyM127FsrH8KFv5XFXDroqXNfZMfsinow7xp93ueYSpnrjBBFs4/<0;1>/*)#tdtrl3y9",
        )
    }

    fn bip49_descriptors() -> pubport::descriptor::Descriptors {
        pubport_descriptors(
            "sh(wpkh([817e7be0/49h/0h/0h]xpub6CCKAvUTNursEnaJ8k1d27LfqEUzeAx2N9wFqYE3W1xh7nqgJEBEbLSSmohwDxzsSvcsYqiQqFzRvta65Njbe5o84bF5YXHFqfSH2Dkhonm/<0;1>/*))#8llmt36x",
        )
    }

    fn bip84_descriptors() -> pubport::descriptor::Descriptors {
        pubport_descriptors(
            "wpkh([817e7be0/84h/0h/0h]xpub6CiKnWv7PPyyeb4kCwK4fidKqVjPfD9TP6MiXnzBVGZYNanNdY3mMvywcrdDc6wK82jyBSd95vsk26QujnJWPrSaPfYeyW7NyX37HHGtfQM/<0;1>/*)#60tjs4c7",
        )
    }

    fn bip86_descriptors() -> pubport::descriptor::Descriptors {
        pubport_descriptors(
            "tr([817e7be0/86h/0h/0h]xpub6CiKnWv7PPyyeb4kCwK4fidKqVjPfD9TP6MiXnzBVGZYNanNdY3mMvywcrdDc6wK82jyBSd95vsk26QujnJWPrSaPfYeyW7NyX37HHGtfQM/<0;1>/*)",
        )
    }

    fn assert_missing_supported_xpub(error: WalletError) {
        let WalletError::ParseXpubError(xpub::XpubError::MissingXpub(message)) = error else {
            panic!("expected missing xpub error");
        };

        assert_eq!(message, "No supported BIP44, BIP49, or BIP84 xpub found");
    }

    #[test]
    fn preferred_json_descriptors_uses_native_segwit_when_present() {
        let json = descriptor_json(
            Some(bip44_descriptors()),
            Some(bip49_descriptors()),
            Some(bip84_descriptors()),
        );

        let (descriptors, address_type) = preferred_json_descriptors(&json).unwrap();

        assert_eq!(address_type, WalletAddressType::NativeSegwit);
        assert!(descriptors.external.to_string().starts_with("wpkh("));
    }

    #[test]
    fn preferred_json_descriptors_falls_back_to_wrapped_segwit() {
        let json = descriptor_json(Some(bip44_descriptors()), Some(bip49_descriptors()), None);

        let (descriptors, address_type) = preferred_json_descriptors(&json).unwrap();

        assert_eq!(address_type, WalletAddressType::WrappedSegwit);
        assert!(descriptors.external.to_string().starts_with("sh(wpkh("));
    }

    #[test]
    fn preferred_json_descriptors_falls_back_to_legacy() {
        let json = descriptor_json(Some(bip44_descriptors()), None, None);

        let (descriptors, address_type) = preferred_json_descriptors(&json).unwrap();

        assert_eq!(address_type, WalletAddressType::Legacy);
        assert!(descriptors.external.to_string().starts_with("pkh("));
    }

    #[test]
    fn preferred_json_descriptors_errors_without_supported_xpub() {
        let json = descriptor_json(None, None, None);
        let error = preferred_json_descriptors(&json).unwrap_err();

        assert_missing_supported_xpub(error);
    }

    #[test]
    fn preferred_json_descriptors_rejects_bip86_only_export() {
        let json = json_from_export(
            r#"{
  "xfp": "817e7be0",
  "bip86": {
    "deriv": "m/86'/0'/0'",
    "xpub": "xpub6CiKnWv7PPyyeb4kCwK4fidKqVjPfD9TP6MiXnzBVGZYNanNdY3mMvywcrdDc6wK82jyBSd95vsk26QujnJWPrSaPfYeyW7NyX37HHGtfQM",
    "first": "bc1p5cyxnuxmeuwuvkwfem96l9z7k3d5en0fhzc3wkvsgq4wv5q3xpqsv0gz6u"
  }
}"#,
        );
        let error = preferred_json_descriptors(&json).unwrap_err();

        assert_missing_supported_xpub(error);
    }

    #[test]
    fn bare_ypub_import_selects_wrapped_segwit_descriptor() {
        let json = json_from_export(BIP49_YPUB);

        assert!(json.bip49.is_some());
        assert!(json.bip84.is_none());

        let (descriptors, address_type) = preferred_json_descriptors(&json).unwrap();

        assert_eq!(address_type, WalletAddressType::WrappedSegwit);
        assert!(descriptors.external.to_string().starts_with("sh(wpkh("));
        assert!(!should_start_json_discovery(&json, address_type));
    }

    #[test]
    fn wrapped_segwit_json_import_material_exposes_nested_xpub() {
        let json = descriptor_json(None, Some(bip49_descriptors()), None);

        let (pubport_descriptors, address_type) = preferred_json_descriptors(&json).unwrap();
        let descriptors: Descriptors = pubport_descriptors.into();

        assert_eq!(address_type, WalletAddressType::WrappedSegwit);
        assert_eq!(
            descriptors.fingerprint().map(|fingerprint| fingerprint.to_string()),
            Some("817e7be0".to_string())
        );
        assert_eq!(
            xpub_from_descriptors(&descriptors).unwrap().to_string(),
            "xpub6CCKAvUTNursEnaJ8k1d27LfqEUzeAx2N9wFqYE3W1xh7nqgJEBEbLSSmohwDxzsSvcsYqiQqFzRvta65Njbe5o84bF5YXHFqfSH2Dkhonm"
        );
    }

    #[test]
    fn converted_json_import_material_matches_pubport_for_primary_descriptors() {
        for pubport_descriptors in [bip84_descriptors(), bip44_descriptors()] {
            let descriptors: Descriptors = pubport_descriptors.clone().into();

            assert_eq!(descriptors.fingerprint(), pubport_descriptors.fingerprint());
            assert_eq!(
                xpub_from_descriptors(&descriptors).unwrap(),
                pubport_descriptors.xpub().unwrap()
            );
        }
    }

    #[test]
    fn descriptor_address_type_infers_supported_descriptor_formats() {
        for (pubport_descriptors, expected) in [
            (bip84_descriptors(), WalletAddressType::NativeSegwit),
            (bip49_descriptors(), WalletAddressType::WrappedSegwit),
            (bip44_descriptors(), WalletAddressType::Legacy),
        ] {
            let descriptors = Descriptors::from(pubport_descriptors);

            assert_eq!(address_type_from_descriptors(&descriptors).unwrap(), expected);
        }
    }

    #[test]
    fn descriptor_address_type_rejects_taproot() {
        let descriptors = Descriptors::from(bip86_descriptors());
        let error = address_type_from_descriptors(&descriptors).unwrap_err();

        assert_eq!(
            error,
            WalletError::UnsupportedWallet("Taproot descriptors are not supported".to_string())
        );
    }

    #[test]
    fn bare_zpub_import_selects_native_segwit_descriptor() {
        let json = json_from_export(BIP84_ZPUB);

        assert!(json.bip84.is_some());
        assert!(json.bip49.is_none());

        let (descriptors, address_type) = preferred_json_descriptors(&json).unwrap();

        assert_eq!(address_type, WalletAddressType::NativeSegwit);
        assert!(descriptors.external.to_string().starts_with("wpkh("));
        assert!(!should_start_json_discovery(&json, address_type));
    }

    #[test]
    fn json_discovery_starts_for_native_segwit_with_alternates() {
        let json = descriptor_json(
            Some(bip44_descriptors()),
            Some(bip49_descriptors()),
            Some(bip84_descriptors()),
        );

        let (_, address_type) = preferred_json_descriptors(&json).unwrap();

        assert_eq!(address_type, WalletAddressType::NativeSegwit);
        assert!(should_start_json_discovery(&json, address_type));
    }

    #[test]
    fn json_discovery_starts_for_wrapped_segwit_with_legacy_alternate() {
        let json = descriptor_json(Some(bip44_descriptors()), Some(bip49_descriptors()), None);

        let (_, address_type) = preferred_json_descriptors(&json).unwrap();

        assert_eq!(address_type, WalletAddressType::WrappedSegwit);
        assert!(should_start_json_discovery(&json, address_type));
    }

    #[test]
    fn json_discovery_does_not_start_for_single_native_segwit_export() {
        let json = descriptor_json(None, None, Some(bip84_descriptors()));

        let (_, address_type) = preferred_json_descriptors(&json).unwrap();

        assert_eq!(address_type, WalletAddressType::NativeSegwit);
        assert!(!should_start_json_discovery(&json, address_type));
    }

    #[test]
    fn json_discovery_does_not_start_for_wrapped_segwit_export() {
        let json = descriptor_json(None, Some(bip49_descriptors()), None);

        let (_, address_type) = preferred_json_descriptors(&json).unwrap();

        assert_eq!(address_type, WalletAddressType::WrappedSegwit);
        assert!(!should_start_json_discovery(&json, address_type));
    }

    #[test]
    fn cold_upgrade_metadata_carries_json_discovery_state() {
        let json = descriptor_json(
            Some(bip44_descriptors()),
            Some(bip49_descriptors()),
            Some(bip84_descriptors()),
        );
        let descriptors = Descriptors::from(bip84_descriptors());

        let mut existing_metadata = WalletMetadata::preview_new();
        existing_metadata.name = "Existing watch-only wallet".to_string();
        existing_metadata.wallet_type = WalletType::WatchOnly;
        existing_metadata.discovery_state = DiscoveryState::Single;
        existing_metadata.address_type = WalletAddressType::Legacy;

        let mut import_metadata = existing_metadata.clone();
        import_metadata.name = "Incoming hardware wallet".to_string();
        import_metadata.wallet_type = WalletType::Cold;
        import_metadata.address_type = WalletAddressType::NativeSegwit;
        import_metadata.discovery_state =
            DiscoveryState::StartedJson(Arc::new(json.clone().into()));

        let updated =
            metadata_for_cold_upgrade(existing_metadata.clone(), &import_metadata, &descriptors);

        assert_eq!(updated.name, existing_metadata.name);
        assert_ne!(updated.name, import_metadata.name);
        assert_eq!(updated.wallet_type, WalletType::Cold);
        assert_eq!(updated.address_type, WalletAddressType::NativeSegwit);
        assert_eq!(updated.origin, descriptors.origin().ok());

        let DiscoveryState::StartedJson(found_json) = updated.discovery_state else {
            panic!("expected JSON discovery to start after cold upgrade");
        };

        assert_eq!(found_json.as_ref().0, json);
    }

    #[test]
    fn cold_upgrade_keeps_the_stored_origin_when_the_import_has_none() {
        let descriptors = Descriptors::from(pubport_descriptors(
            "wpkh(xpub6CiKnWv7PPyyeb4kCwK4fidKqVjPfD9TP6MiXnzBVGZYNanNdY3mMvywcrdDc6wK82jyBSd95vsk26QujnJWPrSaPfYeyW7NyX37HHGtfQM/<0;1>/*)",
        ));

        assert_eq!(descriptors.origin().ok(), None, "the fixture has no key origin");

        let mut existing_metadata = WalletMetadata::preview_new();
        existing_metadata.wallet_type = WalletType::WatchOnly;
        existing_metadata.origin = Some("wpkh([817e7be0/84'/0'/0'])".to_string());

        let mut import_metadata = existing_metadata.clone();
        import_metadata.wallet_type = WalletType::Cold;

        let updated =
            metadata_for_cold_upgrade(existing_metadata.clone(), &import_metadata, &descriptors);

        assert_eq!(updated.wallet_type, WalletType::Cold);
        assert_eq!(updated.origin, existing_metadata.origin);
    }

    const BIP49_ORIGIN: &str = "sh(wpkh([817e7be0/49'/0'/0']))";

    fn import_wrapped_segwit_cold_wallet() -> Wallet {
        // cargo test shares one open database across tests, so wallets other tests left behind
        // with this fingerprint would fail the import's duplicate check
        let wallets = &Database::global().wallets;
        let main = metadata::WalletMode::Main;
        for leftover in wallets.get_all(Network::Bitcoin, main).unwrap() {
            // delete by this scope, since remove_wallet deletes from the selected one
            wallets.remove_wallet_metadata(Network::Bitcoin, main, &leftover.id).unwrap();
        }

        Database::global().global_config.set_selected_network(Network::Bitcoin).unwrap();
        Database::global().global_config.set_main_mode().unwrap();

        let export = pubport::Format::Descriptor(bip49_descriptors());
        let wallet = Wallet::try_new_persisted_from_pubport(export).unwrap();

        assert_eq!(wallet.metadata.wallet_type, WalletType::Cold);
        assert_eq!(wallet.metadata.address_type, WalletAddressType::WrappedSegwit);
        wallet
    }

    fn stored_origin(id: &WalletId) -> Option<String> {
        Database::global()
            .wallets
            .get(id, Network::Bitcoin, metadata::WalletMode::Main)
            .unwrap()
            .expect("the wallet row exists")
            .origin
    }

    #[test]
    fn wrapped_segwit_cold_import_stores_its_origin() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let _restore_target = init_import_globals();

        let wallet = import_wrapped_segwit_cold_wallet();
        let id = wallet.id.clone();
        let in_memory = wallet.metadata.origin.clone();
        let stored = stored_origin(&id);

        drop(wallet);
        crate::wallet::test_support::remove_wallet(&id);

        assert_eq!(in_memory.as_deref(), Some(BIP49_ORIGIN));
        assert_eq!(stored.as_deref(), Some(BIP49_ORIGIN));
    }

    // rows saved before wrapped segwit had an origin format are backfilled on load
    #[test]
    fn loading_a_wrapped_segwit_wallet_without_an_origin_repairs_the_stored_row() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let _restore_target = init_import_globals();

        let wallet = import_wrapped_segwit_cold_wallet();
        let id = wallet.id.clone();

        let mut origin_less = wallet.metadata.clone();
        origin_less.origin = None;
        Database::global().wallets.replace_wallet_metadata(origin_less).unwrap();
        drop(wallet);

        let loaded = Wallet::load_for_test(id.clone());
        let loaded_origin = loaded.as_ref().ok().and_then(|wallet| wallet.metadata.origin.clone());
        let stored = stored_origin(&id);

        drop(loaded);
        crate::wallet::test_support::remove_wallet(&id);

        assert_eq!(loaded_origin.as_deref(), Some(BIP49_ORIGIN));
        assert_eq!(stored.as_deref(), Some(BIP49_ORIGIN));
    }

    // a wallet switched to wrapped segwit before that type had an origin format kept its old one
    #[test]
    fn loading_a_wrapped_segwit_wallet_with_a_stale_origin_repairs_the_stored_row() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let _restore_target = init_import_globals();

        let wallet = import_wrapped_segwit_cold_wallet();
        let id = wallet.id.clone();

        let mut stale = wallet.metadata.clone();
        stale.origin = Some("wpkh([817e7be0/84'/0'/0'])".to_string());
        Database::global().wallets.replace_wallet_metadata(stale).unwrap();
        drop(wallet);

        let loaded = Wallet::load_for_test(id.clone());
        let loaded_origin = loaded.as_ref().ok().and_then(|wallet| wallet.metadata.origin.clone());
        let stored = stored_origin(&id);

        drop(loaded);
        crate::wallet::test_support::remove_wallet(&id);

        assert_eq!(loaded_origin.as_deref(), Some(BIP49_ORIGIN));
        assert_eq!(stored.as_deref(), Some(BIP49_ORIGIN));
    }

    // a hardware export can give a key origin with only a fingerprint, and rows saved before the
    // origin format dropped the empty path element hold `[817e7be0/]`
    #[test]
    fn fingerprint_only_wrapped_segwit_import_stores_an_origin_without_a_path() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let _restore_target = init_import_globals();
        Database::global().global_config.set_selected_network(Network::Bitcoin).unwrap();
        Database::global().global_config.set_main_mode().unwrap();

        let export = pubport::Format::Descriptor(pubport_descriptors(
            "sh(wpkh([817e7be0]xpub6CCKAvUTNursEnaJ8k1d27LfqEUzeAx2N9wFqYE3W1xh7nqgJEBEbLSSmohwDxzsSvcsYqiQqFzRvta65Njbe5o84bF5YXHFqfSH2Dkhonm/<0;1>/*))",
        ));
        let wallet = Wallet::try_new_persisted_from_pubport(export).unwrap();
        let id = wallet.id.clone();
        let imported = stored_origin(&id);

        let mut old_format = wallet.metadata.clone();
        old_format.origin = Some("sh(wpkh([817e7be0/]))".to_string());
        Database::global().wallets.replace_wallet_metadata(old_format).unwrap();
        drop(wallet);

        let loaded = Wallet::load_for_test(id.clone());
        let repaired = stored_origin(&id);

        drop(loaded);
        crate::wallet::test_support::remove_wallet(&id);

        assert_eq!(imported.as_deref(), Some("sh(wpkh([817e7be0]))"));
        assert_eq!(repaired.as_deref(), Some("sh(wpkh([817e7be0]))"));
    }

    // BIP49 and BIP84 spec vectors for the "abandon ... about" mnemonic, account 0
    const BIP49_TESTNET_UPUB: &str = "upub5EFU65HtV5TeiSHmZZm7FUffBGy8UKeqp7vw43jYbvZPpoVsgU93oac7Wk3u6moKegAEWtGNF8DehrnHtv21XXEMYRUocHqguyjknFHYfgY";
    const BIP84_TESTNET_VPUB: &str = "vpub5Y6cjg78GGuNLsaPhmYsiw4gYX3HoQiRBiSwDaBXKUafCt9bNwWQiitDk5VZ5BVxYnQdwoTyXSs2JHRPAgjAvtbBrf8ZhDYe2jWAqvZVnsc";

    // hold the returned guard after the global-state lock so it restores before the lock is released
    fn init_import_globals() -> RestoreWalletTarget {
        crate::test_support::ensure_tokio_runtime();
        crate::database::test_support::init_test_database();
        crate::test_support::init_test_keychain();

        RestoreWalletTarget::capture()
    }

    fn wallet_count(network: Network) -> usize {
        let mode = Database::global().global_config.wallet_target().unwrap().mode;

        Database::global().wallets.get_all(network, mode).unwrap().len()
    }

    /// Imports `key` on `network`, then removes the saved wallet so tests sharing the
    /// process-global database do not see each other's imports
    fn import_public_key(
        key: &str,
        network: Network,
    ) -> Result<(String, WalletAddressType, WalletType), WalletError> {
        Database::global().global_config.set_selected_network(network).unwrap();
        Database::global().global_config.set_main_mode().unwrap();

        let wallet = Wallet::try_new_persisted_from_xpub(key.to_string())?;
        let first_receive = wallet.bdk.peek_address(KeychainKind::External, 0).address.to_string();
        let imported = (first_receive, wallet.metadata.address_type, wallet.metadata.wallet_type);
        Database::global().wallets.delete(&wallet.id).unwrap();

        Ok(imported)
    }

    #[test]
    fn bare_slip132_public_keys_import_with_expected_type_and_first_receive_address() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let _restore_target = init_import_globals();

        for (key, network, address_type, first_receive) in [
            (
                BIP49_YPUB,
                Network::Bitcoin,
                WalletAddressType::WrappedSegwit,
                "37VucYSaXLCAsxYyAPfbSi9eh4iEcbShgf",
            ),
            (
                BIP84_ZPUB,
                Network::Bitcoin,
                WalletAddressType::NativeSegwit,
                "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu",
            ),
            (
                BIP49_TESTNET_UPUB,
                Network::Testnet,
                WalletAddressType::WrappedSegwit,
                "2Mww8dCYPUpKHofjgcXcBCEGmniw9CoaiD2",
            ),
            (
                BIP84_TESTNET_VPUB,
                Network::Testnet,
                WalletAddressType::NativeSegwit,
                "tb1q6rz28mcfaxtmd6v789l9rrlrusdprr9pqcpvkl",
            ),
            // signet shares testnet's key version bytes and address encoding
            (
                BIP49_TESTNET_UPUB,
                Network::Signet,
                WalletAddressType::WrappedSegwit,
                "2Mww8dCYPUpKHofjgcXcBCEGmniw9CoaiD2",
            ),
            (
                BIP84_TESTNET_VPUB,
                Network::Signet,
                WalletAddressType::NativeSegwit,
                "tb1q6rz28mcfaxtmd6v789l9rrlrusdprr9pqcpvkl",
            ),
        ] {
            let (address, imported_type, wallet_type) = import_public_key(key, network).unwrap();

            assert_eq!(address, first_receive, "{network:?} {key}");
            assert_eq!(imported_type, address_type, "{network:?} {key}");
            assert_eq!(wallet_type, WalletType::XpubOnly, "{network:?} {key}");
        }
    }

    // the iOS and Android file importers pass decoded file contents straight to
    // `try_new_persisted_from_xpub`, so surrounding whitespace must not change the result
    #[test]
    fn ypub_file_contents_with_surrounding_whitespace_import_as_wrapped_segwit() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let _restore_target = init_import_globals();

        for contents in
            [format!("{BIP49_YPUB}\n"), format!("{BIP49_YPUB}\r\n"), format!("  {BIP49_YPUB}\n\n")]
        {
            let (address, imported_type, wallet_type) =
                import_public_key(&contents, Network::Bitcoin).unwrap();

            assert_eq!(address, "37VucYSaXLCAsxYyAPfbSi9eh4iEcbShgf", "{contents:?}");
            assert_eq!(imported_type, WalletAddressType::WrappedSegwit, "{contents:?}");
            assert_eq!(wallet_type, WalletType::XpubOnly, "{contents:?}");
        }
    }

    #[test]
    fn slip132_public_key_for_another_network_is_rejected_without_saving_a_wallet() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let _restore_target = init_import_globals();

        for (key, network) in [
            (BIP49_YPUB, Network::Testnet),
            (BIP49_YPUB, Network::Signet),
            (BIP84_ZPUB, Network::Testnet),
            (BIP49_TESTNET_UPUB, Network::Bitcoin),
            (BIP84_TESTNET_VPUB, Network::Bitcoin),
        ] {
            Database::global().global_config.set_selected_network(network).unwrap();
            let before = wallet_count(network);

            let error = import_public_key(key, network).unwrap_err();

            assert_eq!(
                error,
                WalletError::BdkError("Key error: Invalid network kind".to_string()),
                "{network:?} {key}"
            );
            assert_eq!(wallet_count(network), before, "{network:?} {key}");
        }
    }

    #[test]
    fn corrupt_vpub_checksum_is_rejected_without_saving_a_wallet() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let _restore_target = init_import_globals();

        // last base58 character changed, which breaks the checksum
        let corrupt = format!("{}x", &BIP84_TESTNET_VPUB[..BIP84_TESTNET_VPUB.len() - 1]);
        assert_ne!(corrupt, BIP84_TESTNET_VPUB);

        Database::global().global_config.set_selected_network(Network::Testnet).unwrap();
        let before = wallet_count(Network::Testnet);

        let error = import_public_key(&corrupt, Network::Testnet).unwrap_err();

        assert!(matches!(error, WalletError::ParseXpubError(_)), "{error:?}");
        assert_eq!(wallet_count(Network::Testnet), before);
    }

    #[test]
    fn extended_private_keys_are_rejected_in_public_key_import() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let _restore_target = init_import_globals();

        // public BIP32 test vector 1 master keys, never funded
        let xprv = "xprv9s21ZrQH143K3QTDL4LXw2F7HEK3wJUD2nW2nRk4stbPy6cq3jPPqjiChkVvvNKmPGJxWUtg6LnF5kejMRNNU3TGtRBeJgk33yuGBxrMPHi";
        let tprv = "tprv8ZgxMBicQKsPd7Uf69XL1XwhmjHopUGep8GuEiJDZmbQz6o58LninorQAfcKZWARbtRtfnLcJ5MQ2AtHcQJCCRUcMRvmDUjyEmNUWwx8UbK";

        for (key, network) in [(xprv, Network::Bitcoin), (tprv, Network::Testnet)] {
            // the fixture must be a valid private key, otherwise the rejection proves nothing
            assert!(bdk_wallet::bitcoin::bip32::Xpriv::from_str(key).is_ok(), "{key}");

            Database::global().global_config.set_selected_network(network).unwrap();
            let before = wallet_count(network);

            let error = import_public_key(key, network).unwrap_err();

            assert!(matches!(error, WalletError::ParseXpubError(_)), "{network:?}: {error:?}");
            assert_eq!(wallet_count(network), before, "{network:?}");
        }
    }

    #[test]
    fn importing_a_multi_account_json_export_twice_reports_the_existing_wallet() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let _restore_target = init_import_globals();
        Database::global().global_config.set_selected_network(Network::Bitcoin).unwrap();
        Database::global().global_config.set_main_mode().unwrap();

        let export = || {
            pubport::Format::Json(Box::new(descriptor_json(
                Some(bip44_descriptors()),
                Some(bip49_descriptors()),
                Some(bip84_descriptors()),
            )))
        };

        let first = Wallet::try_new_persisted_from_pubport(export()).unwrap();
        let second = Wallet::try_new_persisted_from_pubport(export());

        // bip84 wins the preference order, so the wallet that exists is the native segwit one
        assert_eq!(first.metadata.address_type, WalletAddressType::NativeSegwit);
        assert_eq!(first.metadata.wallet_type, WalletType::Cold);
        assert_eq!(second.err(), Some(WalletError::WalletAlreadyExists(first.id.clone())));

        Database::global().wallets.delete(&first.id).unwrap();
    }

    // a Coldcard generic JSON export of the account `bip84_descriptors` describes, with its
    // legacy and wrapped segwit accounts
    const COLDCARD_GENERIC_EXPORT: &str = r#"{
  "xfp": "817E7BE0",
  "account": 0,
  "bip44": {
    "deriv": "m/44'/0'/0'",
    "xpub": "xpub6BoKN14JzSFN1T3cqe9FnrwnXGAsmbgETJyeazoa3F7aMXh4XndvVrJAYyM127FsrH8KFv5XFXDroqXNfZMfsinow7xp93ueYSpnrjBBFs4"
  },
  "bip49": {
    "deriv": "m/49'/0'/0'",
    "xpub": "xpub6CCKAvUTNursEnaJ8k1d27LfqEUzeAx2N9wFqYE3W1xh7nqgJEBEbLSSmohwDxzsSvcsYqiQqFzRvta65Njbe5o84bF5YXHFqfSH2Dkhonm"
  },
  "bip84": {
    "deriv": "m/84'/0'/0'",
    "xpub": "xpub6CiKnWv7PPyyeb4kCwK4fidKqVjPfD9TP6MiXnzBVGZYNanNdY3mMvywcrdDc6wK82jyBSd95vsk26QujnJWPrSaPfYeyW7NyX37HHGtfQM"
  }
}"#;

    /// The transactions and balance a wallet's store holds, which the transaction list and
    /// balance show
    fn stored_history(id: &WalletId) -> (Vec<bdk_wallet::bitcoin::Txid>, bdk_wallet::Balance) {
        let wallet = Wallet::load_for_test(id.clone()).expect("the wallet loads");
        let mut txids = wallet.bdk.transactions().map(|tx| tx.tx_node.txid).collect::<Vec<_>>();
        txids.sort();

        (txids, wallet.bdk.balance())
    }

    // a watch-only wallet is one whose private key is gone, such as a hot wallet whose key went
    // missing, so the test saves an imported wallet with that type and a name the user chose
    #[test]
    fn hardware_export_upgrades_the_matching_watch_only_wallet_in_place() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        let _restore_target = init_import_globals();
        let main = metadata::WalletMode::Main;

        // the import's duplicate check would match a wallet another test left with this
        // fingerprint, so start from an empty list and put the wallets back afterwards
        let _target = WalletTargetGuard::new(Network::Bitcoin, main);
        let database = Database::global();
        let keychain = Keychain::global();

        let id = {
            let export = pubport::Format::Descriptor(bip84_descriptors());
            Wallet::try_new_persisted_from_pubport(export).unwrap().id
        };

        crate::test_support::hardware_signing::fund_offline(&id, &[50_000, 25_000]);

        let mut watch_only = database.wallets.get(&id, Network::Bitcoin, main).unwrap().unwrap();
        watch_only.name = "Savings".to_string();
        watch_only.wallet_type = WalletType::WatchOnly;
        database.wallets.replace_wallet_metadata(watch_only.clone()).unwrap();

        let xpub = keychain.get_wallet_xpub(&id).unwrap();
        let public_descriptors = keychain.get_public_descriptor(&id).unwrap();
        let history = stored_history(&id);

        // the same call the add wallet screen makes with a pasted, scanned or opened export
        let upgraded_id =
            Wallet::try_new_persisted_from_xpub(COLDCARD_GENERIC_EXPORT.to_string()).map(|w| w.id);

        let wallet_count = database.wallets.get_all(Network::Bitcoin, main).unwrap().len();
        let stored = database.wallets.get(&id, Network::Bitcoin, main).unwrap().unwrap();
        let upgraded_xpub = keychain.get_wallet_xpub(&id).unwrap();
        let upgraded_public_descriptors = keychain.get_public_descriptor(&id).unwrap();
        let upgraded_history = stored_history(&id);

        assert_eq!(upgraded_id, Ok(id), "the export must upgrade the watch-only wallet");
        assert_eq!(wallet_count, 1, "the upgrade must not add a second wallet");
        assert_eq!(stored.name, "Savings");
        assert_eq!(stored.wallet_type, WalletType::Cold);
        assert_eq!(stored.address_type, WalletAddressType::NativeSegwit);
        assert_eq!(stored.master_fingerprint, watch_only.master_fingerprint);
        assert_eq!(stored.origin.as_deref(), Some("wpkh([817e7be0/84'/0'/0'])"));
        assert_eq!(stored.origin, watch_only.origin);
        assert_eq!(upgraded_xpub, xpub);
        assert_eq!(upgraded_public_descriptors, public_descriptors);
        assert_eq!(history.0.len(), 2, "the watch-only wallet starts with its history");
        assert_eq!(upgraded_history, history);

        // the export's legacy and wrapped segwit accounts are left for discovery to check
        assert_eq!(
            stored.discovery_state,
            DiscoveryState::StartedJson(Arc::new(json_from_export(COLDCARD_GENERIC_EXPORT).into()))
        );
    }

    #[test]
    fn failed_keychain_save_keeps_the_selected_wallet() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::test_support::init_test_keychain();
        crate::database::test_support::init_test_database();
        let _target = WalletTargetGuard::new(Network::Bitcoin, metadata::WalletMode::Main);
        let config = &Database::global().global_config;
        let previous = WalletId::new();
        config.select_wallet(previous.clone()).unwrap();

        let builder = WalletBuilder::new(WalletSource::PersistedAndSelected {
            metadata: crate::test_support::hot_wallet_metadata("New wallet"),
            mnemonic: Mnemonic::from_entropy(&[0; 16]).unwrap(),
            passphrase: None,
        });

        crate::test_support::shared_mock_keychain().fail_save_at(1);
        assert!(matches!(builder.build(), Err(WalletError::Keychain(_))));
        assert_eq!(config.selected_wallet(), Some(previous));
    }

    #[test]
    fn test_fingerprint() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::database::test_support::delete_database();

        let mnemonic = Mnemonic::parse_normalized(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about").unwrap();

        let metadata = WalletMetadata::preview_new();

        let wallet =
            Wallet::try_new_persisted_from_mnemonic_segwit(metadata.clone(), mnemonic, None)
                .unwrap();

        let fingerprint = wallet.metadata.master_fingerprint.as_ref().unwrap().as_lowercase();

        let _ = delete_wallet_specific_data(&metadata.id);
        assert_eq!("73c5da0a", fingerprint.as_str());
    }

    // regression for #913: a bare ypub has no key origin, so fingerprint dedup alone cannot see it
    #[test]
    fn importing_the_same_origin_less_ypub_twice_reports_the_existing_wallet() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::test_support::ensure_tokio_runtime();
        crate::test_support::init_test_keychain();
        crate::test_support::shared_mock_keychain().reset();
        crate::database::test_support::delete_database();

        // the global database handle outlives delete_database, so count relative to the start
        let wallet_count = || {
            let SelectedWalletTarget { network, mode } =
                Database::global().global_config.wallet_target().unwrap();

            Database::global().wallets.get_all(network, mode).expect("wallets load").len()
        };

        let starting_count = wallet_count();
        let first = Wallet::try_new_persisted_from_xpub(BIP49_YPUB.to_string())
            .expect("first import succeeds");

        assert_eq!(first.metadata.master_fingerprint, None);

        let second = Wallet::try_new_persisted_from_xpub(BIP49_YPUB.to_string());
        let added_count = wallet_count() - starting_count;

        crate::wallet::test_support::remove_wallet(&first.id);
        if let Ok(second) = &second {
            crate::wallet::test_support::remove_wallet(&second.id);
        }

        assert_eq!(second.err(), Some(WalletError::WalletAlreadyExists(first.id)));
        assert_eq!(added_count, 1, "a duplicate wallet was saved");
    }

    /// Signet wallets in the current mode, as the sidebar and All Wallets list them
    fn signet_wallet_ids() -> Vec<WalletId> {
        let mode = Database::global().global_config.wallet_target().unwrap().mode;
        let wallets = Database::global().wallets.get_all(Network::Signet, mode).unwrap();

        wallets.into_iter().map(|wallet| wallet.id).collect()
    }

    #[test]
    fn pasting_the_same_signet_watch_key_twice_at_once_adds_one_wallet() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::test_support::ensure_tokio_runtime();
        crate::test_support::init_test_keychain();
        let _wallets = crate::database::test_support::RestoreSignetWallets::empty();

        // a bare upub carries no fingerprint, so only its public identity can match it, while the
        // descriptor export carries one
        let mnemonic = Mnemonic::from_entropy(&rand::rng().random::<[u8; 16]>()).unwrap();
        let descriptor_export =
            crate::wallet::test_support::public_descriptor_export(&mnemonic, Network::Signet);

        // a start barrier makes the checks overlap on most runs, not all, so repeat the race
        let pastes = [
            (BIP49_TESTNET_UPUB.to_string(), WalletType::XpubOnly),
            (descriptor_export, WalletType::Cold),
        ];

        for (pasted, wallet_type) in pastes.iter().cycle().take(pastes.len() * 4) {
            // both taps check for a duplicate at the same moment, as two threads would
            let start = std::sync::Barrier::new(2);
            let (first, second) = std::thread::scope(|scope| {
                let paste = || {
                    start.wait();
                    Wallet::new_from_xpub(pasted.clone())
                };

                let first = scope.spawn(paste);
                let second = scope.spawn(paste);

                (first.join().unwrap(), second.join().unwrap())
            });

            let after = signet_wallet_ids();

            for wallet in [&first, &second].into_iter().flatten() {
                crate::wallet::test_support::remove_wallet(&wallet.id);
            }

            let (imported, rejected) = match (first, second) {
                (Ok(imported), rejected) | (rejected, Ok(imported)) => (imported, rejected),
                (Err(first), Err(second)) => panic!("neither paste imported: {first}, {second}"),
            };

            assert_eq!(imported.metadata.wallet_type, *wallet_type, "{pasted}");
            assert_eq!(
                rejected.err(),
                Some(WalletError::WalletAlreadyExists(imported.id.clone())),
                "{pasted}"
            );

            assert_eq!(after, vec![imported.id], "{pasted}");
        }
    }
}
