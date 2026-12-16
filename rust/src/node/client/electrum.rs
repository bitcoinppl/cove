use std::{collections::BTreeMap, sync::Arc};

use bdk_electrum::{
    BdkElectrumClient,
    electrum_client::{
        self, Client, Config, ConfigBuilder, ElectrumApi as _, GetHistoryRes, Param, Socks5Config,
        ToElectrumScriptHash as _,
    },
};
use bdk_wallet::chain::{
    BlockId, ConfirmationBlockTime, TxGraph,
    bitcoin::Address,
    spk_client::{SyncRequest, SyncResponse},
};
use bdk_wallet::{
    KeychainKind,
    chain::spk_client::{FullScanRequest, FullScanResponse},
};
use bitcoin::{Transaction, Txid, consensus::Decodable};
use cove_bdk_progressive_scan::{ProgressiveScanner, ScanEvent};
use cove_util::json::JsonDecodeError;
use serde::Deserialize;
use serde_json::Value;
use tap::TapFallible as _;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use cove_http::NetworkRoute;

use super::{ELECTRUM_BATCH_SIZE, Error, NodeClientOptions, package::PackageStatus};
use crate::node::Node;
use transport::Transport;

pub mod transport;

type ElectrumClientInner = BdkElectrumClient<Transport>;

/// The client config for `route`
///
/// On Tor the client opens its socket through the proxy and sends the node's host name for the
/// proxy to resolve, so `.onion` nodes work and the system resolver never sees the name. TLS
/// runs over the proxied stream, so the proxy only sees encrypted bytes
fn electrum_config(route: &NetworkRoute) -> Config {
    match route {
        NetworkRoute::Direct => Config::default(),
        NetworkRoute::Tor(proxy) => {
            let address = proxy.address.to_string();
            let socks = match &proxy.credentials {
                None => Socks5Config::new(address),
                Some(credentials) => Socks5Config::with_credentials(
                    address,
                    credentials.username.clone(),
                    credentials.password.clone(),
                ),
            };

            // without a timeout a stalled circuit would hold the connection forever
            ConfigBuilder::new().socks5(Some(socks)).timeout(Some(route.timeouts().request)).build()
        }
    }
}

#[allow(clippy::disallowed_methods, reason = "the one place that opens Electrum connections")]
fn connect(url: &str, config: Config) -> Result<Client, electrum_client::Error> {
    Client::from_config(url, config)
}

#[derive(Debug, Deserialize)]
struct ElectrumTransactionResponse {
    hex: String,
    /// Missing for a mempool transaction, since electrs forwards bitcoind's
    /// `getrawtransaction` reply, which only counts confirmations for a block
    confirmations: Option<i64>,
}

/// Reads a verbose `blockchain.transaction.get` reply, `None` while it is unconfirmed
fn confirmed_transaction_from_response(
    response: Value,
) -> Result<Option<bitcoin::Transaction>, Error> {
    fn err(e: impl Into<String>) -> Error {
        Error::ElectrumGetTransaction(electrum_client::Error::InvalidResponse(Value::String(
            e.into(),
        )))
    }

    // serde's own text quotes the rejected value, and this error reaches the transaction
    // watcher's log, so only its category and position are kept
    let tx_response: ElectrumTransactionResponse =
        serde_json::from_value(response).map_err(|error| {
            let error = JsonDecodeError::from(error);
            err(format!("failed to deserialize electrum response: {error}"))
        })?;

    if tx_response.confirmations.is_none_or(|confirmations| confirmations < 1) {
        return Ok(None);
    }

    let bytes = hex::decode(&tx_response.hex)
        .map_err(|error| err(format!("failed to decode hex: {error:?}")))?;

    let txn = Transaction::consensus_decode(&mut bytes.as_slice())
        .map_err(|error| err(format!("failed to decode transaction: {error:?}")))?;

    Ok(Some(txn))
}

#[derive(Clone)]
pub struct ElectrumClient {
    client: Arc<ElectrumClientInner>,
    options: NodeClientOptions,
}

impl ElectrumClient {
    pub const fn new_with_options(
        client: Arc<ElectrumClientInner>,
        options: NodeClientOptions,
    ) -> Self {
        Self { client, options }
    }

