//! JSON API that lets another process drive a fake node
//!
//! UI tests run the app in a simulator or emulator, so they set up the chain
//! and check what the app broadcast over HTTP instead of calling [`FakeChain`]
//! directly. Every response is JSON; errors are `{"error": "…"}` with a 400 or
//! 404 status

use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
    str::FromStr as _,
    sync::Arc,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use bip39::Mnemonic;
use bitcoin::{
    Address, Amount, Network, OutPoint, ScriptBuf, Txid,
    bip32::{self, ChildNumber, DerivationPath, Xpriv, Xpub},
    hex::HexToArrayError,
    secp256k1::Secp256k1,
};
use parking_lot::Mutex;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{
    io::BufReader,
    net::{TcpListener, TcpStream},
    sync::watch,
};

use tokio_rustls::{
    TlsAcceptor,
    rustls::{ServerConfig, crypto::ring, pki_types::PrivatePkcs8KeyDer},
};

use crate::{
    Server, Shared,
    chain::FakeChain,
    electrum,
    http::{Request, Response, read_request, write_response},
};

/// How many empty blocks follow genesis after a reset, so the wallet's first
/// scan sees a chain with history rather than a lone genesis block
pub const RESET_BLOCKS: u32 = 10;

/// The control API server, which stops when dropped
pub struct ControlServer(Server);

impl ControlServer {
    pub(crate) fn start(
        address: SocketAddr,
        shared: Arc<Shared>,
        esplora_url: String,
        electrum_url: String,
        tls_port: Option<u16>,
    ) -> io::Result<Self> {
        let state = Arc::new(ControlState {
            esplora: esplora_url,
            electrum: electrum_url,
            tls: tls_port
                .filter(|_| address.ip().is_loopback())
                .map(|port| Mutex::new(TlsFixture { port, server: None })),
        });

        let server = Server::start(address, shared, move |listener, shared, shutdown| {
            serve(listener, shared, shutdown, state)
        })?;

        Ok(Self(server))
    }

    /// The control API base URL, such as `http://127.0.0.1:39000`
    pub fn url(&self) -> String {
        format!("http://{}", self.0.address)
    }
}

struct ControlState {
    esplora: String,
    electrum: String,
    tls: Option<Mutex<TlsFixture>>,
}

impl ControlState {
    fn tls(&self) -> Result<parking_lot::MutexGuard<'_, TlsFixture>, ApiError> {
        self.tls
            .as_ref()
            .map(Mutex::lock)
            .ok_or_else(|| ApiError::not_found("TLS fixture disabled"))
    }
}

/// Only the runner chooses the port. The control client can replace the leaf,
/// never the address, key material or trust policy
struct TlsFixture {
    port: u16,
    server: Option<TlsServer>,
}

struct TlsServer {
    _listener: Server,
    paused: watch::Sender<bool>,
}

impl TlsFixture {
    fn rotate(&mut self, shared: Arc<Shared>) -> io::Result<Value> {
        let identity = rcgen::generate_simple_self_signed(vec![Ipv4Addr::LOCALHOST.to_string()])
            .map_err(io::Error::other)?;
        let leaf = identity.cert.der().clone();
        let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
        let config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_safe_default_protocol_versions()
            .and_then(|builder| {
                builder.with_no_client_auth().with_single_cert(vec![leaf.clone()], key.into())
            })
            .map_err(io::Error::other)?;
        let acceptor = TlsAcceptor::from(Arc::new(config));

        // close established connections too, so a cached session can't hide a rotation
        self.server = None;
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        let (paused, gate) = watch::channel(false);
        let server = Server::start(address, shared, move |listener, shared, stop| {
            electrum::serve(listener, shared, stop, Some((acceptor, gate)))
        })?;

        self.port = server.address.port();
        self.server = Some(TlsServer { _listener: server, paused });
        Ok(json!({ "port": self.port, "certificate": STANDARD.encode(leaf) }))
    }
}

#[derive(Debug)]
struct ApiError {
    status: u16,
    message: String,
}

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self { status: 400, message: message.into() }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self { status: 404, message: message.into() }
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(error: serde_json::Error) -> Self {
        Self::bad_request(format!("invalid request body: {error}"))
    }
}

