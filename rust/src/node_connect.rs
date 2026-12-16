use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tracing::{error, warn};
use url::Url;

use crate::{
    database::{
        Database,
        global_config::{NodeSaveOutcome, PendingNodeSelection},
    },
    network::Network,
    node::{
        ApiType, Node,
        client::electrum::transport::Target,
        tls::{CertificateFingerprint, TlsTrust},
    },
    tor::{TorService, TorSettings},
};
use cove_macros::impl_default_for;
use cove_tokio::FutureTimeoutExt as _;
use cove_util::result_ext::ResultExt as _;
use eyre::{Context, eyre};

pub const BITCOIN_ESPLORA: [(&str, &str); 1] =
    [("blockstream.info", "https://blockstream.info/api/")];

// self-signed SSL presets: electrum.emzy.de, electrum.bitaroo.net,
// fulcrum.sethforprivacy.com, electrum1.bluewallet.io
// a custom node can pin a self-signed certificate, but a preset has no fingerprint to pin
pub const BITCOIN_ELECTRUM: [(&str, &str); 3] = [
    ("fulcrum.bullbitcoin.com", "ssl://fulcrum.bullbitcoin.com:50002"),
    ("electrum.blockstream.info", "ssl://electrum.blockstream.info:50002"),
    ("electrum.diynodes.com", "ssl://electrum.diynodes.com:50022"),
];

pub const TESTNET_ESPLORA: [(&str, &str); 2] = [
    ("mempool.space", "https://mempool.space/testnet/api/"),
    ("blockstream.info", "https://blockstream.info/testnet/api/"),
];

pub const TESTNET_ELECTRUM: [(&str, &str); 1] =
    [("testnet.hsmiths.com", "ssl://testnet.hsmiths.com:53012")];

pub const TESTNET4_ESPLORA: [(&str, &str); 1] =
    [("mempool.space", "https://mempool.space/testnet4/api/")];

pub const TESTNET4_ELECTRUM: [(&str, &str); 1] =
    [("mempool.space electrum", "ssl://mempool.space:40002")];

pub const SIGNET_ESPLORA: [(&str, &str); 1] = [("mutinynet", "https://mutinynet.com/api")];

/// How long saving an onion node waits for Tor it turned on to join the network
pub(crate) const TOR_START_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, uniffi::Object)]
pub struct NodeSelector {
    network: Network,
}

#[derive(Debug, Clone, uniffi::Enum, PartialEq, Eq, Hash)]
pub enum NodeSelection {
    Preset(Node),
    Custom(Node),
}

/// What saving a custom node does, so the node screen can say so before the save
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum CustomNodeSave {
    /// Checks the node and saves it
    Save,
    /// The node is a .onion address and Tor is off, so saving turns on built-in Tor first, and
    /// turns it back off if the node isn't saved
    TurnOnTor,
}

impl CustomNodeSave {
    fn for_node(node: &Node) -> Self {
        if node.is_onion() && TorService::global().is_off() { Self::TurnOnTor } else { Self::Save }
    }
}

type Error = NodeSelectorError;

#[derive(Debug, Clone, uniffi::Enum, PartialEq, Eq, Hash, thiserror::Error)]
#[uniffi::export(Display)]
pub enum NodeSelectorError {
    #[error("node with name {0} not found")]
    NodeNotFound(String),

    #[error("unable to set selected node: {0}")]
    SetSelectedNodeError(String),

    #[error("unable to access node: {0}")]
    NodeAccessError(String),

    #[error("unable to parse node url: {0}")]
    ParseNodeUrlError(String),

    #[error("couldn't turn on Tor: {0}")]
    TorUnavailable(String),

    /// The node answered with a certificate Cove can't verify and nothing is trusted for its url
    /// yet, so the user can compare `fingerprint` with their server's and trust it
    #[error("the node's certificate isn't trusted, its SHA-256 fingerprint is {fingerprint}")]
    CertificateNotTrusted { fingerprint: CertificateFingerprint },

    /// The node's url already trusts a different certificate. Offering the new one would undo the
    /// user's earlier decision, so it's reported instead of asked about
    #[error(
        "the node presented a different certificate than the one you trusted. It may have been reissued, or something may be intercepting the connection"
    )]
    CertificateChanged,

    #[error("couldn't read the node's certificate: {0}")]
    ReadCertificateError(String),

    #[error("a newer selection replaced this node check")]
    SelectionSuperseded,
}

impl_default_for!(NodeSelector);
#[uniffi::export(async_runtime = "tokio")]
impl NodeSelector {
    #[uniffi::constructor]
    pub fn new() -> Self {
        let network = Database::global().global_config.selected_network();
        Self { network }
    }

