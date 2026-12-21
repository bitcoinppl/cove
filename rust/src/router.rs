use std::sync::Arc;

/// Default delay for load-and-reset transitions (in milliseconds)
pub const LOAD_AND_RESET_DELAY_MS: u32 = 250;
/// Delay for wallet-selection transitions (in milliseconds)
pub const WALLET_SELECTION_LOAD_AND_RESET_DELAY_MS: u32 = 250;

use crate::{
    app::FfiApp,
    database::{Database, global_config::SelectedWalletTarget},
    manager::wallet_manager::payjoin::{PayjoinIntent, PayjoinSessionId},
    mnemonic::NumberOfBip39Words,
    psbt::Psbt,
    tap_card::tap_signer_reader::{DeriveInfo, SetupCmdResponse, TapSignerSetupComplete},
    transaction::{TxId, fee_bump::FeeBumpConfirmContext, ffi::BitcoinTransaction},
};

use cove_macros::impl_default_for;
use cove_types::{ConfirmDetails, WalletId, address::AddressWithNetwork, utxo::Utxo};
use derive_more::From;
use tracing::warn;

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum Route {
    LoadAndReset { reset_to: Vec<Arc<BoxedRoute>>, after_millis: u32 },
    SelectedWallet(WalletId),
    NewWallet(NewWalletRoute),
    Settings(SettingsRoute),
    SecretWords(WalletId),
    TransactionDetails { id: WalletId, tx_id: Arc<TxId> },
    Send(SendRoute),
    CoinControl(CoinControlRoute),
    KeyTeleport(KeyTeleportRoute),
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, Default, From, uniffi::Enum)]
pub enum NewWalletRoute {
    #[default]
    Select,
    HotWallet(HotWalletRoute),
    ColdWallet(ColdWalletRoute),
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, Default, uniffi::Enum)]
pub enum HotWalletRoute {
    #[default]
    Select,
    Create(NumberOfBip39Words),
    Import(NumberOfBip39Words, ImportType),
    VerifyWords(WalletId),
}

#[derive(Debug, Copy, Clone, Hash, Eq, PartialEq, From, uniffi::Enum)]
pub enum ColdWalletRoute {
    QrCode,
}

#[derive(Debug, Copy, Clone, Hash, Eq, PartialEq, From, uniffi::Enum)]
pub enum ImportType {
    // user has to manually enter the mnemonic
    Manual,
    Nfc,
    Qr,
}

#[derive(Debug, Clone, Default, Hash, From, Eq, PartialEq, uniffi::Enum)]
pub enum SettingsRoute {
    #[default]
    Main,

    Network,
    Appearance,
    Node,
    Tor,

    /// The Tor screen with its advanced options open, for a link offering a proxy instead of
    /// built-in Tor
    TorProxy,

    BlockExplorer,
    FiatCurrency,

    Wallet {
        id: WalletId,
        route: WalletSettingsRoute,
    },

    AllWallets,
    About,
    CloudBackup,
    OhttpRelay,
    Payjoin,
}

