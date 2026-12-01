use std::collections::{BTreeMap, BTreeSet};

use super::{lan_binding::LanBinding, *};
use crate::node::ApiType;

fn address(text: &str) -> SocketAddr {
    text.parse().unwrap()
}

fn ip(text: &str) -> Ipv4Addr {
    text.parse().unwrap()
}

/// The servers a search lists for the given open ports, in its order, each named by the
/// well-known hostname its address answered to on any subnet or else by its reverse lookup, on
/// a device whose resolver finds every name
fn listed(
    network: Network,
    open: &[&str],
    reverse: &[(&str, &str)],
    known: &[&[(&str, &str)]],
) -> Vec<DiscoveredNode> {
    let catalog = Catalog::for_network(network);
    let by_subnet = known
        .iter()
        .map(|subnet| {
            let mut addresses: BTreeMap<String, BTreeSet<Ipv4Addr>> = BTreeMap::new();
            for (hostname, address) in *subnet {
                addresses.entry((*hostname).to_string()).or_default().insert(ip(address));
            }

            addresses
        })
        .collect();

    let known = KnownHosts { by_subnet };
    let route = Route::Lan(LanBinding::InterfaceIndex { index: 1 });

    let mut candidates: Vec<Candidate> = open
        .iter()
        .filter_map(|text| {
            let address = address(text);
            let IpAddr::V4(host) = address.ip() else { return None };
            let reverse = reverse
                .iter()
                .find(|(named, _)| ip(named) == host)
                .map(|(_, name)| (*name).to_string());

            let name =
                known.name_for(host, reverse).map_or(ServerName::Unnamed, ServerName::Resolvable);
            Candidate::new(network, &catalog, address, &name, route)
        })
        .collect();

    candidates.sort_by_key(Candidate::rank);
    candidates.into_iter().map(|candidate| candidate.found).collect()
}

#[test]
fn a_swept_electrum_port_becomes_a_node_named_by_its_reverse_lookup() {
    let nodes = listed(
        Network::Bitcoin,
        &["192.168.1.10:50001"],
        &[("192.168.1.10", "bitcoin.local")],
        &[],
    );

    let expected = DiscoveredNode {
        node: Node::new_electrum(
            "bitcoin.local".to_string(),
            "tcp://bitcoin.local:50001".to_string(),
            Network::Bitcoin,
        ),
        host: "bitcoin.local".to_string(),
        address: "192.168.1.10:50001".to_string(),
        software: None,
    };

    assert_eq!(nodes, vec![expected]);
}

// a TLS server would fail the check when picked, since its certificate isn't from a public
// authority, so an open TLS port on an unknown host is not offered
#[test]
fn an_unnamed_server_is_shown_by_address_and_tls_ports_are_not_offered() {
    let nodes = listed(Network::Bitcoin, &["192.168.1.30:50001", "192.168.1.31:50002"], &[], &[]);

    assert_eq!(nodes.len(), 1, "{nodes:?}");
    assert_eq!(nodes[0].host, "192.168.1.30");
    assert_eq!(nodes[0].node.name, "192.168.1.30");
    assert_eq!(nodes[0].node.url, "tcp://192.168.1.30:50001");
}

#[test]
fn a_known_distribution_uses_its_own_port_meanings_and_lists_first() {
    let nodes = listed(
        Network::Bitcoin,
        &["192.168.1.5:50001", "192.168.1.20:50002", "192.168.1.20:50001"],
        &[],
        &[&[("umbrel.local", "192.168.1.20")]],
    );

    let summary: Vec<_> =
        nodes.iter().map(|found| (found.node.name.as_str(), found.node.url.as_str())).collect();

    assert_eq!(
        summary,
        vec![
            ("Umbrel Electrs (umbrel.local)", "tcp://umbrel.local:50001"),
            // Umbrel's Fulcrum serves plain TCP on 50002, unlike the usual TLS port
            ("Umbrel Fulcrum (umbrel.local)", "tcp://umbrel.local:50002"),
            ("192.168.1.5", "tcp://192.168.1.5:50001"),
        ]
    );

    assert!(nodes.iter().all(|found| found.node.api_type == ApiType::Electrum));
}

#[test]
fn a_well_known_hostname_wins_over_a_reverse_lookup_from_another_subnet() {
    let nodes = listed(
        Network::Bitcoin,
        &["192.168.1.20:50001"],
        &[("192.168.1.20", "node.local")],
        &[&[], &[("umbrel.local", "192.168.1.20")]],
    );

    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].host, "umbrel.local");
    assert_eq!(nodes[0].software.as_deref(), Some("Umbrel Electrs"));
}