    /// The preset nodes for the network
    ///
    /// A saved custom node is not one of them: the screens show it in the custom form for its
    /// api, so a custom node named like a preset can never be selected as that preset
    #[uniffi::method]
    pub fn preset_nodes(&self) -> Vec<Node> {
        node_list(self.network)
    }

    #[uniffi::method]
    pub fn selected_node(&self) -> NodeSelection {
        let selected_node = Database::global().global_config.selected_node();

        if node_list(self.network).contains(&selected_node) {
            NodeSelection::Preset(selected_node)
        } else {
            NodeSelection::Custom(selected_node)
        }
    }

    #[uniffi::method]
    pub fn select_preset_node(&self, name: String) -> Result<Node, Error> {
        let node = node_list(self.network).into_iter().find(|node| node.name == name).ok_or_else(
            || {
                error!("node with name {name} not found");
                NodeSelectorError::NodeNotFound(name)
            },
        )?;

        Database::global()
            .global_config
            .set_selected_node(&node)
            .map_err_str(NodeSelectorError::SetSelectedNodeError)?;

        Ok(node)
    }

    #[uniffi::method]
    pub async fn check_selected_node(&self, node: Node) -> Result<(), Error> {
        node.check_url().await.map_err_str(Error::NodeAccessError)?;

        Ok(())
    }

    #[uniffi::method]
    /// Parse a custom node url for the given api, naming it after the host unless a name is entered
    pub fn parse_custom_node(
        &self,
        url: String,
        api_type: ApiType,
        entered_name: String,
    ) -> Result<Node, Error> {
        // the url rules depend on the api: Electrum uses ssl/tcp with default ports, while an
        // Esplora url is an http(s) address that must keep its scheme and port as entered
        let url = match api_type {
            ApiType::Esplora => parse_esplora_url(&url),
            ApiType::Electrum => parse_node_url(&url),
        }
        .map_err_str(Error::ParseNodeUrlError)?;

        // a single-label name such as `fulcrum` resolves through the local network's resolver
        // like any other host, and self-hosted servers are often reached that way
        let has_valid_host = url.host_str().is_some_and(|host| !host.is_empty());

        if !has_valid_host {
            return Err(Error::ParseNodeUrlError("invalid url, no host".to_string()));
        }

        let url_string = url.to_string();

        let name = if entered_name.is_empty() {
            url.host_str().unwrap_or(url_string.as_str()).to_string()
        } else {
            entered_name
        };

        let node = match api_type {
            ApiType::Electrum => Node::new_electrum(name, url_string, self.network),
            ApiType::Esplora => Node::new_esplora(name, url_string, self.network),
        };

        Ok(node)
    }

    /// What saving the custom node form does with `url`, which is a plain save unless the url is
    /// a .onion address while Tor is off
    #[uniffi::method]
    pub fn custom_node_save(&self, url: String, api_type: ApiType) -> CustomNodeSave {
        self.parse_custom_node(url, api_type, String::new())
            .map_or(CustomNodeSave::Save, |node| CustomNodeSave::for_node(&node))
    }

    /// Whether connections to `node` go through Tor, which a node on the local network never
    /// does, so the node screen can say how Cove reaches it
    #[uniffi::method]
    pub fn connects_through_tor(&self, node: Node) -> bool {
        node.connects_through_tor()
    }

    #[uniffi::method]
    /// Check the node url and set it as selected node if it is valid
    ///
    /// A .onion node while Tor is off turns on built-in Tor first, as [`CustomNodeSave::TurnOnTor`]
    /// describes
    ///
    /// The node keeps the certificate already trusted for its url, so re-saving a pinned node
    /// doesn't ask about its certificate again. A certificate the node can't verify fails with
    /// [`NodeSelectorError::CertificateNotTrusted`], or [`NodeSelectorError::CertificateChanged`]
    /// when the url already trusts a different one
    pub async fn check_and_save_node(&self, node: Node) -> Result<(), Error> {
        // only an explicit trust decision can supply a new pin
        let mut pending = Database::global().global_config.begin_node_selection(node);
        pending.node.tls = saved_trust(&pending.node);
        save(pending).await
    }

    /// Pins the certificate with `fingerprint` to `node`, then checks and saves it like
    /// [`Self::check_and_save_node`]
    ///
    /// For after the user compared the fingerprint from
    /// [`NodeSelectorError::CertificateNotTrusted`] with their server's
    pub async fn trust_certificate_and_save_node(
        &self,
        node: Node,
        fingerprint: CertificateFingerprint,
    ) -> Result<(), Error> {
        let pending =
            Database::global().global_config.begin_node_selection(node.pinned_to(fingerprint));

        // a url keeps the certificate it trusts until it's replaced on purpose
        if saved_trust(&pending.node).is_some_and(|saved| Some(saved) != pending.node.tls) {
            return Err(Error::CertificateChanged);
        }

        save(pending).await
    }
}

