//! The Electrum connection behind [`super::ElectrumClient`], which is electrum-client's own
//! [`Client`] unless the node pins its certificate

use std::{borrow::Borrow, net::TcpStream, sync::Arc, time::Duration};

use bdk_electrum::electrum_client::{
    Batch, BroadcastPackageRes, Client, ElectrumApi, Error, EstimationMode, GetBalanceRes,
    GetHeadersRes, GetHistoryRes, GetMerkleRes, ListUnspentRes, MempoolInfoRes, Param,
    RawHeaderNotification, ScriptStatus, ServerFeaturesRes, ServerVersionRes, TxidFromPosRes,
    raw_client::{
        CLIENT_NAME, ElectrumSslStream, PROTOCOL_VERSION_MAX, PROTOCOL_VERSION_MIN, RawClient,
    },
    socks::Socks5Stream,
};
use bitcoin::{Script, Txid, consensus::deserialize, hex::FromHex as _};
use cove_http::NetworkRoute;
use rustls::{
    CertificateError, ClientConnection, StreamOwned,
    pki_types::{CertificateDer, ServerName},
};
use tracing::debug;
use url::{Host, Url};

use super::ClientPurpose;
use crate::node::tls::{self, TlsTrust};
use turns::{Failure, Turns};

mod turns;

const DEFAULT_SSL_PORT: u16 = 50002;

/// How long a direct socket may wait on a read or write
///
/// Bounds a server that accepts the connection and then stalls, which would otherwise hold a
/// blocking thread and every request in line for the rest of the session, while leaving room for
/// a slow batch reply
const DIRECT_IO_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a socket on `route` may wait on a read or write, pinned or not
pub(crate) const fn io_timeout(route: &NetworkRoute) -> Duration {
    match route {
        NetworkRoute::Direct => DIRECT_IO_TIMEOUT,
        NetworkRoute::Tor(_) => route.timeouts().request,
    }
}

/// An Electrum connection whose requests take turns
///
/// Each request holds the connection until it has its answer or gives up, including a retry and
/// a reconnect, so requests that are waiting when a connection drops all use its replacement
pub struct Transport {
    turns: Turns<Backend>,
}

/// Which Electrum client backs a connection
///
/// [`Client`] stays the default. A pinned certificate needs a TLS session built from Cove's own
/// rustls config, and [`RawClient`] is the only electrum-client type that takes one
enum Backend {
    Default(Box<Client>),
    Pinned(Box<Pinned>),
}

impl From<Client> for Transport {
    fn from(client: Client) -> Self {
        Self { turns: Turns::new(Backend::Default(Box::new(client))) }
    }
}

impl Transport {
    /// Connects to `url` on `route`, trusting only what `trust` describes
    pub fn connect_pinned(
        url: &str,
        trust: TlsTrust,
        route: NetworkRoute,
        purpose: ClientPurpose,
    ) -> Result<Self, ConnectError> {
        let io_timeout = io_timeout(&route);
        Pinned::connect(Target::parse(url)?, trust, route, purpose, io_timeout).map(Self::from)
    }
}

impl From<Pinned> for Transport {
    fn from(pinned: Pinned) -> Self {
        Self { turns: Turns::new(Backend::Pinned(Box::new(pinned))) }
    }
}

/// A connection with a pinned certificate, and what it takes to open it again
///
/// [`Client`] reconnects on its own and [`RawClient`] doesn't, but a wallet keeps its node client
/// for as long as it's open, so without this one dropped socket would break the node until the
/// app restarts. A reconnect takes the route the client was built on, like [`Client`]'s own; the
/// node client drops a client whose route is no longer current
struct Pinned {
    purpose: ClientPurpose,
    target: Target,
    trust: TlsTrust,
    route: NetworkRoute,
    io_timeout: Duration,
    connection: Connection,
}

struct Connection {
    client: RawClient<ElectrumSslStream>,
    /// The version `server.version` settled on for this socket, negotiated again on every
    /// reconnect, since a different server may answer next time
    protocol_version: String,
}