#[test]
fn other_networks_use_their_own_electrum_ports_and_no_distribution_ports() {
    let catalog = Catalog::for_network(Network::Signet);

    assert_eq!(catalog.generic_port_numbers(), vec![60601]);
    assert!(catalog.known_hostnames().is_empty());

    let nodes = listed(Network::Signet, &["192.168.1.10:60601", "192.168.1.10:50001"], &[], &[]);

    assert_eq!(nodes.len(), 1, "a mainnet port is not a signet server: {nodes:?}");
    assert_eq!(nodes[0].node.url, "tcp://192.168.1.10:60601");
    assert_eq!(nodes[0].node.network, Network::Signet);
}

// a name the device can't resolve would leave the saved node unable to connect, so the server
// keeps its name on screen but is saved by address, while a name that resolves follows the
// server when the router hands it a new address
#[test]
fn a_server_is_saved_by_name_only_when_the_name_resolves_here() {
    let catalog = Catalog::for_network(Network::Bitcoin);
    let route = Route::Lan(LanBinding::InterfaceIndex { index: 1 });
    let address = address("192.168.1.20:50001");

    let saved = |name: ServerName| {
        let found =
            Candidate::new(Network::Bitcoin, &catalog, address, &name, route).unwrap().found;
        (found.host, found.node.url)
    };

    assert_eq!(
        saved(ServerName::Resolvable("umbrel.local".to_string())),
        ("umbrel.local".to_string(), "tcp://umbrel.local:50001".to_string())
    );
    assert_eq!(
        saved(ServerName::ShownOnly("umbrel.local".to_string())),
        ("umbrel.local".to_string(), "tcp://192.168.1.20:50001".to_string())
    );
    assert_eq!(
        saved(ServerName::Unnamed),
        ("192.168.1.20".to_string(), "tcp://192.168.1.20:50001".to_string())
    );
}

// the node screen re-saves the selected custom node by parsing its own values again, so a
// picked discovered node must parse back to itself
#[test]
fn a_discovered_node_parses_back_to_itself_as_a_custom_node() {
    let nodes = listed(
        Network::Bitcoin,
        &["192.168.1.10:50001", "192.168.1.20:50002", "192.168.1.30:50001"],
        &[("192.168.1.10", "bitcoin.local")],
        &[&[("umbrel.local", "192.168.1.20")]],
    );

    let selector = crate::node_connect::tests::selector(Network::Bitcoin);
    for found in nodes {
        let node = found.node;
        let reparsed =
            selector.parse_custom_node(node.url.clone(), node.api_type, node.name.clone()).unwrap();

        assert_eq!(reparsed, node);
    }
}

#[tokio::test]
async fn no_local_interface_means_no_local_network() {
    let cellular = LanInterface {
        ipv4_address: "100.72.1.2".to_string(),
        prefix_length: 24,
        binding: LanBinding::InterfaceIndex { index: 1 },
    };

    assert_eq!(
        Search::sweep(Network::Bitcoin, &[cellular]).unwrap_err(),
        NodeDiscoveryError::NoLocalNetwork
    );
}

// when the platform won't let sockets onto the network, as with a VPN that doesn't allow local
// network access, discovery reports it rather than searching through the default route
#[tokio::test]
async fn a_network_sockets_cannot_be_bound_to_is_reported_as_blocked() {
    let behind_vpn = LanInterface {
        ipv4_address: "192.168.1.18".to_string(),
        prefix_length: 24,
        binding: LanBinding::InterfaceIndex { index: u32::MAX },
    };

    assert_eq!(
        Search::sweep(Network::Bitcoin, &[behind_vpn]).unwrap_err(),
        NodeDiscoveryError::LocalNetworkBlocked
    );
}

// a node's mDNS answer can include addresses off the phone's network, such as a container
// bridge, which only a router would reach, so those are never probed
#[test]
fn only_known_host_addresses_on_the_interfaces_network_are_probed() {
    let subnet = LanSubnet::try_from(&on("192.168.1.18", 16, 1)).unwrap();
    let catalog = Catalog::for_network(Network::Bitcoin);
    let swept: BTreeSet<SocketAddr> = BTreeSet::from([address("192.168.1.20:50001")]);
    let addresses = BTreeSet::from([ip("192.168.1.20"), ip("192.168.7.20"), ip("172.17.0.1")]);

    let targets =
        known_host_targets(&subnet, [("umbrel.local", &addresses)].into_iter(), catalog, &swept);

    assert_eq!(
        targets,
        vec![
            address("192.168.1.20:50002"),
            address("192.168.7.20:50001"),
            address("192.168.7.20:50002"),
        ]
    );
}

fn on(address: &str, prefix_length: u8, index: u32) -> LanInterface {
    LanInterface {
        ipv4_address: address.to_string(),
        prefix_length,
        binding: LanBinding::InterfaceIndex { index },
    }
}

// two addresses on one network share a block that is swept once, while the same block on
// another network, such as Ethernet beside Wi-Fi, is still swept over that network
#[test]
fn a_block_is_swept_once_per_network() {
    let subnets = lan_subnets(&[
        on("192.168.1.18", 24, 1),
        on("192.168.1.19", 24, 1),
        on("192.168.1.30", 24, 2),
    ]);

    assert_eq!(subnets.len(), 2);
    assert_eq!(subnets[1].binding(), LanBinding::InterfaceIndex { index: 2 });
}

