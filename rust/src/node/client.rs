pub mod electrum;
pub mod esplora;

use std::collections::BTreeMap;
use std::sync::Arc;

use bdk_electrum::electrum_client;
use bdk_esplora::esplora_client;
use bdk_wallet::chain::{
    BlockId,
    bitcoin::Address,
    spk_client::{SyncRequest, SyncResponse},
};
use bdk_wallet::{
    KeychainKind,
    chain::{
        ConfirmationBlockTime, TxGraph,
        spk_client::{FullScanRequest, FullScanResponse},
    },
};
use bitcoin::{Transaction, Txid};
use cove_bdk_progressive_scan::ScanEvent;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use cove_http::{HostKind, NetworkRoute};

use crate::{
    node::{Node, NodeConnectionIdentity},
    tor::RouteError,
};

use super::ApiType;

const ELECTRUM_BATCH_SIZE: usize = 10;
const ESPLORA_BATCH_SIZE: usize = 1;

/// A blockchain client bound to the node and the route that created it
///
/// Each request first checks that the route is still current, so a client built before Tor
/// turned on stops instead of sending more requests outside Tor
#[derive(Clone)]
pub struct NodeClient {
    connection_identity: NodeConnectionIdentity,
    host: HostKind,
    route: NetworkRoute,
    backend: NodeClientBackend,
}

#[derive(Clone)]
enum NodeClientBackend {
    Esplora(self::esplora::EsploraClient),
    Electrum(self::electrum::ElectrumClient),
}

impl core::fmt::Debug for NodeClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let backend = match &self.backend {
            NodeClientBackend::Esplora(_) => "Esplora",
            NodeClientBackend::Electrum(_) => "Electrum",
        };

        f.debug_struct("NodeClient")
            .field("connection_identity", &self.connection_identity)
            .field("backend", &backend)
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("failed to create node client: {0}")]
    CreateEsploraClient(EsploraError),

    #[error("failed to create node client: {0}")]
    CreateElectrumClient(electrum_client::Error),

    #[error("failed to create node client: {0}")]
    CreatePinnedElectrumClient(electrum::transport::ConnectError),

    #[error("{0} nodes don't support pinned certificates")]
    PinnedCertificateUnsupported(ApiType),

    #[error("failed to connect to node: {0}")]
    EsploraConnect(EsploraError),

    #[error("failed to connect to node: {0}")]
    ElectrumConnect(electrum_client::Error),

    #[error("failed to complete wallet scan: {0}")]
    ElectrumScan(electrum_client::Error),

    #[error("failed to complete wallet scan: {0}")]
    EsploraScan(EsploraError),

    #[error("failed to complete progressive wallet scan: {0}")]
    ProgressiveScan(#[from] cove_bdk_progressive_scan::Error),

    #[error("failed to get a address: {0}")]
    EsploraAddress(EsploraError),

    #[error("failed to get a address: {0}")]
    ElectrumAddress(electrum_client::Error),

    #[error("failed to broadcast transaction: {0}")]
    EsploraBroadcast(EsploraError),

    #[error("failed to broadcast transaction: {0}")]
    ElectrumBroadcast(electrum_client::Error),

    #[error("failed to get transaction: {0}")]
    EsploraGetTransaction(EsploraError),

    #[error("failed to get transaction: {0}")]
    ElectrumGetTransaction(electrum_client::Error),

    #[error(transparent)]
    Route(#[from] RouteError),
}

/// An esplora client error without the request URL
///
/// A node URL can carry an access token in its path or query, and node errors reach logs, so
/// the only way in is through `From`, which drops it
#[derive(Debug, thiserror::Error)]
// esplora-client's Error has no source, so leaving it out of the chain loses nothing
#[error("{}", cove_bdk_progressive_scan::esplora_error_text(.0))]
pub struct EsploraError(esplora_client::Error);

impl From<esplora_client::Error> for EsploraError {
    fn from(error: esplora_client::Error) -> Self {
        Self(cove_bdk_progressive_scan::esplora_error_without_url(error))
    }
}

impl From<Box<esplora_client::Error>> for EsploraError {
    fn from(error: Box<esplora_client::Error>) -> Self {
        Self::from(*error)
    }
}

impl Error {
    /// A stable name for the failure, safe to log
    ///
    /// The underlying client errors can quote the node URL the user entered, including any
    /// credentials in it
    pub fn kind(&self) -> &'static str {
        match self {
            Self::CreateEsploraClient(_) => "create_esplora_client",
            Self::CreateElectrumClient(_) => "create_electrum_client",
            Self::CreatePinnedElectrumClient(_) => "create_pinned_electrum_client",
            Self::PinnedCertificateUnsupported(_) => "pinned_certificate_unsupported",
            Self::EsploraConnect(_) => "esplora_connect",
            Self::ElectrumConnect(_) => "electrum_connect",
            Self::ElectrumScan(_) => "electrum_scan",
            Self::EsploraScan(_) => "esplora_scan",
            Self::ProgressiveScan(_) => "progressive_scan",
            Self::EsploraAddress(_) => "esplora_address",
            Self::ElectrumAddress(_) => "electrum_address",
            Self::EsploraBroadcast(_) => "esplora_broadcast",
            Self::ElectrumBroadcast(_) => "electrum_broadcast",
            Self::EsploraGetTransaction(_) => "esplora_get_transaction",
            Self::ElectrumGetTransaction(_) => "electrum_get_transaction",
            Self::Route(RouteError::TorUnavailable(_)) => "tor_unavailable",
            Self::Route(RouteError::OnionNeedsTor) => "onion_needs_tor",
            Self::Route(RouteError::Changed) => "route_changed",
        }
    }

    /// Whether the client's route stopped being current, so the same work can run again on a
    /// client built for the new route
    pub(crate) const fn is_route_changed(&self) -> bool {
        matches!(self, Self::Route(RouteError::Changed))
    }

    /// Whether the default trust couldn't verify the node's certificate, the one failure the user
    /// can resolve by trusting the certificate
    pub(crate) fn is_certificate_rejected(&self) -> bool {
        match self {
            Self::CreatePinnedElectrumClient(error) => error.is_certificate_rejected(),
            Self::CreateElectrumClient(error) | Self::ElectrumConnect(error) => {
                electrum_rejected_certificate(error)
            }
            _ => false,
        }
    }
}