impl Pinned {
    fn connect(
        target: Target,
        trust: TlsTrust,
        route: NetworkRoute,
        purpose: ClientPurpose,
        io_timeout: Duration,
    ) -> Result<Self, ConnectError> {
        let connection = connect(&target, trust, &route, io_timeout)?;
        Ok(Self { purpose, target, trust, route, io_timeout, connection })
    }

    /// Runs `call`, reconnecting once when the connection turned out to be dead
    ///
    /// Follows electrum-client's retry rule: a protocol error came from the server and would
    /// repeat, while anything else may be a broken socket
    fn call<T>(&mut self, call: impl Fn(&Connection) -> Result<T, Error>) -> Result<T, Failure> {
        let error = match call(&self.connection) {
            Ok(value) => return Ok(value),
            Err(error @ (Error::Protocol(_) | Error::AlreadySubscribed(_))) => {
                return Err(Failure::Request(error));
            }
            Err(error) => error,
        };

        debug!("pinned electrum call failed ({error}), reconnecting");

        self.connection = match connect(&self.target, self.trust, &self.route, self.io_timeout) {
            Ok(connection) => connection,

            // preserve the TLS cause just as the default Electrum client does. The server is
            // there, so everyone in line gets this error first hand rather than an outage
            Err(ConnectError::CertificateRejected(reason)) => {
                let cause = rustls::Error::InvalidCertificate(reason);
                return Err(Failure::Request(Error::IOError(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    cause,
                ))));
            }

            Err(error) => return Err(Failure::Outage(Error::Message(error.to_string()))),
        };

        call(&self.connection).map_err(|error| {
            if is_io_error(&error) { Failure::Outage(error) } else { Failure::Request(error) }
        })
    }
}

/// Tells an outage from a failed request after [`Client`] has done its own reconnect
///
/// [`Client`] doesn't say whether it was the reconnect or the retry on the new connection that
/// failed, only what went wrong before that. Without a retry it lists no errors, so a Payjoin
/// broadcast's failure is always its own
fn default_failure(error: Error) -> Failure {
    match &error {
        Error::AllAttemptsErrored(errors) if errors.last().is_some_and(is_io_error) => {
            Failure::Outage(error)
        }
        _ => Failure::Request(error),
    }
}

const fn is_io_error(error: &Error) -> bool {
    matches!(error, Error::IOError(_) | Error::SharedIOError(_))
}

/// Why a pinned connection, or a certificate read, couldn't be opened
///
/// Node errors reach logs, so none of these quote the node url, which can carry credentials
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("a pinned certificate needs an ssl:// url")]
    NotSsl,

    #[error("the node url isn't a valid host and port")]
    InvalidHost,

    #[error("the server's certificate isn't the one pinned for this node: {0}")]
    CertificateRejected(CertificateError),

    #[error("the server didn't present a certificate")]
    NoCertificate,

    #[error("failed to start a TLS session: {0}")]
    Session(rustls::Error),

    #[error("failed to connect: {0}")]
    Connect(std::io::Error),

    #[error("failed to negotiate a protocol version: {0}")]
    Negotiate(Error),
}

impl ConnectError {
    /// Whether the server answered with a certificate the trust settings rejected
    pub const fn is_certificate_rejected(&self) -> bool {
        matches!(self, Self::CertificateRejected(_))
    }
}

/// An `ssl://` node url, split into the host rustls and the resolver or proxy accept
///
/// Every spelling of the same server parses to the same target, with or without the default port
/// or a trailing slash
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    host: String,
    port: u16,
}

impl Target {
    /// Electrum addresses name only an endpoint, never credentials or an HTTP resource
    pub(crate) fn endpoint_host(url: &Url) -> Result<Host<&str>, ConnectError> {
        if !url.username().is_empty()
            || url.password().is_some()
            || !matches!(url.path(), "" | "/")
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(ConnectError::InvalidHost);
        }