#[derive(Debug, Clone, Default, Hash, From, Eq, PartialEq, uniffi::Enum)]
pub enum WalletSettingsRoute {
    #[default]
    Main,
    ChangeName,
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum SendRoute {
    /// Enter a payment, starting from a scanned address or BIP 21 payment request if there is one
    SetAmount {
        id: WalletId,
        request: Option<Arc<AddressWithNetwork>>,
    },
    CoinControlSetAmount {
        id: WalletId,
        utxos: Vec<Utxo>,
    },
    HardwareExport {
        id: WalletId,
        details: Arc<ConfirmDetails>,
    },
    Confirm(SendRouteConfirmArgs),
}

/// The kind of send a send session serves
///
/// Coin control's draft is kept while its UTXO list is open, so a normal send opened then, such as
/// from a scanned payment link, must start its own session rather than inherit that draft
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum SendSessionKind {
    Normal,
    CoinControl,
}

#[uniffi::export]
impl SendRoute {
    /// The kind of session this route starts, or none for a route that continues the send already
    /// open, such as the confirm screen
    pub fn session_kind(&self) -> Option<SendSessionKind> {
        match self {
            Self::SetAmount { .. } => Some(SendSessionKind::Normal),
            Self::CoinControlSetAmount { .. } => Some(SendSessionKind::CoinControl),
            Self::HardwareExport { .. } | Self::Confirm(_) => None,
        }
    }
}

impl SendRoute {
    const fn wallet_id(&self) -> &WalletId {
        match self {
            Self::SetAmount { id, .. }
            | Self::CoinControlSetAmount { id, .. }
            | Self::HardwareExport { id, .. } => id,
            Self::Confirm(args) => &args.id,
        }
    }
}

impl Route {
    /// Whether this route is part of a send from `wallet_id`: one of its screens, or the coin
    /// control list a coin control send is opened from
    fn is_send_from(&self, wallet_id: &WalletId) -> bool {
        match self {
            Self::Send(send) => send.wallet_id() == wallet_id,
            Self::CoinControl(CoinControlRoute::List(id)) => id == wallet_id,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum CoinControlRoute {
    List(WalletId),
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum KeyTeleportRoute {
    Receive,
    Send,
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Record)]
pub struct SendRouteConfirmArgs {
    pub id: WalletId,
    pub details: Arc<ConfirmDetails>,
    pub input: SendConfirmationInput,

    /// The pending send the transaction replaces when it is a fee bump, known before the
    /// screen opens so it shows as Speed Up from its first frame
    pub fee_bump: Option<FeeBumpConfirmContext>,
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum SendConfirmationInput {
    Unsigned { mode: UnsignedPaymentMode },
    SignedTransaction(Arc<BitcoinTransaction>),
    SignedPsbt(Arc<Psbt>),
}

/// How an unsigned hot wallet payment is sent once the user confirms it
#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum UnsignedPaymentMode {
    /// Sign and broadcast the payment as built
    Standard,

    /// Skip negotiation but identify a saved broadcast from this confirmation
    StandardForPayjoin { session_id: PayjoinSessionId },

    /// Offer the receiver a Payjoin first, falling back to the payment as built
    Payjoin { intent: PayjoinIntent },
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Record)]
pub struct TapSignerNewPinArgs {
    pub tap_signer: Arc<cove_tap_card::TapSigner>,
    pub starting_pin: String,
    pub chain_code: Option<String>,
    pub action: TapSignerPinAction,
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Record)]
pub struct TapSignerConfirmPinArgs {
    pub tap_signer: Arc<cove_tap_card::TapSigner>,
    pub starting_pin: String,
    pub new_pin: String,
    pub chain_code: Option<String>,
    pub action: TapSignerPinAction,
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum TapSignerRoute {
    // setup routes
    InitSelect(Arc<cove_tap_card::TapSigner>),
    InitAdvanced(Arc<cove_tap_card::TapSigner>),
    StartingPin { tap_signer: Arc<cove_tap_card::TapSigner>, chain_code: Option<String> },
    NewPin(TapSignerNewPinArgs),
    ConfirmPin(TapSignerConfirmPinArgs),
    SetupSuccess(Arc<cove_tap_card::TapSigner>, TapSignerSetupComplete),
    SetupRetry(Arc<cove_tap_card::TapSigner>, SetupCmdResponse),

    // import routes
    ImportSuccess(Arc<cove_tap_card::TapSigner>, DeriveInfo),
    ImportRetry(Arc<cove_tap_card::TapSigner>),

    // shared routes
    EnterPin { tap_signer: Arc<cove_tap_card::TapSigner>, action: AfterPinAction },
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Record)]
pub struct Router {
    pub app: Arc<FfiApp>,
    pub default: Route,
    pub routes: Vec<Route>,
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum AfterPinAction {
    Derive,
    Change,
    Backup,
    Sign(Arc<Psbt>),
}

/// When the user goes through entering the PIN and setting a new one, they are either setting up a new tapsigner
/// or changing the PIN on an existing one
#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum TapSignerPinAction {
    Setup,
    Change,
}

/// The first screen after launch
///
/// The selected wallet id is global, so after a network or mode change it can point at a
/// wallet the active target does not have. Routing there would load a missing wallet
fn startup_route(database: &Database) -> Route {
    let new_wallet = Route::NewWallet(NewWalletRoute::default());
    let Some(selected_wallet) = database.global_config.selected_wallet() else {
        return new_wallet;
    };

    let Ok(SelectedWalletTarget { network, mode }) = database.global_config.wallet_target() else {
        return new_wallet;
    };
    match database.wallets.get(&selected_wallet, network, mode) {
        Ok(Some(_)) => return Route::SelectedWallet(selected_wallet),
        Ok(None) => {}

        // a read error is not proof the wallet is gone, so keep the route and let the
        // platform loader surface it, such as through the database corruption recovery flow
        Err(error) => {
            warn!("unable to read selected wallet {selected_wallet}: {error}");
            return Route::SelectedWallet(selected_wallet);
        }
    }

    let wallets = match database.wallets().all_sorted_active() {
        Ok(wallets) => wallets,
        Err(error) => {
            warn!("unable to list wallets for a stale selection: {error}");
            return Route::SelectedWallet(selected_wallet);
        }
    };

    // a stale selection falls back to the newest wallet on the active target, which becomes
    // the selection so the rest of the app agrees on which wallet is open
    let Some(fallback) = wallets.into_iter().next() else { return new_wallet };
    if let Err(error) = database.global_config.select_wallet(fallback.id.clone()) {
        warn!("unable to select fallback wallet {}: {error}", fallback.id);
    }

    Route::SelectedWallet(fallback.id)
}

impl_default_for!(Router);
impl Router {
    /// A second Next can arrive after the first export opened but before the UI updated
    pub(crate) fn push(&mut self, route: Route) -> Option<Vec<Route>> {
        if let (
            Some(Route::Send(SendRoute::HardwareExport { id, details })),
            Route::Send(SendRoute::HardwareExport { id: next_id, details: next }),
        ) = (self.routes.last(), &route)
            && id == next_id
            && details.psbt.tx_id() == next.psbt.tx_id()
        {
            return None;
        }

        self.routes.push(route);
        Some(self.routes.clone())
    }

