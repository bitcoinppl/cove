//! The leak invariant: with Tor on, node traffic goes through the proxy or nowhere
//!
//! These drive the app's real node clients against the fake node, with a recording SOCKS5
//! proxy standing in for Tor

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

use bdk_wallet::KeychainKind;
use bdk_wallet::chain::{TxGraph, spk_client::SyncRequest};
use bitcoin::Network;
use cove_http::{HostKind, NetworkRoute};

use super::{RouteError, SetTorError, TorService, TorSettings, TorStatus, current_route};
use crate::{
    database::{Database, global_config::GlobalConfigKey},
    network::Network as CoveNetwork,
    node::{
        self, Node,
        client::{Error as NodeClientError, NodeClient},
    },
    test_support::{
        fake_node::FakeNode,
        socks_proxy::{
            ConnectionCounter, PROXY_ONLY_HOST, ProxiedTarget, RecordingSocksProxy, TorTest,
            closed_proxy_address,
        },
    },
};

/// `node` with its host swapped for one only the test proxy can resolve
fn behind_proxy(node: Node) -> Node {
    Node { url: node.url.replace("127.0.0.1", PROXY_ONLY_HOST), ..node }
}

fn port_of(node: &Node) -> u16 {
    url::Url::parse(&node.url).unwrap().port().unwrap()
}

#[tokio::test]
async fn node_traffic_goes_through_the_proxy_with_names_resolved_there() {
    let tor = TorTest::start().await;
    let proxy = RecordingSocksProxy::start();
    tor.use_proxy(proxy.proxy_address());

    assert_node_traffic_goes_through(&proxy).await;
}

// built-in Tor's bridge only serves clients that send its credentials, so a client that drops
// them fails here instead of in the field
#[tokio::test]
async fn node_traffic_authenticates_to_the_built_in_bridge() {
    let _tor = TorTest::start().await;
    let proxy = RecordingSocksProxy::start_with_credentials();
    let service = TorService::global();
    let route = Ok(NetworkRoute::Tor(proxy.socks_proxy()));
    service.publish(Some(TorSettings::BuiltIn), route, TorStatus::Ready);

    assert_node_traffic_goes_through(&proxy).await;
}

async fn assert_node_traffic_goes_through(proxy: &RecordingSocksProxy) {
    let node = FakeNode::start(Network::Bitcoin);
    node.chain().mine(3);

    let esplora = behind_proxy(node.esplora_node("esplora"));
    let electrum = behind_proxy(node.electrum_node("electrum"));

    for node in [&esplora, &electrum] {
        node.check_url().await.unwrap();

        let client = NodeClient::new(node).await.unwrap();
        assert_eq!(client.get_height().await.unwrap(), 3);
    }

    // every stream carried the name, so nothing was looked up outside the proxy
    let targets = proxy.targets();
    for node in [&esplora, &electrum] {
        let expected = ProxiedTarget::Name(PROXY_ONLY_HOST.to_string(), port_of(node));
        assert!(targets.contains(&expected), "{expected:?} missing from {targets:?}");
    }

    assert!(
        targets.iter().all(|target| matches!(target, ProxiedTarget::Name(..))),
        "a client resolved a name itself: {targets:?}"
    );
}

#[tokio::test]
async fn a_down_proxy_fails_connections_instead_of_going_direct() {
    let tor = TorTest::start().await;
    let server = ConnectionCounter::start();
    tor.use_proxy(closed_proxy_address());

    let address = server.address();
    let nodes = [
        Node::new_esplora("esplora".into(), format!("http://{address}/api"), CoveNetwork::Bitcoin),
        Node::new_electrum("electrum".into(), format!("tcp://{address}"), CoveNetwork::Bitcoin),
    ]
    .map(behind_proxy);

    for node in &nodes {
        assert!(node.check_url().await.is_err(), "{} connected without the proxy", node.name);
    }

    assert_eq!(server.count(), 0, "a client reached the server outside Tor");
}

// Tor can't reach a private address, so a node on the local network connects directly, and the
// closed proxy shows Tor wasn't asked
#[tokio::test]
async fn a_local_node_connects_directly_while_tor_is_on() {
    let tor = TorTest::start().await;
    let node = FakeNode::start(Network::Bitcoin);
    tor.use_proxy(closed_proxy_address());

    for local in [node.esplora_node("esplora"), node.electrum_node("electrum")] {
        assert_eq!(local.route(), Ok(NetworkRoute::Direct), "{} isn't routed directly", local.name);
        assert!(!local.connects_through_tor(), "{} says it goes through Tor", local.name);
        assert!(local.check_url().await.is_ok(), "{} didn't connect while Tor was on", local.name);
    }

    let public = behind_proxy(node.esplora_node("public"));
    assert!(public.connects_through_tor(), "a node off the local network skips Tor");
}

