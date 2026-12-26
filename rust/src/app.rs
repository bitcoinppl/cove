//! `AppManager`

pub mod alert_state;
pub mod full_wipe;
pub mod reconcile;

use crate::database::global_config::SelectedWalletTarget;
use std::{
    sync::{Arc, LazyLock},
    time::{Duration, UNIX_EPOCH},
};

use backon::{ConstantBuilder, Retryable as _};

use crate::{
    color_scheme::ColorSchemeSelection,
    database::{Database, error::DatabaseError, read_health},
    fee_client::{FEE_CLIENT, FeeResponse},
    fiat::{
        FiatCurrency,
        client::{FIAT_CLIENT, PriceResponse},
    },
    keychain::{Keychain, KeychainError},
    manager::cloud_backup_manager::CLOUD_BACKUP_MANAGER,
    manager::deferred_dispatch::{DeferredDispatch, Dispatchable},
    manager::key_teleport_manager::RustKeyTeleportManager,
    manager::reconcile_channel::ReconcileChannel,
    manager::wallet_manager::payjoin::PayjoinFeeHelp,
    network::Network,
    node::{Node, client::NodeClient},
    router::{
        LOAD_AND_RESET_DELAY_MS, NewWalletRoute, Route, RouteFactory, Router,
        WALLET_SELECTION_LOAD_AND_RESET_DELAY_MS, load_and_reset_nested_to_after,
    },
    wallet::deletion::{
        PreparedFullWipe, PreparedWalletDeletion, WalletDeletionFailure, WalletDeletionIntent,
        WalletInventoryFailure, targets_from_inventory,
    },
    wallet::metadata::{WalletId, WalletMetadata},
    wallet_lifecycle::{
        ShutdownAttemptId, ShutdownDeadlineTier, WalletLifecycleCoordinator, WalletLifecycleFailure,
    },
};
use cove_macros::impl_default_for;
use cove_types::BlockSizeLast;
use cove_util::ResultExt as _;
use full_wipe::FullWipeCompletion;
use once_cell::sync::OnceCell;
use parking_lot::RwLock;
use reconcile::{AppStateReconcileMessage as AppMessage, FfiReconcile, Updater};
use tracing::{debug, error, warn};

pub static APP: OnceCell<App> = OnceCell::new();

#[derive(Clone, Debug, uniffi::Record)]
pub struct AppState {
    router: Router,
}

impl_default_for!(AppState);
impl AppState {
    pub fn new() -> Self {
        Self { router: Router::new() }
    }
}

fn wallet_selection_loading_route(id: WalletId, next_route: Option<Route>) -> Route {
    let wallet_route = Route::SelectedWallet(id);

    if let Some(next_route) = next_route {
        return load_and_reset_nested_to_after(
            wallet_route,
            vec![next_route],
            WALLET_SELECTION_LOAD_AND_RESET_DELAY_MS,
        );
    }

    wallet_route.load_and_reset_after(WALLET_SELECTION_LOAD_AND_RESET_DELAY_MS)
}

#[derive(Clone, Debug)]
pub struct App {
    state: Arc<RwLock<AppState>>,
    reconcile: ReconcileChannel<AppMessage>,
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum AppAction {
    UpdateRoute { routes: Vec<Route> },
    PushRoute(Route),
    PopRoute,
    SelectWallet { id: WalletId },
    SelectLatestOrNewWallet,
    ChangeNetwork { network: Network },
    ChangeColorScheme(ColorSchemeSelection),
    ChangeFiatCurrency(FiatCurrency),
    ChangePayjoinFeeHelp(PayjoinFeeHelp),
    SetSelectedNode(Node),
    UpdateFiatPrices,
    UpdateFees,
    RefreshAfterImport,
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Error, thiserror::Error)]
#[uniffi::export(Display)]
pub enum AppError {
    #[error("prices error: {0}")]
    PricesError(String),
    #[error("fees error: {0}")]
    FeesError(String),
    #[error("wallet selection error: {0}")]
    WalletSelection(String),
    #[error("wallet lifecycle error: {0}")]
    WalletLifecycle(WalletLifecycleFailure),
    #[error("wallet inventory error: {0}")]
    WalletInventory(WalletInventoryFailure),
    #[error("wallet deletion error: {0}")]
    WalletDeletion(WalletDeletionFailure),
    #[error("local data reset error: {0}")]
    LocalDataReset(LocalDataResetFailure),
}

/// Phase of a failed device-local reset after wallet deletion
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum LocalDataResetStage {
    /// Remaining Cove wallet keychain entries
    WalletKeychain,
    /// Persisted KeyTeleport receive session
    KeyTeleport,
    /// Orphan BDK stores and wallet-data directories
    WalletArtifacts,
    /// Cloud Backup local keychain or in-process state
    CloudBackup,
    /// Restore markers and locks
    RestoreState,
    /// Root data-directory durability synchronization
    RootDirectorySync,
    /// Diagnostics logs
    Diagnostics,
    /// Built-in Tor's network directory and guard state
    Tor,
    /// Main database reset and reinitialization
    Database,
}

/// Typed context for a failed post-wallet local reset phase
#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Record)]
pub struct LocalDataResetFailure {
    /// Cleanup phase that failed
    pub stage: LocalDataResetStage,
    /// Underlying source error without duplicated phase context
    pub source_detail: String,
}

impl std::fmt::Display for LocalDataResetFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.source_detail)
    }
}

impl std::error::Error for LocalDataResetFailure {}

type Error = AppError;

