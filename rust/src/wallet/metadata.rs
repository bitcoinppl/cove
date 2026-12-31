use std::{
    hash::{Hash, Hasher as _},
    sync::Arc,
    time::Duration,
};

use crate::database::global_config::SelectedWalletTarget;
use derive_more::Display;
use serde::{Deserialize, Serialize};

use super::{AddressInfo, WalletAddressType, fingerprint::Fingerprint};
use crate::transaction::Unit;
use crate::{database::Database, network::Network};
use cove_tap_card::TapSigner;
use cove_util::format::NumberFormatter as _;

pub use cove_types::{BlockSizeLast, WalletId};

#[expect(
    clippy::struct_excessive_bools,
    reason = "verification and display preferences persist independently"
)]
#[derive(Debug, Clone, Serialize, Deserialize, Hash, Eq, PartialEq, uniffi::Record)]
#[uniffi::export(Eq, Hash)]
pub struct WalletMetadata {
    pub id: WalletId,
    pub name: String,
    pub color: WalletColor,
    pub verified: bool,
    pub network: Network,

    #[serde(default)]
    pub master_fingerprint: Option<Arc<Fingerprint>>,
    #[serde(default)]
    pub selected_unit: Unit,
    #[serde(default = "default_true")]
    pub sensitive_visible: bool,
    #[serde(default = "default_false")]
    pub details_expanded: bool,
    #[serde(default)]
    pub wallet_type: WalletType,
    #[serde(default)]
    pub wallet_mode: WalletMode,
    #[serde(default)]
    pub discovery_state: DiscoveryState,
    #[serde(default = "default_address_type")]
    pub address_type: WalletAddressType,
    #[serde(default)]
    pub fiat_or_btc: FiatOrBtc,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub birthday: Option<WalletBirthday>,

    /// Metadata data specific to different hardware wallets
    #[serde(default)]
    pub hardware_metadata: Option<HardwareWalletMetadata>,

    /// Show labels for transactions in the transaction list
    /// If false, we only show either `Sent` or `Received` labels
    #[serde(default = "default_true")]
    pub show_labels: bool,

    // internal only metadata, don't use in the UI
    // note: maybe better to use a separate table for this
    #[serde(default)]
    pub internal: InternalOnlyMetadata,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, Hash, Eq, PartialEq, uniffi::Record)]
#[serde(default)]
pub struct InternalOnlyMetadata {
    #[serde(default)]
    pub address_index: Option<cove_types::AddressIndex>,

    #[serde(default)]
    /// This is the last time the wallet was scanned, including full, rescan, and incremental scans
    pub last_scan_finished: Option<Duration>,

    #[serde(default)]
    pub last_height_fetched: Option<cove_types::BlockSizeLast>,

    #[serde(default)]
    /// This is the time that a full scan was completed, this should only happen once
    pub performed_full_scan_at: Option<u64>,

    // the type of store used for the wallet
    #[serde(default = "file_store_default")]
    pub store_type: StoreType,
}

impl InternalOnlyMetadata {
    pub(crate) fn reset_local_scan_state(&mut self) {
        self.address_index = None;
        self.last_scan_finished = None;
        self.last_height_fetched = None;
        self.performed_full_scan_at = None;
    }

    pub(crate) fn reset_scan_state_for_address_type_switch(&mut self) {
        self.reset_local_scan_state();
    }
}

impl WalletMetadata {
    /// The immutable location of this wallet's metadata and store
    pub(crate) fn target(&self) -> SelectedWalletTarget {
        SelectedWalletTarget { network: self.network, mode: self.wallet_mode }
    }