    pub fn new() -> Self {
        Self { app: FfiApp::global(), default: startup_route(&Database::global()), routes: vec![] }
    }

    pub fn reset_routes_to(&mut self, route: Route) {
        self.default = route;
        self.routes.clear();
    }

    pub fn reset_nested_routes_to(&mut self, default: Route, nested_routes: Vec<Route>) {
        self.default = default;
        self.routes.clear();
        self.routes = nested_routes;
    }
}

#[derive(
    Debug,
    Clone,
    Hash,
    Eq,
    PartialEq,
    uniffi::Object,
    derive_more::From,
    derive_more::Into,
    derive_more::Deref,
    derive_more::DerefMut,
    derive_more::AsRef,
)]
pub struct BoxedRoute(pub Box<Route>);

#[uniffi::export]
impl BoxedRoute {
    #[uniffi::constructor]
    pub fn new(route: Route) -> Self {
        Self(Box::new(route))
    }

    #[uniffi::method]
    pub fn route(&self) -> Route {
        *self.0.clone()
    }
}

impl From<ColdWalletRoute> for Route {
    fn from(cold_wallet_route: ColdWalletRoute) -> Self {
        Self::NewWallet(NewWalletRoute::ColdWallet(cold_wallet_route))
    }
}

impl Route {
    pub fn load_and_reset(self) -> Self {
        self.load_and_reset_after(LOAD_AND_RESET_DELAY_MS)
    }