impl_default_for!(App);
impl App {
    /// Create a new instance of the app
    fn new() -> Self {
        crate::logging::init();

        // storage must be bootstrapped before any database access
        // bootstrap() should already be called from the front-end, this is a safety net
        crate::bootstrap::ensure_storage_bootstrapped().expect("storage bootstrap failed");

        // Set up the updater channel
        let reconcile = ReconcileChannel::new(1000);

        Updater::init(reconcile.sender().clone());
        let state = Arc::new(RwLock::new(AppState::new()));

        #[cfg(debug_assertions)]
        {
            // Create a background thread which checks for deadlocks every 10s
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    let deadlocks = parking_lot::deadlock::check_deadlock();
                    if deadlocks.is_empty() {
                        continue;
                    }

                    error!("{} deadlocks detected", deadlocks.len());
                    for (i, threads) in deadlocks.iter().enumerate() {
                        error!("Deadlock #{}", i);
                        for t in threads {
                            error!("Thread Id {:#?}", t.thread_id());
                            error!("{:#?}", t.backtrace());
                        }
                    }
                }
            });
        }

        Self { reconcile, state }
    }

    /// Fetch global instance of the app, or create one if it doesn't exist
    pub fn global() -> &'static Self {
        APP.get_or_init(Self::new)
    }

    /// Return the current prices and check if an update is needed
    pub fn prices(&self) -> Option<PriceResponse> {
        FIAT_CLIENT.prices()
    }

    /// Return the current fees and check if an update is needed
    pub fn fees(&self) -> Option<FeeResponse> {
        FEE_CLIENT.fees()
    }

    /// Handle event received from frontend
    pub fn handle_action(&self, event: AppAction) {
        if let Err(error) = self.handle_action_result(event) {
            error!("Unable to handle app action: {error}");
        }
    }

    /// Handle event received from frontend and report action errors
    pub fn handle_action_result(&self, event: AppAction) -> Result<(), AppError> {
        // handle event
        let state = self.state.clone();
        match event {
            AppAction::UpdateRoute { routes } => {
                debug!("route change old: {:?}, new: {:?}", state.read().router.routes, routes);

                state.write().router.routes = routes;
            }

            AppAction::ChangeNetwork { network } => {
                debug!("network change, new: {:?}", network);

                Database::global()
                    .global_config
                    .set_selected_network(network)
                    .expect("failed to set network, please report this bug");

                refresh_selected_block_height();
            }

            AppAction::ChangeColorScheme(color_scheme) => {
                debug!("color scheme change, new: {:?}", color_scheme);

                Database::global()
                    .global_config
                    .set_color_scheme(color_scheme)
                    .expect("failed to set color scheme, please report this bug");
            }

            AppAction::SetSelectedNode(node) => {
                debug!("selected node change, new: {:?}", node);

                match Database::global().global_config.set_selected_node(&node) {
                    Ok(()) => refresh_selected_block_height(),
                    Err(error) => {
                        error!("Unable to set selected node: {error}");
                    }
                }
            }

            AppAction::UpdateFiatPrices => {
                debug!("updating fiat prices");

                cove_tokio::task::spawn(async move {
                    match FIAT_CLIENT.get_or_fetch_prices().await {
                        Ok(prices) => {
                            Updater::send_update(AppMessage::FiatPricesChanged(prices.into()));
                        }
                        Err(error) => {
                            error!("unable to update prices: {error:?}");
                        }
                    }
                });
            }

            AppAction::UpdateFees => {
                debug!("updating fees");

                cove_tokio::task::spawn(async move {
                    match FEE_CLIENT.fetch_and_get_fees().await {
                        Ok(fees) => {
                            Updater::send_update(AppMessage::FeesChanged(fees));
                        }
                        Err(error) => {
                            error!("unable to get fees: {error:?}");
                        }
                    }
                });
            }

            AppAction::ChangeFiatCurrency(fiat_currency) => {
                if let Err(error) =
                    Database::global().global_config.set_fiat_currency(fiat_currency)
                {
                    error!("unable to set fiat currency: {error}");
                }
            }

            AppAction::ChangePayjoinFeeHelp(fee_help) => {
                if let Err(error) = Database::global().global_config.set_payjoin_fee_help(fee_help)
                {
                    error!("unable to set Payjoin fee help: {error}");
                }
            }

            AppAction::PushRoute(route) => {
                let updated = self.state.write().router.push(route);
                if let Some(routes) = updated {
                    Updater::send_update(AppMessage::RouteUpdated(routes));
                }
            }

            AppAction::PopRoute => {
                self.state.write().router.routes.pop();
                let routes = self.state.read().router.routes.clone();
                Updater::send_update(AppMessage::RouteUpdated(routes));
            }

            AppAction::SelectWallet { id } => {
                FfiApp::global().select_wallet(id, None).map_err_str(AppError::WalletSelection)?;
            }

            AppAction::SelectLatestOrNewWallet => {
                FfiApp::global().select_latest_or_new_wallet()?;
            }

            AppAction::RefreshAfterImport => {
                debug!("refreshing state after backup import");
                Updater::send_update(AppMessage::WalletsChanged);
                Updater::send_update(AppMessage::DatabaseUpdated);

                // reconcile restored settings so frontends update without restart
                let config = &Database::global().global_config;

                Updater::send_update(AppMessage::SelectedNetworkChanged(config.selected_network()));

                match config.color_scheme() {
                    Ok(scheme) => Updater::send_update(AppMessage::ColorSchemeChanged(scheme)),
                    Err(e) => warn!("failed to read color scheme after import: {e}"),
                }

                match config.fiat_currency() {
                    Ok(fiat) => Updater::send_update(AppMessage::FiatCurrencyChanged(fiat)),
                    Err(e) => warn!("failed to read fiat currency after import: {e}"),
                }

                Updater::send_update(AppMessage::PayjoinFeeHelpChanged(
                    config.selected_payjoin_fee_help(),
                ));

                Updater::send_update(AppMessage::SelectedNodeChanged(config.selected_node()));
            }
        }

        Ok(())
    }

    pub fn listen_for_updates(&self, updater: Box<dyn FfiReconcile>) {
        self.reconcile.listen_sink(updater);
    }

    pub fn get_state(&self) -> AppState {
        self.state.read().clone()
    }
}

/// Representation of our app over FFI. Essenially a wrapper of [`App`].
#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Object)]
pub struct FfiApp;

#[uniffi::export(async_runtime = "tokio")]
impl FfiApp {
    /// FFI constructor which wraps in an Arc
    #[uniffi::constructor(name = "new")]
    pub fn global() -> Arc<Self> {
        Arc::new(Self)
    }

    /// Find tapsigner wallet by card ident
    /// Get the backup for the tap signer
    #[uniffi::method]
    pub fn find_tap_signer_wallet(
        &self,
        tap_signer: &cove_tap_card::TapSigner,
    ) -> Option<WalletMetadata> {
        let ident = &tap_signer.card_ident;
        let SelectedWalletTarget { network, mode } =
            Database::global().global_config.wallet_target().ok()?;

        match Database::global().wallets().find_by_tap_signer_ident(ident, network, mode) {
            Ok(result) => result,
            Err(e) => {
                error!("Failed to look up tap signer wallet by ident {ident}: {e}");
                None
            }
        }
    }

    /// Get the backup for the tap signer
    #[uniffi::method]
    pub fn get_tap_signer_backup(
        &self,
        tap_signer: &cove_tap_card::TapSigner,
    ) -> Result<Option<Vec<u8>>, KeychainError> {
        let Some(metadata) = self.find_tap_signer_wallet(tap_signer) else {
            debug!("Unable to find wallet with card ident {}", tap_signer.card_ident);
            return Ok(None);
        };

        let keychain = Keychain::global();
        keychain
            .get_tap_signer_backup(&metadata.id)
            .map(|backup| backup.map(|bytes| bytes.to_vec()))
    }

    /// Save the backup for the tap signer in the keychain
    #[uniffi::method]
    pub fn save_tap_signer_backup(
        &self,
        tap_signer: &cove_tap_card::TapSigner,
        backup: Vec<u8>,
    ) -> bool {
        let Some(metadata) = self.find_tap_signer_wallet(tap_signer) else {
            debug!("Unable to find wallet with card ident {}", tap_signer.card_ident);
            return false;
        };
        let Ok(_persistence) =
            WalletLifecycleCoordinator::global().begin_persistence_operation(metadata.id.clone())
        else {
            return false;
        };

        let keychain = Keychain::global();
        match keychain.save_tap_signer_backup(&metadata.id, &backup) {
            Ok(()) => {
                CLOUD_BACKUP_MANAGER.handle_wallet_backup_change(metadata.id.clone());
                true
            }
            Err(e) => {
                error!("Failed to save tap signer backup for {}: {e}", metadata.id);
                false
            }
        }
    }

    pub fn version(&self) -> String {
        crate::build::version()
    }

    pub fn git_short_hash(&self) -> String {
        crate::build::git_short_hash()
    }

    pub fn git_branch(&self) -> String {
        crate::build::git_branch()
    }

    /// Check if there's any wallets
    pub fn has_wallets(&self) -> bool {
        self.num_wallets() > 0
    }

    /// Whether the host app should render onboarding instead of the main app
    pub fn needs_onboarding(&self) -> bool {
        !Database::global().global_flag.is_onboarding_complete()
    }

    /// Number of wallets
    pub fn num_wallets(&self) -> u16 {
        let Ok(SelectedWalletTarget { network, mode }) =
            Database::global().global_config.wallet_target()
        else {
            return 0;
        };
        read_health::observe("wallet count", Database::global().wallets().len(network, mode))
            .unwrap_or(0)
    }

    /// Load and reset the default route after default delay
    pub fn load_and_reset_default_route(&self, route: Route) {
        self.load_and_reset_default_route_after(route, LOAD_AND_RESET_DELAY_MS);
    }

    /// Load and reset the default route
    /// Shows a loading screen, and then resets the default route
    pub fn load_and_reset_default_route_after(&self, route: Route, after_millis: u32) {
        let loading_route = route.load_and_reset_after(after_millis);
        self.reset_default_route_to(loading_route);
    }