    pub(crate) fn clone_without_local_scan_state(&self) -> Self {
        let mut metadata = self.clone();
        metadata.internal.reset_local_scan_state();

        metadata
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum StoreType {
    #[default]
    Sqlite,
    FileStore,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum WalletBirthday {
    BlockHeight(u64),
    Timestamp(u64),
}

#[uniffi::export]
impl WalletBirthday {
    pub fn block_height_fmt(&self) -> Option<String> {
        match self {
            Self::BlockHeight(height) => Some(height.thousands_int()),
            Self::Timestamp(_) => None,
        }
    }
}

#[derive(
    Debug,
    Clone,
    Default,
    Serialize,
    Deserialize,
    Hash,
    Eq,
    PartialEq,
    strum::IntoStaticStr,
    uniffi::Enum,
)]
#[uniffi::export(Eq, Hash)]
pub enum DiscoveryState {
    #[default]
    Single,
    StartedJson(Arc<FoundJson>),
    StartedMnemonic,
    /// Discover alternate script types for an imported master extended private key
    StartedXprv,
    FoundAddressesFromJson(Vec<FoundAddress>, Arc<FoundJson>),
    FoundAddressesFromMnemonic(Vec<FoundAddress>),
    /// Alternate script types with history derived from an imported master xprv
    FoundAddressesFromXprv(Vec<FoundAddress>),
    NoneFound,
    ChoseAdressType,
}

#[derive(Debug, Clone, Serialize, Deserialize, Hash, Eq, PartialEq, uniffi::Record)]
pub struct FoundAddress {
    pub type_: WalletAddressType,
    pub first_address: String,
}

#[derive(
    Debug,
    Clone,
    Serialize,
    Deserialize,
    Hash,
    Eq,
    PartialEq,
    uniffi::Object,
    derive_more::Into,
    derive_more::From,
    derive_more::Deref,
    derive_more::AsRef,
)]
pub struct FoundJson(pub pubport::formats::Json);

#[derive(
    Debug, Clone, Copy, Default, Serialize, Deserialize, Hash, Eq, PartialEq, uniffi::Enum, Display,
)]
#[uniffi::export(Display)]
pub enum WalletType {
    #[default]
    Hot,
    Cold,
    XpubOnly,
    WatchOnly,
}

impl WalletType {
    pub(crate) fn display_name(&self) -> String {
        match self {
            Self::Hot => "Hot",
            Self::Cold => "Cold",
            Self::XpubOnly => "Xpub Only",
            Self::WatchOnly => "Watch Only",
        }
        .to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum HardwareWalletMetadata {
    TapSigner(Arc<TapSigner>),
}

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    Serialize,
    Deserialize,
    Hash,
    Eq,
    PartialEq,
    Display,
    uniffi::Enum,
    strum::EnumIter,
)]
pub enum WalletMode {
    #[default]
    Main,
    Decoy,
}

#[derive(
    Debug, Clone, Copy, Default, Serialize, Deserialize, Hash, Eq, PartialEq, uniffi::Enum,
)]
pub enum FiatOrBtc {
    #[default]
    Btc,
    Fiat,
}

impl WalletMetadata {
    fn new(
        name: impl Into<String>,
        fingerprint: Option<impl Into<Arc<Fingerprint>>>,
        target: SelectedWalletTarget,
    ) -> Self {
        let SelectedWalletTarget { network, mode: wallet_mode } = target;

        Self {
            id: WalletId::new(),
            name: name.into(),
            color: WalletColor::random(),
            master_fingerprint: fingerprint.map(Into::into),
            origin: None,
            birthday: None,
            verified: false,
            network,
            fiat_or_btc: FiatOrBtc::Btc,
            selected_unit: Unit::default(),
            sensitive_visible: true,
            details_expanded: false,
            address_type: WalletAddressType::default(),
            wallet_type: WalletType::Hot,
            wallet_mode,
            hardware_metadata: None,
            show_labels: true,
            internal: InternalOnlyMetadata::default(),
            discovery_state: DiscoveryState::default(),
        }
    }

    pub fn new_for_hardware(
        target: SelectedWalletTarget,
        id: WalletId,
        name: impl Into<String>,
        fingerprint: Option<Arc<Fingerprint>>,
    ) -> Self {
        let me = Self::new(name, fingerprint, target);

        Self { id, verified: true, wallet_type: WalletType::Cold, ..me }
    }

    pub fn new_imported_from_mnemonic(
        name: impl Into<String>,
        target: SelectedWalletTarget,
        fingerprint: impl Into<Arc<Fingerprint>>,
    ) -> Self {
        let mut me = Self::new(name, Some(fingerprint), target);
        me.discovery_state = DiscoveryState::StartedMnemonic;

        Self { verified: true, ..me }
    }

    /// Creates metadata for an imported extended-private-key wallet
    pub fn new_imported_from_xpriv(
        name: impl Into<String>,
        target: SelectedWalletTarget,
        fingerprint: impl Into<Arc<Fingerprint>>,
    ) -> Self {
        let mut me = Self::new(name, Some(fingerprint), target);
        me.discovery_state = DiscoveryState::StartedXprv;

        Self { verified: true, ..me }
    }

