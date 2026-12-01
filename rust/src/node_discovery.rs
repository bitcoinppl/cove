//! Finds Electrum servers on the local network
//!
//! Discovery runs only when the person asks for it, and only on the Wi-Fi or Ethernet networks
//! the app reports. It looks up well-known node hostnames over mDNS and probes the device's own
//! subnet for the network's Electrum ports with bare TCP connections. Each open port is named
//! and asked which chain it serves as soon as it answers, while the sweep goes on, so a server
//! is listed within moments of being found and only Electrum servers for the selected network
//! are listed. Every address it probes or returns is a private or link-local one, and every
//! socket is bound to the network being searched, so a VPN can't carry the search off the local
//! network

mod catalog;
mod lan_binding;
mod lan_subnet;
mod mdns;
mod probe;
#[cfg(debug_assertions)]
pub(crate) mod ui_test_search;
pub(crate) mod verify;

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use futures::{
    FutureExt as _, Stream, StreamExt as _,
    future::{BoxFuture, Shared, join, join_all, ready},
    stream::{self, BoxStream},
};
use tokio::net::TcpSocket;
use tracing::{debug, info, warn};

use crate::{network::Network, node::Node};

use catalog::{Catalog, ServicePort};
use lan_binding::LanBinding;
use lan_subnet::LanSubnet;
use mdns::MdnsClient;
use probe::Prober;
use verify::ServerIdentity;

pub use lan_subnet::LanInterface;

/// The longest a whole search runs, after which it ends with the servers found so far
pub const SEARCH_TIME_LIMIT: Duration = Duration::from_secs(30);

/// The most subnets one search covers, the first ones the platform reports, so a phone on
/// several networks at once doesn't multiply the sweep
pub const MAX_SEARCHED_SUBNETS: usize = 2;

/// How many open ports are checked at once, few since a search rarely finds more than a handful
const MAX_CONCURRENT_CHECKS: usize = 4;

/// How many open ports wait for their names at once, each holding one mDNS socket for up to
/// the mDNS wait, enough that a network full of open ports still names them in a few rounds
const MAX_CONCURRENT_NAMINGS: usize = 16;

/// A server found on the local network, which the person can pick as their node
#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Record)]
pub struct DiscoveredNode {
    /// The node to check and save when the person picks it, addressed by its `.local` name
    /// when this device resolves that name to the server, so the saved node follows the server
    /// to a new address, and by IP otherwise
    pub node: Node,
    /// The server's `.local` hostname, or its IP address when it has none
    pub host: String,
    /// The server's IP address and port, such as `192.168.1.10:50001`
    pub address: String,
    /// The node software known or reported to run there, such as `Umbrel Fulcrum`
    pub software: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Error, thiserror::Error)]
#[uniffi::export(Display)]
pub enum NodeDiscoveryError {
    /// None of the interfaces the app reported is on a local network, such as when the phone is
    /// only on cellular data
    #[error("not connected to a local network")]
    NoLocalNetwork,

    /// The local network can't be searched directly, such as when a VPN that doesn't allow local
    /// network access covers the app; searching anyway would send the probes through the VPN
    #[error("the local network can't be reached directly, a VPN may be blocking it")]
    LocalNetworkBlocked,
}

/// The network a search's sockets go over
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Route {
    /// A Wi-Fi or Ethernet network the platform reported
    Lan(LanBinding),
    /// This device's loopback, where UI tests run their servers
    #[cfg(debug_assertions)]
    UiTestLoopback,
}

impl Route {
    fn tcp_socket(self) -> io::Result<TcpSocket> {
        match self {
            Self::Lan(binding) => binding.tcp_socket(),
            #[cfg(debug_assertions)]
            Self::UiTestLoopback => TcpSocket::new_v4(),
        }
    }
}

/// An open port that may be a server, named and waiting for its check
#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    found: DiscoveredNode,
    address: SocketAddr,
    route: Route,
    /// Whether a known node distribution runs the port, which lists it first
    known_distribution: bool,
}