impl From<bitcoin::address::ParseError> for ApiError {
    fn from(error: bitcoin::address::ParseError) -> Self {
        Self::bad_request(format!("invalid address: {error}"))
    }
}

impl From<bip39::Error> for ApiError {
    fn from(error: bip39::Error) -> Self {
        Self::bad_request(format!("invalid mnemonic: {error}"))
    }
}

impl From<bip32::Error> for ApiError {
    fn from(error: bip32::Error) -> Self {
        Self::bad_request(format!("invalid derivation: {error}"))
    }
}

impl From<HexToArrayError> for ApiError {
    fn from(error: HexToArrayError) -> Self {
        Self::bad_request(format!("invalid txid: {error}"))
    }
}

const fn confirm_by_default() -> bool {
    true
}

const fn one_block() -> u32 {
    1
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResetRequest {
    /// Starts the new chain on this network instead of the one the node started on
    network: Option<Network>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FundRequest {
    fee_sats: Option<u64>,
    address: String,
    sats: Vec<u64>,
    #[serde(default = "confirm_by_default")]
    confirm: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FundWalletRequest {
    fee_sats: Option<u64>,
    ancestor_fee_sats: Option<u64>,
    mnemonic: String,
    #[serde(default)]
    address_type: AddressType,
    account_path: Option<String>,
    outputs: Vec<WalletOutput>,
    #[serde(default = "confirm_by_default")]
    confirm: bool,
}

/// The single-key address types a wallet import discovers, each with the BIP
/// that sets its account path
#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AddressType {
    /// BIP84 P2WPKH
    #[default]
    NativeSegwit,
    /// BIP49 P2SH-P2WPKH
    WrappedSegwit,
    /// BIP44 P2PKH
    Legacy,
}

impl AddressType {
    const fn purpose(self) -> u32 {
        match self {
            Self::NativeSegwit => 84,
            Self::WrappedSegwit => 49,
            Self::Legacy => 44,
        }
    }

    fn address(self, key: &Xpub, network: Network) -> Address {
        let public_key = key.to_pub();

        match self {
            Self::NativeSegwit => Address::p2wpkh(&public_key, network),
            Self::WrappedSegwit => Address::p2shwpkh(&public_key, network),
            Self::Legacy => Address::p2pkh(public_key, network),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WalletOutput {
    index: u32,
    sats: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MineRequest {
    only: Option<Txid>,
    #[serde(default)]
    min_sat_vb: u64,
    #[serde(default = "one_block")]
    blocks: u32,
}

/// Accepts connections until `shutdown` flips, then drops the listener
async fn serve(
    listener: TcpListener,
    shared: Arc<Shared>,
    mut shutdown: watch::Receiver<bool>,
    state: Arc<ControlState>,
) {
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { continue };
                tokio::spawn(serve_connection(stream, shared.clone(), state.clone()));
            }

            _ = shutdown.wait_for(|stop| *stop) => return,
        }
    }
}

async fn serve_connection(stream: TcpStream, shared: Arc<Shared>, state: Arc<ControlState>) {
    let mut reader = BufReader::new(stream);

    while let Some(request) = read_request(&mut reader).await {
        let response = match route(&shared, &state, &request) {
            Ok(value) => Response::json(&value),
            Err(ApiError { status, message }) => {
                Response::json_with_status(status, &json!({ "error": message }))
            }
        };

        if write_response(reader.get_mut(), &response).await.is_err() {
            return;
        }
    }
}

fn route(shared: &Arc<Shared>, state: &ControlState, request: &Request) -> Result<Value, ApiError> {
    let chain = &shared.chain;
    let segments = request.path.trim_matches('/').split('/').collect::<Vec<_>>();

    match (request.method.as_str(), segments.as_slice()) {
        ("GET", ["health"]) => Ok(json!({
            "ok": true,
            "esplora": state.esplora,
            "electrum": state.electrum,
            "network": chain.network().to_string(),
            "tip": chain.tip_height(),
        })),

        ("POST", ["reset"]) => {
            let request: ResetRequest = body(&request.body)?;
            if let Some(tls) = &state.tls {
                tls.lock().server = None;
            }

            shared.reset(request.network);

            Ok(json!({ "ok": true, "tip": chain.tip_height() }))
        }

        ("POST", ["electrum-tls"]) => state
            .tls()?
            .rotate(shared.clone())
            .map_err(|error| ApiError::bad_request(format!("starting TLS Electrum: {error}"))),

        ("POST", ["electrum-tls", action @ ("hold" | "resume")]) => {
            let fixture = state.tls()?;
            let server = fixture
                .server
                .as_ref()
                .ok_or_else(|| ApiError::bad_request("TLS fixture not started"))?;
            server.paused.send_replace(*action == "hold");
            Ok(json!({ "ok": true }))
        }

        ("POST", ["fund"]) => fund(chain, body(&request.body)?),
        ("POST", ["fund-wallet"]) => fund_wallet(chain, body(&request.body)?),
        ("POST", ["mine"]) => mine(chain, body(&request.body)?),
        ("GET", ["broadcasts"]) => Ok(broadcasts(chain)),
        ("GET", ["outspend", txid, vout]) => outspend(chain, txid, vout),

        (method, _) => Err(ApiError::not_found(format!("no route for {method} {}", request.path))),
    }
}

/// Parses a JSON body, treating an empty one as `{}` so optional fields take
/// their defaults
fn body<T: DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    let body = if body.trim_ascii().is_empty() { b"{}".as_slice() } else { body };

    Ok(serde_json::from_slice(body)?)
}

fn fund(chain: &FakeChain, request: FundRequest) -> Result<Value, ApiError> {
    let address = Address::from_str(&request.address)?.require_network(chain.network())?;
    let outputs = request.sats.into_iter().map(|sats| (address.clone(), sats)).collect();

    pay_outputs(chain, outputs, request.confirm, request.fee_sats, None)
}

/// Funds receive addresses of a mnemonic, so a test can fund the wallet it
/// imports without hardcoding its addresses
fn fund_wallet(chain: &FakeChain, request: FundWalletRequest) -> Result<Value, ApiError> {
    let network = chain.network();
    let address_type = request.address_type;
    let mnemonic = Mnemonic::parse(&request.mnemonic)?;
    let account = match request.account_path {
        Some(path) => DerivationPath::from_str(&path)?,
        None => default_account_path(address_type, network),
    };

    let secp = Secp256k1::new();
    let master = Xpriv::new_master(network, &mnemonic.to_seed(""))?;
    let receive = master.derive_priv(&secp, &account.child(ChildNumber::Normal { index: 0 }))?;

    let outputs = request
        .outputs
        .into_iter()
        .map(|output| {
            let key = receive.derive_priv(&secp, &[ChildNumber::from_normal_idx(output.index)?])?;
            let address = address_type.address(&Xpub::from_priv(&secp, &key), network);

            Ok((address, output.sats))
        })
        .collect::<Result<Vec<_>, ApiError>>()?;

    pay_outputs(chain, outputs, request.confirm, request.fee_sats, request.ancestor_fee_sats)
}

/// The first account of `address_type`'s BIP on `network`
fn default_account_path(address_type: AddressType, network: Network) -> DerivationPath {
    let coin_type = if network == Network::Bitcoin { 0 } else { 1 };

    DerivationPath::from(vec![
        ChildNumber::Hardened { index: address_type.purpose() },
        ChildNumber::Hardened { index: coin_type },
        ChildNumber::Hardened { index: 0 },
    ])
}

/// Pays each output from its own funding transaction, so each is its own UTXO,
/// and confirms them all in one block when `confirm` is set
fn pay_outputs(
    chain: &FakeChain,
    outputs: Vec<(Address, u64)>,
    confirm: bool,
    fee_sats: Option<u64>,
    ancestor_fee_sats: Option<u64>,
) -> Result<Value, ApiError> {
    if ancestor_fee_sats.is_some() && (confirm || fee_sats.is_none()) {
        return Err(ApiError::bad_request("an ancestor needs a pending payment with a fee"));
    }

    if outputs.is_empty() {
        return Err(ApiError::bad_request("at least one output is required"));
    }

    if outputs.iter().any(|(_, sats)| *sats == 0) {
        return Err(ApiError::bad_request("every output needs a positive amount"));
    }

    if outputs.iter().any(|(_, sats)| {
        sats.checked_add(fee_sats.unwrap_or_default())
            .and_then(|sum| sum.checked_add(ancestor_fee_sats.unwrap_or_default()))
            .is_none_or(|sum| sum > Amount::MAX_MONEY.to_sat())
    }) {
        return Err(ApiError::bad_request("amount plus fee exceeds the money supply"));
    }

    let paid = outputs
        .into_iter()
        .map(|(address, sats)| {
            let script = address.script_pubkey();
            let amount = Amount::from_sat(sats);
            let txid = match (fee_sats, ancestor_fee_sats) {
                (Some(fee), Some(ancestor_fee)) => {
                    let funding = chain.pay_with_fee(
                        &ScriptBuf::from_bytes(vec![0x51]),
                        amount + Amount::from_sat(fee),
                        Amount::from_sat(ancestor_fee),
                    );
                    chain.pay_from(funding, &script, amount)
                }

                (Some(fee), None) => chain.pay_with_fee(&script, amount, Amount::from_sat(fee)),
                (None, _) => chain.pay(&script, amount),
            };

            (txid, address, sats)
        })
        .collect::<Vec<_>>();

    if confirm {
        let txids = paid.iter().map(|(txid, _, _)| *txid).collect::<Vec<_>>();
        chain.confirm_together(&txids);
    }

    let outputs = paid
        .iter()
        .map(|(txid, address, sats)| {
            json!({ "txid": txid, "vout": 0, "sats": sats, "address": address.to_string() })
        })
        .collect::<Vec<_>>();

    Ok(json!({ "outputs": outputs }))
}

fn mine(chain: &FakeChain, request: MineRequest) -> Result<Value, ApiError> {
    if let Some(id) = request.only {
        if request.blocks != 1
            || request.min_sat_vb != 0
            || chain.location(id) != Some(crate::TxLocation::Mempool)
            || chain.has_unconfirmed_parent(id)
        {
            return Err(ApiError::bad_request(
                "only requires one independently mineable transaction",
            ));
        }

        return Ok(json!({ "tip": chain.confirm(id) }));
    }

    if request.blocks == 0 {
        return Err(ApiError::bad_request("blocks must be at least 1"));
    }

    Ok(json!({ "tip": chain.mine_at_rate(request.blocks, request.min_sat_vb) }))
}

fn broadcasts(chain: &FakeChain) -> Value {
    let network = chain.network();
    let txs = chain.broadcasts().into_iter().map(|tx| {
        let inputs = tx.input.iter().map(|input| input.previous_output.to_string());
        let outputs = tx.output.iter().map(|output| {
            let address = Address::from_script(&output.script_pubkey, network)
                .ok()
                .map(|address| address.to_string());

            json!({ "address": address, "sats": output.value.to_sat() })
        });

        json!({
            "txid": tx.compute_txid(),
            "inputs": inputs.collect::<Vec<_>>(),
            "outputs": outputs.collect::<Vec<_>>(),
        })
    });

    Value::Array(txs.collect())
}

fn outspend(chain: &FakeChain, txid: &str, vout: &str) -> Result<Value, ApiError> {
    let txid = Txid::from_str(txid)?;
    let vout = vout.parse().map_err(|_| ApiError::bad_request(format!("invalid vout {vout}")))?;
    let outpoint = OutPoint { txid, vout };

    // an unknown output is almost always a typo in the test, so say so instead of "unspent"
    if chain.prevout(&outpoint).is_none() {
        return Err(ApiError::not_found(format!("unknown output {outpoint}")));
    }

    let spending_txid = chain.spender_of(&outpoint);

    Ok(json!({ "spent": spending_txid.is_some(), "spending_txid": spending_txid }))
}