    pub fn load_and_reset_after(self, time: u32) -> Self {
        Self::LoadAndReset { reset_to: vec![BoxedRoute::new(self).into()], after_millis: time }
    }
}

pub(crate) fn load_and_reset_nested_to_after(
    default_route: Route,
    nested_routes: Vec<Route>,
    after_millis: u32,
) -> Route {
    let boxed_nested_routes = nested_routes.into_iter().map(BoxedRoute::new).map(Arc::new);

    let mut routes = Vec::with_capacity(boxed_nested_routes.len() + 1);
    routes.push(BoxedRoute::new(default_route).into());
    routes.extend(boxed_nested_routes);

    Route::LoadAndReset { reset_to: routes, after_millis }
}

/// Where the previous send starts when a new recipient or send kind replaces it
fn replaced_send_start(routes: &[Route], route: &Route) -> Option<usize> {
    let Route::Send(send) = route else { return None };
    let kind = send.session_kind()?;
    let wallet_id = send.wallet_id();

    let new_payment = matches!(send, SendRoute::SetAmount { request: Some(_), .. });
    let replaces_send = routes.iter().any(|open| match open {
        Route::Send(open) => {
            open.wallet_id() == wallet_id
                && (new_payment || open.session_kind().is_some_and(|open| open != kind))
        }
        _ => false,
    });

    if !replaces_send {
        return None;
    }

    routes.iter().position(|open| open.is_send_from(wallet_id))
}

use std::hash::{Hash as _, Hasher as _};

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Object)]
pub struct RouteFactory;

#[uniffi::export]
impl RouteFactory {
    #[uniffi::constructor]
    pub const fn new() -> Self {
        Self
    }

    /// The nested routes once `route` is pushed onto `routes`, when the push replaces an open
    /// send, or none when `route` is pushed as usual
    ///
    /// Both platforms keep one send session per wallet. A payment with a recipient starts a
    /// fresh session even for the same kind of send, so it cannot inherit a draft amount.
    /// The caller must end the old session before installing these routes
    pub fn routes_replacing_open_send(
        &self,
        routes: Vec<Route>,
        route: Route,
    ) -> Option<Vec<Route>> {
        let replaced_from = replaced_send_start(&routes, &route)?;

        let mut routes = routes;
        routes.truncate(replaced_from);
        routes.push(route);
        Some(routes)
    }

    pub fn is_same_parent_route(&self, route: Route, route_to_check: Route) -> bool {
        if route == route_to_check {
            return true;
        }

        matches!(
            (route, route_to_check),
            (Route::SelectedWallet(_), Route::SelectedWallet(_))
                | (Route::NewWallet(_), Route::NewWallet(_))
        )
    }

    pub fn new_wallet_select(&self) -> Route {
        Route::NewWallet(NewWalletRoute::default())
    }

    pub fn new_hot_wallet(&self) -> Route {
        Route::NewWallet(NewWalletRoute::HotWallet(HotWalletRoute::default()))
    }

    pub const fn hot_wallet(&self, route: HotWalletRoute) -> Route {
        Route::NewWallet(NewWalletRoute::HotWallet(route))
    }

    pub const fn secret_words(&self, wallet_id: WalletId) -> Route {
        Route::SecretWords(wallet_id)
    }

    pub fn qr_import(&self) -> Route {
        ColdWalletRoute::QrCode.into()
    }

    pub fn load_and_reset_nested_to(
        &self,
        default_route: Route,
        nested_routes: Vec<Route>,
    ) -> Route {
        load_and_reset_nested_to_after(default_route, nested_routes, LOAD_AND_RESET_DELAY_MS)
    }

    pub fn load_and_reset_to(&self, reset_to: Route) -> Route {
        Self::load_and_reset_to_after(self, reset_to, LOAD_AND_RESET_DELAY_MS)
    }

