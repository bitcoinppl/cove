use cove_http::NetworkRoute;
use cove_types::network::Network;

use super::{turns::NotSent, *};
use crate::{
    node::{
        Node,
        client::{
            Error as ClientError,
            electrum::{ElectrumClient, connect, electrum_config},
        },
        tls::CertificateFingerprint,
    },
    test_support::{
        ensure_tokio_runtime,
        scripted_electrum_server::{Script, ScriptedElectrumServer, Security},
        socks_proxy::{PROXY_ONLY_HOST, ProxiedTarget, RecordingSocksProxy},
        tls_electrum_server::{PROTOCOL_VERSION, TEST_HEIGHT, TlsElectrumServer, self_signed},
    },
};

fn pinned(fingerprint: CertificateFingerprint) -> TlsTrust {
    TlsTrust::PinnedCertificate { fingerprint }
}

fn node(host: &str, port: u16, trust: Option<TlsTrust>) -> Node {
    let url = format!("ssl://{host}:{port}");
    Node { tls: trust, ..Node::new_electrum("test".to_string(), url, Network::Bitcoin) }
}

async fn client(node: &Node) -> Result<ElectrumClient, ClientError> {
    ensure_tokio_runtime();
    ElectrumClient::new_from_node(
        node,
        ElectrumClient::default_options(),
        &NetworkRoute::Direct,
        super::ClientPurpose::Standard,
    )
    .await
}

async fn height(node: &Node) -> Result<usize, ClientError> {
    client(node).await?.get_height().await
}

fn pinned_transport(server: &TlsElectrumServer) -> Transport {
    let url = format!("ssl://localhost:{}", server.port);
    Transport::connect_pinned(
        &url,
        pinned(server.fingerprint()),
        NetworkRoute::Direct,
        super::ClientPurpose::Standard,
    )
    .unwrap()
}

/// Connects to `server` the way the app does, over plain TCP through electrum-client's own client
/// or over TLS with the certificate pinned
fn transport(
    server: &ScriptedElectrumServer,
    security: Security,
    purpose: ClientPurpose,
) -> Transport {
    let (port, route) = (server.port, NetworkRoute::Direct);
    match security {
        Security::Plain => {
            let config = electrum_config(&route, purpose);
            connect(&format!("tcp://127.0.0.1:{port}"), config).unwrap().into()
        }

        Security::Tls => {
            let trust = pinned(server.fingerprint());
            Transport::connect_pinned(&format!("ssl://localhost:{port}"), trust, route, purpose)
                .unwrap()
        }
    }
}

fn is_not_sent(error: &Error) -> bool {
    let Error::IOError(error) = error else { return false };
    error.get_ref().is_some_and(<dyn std::error::Error + Send + Sync>::is::<NotSent>)
}

/// Reads the pinned client on a turn of its own
fn with_pinned<T>(transport: &Transport, read: impl FnOnce(&mut Pinned) -> T) -> T {
    let read = |backend: &mut Backend| match backend {
        Backend::Pinned(pinned) => Ok(read(pinned)),
        Backend::Default(_) => panic!("not a pinned transport"),
    };
    transport.turns.join().run(read).unwrap()
}

fn protocol_version(transport: &Transport) -> String {
    with_pinned(transport, |pinned| pinned.connection.protocol_version.clone())
}

#[test]
fn dropping_the_server_closes_idle_sessions_and_refuses_reconnects() {
    let server = TlsElectrumServer::start("localhost");
    let transport = pinned_transport(&server);
    assert_eq!(transport.block_headers(TEST_HEIGHT, 1).unwrap().headers.len(), 1);

    drop(server);

    // a live session or a successful reconnect would both return another header
    assert!(matches!(transport.block_headers(TEST_HEIGHT, 1), Err(Error::Message(_))));
}

#[tokio::test]
async fn a_pinned_certificate_connects_to_its_self_signed_server() {
    let server = TlsElectrumServer::start("localhost");
    let node = node("localhost", server.port, Some(pinned(server.fingerprint())));

    assert_eq!(height(&node).await.unwrap(), TEST_HEIGHT);
}

// the case from #298: a server reached by IP address, whose certificate names something else
#[tokio::test]
async fn a_pinned_certificate_ignores_the_host_name() {
    let server = TlsElectrumServer::start("fulcrum.local");
    let node = node("127.0.0.1", server.port, Some(pinned(server.fingerprint())));

    assert_eq!(height(&node).await.unwrap(), TEST_HEIGHT);
}

#[tokio::test]
async fn a_pinned_certificate_connects_over_ipv6() {
    let Some(server) = TlsElectrumServer::start_ipv6("fulcrum.local") else { return };
    let node = node("[::1]", server.port, Some(pinned(server.fingerprint())));

    assert_eq!(height(&node).await.unwrap(), TEST_HEIGHT);
}