/// The certificate trust saved for `node`'s url, which only an unchanged url keeps, since another
/// url is another server
fn saved_trust(node: &Node) -> Option<TlsTrust> {
    let saved = Database::global().global_config.selected_node_for_network(node.network);
    trust_for(&saved, node)
}

fn trust_for(saved: &Node, node: &Node) -> Option<TlsTrust> {
    // a pin belongs to the server, so another spelling of the same url keeps it, while a url
    // that isn't a valid ssl:// one matches nothing
    let same_server = match (Target::parse(&saved.url), Target::parse(&node.url)) {
        (Ok(saved_target), Ok(target)) => saved_target == target,
        _ => false,
    };

    saved.tls.filter(|_| same_server && saved.api_type == node.api_type)
}

async fn save(pending: PendingNodeSelection) -> Result<(), Error> {
    match CustomNodeSave::for_node(&pending.node) {
        CustomNodeSave::Save => check_and_save(pending).await,
        CustomNodeSave::TurnOnTor => save_turning_on_tor(pending, TorSettings::BuiltIn).await,
    }
}

async fn check_and_save(pending: PendingNodeSelection) -> Result<(), Error> {
    let node = &pending.node;

    if let Err(error) = node.check_url().await {
        warn!("error checking node: {error:?}");

        if error.is_certificate_rejected() {
            return Err(certificate_error(node).await);
        }

        // node errors leave out the URL, which can carry an access token, so the alert names
        // the node the user entered here. Neither app logs this error, and the log here keeps
        // only the node error
        return Err(Error::NodeAccessError(format!("{}: {error}", node.url)));
    }

    match Database::global()
        .global_config
        .finish_node_selection(pending)
        .map_err_str(Error::SetSelectedNodeError)?
    {
        NodeSaveOutcome::Saved => Ok(()),
        NodeSaveOutcome::Superseded => Err(Error::SelectionSuperseded),
    }
}

/// Turns on `tor` to reach an onion node, then checks and saves the node, turning Tor back off
/// when the node isn't saved
///
/// The work runs as its own task, so closing the loading popup, which drops the caller's future,
/// stops the check and still turns Tor back off
async fn save_turning_on_tor(pending: PendingNodeSelection, tor: TorSettings) -> Result<(), Error> {
    let cancel = CancellationToken::new();
    let _cancel_when_dropped = cancel.clone().drop_guard();

    let task = cove_tokio::task::spawn(async move {
        // turning Tor on isn't cancelled midway, so a turn-off never races a turn-on
        let turned_on = {
            let tor = tor.clone();
            cove_tokio::task::spawn_blocking(move || TorService::global().set_settings(tor)).await
        };

        turned_on.map_err_str(Error::TorUnavailable)?.map_err_str(Error::TorUnavailable)?;

        let saved = tokio::select! {
            saved = connect_and_save(pending) => saved,
            () = cancel.cancelled() => Err(Error::NodeAccessError("cancelled".to_string())),
        };

        if saved.is_err() {
            let turned_off = cove_tokio::task::spawn_blocking(move || {
                TorService::global().turn_off_if_still(&tor)
            })
            .await;

            match turned_off {
                Ok(Ok(())) => {}
                Ok(Err(error)) => warn!("couldn't turn Tor back off: {error}"),
                Err(error) => warn!("couldn't turn Tor back off: {error}"),
            }
        }

        saved
    });

    task.await.map_err_str(Error::NodeAccessError)?
}

/// What a certificate `node` rejected means: a changed certificate when the node pins one, or
/// else the certificate to offer the user
async fn certificate_error(node: &Node) -> Error {
    if node.tls.is_some() {
        return Error::CertificateChanged;
    }

    match node.read_certificate().await {
        Ok(fingerprint) => Error::CertificateNotTrusted { fingerprint },
        Err(error) => {
            warn!("couldn't read the node's certificate: {error}");
            Error::ReadCertificateError(error.to_string())
        }
    }
}

async fn connect_and_save(pending: PendingNodeSelection) -> Result<(), Error> {
    TorService::global()
        .wait_until_connected()
        .with_timeout(TOR_START_TIMEOUT)
        .await
        .map_err(|_| {
            let seconds = TOR_START_TIMEOUT.as_secs();
            Error::TorUnavailable(format!("Tor didn't connect within {seconds} seconds"))
        })?
        .map_err(Error::TorUnavailable)?;

    check_and_save(pending).await
}