    pub fn load_and_reset_to_after(&self, reset_to: Route, time: u32) -> Route {
        reset_to.load_and_reset_after(time)
    }

    pub const fn key_teleport_receive(&self) -> Route {
        Route::KeyTeleport(KeyTeleportRoute::Receive)
    }

    pub const fn key_teleport_send(&self) -> Route {
        Route::KeyTeleport(KeyTeleportRoute::Send)
    }

    #[uniffi::method(default(request = None))]
    pub const fn send_set_amount(
        &self,
        id: WalletId,
        request: Option<Arc<AddressWithNetwork>>,
    ) -> Route {
        let send = SendRoute::SetAmount { id, request };

        Route::Send(send)
    }

    pub fn send_confirm(
        &self,
        id: WalletId,
        details: Arc<ConfirmDetails>,
        mode: UnsignedPaymentMode,
        fee_bump: Option<FeeBumpConfirmContext>,
    ) -> Route {
        let args = SendRouteConfirmArgs {
            id,
            details,
            input: SendConfirmationInput::Unsigned { mode },
            fee_bump,
        };

        let send = SendRoute::Confirm(args);
        Route::Send(send)
    }

    /// `fee_bump` comes from the signed draft's saved record
    pub const fn send_confirm_signed_transaction(
        &self,
        id: WalletId,
        details: Arc<ConfirmDetails>,
        transaction: Arc<BitcoinTransaction>,
        fee_bump: Option<FeeBumpConfirmContext>,
    ) -> Route {
        let args = SendRouteConfirmArgs {
            id,
            details,
            input: SendConfirmationInput::SignedTransaction(transaction),
            fee_bump,
        };

        let send = SendRoute::Confirm(args);
        Route::Send(send)
    }

    /// `fee_bump` comes from the signed draft's saved record
    pub const fn send_confirm_signed_psbt(
        &self,
        id: WalletId,
        details: Arc<ConfirmDetails>,
        psbt: Arc<Psbt>,
        fee_bump: Option<FeeBumpConfirmContext>,
    ) -> Route {
        let args = SendRouteConfirmArgs {
            id,
            details,
            input: SendConfirmationInput::SignedPsbt(psbt),
            fee_bump,
        };

        let send = SendRoute::Confirm(args);
        Route::Send(send)
    }

    pub const fn send_hardware_export(&self, id: WalletId, details: Arc<ConfirmDetails>) -> Route {
        let send = SendRoute::HardwareExport { id, details };
        Route::Send(send)
    }

    pub const fn coin_control_send(&self, id: WalletId, utxos: Vec<Utxo>) -> Route {
        let send = SendRoute::CoinControlSetAmount { id, utxos };
        Route::Send(send)
    }

    pub const fn send(&self, send: SendRoute) -> Route {
        Route::Send(send)
    }

    pub fn nested_settings(&self, route: SettingsRoute) -> Vec<Route> {
        vec![SettingsRoute::Main.into(), route.into()]
    }

    pub fn nested_wallet_settings(&self, id: WalletId) -> Vec<Route> {
        vec![Route::Settings(SettingsRoute::Main), self.main_wallet_settings(id)]
    }

    pub fn main_wallet_settings(&self, id: WalletId) -> Route {
        self.wallet_settings(id, WalletSettingsRoute::Main)
    }

    pub const fn wallet_settings(&self, id: WalletId, route: WalletSettingsRoute) -> Route {
        Route::Settings(SettingsRoute::Wallet { id, route })
    }
}

impl TapSignerConfirmPinArgs {
    pub fn new_from_new_pin(args: TapSignerNewPinArgs, new_pin: String) -> Self {
        Self {
            tap_signer: args.tap_signer,
            starting_pin: args.starting_pin,
            chain_code: args.chain_code,
            new_pin,
            action: args.action,
        }
    }
}

#[uniffi::export]
impl Route {
    fn is_equal(&self, route_to_check: Route) -> bool {
        self == &route_to_check
    }

