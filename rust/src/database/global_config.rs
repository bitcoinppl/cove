use std::{collections::BTreeMap, sync::Arc};

use parking_lot::Mutex;
use redb::{ReadableTable as _, TableDefinition, TableHandle as _};
use tracing::warn;

use crate::{
    app::reconcile::{Update, Updater},
    auth::{
        AuthType,
        trick_pin::{PinHash, SavedPin, TrickPin},
    },
    color_scheme::ColorSchemeSelection,
    custom_block_explorer::{
        BlockExplorerOption, CustomBlockExplorerError, CustomBlockExplorerTemplate, PREVIEW_TXID,
        effective_transaction_url,
    },
    fiat::FiatCurrency,
    manager::{auth_manager::DuplicateTrickPin, wallet_manager::payjoin::PayjoinFeeHelp},
    network::Network,
    node::Node,
    tor::TorSettings,
    wallet::metadata::{WalletId, WalletMode},
};

use super::{Error, error::SerdeError, read_health};
use crate::string_config_accessor;
use cove_util::json::JsonDecodeError;
use cove_util::result_ext::ResultExt as _;

pub const TABLE: TableDefinition<&'static str, String> = TableDefinition::new("global_config");

type Result<T, E = Error> = std::result::Result<T, E>;

// the saved trick PIN notice values, spelled out so renaming the Rust type never changes them
const TRICK_PIN_NOTICE_DECOY: &str = "decoy";
const TRICK_PIN_NOTICE_WIPE_DATA: &str = "wipe_data";
const TRICK_PIN_NOTICE_BOTH: &str = "decoy_and_wipe_data";

#[derive(Debug, Clone, Copy, uniffi::Enum)]
pub enum GlobalConfigKey {
    SelectedWalletId,
    SelectedNetwork,
    SelectedFiatCurrency,
    SelectedNode(Network),
    ColorScheme,
    AuthType,
    HashedPinCode,
    WipeDataPin,
    DecoyPin,
    InDecoyMode,
    MainSelectedWalletId,
    DecoySelectedWalletId,
    OnboardingProgress,
    CustomBlockExplorer(Network),
    TrickPinNotice,
    PayjoinFeeHelp,
    TorSettings,
    OhttpRelayUrl,
    OhttpRelayUrls,
}

impl From<GlobalConfigKey> for &'static str {
    fn from(key: GlobalConfigKey) -> Self {
        match key {
            GlobalConfigKey::SelectedWalletId => "selected_wallet_id",
            GlobalConfigKey::SelectedNetwork => "selected_network",
            GlobalConfigKey::SelectedFiatCurrency => "selected_fiat_currency",
            GlobalConfigKey::SelectedNode(Network::Bitcoin) => "selected_node_bitcoin",
            GlobalConfigKey::SelectedNode(Network::Testnet) => "selected_node_testnet",
            GlobalConfigKey::SelectedNode(Network::Testnet4) => "selected_node_testnet4",
            GlobalConfigKey::SelectedNode(Network::Signet) => "selected_node_signet",
            GlobalConfigKey::ColorScheme => "color_scheme",
            GlobalConfigKey::AuthType => "auth_type",
            GlobalConfigKey::HashedPinCode => "hashed_pin_code",
            GlobalConfigKey::WipeDataPin => "wipe_data_pin",
            GlobalConfigKey::DecoyPin => "decoy_pin",
            GlobalConfigKey::InDecoyMode => "in_decoy_mode",
            GlobalConfigKey::MainSelectedWalletId => "main_selected_wallet_id",
            GlobalConfigKey::DecoySelectedWalletId => "decoy_selected_wallet_id",
            GlobalConfigKey::OnboardingProgress => "onboarding_progress",
            GlobalConfigKey::CustomBlockExplorer(Network::Bitcoin) => {
                "custom_block_explorer_bitcoin"
            }
            GlobalConfigKey::CustomBlockExplorer(Network::Testnet) => {
                "custom_block_explorer_testnet"
            }
            GlobalConfigKey::CustomBlockExplorer(Network::Testnet4) => {
                "custom_block_explorer_testnet4"
            }
            GlobalConfigKey::CustomBlockExplorer(Network::Signet) => "custom_block_explorer_signet",
            GlobalConfigKey::TrickPinNotice => "trick_pin_notice",
            GlobalConfigKey::PayjoinFeeHelp => "payjoin_fee_help",
            GlobalConfigKey::TorSettings => "tor_settings",
            GlobalConfigKey::OhttpRelayUrl => "ohttp_relay_url",
            GlobalConfigKey::OhttpRelayUrls => "ohttp_relay_urls",
        }
    }
}

// the name a warning gives a setting; the PIN and decoy keys share neutral names, so the text
// never tells decoy mode apart
impl std::fmt::Display for GlobalConfigKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SelectedWalletId | Self::MainSelectedWalletId | Self::DecoySelectedWalletId => {
                write!(f, "selected wallet")
            }
            Self::SelectedNetwork => write!(f, "network"),
            Self::SelectedFiatCurrency => write!(f, "currency"),
            Self::SelectedNode(network) => write!(f, "{network} node"),
            Self::ColorScheme => write!(f, "appearance"),
            Self::AuthType | Self::InDecoyMode => write!(f, "app lock"),
            Self::HashedPinCode | Self::WipeDataPin | Self::DecoyPin | Self::TrickPinNotice => {
                write!(f, "PIN")
            }
            Self::OnboardingProgress => write!(f, "onboarding progress"),
            Self::CustomBlockExplorer(network) => write!(f, "{network} block explorer"),
            Self::PayjoinFeeHelp => write!(f, "Payjoin fee help"),
            Self::TorSettings => write!(f, "Tor"),
            Self::OhttpRelayUrl | Self::OhttpRelayUrls => write!(f, "Payjoin relay"),
        }
    }
}

#[derive(Debug, Clone, uniffi::Object)]
pub struct GlobalConfigTable {
    db: Arc<redb::Database>,
    selections: Arc<Mutex<BTreeMap<Network, Arc<()>>>>,
}

/// A node choice that may still be checking its connection on another screen
pub(crate) struct PendingNodeSelection {
    pub(crate) node: Node,
    ticket: Arc<()>,
}

/// A newer choice supersedes even a check for the same node
pub(crate) enum NodeSaveOutcome {
    Saved,
    Superseded,
}

impl GlobalConfigTable {
    pub fn new(db: Arc<redb::Database>, write_txn: &redb::WriteTransaction) -> Self {
        // create table if it doesn't exist
        write_txn.open_table(TABLE).expect("failed to create table");

        Self { db, selections: Arc::default() }
    }

    /// Claim the network before reading its saved trust or starting a connection
    pub(crate) fn begin_node_selection(&self, node: Node) -> PendingNodeSelection {
        let ticket = Arc::new(());
        self.selections.lock().insert(node.network, ticket.clone());
        PendingNodeSelection { node, ticket }
    }

    /// Commit only the latest choice, including across distinct selector instances
    pub(crate) fn finish_node_selection(
        &self,
        pending: PendingNodeSelection,
    ) -> Result<NodeSaveOutcome> {
        let mut selections = self.selections.lock();
        let network = pending.node.network;

        if !selections.get(&network).is_some_and(|ticket| Arc::ptr_eq(ticket, &pending.ticket)) {
            return Ok(NodeSaveOutcome::Superseded);
        }

        selections.remove(&network);
        self.write_selected_node(&pending.node)?;

        Ok(NodeSaveOutcome::Saved)
    }