#[tokio::test]
async fn onion_nodes_need_tor() {
    let _tor = TorTest::start().await;
    let onion = Node::new_electrum(
        "onion".into(),
        "tcp://abcdefghijklmnopqrstuvwxyz234567abcdefghijklmnopqrstuvwx.onion:50001".into(),
        CoveNetwork::Bitcoin,
    );

    let error = NodeClient::new(&onion).await.unwrap_err();
    assert!(
        matches!(error, crate::node::client::Error::Route(RouteError::OnionNeedsTor)),
        "{error}"
    );
}

#[tokio::test]
async fn tor_stays_on_while_an_onion_node_is_selected() {
    let tor = TorTest::start().await;
    tor.use_proxy(closed_proxy_address());

    let onion = Node::new_electrum(
        "My onion node".into(),
        "tcp://abcdefghijklmnopqrstuvwxyz234567abcdefghijklmnopqrstuvwx.onion:50001".into(),
        CoveNetwork::Bitcoin,
    );
    Database::global().global_config.set_selected_node(&onion).unwrap();

    let error = TorService::global().set_settings(TorSettings::Off).unwrap_err();
    assert_eq!(error, SetTorError::OnionNodeSelected { node_name: "My onion node".into() });
    assert!(current_route().unwrap().is_tor(), "a refused change must leave Tor on");
}

#[tokio::test]
async fn unreadable_settings_block_every_connection() {
    let _tor = TorTest::start().await;
    let server = ConnectionCounter::start();

    Database::global().global_config.set(GlobalConfigKey::TorSettings, "{not json".into()).unwrap();
    TorService::global().restart();

    assert!(matches!(current_route(), Err(RouteError::TorUnavailable(_))));
    assert!(matches!(TorService::global().subscribe().borrow().status, TorStatus::Failed { .. }));

    let node = Node::new_esplora(
        "esplora".into(),
        format!("http://{}/api", server.address()),
        CoveNetwork::Bitcoin,
    );
    assert!(behind_proxy(node.clone()).check_url().await.is_err());
    assert_eq!(server.count(), 0, "a client connected while the Tor setting was unreadable");

    // a node on the local network connects directly in every mode, but not while it's unknown
    let local = TorService::global().subscribe().borrow().route_for(HostKind::Local);
    assert!(matches!(local, Err(RouteError::TorUnavailable(_))), "{local:?}");
    assert!(node.check_url().await.is_err());
    assert_eq!(server.count(), 0, "a local node connected while the Tor setting was unreadable");
}

#[tokio::test]
async fn cached_clients_stop_matching_when_tor_turns_on() {
    let tor = TorTest::start().await;
    let node = FakeNode::start(Network::Bitcoin);
    let esplora = behind_proxy(node.esplora_node("esplora"));

    // an Esplora client connects only when it sends a request, so building it needs no lookup
    let direct_client = NodeClient::new(&esplora).await.unwrap();
    assert_eq!(direct_client.connection_identity(), &esplora.connection_identity());

    let proxy = RecordingSocksProxy::start();
    tor.use_proxy(proxy.proxy_address());

    // the wallet and the transaction watcher drop a client whose identity no longer matches
    assert_ne!(direct_client.connection_identity(), &esplora.connection_identity());
}

#[tokio::test]
async fn a_client_built_before_tor_turns_on_stops_instead_of_going_direct() {
    let tor = TorTest::start().await;
    let server = ConnectionCounter::start();
    let node = Node::new_esplora(
        "esplora".into(),
        format!("http://{PROXY_ONLY_HOST}:{}/api", server.address().port()),
        CoveNetwork::Bitcoin,
    );

    // built on the direct route; an Esplora client connects only when it sends a request
    let client = NodeClient::new(&node).await.unwrap();
    tor.use_proxy(closed_proxy_address());

    let error = client.get_height().await.unwrap_err();
    assert!(matches!(error, crate::node::client::Error::Route(RouteError::Changed)), "{error}");
    assert_eq!(server.count(), 0, "a client built before Tor turned on reached the server");
}

// a sync sends one request per address, so a sync that started on the direct route used to
// send the rest of them outside Tor after Tor turned on
//
// the sync starts on one proxy rather than the direct route, since only the test proxy resolves
// a host that isn't on the local network, and moving to another route stops it the same way
#[tokio::test]
async fn a_running_sync_stops_when_the_route_changes() {
    let tor = TorTest::start().await;
    let first = RecordingSocksProxy::start();
    tor.use_proxy(first.proxy_address());

    // takes connections and never answers, so the sync is still running when the route changes
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = silent.local_addr().unwrap().port();
    let url = format!("http://{PROXY_ONLY_HOST}:{port}/api");
    let node = Node::new_esplora("esplora".into(), url, CoveNetwork::Bitcoin);
    let client = NodeClient::new(&node).await.unwrap();

    let script = bitcoin::ScriptBuf::new_op_return([1; 20]);
    let request =
        SyncRequest::builder().spks_with_indexes([((KeychainKind::External, 0), script)]).build();

    let sync = tokio::spawn(async move { client.sync(&TxGraph::default(), request).await });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    tor.use_proxy(closed_proxy_address());

    let result = tokio::time::timeout(std::time::Duration::from_secs(5), sync)
        .await
        .expect("the sync kept running on the old route after the route changed")
        .unwrap();

    assert!(
        matches!(result, Err(NodeClientError::Route(RouteError::Changed))),
        "expected the sync to stop because the route changed, got {result:?}"
    );
    drop(silent);
}