/// Whether electrum-client failed because the default trust couldn't verify the server: rustls
/// rejected its certificate, or the url has no name to verify it by, such as an IPv6 address
/// directly or any IP address through Tor
fn electrum_rejected_certificate(error: &electrum_client::Error) -> bool {
    let io_error = match error {
        electrum_client::Error::InvalidDNSNameError(_) | electrum_client::Error::MissingDomain => {
            return true;
        }
        electrum_client::Error::IOError(error) => error,
        electrum_client::Error::SharedIOError(error) => error.as_ref(),
        electrum_client::Error::AllAttemptsErrored(errors) => {
            return errors.iter().any(electrum_rejected_certificate);
        }
        _ => return false,
    };

    io_error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        .is_some_and(|error| matches!(error, rustls::Error::InvalidCertificate(_)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeClientOptions {
    pub batch_size: usize,
}

/// A terminal broadcast must not be retried by the transport
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClientPurpose {
    Standard,
    PayjoinBroadcast,
}

impl NodeClient {
    /// Connects to `node` on the current route, failing rather than leaving Tor when Tor is on
    pub async fn new(node: &Node) -> Result<Self, Error> {
        Self::new_with_options(node, Self::default_options(node)).await
    }

    fn default_options(node: &Node) -> NodeClientOptions {
        match node.api_type {
            ApiType::Esplora => esplora::EsploraClient::default_options(),
            ApiType::Electrum => electrum::ElectrumClient::default_options(),
        }
    }

    pub async fn new_with_options(node: &Node, options: NodeClientOptions) -> Result<Self, Error> {
        Self::connect(node, options, ClientPurpose::Standard).await
    }

    /// Open a dedicated connection with bounded I/O and no automatic broadcast retry
    pub(crate) async fn for_payjoin(node: &Node) -> Result<Self, Error> {
        Self::connect(node, Self::default_options(node), ClientPurpose::PayjoinBroadcast).await
    }

    async fn connect(
        node: &Node,
        options: NodeClientOptions,
        purpose: ClientPurpose,
    ) -> Result<Self, Error> {
        #[cfg(test)]
        crate::manager::portfolio_manager::test_support::record_node();
        let route = node.route()?;
        let backend = match node.api_type {
            ApiType::Esplora => {
                let client = esplora::EsploraClient::new_from_node(node, options, &route, purpose)?;
                NodeClientBackend::Esplora(client)
            }

            ApiType::Electrum => {
                let client =
                    electrum::ElectrumClient::new_from_node(node, options, &route, purpose).await?;
                NodeClientBackend::Electrum(client)
            }
        };

        let connection_identity = node.connection_identity_on(Some(route.clone()));
        Ok(Self { connection_identity, host: node.host_kind(), route, backend })
    }

    pub(crate) fn connection_identity(&self) -> &NodeConnectionIdentity {
        &self.connection_identity
    }

    /// How long a reachability check through this client may wait, given how long it waits
    /// on a direct route
    pub(crate) fn check_timeout(&self, direct: std::time::Duration) -> std::time::Duration {
        if self.route.is_tor() { crate::node::TOR_CHECK_URL_TIMEOUT } else { direct }
    }

    /// Fails with [`RouteError::Changed`] when the current route isn't the one this client was
    /// built on, including when no route is available, so callers can tell a stale client from
    /// a new one that couldn't connect
    fn ensure_route(&self) -> Result<(), Error> {
        let current = crate::tor::TorService::global().route_for(self.host);
        if current.as_ref() != Ok(&self.route) {
            return Err(RouteError::Changed.into());
        }

        Ok(())
    }

    /// Resolves once the current route is no longer the one this client was built on
    pub(crate) async fn route_changed(&self) {
        let mut state = crate::tor::TorService::global().subscribe();
        loop {
            if state.borrow_and_update().route_for(self.host).as_ref() != Ok(&self.route) {
                return;
            }

            // the service lives for the whole process, so its channel never closes
            if state.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// Runs a read, dropping it once the route changes
    ///
    /// A scan or sync can run for minutes, and some reads send a second request after the
    /// first answers, so without this they would keep sending on a route that's no longer
    /// current, outside Tor after Tor turns on
    async fn on_route<T>(
        &self,
        call: impl std::future::Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        #[cfg(test)]
        crate::manager::portfolio_manager::test_support::record_node();
        self.ensure_route()?;

        // the route is checked first, so a call that becomes ready in the same poll as a route
        // change isn't polled again, where it could start its next request on the old route
        tokio::select! {
            biased;

            () = self.route_changed() => Err(RouteError::Changed.into()),
            result = call => result,
        }
    }

    pub async fn check_url(&self) -> Result<(), Error> {
        self.on_route(async {
            match &self.backend {
                NodeClientBackend::Esplora(client) => {
                    client.get_height().await?;
                }

                NodeClientBackend::Electrum(client) => {
                    client.get_height().await?;
                }
            }

            Ok(())
        })
        .await
    }

    pub async fn get_height(&self) -> Result<usize, Error> {
        self.on_route(async {
            match &self.backend {
                NodeClientBackend::Esplora(client) => {
                    let height = client.get_height().await?;
                    Ok(height as usize)
                }

                NodeClientBackend::Electrum(client) => {
                    let height = client.get_height().await?;
                    Ok(height)
                }
            }
        })
        .await
    }

    pub async fn start_wallet_scan(
        &self,
        tx_graph: &TxGraph<ConfirmationBlockTime>,
        full_scan_request: FullScanRequest<KeychainKind>,
        stop_gap: usize,
    ) -> Result<FullScanResponse<KeychainKind>, Error> {
        self.on_route(async {
            let full_scan_result = match &self.backend {
                NodeClientBackend::Esplora(client) => {
                    debug!("starting esplora full scan");
                    client.full_scan(full_scan_request, stop_gap).await?
                }

                NodeClientBackend::Electrum(client) => {
                    debug!("starting electrum full scan");
                    client.full_scan(full_scan_request, tx_graph, stop_gap).await?
                }
            };

            Ok(full_scan_result)
        })
        .await
    }

    pub async fn start_progressive_wallet_scan(
        &self,
        tx_graph: &TxGraph<ConfirmationBlockTime>,
        full_scan_request: FullScanRequest<KeychainKind>,
        last_revealed_indices: BTreeMap<KeychainKind, u32>,
        stop_gap: usize,
        events: flume::Sender<ScanEvent<KeychainKind>>,
        cancel_token: CancellationToken,
    ) -> Result<FullScanResponse<KeychainKind>, Error> {
        // dropping the scan can leave an Electrum batch running on a blocking thread, so the
        // child token is cancelled when this returns and that batch is its last
        let scan_token = cancel_token.child_token().drop_guard();
        let scan = async {
            let scan_token = scan_token.token().clone();
            let result = match &self.backend {
                NodeClientBackend::Esplora(client) => {
                    debug!("starting progressive esplora full scan");
                    client
                        .progressive_full_scan(
                            full_scan_request,
                            last_revealed_indices,
                            stop_gap,
                            events,
                            scan_token,
                        )
                        .await
                }

                NodeClientBackend::Electrum(client) => {
                    debug!("starting progressive electrum full scan");
                    client
                        .progressive_full_scan(
                            full_scan_request,
                            tx_graph,
                            last_revealed_indices,
                            stop_gap,
                            events,
                            scan_token,
                        )
                        .await
                }
            };

            Ok(result?)
        };

        self.on_route(scan).await
    }

    pub async fn sync(
        &self,
        tx_graph: &TxGraph<ConfirmationBlockTime>,
        scan_request: SyncRequest<(KeychainKind, u32)>,
    ) -> Result<SyncResponse, Error> {
        self.on_route(async {
            let scan_result = match &self.backend {
                NodeClientBackend::Esplora(client) => client.sync(scan_request).await?,
                NodeClientBackend::Electrum(client) => client.sync(scan_request, tx_graph).await?,
            };

            Ok(scan_result)
        })
        .await
    }

    pub async fn get_confirmed_transaction(
        &self,
        txid: Arc<Txid>,
    ) -> Result<Option<bitcoin::Transaction>, Error> {
        self.on_route(async {
            match &self.backend {
                NodeClientBackend::Esplora(client) => client.get_confirmed_transaction(&txid).await,
                NodeClientBackend::Electrum(client) => client.get_confirmed_transaction(txid).await,
            }
        })
        .await
    }

    /// Fetches a transaction from the mempool or chain; returns `None` if not found.
    pub async fn get_transaction(&self, txid: Txid) -> Result<Option<bitcoin::Transaction>, Error> {
        self.on_route(async {
            match &self.backend {
                NodeClientBackend::Esplora(client) => client.get_transaction(txid).await,
                NodeClientBackend::Electrum(client) => client.get_transaction(txid).await,
            }
        })
        .await
    }

    pub async fn get_block_id(&self) -> Result<BlockId, Error> {
        self.on_route(async {
            match &self.backend {
                NodeClientBackend::Esplora(client) => client.get_block_id().await,
                NodeClientBackend::Electrum(client) => client.get_block_id().await,
            }
        })
        .await
    }

    pub async fn check_address_for_txn(&self, address: Address) -> Result<bool, Error> {
        self.on_route(async {
            match &self.backend {
                NodeClientBackend::Esplora(client) => {
                    let address = client.check_address_for_txn(address).await?;
                    Ok(address)
                }

                NodeClientBackend::Electrum(client) => {
                    let address = client.check_address_for_txn(address).await?;
                    Ok(address)
                }
            }
        })
        .await
    }

    pub async fn broadcast_transaction(&self, txn: Transaction) -> Result<Txid, Error> {
        // one request whose outcome the user needs, so it isn't dropped midway, where it may
        // already have reached the node
        #[cfg(test)]
        crate::manager::portfolio_manager::test_support::record_node();
        self.ensure_route()?;

        match &self.backend {
            NodeClientBackend::Esplora(client) => client.broadcast_transaction(txn).await,
            NodeClientBackend::Electrum(client) => client.broadcast_transaction(txn).await,
        }
    }
}