impl Candidate {
    /// The port as a server to check, or `None` when nothing the search looks for runs on it
    fn new(
        network: Network,
        catalog: &Catalog,
        address: SocketAddr,
        name: &ServerName,
        route: Route,
    ) -> Option<Self> {
        let service = catalog.service_for(name.hostname(), address.port())?;
        let found = discovered_node(network, address, name, service);

        Some(Self { found, address, route, known_distribution: service.is_known_distribution() })
    }

    fn rank(&self) -> Rank {
        Rank {
            unknown_distribution: !self.known_distribution,
            host: self.found.host.clone(),
            address: self.found.address.clone(),
        }
    }

    /// The listed server once its check passed, named by its own software when nothing better
    /// is known about it
    fn verified(self, identity: ServerIdentity) -> DiscoveredNode {
        let mut found = self.found;
        if found.software.is_some() {
            return found;
        }

        let Some(software) = identity.software else { return found };
        found.node.name = format!("{software} ({})", found.host);
        found.software = Some(software);
        found
    }
}

/// What a found server is called, and so how the node saved for it reaches it
#[derive(Debug, Clone, PartialEq, Eq)]
enum ServerName {
    /// No `.local` name was found, so the server is shown and saved by its IP address
    Unnamed,
    /// A `.local` name this device's resolver finds at the server, which the saved node
    /// connects by, so it keeps working when the router hands the server a new address
    Resolvable(String),
    /// A `.local` name this device's resolver can't find, such as on Android versions whose
    /// resolver has no mDNS, so the server is shown by name but saved by its IP address
    ShownOnly(String),
}

impl ServerName {
    /// Names the server at `address`, checking whether the name resolves here the way the
    /// saved node will look it up
    async fn check(hostname: Option<String>, address: Ipv4Addr) -> Self {
        let Some(hostname) = hostname else { return Self::Unnamed };

        if mdns::system_resolves(&hostname, address).await {
            Self::Resolvable(hostname)
        } else {
            Self::ShownOnly(hostname)
        }
    }

    fn hostname(&self) -> Option<&str> {
        match self {
            Self::Unnamed => None,
            Self::Resolvable(hostname) | Self::ShownOnly(hostname) => Some(hostname),
        }
    }

    /// The host and port the saved node connects to
    fn node_address(&self, address: SocketAddr) -> String {
        match self {
            Self::Resolvable(hostname) => format!("{hostname}:{}", address.port()),
            Self::Unnamed | Self::ShownOnly(_) => address.to_string(),
        }
    }
}

/// A server's place among the search's servers: known node distributions first, then by
/// hostname and address, so the list keeps one order whatever order servers are found in
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Rank {
    unknown_distribution: bool,
    host: String,
    address: String,
}

/// A server that passed its check, with its place among the search's servers
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    pub rank: Rank,
    pub found: DiscoveredNode,
}

/// One search's open ports, each handed on to its check as soon as it answers and is named
pub struct Search {
    network: Network,
    candidates: BoxStream<'static, Candidate>,
}

impl fmt::Debug for Search {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Search").field("network", &self.network).finish_non_exhaustive()
    }
}

impl Search {
    /// Starts sweeping the given Wi-Fi or Ethernet interfaces for the network's Electrum ports,
    /// or says why they can't be searched
    pub fn sweep(
        network: Network,
        interfaces: &[LanInterface],
    ) -> Result<Self, NodeDiscoveryError> {
        let subnets = lan_subnets(interfaces);
        if subnets.is_empty() {
            return Err(NodeDiscoveryError::NoLocalNetwork);
        }

        let subnets: Vec<LanSubnet> = subnets.into_iter().filter(can_bind_to).collect();
        if subnets.is_empty() {
            return Err(NodeDiscoveryError::LocalNetworkBlocked);
        }

        let catalog = Catalog::for_network(network);
        let prober = Prober::default();
        let known = KnownHosts::look_up(&subnets, catalog.known_hostnames());

        // every subnet is searched at once, drawing on one allowance of open sockets
        let open = stream::select_all(subnets.iter().enumerate().map(|(index, subnet)| {
            open_ports_on(index, subnet, catalog, &prober, known.clone()).boxed()
        }));

        // an address open on two networks is checked over the first that answered
        let mut seen = BTreeSet::new();
        let candidates = open
            .filter(move |port| ready(seen.insert(port.address)))
            .map(move |port| port.named(network, catalog, known.clone()))
            .buffer_unordered(MAX_CONCURRENT_NAMINGS)
            .filter_map(ready)
            .boxed();

        Ok(Self { network, candidates })
    }