    /// Creates metadata for a wallet generated by Cove
    ///
    /// Cove-created wallets get a birthday because the app knows when the wallet first exists
    pub fn new_cove_created_wallet(
        target: SelectedWalletTarget,
        name: impl Into<String>,
        fingerprint: Option<impl Into<Arc<Fingerprint>>>,
    ) -> Self {
        let mut me = Self::new(name, fingerprint, target);
        me.set_creation_birthday();
        me
    }

    pub fn set_creation_birthday(&mut self) {
        self.birthday = created_wallet_birthday(self.network);
    }

    pub fn matches_fingerprint(&self, fingerprint: Fingerprint) -> bool {
        let Some(wallet_fingerprint) = self.master_fingerprint.as_ref() else { return false };
        wallet_fingerprint.as_ref() == &fingerprint
    }

    pub fn preview_new() -> Self {
        Self {
            id: WalletId::preview_new_random(),
            name: "Test Wallet".to_string(),
            master_fingerprint: Some(Arc::new(Fingerprint::default())),
            origin: None,
            birthday: None,
            color: WalletColor::random(),
            verified: false,
            network: Network::Bitcoin,
            fiat_or_btc: FiatOrBtc::Btc,
            address_type: WalletAddressType::default(),
            selected_unit: Unit::default(),
            sensitive_visible: true,
            details_expanded: false,
            hardware_metadata: None,
            wallet_type: WalletType::Hot,
            wallet_mode: WalletMode::Main,
            show_labels: true,
            internal: InternalOnlyMetadata::default(),
            discovery_state: DiscoveryState::default(),
        }
    }
}

const MAINNET_COVE_RELEASE_BIRTHDAY_HEIGHT: u64 = 947_178;

// block height at the time of the TapSigner announcement
pub(crate) const TAP_SIGNER_ANNOUNCEMENT_HEIGHT: u64 = 720_102;

pub fn created_wallet_birthday(network: Network) -> Option<WalletBirthday> {
    created_wallet_birthday_from_sources(
        network,
        cheap_current_block_height(network),
        cove_util::time::unix_timestamp_secs(),
    )
}

pub fn tap_signer_birthday(
    network: Network,
    card_birth_height: Option<u64>,
) -> Option<WalletBirthday> {
    tap_signer_birthday_from_sources(
        network,
        card_birth_height,
        cheap_current_block_height(network),
        cove_util::time::unix_timestamp_secs(),
    )
}

fn created_wallet_birthday_from_sources(
    network: Network,
    cached_block_height: Option<u64>,
    timestamp: Option<u64>,
) -> Option<WalletBirthday> {
    cached_block_height
        .map(WalletBirthday::BlockHeight)
        .or_else(|| timestamp.map(WalletBirthday::Timestamp))
        .or_else(|| mainnet_cove_release_birthday(network))
}

fn tap_signer_birthday_from_sources(
    network: Network,
    card_birth_height: Option<u64>,
    cached_block_height: Option<u64>,
    timestamp: Option<u64>,
) -> Option<WalletBirthday> {
    valid_birth_height(card_birth_height)
        .map(WalletBirthday::BlockHeight)
        .or_else(|| cached_block_height.map(WalletBirthday::BlockHeight))
        .or_else(|| timestamp.map(WalletBirthday::Timestamp))
        .or_else(|| mainnet_tap_signer_fallback_birthday(network))
}

pub fn valid_birth_height(card_birth_height: Option<u64>) -> Option<u64> {
    card_birth_height.filter(|height| *height > 0)
}

fn mainnet_cove_release_birthday(network: Network) -> Option<WalletBirthday> {
    (network == Network::Bitcoin)
        .then_some(WalletBirthday::BlockHeight(MAINNET_COVE_RELEASE_BIRTHDAY_HEIGHT))
}

fn mainnet_tap_signer_fallback_birthday(network: Network) -> Option<WalletBirthday> {
    (network == Network::Bitcoin)
        .then_some(WalletBirthday::BlockHeight(TAP_SIGNER_ANNOUNCEMENT_HEIGHT))
}

fn cheap_current_block_height(network: Network) -> Option<u64> {
    Database::global()
        .global_cache
        .get_block_height(network)
        .ok()?
        .map(|height| height.block_height)
}