    // MARK: Routes
    /// Reset the default route, with a nested route
    pub fn reset_nested_routes_to(&self, default_route: Route, nested_routes: Vec<Route>) {
        let loading_route = RouteFactory.load_and_reset_nested_to(default_route, nested_routes);
        debug!("loading and resetting default route to: {:?}", loading_route);
        self.reset_default_route_to(loading_route);
    }

    /// Reset to the default route with nested routes, only used by the `LoadingAndResetContainer`
    pub fn reset_after_loading(&self, to: Vec<Route>) {
        let Some(default_route) = to.first().cloned() else {
            return;
        };

        let nested_routes = to.into_iter().skip(1).collect::<Vec<_>>();

        self.inner()
            .state
            .write()
            .router
            .reset_nested_routes_to(default_route.clone(), nested_routes.clone());

        Updater::send_update(AppMessage::DefaultRouteChanged(default_route, nested_routes));
    }

    /// Change the default route, and reset the routes
    pub fn reset_default_route_to(&self, route: Route) {
        debug!("changing default route to: {:?}", route);
        self.inner().state.write().router.reset_routes_to(route.clone());
        Updater::send_update(AppMessage::DefaultRouteChanged(route, vec![]));
    }

    pub fn state(&self) -> AppState {
        self.inner().get_state()
    }

    /// check if the router has any routes to go back to
    pub fn can_go_back(&self) -> bool {
        !self.state().router.routes.is_empty()
    }

    pub fn network(&self) -> Network {
        Database::global().global_config.selected_network()
    }

    pub fn new_key_teleport_manager(&self) -> Arc<RustKeyTeleportManager> {
        RustKeyTeleportManager::new()
    }

    pub fn can_key_teleport_send(&self, wallet_id: WalletId) -> bool {
        crate::manager::key_teleport_manager::is_send_eligible_wallet_id(&wallet_id)
    }

    #[uniffi::method]
    pub fn prices(&self) -> Result<PriceResponse, Error> {
        App::global().prices().ok_or_else(|| Error::PricesError("no prices saved".to_string()))
    }

    #[uniffi::method]
    pub fn fees(&self) -> Result<FeeResponse, Error> {
        App::global().fees().ok_or_else(|| Error::FeesError("no fees saved".to_string()))
    }

    /// Delete a wallet with a corrupted database, cleaning up all associated data
    pub async fn delete_corrupted_wallet(&self, id: WalletId) -> Result<(), Error> {
        delete_wallet_with_tier(id.clone(), ShutdownDeadlineTier::Initial, None).await?;
        self.finish_wallet_deletion(id, WalletDeletionPresentation::ShowSelectedWallet);
        Ok(())
    }

    /// Retry a corrupted-wallet deletion after a typed shutdown block
    pub async fn retry_delete_corrupted_wallet(
        &self,
        id: WalletId,
        attempt_id: ShutdownAttemptId,
    ) -> Result<(), Error> {
        delete_wallet_with_tier(id.clone(), ShutdownDeadlineTier::Retry, Some(attempt_id)).await?;
        self.finish_wallet_deletion(id, WalletDeletionPresentation::ShowSelectedWallet);
        Ok(())
    }

    /// Cancel a blocked normal or corrupted wallet-deletion retry
    pub fn cancel_wallet_deletion_attempt(&self, attempt_id: ShutdownAttemptId) {
        WalletLifecycleCoordinator::global().cancel_attempt(&attempt_id);
    }

    /// DANGER: This will wipe all wallet data on this device
    ///
    /// Returns the committed post-wipe state the frontend applies before releasing authentication
    pub fn dangerous_wipe_all_data(&self) -> Result<FullWipeCompletion, Error> {
        run_lifecycle_sync(wipe_all_data_with_tier(ShutdownDeadlineTier::Initial, None))
    }

    /// Retry a full wipe after a typed shutdown block
    pub fn retry_dangerous_wipe_all_data(
        &self,
        attempt_id: ShutdownAttemptId,
    ) -> Result<FullWipeCompletion, Error> {
        run_lifecycle_sync(wipe_all_data_with_tier(ShutdownDeadlineTier::Retry, Some(attempt_id)))
    }

    /// Cancel a blocked full-wipe retry without changing local data
    pub fn cancel_dangerous_wipe(&self, attempt_id: ShutdownAttemptId) {
        WalletLifecycleCoordinator::global().cancel_attempt(&attempt_id);
    }

    /// Frontend calls this method to send events to the rust application logic
    #[uniffi::method(name = "dispatch")]
    fn ffi_dispatch(&self, action: AppAction) -> Result<(), Error> {
        self.inner().handle_action_result(action)
    }

    pub fn listen_for_updates(&self, updater: Box<dyn FfiReconcile>) {
        self.inner().listen_for_updates(updater);
    }

    /// Fetch external data (prices, fees) with retry logic, called after AppManager creation
    pub async fn init_data(&self) {
        // get / update prices
        cove_tokio::task::spawn(async move {
            let init_result = (|| crate::fiat::client::init_prices())
                .retry(
                    ConstantBuilder::default()
                        .with_delay(Duration::from_secs(120))
                        .with_max_times(5),
                )
                .notify(|err, _| warn!("unable to init prices: {err}, trying again"))
                .await;

            if init_result.is_err() {
                error!("unable to get prices, giving up");
                return;
            }

            let fetched = FIAT_CLIENT.get_or_fetch_prices().await;
            FIAT_CLIENT.record_refresh(&fetched.as_ref().map(|_| ()));
            if let Ok(prices) = fetched {
                Updater::send_update(AppMessage::FiatPricesChanged(prices.into()));
            }
        });

        // get / update fees
        cove_tokio::task::spawn(async move {
            // init fees from database cache or network and update the UI
            crate::fee_client::init_and_update_fees().await;
        });

        refresh_selected_block_height();
    }
}

fn run_lifecycle_sync<T>(
    future: impl std::future::Future<Output = Result<T, AppError>> + Send + 'static,
) -> Result<T, AppError>
where
    T: Send + 'static,
{
    match cove_tokio::try_block_on(future) {
        Ok(result) => result,
        Err(cove_tokio::RuntimeBridgeError::Unavailable) => {
            Err(AppError::WalletLifecycle(WalletLifecycleFailure::RuntimeUnavailable))
        }
        Err(cove_tokio::RuntimeBridgeError::RuntimeThreadCall) => {
            Err(AppError::WalletLifecycle(WalletLifecycleFailure::RuntimeThreadCall))
        }
    }
}

pub(crate) async fn delete_wallet_with_tier(
    wallet_id: WalletId,
    tier: ShutdownDeadlineTier,
    retry: Option<ShutdownAttemptId>,
) -> Result<(), AppError> {
    let database = Database::global();
    let inventory = database.wallets.complete_inventory().map_err(AppError::WalletInventory)?;
    if tier == ShutdownDeadlineTier::Initial
        && matches!(
            crate::wallet::deletion::resolve_intent(&wallet_id, inventory),
            WalletDeletionIntent::AlreadyAbsent
        )
    {
        return Ok(());
    }

    let lifecycle = WalletLifecycleCoordinator::global()
        .prepare_wallet_deletion(wallet_id.clone(), tier, retry.as_ref())
        .await
        .map_err(AppError::WalletLifecycle)?;

    let inventory = database.wallets.complete_inventory().map_err(AppError::WalletInventory)?;
    let WalletDeletionIntent::Registered(target) =
        crate::wallet::deletion::resolve_intent(&wallet_id, inventory)
    else {
        return Ok(());
    };

    let deletion = PreparedWalletDeletion::new(lifecycle, target).delete();

    // Secrets are removed first, so a partway failure can leave the wallet listed without its
    // keychain items. Tell Cloud Backup either way so Turn Off and the inventory re-read the
    // keychain instead of trusting a Held snapshot from before the deletion (#1162)
    if let Some(cloud_backup) = LazyLock::get(&CLOUD_BACKUP_MANAGER) {
        cloud_backup.handle_local_wallets_changed();
    }

    deletion.map_err(AppError::WalletDeletion)
}

