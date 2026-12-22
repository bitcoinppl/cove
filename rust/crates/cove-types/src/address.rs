use cove_util::ResultExt as _;
use std::hash::Hash;
use std::str::FromStr as _;
use std::{hash::Hasher, sync::Arc};

use bdk_wallet::{
    AddressInfo as BdkAddressInfo,
    chain::{ConfirmationBlockTime, bitcoin::Address as BdkAddress, tx_graph::CanonicalTx},
};
use bitcoin::NetworkKind;
use bitcoin::bip32::DerivationPath;
use bitcoin::{
    Transaction,
    address::{NetworkChecked, NetworkUnchecked},
    params::Params,
};
use serde::Deserialize;
use strum::IntoEnumIterator as _;

use crate::{Network, amount::Amount, transaction::TransactionDirection};

#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    Hash,
    derive_more::Display,
    derive_more::From,
    derive_more::Deref,
    derive_more::AsRef,
    derive_more::Into,
    uniffi::Object,
    serde::Serialize,
)]
#[uniffi::export(Eq, Hash)]
pub struct Address(BdkAddress);

#[derive(
    Debug,
    PartialEq,
    Eq,
    derive_more::Display,
    derive_more::From,
    derive_more::Into,
    derive_more::Deref,
    uniffi::Object,
)]
pub struct AddressInfo(BdkAddressInfo);

#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Object)]
pub struct AddressInfoWithDerivation {
    pub info: AddressInfo,
    pub derivation_path: Option<String>,
}

/// A payment request's BIP 77 v2 Payjoin endpoint
#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Record)]
pub struct PayJoinParams {
    pub endpoint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Object)]
#[uniffi::export(Eq, Hash)]
pub struct AddressWithNetwork {
    pub address: Address,
    pub network: Network,
    pub amount: Option<Amount>,
    pub payjoin: Option<PayJoinParams>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedBitcoinUri {
    address: String,
    amount: Option<Amount>,
    payjoin: Option<PayJoinParams>,
}

type Error = AddressError;
type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, PartialEq, Eq, thiserror::Error, uniffi::Error)]
#[uniffi::export(Display)]
pub enum AddressError {
    #[error("no outputs")]
    NoOutputs,

    #[error("unable to create address from script: {0}")]
    ScriptError(String),

    #[error("not a valid address for any network")]
    InvalidAddress,

    #[error("valid address, but for an unsupported network")]
    UnsupportedNetwork,

    #[error("address for wrong network, current network is {current}")]
    WrongNetwork { current: Network, valid_for: Network },

    #[error("empty address")]
    EmptyAddress,
}

impl Clone for AddressInfo {
    fn clone(&self) -> Self {
        Self(BdkAddressInfo {
            address: self.0.address.clone(),
            index: self.0.index,
            keychain: self.0.keychain,
        })
    }
}

impl Hash for AddressInfo {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.address.hash(state);
        self.0.index.hash(state);
        self.0.keychain.hash(state);
    }
}

impl Address {
    #[must_use]
    pub const fn new(address: BdkAddress) -> Self {
        Self(address)
    }

    /// Creates an Address from a transaction by extracting the relevant output address
    ///
    /// # Errors
    /// Returns `AddressError::NoOutputs` if no suitable outputs are found
    /// Returns `AddressError::ScriptError` if the script cannot be converted to an address
    pub fn try_new(
        tx: &CanonicalTx<Arc<Transaction>, ConfirmationBlockTime>,
        wallet: &bdk_wallet::Wallet,
    ) -> Result<Self, Error> {
        let txid = tx.tx_node.txid;
        let network = wallet.network();
        let direction: TransactionDirection = wallet.sent_and_received(&tx.tx_node.tx).into();
        let tx_details = wallet.get_tx(txid).ok_or(AddressError::NoOutputs)?.tx_node.tx;

        let output = match direction {
            TransactionDirection::Incoming => tx_details
                .output
                .iter()
                .find(|output| wallet.is_mine(output.script_pubkey.clone()))
                .ok_or(AddressError::NoOutputs)?,

            TransactionDirection::Outgoing => {
                // find the first output that can be converted to a valid address
                // skipping OP_RETURN and other non-standard scripts
                tx_details
                    .output
                    .iter()
                    .find(|output| {
                        BdkAddress::from_script(&output.script_pubkey, Params::from(network))
                            .is_ok()
                    })
                    .ok_or(AddressError::NoOutputs)?
            }
        };

        let script = output.script_pubkey.clone().into_boxed_script();

        let address = BdkAddress::from_script(&script, Params::from(network))
            .map_err_str(Error::ScriptError)?;

        Ok(Self::new(address))
    }