    /// Connects to `node` on `route`, through the SOCKS proxy when the route is Tor
    pub async fn new_from_node(
        node: &Node,
        options: NodeClientOptions,
        route: &NetworkRoute,
    ) -> Result<Self, Error> {
        let url = node.url.strip_suffix('/').unwrap_or(&node.url).to_string();
        let trust = node.tls;
        let route = route.clone();

        // use spawn_blocking for the synchronous TCP connection to avoid blocking the async runtime
        let inner_client = cove_tokio::unblock::run_blocking(move || match trust {
            None => connect(&url, electrum_config(&route))
                .map(|client| Transport::Default(Box::new(client)))
                .map_err(Error::CreateElectrumClient),

            Some(trust) => Transport::connect_pinned(&url, trust, route)
                .map_err(Error::CreatePinnedElectrumClient),
        })
        .await?;

        let bdk_client = BdkElectrumClient::new(inner_client);
        let client = Arc::new(bdk_client);

        Ok(Self::new_with_options(client, options))
    }

    pub async fn get_height(&self) -> Result<usize, Error> {
        let client = self.client.clone();
        let header = cove_tokio::unblock::run_blocking(move || {
            client
                .inner
                .block_headers_subscribe()
                .tap_err(|error| error!("Failed to get height: {error:?}"))
        })
        .await
        .map_err(Error::ElectrumConnect)?;

        Ok(header.height)
    }

    pub async fn get_block_id(&self) -> Result<BlockId, Error> {
        let client = self.client.clone();
        let header_notification = cove_tokio::unblock::run_blocking(move || {
            client
                .inner
                .block_headers_subscribe()
                .tap_err(|error| error!("Failed to get height: {error:?}"))
        })
        .await
        .map_err(Error::ElectrumConnect)?;

        let height = header_notification.height as u32;
        let block_hash = header_notification.header.block_hash();

        Ok(BlockId { height, hash: block_hash })
    }

    pub async fn get_confirmed_transaction(
        &self,
        txid: Arc<Txid>,
    ) -> Result<Option<bitcoin::Transaction>, Error> {
        let client = self.client.clone();
        let txid_string = txid.to_string();
        let result = cove_tokio::unblock::run_blocking(move || {
            client
                .inner
                .raw_call(
                    "blockchain.transaction.get",
                    [Param::String(txid_string), Param::Bool(true)],
                )
                .tap_err(|error| error!("electrum failed to get transaction: {error:?}"))
        })
        .await;

        let response = match result {
            Ok(response) => response,
            Err(electrum_client::Error::InvalidResponse(Value::Null)) => return Ok(None),
            Err(electrum_client::Error::Protocol(error_value)) => {
                // Check if this is an error related to verbose flag not being supported
                let error_str = format!("{error_value:?}");
                if error_str.contains("verbose")
                    || error_str.contains("invalid params")
                    || error_str.contains("not supported")
                {
                    warn!(
                        "Server doesn't support verbose transactions, falling back to script-hash method"
                    );

                    let txn = self.get_confirmed_transaction_fallback(*txid).await?;
                    return Ok(txn);
                }

                return Err(Error::ElectrumGetTransaction(electrum_client::Error::Protocol(
                    error_value,
                )));
            }
            Err(error) => return Err(Error::ElectrumGetTransaction(error)),
        };

        confirmed_transaction_from_response(response)
    }

    /// Fetches a transaction from the mempool or chain; returns `None` if not found.
    pub async fn get_transaction(&self, txid: Txid) -> Result<Option<bitcoin::Transaction>, Error> {
        let client = self.client.clone();
        cove_tokio::unblock::run_blocking(move || client.inner.transaction_get(&txid))
            .await
            .map(Some)
            .or_else(|e| match e {
                // Electrum returns a Protocol error when the transaction is not in the
                // mempool or chain; map to Ok(None) for consistent "not found" semantics
                // across node backends.  Some server implementations may also return a
                // null response, so that is handled here too.
                electrum_client::Error::Protocol(_)
                | electrum_client::Error::InvalidResponse(Value::Null) => Ok(None),
                other => Err(Error::ElectrumGetTransaction(other)),
            })
    }

    async fn get_confirmed_transaction_fallback(
        &self,
        txid: Txid,
    ) -> Result<Option<Transaction>, Error> {
        let client = self.client.clone();
        let txid_clone = txid;

        let tx: Transaction =
            cove_tokio::unblock::run_blocking(move || client.inner.transaction_get(&txid_clone))
                .await
                .tap_err(|error| error!("electrum failed to get transaction: {error:?}"))
                .map_err(Error::ElectrumGetTransaction)?;

        let tip_height = self.get_height().await? as u32;

        // Check every output script for its history
        for output in &tx.output {
            let client = self.client.clone();
            let script = output.script_pubkey.clone();

            let history =
                cove_tokio::unblock::run_blocking(move || client.inner.script_get_history(&script))
                    .await
                    .map_err(Error::ElectrumGetTransaction)?;

            // Find our transaction in the history
            if let Some(hist_entry) = history.iter().find(|h| h.tx_hash == txid && h.height > 0) {
                let block_height = hist_entry.height as u32;
                let confirmations = tip_height - block_height + 1;

                if confirmations >= 1 {
                    return Ok(Some(tx));
                }
            }
        }

        Ok(None)
    }