    #[uniffi::method(name = "isSameNavigationDestination")]
    fn is_same_navigation_destination(&self, route_to_check: Route) -> bool {
        match (self, route_to_check) {
            (
                Self::TransactionDetails { id: current_id, tx_id: current_tx_id },
                Self::TransactionDetails { id: next_id, tx_id: next_tx_id },
            ) => current_id == &next_id && current_tx_id == &next_tx_id,
            (current, next) => current == &next,
        }
    }

    #[uniffi::method(name = "stableHash")]
    fn stable_hash(&self) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.hash(&mut hasher);
        hasher.finish()
    }
}

impl From<SettingsRoute> for Route {
    fn from(settings_route: SettingsRoute) -> Self {
        Self::Settings(settings_route)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_payment_without_an_amount_replaces_the_previous_payment() {
        let factory = RouteFactory::new();
        let id = WalletId::preview_new_random();
        let address = "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm";
        let request =
            AddressWithNetwork::try_new(&format!("bitcoin:{address}?amount=0.005")).unwrap();
        let draft = factory.send_set_amount(id.clone(), Some(Arc::new(request)));
        let payment = factory
            .send_set_amount(id, Some(Arc::new(AddressWithNetwork::try_new(address).unwrap())));
        let settings = Route::Settings(SettingsRoute::Main);

        assert_eq!(
            factory.routes_replacing_open_send(vec![settings.clone(), draft], payment.clone()),
            Some(vec![settings, payment])
        );
    }

    #[test]
    fn a_send_of_another_kind_replaces_the_open_send_for_its_wallet() {
        let factory = RouteFactory::new();
        let wallet = WalletId::preview_new_random();
        let other_wallet = WalletId::preview_new_random();

        let normal = Route::Send(SendRoute::SetAmount { id: wallet.clone(), request: None });
        let coin_control_send =
            Route::Send(SendRoute::CoinControlSetAmount { id: wallet.clone(), utxos: vec![] });
        let coin_list = Route::CoinControl(CoinControlRoute::List(wallet));
        let settings = Route::Settings(SettingsRoute::Main);

        // a payment address scanned over a coin control send replaces it and its coin list
        let coin_control_open =
            vec![settings.clone(), coin_list.clone(), coin_control_send.clone()];
        assert_eq!(
            factory.routes_replacing_open_send(coin_control_open, normal.clone()),
            Some(vec![settings, normal.clone()])
        );

        // over the coin list alone there is no send to replace
        let list_open = vec![coin_list.clone()];
        assert_eq!(factory.routes_replacing_open_send(list_open, normal.clone()), None);

        // a send of the same kind, a send screen that continues one, and another wallet's send
        // are pushed as usual
        let normal_open = vec![normal.clone()];
        assert_eq!(factory.routes_replacing_open_send(normal_open, normal), None);

        let other_wallet_send =
            Route::Send(SendRoute::SetAmount { id: other_wallet, request: None });
        let pushed_other = factory
            .routes_replacing_open_send(vec![coin_list, coin_control_send], other_wallet_send);
        assert_eq!(pushed_other, None);
    }

    // regression for #916: a cold launch must not route to a wallet from another network
    #[test]
    fn startup_route_ignores_a_selected_wallet_from_another_network() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::test_support::ensure_tokio_runtime();
        crate::test_support::init_test_keychain();
        crate::app::reconcile::test_support::init_noop_updater();
        crate::database::test_support::delete_database();

        let stale_id =
            crate::wallet::test_support::select_mainnet_wallet_then_switch_to_empty_network();
        let router = Router::new();

        crate::wallet::test_support::restore_mainnet_after_network_switch(&stale_id);

        assert_ne!(router.default, Route::SelectedWallet(stale_id));
        assert_eq!(router.default, Route::NewWallet(NewWalletRoute::default()));
    }