async fn wipe_all_data_with_tier(
    tier: ShutdownDeadlineTier,
    retry: Option<ShutdownAttemptId>,
) -> Result<FullWipeCompletion, AppError> {
    let _portfolio = crate::manager::portfolio_manager::PortfolioBarrier::enter();
    let database = Database::global();

    // a failed bucket read must stop before actor shutdown or destructive work
    database.wallets.complete_inventory().map_err(AppError::WalletInventory)?;

    let lifecycle = WalletLifecycleCoordinator::global()
        .prepare_full_wipe(tier, retry.as_ref())
        .await
        .map_err(AppError::WalletLifecycle)?;

    let cloud_reset = CLOUD_BACKUP_MANAGER.clone().prepare_local_reset().await.map_err(|_| {
        AppError::WalletLifecycle(WalletLifecycleFailure::CloudBackupRecoveryRequired)
    })?;

    let prepared = PreparedFullWipe::new(lifecycle, cloud_reset);
    let wipe_result = async {
        let inventory = database.wallets.complete_inventory().map_err(AppError::WalletInventory)?;

        let mut first_failure = None;
        for target in targets_from_inventory(inventory) {
            if let Err(error) = prepared.delete_wallet(&target) {
                first_failure.get_or_insert(error);
            }
        }

        if let Some(error) = first_failure {
            // same as single-wallet delete: secrets may already be gone for earlier targets
            if let Some(cloud_backup) = LazyLock::get(&CLOUD_BACKUP_MANAGER) {
                cloud_backup.handle_local_wallets_changed();
            }
            return Err(AppError::WalletDeletion(error));
        }

        prepared
            .delete_all_wallet_items()
            .map_err(|source| local_reset_error(LocalDataResetStage::WalletKeychain, source))?;

        let receive_session_reset = prepared
            .delete_key_teleport_receive_session()
            .map_err(|source| local_reset_error(LocalDataResetStage::KeyTeleport, source))?;

        prepared
            .purge_orphan_wallet_artifacts()
            .map_err(|source| local_reset_error(LocalDataResetStage::WalletArtifacts, source))?;

        // the supervisor owns the keychain namespace, so it clears it under the reset it holds
        prepared
            .clear_cloud_backup_local_state()
            .await
            .map_err(|source| local_reset_error(LocalDataResetStage::CloudBackup, source))?;

        cove_cspp::Cspp::<Keychain>::clear_cached_master_key();

        crate::backup::recovery::remove_all_restore_recovery_state()
            .map_err(|source| local_reset_error(LocalDataResetStage::RestoreState, source))?;

        std::fs::File::open(&*cove_common::consts::ROOT_DATA_DIR)
            .and_then(|directory| directory.sync_all())
            .map_err(|source| local_reset_error(LocalDataResetStage::RootDirectorySync, source))?;

        crate::diagnostics::clear_diagnostics_logs()
            .map_err(|source| local_reset_error(LocalDataResetStage::Diagnostics, source))?;

        // blocks connections until the database reset below, so a failed wipe can't leave Tor
        crate::tor::TorService::global()
            .stop_for_wipe()
            .map_err(|source| local_reset_error(LocalDataResetStage::Tor, source))?;

        let completed_onboarding = database
            .dangerous_reset_all_data()
            .map_err(|source| local_reset_error(LocalDataResetStage::Database, source))?;

        receive_session_reset.commit();
        Ok(completed_onboarding)
    }
    .await;

    let completed_onboarding = match wipe_result {
        Ok(completed_onboarding) => completed_onboarding,
        Err(error) => {
            // the database kept its Tor setting, so Tor picks up where it was
            crate::tor::TorService::global().restart();
            return Err(failed_wipe_error(error, prepared.resume_after_failure().await));
        }
    };

    // the wiped database has no Tor setting, so this turns Tor off
    crate::tor::TorService::global().restart();

    let completion = FullWipeCompletion::after_reset(completed_onboarding);
    completion.publish();

    // the database reset is the commit point, so a failed runtime reset must not turn the wipe
    // into an error that leaves frontends locked on the old state; dropping the reset permit
    // unblocks Cloud Backup writers and leaves Cloud Backup disabled, which matches the wiped data.
    // The log starts fresh after the reset and the wipe PIN can be entered under duress, so this
    // message must not mention the wipe
    if let Err(error) = prepared.complete_after_database_reset().await {
        error!("Cloud Backup runtime cleanup failed: {error}");
    }

    Ok(completion)
}

fn failed_wipe_error(
    wipe_error: AppError,
    cloud_recovery: Result<
        crate::manager::cloud_backup_manager::CloudBackupResetRecovery,
        crate::manager::cloud_backup_manager::CloudBackupError,
    >,
) -> AppError {
    match cloud_recovery {
        Ok(_) => wipe_error,
        Err(_) => AppError::WalletLifecycle(WalletLifecycleFailure::CloudBackupRecoveryRequired),
    }
}

pub(crate) fn purge_orphan_wallet_artifacts(
    cleanup: &crate::wallet::deletion::RecoveryCleanup,
) -> std::io::Result<()> {
    debug_assert!(cleanup.is_authorized());

    let root = &*cove_common::consts::ROOT_DATA_DIR;
    let mut store_files = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let name = entry?.file_name();
        if parse_bdk_wallet_artifact_name(&name)?.is_some() {
            store_files.push(name);
        }
    }

    // a migration leftover is named by adding to its live store's name, so reverse order removes
    // it first and startup recovery never restores a store this already removed
    store_files.sort_unstable();
    for name in store_files.iter().rev() {
        crate::bdk_store::BdkStore::remove_wallet_artifact(&root.join(name))?;

        #[cfg(test)]
        crate::wallet::deletion::test_support::durable_step(&name.to_string_lossy());
    }

    let wallet_data_root = cove_common::consts::wallet_data_dir_path();
    match std::fs::symlink_metadata(&wallet_data_root) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            purge_wallet_data_root(&wallet_data_root)?;
        }
        Ok(_) => std::fs::remove_file(wallet_data_root)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    std::fs::File::open(root)?.sync_all()
}

fn purge_wallet_data_root(wallet_data_root: &std::path::Path) -> std::io::Result<()> {
    let mut retained_unknown_entry = false;
    for entry in std::fs::read_dir(wallet_data_root)? {
        let entry = entry?;
        let wallet_id = match parse_wallet_id(&entry.file_name()) {
            Ok(wallet_id) => wallet_id,
            Err(error) => {
                retained_unknown_entry = true;
                warn!(
                    path = ?entry.path(),
                    reason = %error,
                    "skipping unknown wallet-data entry during destructive cleanup"
                );
                continue;
            }
        };

        crate::database::wallet_data::delete_wallet_data_directory_at_location(
            &wallet_id,
            wallet_data_root,
        )?;
    }

    if retained_unknown_entry {
        warn!(
            path = ?wallet_data_root,
            "retaining wallet-data root because it contains unknown entries"
        );
    } else {
        std::fs::remove_dir(wallet_data_root)?;
    }

    Ok(())
}

fn parse_bdk_wallet_artifact_name(name: &std::ffi::OsStr) -> std::io::Result<Option<WalletId>> {
    let Some(name) = name.to_str() else {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;

            if name.as_bytes().starts_with(crate::bdk_store::FILE_STORE_PREFIX.as_bytes()) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "wallet artifact name is not valid UTF-8",
                ));
            }
        }

        return Ok(None);
    };
    let Some(wallet_id) = crate::bdk_store::wallet_store_file_owner(name)? else {
        return Ok(None);
    };

    parse_wallet_id(std::ffi::OsStr::new(wallet_id)).map(Some)
}