    fn write_selected_node(&self, node: &Node) -> Result<()> {
        let node_json = serde_json::to_string(node).map_err_str(SerdeError::SerializationError)?;
        self.set(GlobalConfigKey::SelectedNode(node.network), node_json)?;
        Updater::send_update(Update::SelectedNodeChanged(node.clone()));

        Ok(())
    }
}

impl From<TrickPin> for GlobalConfigKey {
    fn from(pin: TrickPin) -> Self {
        match pin {
            TrickPin::Decoy => Self::DecoyPin,
            TrickPin::WipeData => Self::WipeDataPin,
        }
    }
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Error, thiserror::Error)]
#[uniffi::export(Display)]
pub enum GlobalConfigTableError {
    #[error("failed to save global config: {0}")]
    Save(String),

    #[error("failed to get global config: {0}")]
    Read(String),

    #[error("pin code must be hashed before saving")]
    PinCodeMustBeHashed,

    #[error("invalid custom block explorer: {0}")]
    InvalidCustomBlockExplorer(String),

    #[error("invalid OHTTP relay URL: {0}")]
    InvalidOhttpRelayUrl(String),
}

impl From<CustomBlockExplorerError> for GlobalConfigTableError {
    fn from(error: CustomBlockExplorerError) -> Self {
        Self::InvalidCustomBlockExplorer(error.to_string())
    }
}

impl GlobalConfigTable {
    string_config_accessor!(
        pub auth_type,
        GlobalConfigKey::AuthType,
        AuthType
    );

    string_config_accessor!(
        pub color_scheme,
        GlobalConfigKey::ColorScheme,
        ColorSchemeSelection,
        Update::ColorSchemeChanged
    );

    string_config_accessor!(
        pub fiat_currency,
        GlobalConfigKey::SelectedFiatCurrency,
        FiatCurrency,
        Update::FiatCurrencyChanged
    );

    string_config_accessor!(
        pub payjoin_fee_help,
        GlobalConfigKey::PayjoinFeeHelp,
        PayjoinFeeHelp,
        Update::PayjoinFeeHelpChanged
    );

    string_config_accessor!(priv_hashed_pin_code, GlobalConfigKey::HashedPinCode, String);
}

impl GlobalConfigTable {
    /// Save a PIN hash together with the lock type that turns it on, in one commit
    ///
    /// A PIN saved without the lock type it needs would be accepted by the export prompt while
    /// the app still opens without one
    pub(crate) fn set_hashed_pin_code_and_auth_type(
        &self,
        hashed_pin_code: String,
        auth_type: AuthType,
    ) -> Result<()> {
        Self::ensure_hashed(&hashed_pin_code)?;

        let write_txn = self.db.begin_write().map_err_str(Error::DatabaseAccess)?;

        {
            let mut table = write_txn.open_table(TABLE).map_err_str(Error::TableAccess)?;
            let pin_key: &str = GlobalConfigKey::HashedPinCode.into();
            let auth_key: &str = GlobalConfigKey::AuthType.into();
            table.insert(pin_key, hashed_pin_code).map_err_str(GlobalConfigTableError::Save)?;
            table
                .insert(auth_key, auth_type.to_string())
                .map_err_str(GlobalConfigTableError::Save)?;
        }

        write_txn.commit().map_err_str(Error::DatabaseAccess)?;
        Updater::send_update(Update::DatabaseUpdated);

        Ok(())
    }

    fn ensure_hashed(hashed_pin_code: &str) -> Result<()> {
        // a raw PIN is at most six digits, so anything that short was never hashed
        if hashed_pin_code.len() <= 6 {
            return Err(GlobalConfigTableError::PinCodeMustBeHashed.into());
        }

        Ok(())
    }

    /// Switch to decoy mode and restore its selected wallet atomically
    pub fn set_decoy_mode(&self) -> Result<bool> {
        self.set_wallet_mode(WalletMode::Decoy)
    }

    /// Switch to main mode and restore its selected wallet atomically
    pub fn set_main_mode(&self) -> Result<bool> {
        self.set_wallet_mode(WalletMode::Main)
    }

    fn set_wallet_mode(&self, mode: WalletMode) -> Result<bool> {
        let _portfolio = crate::manager::portfolio_manager::PortfolioBarrier::enter();
        let write_txn = self.db.begin_write().map_err_str(Error::DatabaseAccess)?;

        // opening a missing table for writing would recreate it with no PIN or mode settings
        if !write_txn.list_tables()?.any(|table| table.name() == TABLE.name()) {
            return Err(GlobalConfigTableError::Read("missing app configuration".into()).into());
        }

        {
            let mut table = write_txn.open_table(TABLE).map_err_str(Error::TableAccess)?;
            let mode_key: &str = GlobalConfigKey::InDecoyMode.into();
            let current =
                table.get(mode_key).map_err_str(GlobalConfigTableError::Read)?.map(|v| v.value());
            let current = parse_mode(current.as_deref());
            if matches!(current, Ok(saved) if saved == mode) {
                return Ok(false);
            }

            let (source_key, target_key) = match mode {
                WalletMode::Decoy => {
                    (GlobalConfigKey::MainSelectedWalletId, GlobalConfigKey::DecoySelectedWalletId)
                }

                WalletMode::Main => {
                    (GlobalConfigKey::DecoySelectedWalletId, GlobalConfigKey::MainSelectedWalletId)
                }
            };

            let mut copy_selection = |from: GlobalConfigKey, to: GlobalConfigKey| -> Result<()> {
                let from: &str = from.into();
                let to: &str = to.into();
                let selected =
                    table.get(from).map_err_str(GlobalConfigTableError::Read)?.map(|v| v.value());

                match selected {
                    Some(value) => {
                        table.insert(to, value).map_err_str(GlobalConfigTableError::Save)?;
                    }

                    None => {
                        table.remove(to).map_err_str(GlobalConfigTableError::Save)?;
                    }
                }

                Ok(())
            };

            // a malformed mode leaves the live selection untrusted in both directions
            if current.is_ok() {
                copy_selection(GlobalConfigKey::SelectedWalletId, source_key)?;
            }

            copy_selection(target_key, GlobalConfigKey::SelectedWalletId)?;

            table
                .insert(mode_key, (mode == WalletMode::Decoy).to_string())
                .map_err_str(GlobalConfigTableError::Save)?;
        }

        write_txn.commit().map_err_str(Error::DatabaseAccess)?;
        Updater::send_update(Update::DatabaseUpdated);

        Ok(true)
    }

