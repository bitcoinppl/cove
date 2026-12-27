//! Tor settings and the route every outbound connection takes
//!
//! [`TorService`] is the process-wide owner. It loads the saved [`TorSettings`], runs the
//! built-in Tor client when that mode is on, and publishes the [`NetworkRoute`] that every
//! client builder reads through [`current_route`] or [`TorService::route_for`]
//!
//! The invariant: while the saved setting is anything but [`TorSettings::Off`], no route to a
//! host off the local network resolves to [`NetworkRoute::Direct`]. When Tor can't carry
//! traffic, such as when the built-in client failed to start or the settings can't be read,
//! resolution fails and the connection never starts. Connections fail instead of leaving Tor
//!
//! A [`HostKind::Local`] host, such as a node at a private address, always connects directly,
//! since Tor refuses private addresses and the traffic never leaves the local network

mod settings;
#[cfg(test)]
mod tests;

use std::{
    path::PathBuf,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, Ordering},
    },
};

use cove_http::{HostKind, NetworkRoute, SocksProxy};
use cove_tor::{BootstrapState, BuiltInTor};
use parking_lot::Mutex;
use strum::IntoEnumIterator as _;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::{database::Database, network::Network};

pub use settings::{TorMode, TorSettings, TorSettingsError};

static TOR: LazyLock<TorService> = LazyLock::new(TorService::load);

/// The route for a new connection to a fixed, well-known host
pub fn current_route() -> Result<NetworkRoute, RouteError> {
    TOR.route()
}