fn parse_wallet_id(value: &std::ffi::OsStr) -> std::io::Result<WalletId> {
    let value = value.to_str().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "wallet id is not valid UTF-8")
    })?;

    let wallet_id = WalletId::from(value.to_string());
    crate::backup::recovery::ValidatedRestoreWalletId::validate(&wallet_id)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))?;

    Ok(wallet_id)
}

fn local_reset_error(stage: LocalDataResetStage, source: impl std::fmt::Display) -> AppError {
    AppError::LocalDataReset(LocalDataResetFailure { stage, source_detail: source.to_string() })
}

fn refresh_selected_block_height() {
    cove_tokio::task::spawn(async move {
        if let Err(error) = update_selected_block_height().await {
            warn!("unable to update block height: {error}");
        }
    });
}

async fn update_selected_block_height() -> Result<(), String> {
    let db = Database::global();
    let node = db.global_config.selected_node();
    let client = NodeClient::new(&node).await.map_err_str(std::convert::identity)?;
    let block_height = client.get_height().await.map_err_str(std::convert::identity)?;
    let last_seen = UNIX_EPOCH.elapsed().unwrap_or_default();

    db.global_cache
        .set_block_height(
            node.network,
            BlockSizeLast { block_height: block_height as u64, last_seen },
        )
        .map_err_str(std::convert::identity)?;

    Ok(())
}

impl FfiApp {
    /// Fetch global instance of the app, or create one if it doesn't exist
    fn inner(&self) -> &App {
        App::global()
    }

    /// Settle selection and routing after a wallet deletion completes
    ///
    /// Deletion already forgot the wallet in every selection key, so a selection that is still
    /// set belongs to another wallet and is kept. Only a lost selection falls back to the most
    /// recently active wallet, or to the new wallet flow when none remain
    pub(crate) fn finish_wallet_deletion(
        &self,
        id: WalletId,
        presentation: WalletDeletionPresentation,
    ) {
        Updater::send_update(AppMessage::ClearCachedWalletManager(id));

        let Some(selected) = surviving_selected_wallet() else {
            self.replace_deleted_selection();
            return;
        };

        match presentation {
            WalletDeletionPresentation::KeepRoute => {}
            WalletDeletionPresentation::ShowSelectedWallet => {
                if let Err(error) = self.select_wallet(selected, None) {
                    warn!("unable to show the selected wallet after deletion: {error}");
                    self.replace_deleted_selection();
                }
            }
        }
    }

    /// Move off a deleted selection, even when the wallet list cannot be read
    fn replace_deleted_selection(&self) {
        let Err(error) = self.select_latest_or_new_wallet() else { return };
        warn!("unable to select a wallet after deletion: {error}");

        // the current route may still name the deleted wallet, so never leave it in place
        self.load_and_reset_default_route(Route::NewWallet(NewWalletRoute::default()));
    }

    pub(crate) fn select_wallet(
        &self,
        id: WalletId,
        next_route: Option<Route>,
    ) -> Result<(), DatabaseError> {
        let mut deferred = DeferredDispatch::<AppAction>::new();
        deferred.queue(AppAction::UpdateFees);
        deferred.queue(AppAction::UpdateFiatPrices);

        // a wallet on another network loads only once that network is selected, as Settings
        // selects a wallet after changing the network
        let SelectedWalletTarget { network, mode } =
            Database::global().global_config.wallet_target()?;
        if let Some(wallet_network) = Database::global().wallets().network_of(&id, mode)?
            && wallet_network != network
        {
            Database::global().global_config.set_selected_network(wallet_network)?;
            refresh_selected_block_height();
        }

        Database::global().global_config.select_wallet(id.clone())?;

        self.reset_default_route_to(wallet_selection_loading_route(id, next_route));

        Ok(())
    }

    pub(crate) fn select_latest_or_new_wallet(&self) -> Result<(), AppError> {
        match self.select_latest_wallet() {
            Ok(()) => Ok(()),
            Err(SelectLatestWalletError::NoWalletsFound) => {
                self.load_and_reset_default_route(Route::NewWallet(NewWalletRoute::default()));
                Ok(())
            }
            Err(SelectLatestWalletError::WalletSelection(error)) => Err(error),
        }
    }

    fn select_latest_wallet(&self) -> Result<(), SelectLatestWalletError> {
        let database = Database::global();

        let wallets = database
            .wallets()
            .all_sorted_active()
            .map_err_prefix("unable to get sorted wallets", AppError::WalletSelection)
            .map_err(SelectLatestWalletError::WalletSelection)?;

        let latest_wallet = wallets.first().ok_or(SelectLatestWalletError::NoWalletsFound)?;

        self.select_wallet(latest_wallet.id.clone(), None)
            .map_err_prefix("unable to select latest wallet", AppError::WalletSelection)
            .map_err(SelectLatestWalletError::WalletSelection)?;

        Ok(())
    }
}

/// How the app presents a deletion that left another wallet selected
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalletDeletionPresentation {
    /// The deleting screen dismisses itself, so the current route stays in place
    KeepRoute,
    /// The deleted wallet may be the one on screen, so the selected wallet is shown again
    ShowSelectedWallet,
}

/// The selected wallet when it still exists in the current network and mode
///
/// A failed wallet read keeps the selection, since deletion already cleared any selection that
/// named the deleted wallet
fn surviving_selected_wallet() -> Option<WalletId> {
    let database = Database::global();
    let selected = database.global_config.selected_wallet()?;

    match database.wallets().all() {
        Ok(wallets) => wallets.iter().any(|wallet| wallet.id == selected).then_some(selected),
        Err(error) => {
            warn!("unable to read wallets after deletion, keeping the selection: {error}");
            Some(selected)
        }
    }
}

enum SelectLatestWalletError {
    NoWalletsFound,
    WalletSelection(AppError),
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::{App, Route};

    /// The routes pushed on top of the default route, for tests outside this module that
    /// check where a flow navigated
    pub(crate) fn routes() -> Vec<Route> {
        App::global().state.read().router.routes.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::cloud_backup_manager::{CloudBackupError, CloudBackupResetRecovery};
    use crate::router::SettingsRoute;
    use crate::{
        auth::{
            AuthType,
            trick_pin::{PinHash, TrickPin},
        },
        manager::auth_manager::AuthSettings,
    };

    #[test]
    fn orphan_sweep_removes_wallet_data_without_deleting_unknown_entries() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let wallet_data_root = temporary.path().join("wallets");
        let wallet_directory = wallet_data_root.join("wallet-one");
        let unknown_entry = wallet_data_root.join(".DS_Store");
        std::fs::create_dir_all(&wallet_directory).expect("create wallet directory");
        std::fs::write(wallet_directory.join("wallet-data"), b"wallet").expect("write wallet data");
        std::fs::write(&unknown_entry, b"unrelated").expect("write unknown entry");

        purge_wallet_data_root(&wallet_data_root).expect("purge wallet data");

        assert!(!wallet_directory.exists());
        assert!(unknown_entry.exists());
        assert!(wallet_data_root.exists());
    }