    /// Drop every selection that still points at a wallet that no longer exists
    ///
    /// Main and decoy selections are only rewritten on a mode switch, so a deleted
    /// wallet would otherwise be re-selected the next time the mode changes
    pub(crate) fn forget_wallet(&self, wallet_id: &WalletId) -> Result<()> {
        let keys = [
            GlobalConfigKey::SelectedWalletId,
            GlobalConfigKey::MainSelectedWalletId,
            GlobalConfigKey::DecoySelectedWalletId,
        ];
        let write_txn = self.db.begin_write().map_err_str(Error::DatabaseAccess)?;

        let removed_any = {
            let mut table = write_txn.open_table(TABLE).map_err_str(Error::TableAccess)?;
            let mut removed_any = false;

            for key in keys {
                let key: &str = key.into();
                let selects_wallet = table
                    .get(key)
                    .map_err_str(GlobalConfigTableError::Read)?
                    .is_some_and(|value| value.value() == wallet_id.as_str());
                if !selects_wallet {
                    continue;
                }

                table.remove(key).map_err_str(GlobalConfigTableError::Save)?;
                removed_any = true;
            }

            removed_any
        };

        if !removed_any {
            write_txn.abort().map_err_str(Error::DatabaseAccess)?;
            return Ok(());
        }

        write_txn.commit().map_err_str(Error::DatabaseAccess)?;
        Updater::send_update(Update::DatabaseUpdated);

        Ok(())
    }

    pub(crate) fn custom_block_explorer_transaction_url(
        &self,
        network: Network,
        txid: String,
    ) -> String {
        let stored_template = self.stored_custom_block_explorer(network);

        effective_transaction_url(network, stored_template.as_deref(), txid)
    }

    /// The raw stored custom block explorer template, or None when unset or unreadable
    fn stored_custom_block_explorer(&self, network: Network) -> Option<String> {
        let read = format!("custom block explorer for {network}");
        read_health::observe(read, self.get(GlobalConfigKey::CustomBlockExplorer(network)))
            .flatten()
    }

    /// The saved Tor setting, `None` when it was never set
    ///
    /// A read or parse failure stays an error instead of falling back to off, because the
    /// caller must block connections rather than guess that Tor is off
    pub(crate) fn tor_settings(&self) -> Result<Option<TorSettings>> {
        let Some(json) = self.get(GlobalConfigKey::TorSettings)? else { return Ok(None) };

        let settings = TorSettings::from_json(&json).map_err_str(GlobalConfigTableError::Read)?;

        Ok(Some(settings))
    }

    pub(crate) fn set_tor_settings(&self, settings: &TorSettings) -> Result<()> {
        self.set(GlobalConfigKey::TorSettings, settings.to_json())
    }

    /// Returns the configured node for `network`, independent of the globally selected network
    pub(crate) fn selected_node_for_network(&self, network: Network) -> Node {
        let selected_node_key = GlobalConfigKey::SelectedNode(network);
        let read = format!("selected node for {network}");
        let Some(node_json) = read_health::observe(read, self.get(selected_node_key)).flatten()
        else {
            return Node::default(network);
        };

        // a separate label, so a readable but unparseable node does not flap between states. the
        // JSON holds a user-entered node URL, so a parse failure keeps only its position
        let parse = format!("selected node JSON for {network}");
        let node = serde_json::from_str::<Node>(&node_json).map_err(JsonDecodeError::from);
        let Some(node) = read_health::observe(parse, node) else {
            return Node::default(network);
        };

        if node.network != network {
            warn!("ignoring selected node with network {} stored for {}", node.network, network);

            return Node::default(network);
        }

        node
    }

    pub(crate) fn saved_ohttp_relays(&self) -> Result<Vec<url::Url>> {
        let urls = match self.get(GlobalConfigKey::OhttpRelayUrls)? {
            Some(json) => serde_json::from_str::<Vec<String>>(&json)
                .map_err_str(SerdeError::DeserializationError)?,

            None => self.get(GlobalConfigKey::OhttpRelayUrl)?.into_iter().collect(),
        };

        Self::canonical_relays(urls)
    }

    fn canonical_relays(urls: Vec<String>) -> Result<Vec<url::Url>> {
        let mut relays = Vec::with_capacity(urls.len());
        for url in urls {
            let relay = Self::parse_ohttp_relay_url(url.trim())?;
            if !relays.contains(&relay) {
                relays.push(relay);
            }
        }

        Ok(relays)
    }

    pub(crate) fn parse_ohttp_relay_url(url: &str) -> Result<url::Url, GlobalConfigTableError> {
        let parsed =
            url::Url::parse(url).map_err_str(GlobalConfigTableError::InvalidOhttpRelayUrl)?;
        if parsed.scheme() != "https" {
            return Err(GlobalConfigTableError::InvalidOhttpRelayUrl(
                "relay URL must use HTTPS".to_string(),
            ));
        }

        // payjoin joins an absolute directory path for both POST and poll
        if parsed.path() != "/"
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(GlobalConfigTableError::InvalidOhttpRelayUrl(
                "use only the HTTPS relay host and optional port".to_string(),
            ));
        }

        Ok(parsed)
    }
}

#[uniffi::export]
impl GlobalConfigTable {
    pub fn select_wallet(&self, id: WalletId) -> Result<()> {
        self.set(GlobalConfigKey::SelectedWalletId, id.to_string())?;

        Ok(())
    }

    pub fn selected_wallet(&self) -> Option<WalletId> {
        let id =
            read_health::observe("selected wallet", self.get(GlobalConfigKey::SelectedWalletId))
                .flatten()?;

        let wallet_id = WalletId::from(id);

        Some(wallet_id)
    }

    pub fn clear_selected_wallet(&self) -> Result<()> {
        self.delete(GlobalConfigKey::SelectedWalletId)?;

        Ok(())
    }

    pub fn selected_network(&self) -> Network {
        let network =
            read_health::observe("selected network", self.get(GlobalConfigKey::SelectedNetwork))
                .flatten()
                .unwrap_or_else(|| "bitcoin".to_string());

        if let Ok(network) = Network::try_from(network.as_str()) {
            network
        } else {
            warn!("stored selected network is not a known network, resetting it to bitcoin");
            self.set_selected_network(Network::Bitcoin)
                .expect("failed to set network, please report this bug");

            Network::Bitcoin
        }
    }

    pub fn set_selected_network(&self, network: Network) -> Result<()> {
        let _portfolio = crate::manager::portfolio_manager::PortfolioBarrier::enter();
        self.write_setting(GlobalConfigKey::SelectedNetwork, network.to_string())?;
        Updater::send_update(Update::SelectedNetworkChanged(network));

        Ok(())
    }

    pub fn is_in_main_mode(&self) -> bool {
        matches!(self.try_wallet_mode(), Ok(WalletMode::Main))
    }

    /// Read the authenticated wallet selection without substituting another mode on failure
    pub fn wallet_mode(&self) -> Result<WalletMode> {
        self.try_wallet_mode()
    }

    pub(crate) fn try_wallet_mode(&self) -> Result<WalletMode> {
        parse_mode(self.get(GlobalConfigKey::InDecoyMode)?.as_deref())
    }

    /// Hide main-only controls when the mode is unreadable
    pub fn is_in_decoy_mode(&self) -> bool {
        !self.is_in_main_mode()
    }

    /// The trick PINs an unlock turned off for matching the app PIN, until the user dismisses
    /// the notice
    pub fn trick_pin_notice(&self) -> Option<DuplicateTrickPin> {
        let value =
            read_health::observe("PIN", self.get(GlobalConfigKey::TrickPinNotice)).flatten()?;

        let notice = match value.as_str() {
            TRICK_PIN_NOTICE_DECOY => DuplicateTrickPin::Decoy,
            TRICK_PIN_NOTICE_WIPE_DATA => DuplicateTrickPin::WipeData,
            TRICK_PIN_NOTICE_BOTH => DuplicateTrickPin::DecoyAndWipeData,
            unknown => {
                warn!("ignoring unknown trick PIN notice {unknown}");
                return None;
            }
        };

        Some(notice)
    }

