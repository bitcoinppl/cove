//! Where a Payjoin session sends its requests and how long it waits for the receiver

use std::time::Duration;

use rand::seq::SliceRandom as _;
use url::Url;

/// How long a sender waits for a receiver proposal before broadcasting the fallback transaction
///
/// The receiver's own pj expiry can be much later, so this bounds how long a payment waits. A
/// poll past the receiver's expiry is rejected by the payjoin crate and falls back at once
const DEFAULT_SESSION_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Public OHTTP relays Cove uses when nothing else is configured
const DEFAULT_OHTTP_RELAYS: [&str; 3] =
    ["https://relay.payjoin.org", "https://ohttp.achow101.com", "https://pj.bobspacebkk.com"];

/// Built-in relay addresses displayed when custom relays are disabled
#[uniffi::export]
pub fn default_ohttp_relays() -> Vec<String> {
    DEFAULT_OHTTP_RELAYS.into_iter().map(String::from).collect()
}

/// Settings one Payjoin sender session runs with, owned by the wallet actor
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PayjoinConfig {
    relays: RelaySource,
    session_timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RelaySource {
    Settings,
    Fixed(OhttpRelays),
}

impl PayjoinConfig {
    pub(crate) fn new(relays: OhttpRelays, session_timeout: Duration) -> Self {
        Self { relays: RelaySource::Fixed(relays), session_timeout }
    }

    pub(crate) fn relays(&self) -> Option<OhttpRelays> {
        match &self.relays {
            RelaySource::Settings => {
                let db = crate::database::Database::global();
                crate::database::read_health::observe(
                    "Payjoin relays",
                    db.global_config.saved_ohttp_relays(),
                )
                .map(OhttpRelays::from_settings)
            }

            RelaySource::Fixed(relays) => Some(relays.clone()),
        }
    }

    pub(crate) fn session_timeout(&self) -> Duration {
        self.session_timeout
    }
}

impl PayjoinConfig {
    /// The config a wallet's Payjoin sends run with
    ///
    /// Debug builds use the UI test host's relay instead of the built-in ones while
    /// `COVE_UI_TEST_PAYJOIN_RELAY` names it, see [`super::ui_test_relay`]
    pub(crate) fn for_app() -> Self {
        #[cfg(debug_assertions)]
        if let Some(relay) = super::ui_test_relay::TestRelay::configured() {
            return Self::new(relay.relays(), DEFAULT_SESSION_TIMEOUT);
        }

        Self::default()
    }
}

impl Default for PayjoinConfig {
    fn default() -> Self {
        Self { relays: RelaySource::Settings, session_timeout: DEFAULT_SESSION_TIMEOUT }
    }
}

/// A non-empty list of OHTTP relays that a Payjoin session's requests go through
///
/// Every relay is an `https` URL, so the relay operator learns only the sender's IP and the
/// directory sees only the relay. Plain `http` loopback relays exist only in tests and debug
/// builds, through [`loopback`]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OhttpRelays {
    relays: Vec<Url>,
    order: RelayOrder,
}

/// The order a session tries relays in before it adopts one
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelayOrder {
    /// A fresh random order on every call, so no relay is every session's first choice
    Shuffled,

    /// Custom relays are tried in the order the user saved them
    Listed,
}

/// Why a list of OHTTP relays was rejected
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum OhttpRelaysError {
    #[error("no OHTTP relays were given")]
    Empty,

    #[error("OHTTP relay {0} is not a valid URL")]
    InvalidUrl(String),

    #[error("OHTTP relay {0} must use https")]
    NotHttps(Url),
}

impl OhttpRelays {
    fn from_settings(urls: Vec<Url>) -> Self {
        if urls.is_empty() {
            return Self::default();
        }

        let relays = Self::new(urls).expect("the settings contain only validated HTTPS URLs");
        Self { order: RelayOrder::Listed, ..relays }
    }

    /// Validates a relay list, requiring at least one relay and https for each
    pub(crate) fn new(relays: impl IntoIterator<Item = Url>) -> Result<Self, OhttpRelaysError> {
        let relays = relays.into_iter().collect::<Vec<_>>();
        if relays.is_empty() {
            return Err(OhttpRelaysError::Empty);
        }

        if let Some(relay) = relays.iter().find(|relay| relay.scheme() != "https") {
            return Err(OhttpRelaysError::NotHttps(relay.clone()));
        }

        Ok(Self { relays, order: RelayOrder::Shuffled })
    }