        url.host().ok_or(ConnectError::InvalidHost)
    }

    pub(crate) fn parse(url: &str) -> Result<Self, ConnectError> {
        let parsed = Url::parse(url).map_err(|_| ConnectError::InvalidHost)?;
        if parsed.scheme() != "ssl" {
            return Err(ConnectError::NotSsl);
        }

        let port = parsed.port().unwrap_or(DEFAULT_SSL_PORT);
        let host = match Self::endpoint_host(&parsed)? {
            // an IPv6 host displays with brackets, which neither rustls nor the resolver accepts
            Host::Ipv6(ip) => ip.to_string(),
            // url leaves the case of an ssl:// host as typed, and names are case-insensitive
            Host::Domain(name) => name.to_ascii_lowercase(),
            host => host.to_string(),
        };

        Ok(Self { host, port })
    }

    fn server_name(&self) -> Result<ServerName<'static>, ConnectError> {
        // a pinned certificate ignores the name, but rustls still needs a valid one for the session
        ServerName::try_from(self.host.clone()).map_err(|_| ConnectError::InvalidHost)
    }
}

fn connect(
    target: &Target,
    trust: TlsTrust,
    route: &NetworkRoute,
    io_timeout: Duration,
) -> Result<Connection, ConnectError> {
    let stream = handshake(target, tls::client_config(trust), route, io_timeout)?;
    let client = RawClient::from(stream);
    let protocol_version = negotiate(&client).map_err(ConnectError::Negotiate)?;

    Ok(Connection { client, protocol_version })
}

/// Sends `server.version`, which protocol 1.6 requires before any other request
///
/// [`RawClient::from`] only wraps a stream, and the negotiation electrum-client runs in its own
/// constructors is private, so it's repeated here. The version is kept because electrum-client
/// can't say which one it recorded, and `blockchain.block.headers` is decoded by it
fn negotiate(client: &RawClient<ElectrumSslStream>) -> Result<String, Error> {
    let versions = vec![PROTOCOL_VERSION_MIN.to_string(), PROTOCOL_VERSION_MAX.to_string()];
    let response = client.raw_call(
        "server.version",
        vec![Param::String(CLIENT_NAME.to_string()), Param::StringVec(versions)],
    )?;

    let response: ServerVersionRes = serde_json::from_value(response)?;
    Ok(response.protocol_version)
}

/// 1.6 changed the shape of `blockchain.block.headers`
fn is_at_least_1_6(version: &str) -> bool {
    let mut parts = version.split('.');
    let major = parts.next().and_then(|part| part.parse::<u32>().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|part| part.parse::<u32>().ok()).unwrap_or(0);

    (major, minor) >= (1, 6)
}

/// Decodes `blockchain.block.headers` for the connection's protocol version
///
/// electrum-client only decodes the 1.6 shape when it negotiated the version itself, which it
/// can't for a stream it was handed, so it would read a 1.6 reply as a 1.4 one and fail the scan
fn block_headers(
    connection: &Connection,
    start_height: usize,
    count: usize,
) -> Result<GetHeadersRes, Error> {
    if !is_at_least_1_6(&connection.protocol_version) {
        return connection.client.block_headers(start_height, count);
    }

    let response = connection.client.raw_call(
        "blockchain.block.headers",
        vec![Param::Usize(start_height), Param::Usize(count)],
    )?;

    // `GetHeadersRes` keeps the hex in a private field, so it's read from the reply instead
    let hexes = response
        .get("headers")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| Error::InvalidResponse(response.clone()))?;

    let headers = hexes
        .iter()
        .map(|hex| {
            let hex = hex.as_str().ok_or_else(|| Error::InvalidResponse(response.clone()))?;
            Ok(deserialize(&Vec::<u8>::from_hex(hex)?)?)
        })
        .collect::<Result<Vec<_>, Error>>()?;

    let mut decoded: GetHeadersRes = serde_json::from_value(response)?;
    decoded.headers = headers;

    Ok(decoded)
}