    /// Saves the trick PIN notice, or removes it when `notice` is none
    pub fn set_trick_pin_notice(&self, notice: Option<DuplicateTrickPin>) -> Result<()> {
        let Some(notice) = notice else { return self.delete(GlobalConfigKey::TrickPinNotice) };

        let value = match notice {
            DuplicateTrickPin::Decoy => TRICK_PIN_NOTICE_DECOY,
            DuplicateTrickPin::WipeData => TRICK_PIN_NOTICE_WIPE_DATA,
            DuplicateTrickPin::DecoyAndWipeData => TRICK_PIN_NOTICE_BOTH,
        };

        self.set(GlobalConfigKey::TrickPinNotice, value.to_string())
    }

    pub fn selected_node(&self) -> Node {
        let network = self.selected_network();
        self.selected_node_for_network(network)
    }

    pub fn set_selected_node(&self, node: &Node) -> Result<()> {
        let mut selections = self.selections.lock();
        selections.remove(&node.network);
        self.write_selected_node(node)
    }

    pub fn custom_block_explorer(&self, network: Network) -> Option<String> {
        self.stored_custom_block_explorer(network).and_then(|template| {
            CustomBlockExplorerTemplate::parse_stored(&template)
                .ok()
                .map(|template| template.as_str().to_string())
        })
    }

    pub fn selected_block_explorer_option(&self, network: Network) -> BlockExplorerOption {
        let stored_template = self.stored_custom_block_explorer(network);

        BlockExplorerOption::matching_stored_template(network, stored_template.as_deref())
    }

    pub fn effective_block_explorer_preview(&self, network: Network) -> String {
        self.custom_block_explorer_transaction_url(network, PREVIEW_TXID.to_string())
    }

    pub fn preview_custom_block_explorer(&self, network: Network, input: String) -> Result<String> {
        if input.trim().is_empty() {
            return Ok(CustomBlockExplorerTemplate::default_for(network).render(PREVIEW_TXID));
        }

        let template = CustomBlockExplorerTemplate::parse(network, &input)
            .map_err(GlobalConfigTableError::from)?;

        Ok(template.render(PREVIEW_TXID))
    }

    pub fn set_custom_block_explorer(&self, network: Network, input: String) -> Result<String> {
        // empty input is a validation error, Reset to Default is the only way to clear
        let template = CustomBlockExplorerTemplate::parse(network, &input)
            .map_err(GlobalConfigTableError::from)?;
        let canonical = template.as_str().to_string();
        self.set(GlobalConfigKey::CustomBlockExplorer(network), canonical.clone())?;

        Ok(canonical)
    }

    pub fn set_block_explorer_option(
        &self,
        network: Network,
        option: BlockExplorerOption,
    ) -> Result<Option<String>> {
        match option {
            BlockExplorerOption::MempoolSpace => {
                self.clear_custom_block_explorer(network)?;
                Ok(None)
            }
            BlockExplorerOption::Custom => Ok(self.custom_block_explorer(network)),
            BlockExplorerOption::MempoolGuide
            | BlockExplorerOption::BullBitcoin
            | BlockExplorerOption::Blockstream => {
                let template = option.template_for_network(network).ok_or_else(|| {
                    GlobalConfigTableError::InvalidCustomBlockExplorer(format!(
                        "{} is not supported on {}",
                        option.display_name(),
                        network
                    ))
                })?;
                let canonical = template.as_str().to_string();
                self.set(GlobalConfigKey::CustomBlockExplorer(network), canonical.clone())?;

                Ok(Some(canonical))
            }
        }
    }

    pub fn clear_custom_block_explorer(&self, network: Network) -> Result<()> {
        self.delete(GlobalConfigKey::CustomBlockExplorer(network))
    }

    /// Custom relay URLs in the order used for Payjoin
    pub fn ohttp_relay_urls(&self) -> Vec<String> {
        read_health::observe("Payjoin relays", self.saved_ohttp_relays())
            .unwrap_or_default()
            .into_iter()
            .map(String::from)
            .collect()
    }

    /// Normalize a draft relay list without activating it
    pub fn normalize_ohttp_relay_urls(&self, mut urls: Vec<String>) -> Result<Vec<String>> {
        urls.retain(|url| !url.trim().is_empty());
        Ok(Self::canonical_relays(urls)?.into_iter().map(String::from).collect())
    }

    /// Store custom HTTPS relays or return to the public relays for an empty list
    pub fn set_ohttp_relay_urls(&self, urls: Vec<String>) -> Result<Vec<String>> {
        let canonical = self.normalize_ohttp_relay_urls(urls)?;

        if canonical.is_empty() {
            self.delete(GlobalConfigKey::OhttpRelayUrl)?;
            self.delete(GlobalConfigKey::OhttpRelayUrls)?;
            return Ok(Vec::new());
        }

        let json = serde_json::to_string(&canonical).map_err_str(SerdeError::SerializationError)?;
        self.set(GlobalConfigKey::OhttpRelayUrls, json)?;

        Ok(canonical)
    }

    /// The selected fiat currency, falling back to the default when none is saved
    pub fn selected_fiat_currency(&self) -> FiatCurrency {
        read_health::observe("selected fiat currency", self.fiat_currency()).unwrap_or_default()
    }

    #[uniffi::method(name = "authType")]
    pub fn _auth_type(&self) -> AuthType {
        read_health::observe("auth type", self.auth_type()).unwrap_or_default()
    }

    #[uniffi::method(name = "colorScheme")]
    pub fn _color_scheme(&self) -> ColorSchemeSelection {
        read_health::observe("color scheme", self.color_scheme()).unwrap_or_default()
    }

    /// What Payjoin payments offer toward the receiver's coin, falling back to the default
    /// when none is saved and offering nothing when the choice cannot be read
    #[uniffi::method(name = "payjoinFeeHelp")]
    pub fn selected_payjoin_fee_help(&self) -> PayjoinFeeHelp {
        read_health::observe("Payjoin fee help", self.payjoin_fee_help())
            .unwrap_or(PayjoinFeeHelp::DontHelp)
    }

    pub fn hashed_pin_code(&self) -> Result<String> {
        self.priv_hashed_pin_code()
    }

    pub fn delete_hashed_pin_code(&self) -> Result<()> {
        self.delete_priv_hashed_pin_code()
    }

    pub fn set_hashed_pin_code(&self, hashed_pin_code: String) -> Result<()> {
        Self::ensure_hashed(&hashed_pin_code)?;
        self.set_priv_hashed_pin_code(hashed_pin_code)
    }

    pub(crate) fn get(&self, key: GlobalConfigKey) -> Result<Option<String>> {
        let read_txn = self.db.begin_read().map_err_str(Error::DatabaseAccess)?;

        let table = read_txn.open_table(TABLE).map_err_str(Error::TableAccess)?;

        let key: &'static str = key.into();
        let value =
            table.get(key).map_err_str(GlobalConfigTableError::Read)?.map(|value| value.value());

        Ok(value)
    }

    pub(crate) fn set(&self, key: GlobalConfigKey, value: String) -> Result<()> {
        Self::require_non_scope_key(key)?;

        // trick PINs are written through `set_trick_pin`, which only takes a hash
        if matches!(key, GlobalConfigKey::DecoyPin | GlobalConfigKey::WipeDataPin) {
            return Err(GlobalConfigTableError::PinCodeMustBeHashed.into());
        }

        self.write_setting(key, value)
    }
}