    #[must_use]
    pub fn into_unchecked(self) -> BdkAddress<NetworkUnchecked> {
        self.0.into_unchecked()
    }
}

impl AddressWithNetwork {
    /// Parses a Bitcoin address string (optionally with URI scheme and amount)
    ///
    /// # Errors
    /// Returns `AddressError::InvalidAddress` if the address is invalid
    /// Returns `AddressError::EmptyAddress` if the address is empty
    /// Returns `AddressError::UnsupportedNetwork` if the network is not supported
    pub fn try_new(str: &str) -> Result<Self, Error> {
        let parsed = parse_bitcoin_uri(str)?;

        let address: BdkAddress<NetworkUnchecked> =
            parsed.address.parse().map_err(|_| Error::InvalidAddress)?;

        for network in Network::iter() {
            if let Ok(checked) = address.clone().require_network(network.into()) {
                return Ok(Self {
                    address: checked.into(),
                    network,
                    amount: parsed.amount,
                    payjoin: parsed.payjoin,
                });
            }
        }

        Err(Error::UnsupportedNetwork)
    }

    #[must_use]
    pub fn is_valid_for_network(&self, network: Network) -> bool {
        let current_network_type = NetworkKind::from(self.network);
        let network_type = NetworkKind::from(network);
        current_network_type == network_type
    }
}

fn parse_bitcoin_uri(input: &str) -> Result<ParsedBitcoinUri, Error> {
    let input = input.trim();
    if input.is_empty() {
        return Err(Error::EmptyAddress);
    }

    // Normalize: strip "bitcoin://" to "bitcoin:" and prepend scheme if missing
    let normalized = match input.split_once(':') {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("bitcoin") => {
            let rest = rest.strip_prefix("//").unwrap_or(rest);
            format!("bitcoin:{rest}")
        }
        _ => format!("bitcoin:{input}"),
    };

    // Try full payjoin URI parsing first
    if let Ok(uri) = payjoin::Uri::try_from(normalized.as_str()) {
        let amount = uri.amount().and_then(payable_amount);

        // skip network check; try_new() validates later
        let checked = uri.assume_checked();
        let address = checked.address().to_string();

        // only a BIP 77 v2 endpoint becomes a payjoin request; a BIP 78 v1 endpoint, which
        // Cove's sender can't speak, leaves an ordinary payment to the URI's address
        let payjoin = checked.check_pj_supported().ok().and_then(|pj_uri| {
            let extras = pj_uri.extras();
            match extras.pj_param() {
                payjoin::PjParam::V2(_) => Some(PayJoinParams { endpoint: extras.endpoint() }),
                _ => None,
            }
        });

        return Ok(ParsedBitcoinUri { address, amount, payjoin });
    }

    // Fallback: strip pj and pjos, re-parse as a regular bitcoin URI.
    // Both params are stripped because pjos without pj= causes the v2 crate to reject the URI
    // entirely; stripping both lets the address/amount still be extracted for a normal payment.
    let stripped = strip_payjoin_params(&normalized);
    let uri = payjoin::Uri::try_from(stripped.as_str()).map_err(|_| Error::InvalidAddress)?;
    let amount = uri.amount().and_then(payable_amount);
    let checked = uri.assume_checked();
    let address = checked.address().to_string();

    Ok(ParsedBitcoinUri { address, amount, payjoin: None })
}

/// Keeps a requested amount only if that much bitcoin can exist
///
/// A larger one can overflow once a fee is added, so the request is left with only its address
fn payable_amount(requested: bitcoin::Amount) -> Option<Amount> {
    (requested <= bitcoin::Amount::MAX_MONEY).then(|| Amount::from(requested))
}