    /// Parses and validates relay URLs, as `new` does
    pub(crate) fn parse<S: AsRef<str>>(
        relays: impl IntoIterator<Item = S>,
    ) -> Result<Self, OhttpRelaysError> {
        let relays = relays
            .into_iter()
            .map(|relay| {
                let relay = relay.as_ref();
                Url::parse(relay).map_err(|_| OhttpRelaysError::InvalidUrl(relay.to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?;

        Self::new(relays)
    }

    /// The relays in the order a session that has not adopted one yet should try them
    pub(crate) fn attempt_order(&self) -> Vec<Url> {
        let mut relays = self.relays.clone();
        match self.order {
            RelayOrder::Shuffled => relays.shuffle(&mut rand::rng()),

            RelayOrder::Listed => {}
        }

        relays
    }

    /// Whether `relay` is one of these relays
    pub(crate) fn contains(&self, relay: &Url) -> bool {
        self.relays.contains(relay)
    }
}

impl Default for OhttpRelays {
    fn default() -> Self {
        Self::parse(DEFAULT_OHTTP_RELAYS).expect("the built-in OHTTP relays are valid https URLs")
    }
}

/// Relays that tests and the debug-only UI test seam run themselves
///
/// Plain `http` is allowed only for a loopback host, which never leaves the machine, so no
/// release build and no relay off this machine can skip https
#[cfg(any(test, debug_assertions))]
pub(crate) mod loopback {
    use super::{OhttpRelays, OhttpRelaysError, RelayOrder, Url};

    impl OhttpRelays {
        /// Relays for a test or UI test host that runs its own relay, which may be plain `http`
        /// only when it listens on a loopback host
        pub(crate) fn loopback_for_test(
            relays: impl IntoIterator<Item = Url>,
        ) -> Result<Self, OhttpRelaysError> {
            let relays = relays.into_iter().collect::<Vec<_>>();
            if relays.is_empty() {
                return Err(OhttpRelaysError::Empty);
            }

            let not_allowed = relays.iter().find(|relay| match relay.scheme() {
                "https" => false,
                "http" => !is_loopback(relay),
                _ => true,
            });

            if let Some(relay) = not_allowed {
                return Err(OhttpRelaysError::NotHttps(relay.clone()));
            }

            Ok(Self { relays, order: RelayOrder::Shuffled })
        }

        /// Tries the relays in the listed order instead of a random one, so a test controls
        /// which relay a session reaches first
        #[cfg(test)]
        pub(crate) fn in_listed_order(self) -> Self {
            Self { order: RelayOrder::Listed, ..self }
        }
    }

    fn is_loopback(url: &Url) -> bool {
        match url.host() {
            Some(url::Host::Domain(domain)) => domain == "localhost",
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_uses_the_built_in_relays_and_ten_minutes() {
        let config = PayjoinConfig::default();

        let mut relays = OhttpRelays::from_settings(Vec::new())
            .attempt_order()
            .into_iter()
            .map(|url| url.to_string())
            .collect::<Vec<_>>();
        relays.sort();

        assert_eq!(
            relays,
            [
                "https://ohttp.achow101.com/",
                "https://pj.bobspacebkk.com/",
                "https://relay.payjoin.org/"
            ]
        );
        assert_eq!(config.session_timeout(), Duration::from_secs(600));
    }

    #[test]
    fn payjoin_reads_saved_relays_for_each_new_session() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::database::test_support::init_test_database();
        let db = crate::database::Database::global();
        let config = PayjoinConfig::default();
        let saved = db.global_config.ohttp_relay_urls();
        let relay = Url::parse("https://custom.example/").unwrap();

        db.global_config.set_ohttp_relay_urls(vec![relay.to_string()]).unwrap();
        let custom = config.relays().unwrap().attempt_order();
        db.global_config.set_ohttp_relay_urls(Vec::new()).unwrap();
        let defaults = config.relays().unwrap();
        db.global_config.set_ohttp_relay_urls(saved).unwrap();

        assert_eq!(custom, vec![relay]);
        assert_eq!(defaults, OhttpRelays::default());
    }

    #[test]
    fn custom_relays_keep_the_saved_order_and_exclude_defaults() {
        let urls = vec![
            Url::parse("https://second.example/").unwrap(),
            Url::parse("https://first.example/").unwrap(),
        ];
        let relays = OhttpRelays::from_settings(urls.clone());

        assert_eq!(relays.attempt_order(), urls);
        assert!(!relays.contains(&Url::parse(DEFAULT_OHTTP_RELAYS[0]).unwrap()));
    }

    #[test]
    fn relays_must_be_non_empty_https() {
        assert_eq!(OhttpRelays::parse::<&str>([]), Err(OhttpRelaysError::Empty));
        assert!(matches!(
            OhttpRelays::parse(["http://127.0.0.1:3000"]),
            Err(OhttpRelaysError::NotHttps(_))
        ));
        assert!(matches!(OhttpRelays::parse(["not a url"]), Err(OhttpRelaysError::InvalidUrl(_))));
    }

    #[test]
    fn test_relays_allow_http_only_on_loopback() {
        let url = |s: &str| Url::parse(s).unwrap();

        assert!(OhttpRelays::loopback_for_test([url("http://localhost:3000")]).is_ok());
        assert!(OhttpRelays::loopback_for_test([url("http://127.0.0.1:3000")]).is_ok());
        assert!(OhttpRelays::loopback_for_test([url("http://[::1]:3000")]).is_ok());
        assert!(matches!(
            OhttpRelays::loopback_for_test([url("http://relay.example.com")]),
            Err(OhttpRelaysError::NotHttps(_))
        ));
    }
}