impl GlobalConfigTable {
    /// The saved PIN, none when it isn't set
    pub(crate) fn trick_pin(&self, pin: TrickPin) -> Result<Option<SavedPin>> {
        Ok(self.get(pin.into())?.and_then(|value| SavedPin::parse(&value)))
    }

    /// Set the PIN `hash` verifies, replacing the previous one
    pub(crate) fn set_trick_pin(&self, pin: TrickPin, hash: &PinHash) -> Result<()> {
        self.write_setting(pin.into(), hash.as_str().to_string())
    }

    pub(crate) fn delete_trick_pin(&self, pin: TrickPin) -> Result<()> {
        self.delete(pin.into())
    }

    fn write_setting(&self, key: GlobalConfigKey, value: String) -> Result<()> {
        let write_txn = self.db.begin_write().map_err_str(Error::DatabaseAccess)?;

        {
            let mut table = write_txn.open_table(TABLE).map_err_str(Error::TableAccess)?;

            let key: &'static str = key.into();
            table.insert(key, value).map_err_str(GlobalConfigTableError::Save)?;
        }

        write_txn.commit().map_err_str(Error::DatabaseAccess)?;

        Updater::send_update(Update::DatabaseUpdated);

        Ok(())
    }

    fn require_non_scope_key(key: GlobalConfigKey) -> Result<()> {
        if matches!(key, GlobalConfigKey::InDecoyMode | GlobalConfigKey::SelectedNetwork) {
            return Err(GlobalConfigTableError::Save(
                "wallet scope requires an explicit selection".into(),
            )
            .into());
        }

        Ok(())
    }
}

#[uniffi::export]
impl GlobalConfigTable {
    pub fn delete(&self, key: GlobalConfigKey) -> Result<()> {
        Self::require_non_scope_key(key)?;
        let write_txn = self.db.begin_write().map_err_str(Error::DatabaseAccess)?;

        {
            let mut table = write_txn.open_table(TABLE).map_err_str(Error::TableAccess)?;

            let key: &'static str = key.into();
            table.remove(key).map_err_str(GlobalConfigTableError::Save)?;
        }

        write_txn.commit().map_err_str(Error::DatabaseAccess)?;

        Updater::send_update(Update::DatabaseUpdated);

        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) fn corrupt_mode(config: &GlobalConfigTable) {
        config.write_setting(GlobalConfigKey::InDecoyMode, "invalid".into()).unwrap();
    }

    /// Writes a setting exactly as given, as another build or a fault could have left it
    pub(crate) fn write_raw(config: &GlobalConfigTable, key: GlobalConfigKey, value: &str) {
        config.write_setting(key, value.into()).unwrap();
    }

    /// Replaces trick PINs saved as typed, as opening the database does
    pub(crate) fn hash_plain_pins(config: &GlobalConfigTable) {
        crate::database::trick_pins::hash_plain_pins(&config.db).unwrap();
    }

    /// Every value the table holds
    pub(crate) fn live_values(config: &GlobalConfigTable) -> Vec<String> {
        let read = config.db.begin_read().unwrap();
        let table = read.open_table(TABLE).unwrap();

        table.iter().unwrap().map(|row| row.unwrap().1.value()).collect()
    }
}

#[cfg(test)]
mod tests {
    use crate::custom_block_explorer::BlockExplorerOption;
    use cove_types::Network;
    #[test]
    fn payjoin_fee_help_only_defaults_for_a_missing_preference() {
        crate::app::reconcile::test_support::init_noop_updater();
        use super::{GlobalConfigKey, PayjoinFeeHelp};

        let (_tmp, table) = test_table();
        let key = GlobalConfigKey::PayjoinFeeHelp;
        assert_eq!(table.selected_payjoin_fee_help(), PayjoinFeeHelp::UpToOneInput);
        table.set(key, PayjoinFeeHelp::DontHelp.to_string()).unwrap();
        assert_eq!(table.selected_payjoin_fee_help(), PayjoinFeeHelp::DontHelp);
        table.set(key, "unknown".to_string()).unwrap();
        assert_eq!(table.selected_payjoin_fee_help(), PayjoinFeeHelp::DontHelp);
        let write = table.db.begin_write().unwrap();
        write.delete_table(super::TABLE).unwrap();
        write.commit().unwrap();
        assert!(table.payjoin_fee_help().is_err());
        assert_eq!(table.selected_payjoin_fee_help(), PayjoinFeeHelp::DontHelp);
    }

    #[test]
    fn mode_switch_forgets_cleared_selection_and_preserves_other_mode() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();
        let main = cove_types::WalletId::preview_new_random();
        let decoy = cove_types::WalletId::preview_new_random();
        table.select_wallet(main.clone()).unwrap();
        table.set_decoy_mode().unwrap();
        assert_eq!(table.selected_wallet(), None);

        // leaving decoy mode with nothing selected must not save a decoy selection
        table.set_main_mode().unwrap();
        assert_eq!(table.selected_wallet(), Some(main.clone()));
        assert_eq!(table.get(super::GlobalConfigKey::DecoySelectedWalletId).unwrap(), None);

        table.set_decoy_mode().unwrap();
        assert_eq!(table.selected_wallet(), None);

        table.select_wallet(decoy.clone()).unwrap();
        table.set_main_mode().unwrap();
        assert_eq!(table.selected_wallet(), Some(main));

        table.clear_selected_wallet().unwrap();
        table.set_decoy_mode().unwrap();
        assert_eq!(table.selected_wallet(), Some(decoy.clone()));

        table.set_decoy_mode().unwrap();
        assert_eq!(table.selected_wallet(), Some(decoy.clone()));

        table.set_main_mode().unwrap();
        assert_eq!(table.selected_wallet(), None);