    #[test]
    fn orphan_sweep_parses_every_owned_bdk_artifact_shape() {
        for name in [
            "bdk_wallet_wallet-one.db",
            "bdk_wallet_sqlite_wallet-one.db",
            "bdk_wallet_sqlite_wallet-one.db-wal",
            "bdk_wallet_sqlite_wallet-one.db-shm",
            "bdk_wallet_sqlite_wallet-one.db-journal",
            "bdk_wallet_sqlite_wallet-one.db.switch-tmp",
            "bdk_wallet_sqlite_wallet-one.db.switch-tmp-wal",
            "bdk_wallet_sqlite_wallet-one.db.switch-tmp-shm",
            "bdk_wallet_sqlite_wallet-one.db.switch-tmp-journal",
            "bdk_wallet_sqlite_wallet-one.db.bak",
            "bdk_wallet_sqlite_wallet-one.db.bak-wal",
            "bdk_wallet_sqlite_wallet-one.db.bak-shm",
            "bdk_wallet_sqlite_wallet-one.db.enc.tmp",
            "bdk_wallet_sqlite_wallet-one.db.enc.tmp-wal",
            "bdk_wallet_sqlite_wallet-one.db.enc.tmp-shm",
        ] {
            assert_eq!(
                parse_bdk_wallet_artifact_name(std::ffi::OsStr::new(name)).unwrap(),
                Some(WalletId::from("wallet-one".to_string()))
            );
        }
    }

    #[test]
    fn orphan_sweep_rejects_malformed_owned_artifact_name() {
        let error =
            parse_bdk_wallet_artifact_name(std::ffi::OsStr::new("bdk_wallet_sqlite_invalid/id.db"))
                .unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[cfg(unix)]
    #[test]
    fn orphan_sweep_ignores_unrelated_non_utf8_name() {
        use std::os::unix::ffi::OsStrExt as _;

        let name = std::ffi::OsStr::from_bytes(b"unrelated-\xFF");

        assert_eq!(parse_bdk_wallet_artifact_name(name).unwrap(), None);
    }

    #[test]
    fn failed_wipe_preserves_original_error_after_safe_cloud_recovery() {
        let wipe_error = local_reset_error(LocalDataResetStage::WalletArtifacts, "disk error");

        let error =
            failed_wipe_error(wipe_error.clone(), Ok(CloudBackupResetRecovery::SafelyDisabled));

        assert_eq!(error, wipe_error);
    }

    #[test]
    fn failed_wipe_requires_recovery_when_cloud_writers_cannot_resume_safely() {
        let wipe_error = local_reset_error(LocalDataResetStage::WalletArtifacts, "disk error");

        let error =
            failed_wipe_error(wipe_error, Err(CloudBackupError::Internal("resume failed".into())));

        assert_eq!(
            error,
            AppError::WalletLifecycle(WalletLifecycleFailure::CloudBackupRecoveryRequired)
        );
    }

    use crate::wallet::metadata::WalletMetadata;

    fn load_and_reset_targets(route: Route, expected_after_millis: u32) -> Vec<Route> {
        let Route::LoadAndReset { reset_to, after_millis } = route else {
            panic!("expected load-and-reset route");
        };

        assert_eq!(after_millis, expected_after_millis);

        reset_to.iter().map(|route| route.route()).collect()
    }

    #[test]
    fn wallet_selection_loading_route_uses_wallet_delay() {
        let wallet_id = WalletId::from("wallet-id".to_string());
        let route = wallet_selection_loading_route(wallet_id.clone(), None);

        let targets = load_and_reset_targets(route, WALLET_SELECTION_LOAD_AND_RESET_DELAY_MS);

        assert_eq!(targets, vec![Route::SelectedWallet(wallet_id)]);
    }

    #[test]
    fn wallet_selection_loading_route_preserves_nested_target() {
        let wallet_id = WalletId::from("wallet-id".to_string());
        let next_route = Route::NewWallet(NewWalletRoute::default());
        let route = wallet_selection_loading_route(wallet_id.clone(), Some(next_route.clone()));

        let targets = load_and_reset_targets(route, WALLET_SELECTION_LOAD_AND_RESET_DELAY_MS);

        assert_eq!(targets, vec![Route::SelectedWallet(wallet_id), next_route]);
    }

    #[test]
    fn dangerous_wipe_all_data_preserves_setup_and_resets_presentation_after_success() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();

        crate::test_support::ensure_tokio_runtime();
        crate::test_support::init_test_keychain();
        crate::database::test_support::init_test_database();

        let keychain = crate::test_support::shared_mock_keychain();
        keychain.reset();

        let mut first = WalletMetadata::preview_new();
        first.id = WalletId::preview_new_random();
        let mut second = WalletMetadata::preview_new();
        second.id = WalletId::preview_new_random();

        let database = Database::global();
        for metadata in [&first, &second] {
            database
                .wallets
                .save_restored_wallet_metadata(metadata.clone())
                .expect("wallet metadata is saved");
        }

        database.global_flag.mark_onboarding_complete().expect("onboarding completion is saved");
        database.global_config.select_wallet(first.id.clone()).expect("wallet is selected");
        database.global_config.set_auth_type(AuthType::Pin).expect("auth type is saved");
        for (trick_pin, pin) in [(TrickPin::WipeData, "333333"), (TrickPin::Decoy, "222222")] {
            let hash = PinHash::new(pin).expect("the PIN hashes");
            database.global_config.set_trick_pin(trick_pin, &hash).expect("the PIN is saved");
        }
        database
            .global_config
            .set_color_scheme(ColorSchemeSelection::Dark)
            .expect("color scheme is saved");
        database
            .global_config
            .set_payjoin_fee_help(PayjoinFeeHelp::DontHelp)
            .expect("Payjoin fee help is saved");
        FfiApp::global().reset_default_route_to(wallet_selection_loading_route(
            first.id.clone(),
            Some(Route::Settings(SettingsRoute::Main)),
        ));
        App::global().handle_action(AppAction::PushRoute(Route::Settings(SettingsRoute::About)));

        assert_eq!(database.global_config.selected_wallet(), Some(first.id.clone()));
        let stale_state = App::global().get_state();
        assert!(matches!(stale_state.router.default, Route::LoadAndReset { .. }));
        assert_eq!(stale_state.router.routes, vec![Route::Settings(SettingsRoute::About)]);

        let first_id = first.id.as_str();
        let second_id = second.id.as_str();
        let first_secret = format!("{first_id}::wallet_mnemonic");
        let first_xpub = format!("{first_id}::wallet_xpub");
        let first_descriptors = format!("{first_id}::wallet_public_descriptor");
        let first_tap_signer = format!("{first_id}::tap_signer_backup");
        let second_secret = format!("{second_id}::wallet_mnemonic");
        let second_xpub = format!("{second_id}::wallet_xpub");
        let second_descriptors = format!("{second_id}::wallet_public_descriptor");
        let second_tap_signer = format!("{second_id}::tap_signer_backup");
        let (failed_wallet, failed_secret) = if first.id.as_str() < second.id.as_str() {
            (&first, &first_secret)
        } else {
            (&second, &second_secret)
        };

        keychain.set_entries(vec![
            (&first_secret, "first secret"),
            (&first_xpub, "first xpub"),
            (&first_descriptors, "first descriptors"),
            (&first_tap_signer, "first backup"),
            (&second_secret, "second secret"),
            (&second_xpub, "second xpub"),
            (&second_descriptors, "second descriptors"),
            (&second_tap_signer, "second backup"),
        ]);
        keychain.fail_delete_at(1);

        let first_wipe = FfiApp::global().dangerous_wipe_all_data();

        let failure = match first_wipe {
            Err(AppError::WalletDeletion(failure)) => failure,
            other => panic!(
                "the failed wallet secret deletion must return its typed stage, got {other:?}"
            ),
        };
        assert_eq!(failure.stage, crate::wallet::deletion::WalletDeletionStage::Keychain);
        assert_eq!(
            database.wallets.all().expect("wallet metadata is read"),
            vec![failed_wallet.clone()],
            "the failed wallet row survives because the database was not reset"
        );
        assert!(
            keychain.get_entry(failed_secret).is_some(),
            "the injected wallet secret remains for the retry"
        );
        assert!(
            matches!(App::global().get_state().router.default, Route::LoadAndReset { .. }),
            "failed cleanup must not publish the success route"
        );
        assert_eq!(
            App::global().get_state().router.routes,
            stale_state.router.routes,
            "failed cleanup must keep the stale navigation stack"
        );
        assert!(
            Database::global().global_flag.is_onboarding_complete(),
            "failed cleanup must not clear completed onboarding"
        );

        keychain.fail_delete_at(usize::MAX);
        let completion = FfiApp::global().dangerous_wipe_all_data().expect("the retry succeeds");

        let app_state = App::global().get_state();
        assert_eq!(
            completion.router, app_state.router,
            "the returned completion carries the committed post-wipe router"
        );
        assert!(completion.wallets.is_empty(), "the returned completion has no wallets");
        assert!(!completion.needs_onboarding, "the returned completion keeps setup complete");
        assert_eq!(
            completion.auth,
            AuthSettings {
                auth_type: AuthType::None,
                is_wipe_data_pin_enabled: false,
                is_decoy_pin_enabled: false,
                trick_pin_notice: None,
            },
            "the returned completion drops the wiped PIN and trick PINs"
        );
        assert_eq!(
            completion.color_scheme,
            ColorSchemeSelection::System,
            "the returned completion carries the reset color scheme"
        );
        assert_eq!(
            completion.payjoin_fee_help,
            PayjoinFeeHelp::UpToOneInput,
            "the returned completion carries the reset Payjoin fee help"
        );

        assert_eq!(
            app_state.router.default,
            Route::NewWallet(NewWalletRoute::Select),
            "successful cleanup publishes the direct new-wallet route"
        );
        assert!(app_state.router.routes.is_empty(), "successful cleanup clears navigation stack");
        assert_eq!(
            Database::global()
                .wallets
                .get(&failed_wallet.id, failed_wallet.network, failed_wallet.wallet_mode)
                .expect("wallet metadata is read"),
            None,
            "the retry removes the failed wallet row"
        );
        assert!(
            Database::global().wallets.all().expect("wallet inventory is read").is_empty(),
            "successful cleanup removes every wallet"
        );
        assert!(
            Database::global().global_flag.is_onboarding_complete(),
            "successful cleanup preserves completed onboarding"
        );
        assert_eq!(
            Database::global().global_config.selected_wallet(),
            None,
            "successful cleanup clears the selected wallet"
        );

        keychain.reset();
    }