/// Strips `pj` and `pjos` from a `bitcoin:` URI string.
///
/// `pjos` is BIP78-specific but the v2-only payjoin crate rejects any URI containing it
/// without a corresponding `pj=` endpoint. Both are stripped together so a legacy BIP78
/// payment request still yields a usable address/amount as a regular payment.
fn strip_payjoin_params(uri: &str) -> String {
    let (base, query) = match uri.split_once('?') {
        Some((b, q)) => (b, q),
        None => return uri.to_string(),
    };

    let filtered: Vec<&str> = query
        .split('&')
        .filter(|param| {
            let key = param.split_once('=').map_or(*param, |(k, _)| k);
            key != "pj" && key != "pjos"
        })
        .collect();

    if filtered.is_empty() { base.to_string() } else { format!("{base}?{}", filtered.join("&")) }
}

#[uniffi::export]
impl AddressWithNetwork {
    /// Creates a new `AddressWithNetwork` from a string
    ///
    /// # Errors
    /// Returns `AddressError` if the address is invalid or for an unsupported network
    #[uniffi::constructor(name = "new")]
    #[allow(clippy::needless_pass_by_value)] // uniffi requires owned String
    pub fn new(address: String) -> Result<Self, Error> {
        Self::try_new(&address)
    }

    fn address(&self) -> Address {
        self.address.clone()
    }

    const fn network(&self) -> Network {
        self.network
    }

    fn amount(&self) -> Option<Arc<Amount>> {
        self.amount.map(Arc::new)
    }

    fn payjoin(&self) -> Option<PayJoinParams> {
        self.payjoin.clone()
    }

    #[uniffi::method(name = "isValidForNetwork")]
    #[must_use]
    pub fn ffi_is_valid_for_network(&self, network: Network) -> bool {
        self.is_valid_for_network(network)
    }
}

#[uniffi::export]
impl Address {
    /// Creates an Address from a string and validates it for the given network
    ///
    /// # Errors
    /// Returns `AddressError::InvalidAddress` if the address cannot be parsed
    /// Returns `AddressError::WrongNetwork` if the address is valid but for a different network
    /// Returns `AddressError::UnsupportedNetwork` if the address is not valid for any supported network
    ///
    /// # Panics
    /// Will not panic - the expect is guarded by a preceding validity check
    #[uniffi::constructor]
    pub fn from_string(address: &str, network: Network) -> Result<Self> {
        let address = address.trim();
        let bdk_address = BdkAddress::from_str(address).map_err(|_| Error::InvalidAddress)?;

        let bitcoin_network: bitcoin::Network = network.into();
        if bdk_address.is_valid_for_network(bitcoin_network) {
            return Ok(Self(bdk_address.require_network(bitcoin_network).expect("just checked")));
        }

        for net in Network::iter() {
            if bdk_address.is_valid_for_network(net.into()) {
                return Err(Error::WrongNetwork { current: network, valid_for: net });
            }
        }

        Err(Error::UnsupportedNetwork)
    }

    /// Creates a preview address for testing/development
    ///
    /// # Panics
    /// Will not panic - uses a known valid hardcoded address
    #[uniffi::constructor(name = "preview_new")]
    #[must_use]
    pub fn preview_new() -> Self {
        let address = BdkAddress::from_str("bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq").unwrap();

        let address: BdkAddress<NetworkChecked> =
            address.require_network(Network::Bitcoin.into()).unwrap();

        Self::new(address)
    }

    #[uniffi::method]
    #[must_use]
    pub fn spaced_out(&self) -> String {
        address_string_spaced_out(self.to_string())
    }

    #[uniffi::method]
    fn unformatted(&self) -> String {
        self.to_string()
    }
}

#[uniffi::export]
impl AddressInfo {
    fn address_unformatted(&self) -> String {
        self.address.to_string()
    }

    fn address(&self) -> Address {
        self.address.clone().into()
    }

    fn index(&self) -> u32 {
        self.index
    }
}

#[uniffi::export]
impl AddressInfoWithDerivation {
    fn address_unformatted(&self) -> String {
        self.info.address.to_string()
    }

    fn address_spaced_out(&self) -> String {
        address_string_spaced_out(self.info.address.to_string())
    }

    fn address(&self) -> Address {
        self.info.address.clone().into()
    }

    fn index(&self) -> u32 {
        self.info.index
    }

    fn derivation_path(&self) -> Option<String> {
        self.derivation_path.clone()
    }
}

impl AddressInfoWithDerivation {
    #[must_use]
    pub fn new(info: AddressInfo, derivation_path_prefix: Option<DerivationPath>) -> Self {
        let derivation_path = derivation_path_prefix.map(|p| format!("{p}/0/{}", info.index));
        Self { info, derivation_path }
    }
}