        table.set_decoy_mode().unwrap();
        assert_eq!(table.selected_wallet(), Some(decoy));
    }

    #[test]
    fn test_selected_node_key() {
        use super::GlobalConfigKey;

        let key: &str = GlobalConfigKey::SelectedNode(Network::Bitcoin).into();
        assert_eq!(key, "selected_node_bitcoin");

        let key: &str = GlobalConfigKey::SelectedNode(Network::Testnet).into();
        assert_eq!(key, "selected_node_testnet");
    }

    #[test]
    fn network_scoped_node_rejects_stored_network_mismatch() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();
        let bitcoin_node = crate::node::Node::new_esplora(
            "Wrong network".into(),
            "https://bitcoin.example/api".into(),
            Network::Bitcoin,
        );
        table
            .set(
                super::GlobalConfigKey::SelectedNode(Network::Signet),
                serde_json::to_string(&bitcoin_node).unwrap(),
            )
            .unwrap();

        let node = table.selected_node_for_network(Network::Signet);

        assert_eq!(node, crate::node::Node::default(Network::Signet));
        assert_eq!(node.network, Network::Signet);
    }

    #[test]
    fn test_custom_block_explorer_keys() {
        use super::GlobalConfigKey;

        let key: &str = GlobalConfigKey::CustomBlockExplorer(Network::Bitcoin).into();
        assert_eq!(key, "custom_block_explorer_bitcoin");

        let key: &str = GlobalConfigKey::CustomBlockExplorer(Network::Testnet).into();
        assert_eq!(key, "custom_block_explorer_testnet");

        let key: &str = GlobalConfigKey::CustomBlockExplorer(Network::Testnet4).into();
        assert_eq!(key, "custom_block_explorer_testnet4");

        let key: &str = GlobalConfigKey::CustomBlockExplorer(Network::Signet).into();
        assert_eq!(key, "custom_block_explorer_signet");
    }

    #[test]
    fn custom_block_explorer_setter_validates_normalizes_and_reset_clears() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();

        let saved = table
            .set_custom_block_explorer(Network::Bitcoin, " https://example.com ".to_string())
            .unwrap();
        assert_eq!(saved, "https://example.com/tx/{txid}");
        assert_eq!(
            table.custom_block_explorer(Network::Bitcoin).as_deref(),
            Some("https://example.com/tx/{txid}")
        );

        table.clear_custom_block_explorer(Network::Bitcoin).unwrap();
        assert_eq!(table.custom_block_explorer(Network::Bitcoin), None);
    }

    // regression for #914: an empty save is a validation error; only Reset to Default clears
    #[test]
    fn custom_block_explorer_setter_rejects_empty_input_and_keeps_the_saved_template() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();

        let saved = table
            .set_custom_block_explorer(
                Network::Bitcoin,
                "http://192.168.1.126:8088/tx/{txid}".to_string(),
            )
            .unwrap();
        let selected = table.selected_block_explorer_option(Network::Bitcoin);

        for input in ["", "   "] {
            let result = table.set_custom_block_explorer(Network::Bitcoin, input.to_string());

            assert!(result.is_err(), "empty input {input:?} was saved as {result:?}");
            assert_eq!(table.custom_block_explorer(Network::Bitcoin).as_ref(), Some(&saved));
            assert_eq!(table.selected_block_explorer_option(Network::Bitcoin), selected);
        }
    }

    #[test]
    fn block_explorer_option_setter_selects_presets_and_clears_default() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();

        assert_eq!(
            table.selected_block_explorer_option(Network::Bitcoin),
            BlockExplorerOption::MempoolSpace
        );

        let saved = table
            .set_block_explorer_option(Network::Bitcoin, BlockExplorerOption::Blockstream)
            .unwrap();
        assert_eq!(saved.as_deref(), Some("https://blockstream.info/tx/{txid}"));
        assert_eq!(
            table.selected_block_explorer_option(Network::Bitcoin),
            BlockExplorerOption::Blockstream
        );

        table
            .set_custom_block_explorer(Network::Bitcoin, "https://example.com".to_string())
            .unwrap();
        assert_eq!(
            table.selected_block_explorer_option(Network::Bitcoin),
            BlockExplorerOption::Custom
        );

        let cleared = table
            .set_block_explorer_option(Network::Bitcoin, BlockExplorerOption::MempoolSpace)
            .unwrap();
        assert_eq!(cleared, None);
        assert_eq!(table.custom_block_explorer(Network::Bitcoin), None);
        assert_eq!(
            table.selected_block_explorer_option(Network::Bitcoin),
            BlockExplorerOption::MempoolSpace
        );
    }

    #[test]
    fn custom_block_explorer_setter_expands_bare_domain_to_known_preset_template() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();

        let saved = table
            .set_custom_block_explorer(Network::Bitcoin, "blockstream.info/tx".to_string())
            .unwrap();

        assert_eq!(saved, "https://blockstream.info/tx/{txid}");
        assert_eq!(
            table.custom_block_explorer(Network::Bitcoin).as_deref(),
            Some("https://blockstream.info/tx/{txid}")
        );
        assert_eq!(
            table.selected_block_explorer_option(Network::Bitcoin),
            BlockExplorerOption::Blockstream
        );
    }

    #[test]
    fn block_explorer_option_setter_preserves_preset_network_paths() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();

        let testnet = table
            .set_block_explorer_option(Network::Testnet, BlockExplorerOption::Blockstream)
            .unwrap();
        let signet = table
            .set_block_explorer_option(Network::Signet, BlockExplorerOption::Blockstream)
            .unwrap();

        assert_eq!(testnet.as_deref(), Some("https://blockstream.info/testnet/tx/{txid}"));
        assert_eq!(
            table.selected_block_explorer_option(Network::Testnet),
            BlockExplorerOption::Blockstream
        );
        assert_eq!(signet.as_deref(), Some("https://blockstream.info/signet/tx/{txid}"));
        assert_eq!(
            table.selected_block_explorer_option(Network::Signet),
            BlockExplorerOption::Blockstream
        );
    }

    #[test]
    fn block_explorer_option_setter_rejects_unsupported_preset_networks() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();

        assert_eq!(
            table
                .set_block_explorer_option(Network::Testnet4, BlockExplorerOption::Blockstream)
                .unwrap_err(),
            super::Error::GlobalConfig(super::GlobalConfigTableError::InvalidCustomBlockExplorer(
                "blockstream.info is not supported on Testnet4".to_string(),
            ))
        );
        assert_eq!(table.custom_block_explorer(Network::Testnet4), None);
    }

    #[test]
    fn custom_block_explorer_input_preview_validates_without_saving() {
        let (_tmp, table) = test_table();

        assert_eq!(
            table
                .preview_custom_block_explorer(Network::Bitcoin, "https://example.com".to_string())
                .unwrap(),
            "https://example.com/tx/4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b"
        );
        assert!(table.custom_block_explorer(Network::Bitcoin).is_none());

        assert_eq!(
            table
                .preview_custom_block_explorer(
                    Network::Bitcoin,
                    "https://bad.example/{address}".to_string(),
                )
                .unwrap_err(),
            super::Error::GlobalConfig(super::GlobalConfigTableError::InvalidCustomBlockExplorer(
                "Unsupported block explorer template placeholder".to_string(),
            ))
        );
    }

    #[test]
    fn empty_custom_block_explorer_input_preview_uses_default() {
        let (_tmp, table) = test_table();

        assert_eq!(
            table.preview_custom_block_explorer(Network::Signet, "   ".to_string()).unwrap(),
            "https://mutinynet.com/tx/4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b"
        );
    }

    #[test]
    fn corrupt_stored_custom_block_explorer_falls_back_to_default() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();

        use super::GlobalConfigKey;

        table
            .set(
                GlobalConfigKey::CustomBlockExplorer(Network::Bitcoin),
                "javascript:alert(1)".to_string(),
            )
            .unwrap();

        let txid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert_eq!(
            table.custom_block_explorer_transaction_url(Network::Bitcoin, txid.to_string()),
            "https://mempool.space/tx/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
        assert_eq!(table.custom_block_explorer(Network::Bitcoin), None);
        assert_eq!(
            table.selected_block_explorer_option(Network::Bitcoin),
            BlockExplorerOption::MempoolSpace
        );
    }

    #[test]
    fn preset_explorer_selection_renders_preview_and_transaction_url() {
        crate::app::reconcile::test_support::init_noop_updater();

        let txid = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let cases = [
            (BlockExplorerOption::MempoolGuide, "https://mempool.guide/tx/"),
            (BlockExplorerOption::BullBitcoin, "https://mempool.bullbitcoin.com/tx/"),
            (BlockExplorerOption::Blockstream, "https://blockstream.info/tx/"),
        ];

        for (option, prefix) in cases {
            let (_tmp, table) = test_table();

            table.set_block_explorer_option(Network::Bitcoin, option).unwrap();

            assert_eq!(
                table.effective_block_explorer_preview(Network::Bitcoin),
                format!("{prefix}{}", crate::custom_block_explorer::PREVIEW_TXID)
            );
            assert_eq!(
                table.custom_block_explorer_transaction_url(Network::Bitcoin, txid.to_string()),
                format!("{prefix}{txid}")
            );
            assert_eq!(table.selected_block_explorer_option(Network::Bitcoin), option);
        }
    }

    #[test]
    fn custom_lan_template_saves_and_renders_transaction_url() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();

        let saved = table
            .set_custom_block_explorer(
                Network::Bitcoin,
                "http://192.168.1.10:3000/tx/{txid}".to_string(),
            )
            .unwrap();

        assert_eq!(saved, "http://192.168.1.10:3000/tx/{txid}");
        assert_eq!(
            table.selected_block_explorer_option(Network::Bitcoin),
            BlockExplorerOption::Custom
        );
        assert_eq!(
            table.effective_block_explorer_preview(Network::Bitcoin),
            "http://192.168.1.10:3000/tx/4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b"
        );
    }

    #[test]
    fn invalid_custom_block_explorer_input_keeps_saved_template() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();

        table
            .set_custom_block_explorer(Network::Bitcoin, "https://example.com".to_string())
            .unwrap();

        let invalid_inputs = [
            "ftp://example.com",
            "https://bitcoin",
            "https://example.com/#fragment",
            "https://example.com/tx/{hash}",
            "https://example.com/tx/{txid",
            "https://example.com/tx/txid}",
        ];

        for input in invalid_inputs {
            assert!(
                table.set_custom_block_explorer(Network::Bitcoin, input.to_string()).is_err(),
                "{input} should be rejected"
            );
            assert_eq!(
                table.custom_block_explorer(Network::Bitcoin).as_deref(),
                Some("https://example.com/tx/{txid}"),
                "{input} replaced the saved explorer"
            );
        }
    }

    #[test]
    fn custom_block_explorer_does_not_leak_into_other_networks() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();

        table
            .set_custom_block_explorer(
                Network::Bitcoin,
                "https://example.com/tx/{txid}".to_string(),
            )
            .unwrap();

        let defaults = [
            (Network::Testnet, "https://mempool.space/testnet/tx/"),
            (Network::Testnet4, "https://mempool.space/testnet4/tx/"),
            (Network::Signet, "https://mutinynet.com/tx/"),
        ];

        for (network, prefix) in defaults {
            assert_eq!(table.custom_block_explorer(network), None);
            assert_eq!(
                table.selected_block_explorer_option(network),
                BlockExplorerOption::MempoolSpace
            );
            assert_eq!(
                table.effective_block_explorer_preview(network),
                format!("{prefix}{}", crate::custom_block_explorer::PREVIEW_TXID)
            );
        }

        // and the other direction: a signet override leaves bitcoin alone
        table
            .set_block_explorer_option(Network::Bitcoin, BlockExplorerOption::MempoolSpace)
            .unwrap();
        table
            .set_custom_block_explorer(Network::Signet, "https://signet.example.com".to_string())
            .unwrap();

        assert_eq!(
            table.effective_block_explorer_preview(Network::Bitcoin),
            "https://mempool.space/tx/4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b"
        );
    }

    #[test]
    fn explicit_reset_to_default_restores_network_default_url() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();

        table
            .set_custom_block_explorer(
                Network::Bitcoin,
                "https://example.com/tx/{txid}".to_string(),
            )
            .unwrap();
        table
            .set_block_explorer_option(Network::Bitcoin, BlockExplorerOption::MempoolSpace)
            .unwrap();

        assert_eq!(
            table.get(super::GlobalConfigKey::CustomBlockExplorer(Network::Bitcoin)).unwrap(),
            None
        );
        assert_eq!(
            table.effective_block_explorer_preview(Network::Bitcoin),
            "https://mempool.space/tx/4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b"
        );
    }

    #[test]
    fn custom_block_explorer_survives_reopening_the_database() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (tmp, table) = test_table();

        table
            .set_custom_block_explorer(Network::Bitcoin, "http://192.168.1.10:3000".to_string())
            .unwrap();
        drop(table);

        let reopened = table_at(&tmp.path().join("test.redb"));

        assert_eq!(
            reopened.custom_block_explorer(Network::Bitcoin).as_deref(),
            Some("http://192.168.1.10:3000/tx/{txid}")
        );
        assert_eq!(
            reopened.selected_block_explorer_option(Network::Bitcoin),
            BlockExplorerOption::Custom
        );
    }

    #[test]
    fn forget_wallet_clears_every_matching_selection() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();
        let deleted = cove_types::WalletId::preview_new_random();
        let other = cove_types::WalletId::preview_new_random();

        table.set(super::GlobalConfigKey::SelectedWalletId, deleted.to_string()).unwrap();
        table.set(super::GlobalConfigKey::MainSelectedWalletId, deleted.to_string()).unwrap();
        table.set(super::GlobalConfigKey::DecoySelectedWalletId, other.to_string()).unwrap();

        table.forget_wallet(&deleted).unwrap();

        assert_eq!(table.selected_wallet(), None);
        assert_eq!(table.get(super::GlobalConfigKey::MainSelectedWalletId).unwrap(), None);
        assert_eq!(
            table.get(super::GlobalConfigKey::DecoySelectedWalletId).unwrap().as_deref(),
            Some(other.as_str())
        );
    }

    #[test]
    fn ohttp_relay_urls_is_empty_when_unset() {
        let (_tmp, table) = test_table();

        assert_eq!(table.ohttp_relay_urls(), Vec::<String>::new());
    }

    #[test]
    fn ohttp_relay_urls_stores_and_retrieves_multiple() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();

        let saved = table
            .set_ohttp_relay_urls(vec![
                "https://relay1.example.com".to_string(),
                "https://relay2.example.com".to_string(),
            ])
            .unwrap();

        assert_eq!(saved, vec!["https://relay1.example.com/", "https://relay2.example.com/"]);
        assert_eq!(
            table.ohttp_relay_urls(),
            vec!["https://relay1.example.com/", "https://relay2.example.com/"]
        );
    }

    #[test]
    fn ohttp_relay_urls_rejects_http_url() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();

        assert_eq!(
            table.set_ohttp_relay_urls(vec!["http://relay.example.com".to_string()]).unwrap_err(),
            super::Error::GlobalConfig(super::GlobalConfigTableError::InvalidOhttpRelayUrl(
                "relay URL must use HTTPS".to_string(),
            ))
        );
        assert_eq!(table.ohttp_relay_urls(), Vec::<String>::new());
    }

    #[test]
    fn ohttp_relay_urls_reject_components_the_sender_cannot_use() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();
        let saved = table.set_ohttp_relay_urls(vec!["https://relay.example:8443".into()]).unwrap();

        assert_eq!(saved, ["https://relay.example:8443/"]);

        for url in [
            "https://relay.example/cove/",
            "https://relay.example/?route=cove",
            "https://relay.example/#cove",
            "https://user:pass@relay.example/",
        ] {
            assert!(
                matches!(
                    table.set_ohttp_relay_urls(vec![url.into()]),
                    Err(super::Error::GlobalConfig(
                        super::GlobalConfigTableError::InvalidOhttpRelayUrl(_)
                    ))
                ),
                "accepted {url}"
            );
            assert_eq!(table.ohttp_relay_urls(), saved);
        }
    }

    #[test]
    fn ohttp_relay_urls_rejects_invalid_url() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();

        assert_eq!(
            table.set_ohttp_relay_urls(vec!["not a url".to_string()]).unwrap_err(),
            super::Error::GlobalConfig(super::GlobalConfigTableError::InvalidOhttpRelayUrl(
                "relative URL without a base".to_string(),
            ))
        );
        assert_eq!(table.ohttp_relay_urls(), Vec::<String>::new());
    }

    #[test]
    fn ohttp_relay_urls_normalizes_urls() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();

        let saved = table
            .set_ohttp_relay_urls(vec![
                "HTTPS://Relay.Example.com".to_string(),
                "https://relay.example.com/".to_string(),
            ])
            .unwrap();

        assert_eq!(saved, vec!["https://relay.example.com/"]);
        assert_eq!(table.ohttp_relay_urls(), vec!["https://relay.example.com/"]);
    }

    #[test]
    fn ohttp_relay_urls_clears_on_empty_list() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();

        table.set_ohttp_relay_urls(vec!["https://relay.example.com".to_string()]).unwrap();
        let cleared = table.set_ohttp_relay_urls(vec![]).unwrap();

        assert_eq!(cleared, Vec::<String>::new());
        assert_eq!(table.ohttp_relay_urls(), Vec::<String>::new());
    }

    #[test]
    fn ohttp_relay_urls_migrates_from_old_single_key() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();

        // set old single URL key directly
        table
            .set(super::GlobalConfigKey::OhttpRelayUrl, "https://legacy.example.com".to_string())
            .unwrap();

        // new getter should return it as a one element list
        assert_eq!(table.ohttp_relay_urls(), vec!["https://legacy.example.com/"]);

        table.set_ohttp_relay_urls(vec![" ".to_string()]).unwrap();
        assert_eq!(table.saved_ohttp_relays().unwrap(), Vec::<url::Url>::new());
    }

    #[test]
    fn saved_relay_path_is_not_a_request_for_public_relays() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();
        table
            .set(super::GlobalConfigKey::OhttpRelayUrl, "https://relay.example/cove/".into())
            .unwrap();

        assert!(matches!(
            table.saved_ohttp_relays(),
            Err(super::Error::GlobalConfig(super::GlobalConfigTableError::InvalidOhttpRelayUrl(_)))
        ));
    }

    #[test]
    fn unreadable_relay_settings_are_not_a_request_for_public_relays() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();
        table.set(super::GlobalConfigKey::OhttpRelayUrls, "broken".to_string()).unwrap();

        assert!(matches!(table.saved_ohttp_relays(), Err(super::Error::Serialization(_))));
    }

    #[test]
    fn unreadable_or_invalid_scope_never_authorizes_main() {
        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();
        super::test_support::corrupt_mode(&table);
        assert!(table.try_wallet_mode().is_err());
        assert!(table.wallet_target().is_err());
        assert!(!table.is_in_main_mode());

        let write = table.db.begin_write().unwrap();
        assert!(write.delete_table(super::TABLE).unwrap());
        write.commit().unwrap();

        assert!(matches!(table.try_wallet_mode(), Err(super::Error::TableAccess(_))));
        assert!(table.wallet_target().is_err());
        assert!(table.is_in_decoy_mode());
        assert!(table.set_decoy_mode().is_err());
        assert!(table.set_main_mode().is_err());
        assert!(table.try_wallet_mode().is_err());
    }

    #[test]
    fn scope_keys_require_a_transition() {
        let (_tmp, table) = test_table();
        for key in [super::GlobalConfigKey::InDecoyMode, super::GlobalConfigKey::SelectedNetwork] {
            assert!(table.set(key, "bad".into()).is_err());
            assert!(table.delete(key).is_err());
            assert_eq!(table.get(key).unwrap(), None);
        }
    }

    #[test]
    fn recovery_restores_only_the_authenticated_slot() {
        use super::{GlobalConfigKey::*, WalletMode};

        crate::app::reconcile::test_support::init_noop_updater();
        let (_tmp, table) = test_table();
        table.set(MainSelectedWalletId, "main".into()).unwrap();
        table.set(DecoySelectedWalletId, "decoy".into()).unwrap();

        for (mode, expected) in [(WalletMode::Main, "main"), (WalletMode::Decoy, "decoy")] {
            table.set(SelectedWalletId, "untrusted".into()).unwrap();
            super::test_support::corrupt_mode(&table);
            assert!(table.set_wallet_mode(mode).unwrap());
            assert_eq!(table.try_wallet_mode().unwrap(), mode);
            assert_eq!(table.get(SelectedWalletId).unwrap().as_deref(), Some(expected));
            assert_eq!(table.get(MainSelectedWalletId).unwrap().as_deref(), Some("main"));
            assert_eq!(table.get(DecoySelectedWalletId).unwrap().as_deref(), Some("decoy"));
            assert!(!table.set_wallet_mode(mode).unwrap());
        }

        table.delete(MainSelectedWalletId).unwrap();
        super::test_support::corrupt_mode(&table);
        assert!(table.set_main_mode().unwrap());
        assert_eq!(table.selected_wallet(), None);
    }

    fn test_table() -> (tempfile::TempDir, super::GlobalConfigTable) {
        let tmp = tempfile::tempdir().unwrap();
        let table = table_at(&tmp.path().join("test.redb"));

        (tmp, table)
    }

    // creates the database file or opens it again when it already exists
    fn table_at(path: &std::path::Path) -> super::GlobalConfigTable {
        let db = std::sync::Arc::new(redb::Database::create(path).unwrap());
        let write_txn = db.begin_write().unwrap();
        let table = super::GlobalConfigTable::new(db, &write_txn);
        write_txn.commit().unwrap();

        table
    }
}