    /// Checks every open port, yielding each server for the selected network as its check
    /// passes, in the order the checks finish
    pub fn verified(self) -> impl Stream<Item = Verified> {
        let network = self.network;

        self.candidates
            .map(move |candidate| async move {
                let socket = candidate
                    .route
                    .tcp_socket()
                    .inspect_err(|error| debug!("Can't check {}: {error}", candidate.address))
                    .ok()?;

                match verify::verify(socket, candidate.address, network).await {
                    Ok(identity) => {
                        let rank = candidate.rank();
                        Some(Verified { rank, found: candidate.verified(identity) })
                    }
                    Err(error) => {
                        info!("Not listing {}: {error}", candidate.address);
                        None
                    }
                }
            })
            .buffer_unordered(MAX_CONCURRENT_CHECKS)
            .filter_map(ready)
    }
}

/// The well-known node hostnames mDNS answered on each subnet, looked up once per search while
/// the sweep runs
#[derive(Debug, Default)]
struct KnownHosts {
    /// Each subnet's answers, in the order the subnets are searched
    by_subnet: Vec<BTreeMap<String, BTreeSet<Ipv4Addr>>>,
}

type SharedKnownHosts = Shared<BoxFuture<'static, Arc<KnownHosts>>>;

impl KnownHosts {
    fn look_up(subnets: &[LanSubnet], hostnames: Vec<String>) -> SharedKnownHosts {
        let clients: Vec<MdnsClient> = subnets.iter().map(MdnsClient::on_subnet).collect();

        async move {
            let answers =
                join_all(clients.iter().map(|client| client.lookup(&hostnames, &[]))).await;
            let by_subnet: Vec<_> = answers.into_iter().map(|answers| answers.addresses).collect();

            debug!(
                "mDNS resolved {} well-known node hostnames",
                by_subnet.iter().flatten().count()
            );
            Arc::new(Self { by_subnet })
        }
        .boxed()
        .shared()
    }

    /// The address's name: the well-known hostname it answered to on any subnet, which wins
    /// over the name its own reverse lookup gave
    fn name_for(&self, address: Ipv4Addr, reverse: Option<String>) -> Option<String> {
        self.by_subnet
            .iter()
            .flatten()
            .find(|(_, addresses)| addresses.contains(&address))
            .map(|(hostname, _)| hostname.clone())
            .or(reverse)
    }

    /// The addresses a subnet's well-known hosts answered from
    fn on_subnet(&self, index: usize) -> impl Iterator<Item = (&str, &BTreeSet<Ipv4Addr>)> {
        self.by_subnet
            .get(index)
            .into_iter()
            .flatten()
            .map(|(hostname, addresses)| (hostname.as_str(), addresses))
    }
}

/// A port that accepted a probe, and the network it answered on
#[derive(Debug, Clone, Copy)]
struct OpenPort {
    address: SocketAddr,
    binding: LanBinding,
    mdns: MdnsClient,
}

impl OpenPort {
    /// The port as a server to check, named by the well-known hostname its address answered
    /// to or else by its own reverse lookup, which runs while the hostname lookups finish
    async fn named(
        self,
        network: Network,
        catalog: Catalog,
        known: SharedKnownHosts,
    ) -> Option<Candidate> {
        let IpAddr::V4(ip) = self.address.ip() else { return None };
        let (known, mut reverse) = join(known, self.mdns.lookup(&[], &[ip])).await;

        let hostname = known.name_for(ip, reverse.names.remove(&ip));
        let name = ServerName::check(hostname, ip).await;

        Candidate::new(network, &catalog, self.address, &name, Route::Lan(self.binding))
    }
}