/// Characters per display group, matching Coldcard so users can compare addresses
/// group by group against the hardware wallet screen
const ADDRESS_GROUP_SIZE: usize = 4;

/// Groups an address into space-separated 4 character chunks, the single display format
/// shared by every screen
///
/// Existing whitespace is ignored so already grouped input is regrouped identically
#[uniffi::export]
#[allow(clippy::needless_pass_by_value)] // uniffi requires owned String
fn address_string_spaced_out(address: String) -> String {
    let groups = address.len() / ADDRESS_GROUP_SIZE;
    let mut final_address = String::with_capacity(address.len() + groups);
    let chars = address.chars().filter(|char| !char.is_whitespace());

    for (i, char) in chars.enumerate() {
        if i > 0 && i % ADDRESS_GROUP_SIZE == 0 {
            final_address.push(' ');
        }

        final_address.push(char);
    }

    final_address
}

#[uniffi::export]
#[allow(clippy::needless_pass_by_value)] // uniffi requires owned String
fn address_is_valid(address: String, network: Network) -> Result<(), Error> {
    address_is_valid_for_network(address, network)
}

#[uniffi::export]
#[allow(clippy::needless_pass_by_value)] // uniffi requires owned String
fn address_is_valid_for_network(address: String, network: Network) -> Result<(), Error> {
    Address::from_string(&address, network)?;
    Ok(())
}

impl<'de> Deserialize<'de> for Address {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        let bdk_address =
            BdkAddress::from_str(&s).map_err(serde::de::Error::custom)?.assume_checked();

        Ok(Self(bdk_address))
    }
}

mod ffi {
    use rand::seq::IndexedRandom;

    pub fn random_address() -> &'static str {
        const ADDRESSES: [&str; 10] = [
            "tb1q2z9f42gfafthstgn34es2eamr2afv474sdsld8",
            "tb1p6vhsxjsszp63gedr8ywq8qx00wnkqx3pmuxatffh8za62v5uy0xqk92z4y",
            "tb1q6exja52re3dykawlwqfca4kv0tg0y7crpnttvt",
            "tb1psq467xgaqwda3nexzshg8llzhyrw5k5053k3jzv769rlyldtp73q2wcqzk",
            "tb1pc5ul0lzjl6nwxewmrmay5ppcmn3w2dzxw349t0unnjnemq53tv9qg0xgfy",
            "tb1pqcffycem084xfr5kql5ypqeqr9uknzls08xat7f8p9ag3f8tmk7sz66vl2",
            "tb1pvam2nqaw9hsw0nzahuhdak4l8v0h5dwsaca6264ns7ppk8unrk9qvjrtxn",
            "tb1qum986qkqf363jhaau2nlavyehdqg487p8m2ydu",
            "tb1qmt3vg7e4krvy77sevcdtlaxh9qasen0dhrx63s",
            "tb1qhajp86w02393277e9wp4u2puqfs6gl6mpthyez",
        ];
        let mut rng = rand::rng();
        ADDRESSES.choose(&mut rng).unwrap()
    }
}

#[uniffi::export]
impl Address {
    /// Creates a random address from a set of predefined test addresses
    ///
    /// # Panics
    /// Will not panic - uses known valid hardcoded addresses
    #[uniffi::constructor]
    #[must_use]
    pub fn random() -> Self {
        Self::new(BdkAddress::from_str(ffi::random_address()).unwrap().assume_checked())
    }