impl InternalOnlyMetadata {
    pub fn last_seen_address_index(&self, addreses: &[AddressInfo]) -> Option<usize> {
        let address_index = self.address_index.as_ref()?;
        let address_list_hash = cove_util::calculate_hash(addreses);

        // different address list, return none
        if address_index.address_list_hash != address_list_hash {
            return None;
        }

        Some(address_index.last_seen_index as usize)
    }
}

impl HardwareWalletMetadata {
    pub const fn is_tap_signer(&self) -> bool {
        matches!(self, Self::TapSigner(_))
    }
}

#[derive(Debug, Copy, Clone, Serialize, Deserialize, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum WalletColor {
    Red,
    Blue,
    Green,
    Yellow,
    Orange,
    Purple,
    Pink,
    CoolGray,
    Custom { r: u8, g: u8, b: u8 },

    // prefixed with W to avoid conflicts with swift asset color name
    WAlmostGray,
    WAlmostWhite,
    WBeige,
    WPastelBlue,
    WPastelNavy,
    WPastelRed,
    WPastelYellow,
    WLightMint,
    WPastelTeal,
    WLightPastelYellow,
}

impl WalletColor {
    pub fn defaults() -> Vec<Self> {
        vec![
            Self::WBeige,
            Self::WPastelBlue,
            Self::WPastelNavy,
            Self::WPastelRed,
            Self::WPastelYellow,
            Self::WPastelTeal,
            Self::Blue,
            Self::Green,
            Self::Orange,
            Self::Purple,
        ]
    }

    pub fn random() -> Self {
        let options = Self::defaults();

        use rand::RngExt;
        let random_index = rand::rng().random_range(0..options.len());
        options[random_index]
    }
}

#[uniffi::export]
fn default_wallet_colors() -> Vec<WalletColor> {
    WalletColor::defaults()
}

const fn default_true() -> bool {
    true
}

const fn default_false() -> bool {
    false
}

fn default_address_type() -> WalletAddressType {
    Default::default()
}

#[uniffi::export]
impl WalletMetadata {
    fn is_equal(&self, other: WalletMetadata) -> bool {
        self == &other
    }

    #[uniffi::method(name = "stableHash")]
    fn stable_hash(&self) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.hash(&mut hasher);
        hasher.finish()
    }

    /// Identity line shown above the wallet name: the TAPSIGNER card ident for TAPSIGNER
    /// wallets, otherwise the uppercase master fingerprint
    pub fn ident_or_fingerprint(&self) -> String {
        if let Some(HardwareWalletMetadata::TapSigner(tap_signer)) = &self.hardware_metadata {
            return tap_signer.full_card_ident();
        }

        match &self.master_fingerprint {
            Some(fingerprint) => fingerprint.as_uppercase(),
            None => "No Fingerprint".to_string(),
        }
    }
}

#[uniffi::export]
fn wallet_metadata_preview() -> WalletMetadata {
    WalletMetadata::preview_new()
}

const fn file_store_default() -> StoreType {
    StoreType::FileStore
}