#[tokio::test]
async fn a_pinned_certificate_rejects_a_server_presenting_another() {
    let server = TlsElectrumServer::start("localhost");
    let other = CertificateFingerprint::of(&self_signed("localhost").0);
    let node = node("localhost", server.port, Some(pinned(other)));

    let error = height(&node).await.unwrap_err();

    assert!(error.is_certificate_rejected(), "{error}");
    assert!(error.to_string().contains("isn't the one pinned"), "{error}");
}

// a node without trust settings connects exactly as it did before pinning existed
#[tokio::test]
async fn the_default_trust_still_rejects_a_self_signed_server() {
    let server = TlsElectrumServer::start("localhost");

    let error = height(&node("localhost", server.port, None)).await.unwrap_err();

    assert!(matches!(error, ClientError::CreateElectrumClient(_)), "{error:?}");
    assert!(error.is_certificate_rejected(), "{error}");
    assert!(error.to_string().contains("UnknownIssuer"), "{error}");
}

// the default trust verifies by name, so a node reached by an address it can't name is one only
// a pin can trust, and the user is offered its certificate
#[tokio::test]
async fn the_default_trust_rejects_an_address_it_cant_name() {
    if let Some(server) = TlsElectrumServer::start_ipv6("fulcrum.local") {
        let error = height(&node("[::1]", server.port, None)).await.unwrap_err();
        assert!(error.is_certificate_rejected(), "{error}");
    }

    // through Tor, electrum-client wants a name even for an IPv4 address
    let proxy = RecordingSocksProxy::start();
    let server = TlsElectrumServer::start("fulcrum.local");
    let route = NetworkRoute::Tor(proxy.socks_proxy());
    let node = node("127.0.0.1", server.port, None);

    ensure_tokio_runtime();
    let error = ElectrumClient::new_from_node(
        &node,
        ElectrumClient::default_options(),
        &route,
        super::ClientPurpose::Standard,
    )
    .await
    .unwrap_err();

    assert!(error.is_certificate_rejected(), "{error}");
    assert_eq!(
        peer_certificate(&node.url, &route).map(|c| CertificateFingerprint::of(&c)).unwrap(),
        server.fingerprint()
    );
}

// the trust prompt is only for a rejected certificate, never for a node that's just down
#[tokio::test]
async fn an_unreachable_node_is_not_a_certificate_problem() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    for trust in [None, Some(pinned(CertificateFingerprint::of(&self_signed("x").0)))] {
        let error = height(&node("127.0.0.1", port, trust)).await.unwrap_err();
        assert!(!error.is_certificate_rejected(), "{error}");
    }
}

#[tokio::test]
async fn a_pinned_connection_negotiates_the_protocol_version() {
    let server = TlsElectrumServer::start("localhost");
    let transport = pinned_transport(&server);

    assert_eq!(protocol_version(&transport), PROTOCOL_VERSION);
    assert_eq!(transport.block_headers(TEST_HEIGHT, 1).unwrap().headers.len(), 1);
}

#[test]
fn a_reconnect_preserves_certificate_rejection() {
    let server = TlsElectrumServer::start("localhost");
    let transport = pinned_transport(&server);
    let replacement = TlsElectrumServer::start("localhost");

    // route only the reconnect to a second server without changing the trusted leaf
    with_pinned(&transport, |pinned| pinned.target.port = replacement.port);
    drop(server);

    let error = transport.block_headers(TEST_HEIGHT, 1).unwrap_err();
    assert!(ClientError::ElectrumConnect(error).is_certificate_rejected());
    assert_eq!(replacement.connections(), 1, "didn't try to reconnect");
}

// a reconnect opens a new session, so it negotiates again instead of keeping the old version
#[tokio::test]
async fn a_reconnect_negotiates_again() {
    let server = TlsElectrumServer::start("localhost");
    let transport = pinned_transport(&server);

    // the server answers this one and then drops the socket, so the next call reconnects
    server.hang_up_once();
    assert_eq!(transport.block_headers(TEST_HEIGHT, 1).unwrap().headers.len(), 1);
    assert_eq!(transport.block_headers(TEST_HEIGHT, 1).unwrap().headers.len(), 1);

    assert_eq!(server.connections(), 2, "did not reconnect");
    assert_eq!(protocol_version(&transport), PROTOCOL_VERSION);
}

// a wallet keeps its node client while it's open, so the client outlives a dropped socket
#[tokio::test]
async fn a_pinned_client_recovers_when_the_server_hangs_up() {
    let server = TlsElectrumServer::start("localhost");
    let node = node("localhost", server.port, Some(pinned(server.fingerprint())));
    let client = client(&node).await.unwrap();

    assert_eq!(client.get_height().await.unwrap(), TEST_HEIGHT);

    server.hang_up_once();
    assert_eq!(client.get_height().await.unwrap(), TEST_HEIGHT);
    assert_eq!(client.get_height().await.unwrap(), TEST_HEIGHT, "did not reconnect");
}