    #[test]
    fn startup_route_selects_the_fallback_for_a_stale_selection() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::test_support::ensure_tokio_runtime();
        crate::test_support::init_test_keychain();
        crate::app::reconcile::test_support::init_noop_updater();
        crate::database::test_support::delete_database();

        let mnemonic: bip39::Mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".parse().unwrap();
        let wallet = crate::wallet::Wallet::try_new_persisted_from_mnemonic_segwit(
            crate::wallet::metadata::WalletMetadata::preview_new(),
            mnemonic,
            None,
        )
        .expect("wallet persists");

        let database = Database::global();
        database.wallets.save_new_wallet_metadata(wallet.metadata.clone()).unwrap();
        let stale_id = WalletId::from("wallet-from-another-network".to_string());
        database.global_config.select_wallet(stale_id.clone()).unwrap();

        let route = startup_route(&database);
        let selected = database.global_config.selected_wallet().expect("fallback is selected");
        let SelectedWalletTarget { network, mode } =
            database.global_config.wallet_target().unwrap();
        let fallback_exists = matches!(database.wallets.get(&selected, network, mode), Ok(Some(_)));

        crate::wallet::test_support::remove_wallet(&wallet.id);
        let _ = database.global_config.clear_selected_wallet();

        // tests that skip the global state lock can save a newer wallet mid-run, so the
        // fallback is any wallet on the active target rather than always this one
        assert_ne!(selected, stale_id);
        assert!(fallback_exists, "fallback {selected} is not on the active target");
        assert_eq!(route, Route::SelectedWallet(selected));
    }

    #[test]
    fn transaction_details_with_same_wallet_and_txid_are_same_navigation_destination() {
        let wallet_id = WalletId::from("wallet-id".to_string());
        let tx_id = Arc::new(TxId::preview_new());

        let current = Route::TransactionDetails { id: wallet_id.clone(), tx_id: tx_id.clone() };
        let next = Route::TransactionDetails { id: wallet_id, tx_id };

        assert!(current.is_same_navigation_destination(next));
    }

    #[test]
    fn transaction_details_for_different_wallets_are_different_navigation_destinations() {
        let tx_id = Arc::new(TxId::preview_new());
        let current = Route::TransactionDetails {
            id: WalletId::from("wallet-one".to_string()),
            tx_id: tx_id.clone(),
        };

        let next =
            Route::TransactionDetails { id: WalletId::from("wallet-two".to_string()), tx_id };

        assert!(!current.is_same_navigation_destination(next));
    }

    #[test]
    fn transaction_details_for_different_txids_are_different_navigation_destinations() {
        let wallet_id = WalletId::from("wallet-id".to_string());
        let current = Route::TransactionDetails {
            id: wallet_id.clone(),
            tx_id: Arc::new(TxId::preview_new()),
        };

        let next =
            Route::TransactionDetails { id: wallet_id, tx_id: Arc::new(TxId::preview_new()) };

        assert!(!current.is_same_navigation_destination(next));
    }

    #[test]
    fn non_transaction_routes_use_full_route_equality_for_navigation_destination() {
        let current = Route::SelectedWallet(WalletId::from("wallet-one".to_string()));
        let matching = Route::SelectedWallet(WalletId::from("wallet-one".to_string()));
        let different = Route::SelectedWallet(WalletId::from("wallet-two".to_string()));

        assert!(current.is_same_navigation_destination(matching));
        assert!(!current.is_same_navigation_destination(different));
    }
}

#[uniffi::export]
impl TapSignerRoute {
    fn is_equal(&self, other: TapSignerRoute) -> bool {
        self == &other
    }
}

#[uniffi::export]
fn tap_signer_confirm_pin_args_new_from_new_pin(
    args: TapSignerNewPinArgs,
    new_pin: String,
) -> TapSignerConfirmPinArgs {
    TapSignerConfirmPinArgs::new_from_new_pin(args, new_pin)
}