    mod wallet_deletion {
        use std::str::FromStr as _;

        use bip39::Mnemonic;
        use cove_types::network::Network;

        use super::{App, FfiApp, LOAD_AND_RESET_DELAY_MS, Route, wallet_selection_loading_route};
        use crate::{
            app::reconcile::{AppStateReconcileMessage, test_support::AppUpdateTap},
            database::{Database, test_support::RestoreSignetWallets},
            manager::{
                import_wallet_manager::import_mnemonic_with_target,
                wallet_manager::RustWalletManager,
            },
            router::{Router, SettingsRoute, WalletSettingsRoute},
            wallet::{
                Wallet,
                metadata::{WalletId, WalletMetadata, WalletMode, WalletType},
            },
        };

        const MNEMONIC_A: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        const MNEMONIC_B: &str =
            "legal winner thank year wave sausage worth useful legal winner thank yellow";
        const MNEMONIC_C: &str =
            "letter advice cage absurd amount doctor acoustic avoid letter advice cage above";

        /// Restores the wallets, selections, wallet target, and router these tests change
        ///
        /// Hold it after the global-state lock so it restores before the lock is released
        struct RestoreDeletionTestState {
            router: Router,

            // dropped after `drop` restores the router
            _wallets: RestoreSignetWallets,
        }

        impl RestoreDeletionTestState {
            /// Captures the current state, then starts from an empty signet main wallet list
            fn empty_signet() -> Self {
                crate::test_support::ensure_tokio_runtime();
                crate::test_support::init_test_keychain();
                let wallets = RestoreSignetWallets::empty();

                Self { router: App::global().get_state().router, _wallets: wallets }
            }
        }

        impl Drop for RestoreDeletionTestState {
            fn drop(&mut self) {
                App::global().state.write().router = self.router.clone();
            }
        }

        fn import(words: &str) -> WalletMetadata {
            let mnemonic = Mnemonic::from_str(words).unwrap();
            import_mnemonic_with_target(mnemonic, Network::Signet, WalletMode::Main).unwrap()
        }

        /// Imports a hardware wallet's public export into the current mode, as Paste does
        fn import_watch(words: &str) -> WalletMetadata {
            let mnemonic = Mnemonic::from_str(words).unwrap();
            let export =
                crate::wallet::test_support::public_descriptor_export(&mnemonic, Network::Signet);
            let metadata = Wallet::try_new_persisted_from_xpub(export).unwrap().metadata;
            assert_ne!(metadata.wallet_type, WalletType::Hot, "a public export imports watch-only");

            metadata
        }

        /// The wallet ids the cached-manager eviction named, in order
        fn evicted_managers(updates: &[AppStateReconcileMessage]) -> Vec<WalletId> {
            updates
                .iter()
                .filter_map(|update| match update {
                    AppStateReconcileMessage::ClearCachedWalletManager(id) => Some(id.clone()),
                    _ => None,
                })
                .collect()
        }

        /// The wallets the sidebar and Settings → All Wallets list for the current mode
        fn visible_wallet_ids() -> Vec<WalletId> {
            Database::global().wallets().all().unwrap().into_iter().map(|w| w.id).collect()
        }

        /// Delete through the wallet settings path, whose screen pops itself afterwards
        async fn delete_from_wallet_settings(id: &WalletId) {
            RustWalletManager::try_new(id.clone())
                .unwrap()
                .delete_wallet_internal()
                .await
                .expect("wallet deletion succeeds");
        }

        fn select_with_routes(id: &WalletId, routes: Vec<Route>) {
            Database::global().global_config.select_wallet(id.clone()).unwrap();
            FfiApp::global().reset_default_route_to(Route::SelectedWallet(id.clone()));
            App::global().state.write().router.routes = routes;
        }

        fn selected_wallet() -> Option<WalletId> {
            Database::global().global_config.selected_wallet()
        }

        fn signet_wallet_ids() -> Vec<WalletId> {
            Database::global()
                .wallets
                .get_all(Network::Signet, WalletMode::Main)
                .unwrap()
                .into_iter()
                .map(|wallet| wallet.id)
                .collect()
        }

        fn router() -> (Route, Vec<Route>) {
            let router = App::global().get_state().router;
            (router.default, router.routes)
        }

        // the selected wallet sits between two others so a first-wallet fallback is visible, and
        // the last is a public watch wallet so deleting a non-selected watch-only wallet is covered
        fn import_three_wallets() -> (WalletMetadata, WalletMetadata, WalletMetadata) {
            let first = import(MNEMONIC_A);
            let selected = import(MNEMONIC_B);
            let last = import_watch(MNEMONIC_C);

            (first, selected, last)
        }

        #[tokio::test]
        async fn deleting_a_non_selected_wallet_from_settings_keeps_the_selection_and_route() {
            let _guard = crate::test_support::global_state_test_lock().lock().await;
            let _restore = RestoreDeletionTestState::empty_signet();

            let (first, selected, last) = import_three_wallets();
            let settings_routes = vec![
                Route::Settings(SettingsRoute::Main),
                Route::Settings(SettingsRoute::AllWallets),
                Route::Settings(SettingsRoute::Wallet {
                    id: last.id.clone(),
                    route: WalletSettingsRoute::Main,
                }),
            ];
            select_with_routes(&selected.id, settings_routes.clone());
            let updates = AppUpdateTap::open();

            delete_from_wallet_settings(&last.id).await;

            assert_eq!(signet_wallet_ids(), vec![first.id.clone(), selected.id.clone()]);
            assert_eq!(selected_wallet(), Some(selected.id.clone()));
            assert_eq!(
                router(),
                (Route::SelectedWallet(selected.id.clone()), settings_routes),
                "the settings screen pops itself back to the untouched route"
            );

            let evicted = evicted_managers(&updates.drain());
            assert!(
                evicted.contains(&last.id),
                "eviction is requested for the deleted wallet's cached manager"
            );
            // the tap sees the whole process, so only this test's other wallets are checked
            assert!(
                !evicted.contains(&first.id) && !evicted.contains(&selected.id),
                "the remaining wallets keep their cached managers, got {evicted:?}"
            );
        }