// calls that are waiting when the connection drops all use the one that replaces it
#[tokio::test]
async fn concurrent_calls_share_one_reconnect() {
    let server = TlsElectrumServer::start("localhost");
    let node = node("localhost", server.port, Some(pinned(server.fingerprint())));
    let client = client(&node).await.unwrap();

    server.hang_up_once();
    let calls = (0..8)
        .map(|_| {
            let client = client.clone();
            tokio::spawn(async move { client.get_height().await })
        })
        .collect::<Vec<_>>();

    for call in calls {
        assert_eq!(call.await.unwrap().unwrap(), TEST_HEIGHT);
    }

    assert_eq!(server.connections(), 2, "didn't share one reconnect");
}

// the broadcast may have reached the node before the connection failed, so only the caller may
// decide to send it again
fn payjoin_broadcast_is_sent_once(security: Security) {
    let server = ScriptedElectrumServer::start(security, Script::Close, 0);
    let transport = transport(&server, security, ClientPurpose::PayjoinBroadcast);

    let error = transport.transaction_broadcast_raw(&[0; 10]).unwrap_err();

    assert!(!is_not_sent(&error), "{error}");
    assert_eq!(server.received("blockchain.transaction.broadcast"), 1);
    assert_eq!(server.connections(), 1, "reconnected");
}

#[test]
fn a_payjoin_broadcast_is_sent_once_when_a_default_connection_drops() {
    payjoin_broadcast_is_sent_once(Security::Plain);
}

#[test]
fn a_payjoin_broadcast_is_sent_once_when_a_pinned_connection_drops() {
    payjoin_broadcast_is_sent_once(Security::Tls);
}

#[test]
fn the_certificate_read_is_the_one_the_server_presents() {
    let server = TlsElectrumServer::start("localhost");
    let url = format!("ssl://localhost:{}", server.port);

    let certificate = peer_certificate(&url, &NetworkRoute::Direct).unwrap();

    assert_eq!(CertificateFingerprint::of(&certificate), server.fingerprint());
}

#[test]
fn reading_a_certificate_from_an_unreachable_host_fails_to_connect() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let error =
        peer_certificate(&format!("ssl://127.0.0.1:{port}"), &NetworkRoute::Direct).unwrap_err();

    assert!(matches!(error, ConnectError::Connect(_)), "{error}");
}

// a pinned connection skips electrum-client's own proxy support, so it must still go through
// Tor, sending the name for the proxy to resolve
#[test]
fn pinned_connections_and_certificate_reads_go_through_tor() {
    for proxy in [RecordingSocksProxy::start(), RecordingSocksProxy::start_with_credentials()] {
        let server = TlsElectrumServer::start(PROXY_ONLY_HOST);
        let route = NetworkRoute::Tor(proxy.socks_proxy());
        let url = format!("ssl://{PROXY_ONLY_HOST}:{}", server.port);

        let certificate = peer_certificate(&url, &route).unwrap();
        assert_eq!(CertificateFingerprint::of(&certificate), server.fingerprint());

        let transport = Transport::connect_pinned(
            &url,
            pinned(server.fingerprint()),
            route,
            super::ClientPurpose::Standard,
        )
        .unwrap();
        assert_eq!(transport.block_headers(TEST_HEIGHT, 1).unwrap().headers.len(), 1);

        let expected = ProxiedTarget::Name(PROXY_ONLY_HOST.to_string(), server.port);
        assert_eq!(proxy.targets(), vec![expected.clone(), expected]);
    }
}

#[test]
fn a_pinned_certificate_needs_an_ssl_url() {
    assert!(matches!(Target::parse("tcp://localhost:50001"), Err(ConnectError::NotSsl)));

    for url in [
        "ssl://localhost:50002/api",
        "ssl://localhost:50002/?a=b",
        "ssl://localhost:50002#x",
        "ssl://user@localhost:50002",
        "ssl://user:pass@localhost:50002",
    ] {
        assert!(matches!(Target::parse(url), Err(ConnectError::InvalidHost)), "{url}");
    }
}

#[test]
fn targets_default_to_the_electrum_ssl_port() {
    let target = |host: &str, port| Target { host: host.to_string(), port };

    assert_eq!(Target::parse("ssl://node.example.com").unwrap(), target("node.example.com", 50002));
    assert_eq!(
        Target::parse("ssl://node.example.com:993").unwrap(),
        target("node.example.com", 993)
    );
    assert_eq!(Target::parse("ssl://[::1]:50002").unwrap(), target("::1", 50002));
    assert_eq!(Target::parse("ssl://Node.Example.com").unwrap(), target("node.example.com", 50002));
}

#[test]
fn protocol_versions_compare_by_number() {
    for (version, expected) in
        [("1.6", true), ("1.10", true), ("2.0", true), ("1.4", false), ("1.5", false), ("", false)]
    {
        assert_eq!(is_at_least_1_6(version), expected, "{version}");
    }
}

mod overlapping_requests;
mod turn_order;