    pub async fn full_scan(
        &self,
        request: FullScanRequest<KeychainKind>,
        tx_graph: &TxGraph<ConfirmationBlockTime>,
        stop_gap: usize,
    ) -> Result<FullScanResponse<KeychainKind>, Error> {
        debug!("start populate_tx_cache");
        let client = self.client.clone();
        let tx_graph = tx_graph.clone();
        cove_tokio::unblock::run_blocking(move || {
            client.populate_tx_cache(tx_graph.full_txs().map(|tx_node| tx_node.tx));
        })
        .await;
        debug!("populate_tx_cache done");

        let client = self.client.clone();
        let batch_size = self.options.batch_size;

        let result = cove_tokio::unblock::run_blocking(move || {
            client.full_scan(request, stop_gap, batch_size, false).map_err(Error::ElectrumScan)
        })
        .await?;

        Ok(result)
    }

    pub async fn progressive_full_scan(
        &self,
        request: FullScanRequest<KeychainKind>,
        tx_graph: &TxGraph<ConfirmationBlockTime>,
        last_revealed_indices: BTreeMap<KeychainKind, u32>,
        stop_gap: usize,
        events: flume::Sender<ScanEvent<KeychainKind>>,
        cancel_token: CancellationToken,
    ) -> cove_bdk_progressive_scan::Result<FullScanResponse<KeychainKind>> {
        debug!("start populate_tx_cache for progressive scan");
        let client = self.client.clone();
        let tx_graph = tx_graph.clone();
        cove_tokio::unblock::run_blocking(move || {
            client.populate_tx_cache(tx_graph.full_txs().map(|tx_node| tx_node.tx));
        })
        .await;
        debug!("populate_tx_cache for progressive scan done");

        let client = self.client.clone();
        let batch_size = self.options.batch_size;
        cove_tokio::unblock::run_blocking(move || {
            ProgressiveScanner::builder()
                .request(request)
                .last_revealed_indices(last_revealed_indices)
                .stop_gap(stop_gap)
                .events(events)
                .cancel_token(cancel_token)
                .electrum(client)?
                .batch_size(batch_size)
                .fetch_prev_txouts(false)
                .run()
        })
        .await
    }

    pub async fn sync(
        &self,
        request: SyncRequest<(KeychainKind, u32)>,
        tx_graph: &TxGraph<ConfirmationBlockTime>,
    ) -> Result<SyncResponse, Error> {
        debug!("start populate_tx_cache");
        let client = self.client.clone();
        let tx_graph = tx_graph.clone();
        cove_tokio::unblock::run_blocking(move || {
            client.populate_tx_cache(tx_graph.full_txs().map(|tx_node| tx_node.tx));
        })
        .await;
        debug!("populate_tx_cache done");

        let client = self.client.clone();
        let batch_size = self.options.batch_size;

        let client = client.clone();

        let result =
            cove_tokio::unblock::run_blocking(move || client.sync(request, batch_size, false))
                .await
                .map_err(Error::ElectrumScan)?;

        Ok(result)
    }

    pub async fn check_address_for_txn(&self, address: Address) -> Result<bool, Error> {
        let client = self.client.clone();
        let txns = cove_tokio::unblock::run_blocking(move || {
            let script = address.script_pubkey();
            client.inner.script_get_history(&script)
        })
        .await
        .map_err(Error::ElectrumAddress)?;

        Ok(!txns.is_empty())
    }

    pub async fn broadcast_transaction(&self, txn: Transaction) -> Result<Txid, Error> {
        let client = self.client.clone();
        let tx_id = cove_tokio::unblock::run_blocking(move || {
            client.inner.transaction_broadcast(&txn).map_err(Error::ElectrumBroadcast)
        })
        .await?;

        Ok(tx_id)
    }

    pub(crate) const fn default_options() -> NodeClientOptions {
        NodeClientOptions { batch_size: ELECTRUM_BATCH_SIZE }
    }
}