/// Reads the certificate the server at `url` presents, so the user can confirm it before it's
/// pinned
///
/// Nothing about the certificate is verified, and the connection closes unused. The certificate
/// is only trusted once the user accepts it
pub(crate) fn peer_certificate(
    url: &str,
    route: &NetworkRoute,
) -> Result<CertificateDer<'static>, ConnectError> {
    let target = Target::parse(url)?;
    let capture = Arc::new(tls::CapturedCertificate::new());
    handshake(&target, tls::capture_config(capture.clone()), route, io_timeout(route))?;

    capture.take().ok_or(ConnectError::NoCertificate)
}

/// Opens the socket and completes the TLS handshake, so a rejected certificate fails while the
/// client is built, as it does on the default path, instead of on its first request
fn handshake(
    target: &Target,
    config: rustls::ClientConfig,
    route: &NetworkRoute,
    io_timeout: Duration,
) -> Result<ElectrumSslStream, ConnectError> {
    let mut session = ClientConnection::new(Arc::new(config), target.server_name()?)
        .map_err(ConnectError::Session)?;

    let mut tcp = open_socket(target, route, io_timeout).map_err(ConnectError::Connect)?;
    session.complete_io(&mut tcp).map_err(handshake_error)?;

    Ok(StreamOwned::new(session, tcp))
}

/// Opens a socket to `target` on `route`
///
/// On Tor the proxy gets the host name and resolves it, so `.onion` nodes work and the system
/// resolver never sees the name, the same as electrum-client's own proxied connections
#[allow(clippy::disallowed_methods, reason = "the one place that opens pinned Electrum sockets")]
fn open_socket(
    target: &Target,
    route: &NetworkRoute,
    io_timeout: Duration,
) -> std::io::Result<TcpStream> {
    use std::net::ToSocketAddrs as _;

    let timeouts = route.timeouts();
    let tcp = match route {
        NetworkRoute::Direct => {
            let mut last_error = None;
            let mut connected = None;

            for address in (target.host.as_str(), target.port).to_socket_addrs()? {
                match TcpStream::connect_timeout(&address, timeouts.connect) {
                    Ok(tcp) => {
                        connected = Some(tcp);
                        break;
                    }
                    Err(error) => last_error = Some(error),
                }
            }

            connected.ok_or_else(|| {
                last_error.unwrap_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::NotFound, "no addresses for host")
                })
            })?
        }

        NetworkRoute::Tor(proxy) => {
            let proxy_address = proxy.address.to_string();
            let destination = (target.host.as_str(), target.port);
            let stream = match &proxy.credentials {
                None => Socks5Stream::connect(proxy_address, destination, Some(timeouts.connect)),
                Some(credentials) => Socks5Stream::connect_with_password(
                    proxy_address,
                    destination,
                    &credentials.username,
                    &credentials.password,
                    Some(timeouts.connect),
                ),
            }?;

            stream.into_inner()
        }
    };

    tcp.set_read_timeout(Some(io_timeout))?;
    tcp.set_write_timeout(Some(io_timeout))?;

    Ok(tcp)
}

/// Only a rejected certificate counts as one, so a user is never asked to trust their way out of
/// another failure, such as an `ssl://` url pointed at a plaintext port
fn handshake_error(error: std::io::Error) -> ConnectError {
    match error.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>()) {
        Some(rustls::Error::InvalidCertificate(reason)) => {
            ConnectError::CertificateRejected(reason.clone())
        }
        _ => ConnectError::Connect(error),
    }
}

/// `ElectrumApi` isn't object safe, since `raw_call` is generic over its parameters, so the two
/// backends are dispatched by hand
macro_rules! dispatch {
    ($self:expr, $method:ident $(, $arg:expr)*) => {
        $self.turns.join().run(|backend| match backend {
            Backend::Default(client) => client.$method($($arg),*).map_err(default_failure),
            Backend::Pinned(pinned) => {
                pinned.call(|connection| connection.client.$method($($arg),*))
            }
        })
    };
}

