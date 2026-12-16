//! Tor for the app: the built-in Arti client and the local SOCKS5 proxy in front of it

// tests own their runtimes (`#[tokio::test]` builds one) and spawn on them; the lib build without
// `cfg(test)` still lints every production path
#![cfg_attr(test, allow(clippy::disallowed_methods, reason = "tests run on their own runtimes"))]

pub mod bridge;
pub mod built_in;

pub use built_in::{BootstrapState, BuiltInTor, StartError};
pub use tor_socksproto::{SocksAddr, SocksStatus};
