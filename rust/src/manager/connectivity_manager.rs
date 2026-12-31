use std::sync::{Arc, LazyLock};

use tokio::sync::watch;

pub static CONNECTIVITY_MANAGER: LazyLock<Arc<RustConnectivityManager>> =
    LazyLock::new(RustConnectivityManager::init);

#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum ConnectivityStatus {
    Unknown,
    Connected,
    Disconnected,
}

#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, uniffi::Record)]
pub struct ConnectivityState {
    pub status: ConnectivityStatus,
}

#[derive(Clone, Debug, uniffi::Object)]
pub struct RustConnectivityManager {
    status: watch::Sender<ConnectivityStatus>,
}

impl RustConnectivityManager {
    fn init() -> Arc<Self> {
        Arc::new(Self { status: watch::Sender::new(ConnectivityStatus::Unknown) })
    }

    pub(crate) fn connection_status(&self) -> ConnectivityStatus {
        *self.status.borrow()
    }

    pub(crate) fn connected(&self) -> bool {
        self.connection_status() == ConnectivityStatus::Connected
    }

    pub(crate) fn known_disconnected(&self) -> bool {
        self.connection_status() == ConnectivityStatus::Disconnected
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<ConnectivityStatus> {
        self.status.subscribe()
    }
}

#[uniffi::export]
impl RustConnectivityManager {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        CONNECTIVITY_MANAGER.clone()
    }

    pub fn state(&self) -> ConnectivityState {
        ConnectivityState { status: self.connection_status() }
    }

    pub fn is_connected(&self) -> bool {
        self.connected()
    }

    pub fn set_connection_status(&self, status: ConnectivityStatus) {
        self.status.send_if_modified(|current| std::mem::replace(current, status) != status);
    }

    pub fn set_connection_state(&self, is_connected: bool) {
        let status = if is_connected {
            ConnectivityStatus::Connected
        } else {
            ConnectivityStatus::Disconnected
        };
        self.set_connection_status(status);
    }
}

#[cfg(test)]
mod test_support {
    use super::*;

    impl RustConnectivityManager {
        /// The Cloud Backup harness delivers changes itself at deterministic points.
        pub(crate) fn set_status_without_broadcast(&self, status: ConnectivityStatus) {
            self.status.send_if_modified(|current| {
                *current = status;
                false
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ConnectivityStatus::*, RustConnectivityManager};

    #[test]
    fn subscribers_observe_the_latest_change_once_and_independently() {
        let manager = RustConnectivityManager::init();
        let mut fast = manager.subscribe();
        let mut slow = manager.subscribe();

        assert_eq!(manager.connection_status(), Unknown);
        assert!(!manager.connected());
        assert!(!manager.known_disconnected());
        manager.set_connection_status(Unknown);
        assert!(!fast.has_changed().unwrap());

        manager.set_connection_state(true);
        assert!(fast.has_changed().unwrap());
        assert_eq!(*fast.borrow_and_update(), Connected);
        assert!(manager.connected());

        manager.set_connection_state(false);
        assert_eq!(*fast.borrow_and_update(), Disconnected);
        assert!(slow.has_changed().unwrap());
        assert_eq!(*slow.borrow_and_update(), Disconnected);
        assert!(!slow.has_changed().unwrap());
        assert!(manager.known_disconnected());

        drop(fast);
        manager.set_connection_status(Connected);
        assert!(slow.has_changed().unwrap());
        assert_eq!(*slow.borrow_and_update(), Connected);
        assert_eq!(manager.status.receiver_count(), 1);
    }

    #[test]
    fn silent_harness_updates_change_the_status_without_a_notification() {
        let manager = RustConnectivityManager::init();
        let receiver = manager.subscribe();

        manager.set_status_without_broadcast(Disconnected);
        assert!(manager.known_disconnected());
        assert!(!receiver.has_changed().unwrap());
    }
}