/// [`dispatch`] for an argument the pinned call clones, since it may run twice
macro_rules! dispatch_cloned {
    ($self:expr, $method:ident $(, $arg:expr)*; $cloned:ident) => {
        $self.turns.join().run(|backend| match backend {
            Backend::Default(client) => {
                client.$method($($arg,)* $cloned).map_err(default_failure)
            }
            Backend::Pinned(pinned) => {
                pinned.call(|connection| connection.client.$method($($arg,)* $cloned.clone()))
            }
        })
    };
}

impl ElectrumApi for Transport {
    fn raw_call(
        &self,
        method_name: &str,
        params: impl IntoIterator<Item = Param>,
    ) -> Result<serde_json::Value, Error> {
        // collected so a retry can send them again
        let params = params.into_iter().collect::<Vec<_>>();
        dispatch_cloned!(self, raw_call, method_name; params)
    }

    fn batch_call(&self, batch: &Batch) -> Result<Vec<serde_json::Value>, Error> {
        dispatch!(self, batch_call, batch)
    }

    fn block_headers_subscribe_raw(&self) -> Result<RawHeaderNotification, Error> {
        dispatch!(self, block_headers_subscribe_raw)
    }

    fn block_headers_pop_raw(&self) -> Result<Option<RawHeaderNotification>, Error> {
        dispatch!(self, block_headers_pop_raw)
    }

    fn block_header_raw(&self, height: usize) -> Result<Vec<u8>, Error> {
        dispatch!(self, block_header_raw, height)
    }

    fn block_headers(&self, start_height: usize, count: usize) -> Result<GetHeadersRes, Error> {
        self.turns.join().run(|backend| match backend {
            Backend::Default(client) => {
                client.block_headers(start_height, count).map_err(default_failure)
            }
            Backend::Pinned(pinned) => {
                pinned.call(|connection| block_headers(connection, start_height, count))
            }
        })
    }

    fn estimate_fee(&self, number: usize, mode: Option<EstimationMode>) -> Result<f64, Error> {
        dispatch!(self, estimate_fee, number, mode)
    }

    fn relay_fee(&self) -> Result<f64, Error> {
        dispatch!(self, relay_fee)
    }

    fn script_subscribe(&self, script: &Script) -> Result<Option<ScriptStatus>, Error> {
        dispatch!(self, script_subscribe, script)
    }

    fn script_unsubscribe(&self, script: &Script) -> Result<bool, Error> {
        dispatch!(self, script_unsubscribe, script)
    }

    fn script_pop(&self, script: &Script) -> Result<Option<ScriptStatus>, Error> {
        dispatch!(self, script_pop, script)
    }

    fn script_get_balance(&self, script: &Script) -> Result<GetBalanceRes, Error> {
        dispatch!(self, script_get_balance, script)
    }

    fn script_get_history(&self, script: &Script) -> Result<Vec<GetHistoryRes>, Error> {
        dispatch!(self, script_get_history, script)
    }

    fn script_list_unspent(&self, script: &Script) -> Result<Vec<ListUnspentRes>, Error> {
        dispatch!(self, script_list_unspent, script)
    }

    fn transaction_get_raw(&self, txid: &Txid) -> Result<Vec<u8>, Error> {
        dispatch!(self, transaction_get_raw, txid)
    }

    fn transaction_broadcast_raw(&self, raw_tx: &[u8]) -> Result<Txid, Error> {
        self.turns.join().run(|backend| match backend {
            Backend::Default(client) => {
                client.transaction_broadcast_raw(raw_tx).map_err(default_failure)
            }

            // sent once on the connection as it is, whatever happens to it
            Backend::Pinned(pinned) if pinned.purpose == ClientPurpose::PayjoinBroadcast => {
                let client = &pinned.connection.client;
                client.transaction_broadcast_raw(raw_tx).map_err(Failure::Request)
            }

            Backend::Pinned(pinned) => {
                pinned.call(|connection| connection.client.transaction_broadcast_raw(raw_tx))
            }
        })
    }