    #[uniffi::method(name = "hashToUint")]
    fn ffi_hash(&self) -> u64 {
        let mut hasher = std::hash::DefaultHasher::new();
        self.hash(&mut hasher);
        hasher.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // valid BIP77 v2 pj= endpoint, from the payjoin crate's own session test vectors
    const TEST_PJ_ENDPOINT: &str = "HTTPS://PAYJO.IN/TXJCGKTKXLUUZ%23EX1C4UC6ES-OH1QYPM5JXYNS754Y4R45QWE336QFX6ZR8DQGVQCULVZTV20TFVEYDMFQC-RK1Q0DJS3VVDXWQQTLQ8022QGXSX7ML9PHZ6EDSF6AKEWQG758JPS2EV";

    #[test]
    fn test_parse_bitcoin_uri_no_amount() {
        let a = "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm";
        let parsed = parse_bitcoin_uri(a).unwrap();
        assert_eq!(parsed.address, "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm");
        assert_eq!(parsed.amount, None);
    }

    #[test]
    fn test_parse_bitcoin_uri_with_amount() {
        let a = "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?amount=0.001";
        let parsed = parse_bitcoin_uri(a).unwrap();
        assert_eq!(parsed.address, "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm");
        assert_eq!(parsed.amount, Some(Amount::from_btc(0.001).unwrap()));
    }

    #[test]
    fn test_parse_bitcoin_uri_with_amount_and_spaces() {
        // trailing whitespace is trimmed before parsing
        let a = "  bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?amount=0.001  ";
        let parsed = parse_bitcoin_uri(a).unwrap();
        assert_eq!(parsed.address, "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm");
        assert_eq!(parsed.amount, Some(Amount::from_btc(0.001).unwrap()));
    }

    #[test]
    fn test_parse_bitcoin_uri_with_amount_and_other_query_params() {
        let a = "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?amount=0.002&foo=bar";
        let parsed = parse_bitcoin_uri(a).unwrap();
        assert_eq!(parsed.address, "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm");
        assert_eq!(parsed.amount, Some(Amount::from_btc(0.002).unwrap()));
    }

    #[test]
    fn test_parse_bitcoin_uri_with_scheme_and_unused_params() {
        let a = "bitcoin://bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?label=Donation&foo=bar";
        let parsed = parse_bitcoin_uri(a).unwrap();
        assert_eq!(parsed.address, "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm");
        assert_eq!(parsed.amount, None);
    }

    #[test]
    fn test_address_string_spaced_out() {
        let address = "bc1pkdj04w4lxsv570j5nsd249lqe4w4j608r2nq9997ruh0wv96cnksy5jeny";
        let expected =
            "bc1p kdj0 4w4l xsv5 70j5 nsd2 49lq e4w4 j608 r2nq 9997 ruh0 wv96 cnks y5je ny";
        assert_eq!(address_string_spaced_out(address.to_string()), expected);
        assert_eq!(address_string_spaced_out(expected.to_string()), expected);
        assert_eq!(
            address_string_spaced_out(" bc1pk dj04w\n4lxsv ".to_string()),
            "bc1p kdj0 4w4l xsv"
        );
    }

    #[test]
    fn test_address_with_network() {
        let assert = |address_with_network: AddressWithNetwork, amount: Option<Amount>| {
            assert_eq!(
                address_with_network.address.to_string(),
                "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm"
            );
            assert_eq!(address_with_network.network, Network::Bitcoin);
            assert_eq!(address_with_network.amount, amount);
        };

        let address_with_network =
            AddressWithNetwork::try_new("bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm");

        assert!(address_with_network.is_ok());
        assert(address_with_network.unwrap(), None);

        let address_with_network =
            AddressWithNetwork::try_new("bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?amount=0.001");

        assert!(address_with_network.is_ok());
        assert(address_with_network.unwrap(), Some(Amount::from_btc(0.001).unwrap()));

        let address_with_network = AddressWithNetwork::try_new(
            "bitcoin:bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?amount=0.001",
        );

        assert!(address_with_network.is_ok());
        assert(address_with_network.unwrap(), Some(Amount::from_btc(0.001).unwrap()));

        let address_with_network = AddressWithNetwork::try_new(
            "bitcoin:bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?amount=0.002&foo=bar",
        );

        assert!(address_with_network.is_ok());
        assert(address_with_network.unwrap(), Some(Amount::from_btc(0.002).unwrap()));
    }

    #[test]
    fn test_address_with_network_label_query_only() {
        let address_with_network = AddressWithNetwork::try_new(
            "bitcoin:bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?label=Donation%20For%20Cove",
        );

        assert!(address_with_network.is_ok());
        let address_with_network = address_with_network.unwrap();
        assert_eq!(
            address_with_network.address.to_string(),
            "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm"
        );
        assert_eq!(address_with_network.network, Network::Bitcoin);
        assert_eq!(address_with_network.amount, None);

        let address_with_network = AddressWithNetwork::try_new(
            "bitcoin://bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?label=Donation",
        )
        .unwrap();

        assert_eq!(
            address_with_network.address.to_string(),
            "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm"
        );
        assert_eq!(address_with_network.network, Network::Bitcoin);
        assert_eq!(address_with_network.amount, None);
    }

    #[test]
    fn test_works_with_bitcoin_scheme() {
        let address_with_network = AddressWithNetwork::try_new(
            "bitcoin:bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?amount=0.002&foo=bar",
        );

        assert!(address_with_network.is_ok());
        let address_with_network = address_with_network.unwrap();

        assert_eq!(
            address_with_network.address.to_string(),
            "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm"
        );
        assert_eq!(address_with_network.network, Network::Bitcoin);
        assert_eq!(address_with_network.amount, Some(Amount::from_btc(0.002).unwrap()));

        assert_eq!(
            AddressWithNetwork::try_new(
                "bitcoin:bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?amount=0.002&foo=bar",
            ),
            AddressWithNetwork::try_new(
                "bitcoin://bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?amount=0.002&foo=bar",
            )
        )
    }

    #[test]
    fn test_parse_bitcoin_uri_with_pj() {
        let a = format!(
            "bitcoin:bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?amount=0.001&pj={TEST_PJ_ENDPOINT}"
        );
        let parsed = parse_bitcoin_uri(&a).unwrap();
        assert_eq!(parsed.address, "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm");
        assert_eq!(parsed.amount, Some(Amount::from_btc(0.001).unwrap()));
        let pj = parsed.payjoin.as_ref().unwrap();
        assert!(pj.endpoint.to_lowercase().contains("payjo.in"));
    }

    #[test]
    fn test_parse_bitcoin_uri_with_invalid_pj_url() {
        // malformed pj is ignored per BIP 78 backward compatibility;
        // address and amount are still extracted
        let a = "bitcoin:bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?pj=not-a-url";
        let parsed = parse_bitcoin_uri(a).unwrap();
        assert_eq!(parsed.address, "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm");
        assert_eq!(parsed.amount, None);
        assert_eq!(parsed.payjoin, None);
    }

    #[test]
    fn a_request_keeps_only_an_amount_that_can_exist() {
        let address = "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm";
        let max = Amount::MAX_MONEY;
        for (requested, kept) in
            [("21000000", Some(max)), ("21000000.00000001", None), ("184467440737.09551615", None)]
        {
            for extra in ["", "&pjos=0"] {
                let uri = format!("bitcoin:{address}?amount={requested}{extra}");
                let parsed = parse_bitcoin_uri(&uri).unwrap();
                assert_eq!(parsed.address, address);
                assert_eq!(parsed.amount, kept, "{uri}");
            }
        }
    }

    #[test]
    fn test_parse_bitcoin_uri_no_pj() {
        let a = "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?amount=0.001";
        let parsed = parse_bitcoin_uri(a).unwrap();
        assert_eq!(parsed.payjoin, None);
    }

    #[test]
    fn test_parse_bitcoin_uri_pjos_without_pj() {
        // pjos without a pj= causes the v2 crate to reject the URI;
        // both are stripped so address and amount are still extracted
        let a = "bitcoin:bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?amount=0.001&pjos=0";
        let parsed = parse_bitcoin_uri(a).unwrap();
        assert_eq!(parsed.address, "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm");
        assert_eq!(parsed.amount, Some(Amount::from_btc(0.001).unwrap()));
        assert_eq!(parsed.payjoin, None);
    }

    #[test]
    fn test_address_with_network_carries_pj() {
        let a = format!(
            "bitcoin:bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?amount=0.001&pj={TEST_PJ_ENDPOINT}"
        );
        let address_with_network = AddressWithNetwork::try_new(&a).unwrap();

        let pj = address_with_network.payjoin.as_ref().unwrap();
        assert!(pj.endpoint.to_lowercase().contains("payjo.in"));
        assert_eq!(address_with_network.amount, Some(Amount::from_btc(0.001).unwrap()));
    }

    #[test]
    fn test_parse_bitcoin_uri_malformed_pj_falls_back() {
        // BIP 78 backward compatibility: a malformed pj= URL should not prevent
        // parsing the address and amount; payjoin is simply ignored.
        let a = "bitcoin:bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm?amount=0.005&pj=http://not-https.example.com/payjoin";
        let parsed = parse_bitcoin_uri(a).unwrap();
        assert_eq!(parsed.address, "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm");
        assert_eq!(parsed.amount, Some(Amount::from_btc(0.005).unwrap()));
        assert_eq!(parsed.payjoin, None);
    }
}