fn node_list(network: Network) -> Vec<Node> {
    match network {
        Network::Bitcoin => {
            let mut nodes = BITCOIN_ELECTRUM
                .iter()
                .map(|(name, url)| Node::new_electrum(name.to_string(), url.to_string(), network))
                .collect::<Vec<Node>>();

            nodes.extend(
                BITCOIN_ESPLORA.iter().map(|(name, url)| {
                    Node::new_esplora(name.to_string(), url.to_string(), network)
                }),
            );

            nodes
        }

        Network::Testnet => {
            let mut nodes = TESTNET_ELECTRUM
                .iter()
                .map(|(name, url)| Node::new_electrum(name.to_string(), url.to_string(), network))
                .collect::<Vec<Node>>();

            nodes.extend(
                TESTNET_ESPLORA.iter().map(|(name, url)| {
                    Node::new_esplora(name.to_string(), url.to_string(), network)
                }),
            );

            nodes
        }

        Network::Signet => SIGNET_ESPLORA
            .iter()
            .map(|(name, url)| Node::new_esplora(name.to_string(), url.to_string(), network))
            .collect::<Vec<Node>>(),

        Network::Testnet4 => {
            let mut nodes = TESTNET4_ESPLORA
                .iter()
                .map(|(name, url)| Node::new_esplora(name.to_string(), url.to_string(), network))
                .collect::<Vec<Node>>();

            nodes.extend(
                TESTNET4_ELECTRUM.iter().map(|(name, url)| {
                    Node::new_electrum(name.to_string(), url.to_string(), network)
                }),
            );

            nodes
        }
    }
}

/// Parses an Esplora url, defaulting to https when no scheme is given
fn parse_esplora_url(url: &str) -> eyre::Result<Url> {
    let url =
        if url.contains("://") { Url::parse(url)? } else { Url::parse(&format!("https://{url}"))? };

    match url.scheme() {
        "http" | "https" => Ok(url),
        scheme => Err(eyre!("unsupported scheme {scheme} for an Esplora node, use http or https")),
    }
}

/// Parses an Electrum url into an ssl or tcp url with a port, using the port as a scheme hint
fn parse_node_url(url: &str) -> eyre::Result<Url> {
    let url = url.replace("http://", "tcp://");
    let url = url.replace("https://", "ssl://");

    let mut url = if url.contains("://") {
        Url::parse(&url)?
    } else {
        let url_str = format!("none://{url}/");
        Url::parse(&url_str)?
    };

    Target::endpoint_host(&url)?;

    // set the scheme properly, use the port as a hint
    match (url.scheme(), url.port()) {
        ("none", Some(50002)) => url
            .set_scheme("ssl")
            .map_err(|()| eyre!("can't set scheme to ssl"))
            .context("original: none, port is 50002")?,
        ("none", Some(50001)) => url
            .set_scheme("tcp")
            .map_err(|()| eyre!("can't set scheme to tcp"))
            .context("original: none, port is 50001")?,
        ("none", port) => {
            url.set_scheme("tcp")
                .map_err(|()| eyre!("can't set scheme to tcp"))
                .wrap_err_with(|| format!("original: none, port is {port:?}"))?;
        }
        _ => {}
    }

    // set the port to if not set, default to 50002 for ssl and 50001 for tcp
    match (url.port(), url.scheme()) {
        (Some(_), _) => {}
        (None, "ssl") => url.set_port(Some(50002)).map_err(|()| eyre!("can't set port"))?,
        (None, "tcp") => url.set_port(Some(50001)).map_err(|()| eyre!("can't set port"))?,
        (None, _) => {
            url.set_port(Some(50002)).map_err(|()| eyre!("can't set port"))?;
        }
    }

    Ok(url)
}