#[uniffi::export]
impl HardwareWalletMetadata {
    #[uniffi::method(name = "isTapSigner")]
    fn ffi_is_tap_signer(&self) -> bool {
        self.is_tap_signer()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_birthday_deserializes_to_none() {
        let metadata = WalletMetadata::preview_new();
        let mut value = serde_json::to_value(metadata).unwrap();
        value.as_object_mut().unwrap().remove("birthday");

        let deserialized: WalletMetadata = serde_json::from_value(value).unwrap();

        assert_eq!(deserialized.birthday, None);
    }

    #[test]
    fn birthday_round_trips() {
        for birthday in
            [WalletBirthday::BlockHeight(800_000), WalletBirthday::Timestamp(1_700_000_000)]
        {
            let mut metadata = WalletMetadata::preview_new();
            metadata.birthday = Some(birthday);

            let deserialized: WalletMetadata =
                serde_json::from_value(serde_json::to_value(metadata).unwrap()).unwrap();

            assert_eq!(deserialized.birthday, Some(birthday));
        }
    }

    #[test]
    fn wallet_birthday_block_height_formats_with_grouping() {
        assert_eq!(WalletBirthday::BlockHeight(0).block_height_fmt(), Some("0".to_string()));
        assert_eq!(WalletBirthday::BlockHeight(1).block_height_fmt(), Some("1".to_string()));
        assert_eq!(
            WalletBirthday::BlockHeight(1_000_000).block_height_fmt(),
            Some("1,000,000".to_string())
        );
        assert_eq!(WalletBirthday::Timestamp(1_700_000_000).block_height_fmt(), None);
    }

    #[test]
    fn zero_tap_signer_birth_height_is_ignored() {
        assert_eq!(valid_birth_height(Some(0)), None);
        assert_eq!(valid_birth_height(Some(700_553)), Some(700_553));
    }

    #[test]
    fn tap_signer_birthday_prefers_valid_card_birth_height() {
        let birthday = tap_signer_birthday_from_sources(
            Network::Bitcoin,
            Some(700_553),
            Some(800_000),
            Some(1_700_000_000),
        );

        assert_eq!(birthday, Some(WalletBirthday::BlockHeight(700_553)));
    }

    #[test]
    fn tap_signer_birthday_ignores_zero_card_birth_height() {
        let birthday = tap_signer_birthday_from_sources(
            Network::Bitcoin,
            Some(0),
            Some(800_000),
            Some(1_700_000_000),
        );

        assert_eq!(birthday, Some(WalletBirthday::BlockHeight(800_000)));
    }

    #[test]
    fn tap_signer_birthday_uses_mainnet_release_fallback() {
        let birthday = tap_signer_birthday_from_sources(Network::Bitcoin, None, None, None);

        assert_eq!(birthday, Some(WalletBirthday::BlockHeight(TAP_SIGNER_ANNOUNCEMENT_HEIGHT)));
    }

    #[test]
    fn tap_signer_birthday_has_no_non_mainnet_release_fallback() {
        let birthday = tap_signer_birthday_from_sources(Network::Signet, None, None, None);

        assert_eq!(birthday, None);
    }

    #[test]
    fn cove_created_birthday_uses_mainnet_release_fallback() {
        let birthday = created_wallet_birthday_from_sources(Network::Bitcoin, None, None);

        assert_eq!(
            birthday,
            Some(WalletBirthday::BlockHeight(MAINNET_COVE_RELEASE_BIRTHDAY_HEIGHT))
        );
    }

    #[test]
    fn address_type_reset_clears_all_scan_metadata_fields() {
        let mut metadata = InternalOnlyMetadata {
            address_index: Some(cove_types::AddressIndex {
                last_seen_index: 4,
                address_list_hash: 2,
            }),
            last_scan_finished: Some(Duration::from_secs(10)),
            last_height_fetched: Some(BlockSizeLast {
                block_height: 1,
                last_seen: Duration::from_secs(20),
            }),
            performed_full_scan_at: Some(30),
            store_type: StoreType::FileStore,
        };

        metadata.reset_scan_state_for_address_type_switch();

        assert_eq!(metadata.address_index, None);
        assert_eq!(metadata.last_scan_finished, None);
        assert_eq!(metadata.last_height_fetched, None);
        assert_eq!(metadata.performed_full_scan_at, None);
        assert_eq!(metadata.store_type, StoreType::FileStore);
    }

    #[test]
    fn backup_metadata_clone_clears_local_scan_state_without_mutating_original() {
        let mut metadata = WalletMetadata::preview_new();
        metadata.internal.address_index =
            Some(cove_types::AddressIndex { last_seen_index: 4, address_list_hash: 2 });
        metadata.internal.last_scan_finished = Some(Duration::from_secs(10));
        metadata.internal.last_height_fetched =
            Some(BlockSizeLast { block_height: 1, last_seen: Duration::from_secs(20) });
        metadata.internal.performed_full_scan_at = Some(30);
        metadata.internal.store_type = StoreType::FileStore;

        let sanitized = metadata.clone_without_local_scan_state();

        assert_eq!(sanitized.internal.address_index, None);
        assert_eq!(sanitized.internal.last_scan_finished, None);
        assert_eq!(sanitized.internal.last_height_fetched, None);
        assert_eq!(sanitized.internal.performed_full_scan_at, None);
        assert_eq!(sanitized.internal.store_type, StoreType::FileStore);
        assert_eq!(metadata.internal.performed_full_scan_at, Some(30));
    }
}
