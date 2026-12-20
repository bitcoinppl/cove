//! Debug-only routing for the UI test host's local BIP 77 directory and OHTTP relay
//!
//! A required test route must fail before a request rather than retry through public relays

use std::{env, ffi::OsStr, num::NonZeroU16};

use url::Url;

use super::config::OhttpRelays;

const RELAY_ENV: &str = "COVE_UI_TEST_PAYJOIN_RELAY";
const REQUIRED_ENV: &str = "COVE_UI_TEST_PAYJOIN_REQUIRED";

/// The exact local relay origin the test host exposes to the app
pub(crate) struct TestRelay(Url);

impl TestRelay {
    fn parse(required: bool, value: Option<&OsStr>) -> Result<Option<Self>, &'static str> {
        if !required && value.is_none() {
            return Ok(None);
        }

        let value = value.and_then(OsStr::to_str).ok_or("missing Payjoin UI test relay")?;
        let port = value
            .strip_prefix("http://127.0.0.1:")
            .and_then(|port| port.parse::<NonZeroU16>().ok())
            .ok_or("expected the UI test host's loopback relay and port")?;
        let url = Url::parse(&format!("http://127.0.0.1:{port}")).expect("valid loopback URL");
        Ok(Some(Self(url)))
    }

    /// Stop a misconfigured automation run before the wallet can select public relays
    pub(crate) fn configured() -> Option<Self> {
        let required = option_env!("COVE_UI_TEST_PAYJOIN_REQUIRED").is_some()
            || env::var_os(REQUIRED_ENV).is_some();
        Self::parse(required, env::var_os(RELAY_ENV).as_deref())
            .expect("invalid Payjoin test route")
    }

    pub(crate) fn relays(self) -> OhttpRelays {
        OhttpRelays::loopback_for_test([self.0]).expect("the UI test relay is loopback")
    }

    /// BIP 77 puts the directory origin in the relay request path for both POST and polling
    pub(crate) fn permits(&self, request: &str) -> bool {
        let Some(directory) = request.strip_prefix(self.0.as_str()) else { return false };
        directory
            .strip_prefix("https://localhost:")
            .and_then(|address| address.strip_suffix('/'))
            .is_some_and(|port| port.parse::<NonZeroU16>().is_ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automation_requires_an_explicit_local_relay() {
        assert!(TestRelay::parse(false, None).unwrap().is_none());
        assert!(TestRelay::parse(true, None).is_err());

        for bad in [
            "",
            "http://127.0.0.1:0",
            "http://127.0.0.1:39012@elsewhere.example",
            "https://relay.example",
            "http://127.0.0.1:39012/path",
            "http://127.0.0.1:65536",
        ] {
            assert!(TestRelay::parse(false, Some(OsStr::new(bad))).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_the_configured_relay_and_local_directory_can_receive_requests() {
        let relay =
            TestRelay::parse(true, Some(OsStr::new("http://127.0.0.1:39012"))).unwrap().unwrap();
        assert!(relay.permits("http://127.0.0.1:39012/https://localhost:41230/"));

        for bad in [
            "https://relay.example/https://localhost:41230/",
            "http://127.0.0.1:39013/https://localhost:41230/",
            "http://127.0.0.1:39012/https://directory.example:41230/",
            "http://127.0.0.1:39012/https://localhost:41230@directory.example/",
            "http://127.0.0.1:39012/https://localhost:41230/../",
        ] {
            assert!(!relay.permits(bad), "{bad}");
        }
    }
}