impl std::fmt::Debug for ElectrumClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ElectrumClient").field("options", &self.options).finish()
    }
}

impl ElectrumClient {
    pub(crate) async fn package_status(
        &self,
        txid: Txid,
        script: bitcoin::ScriptBuf,
    ) -> Result<Option<PackageStatus>, Error> {
        let client = self.client.clone();

        cove_tokio::unblock::run_blocking(move || {
            let hash = hex::encode(*script.to_electrum_scripthash());
            let response =
                client.inner.raw_call("blockchain.scripthash.get_mempool", [Param::String(hash)]);

            match response {
                Ok(value) => {
                    let entries: Vec<GetHistoryRes> = serde_json::from_value(value)?;
                    if let Some(entry) = entries.iter().find(|entry| entry.tx_hash == txid) {
                        return Ok(pending_status(entry.height));
                    }
                }

                // some servers implement history but not the mempool-only method
                Err(electrum_client::Error::Protocol(_)) => {}
                Err(error) => return Err(error),
            }

            // absence from the mempool does not distinguish confirmation from eviction
            let history = client.inner.script_get_history(&script)?;
            Ok(history_status(&history, txid))
        })
        .await
        .map_err(Error::ElectrumGetTransaction)
    }
}

fn history_status(history: &[GetHistoryRes], txid: Txid) -> Option<PackageStatus> {
    let entry = history.iter().find(|entry| entry.tx_hash == txid)?;
    match entry.height {
        1.. => Some(PackageStatus::Confirmed),
        height => pending_status(height),
    }
}

fn pending_status(height: i32) -> Option<PackageStatus> {
    match height {
        0 => Some(PackageStatus::AllInputsConfirmed),
        -1 => Some(PackageStatus::PendingInputs),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn package_history_requires_a_matching_entry_and_a_known_height() {
        use bitcoin::hashes::Hash as _;

        let id = Txid::all_zeros();
        let entry = |height| GetHistoryRes { height, tx_hash: id, fee: None };
        assert_eq!(history_status(&[], id), None);
        assert_eq!(history_status(&[entry(2)], Txid::from_byte_array([1; 32])), None);
        assert_eq!(history_status(&[entry(-2)], id), None);
        assert_eq!(history_status(&[entry(-1)], id), Some(PackageStatus::PendingInputs));
        assert_eq!(history_status(&[entry(0)], id), Some(PackageStatus::AllInputsConfirmed));
        assert_eq!(history_status(&[entry(2)], id), Some(PackageStatus::Confirmed));
        assert_eq!(pending_status(2), None);
    }

    // the server's reply reaches the transaction watcher's log through this error
    #[test]
    fn malformed_transaction_reply_stays_out_of_the_error() {
        let marker = "private-text-in-electrum-reply";
        let response = serde_json::json!({ "hex": "00", "confirmations": marker });

        let error = confirmed_transaction_from_response(response).unwrap_err();

        assert!(!error.to_string().contains(marker), "error text quotes the server reply");
        assert!(!format!("{error:?}").contains(marker), "error debug quotes the server reply");
        assert!(
            error.to_string().contains("failed to deserialize electrum response: data error"),
            "deserialize cause missing: {error}"
        );
    }

    #[tokio::test]
    #[ignore] // requires external network connection to blockstream electrum server
    async fn test_get_confirmed_transaction_fallback() {
        crate::test_support::ensure_tokio_runtime();

        // blockstream.info does not support verbose transactions
        let node = crate::node::Node {
            url: "ssl://electrum.blockstream.info:50002".to_string(),
            name: "blockstream".to_string(),
            api_type: crate::node::ApiType::Electrum,
            network: cove_types::network::Network::Bitcoin,
            tls: None,
        };

        let client = ElectrumClient::new_from_node(
            &node,
            ElectrumClient::default_options(),
            &cove_http::NetworkRoute::Direct,
        )
        .await
        .unwrap();

        // test with a known confirmed transaction
        let id = "79fd7b17741a33006bbbaeccc30f5f8eeb07745fd2e70e88ec3c392c264500a4";
        let txid = Arc::new(Txid::from_str(id).unwrap());
        let result = client.get_confirmed_transaction(txid.clone()).await;

        match result {
            Ok(Some(txn)) => assert_eq!(txn.compute_txid().to_string(), txid.to_string()),
            Ok(None) => panic!("Expected confirmed transaction but got None"),
            Err(e) => panic!("Fallback method failed: {e:?}"),
        }
    }
}