/// Whether sockets can be bound to the subnet's network, checked once before searching it so a
/// subnet the platform won't let the app reach directly is reported instead of silently empty
fn can_bind_to(subnet: &LanSubnet) -> bool {
    subnet
        .binding()
        .tcp_socket()
        .inspect_err(|error| warn!("Can't search {subnet:?} directly: {error}"))
        .is_ok()
}

/// The subnet's open ports as each answers: the sweep of every host, then the well-known hosts'
/// own ports once mDNS has found them
fn open_ports_on(
    index: usize,
    subnet: &LanSubnet,
    catalog: Catalog,
    prober: &Prober,
    known: SharedKnownHosts,
) -> impl Stream<Item = OpenPort> + use<> {
    let binding = subnet.binding();
    let mdns = MdnsClient::on_subnet(subnet);

    let sweep_hosts: Vec<IpAddr> = subnet.hosts().map(IpAddr::V4).collect();
    let sweep_targets = probe::targets(&sweep_hosts, &catalog.generic_port_numbers());
    let swept: BTreeSet<SocketAddr> = sweep_targets.iter().copied().collect();
    let sweep = prober.open_ports(binding, sweep_targets, probe::CONNECT_TIMEOUT);

    let subnet = *subnet;
    let prober = prober.clone();
    let known_ports = known.into_stream().flat_map(move |known| {
        let targets = known_host_targets(&subnet, known.on_subnet(index), catalog, &swept);
        prober.open_ports(binding, targets, probe::CONNECT_TIMEOUT)
    });

    stream::select(sweep, known_ports).map(move |address| OpenPort { address, binding, mdns })
}

/// The well-known hosts' own ports the sweep didn't already probe, on the interface's network
///
/// Known hosts may sit outside the swept /24 on a wider network. An address off the network,
/// such as a container bridge a node also answers mDNS from, would only be reached through a
/// router, so it is never probed
fn known_host_targets<'a>(
    subnet: &LanSubnet,
    known: impl Iterator<Item = (&'a str, &'a BTreeSet<Ipv4Addr>)>,
    catalog: Catalog,
    swept: &BTreeSet<SocketAddr>,
) -> Vec<SocketAddr> {
    known
        .flat_map(|(hostname, addresses)| {
            let hosts: Vec<IpAddr> = addresses
                .iter()
                .copied()
                .filter(|address| subnet.is_on_link(*address))
                .map(IpAddr::V4)
                .collect();

            probe::targets(&hosts, &catalog.port_numbers_for(hostname))
        })
        .filter(|target| !swept.contains(target))
        .collect()
}

/// The subnets to sweep, in the order the platform reported their interfaces
fn lan_subnets(interfaces: &[LanInterface]) -> Vec<LanSubnet> {
    let mut subnets: Vec<LanSubnet> = Vec::new();

    for interface in interfaces {
        let subnet = match LanSubnet::try_from(interface) {
            Ok(subnet) => subnet,
            Err(error) => {
                warn!("Skipping interface for node discovery: {error}");
                continue;
            }
        };

        // hosts reached through two addresses on one network are swept once
        if subnets.iter().any(|earlier| subnet.sweeps_same_hosts_as(earlier)) {
            continue;
        }

        if subnets.len() == MAX_SEARCHED_SUBNETS {
            info!("Not searching {subnet:?}, a search covers {MAX_SEARCHED_SUBNETS} subnets");
            continue;
        }

        subnets.push(subnet);
    }

    subnets
}

fn discovered_node(
    network: Network,
    address: SocketAddr,
    name: &ServerName,
    service: &ServicePort,
) -> DiscoveredNode {
    let host = name.hostname().map_or_else(|| address.ip().to_string(), str::to_string);
    let software = service.software();

    let label = match &software {
        Some(software) => format!("{software} ({host})"),
        None => host.clone(),
    };

    // only plain TCP ports are probed, see the catalog for why TLS servers are left out
    let url = format!("tcp://{}", name.node_address(address));
    let node = Node::new_electrum(label, url, network);

    DiscoveredNode { node, host, address: address.to_string(), software }
}

#[cfg(test)]
mod tests;
