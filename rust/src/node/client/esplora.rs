use std::{collections::BTreeMap, sync::Arc};

use bdk_esplora::{
    EsploraAsyncExt as _,
    esplora_client::{self, r#async::AsyncClient},
};
use bdk_wallet::chain::{
    bitcoin::Address,
    spk_client::{FullScanRequest, FullScanResponse, SyncRequest, SyncResponse},
};
use bdk_wallet::{KeychainKind, chain::BlockId};
use bitcoin::Txid;
use cove_bdk_progressive_scan::{ProgressiveScanner, ScanEvent};
use tap::TapFallible as _;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use cove_http::{HostKind, NetworkRoute};

use crate::node::Node;

use super::{ClientPurpose, ESPLORA_BATCH_SIZE, Error, NodeClientOptions};

#[derive(Debug, Clone)]
pub struct EsploraClient {
    client: Arc<AsyncClient>,
    options: NodeClientOptions,
}

/// reqwest's own redirect limit. A custom policy has to apply it itself
const MAX_REDIRECTS: usize = 10;

/// Direct client for a node on the local network
///
/// The redirect policy reads Tor when a redirect arrives. Turning Tor on leaves a local node's
/// route direct, so the client built earlier is still the one that sends
#[allow(
    clippy::disallowed_methods,
    reason = "esplora-client takes a reqwest 0.12 client so the redirect policy can be set"
)]
fn local_direct_client(
    url: &str,
    route: &NetworkRoute,
    purpose: ClientPurpose,
) -> Result<AsyncClient, Error> {
    let builder = esplora_reqwest::Client::builder()
        .redirect(esplora_reqwest::redirect::Policy::custom(local_redirects_while_tor_is_on));

    // a payjoin broadcast is bounded the same way as on the ordinary builder
    let builder = match purpose {
        ClientPurpose::Standard => builder,
        ClientPurpose::PayjoinBroadcast => builder.timeout(route.timeouts().request),
    };

    let http = builder.build().map_err(|error| {
        Error::CreateEsploraClient(esplora_client::Error::Reqwest(error).into())
    })?;

    Ok(AsyncClient::from_client(url.to_string(), http))
}

fn local_redirects_while_tor_is_on(
    attempt: esplora_reqwest::redirect::Attempt<'_>,
) -> esplora_reqwest::redirect::Action {
    // a public host on this direct connection would see the user's address
    if !follows_direct_redirect(attempt.url().host_str()) {
        return attempt.stop();
    }

    esplora_reqwest::redirect::Policy::limited(MAX_REDIRECTS).redirect(attempt)
}

/// Whether a direct connection may follow a redirect to `host`
///
/// While Tor is on, only a local host is followed. Tor is read when the redirect arrives, so a
/// client built before Tor was turned on still stops
pub(crate) fn follows_direct_redirect(host: Option<&str>) -> bool {
    let local = host.is_some_and(|host| HostKind::of(host) == HostKind::Local);
    local || crate::tor::TorService::global().is_off()
}

impl EsploraClient {
    pub(crate) const fn default_options() -> NodeClientOptions {
        NodeClientOptions { batch_size: ESPLORA_BATCH_SIZE }
    }

    /// A client for `node` on `route`, through the SOCKS proxy when the route is Tor
    ///
    /// A local node connects directly even while Tor is on. Its client follows a redirect to
    /// another local host, and leaves a redirect to anywhere else unanswered while Tor is on,
    /// so a public host never sees the direct connection
    #[allow(clippy::disallowed_methods, reason = "the one place that builds Esplora clients")]
    pub fn new_from_node(
        node: &Node,
        options: NodeClientOptions,
        route: &NetworkRoute,
        purpose: ClientPurpose,
    ) -> Result<Self, Error> {
        // honoring a pinned certificate would take a custom reqwest client, so refuse instead of
        // connecting with weaker trust than the node asked for
        if node.tls.is_some() {
            return Err(Error::PinnedCertificateUnsupported(node.api_type));
        }

        if node.host_kind() == HostKind::Local && !route.is_tor() {
            let client = local_direct_client(&node.url, route, purpose)?;
            return Ok(Self::new_with_options(client.into(), options));
        }

        let builder = esplora_client::Builder::new(&node.url);

        // `socks5h` has the proxy resolve the node's name, see `SocksProxy::url`
        let builder = match route {
            NetworkRoute::Direct => builder,
            NetworkRoute::Tor(proxy) => {
                builder.proxy(&proxy.url()).timeout(route.timeouts().request.as_secs())
            }
        };

        let builder = match purpose {
            ClientPurpose::Standard => builder,
            ClientPurpose::PayjoinBroadcast => {
                builder.timeout(route.timeouts().request.as_secs()).max_retries(0)
            }
        };

        let client =
            builder.build_async().map_err(|error| Error::CreateEsploraClient(error.into()))?;

        Ok(Self::new_with_options(client.into(), options))
    }

    pub const fn new_with_options(client: Arc<AsyncClient>, options: NodeClientOptions) -> Self {
        Self { client, options }
    }