// the /16 address narrows to the same /24 but also sweeps that block's edges, so it stays
#[test]
fn a_wider_network_narrowed_to_the_same_block_is_still_swept() {
    let subnets = lan_subnets(&[on("192.168.1.18", 24, 1), on("192.168.1.20", 16, 1)]);

    assert_eq!(subnets.len(), 2);
}

// a phone on several networks at once searches only the first ones the platform reports, so
// the sweep's cost stays bounded
#[test]
fn a_search_covers_at_most_two_subnets_in_the_platforms_order() {
    let subnets =
        lan_subnets(&[on("10.0.5.2", 24, 3), on("192.168.1.18", 24, 1), on("172.16.0.9", 24, 2)]);

    let swept: Vec<Ipv4Addr> = subnets.iter().map(LanSubnet::own_address).collect();
    assert_eq!(swept, vec![ip("10.0.5.2"), ip("192.168.1.18")]);
}

// every open port is asked which chain it serves, so only servers for the selected network are
// listed, and they keep the search's order whatever order their checks finish in
#[tokio::test]
async fn only_servers_for_the_selected_network_are_listed() {
    use super::verify::tests::{Behavior, serve};

    let signet = serve(Behavior::Electrum { network: Network::Signet }).await;
    let mainnet = serve(Behavior::Electrum { network: Network::Bitcoin }).await;
    let web = serve(Behavior::Http).await;
    let second_signet = serve(Behavior::WithoutFeatures { network: Network::Signet }).await;

    let candidate = |host: &str, address: SocketAddr| {
        let node =
            Node::new_electrum(host.to_string(), format!("tcp://{address}"), Network::Signet);
        let found = DiscoveredNode {
            node,
            host: host.to_string(),
            address: address.to_string(),
            software: None,
        };

        let route = Route::Lan(lan_binding::tests::loopback());
        Candidate { found, address, route, known_distribution: false }
    };

    let candidates = vec![
        candidate("signet.local", signet),
        candidate("mainnet.local", mainnet),
        candidate("web.local", web),
        candidate("second.local", second_signet),
    ];

    let search = Search { network: Network::Signet, candidates: stream::iter(candidates).boxed() };
    let mut listed: Vec<Verified> = search.verified().collect().await;
    listed.sort_by(|a, b| a.rank.cmp(&b.rank));

    let summary: Vec<(&str, &str)> = listed
        .iter()
        .map(|verified| (verified.found.host.as_str(), verified.found.node.name.as_str()))
        .collect();

    assert_eq!(
        summary,
        vec![
            ("second.local", "Fulcrum (second.local)"),
            ("signet.local", "Fulcrum (signet.local)"),
        ]
    );
}

/// Runs discovery on a real local network, then picks what it found the way the node screen
/// does
///
/// `COVE_LIVE_LAN_INTERFACE` names this machine's interface by address, prefix and name, such
/// as `192.168.1.18/24@eth0`, and `COVE_LIVE_LAN_NODE` the node url discovery must find, such as
/// `tcp://192.168.1.10:50001`
#[tokio::test]
#[ignore = "needs a local network with an Electrum server, see the doc comment"]
async fn live_lan_discovery_finds_and_connects_to_the_node() {
    crate::test_support::ensure_tokio_runtime();

    let interface = std::env::var("COVE_LIVE_LAN_INTERFACE").expect("COVE_LIVE_LAN_INTERFACE");
    let expected_url = std::env::var("COVE_LIVE_LAN_NODE").expect("COVE_LIVE_LAN_NODE");
    let (address, rest) = interface.split_once('/').expect("address/prefix@name");
    let (prefix, name) = rest.split_once('@').expect("address/prefix@name");

    let name = std::ffi::CString::new(name).expect("interface name");
    // SAFETY: the name is a valid NUL-terminated string for the length of the call
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    assert_ne!(index, 0, "no interface named {name:?}");

    let interface = LanInterface {
        ipv4_address: address.to_string(),
        prefix_length: prefix.parse().expect("prefix length"),
        binding: LanBinding::InterfaceIndex { index },
    };

    let started = std::time::Instant::now();
    let search = Search::sweep(Network::Bitcoin, &[interface]).expect("a local network");
    let nodes: Vec<DiscoveredNode> = search
        .verified()
        .map(|verified| {
            println!("listed {} after {:?}", verified.found.address, started.elapsed());
            verified.found
        })
        .collect()
        .await;

    println!("discovery took {:?} and found {nodes:#?}", started.elapsed());

    let found = nodes
        .iter()
        .find(|found| found.node.url == expected_url)
        .unwrap_or_else(|| panic!("{expected_url} not found in {nodes:#?}"));

    found.node.check_url().await.expect("the discovered node answers once picked");
}