/// The network and wallet mode that together select which wallets are in scope
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectedWalletTarget {
    pub network: Network,
    pub mode: WalletMode,
}

impl GlobalConfigTable {
    /// Read both halves from the same snapshot so a concurrent change cannot mix selections
    pub fn wallet_target(&self) -> Result<SelectedWalletTarget> {
        let read = self.db.begin_read()?;
        let table = read.open_table(TABLE)?;
        let get = |key: GlobalConfigKey| {
            let key: &str = key.into();
            table
                .get(key)
                .map_err_str(GlobalConfigTableError::Read)
                .map(|item| item.map(|v| v.value()))
        };

        let mode = parse_mode(get(GlobalConfigKey::InDecoyMode)?.as_deref())?;
        let network = match get(GlobalConfigKey::SelectedNetwork)? {
            None => Network::Bitcoin,
            Some(value) => {
                Network::try_from(value.as_str()).map_err_str(GlobalConfigTableError::Read)?
            }
        };

        Ok(SelectedWalletTarget { network, mode })
    }
}

fn parse_mode(value: Option<&str>) -> Result<WalletMode> {
    match value {
        None | Some("false") => Ok(WalletMode::Main),
        Some("true") => Ok(WalletMode::Decoy),
        Some(_) => Err(GlobalConfigTableError::Read("invalid app lock setting".into()).into()),
    }
}