        #[tokio::test]
        async fn deleting_a_non_selected_corrupted_wallet_shows_the_selected_wallet() {
            let _guard = crate::test_support::global_state_test_lock().lock().await;
            let _restore = RestoreDeletionTestState::empty_signet();

            let (first, selected, last) = import_three_wallets();
            select_with_routes(&selected.id, Vec::new());

            FfiApp::global().delete_corrupted_wallet(last.id).await.unwrap();

            assert_eq!(signet_wallet_ids(), vec![first.id, selected.id.clone()]);
            assert_eq!(selected_wallet(), Some(selected.id.clone()));
            assert_eq!(router(), (wallet_selection_loading_route(selected.id, None), vec![]));
        }

        #[tokio::test]
        async fn deleting_the_selected_wallet_moves_to_a_remaining_wallet_then_new_wallet() {
            let _guard = crate::test_support::global_state_test_lock().lock().await;
            let _restore = RestoreDeletionTestState::empty_signet();

            let remaining = import(MNEMONIC_A);
            let selected = import(MNEMONIC_B);
            select_with_routes(&selected.id, vec![Route::Settings(SettingsRoute::Main)]);
            let updates = AppUpdateTap::open();

            delete_from_wallet_settings(&selected.id).await;

            assert_eq!(signet_wallet_ids(), vec![remaining.id.clone()]);
            assert_eq!(selected_wallet(), Some(remaining.id.clone()));
            assert_eq!(
                router(),
                (wallet_selection_loading_route(remaining.id.clone(), None), vec![])
            );

            let evicted = evicted_managers(&updates.drain());
            assert!(
                evicted.contains(&selected.id),
                "eviction is requested for the deleted wallet's cached manager"
            );
            assert!(
                !evicted.contains(&remaining.id),
                "no eviction is requested for the newly selected wallet, got {evicted:?}"
            );

            delete_from_wallet_settings(&remaining.id).await;

            assert_eq!(signet_wallet_ids(), Vec::<WalletId>::new());
            assert_eq!(selected_wallet(), None);
            assert!(evicted_managers(&updates.drain()).contains(&remaining.id));
            assert_eq!(
                router(),
                (
                    Route::NewWallet(Default::default())
                        .load_and_reset_after(LOAD_AND_RESET_DELAY_MS),
                    vec![]
                )
            );
        }

        #[tokio::test]
        async fn deleting_the_last_decoy_wallet_shows_new_wallet_and_leaves_main_alone() {
            let _guard = crate::test_support::global_state_test_lock().lock().await;
            let _restore = RestoreDeletionTestState::empty_signet();
            let config = &Database::global().global_config;

            let main = import(MNEMONIC_A);
            assert_eq!(selected_wallet(), Some(main.id.clone()));

            config.set_decoy_mode().unwrap();
            let decoy = import_watch(MNEMONIC_C);
            assert_eq!(visible_wallet_ids(), vec![decoy.id.clone()]);
            select_with_routes(
                &decoy.id,
                vec![
                    Route::Settings(SettingsRoute::Main),
                    Route::Settings(SettingsRoute::Wallet {
                        id: decoy.id.clone(),
                        route: WalletSettingsRoute::Main,
                    }),
                ],
            );

            let updates = AppUpdateTap::open();
            delete_from_wallet_settings(&decoy.id).await;

            assert_eq!(visible_wallet_ids(), Vec::<WalletId>::new());
            assert_eq!(selected_wallet(), None);
            assert_eq!(
                router(),
                (
                    Route::NewWallet(Default::default())
                        .load_and_reset_after(LOAD_AND_RESET_DELAY_MS),
                    vec![]
                ),
                "an empty decoy scope offers a new wallet instead of a stale wallet route"
            );

            let evicted = evicted_managers(&updates.drain());
            assert!(
                evicted.contains(&decoy.id),
                "eviction is requested for the deleted wallet's cached manager"
            );
            // the tap sees the whole process, so only this test's other wallet is checked
            assert!(
                !evicted.contains(&main.id),
                "the main wallet keeps its cached manager, got {evicted:?}"
            );

            // the main scope never saw the decoy deletion
            config.set_main_mode().unwrap();
            assert_eq!(visible_wallet_ids(), vec![main.id.clone()]);
            assert_eq!(selected_wallet(), Some(main.id));
        }

        #[tokio::test]
        async fn main_and_decoy_wallet_lists_stay_separate() {
            let _guard = crate::test_support::global_state_test_lock().lock().await;
            let _restore = RestoreDeletionTestState::empty_signet();
            let config = &Database::global().global_config;

            let main_hot = import(MNEMONIC_A);
            let main_watch = import_watch(MNEMONIC_C);
            let main_ids = vec![main_hot.id, main_watch.id.clone()];
            config.select_wallet(main_watch.id.clone()).unwrap();

            // the decoy scope gets its own copy of a watch wallet main also holds
            config.set_decoy_mode().unwrap();
            assert_eq!(visible_wallet_ids(), Vec::<WalletId>::new(), "decoy mode starts empty");
            let decoy_watch = import_watch(MNEMONIC_C);
            let decoy_hot = import_mnemonic_with_target(
                Mnemonic::from_str(MNEMONIC_B).unwrap(),
                Network::Signet,
                WalletMode::Decoy,
            )
            .unwrap();

            let decoy_ids = vec![decoy_watch.id.clone(), decoy_hot.id.clone()];
            assert_ne!(decoy_watch.id, main_watch.id);
            config.select_wallet(decoy_hot.id.clone()).unwrap();

            assert_eq!(visible_wallet_ids(), decoy_ids);
            assert_eq!(
                Database::global()
                    .wallets
                    .get_all(Network::Signet, WalletMode::Main)
                    .unwrap()
                    .len(),
                2,
                "importing in decoy mode adds nothing to the main list"
            );

            // leave and enter decoy mode again: each list keeps its own wallets and order
            config.set_main_mode().unwrap();
            assert_eq!(visible_wallet_ids(), main_ids);
            assert_eq!(selected_wallet(), Some(main_watch.id));

            config.set_decoy_mode().unwrap();
            assert_eq!(visible_wallet_ids(), decoy_ids);
            assert_eq!(selected_wallet(), Some(decoy_hot.id));

            let mut launch_choices = Database::global()
                .wallets()
                .all_sorted_active()
                .unwrap()
                .into_iter()
                .map(|wallet| wallet.id)
                .collect::<Vec<_>>();

            launch_choices.sort();
            let mut expected_choices = decoy_ids;
            expected_choices.sort();
            assert_eq!(
                launch_choices, expected_choices,
                "launch selection picks from exactly the decoy list"
            );

            config.set_main_mode().unwrap();
            assert_eq!(visible_wallet_ids(), main_ids);
        }
    }
}

/// Initialize the global App instance (Updater, router, state)
/// Must be called after storage bootstrap completes
#[uniffi::export]
pub fn initialize_app() {
    App::global();
}

impl Dispatchable for AppAction {
    fn flush(actions: Vec<Self>) {
        let app = App::global();
        for action in actions {
            app.handle_action(action);
        }
    }
}