#[tokio::test]
async fn choosing_the_running_mode_again_changes_nothing() {
    let tor = TorTest::start().await;
    let proxy = closed_proxy_address();
    tor.use_proxy(proxy.clone());

    let mut state = TorService::global().subscribe();
    state.borrow_and_update();

    // the screens send every pick, and leave it to the service to skip one that changes nothing
    TorService::global().set_settings(TorSettings::Proxy(proxy)).unwrap();
    assert!(!state.has_changed().unwrap(), "saving the running mode republished it");
}

// names and addresses, not lookups: a public host string is refused while Tor is on, and a local
// one is not
#[tokio::test]
async fn a_public_redirect_target_is_refused_while_tor_is_on() {
    let tor = TorTest::start().await;
    tor.use_proxy(closed_proxy_address());

    for host in [
        "mempool.space",
        "203.0.113.10",
        "2001:db8::1",
        "[::ffff:8.8.8.8]",
        "abcdefghijklmnop.onion",
        "100.64.0.1",
        "127.0.0.1.example",
        "",
    ] {
        assert!(
            !node::client::esplora::follows_direct_redirect(Some(host)),
            "{host} would be fetched on the direct connection"
        );
    }

    assert!(!node::client::esplora::follows_direct_redirect(None));
}

#[tokio::test]
async fn a_local_redirect_target_is_allowed_while_tor_is_on() {
    let tor = TorTest::start().await;
    tor.use_proxy(closed_proxy_address());

    for host in [
        "127.0.0.1",
        "192.168.1.20",
        "10.0.0.5",
        "localhost",
        "LOCALHOST",
        "umbrel.local",
        "umbrel.local.",
        "[::1]",
    ] {
        assert!(node::client::esplora::follows_direct_redirect(Some(host)), "{host} was refused");
    }
}

#[tokio::test]
async fn a_public_redirect_target_is_allowed_while_tor_is_off() {
    let _tor = TorTest::start().await;

    assert!(node::client::esplora::follows_direct_redirect(Some("mempool.space")));
}

// the same client follows a redirect that stays on the local network, such as another port of
// the node the user added
#[tokio::test]
async fn a_local_esplora_redirect_to_another_local_host_is_followed_while_tor_is_on() {
    let tor = TorTest::start().await;
    tor.use_proxy(closed_proxy_address());

    let target = http_server(height_response(42));
    let node = local_node_redirecting_to(&format!("http://{target}/blocks/tip/height"));

    let height = redirect_height(&node).await.expect("local redirect failed");

    assert_eq!(height, 42);
}

// 203.0.113.10 is documentation space, so it is a public address with no name to look up.
// the client was built while Tor was off; a local node's route stays direct, so this client is
// kept, and the next request must still stop at the redirect
#[tokio::test]
async fn a_local_esplora_client_does_not_follow_a_public_redirect_while_tor_is_on() {
    let tor = TorTest::start().await;
    let node = local_node_redirecting_to("http://203.0.113.10/blocks/tip/height");
    let client = NodeClient::new(&node).await.unwrap();
    tor.use_proxy(closed_proxy_address());

    let error = tokio::time::timeout(Duration::from_secs(5), client.get_height())
        .await
        .expect("the height request hung")
        .unwrap_err();

    assert!(error.to_string().contains("HTTP status 302"), "the redirect was followed: {error}");
}

fn local_node_redirecting_to(location: &str) -> Node {
    let local = http_server(redirect_response(location));
    Node::new_esplora("local".into(), format!("http://{local}"), CoveNetwork::Bitcoin)
}

async fn redirect_height(node: &Node) -> Result<usize, NodeClientError> {
    let client = NodeClient::new(node).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), client.get_height())
        .await
        .expect("the height request hung")
}

fn redirect_response(location: &str) -> String {
    format!(
        "HTTP/1.1 302 Found\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
    )
}

fn height_response(height: u32) -> String {
    let body = height.to_string();
    format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
}

fn http_server(response: String) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("http test server binds");
    let address = listener.local_addr().expect("http test server has an address");

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };

            read_http_head(&mut stream);
            let _ = stream.write_all(response.as_bytes());
        }
    });

    address
}

fn read_http_head(stream: &mut TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = Vec::new();
    let mut chunk = [0; 512];

    while buf.windows(4).all(|window| window != b"\r\n\r\n") && buf.len() < 8192 {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(count) => buf.extend_from_slice(&chunk[..count]),
        }
    }
}