/// Resolves with the route once one is available, such as after Tor finishes turning on
pub async fn usable_route() -> NetworkRoute {
    let mut state = TOR.subscribe();
    loop {
        if let Ok(route) = &state.borrow_and_update().route {
            return route.clone();
        }

        // the service lives for the whole process, so its channel never closes
        if state.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Why no route is available
#[derive(Debug, Clone, PartialEq, Eq, Hash, thiserror::Error)]
pub enum RouteError {
    /// Tor is on but can't carry traffic, so the connection doesn't start
    #[error("Tor is on but not connected: {0}")]
    TorUnavailable(String),

    /// An onion address needs Tor, and resolving it with the system resolver would leak it
    #[error("turn on Tor in Settings to connect to .onion addresses")]
    OnionNeedsTor,

    /// The client was built for a route that's no longer current, such as before Tor turned on
    #[error("the Tor setting changed, so this connection was stopped")]
    Changed,
}

/// What Tor is doing, for the settings screen
#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum TorStatus {
    Off,

    /// The built-in client is joining the Tor network, and connections wait for it
    Starting {
        percent: u8,
    },

    /// The built-in client is carrying traffic
    Ready,

    /// Tor is on but can't carry traffic, so nothing connects until this clears
    Failed {
        message: String,
    },

    /// Traffic goes to the user's SOCKS proxy, whose health only shows when a connection runs
    UsingProxy,
}

/// Why a Tor setting change was refused
#[derive(Debug, Clone, PartialEq, Eq, Hash, thiserror::Error)]
pub enum SetTorError {
    #[error("{node_name} is a .onion node, which only works over Tor. Choose another node first")]
    OnionNodeSelected { node_name: String },

    #[error("could not save the Tor setting: {0}")]
    Save(String),
}

/// What the service last published, read by every client builder and the settings screen
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorState {
    /// `None` when the saved settings can't be read
    pub settings: Option<TorSettings>,
    pub route: Result<NetworkRoute, RouteError>,
    pub status: TorStatus,
    /// Tor has been on at least once, which keeps it listed in Settings after it's turned off
    pub has_been_on: bool,
}

impl TorState {
    /// The route a new connection to a host of this kind takes
    ///
    /// A local host connects directly in every mode, but not while the settings are unknown,
    /// such as while they load, during a full wipe, or when they can't be read, since those
    /// states block every connection
    pub fn route_for(&self, host: HostKind) -> Result<NetworkRoute, RouteError> {
        match host {
            HostKind::Local if self.settings.is_none() => self.route.clone(),
            HostKind::Local => Ok(NetworkRoute::Direct),
            HostKind::Public => self.route.clone(),
            HostKind::Onion => match &self.route {
                Ok(route) if !route.is_tor() => Err(RouteError::OnionNeedsTor),
                route => route.clone(),
            },
        }
    }

    /// Whether built-in Tor is still joining the network, when a connection through it can fail
    /// only because Tor isn't up yet
    ///
    /// A failed bootstrap attempt counts: the client keeps running with its route and tries
    /// again after a delay. A failure that took the route away, such as a client that couldn't
    /// start or settings that can't be read, is final
    pub fn is_connecting(&self) -> bool {
        match self.status {
            TorStatus::Starting { .. } => true,
            TorStatus::Failed { .. } => {
                self.settings == Some(TorSettings::BuiltIn) && self.route.is_ok()
            }
            TorStatus::Off | TorStatus::Ready | TorStatus::UsingProxy => false,
        }
    }

    /// Whether Settings lists Tor: once it has been on, while it's on, and while its saved
    /// setting can't be read, so the user can always reach the screen that fixes or turns it off
    pub fn shows_in_settings(&self) -> bool {
        self.has_been_on || self.settings != Some(TorSettings::Off)
    }
}

#[derive(Debug)]
pub struct TorService {
    state: watch::Sender<TorState>,
    /// The running built-in client. Every change holds this lock from saving to publishing, so
    /// two quick changes can't save in one order and apply in the other
    built_in: Mutex<Option<BuiltInTor>>,
    /// Bumped on every apply, so a stopped client's late status updates are dropped
    generation: Arc<AtomicU64>,
}

impl TorService {
    pub fn global() -> &'static Self {
        &TOR
    }

    /// Loads the saved settings and starts Tor if it's on, so it starts joining the network at
    /// launch instead of on the first connection
    pub fn start() {
        LazyLock::force(&TOR);
    }

    fn load() -> Self {
        let loading = TorState {
            settings: None,
            route: Err(RouteError::TorUnavailable("loading".into())),
            status: TorStatus::Off,
            has_been_on: read_has_been_on(),
        };

        let service = Self {
            state: watch::Sender::new(loading),
            built_in: Mutex::new(None),
            generation: Arc::new(AtomicU64::new(0)),
        };

        service.apply(&mut service.built_in.lock(), read_saved_settings());
        service
    }

    pub fn route(&self) -> Result<NetworkRoute, RouteError> {
        self.state.borrow().route.clone()
    }

    /// The route a new connection to a host of this kind takes
    pub fn route_for(&self, host: HostKind) -> Result<NetworkRoute, RouteError> {
        self.state.borrow().route_for(host)
    }

    /// Every published change to the settings, route, or status
    pub fn subscribe(&self) -> watch::Receiver<TorState> {
        self.state.subscribe()
    }

    /// Saves and applies new settings
    ///
    /// Turning Tor off is refused while any network's selected node is an onion node, since
    /// that node would stop working; saving the mode that's already applied changes nothing
    pub fn set_settings(&self, settings: TorSettings) -> Result<(), SetTorError> {
        let mut built_in = self.built_in.lock();
        self.set_settings_locked(&mut built_in, settings)
    }

    /// Turns Tor off if it still has `settings`, leaving a mode chosen since then in place
    pub fn turn_off_if_still(&self, settings: &TorSettings) -> Result<(), SetTorError> {
        let mut built_in = self.built_in.lock();
        if self.state.borrow().settings.as_ref() != Some(settings) {
            return Ok(());
        }

        self.set_settings_locked(&mut built_in, TorSettings::Off)
    }

    /// Whether Tor is saved as off, so connections go straight to their destination
    pub fn is_off(&self) -> bool {
        self.state.borrow().settings == Some(TorSettings::Off)
    }

    /// Whether built-in Tor is still joining the network, see [`TorState::is_connecting`]
    pub fn is_connecting(&self) -> bool {
        self.state.borrow().is_connecting()
    }

    /// Waits until Tor carries traffic, failing with the reason when it fails for good or turns
    /// off
    ///
    /// A failed bootstrap attempt doesn't end the wait, since built-in Tor tries again
    pub async fn wait_until_connected(&self) -> Result<(), String> {
        let mut state = self.subscribe();
        loop {
            {
                let current = state.borrow_and_update();
                match &current.status {
                    TorStatus::Ready | TorStatus::UsingProxy => return Ok(()),
                    TorStatus::Off => return Err("Tor is off".to_string()),
                    TorStatus::Failed { message } if !current.is_connecting() => {
                        return Err(message.clone());
                    }
                    TorStatus::Failed { .. } | TorStatus::Starting { .. } => {}
                }
            }

            // the service lives for the whole process, so its channel never closes
            if state.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// [`Self::set_settings`] for a caller that holds the change lock, whose guard is `built_in`
    fn set_settings_locked(
        &self,
        built_in: &mut Option<BuiltInTor>,
        settings: TorSettings,
    ) -> Result<(), SetTorError> {
        // checked under the change lock, so it compares with the mode the last change applied;
        // choosing the running mode again keeps built-in Tor running instead of restarting it
        if self.state.borrow().settings.as_ref() == Some(&settings) {
            return Ok(());
        }

        if settings == TorSettings::Off
            && let Some(node_name) = selected_onion_node()
        {
            return Err(SetTorError::OnionNodeSelected { node_name });
        }

        // a mode that turns Tor on blocks new connections before it's saved, so none starts on
        // the old direct route while built-in Tor opens its files
        let previous_route = self.state.borrow().route.clone();
        if settings != TorSettings::Off {
            self.state.send_modify(|state| {
                state.route = Err(RouteError::TorUnavailable("Tor is starting".into()));
            });
        }

        // only the route is put back, since built-in Tor may have reported progress meanwhile
        let saved = Database::global().global_config.set_tor_settings(&settings);
        if let Err(error) = saved {
            self.state.send_modify(|state| state.route = previous_route);
            return Err(SetTorError::Save(error.to_string()));
        }

        if settings != TorSettings::Off {
            self.mark_has_been_on();
        }

        self.apply(built_in, Ok(Some(settings)));
        Ok(())
    }

    /// Restarts Tor with the saved settings, such as after the built-in client failed
    ///
    /// Also reloads whether Tor has been on, which a full wipe clears
    pub fn restart(&self) {
        let mut built_in = self.built_in.lock();
        let has_been_on = read_has_been_on();
        self.state.send_if_modified(|state| {
            let changed = state.has_been_on != has_been_on;
            state.has_been_on = has_been_on;
            changed
        });

        self.apply(&mut built_in, read_saved_settings());
    }

    /// Restarts built-in Tor when its local proxy stopped accepting connections
    ///
    /// iOS can take back a suspended app's listening sockets, which leaves every Tor connection
    /// refused while built-in Tor still reports ready. The app calls this when it returns to the
    /// foreground. Returns whether Tor restarted
    pub fn restart_if_proxy_closed(&self) -> bool {
        let mut built_in = self.built_in.lock();
        let Some(running) = built_in.as_ref() else { return false };
        if running.is_listening() {
            return false;
        }

        warn!("built-in Tor's local proxy stopped accepting connections, restarting Tor");
        self.apply(&mut built_in, read_saved_settings());
        true
    }

    /// Saves that Tor has been on, keeping it listed in Settings even if saving that fails
    fn mark_has_been_on(&self) {
        if self.state.borrow().has_been_on {
            return;
        }

        if let Err(error) = Database::global().global_flag.mark_tor_has_been_on() {
            warn!("couldn't save that Tor has been on: {error}");
        }

        self.state.send_modify(|state| state.has_been_on = true);
    }

    /// Stops Tor and removes its files ahead of a full wipe
    ///
    /// Connections stay blocked until [`Self::restart`] reads the wiped database, so a wipe that
    /// fails partway never falls back to a direct route while Tor is still saved as on
    pub fn stop_for_wipe(&self) -> std::io::Result<()> {
        let mut built_in = self.built_in.lock();
        self.generation.fetch_add(1, Ordering::AcqRel);
        *built_in = None;
        self.publish(None, Err(RouteError::TorUnavailable("resetting".into())), TorStatus::Off);

        match std::fs::remove_dir_all(tor_data_dir()) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// Replaces the running setup with `settings`, publishing its route and status
    ///
    /// The caller holds the change lock, whose guard is `built_in`
    fn apply(
        &self,
        built_in: &mut Option<BuiltInTor>,
        settings: Result<Option<TorSettings>, String>,
    ) {
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;

        // the old client stops before the new route goes out, so no stream outlives its mode
        *built_in = None;

        let settings = match settings {
            Ok(settings) => settings.unwrap_or(TorSettings::Off),
            Err(error) => {
                warn!("Tor settings could not be read, blocking connections: {error}");

                let message = "Cove couldn't read your Tor settings. Choose a Tor mode again";
                let failed = TorStatus::Failed { message: message.to_string() };
                self.publish(None, Err(RouteError::TorUnavailable(message.to_string())), failed);
                return;
            }
        };

        let saved = Some(settings.clone());
        match settings {
            TorSettings::Off => self.publish(saved, Ok(NetworkRoute::Direct), TorStatus::Off),

            TorSettings::Proxy(address) => {
                let proxy = SocksProxy { address, credentials: None };
                self.publish(saved, Ok(NetworkRoute::Tor(proxy)), TorStatus::UsingProxy);
            }

            TorSettings::BuiltIn => match start_built_in() {
                Ok(started) => {
                    let route = Ok(NetworkRoute::Tor(started.proxy().clone()));
                    self.publish(saved, route, TorStatus::Starting { percent: 0 });
                    self.forward_bootstrap_state(&started, generation);
                    *built_in = Some(started);
                }

                Err(message) => {
                    warn!("built-in Tor failed to start: {message}");
                    let failed = TorStatus::Failed { message: message.clone() };
                    self.publish(saved, Err(RouteError::TorUnavailable(message)), failed);
                }
            },
        }
    }

    /// Sends a new state to every subscriber; tests also use it to hold a state, such as a start
    /// that hasn't finished
    pub(crate) fn publish(
        &self,
        settings: Option<TorSettings>,
        route: Result<NetworkRoute, RouteError>,
        status: TorStatus,
    ) {
        self.state.send_modify(|state| {
            state.settings = settings;
            state.route = route;
            state.status = status;
        });
    }

    fn forward_bootstrap_state(&self, built_in: &BuiltInTor, generation: u64) {
        let mut state = built_in.state();
        let published = self.state.clone();
        let current_generation = self.generation.clone();

        // the first pass reads the state the client already reached
        state.mark_changed();

        // built-in Tor only starts on the app runtime, so it's there to forward its state
        cove_tokio::task::spawn(async move {
            // ends when the client stops and drops its sender
            while state.changed().await.is_ok() {
                let next = match &*state.borrow_and_update() {
                    BootstrapState::Starting { percent } => {
                        TorStatus::Starting { percent: *percent }
                    }
                    BootstrapState::Ready => TorStatus::Ready,
                    BootstrapState::Failed { message } => {
                        TorStatus::Failed { message: message.clone() }
                    }
                };

                // checked under the channel's lock, so a newer apply's status is never overwritten
                let updated = published.send_if_modified(|published| {
                    if current_generation.load(Ordering::Acquire) != generation {
                        return false;
                    }

                    published.status = next;
                    true
                });

                if !updated {
                    return;
                }
            }
        });
    }
}

fn read_saved_settings() -> Result<Option<TorSettings>, String> {
    Database::global().global_config.tor_settings().map_err(|error| error.to_string())
}

fn read_has_been_on() -> bool {
    Database::global().global_flag.has_tor_been_on()
}

// Arti spawns its own background tasks, so it needs the app runtime itself rather than a task
#[allow(clippy::disallowed_methods, reason = "hands the app runtime to cove-tor")]
fn start_built_in() -> Result<BuiltInTor, String> {
    let runtime = cove_tokio::handle().ok_or("the app runtime isn't running yet")?;

    let built_in =
        BuiltInTor::start(&tor_data_dir(), &runtime).map_err(|error| error.to_string())?;
    info!("built-in Tor started");

    Ok(built_in)
}

fn tor_data_dir() -> PathBuf {
    cove_common::consts::ROOT_DATA_DIR.join("tor")
}

/// The name of the first selected node, across every network, that only Tor can reach
fn selected_onion_node() -> Option<String> {
    let config = &Database::global().global_config;
    Network::iter()
        .map(|network| config.selected_node_for_network(network))
        .find_map(|node| node.is_onion().then_some(node.name))
}