    pub async fn get_height(&self) -> Result<u32, Error> {
        self.client
            .get_height()
            .await
            .map_err(|error| Error::EsploraConnect(error.into()))
            .tap_err(|error| tracing::error!("Failed to get height: {error}"))
    }

    pub async fn get_block_id(&self) -> Result<BlockId, Error> {
        let height = self.get_height().await?;
        let hash = self
            .client
            .get_block_hash(height)
            .await
            .map_err(|error| Error::EsploraConnect(error.into()))
            .tap_err(|error| tracing::error!("Failed to get block hash: {error}"))?;

        Ok(BlockId { height, hash })
    }

    pub async fn full_scan(
        &self,
        request: FullScanRequest<KeychainKind>,
        stop_gap: usize,
    ) -> Result<FullScanResponse<KeychainKind>, Error> {
        self.client
            .full_scan(request, stop_gap, self.options.batch_size)
            .await
            .map_err(|error| Error::EsploraScan(error.into()))
    }

    pub async fn progressive_full_scan(
        &self,
        request: FullScanRequest<KeychainKind>,
        last_revealed_indices: BTreeMap<KeychainKind, u32>,
        stop_gap: usize,
        events: flume::Sender<ScanEvent<KeychainKind>>,
        cancel_token: CancellationToken,
    ) -> cove_bdk_progressive_scan::Result<FullScanResponse<KeychainKind>> {
        ProgressiveScanner::builder()
            .request(request)
            .last_revealed_indices(last_revealed_indices)
            .stop_gap(stop_gap)
            .events(events)
            .cancel_token(cancel_token)
            .esplora(self.client.clone())?
            .parallel_requests(self.options.batch_size)
            .run()
            .await
    }

    pub async fn sync(
        &self,
        request: SyncRequest<(KeychainKind, u32)>,
    ) -> Result<SyncResponse, Error> {
        debug!("starting esplora sync, batch size: {}", self.options.batch_size);

        self.client
            .sync(request, self.options.batch_size)
            .await
            .map_err(|error| Error::EsploraScan(error.into()))
    }

    pub async fn get_confirmed_transaction(
        &self,
        txid: &Txid,
    ) -> Result<Option<bitcoin::Transaction>, Error> {
        let status = self
            .client
            .get_tx_status(txid)
            .await
            .map_err(|error| Error::EsploraGetTransaction(error.into()))?;
        if !status.confirmed {
            return Ok(None);
        }

        let tx = self
            .client
            .get_tx(txid)
            .await
            .map_err(|error| Error::EsploraGetTransaction(error.into()))?;
        Ok(tx)
    }

    /// Fetches a transaction from the mempool or chain; returns `None` if not found
    pub async fn get_transaction(&self, txid: Txid) -> Result<Option<bitcoin::Transaction>, Error> {
        self.client.get_tx(&txid).await.map_err(|error| Error::EsploraGetTransaction(error.into()))
    }

    pub async fn broadcast_transaction(&self, txn: bitcoin::Transaction) -> Result<Txid, Error> {
        self.client.broadcast(&txn).await.map_err(|error| Error::EsploraBroadcast(error.into()))?;

        Ok(txn.compute_txid())
    }

    pub async fn check_address_for_txn(&self, address: Address) -> Result<bool, Error> {
        let stats = self
            .client
            .get_address_stats(&address)
            .await
            .map_err(|error| Error::EsploraAddress(error.into()))?;
        Ok(stats.chain_stats.tx_count > 0 || stats.mempool_stats.tx_count > 0)
    }
}

#[cfg(test)]
mod tests {

    use cove_http::NetworkRoute;
    use cove_types::network::Network;

    use super::EsploraClient;
    use crate::node::Node;

    // a pinned certificate is never dropped, which would connect with the default roots instead
    #[test]
    fn a_pinned_certificate_is_refused() {
        let fingerprint = "01:".repeat(31) + "01";
        let node = Node::new_esplora(
            "Pinned".to_string(),
            "https://esplora.example.com/api".to_string(),
            Network::Signet,
        )
        .pinned_to(fingerprint.parse().unwrap());

        let error = EsploraClient::new_from_node(
            &node,
            EsploraClient::default_options(),
            &NetworkRoute::Direct,
            super::ClientPurpose::Standard,
        )
        .unwrap_err();

        assert!(
            matches!(error, crate::node::client::Error::PinnedCertificateUnsupported(_)),
            "{error:?}"
        );
    }

    // a node URL can carry an access token, and node errors reach logs
    #[tokio::test]
    async fn request_errors_leave_out_the_node_url() {
        let token = "private-node-access-token";
        let node = Node::new_esplora(
            "Private".to_string(),
            format!("http://127.0.0.1:1/{token}/api"),
            Network::Signet,
        );

        let client = EsploraClient::new_from_node(
            &node,
            EsploraClient::default_options(),
            &NetworkRoute::Direct,
            super::ClientPurpose::Standard,
        )
        .unwrap();

        let error = client.get_height().await.unwrap_err();

        assert!(!error.to_string().contains(token), "node error text quotes the node URL");
        assert!(!format!("{error:?}").contains(token), "node error debug quotes the node URL");
        assert_eq!(error.kind(), "esplora_connect");
    }
}