#[uniffi::export]
impl NodeSelection {
    fn to_node(&self) -> Node {
        self.clone().into()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use bitcoin::Network as BitcoinNetwork;

    use super::*;
    use crate::test_support::{ensure_tokio_runtime, fake_node::FakeNode, global_state_test_lock};

    pub(crate) fn selector(network: Network) -> NodeSelector {
        NodeSelector { network }
    }

    // regression for #928: the Electrum-only url rules turned an Esplora url into ssl://host:50002
    #[test]
    fn parse_custom_node_keeps_an_esplora_url_as_entered() {
        let node = selector(Network::Signet)
            .parse_custom_node(
                "https://mutinynet.com/api".to_string(),
                ApiType::Esplora,
                String::new(),
            )
            .unwrap();

        assert_eq!(node.api_type, ApiType::Esplora);
        assert_eq!(node.url, "https://mutinynet.com/api");
        assert_eq!(node.name, "mutinynet.com");
    }

    fn parse_electrum(url: &str) -> Result<Node, Error> {
        selector(Network::Bitcoin).parse_custom_node(
            url.to_string(),
            ApiType::Electrum,
            String::new(),
        )
    }

    #[test]
    fn parse_custom_node_accepts_single_label_hosts() {
        let node = parse_electrum("fulcrum:50001").unwrap();
        assert_eq!(node.url, "tcp://fulcrum:50001/");
        assert_eq!(node.name, "fulcrum");

        assert_eq!(parse_electrum("ssl://fulcrum").unwrap().url, "ssl://fulcrum:50002");
        assert_eq!(parse_electrum("fulcrum:50002").unwrap().url, "ssl://fulcrum:50002/");

        let esplora = selector(Network::Bitcoin)
            .parse_custom_node("http://mempool:3006".to_string(), ApiType::Esplora, String::new())
            .unwrap();
        assert_eq!(esplora.url, "http://mempool:3006/");
        assert_eq!(esplora.name, "mempool");
    }

    #[test]
    fn parse_custom_node_rejects_a_url_without_a_host() {
        assert!(parse_electrum("ssl://:50002").is_err());
    }

    #[test]
    fn parse_custom_node_accepts_a_local_esplora_ip_address() {
        let node = selector(Network::Signet)
            .parse_custom_node(
                "http://192.168.1.10:3002".to_string(),
                ApiType::Esplora,
                String::new(),
            )
            .unwrap();

        assert_eq!(node.url, "http://192.168.1.10:3002/");
        assert_eq!(node.name, "192.168.1.10");
    }

    #[test]
    fn electrum_urls_cannot_include_user_information() {
        for url in ["ssl://user:pass@localhost:50002", "user@localhost:50001"] {
            assert!(matches!(parse_electrum(url), Err(Error::ParseNodeUrlError(_))));
        }
    }

    #[test]
    fn parse_custom_node_maps_electrum_urls_to_electrum_schemes_and_ports() {
        let selector = selector(Network::Bitcoin);
        let parse = |url: &str| {
            selector.parse_custom_node(url.to_string(), ApiType::Electrum, String::new()).unwrap()
        };

        let node = parse("https://electrum.example.com");
        assert_eq!(node.api_type, ApiType::Electrum);
        assert_eq!(node.url, "ssl://electrum.example.com:50002");

        assert_eq!(parse("http://electrum.example.com").url, "tcp://electrum.example.com:50001");
        assert_eq!(parse("electrum.example.com:50002").url, "ssl://electrum.example.com:50002/");
        assert_eq!(parse("electrum.example.com").url, "tcp://electrum.example.com:50001/");
    }

    // the screens re-save the selected custom node by feeding its own values back in, so parsing
    // a saved node must give back the same node instead of falling back to the default
    #[test]
    fn reparsing_a_saved_custom_node_keeps_it() {
        let selector = selector(Network::Signet);

        for (url, api_type) in [
            ("https://mutinynet.com/api", ApiType::Esplora),
            ("electrum.example.com:50002", ApiType::Electrum),
        ] {
            let saved = selector
                .parse_custom_node(url.to_string(), api_type, "Home node".to_string())
                .unwrap();

            let reparsed = selector
                .parse_custom_node(saved.url.clone(), saved.api_type, saved.name.clone())
                .unwrap();

            assert_eq!(reparsed, saved);
        }
    }

    fn selected_node() -> Node {
        Database::global().global_config.selected_node_for_network(Network::Bitcoin)
    }

    fn reset_selected_node() {
        Database::global()
            .global_config
            .set_selected_node(&Node::default(Network::Bitcoin))
            .expect("default node is saved");
    }

    #[tokio::test]
    async fn a_late_node_check_cannot_overwrite_a_newer_selection() {
        let _guard = global_state_test_lock().lock().await;
        ensure_tokio_runtime();
        crate::database::test_support::init_test_database();
        reset_selected_node();

        let fake = FakeNode::start(BitcoinNetwork::Bitcoin);
        let config = Database::global().global_config();
        let earlier = config.begin_node_selection(fake.electrum_node("earlier"));
        let newer = fake.esplora_node("newer");
        NodeSelector::new().check_and_save_node(newer.clone()).await.unwrap();

        assert_eq!(check_and_save(earlier).await, Err(Error::SelectionSuperseded));
        assert_eq!(selected_node(), newer);

        reset_selected_node();
    }

    #[tokio::test]
    async fn reachable_custom_nodes_are_saved_as_the_selected_node() {
        let _guard = global_state_test_lock().lock().await;
        ensure_tokio_runtime();
        crate::database::test_support::init_test_database();
        reset_selected_node();

        let node = FakeNode::start(BitcoinNetwork::Bitcoin);
        let selector = NodeSelector::new();

        for custom in [node.esplora_node("custom esplora"), node.electrum_node("custom electrum")] {
            selector.check_and_save_node(custom.clone()).await.expect("a reachable node is saved");
            assert_eq!(selected_node(), custom);
        }

        reset_selected_node();
    }

    #[tokio::test]
    async fn unreachable_custom_nodes_are_rejected_and_leave_the_selection_alone() {
        let _guard = global_state_test_lock().lock().await;
        ensure_tokio_runtime();
        crate::database::test_support::init_test_database();
        reset_selected_node();

        let selector = NodeSelector::new();
        let mut offline = FakeNode::start(BitcoinNetwork::Bitcoin);
        let refused_electrum = offline.electrum_node("dead electrum");
        let refused_esplora = offline.esplora_node("dead esplora");
        offline.go_offline();

        // a server that answers, but with an error, is as unusable as a missing one
        let broken = FakeNode::start(BitcoinNetwork::Bitcoin);
        broken.on("/blocks/tip/height").fail(400, "not an esplora server");
        let erroring_esplora = broken.esplora_node("erroring esplora");

        let before = selected_node();

        for rejected in [refused_electrum, refused_esplora, erroring_esplora] {
            let name = rejected.name.clone();
            let error = selector
                .check_and_save_node(rejected)
                .await
                .expect_err(&format!("{name} must be rejected"));

            assert!(matches!(error, Error::NodeAccessError(_)), "{name}: {error:?}");
            assert_eq!(selected_node(), before, "{name} must not replace the selected node");
        }

        reset_selected_node();
    }

    // the alert names the node the user entered, but the log never carries its URL, which can
    // hold an access token
    #[tokio::test]
    async fn unreachable_node_url_reaches_the_alert_but_not_the_log() {
        use crate::test_support::log_capture::LogCapture;

        let _guard = global_state_test_lock().lock().await;
        ensure_tokio_runtime();
        crate::database::test_support::init_test_database();
        reset_selected_node();

        let token = "private-node-access-token";
        let mut offline = FakeNode::start(BitcoinNetwork::Bitcoin);
        let mut node = offline.esplora_node("dead esplora");
        offline.go_offline();
        node.url = format!("{}/{token}/api", node.url.trim_end_matches('/'));

        let capture = LogCapture::start();
        let error = NodeSelector::new().check_and_save_node(node.clone()).await.unwrap_err();
        let logs = capture.text();

        assert!(!logs.contains(token), "node check logs quote the node URL");
        assert!(logs.contains("error checking node"), "node check failure was not logged");

        let Error::NodeAccessError(message) = error else {
            panic!("unreachable node returned {error:?}");
        };
        assert!(message.contains(&node.url), "the alert should name {}, got: {message}", node.url);

        reset_selected_node();
    }

    // Node settings shows this text when checking the selected node fails
    #[tokio::test]
    async fn unreachable_selected_node_alert_has_no_rust_debug_text() {
        let _guard = global_state_test_lock().lock().await;
        ensure_tokio_runtime();
        crate::database::test_support::init_test_database();

        let mut offline = FakeNode::start(BitcoinNetwork::Bitcoin);
        let node = offline.esplora_node("dead esplora");
        offline.go_offline();

        let error = NodeSelector::new().check_selected_node(node).await.unwrap_err();
        let message = error.to_string();

        assert!(
            message.starts_with("unable to access node: failed to check node url: "),
            "unexpected alert text: {message}"
        );
        crate::test_support::assert_no_debug_dump(&message);
    }

    mod certificates {
        use super::*;
        use crate::test_support::tls_electrum_server::{TlsElectrumServer, self_signed};

        fn custom_electrum(url: &str) -> Node {
            parse_electrum(url).expect("a valid electrum url")
        }

        fn fingerprint_of_another_certificate() -> CertificateFingerprint {
            CertificateFingerprint::of(&self_signed("localhost").0)
        }

        // the server can't be verified, so the user is shown its fingerprint, and trusting it
        // saves the node pinned to that certificate
        #[tokio::test]
        async fn an_unverifiable_certificate_is_offered_then_pinned_once_trusted() {
            let _guard = global_state_test_lock().lock().await;
            ensure_tokio_runtime();
            crate::database::test_support::init_test_database();
            reset_selected_node();

            // an IPv6 address fails the default trust before any certificate check, by name
            let servers = [
                Some((TlsElectrumServer::start("fulcrum.local"), "127.0.0.1")),
                TlsElectrumServer::start_ipv6("fulcrum.local").map(|server| (server, "[::1]")),
            ];

            for (server, host) in servers.into_iter().flatten() {
                let node = custom_electrum(&format!("ssl://{host}:{}", server.port));
                let selector = NodeSelector::new();

                let error = selector.check_and_save_node(node.clone()).await.unwrap_err();
                let Error::CertificateNotTrusted { fingerprint } = error else {
                    panic!("expected the certificate of {host} to be offered, got {error:?}");
                };
                assert_eq!(fingerprint, server.fingerprint(), "offered a different certificate");
                assert_eq!(
                    selected_node(),
                    Node::default(Network::Bitcoin),
                    "saved an untrusted node"
                );

                selector.trust_certificate_and_save_node(node.clone(), fingerprint).await.unwrap();
                assert_eq!(selected_node(), node.pinned_to(server.fingerprint()));

                reset_selected_node();
            }
        }

        // re-saving the form feeds the node back in without its trust, which must not ask about
        // the same certificate again
        #[tokio::test]
        async fn a_saved_pinned_node_keeps_its_certificate_when_saved_again() {
            let _guard = global_state_test_lock().lock().await;
            ensure_tokio_runtime();
            crate::database::test_support::init_test_database();
            reset_selected_node();

            let server = TlsElectrumServer::start("fulcrum.local");
            let node = custom_electrum(&format!("ssl://127.0.0.1:{}", server.port));
            let selector = NodeSelector::new();
            selector
                .trust_certificate_and_save_node(node.clone(), server.fingerprint())
                .await
                .unwrap();

            let renamed = Node { name: "Home node".to_string(), ..node };
            selector.check_and_save_node(renamed.clone()).await.unwrap();

            assert_eq!(selected_node(), renamed.pinned_to(server.fingerprint()));

            reset_selected_node();
        }

        // a url that trusts one certificate is never offered another, which would turn trust on
        // first use into trust on every save
        #[tokio::test]
        async fn a_changed_certificate_is_refused_instead_of_offered() {
            let _guard = global_state_test_lock().lock().await;
            ensure_tokio_runtime();
            crate::database::test_support::init_test_database();
            reset_selected_node();

            let server = TlsElectrumServer::start("fulcrum.local");
            let node = custom_electrum(&format!("ssl://127.0.0.1:{}", server.port));
            let trusted = node.clone().pinned_to(fingerprint_of_another_certificate());
            Database::global().global_config.set_selected_node(&trusted).unwrap();
            let selector = NodeSelector::new();

            let error = selector.check_and_save_node(node.clone()).await.unwrap_err();
            assert!(matches!(error, Error::CertificateChanged), "{error:?}");

            // a stale caller can still hold a different pin for this same endpoint
            let stale = node.clone().pinned_to(server.fingerprint());
            let error = selector.check_and_save_node(stale).await.unwrap_err();
            assert!(matches!(error, Error::CertificateChanged), "{error:?}");

            let error = selector
                .trust_certificate_and_save_node(node, server.fingerprint())
                .await
                .unwrap_err();
            assert!(matches!(error, Error::CertificateChanged), "{error:?}");

            assert_eq!(selected_node(), trusted, "the trusted certificate was replaced");

            reset_selected_node();
        }

        // a node that can't be reached isn't a certificate problem, so it's never offered
        #[tokio::test]
        async fn an_unreachable_ssl_node_is_not_offered_a_certificate() {
            let _guard = global_state_test_lock().lock().await;
            ensure_tokio_runtime();
            crate::database::test_support::init_test_database();
            reset_selected_node();

            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            drop(listener);

            let node = custom_electrum(&format!("ssl://127.0.0.1:{port}"));
            let error = NodeSelector::new().check_and_save_node(node).await.unwrap_err();

            assert!(matches!(error, Error::NodeAccessError(_)), "{error:?}");
        }

        #[test]
        fn trust_carries_forward_only_to_the_same_electrum_url() {
            let saved = Node::new_electrum(
                "saved".to_string(),
                "ssl://node.example.com:50002".to_string(),
                Network::Bitcoin,
            )
            .pinned_to(fingerprint_of_another_certificate());

            let same = Node { tls: None, name: "renamed".to_string(), ..saved.clone() };
            let other_url =
                Node { url: "ssl://other.example.com:50002".to_string(), ..same.clone() };
            let esplora = Node { api_type: ApiType::Esplora, ..same.clone() };

            assert_eq!(trust_for(&saved, &same), saved.tls);
            assert_eq!(trust_for(&saved, &other_url), None);

            // the parser writes some urls with a trailing slash and others without a port
            for spelling in ["ssl://node.example.com:50002/", "ssl://NODE.example.com"] {
                let respelled = Node { url: spelling.to_string(), ..same.clone() };
                assert_eq!(trust_for(&saved, &respelled), saved.tls, "{spelling}");
            }

            assert_eq!(trust_for(&saved, &esplora), None);
            assert_eq!(trust_for(&Node::default(Network::Bitcoin), &same), None);
        }

        #[test]
        fn certificate_errors_name_the_fingerprint_and_hold_no_debug_text() {
            let fingerprint = fingerprint_of_another_certificate();
            let message = Error::CertificateNotTrusted { fingerprint }.to_string();

            assert!(message.contains(&fingerprint.to_string()), "{message}");
            crate::test_support::assert_no_debug_dump(&message);
            crate::test_support::assert_no_debug_dump(&Error::CertificateChanged.to_string());
        }
    }

    mod onion {
        use std::time::Duration;

        use super::*;
        use crate::test_support::socks_proxy::{
            PROXY_ONLY_ONION_HOST, ProxiedTarget, RecordingSocksProxy, TorTest,
        };

        /// The fake node's Electrum server, reached as an onion service through the test proxy
        fn onion_node(node: &FakeNode) -> Node {
            let node = node.electrum_node("my onion node");
            Node { url: node.url.replace("127.0.0.1", PROXY_ONLY_ONION_HOST), ..node }
        }

        fn selected_node() -> Node {
            Database::global().global_config.selected_node()
        }

        fn pending(node: Node) -> PendingNodeSelection {
            Database::global().global_config.begin_node_selection(node)
        }

        #[tokio::test]
        async fn saving_an_onion_node_with_tor_off_turns_tor_on_and_saves_it() {
            let _tor = TorTest::start().await;
            let proxy = RecordingSocksProxy::start();
            let fake = FakeNode::start(BitcoinNetwork::Bitcoin);
            let node = onion_node(&fake);

            let url = node.url.clone();
            let save = selector(Network::Bitcoin).custom_node_save(url, ApiType::Electrum);
            assert_eq!(
                save,
                CustomNodeSave::TurnOnTor,
                "the screen should say saving turns on Tor"
            );

            save_turning_on_tor(pending(node.clone()), TorSettings::Proxy(proxy.proxy_address()))
                .await
                .unwrap();

            assert_eq!(selected_node(), node);
            assert!(!TorService::global().is_off(), "Tor should stay on for the saved onion node");

            let port = url::Url::parse(&node.url).unwrap().port().unwrap();
            let target = ProxiedTarget::Name(PROXY_ONLY_ONION_HOST.to_string(), port);
            assert!(proxy.targets().contains(&target), "the node check skipped Tor");

            let save = selector(Network::Bitcoin).custom_node_save(node.url, ApiType::Electrum);
            assert_eq!(save, CustomNodeSave::Save, "with Tor on, an onion node saves as usual");
        }

        #[tokio::test]
        async fn an_onion_node_that_cant_be_reached_turns_tor_back_off() {
            let _tor = TorTest::start().await;
            let proxy = RecordingSocksProxy::start();
            let mut fake = FakeNode::start(BitcoinNetwork::Bitcoin);
            let node = onion_node(&fake);
            fake.go_offline();
            let before = selected_node();

            let error =
                save_turning_on_tor(pending(node), TorSettings::Proxy(proxy.proxy_address()))
                    .await
                    .unwrap_err();

            assert!(matches!(error, Error::NodeAccessError(_)), "{error:?}");
            assert!(TorService::global().is_off(), "Tor stayed on for a node that wasn't saved");
            assert_eq!(selected_node(), before);
        }

        // closing the loading popup drops the save, which must still put Tor back the way it was
        #[tokio::test]
        async fn closing_an_onion_save_midway_turns_tor_back_off() {
            let _tor = TorTest::start().await;
            let proxy = RecordingSocksProxy::start();

            // takes connections and never answers, so the node check is still running when the
            // save is dropped
            let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = silent.local_addr().unwrap().port();
            let url = format!("tcp://{PROXY_ONLY_ONION_HOST}:{port}");
            let node = Node::new_electrum("silent onion".into(), url, Network::Bitcoin);
            let before = selected_node();

            let mut state = TorService::global().subscribe();
            let save = tokio::spawn(save_turning_on_tor(
                pending(node),
                TorSettings::Proxy(proxy.proxy_address()),
            ));

            state
                .wait_for(|state| {
                    state.settings.as_ref().is_some_and(|tor| *tor != TorSettings::Off)
                })
                .await
                .unwrap();

            save.abort();

            tokio::time::timeout(
                Duration::from_secs(5),
                state.wait_for(|state| state.settings == Some(TorSettings::Off)),
            )
            .await
            .expect("Tor stayed on after the onion save was closed")
            .unwrap();

            assert_eq!(selected_node(), before);
            drop(silent);
        }
    }
}