    fn transaction_get_merkle(&self, txid: &Txid, height: usize) -> Result<GetMerkleRes, Error> {
        dispatch!(self, transaction_get_merkle, txid, height)
    }

    fn txid_from_pos(&self, height: usize, tx_pos: usize) -> Result<Txid, Error> {
        dispatch!(self, txid_from_pos, height, tx_pos)
    }

    fn server_features(&self) -> Result<ServerFeaturesRes, Error> {
        dispatch!(self, server_features)
    }

    fn mempool_get_info(&self) -> Result<MempoolInfoRes, Error> {
        dispatch!(self, mempool_get_info)
    }

    fn ping(&self) -> Result<(), Error> {
        dispatch!(self, ping)
    }

    fn calls_made(&self) -> Result<usize, Error> {
        dispatch!(self, calls_made)
    }

    fn batch_script_subscribe<'s, I>(&self, scripts: I) -> Result<Vec<Option<ScriptStatus>>, Error>
    where
        I: IntoIterator + Clone,
        I::Item: Borrow<&'s Script>,
    {
        dispatch_cloned!(self, batch_script_subscribe; scripts)
    }

    fn batch_script_get_balance<'s, I>(&self, scripts: I) -> Result<Vec<GetBalanceRes>, Error>
    where
        I: IntoIterator + Clone,
        I::Item: Borrow<&'s Script>,
    {
        dispatch_cloned!(self, batch_script_get_balance; scripts)
    }

    fn batch_script_get_history<'s, I>(&self, scripts: I) -> Result<Vec<Vec<GetHistoryRes>>, Error>
    where
        I: IntoIterator + Clone,
        I::Item: Borrow<&'s Script>,
    {
        dispatch_cloned!(self, batch_script_get_history; scripts)
    }

    fn batch_script_list_unspent<'s, I>(
        &self,
        scripts: I,
    ) -> Result<Vec<Vec<ListUnspentRes>>, Error>
    where
        I: IntoIterator + Clone,
        I::Item: Borrow<&'s Script>,
    {
        dispatch_cloned!(self, batch_script_list_unspent; scripts)
    }

    fn batch_transaction_get_raw<'t, I>(&self, txids: I) -> Result<Vec<Vec<u8>>, Error>
    where
        I: IntoIterator + Clone,
        I::Item: Borrow<&'t Txid>,
    {
        dispatch_cloned!(self, batch_transaction_get_raw; txids)
    }

    fn batch_block_header_raw<I>(&self, heights: I) -> Result<Vec<Vec<u8>>, Error>
    where
        I: IntoIterator + Clone,
        I::Item: Borrow<u32>,
    {
        dispatch_cloned!(self, batch_block_header_raw; heights)
    }

    fn batch_estimate_fee<I>(&self, numbers: I) -> Result<Vec<f64>, Error>
    where
        I: IntoIterator + Clone,
        I::Item: Borrow<usize>,
    {
        dispatch_cloned!(self, batch_estimate_fee; numbers)
    }

    fn transaction_broadcast_package_raw<T: AsRef<[u8]>>(
        &self,
        raw_txs: &[T],
    ) -> Result<BroadcastPackageRes, Error> {
        dispatch!(self, transaction_broadcast_package_raw, raw_txs)
    }

    fn batch_transaction_get_merkle<I>(
        &self,
        txids_and_heights: I,
    ) -> Result<Vec<GetMerkleRes>, Error>
    where
        I: IntoIterator + Clone,
        I::Item: Borrow<(Txid, usize)>,
    {
        dispatch_cloned!(self, batch_transaction_get_merkle; txids_and_heights)
    }

    fn txid_from_pos_with_merkle(
        &self,
        height: usize,
        tx_pos: usize,
    ) -> Result<TxidFromPosRes, Error> {
        dispatch!(self, txid_from_pos_with_merkle, height, tx_pos)
    }
}

#[cfg(test)]
mod tests;
