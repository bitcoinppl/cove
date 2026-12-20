//! Parsed format types representing the final result of scanning/parsing data.
//!
//! [`MultiFormat`] is a discriminated union of all supported data formats that can be
//! parsed from QR codes, NFC messages, or raw strings/bytes. This represents the "what" -
//! what type of data was scanned.
//!
//! For the scanning state machine that handles multi-part QR codes (BBQR, animated URs),
//! see [`crate::qr_scanner`].

use crate::database::wallet_data::label::accounting::LabelBackup;
use std::sync::Arc;

use cove_nfc::message::NfcMessage;
use cove_types::psbt::Psbt;
use tracing::{debug, warn};

use crate::{
    hardware_export::HardwareExport,
    key_teleport::{
        KeyTeleportReceiverPacket, KeyTeleportSenderPacket, ParsedKeyTeleport,
        parse_key_teleport_string,
    },
    mnemonic::ParseMnemonic as _,
    signed_import::SignedImportError,
    transaction::ffi::BitcoinTransaction,
    wallet::{AddressWithNetwork, address::AddressError},
};

/// A string or data, could be a string or data (bytes)
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum StringOrData {
    String(String),
    Data(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
#[uniffi::export(Eq)]
pub enum MultiFormat {
    Address(Arc<AddressWithNetwork>),
    HardwareExport(Arc<HardwareExport>),
    Mnemonic(Arc<crate::mnemonic::Mnemonic>),
    Transaction(Arc<crate::transaction::ffi::BitcoinTransaction>),
    Bip329Labels(Arc<Bip329Labels>),
    /// TAPSIGNER has not been initialized yet
    TapSignerReady(Arc<cove_tap_card::TapSigner>),
    /// TAPSIGNER has not been initialized yet
    TapSignerUnused(Arc<cove_tap_card::TapSigner>),
    /// A signed but un-finalized PSBT
    SignedPsbt(Arc<Psbt>),
    KeyTeleportReceiver(Arc<KeyTeleportReceiverPacket>),
    KeyTeleportSender(Arc<KeyTeleportSenderPacket>),
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Error, thiserror::Error)]
#[uniffi::export(Display)]
pub enum MultiFormatError {
    #[error(transparent)]
    InvalidSeedQr(#[from] crate::seed_qr::SeedQrError),

    #[error("Address is not supported for any network")]
    UnsupportedNetworkAddress,

    #[error(
        "Not a valid format, we only support addresses, SeedQr, mnemonic, descriptors, XPUBs and PSBTs"
    )]
    UnrecognizedFormat,

    #[error("Invalid TapSigner {0}")]
    InvalidTapSigner(cove_tap_card::TapCardParseError),

    #[error("Taproot wallets are not supported yet")]
    TaprootNotSupported,

    #[error("PSBT has no signatures — sign it with your hardware wallet before importing")]
    PsbtNotSigned,

    #[error("KeyTeleport PSBT packets are not supported yet")]
    KeyTeleportPsbtNotSupported,
}

type Result<T, E = MultiFormatError> = std::result::Result<T, E>;

impl TryFrom<ParsedKeyTeleport> for MultiFormat {
    type Error = MultiFormatError;

    fn try_from(value: ParsedKeyTeleport) -> Result<Self> {
        match value {
            ParsedKeyTeleport::Receiver(packet) => Ok(Self::KeyTeleportReceiver(packet)),
            ParsedKeyTeleport::Sender(packet) => Ok(Self::KeyTeleportSender(packet)),
            ParsedKeyTeleport::UnsupportedPsbt => {
                Err(MultiFormatError::KeyTeleportPsbtNotSupported)
            }
        }
    }
}

impl MultiFormat {
    pub fn try_from_data(data: &[u8]) -> Result<Self> {
        debug!("MultiFormat::try_from_data");

        // try parsing a signed transaction
        if let Ok(txn) = BitcoinTransaction::try_from_data(data) {
            return Ok(Self::Transaction(Arc::new(txn)));
        }

        // try parsing a seed qr
        if let Ok(seed_qr) = crate::seed_qr::SeedQr::try_from_data(data) {
            let mnemonic = seed_qr.into_mnemonic();
            return Ok(Self::Mnemonic(Arc::new(mnemonic.into())));
        }

        if let Ok(string) = std::str::from_utf8(data) {
            return Self::try_from_string(string);
        }

        Err(MultiFormatError::UnrecognizedFormat)
    }

    pub fn try_from_nfc_message(nfc_message: NfcMessage) -> Result<Self> {
        debug!("MultiFormat::try_from_nfc_message");

        match nfc_message {
            NfcMessage::Data(data) => Self::try_from_data(&data),
            NfcMessage::String(string) => Self::try_from_string(&string),
            NfcMessage::Both(string, data) => {
                Self::try_from_data(&data).or_else(|_| Self::try_from_string(&string))
            }
        }
    }

    pub fn try_from_string(string: &str) -> Result<Self> {
        debug!("MultiFormat::try_from_string");
        let string = string.trim();

        // try to parse UR format (single-part URs only)
        if string.to_ascii_lowercase().starts_with("ur:") {
            return Self::try_from_ur_string(string);
        }

        match parse_key_teleport_string(string) {
            Ok(parsed) => return parsed.try_into(),
            Err(crate::key_teleport::KeyTeleportParseError::Unrecognized) => {}
        }

        // try to parse address
        match AddressWithNetwork::try_new(string) {
            Ok(address) => return Ok(Self::Address(address.into())),

            Err(AddressError::UnsupportedNetwork) => {
                return Err(MultiFormatError::UnsupportedNetworkAddress);
            }

            _ => {}
        }

        // try to parse hardware export (xpub, json, descriptors...)
        if let Ok(format) = pubport::Format::try_new_from_str(string) {
            let hardware_export = HardwareExport::new(format);
            return Ok(Self::HardwareExport(hardware_export.into()));
        }

        // try to parse seed qr
        if let Ok(seed_qr) = crate::seed_qr::SeedQr::try_from_str(string) {
            let mnemonic = seed_qr.into_mnemonic();
            return Ok(Self::Mnemonic(Arc::new(mnemonic.into())));
        }

        // try to parse a mnemonic
        if let Ok(mnemonic) = string.parse_mnemonic() {
            return Ok(Self::Mnemonic(Arc::new(mnemonic.into())));
        }

        // try to parse a transaction
        if let Ok(txn) = BitcoinTransaction::try_from_str(string) {
            return Ok(Self::Transaction(Arc::new(txn)));
        }

        // try and parse bip329 labels
        if let Ok(labels) = Bip329Labels::try_from_str(string) {
            return Ok(Self::Bip329Labels(Arc::new(labels)));
        }

        if string.contains("tapsigner.com/start") {
            let tap_card = cove_tap_card::TapCard::parse(string)
                .map_err(|e| MultiFormatError::InvalidTapSigner(e.into()))?;

            match tap_card {
                cove_tap_card::TapCard::TapSigner(card) => {
                    return Ok(Self::from(card));
                }

                cove_tap_card::TapCard::SatsCard(_) => {
                    return Err(MultiFormatError::UnrecognizedFormat);
                }
            }
        }

        // try to parse as PSBT (base64 or hex); if it fails for any reason other than NotSigned,
        // keep trying other formats — but NotSigned means it's definitely a PSBT so stop here
        let signed_import_error =
            match crate::signed_import::SignedTransactionOrPsbt::try_parse(string) {
                Ok(parsed) => {
                    if let Some(psbt) = parsed.psbt() {
                        return Ok(Self::SignedPsbt(psbt));
                    }
                    if let Some(txn) = parsed.transaction() {
                        return Ok(Self::Transaction(txn));
                    }

                    None
                }
                Err(SignedImportError::NotSigned) => {
                    return Err(MultiFormatError::PsbtNotSigned);
                }
                Err(error) => Some(error),
            };

        // signed import errors never quote the input, so the PSBT parse reason is safe to keep
        warn!(
            input_len = string.len(),
            signed_import_error = signed_import_error.as_ref().map(tracing::field::display),
            "could not parse string as MultiFormat"
        );
        Err(MultiFormatError::UnrecognizedFormat)
    }

    /// Parse a single UR string (non-animated, complete UR)
    fn try_from_ur_string(ur_string: &str) -> Result<Self> {
        let ur = cove_ur::Ur::parse(ur_string).map_err(|_| MultiFormatError::UnrecognizedFormat)?;
        let ur_type_str = ur.ur_type();
        let ur_type = crate::ur::UrType::from_str(ur_type_str);
        let message = ur.message_bytes().ok_or(MultiFormatError::UnrecognizedFormat)?;

        Self::try_from_ur_payload(&message, &ur_type)
    }

    /// Convert UR payload to appropriate MultiFormat variant
    pub(crate) fn try_from_ur_payload(data: &[u8], ur_type: &crate::ur::UrType) -> Result<Self> {
        use crate::ur::UrType;

        match ur_type {
            UrType::CryptoPsbt => {
                let crypto_psbt = cove_ur::CryptoPsbt::decode(data.to_vec())
                    .map_err(|error| unrecognized_ur(ur_type, "crypto-psbt decode", &error))?;

                let psbt = Psbt::from(crypto_psbt.psbt().clone());
                if !crate::signed_import::psbt_has_signatures(&psbt) {
                    return Err(MultiFormatError::PsbtNotSigned);
                }
                Ok(Self::SignedPsbt(Arc::new(psbt)))
            }

            UrType::CryptoSeed => {
                // decode crypto-seed CBOR structure
                let crypto_seed = cove_ur::CryptoSeed::decode(data.to_vec()).map_err(|_| {
                    unrecognized_ur(ur_type, "crypto-seed decode", &"details withheld")
                })?;
                let entropy = crypto_seed.entropy();
                let mnemonic = bip39::Mnemonic::from_entropy(&entropy)
                    .map_err(|_| unrecognized_ur(ur_type, "seed entropy", &"details withheld"))?;
                Ok(Self::Mnemonic(Arc::new(mnemonic.into())))
            }

            UrType::CryptoOutput => {
                // decode crypto-output CBOR structure
                let crypto_output = cove_ur::CryptoOutput::decode(data)
                    .map_err(|error| unrecognized_ur(ur_type, "crypto-output decode", &error))?;

                // get descriptor string using inferred network from UR metadata
                let network = crypto_output.hdkey().infer_network();
                let descriptor = crypto_output
                    .descriptor_string(network)
                    .map_err(|error| unrecognized_ur(ur_type, "descriptor string", &error))?;

                // parse as hardware export
                let format = pubport::Format::try_new_from_str(&descriptor).map_err(|_| {
                    unrecognized_ur(ur_type, "descriptor format", &"details withheld")
                })?;

                let hardware_export = HardwareExport::new(format);
                Ok(Self::HardwareExport(hardware_export.into()))
            }

            UrType::CryptoHdkey => {
                // decode crypto-hdkey CBOR structure
                let crypto_hdkey = cove_ur::CryptoHdkey::decode(data.to_vec())
                    .map_err(|error| unrecognized_ur(ur_type, "crypto-hdkey decode", &error))?;

                // convert to xpub string using inferred network from UR metadata
                let network = crypto_hdkey.infer_network();
                let xpub_str = crypto_hdkey
                    .to_xpub_string(network)
                    .map_err(|error| unrecognized_ur(ur_type, "xpub string", &error))?;

                // parse as hardware export
                let format = pubport::Format::try_new_from_str(&xpub_str)
                    .map_err(|_| unrecognized_ur(ur_type, "xpub format", &"details withheld"))?;

                let hardware_export = HardwareExport::new(format);
                Ok(Self::HardwareExport(hardware_export.into()))
            }

            UrType::CryptoAccount => {
                let account = cove_ur::CryptoAccount::from_cbor(data)
                    .map_err(|error| unrecognized_ur(ur_type, "crypto-account decode", &error))?;

                if account.is_taproot_only() {
                    warn!("CryptoAccount only has taproot descriptors");
                    return Err(MultiFormatError::TaprootNotSupported);
                }

                let preferred = account.get_preferred_descriptor().ok_or_else(|| {
                    unrecognized_ur(ur_type, "preferred descriptor", &"none found")
                })?;
                let network = preferred.hdkey.infer_network();

                // convert to Json format (works for single or multiple descriptors)
                let json = account.to_pubport_json(network).ok_or_else(|| {
                    unrecognized_ur(ur_type, "account descriptors", &"no supported descriptor")
                })?;
                let format = pubport::Format::Json(Box::new(json));
                let hardware_export = HardwareExport::new(format);
                Ok(Self::HardwareExport(hardware_export.into()))
            }

            UrType::Bytes => {
                // ur:bytes payload is CBOR-encoded byte string (per UR spec)
                let mut decoder = minicbor::Decoder::new(data);
                let inner_bytes = decoder
                    .bytes()
                    .map_err(|error| unrecognized_ur(ur_type, "bytes decode", &error))?;

                let json_str = std::str::from_utf8(inner_bytes)
                    .map_err(|error| unrecognized_ur(ur_type, "bytes utf-8", &error))?;

                // pubport handles Passport JSON format
                let format = pubport::Format::try_new_from_str(json_str)
                    .map_err(|_| unrecognized_ur(ur_type, "bytes format", &"details withheld"))?;
                let hardware_export = HardwareExport::new(format);
                Ok(Self::HardwareExport(hardware_export.into()))
            }

            UrType::Unknown(type_str) => {
                warn!("Unknown/unsupported UR type: {}", type_str);
                Err(MultiFormatError::UnrecognizedFormat)
            }
        }
    }
}

impl StringOrData {
    pub fn new(data: Vec<u8>) -> Self {
        if let Ok(str) = std::str::from_utf8(&data) {
            Self::String(str.to_string())
        } else {
            Self::Data(data)
        }
    }
}

impl TryFrom<StringOrData> for MultiFormat {
    type Error = MultiFormatError;

    fn try_from(string_or_data: StringOrData) -> Result<Self, Self::Error> {
        match string_or_data {
            StringOrData::String(string) => Self::try_from_string(&string),
            StringOrData::Data(data) => Self::try_from_data(&data),
        }
    }
}

#[uniffi::export]
fn multi_format_try_from_nfc_message(
    nfc_message: Arc<NfcMessage>,
) -> Result<MultiFormat, MultiFormatError> {
    let nfc_message = Arc::unwrap_or_clone(nfc_message);
    MultiFormat::try_from_nfc_message(nfc_message)
}

#[uniffi::export]
impl StringOrData {
    fn try_into_multi_format(&self) -> Result<MultiFormat, MultiFormatError> {
        match self {
            Self::String(string) => MultiFormat::try_from_string(string),
            Self::Data(data) => MultiFormat::try_from_data(data),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Object)]
pub struct Bip329Labels(pub(crate) LabelBackup);

impl Bip329Labels {
    pub(crate) fn try_from_str(string: &str) -> Result<Self, bip329::error::ParseError> {
        let parsed = LabelBackup::parse(string)?;

        Ok(Self(parsed))
    }
}

impl From<cove_tap_card::TapSigner> for MultiFormat {
    fn from(tap_signer: cove_tap_card::TapSigner) -> Self {
        Self::from(Arc::new(tap_signer))
    }
}

impl From<Arc<cove_tap_card::TapSigner>> for MultiFormat {
    fn from(tap_signer: Arc<cove_tap_card::TapSigner>) -> Self {
        if tap_signer.state == cove_tap_card::TapSignerState::Unused {
            Self::TapSignerUnused(tap_signer)
        } else {
            Self::TapSignerReady(tap_signer)
        }
    }
}

/// Log why a complete UR payload was not recognized and return the reader-facing error
///
/// Runs once per assembled UR, not per frame. `detail` must never carry payload bytes, key
/// material or the scanned text, so stages that could echo them pass a fixed note instead
fn unrecognized_ur(
    ur_type: &crate::ur::UrType,
    stage: &'static str,
    detail: &dyn std::fmt::Display,
) -> MultiFormatError {
    warn!("UR {ur_type:?} payload not recognized at {stage}: {detail}");
    MultiFormatError::UnrecognizedFormat
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundation_ur::UR;

    const ACCOUNT_XPUB: &str = "xpub6CiKnWv7PPyyeb4kCwK4fidKqVjPfD9TP6MiXnzBVGZYNanNdY3mMvywcrdDc6wK82jyBSd95vsk26QujnJWPrSaPfYeyW7NyX37HHGtfQM";
    const ACCOUNT_ZPUB: &str = "zpub6rFR7y4Q2AijBEqTUquhVz398htDFrtymD9xYYfG1m4wAcvPhXNfE3EfH1r1ADqtfSdVCToUG868RvUUkgDKf31mGDtKsAYz2oz2AGutZYs";

    // helper to create valid crypto-seed URs
    fn create_crypto_seed_ur(entropy: Vec<u8>) -> String {
        let crypto_seed = cove_ur::CryptoSeed::new(entropy);
        let cbor = crypto_seed.to_cbor().unwrap();
        let ur = UR::new("crypto-seed", &cbor);
        ur.to_string()
    }

    #[test]
    fn test_utf8_data_xpub_returns_hardware_export() {
        let result = MultiFormat::try_from_data(ACCOUNT_XPUB.as_bytes());

        assert!(matches!(result, Ok(MultiFormat::HardwareExport(_))), "{result:?}");
    }

    #[test]
    fn test_nfc_data_xpub_returns_hardware_export() {
        let result =
            MultiFormat::try_from_nfc_message(NfcMessage::Data(ACCOUNT_XPUB.as_bytes().to_vec()));

        assert!(matches!(result, Ok(MultiFormat::HardwareExport(_))), "{result:?}");
    }

    #[test]
    fn test_plain_zpub_returns_hardware_export() {
        let result = MultiFormat::try_from_string(ACCOUNT_ZPUB);

        assert!(matches!(result, Ok(MultiFormat::HardwareExport(_))), "{result:?}");
    }

    #[test]
    fn test_utf8_data_zpub_returns_hardware_export() {
        let result = MultiFormat::try_from_data(ACCOUNT_ZPUB.as_bytes());

        assert!(matches!(result, Ok(MultiFormat::HardwareExport(_))), "{result:?}");
    }

    #[test]
    fn slip132_public_keys_from_text_and_utf8_data_land_in_their_account_slot() {
        const YPUB: &str = "ypub6Ww3ibxVfGzLrAH1PNcjyAWenMTbbAosGNB6VvmSEgytSER9azLDWCxoJwW7Ke7icmizBMXrzBx9979FfaHxHcrArf3zbeJJJUZPf663zsP";
        const UPUB: &str = "upub5EFU65HtV5TeiSHmZZm7FUffBGy8UKeqp7vw43jYbvZPpoVsgU93oac7Wk3u6moKegAEWtGNF8DehrnHtv21XXEMYRUocHqguyjknFHYfgY";
        const VPUB: &str = "vpub5Y6cjg78GGuNLsaPhmYsiw4gYX3HoQiRBiSwDaBXKUafCt9bNwWQiitDk5VZ5BVxYnQdwoTyXSs2JHRPAgjAvtbBrf8ZhDYe2jWAqvZVnsc";

        // (key, expects a bip49 account, expects a bip84 account)
        for (key, wrapped, native) in [
            (YPUB, true, false),
            (UPUB, true, false),
            (ACCOUNT_ZPUB, false, true),
            (VPUB, false, true),
        ] {
            let padded = format!("  {key}\n");

            for result in [
                MultiFormat::try_from_string(key),
                MultiFormat::try_from_string(&padded),
                MultiFormat::try_from_data(key.as_bytes()),
            ] {
                let Ok(MultiFormat::HardwareExport(export)) = result else {
                    panic!("expected hardware export for {key}: {result:?}");
                };
                let pubport::Format::Json(json) = export.format() else {
                    panic!("expected JSON account export for {key}");
                };

                assert_eq!(json.bip49.is_some(), wrapped, "{key}");
                assert_eq!(json.bip84.is_some(), native, "{key}");
                assert!(json.bip44.is_none() && json.bip86.is_none(), "{key}");
            }
        }
    }

    #[test]
    fn test_non_utf8_data_returns_unrecognized_format() {
        let result = MultiFormat::try_from_data(&[0xff, 0xfe, 0xfd]);

        assert!(matches!(result, Err(MultiFormatError::UnrecognizedFormat)), "{result:?}");
    }

    #[test]
    fn test_nfc_data_zpub_returns_hardware_export() {
        let result =
            MultiFormat::try_from_nfc_message(NfcMessage::Data(ACCOUNT_ZPUB.as_bytes().to_vec()));

        assert!(matches!(result, Ok(MultiFormat::HardwareExport(_))), "{result:?}");
    }

    #[test]
    fn test_crypto_seed_ur_12_words() {
        // test 16-byte entropy (12-word mnemonic)
        let entropy = vec![
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];

        let ur_string = create_crypto_seed_ur(entropy.clone());
        let result = MultiFormat::try_from_ur_string(&ur_string).unwrap();

        match result {
            MultiFormat::Mnemonic(mnemonic) => {
                let expected = bip39::Mnemonic::from_entropy(&entropy).unwrap();
                assert_eq!(mnemonic.to_string(), expected.to_string());
            }
            _ => panic!("Expected Mnemonic variant"),
        }
    }

    #[test]
    fn test_crypto_seed_ur_24_words() {
        // test 32-byte entropy (24-word mnemonic)
        let entropy: Vec<u8> = (0..32).collect();

        let ur_string = create_crypto_seed_ur(entropy.clone());
        let result = MultiFormat::try_from_ur_string(&ur_string).unwrap();

        match result {
            MultiFormat::Mnemonic(mnemonic) => {
                let expected = bip39::Mnemonic::from_entropy(&entropy).unwrap();
                assert_eq!(mnemonic.to_string(), expected.to_string());
            }
            _ => panic!("Expected Mnemonic variant"),
        }
    }

    #[test]
    fn test_crypto_seed_ur_with_metadata() {
        // test that metadata (name, note, date) is handled gracefully
        let entropy = vec![0xaa; 16];
        let crypto_seed = cove_ur::CryptoSeed::with_metadata(
            entropy,
            Some("Test Wallet".to_string()),
            Some("Test note".to_string()),
            Some(1234567890),
        );

        let cbor = crypto_seed.to_cbor().unwrap();
        let ur = UR::new("crypto-seed", &cbor);
        let ur_string = ur.to_string();

        let result = MultiFormat::try_from_ur_string(&ur_string).unwrap();

        match result {
            MultiFormat::Mnemonic(_) => {} // success
            _ => panic!("Expected Mnemonic variant"),
        }
    }

    #[test]
    fn test_crypto_psbt_ur() {
        let crypto_psbt = cove_ur::CryptoPsbt::from_psbt_bytes(make_signed_psbt_bytes()).unwrap();
        let ur_string = crypto_psbt.to_ur().unwrap();
        let result = MultiFormat::try_from_ur_string(&ur_string).unwrap();
        assert!(matches!(result, MultiFormat::SignedPsbt(_)));
    }

    #[test]
    fn test_unsigned_psbt_ur_returns_not_signed() {
        let psbt_bytes = hex::decode(TEST_PSBT_HEX).unwrap();
        let crypto_psbt = cove_ur::CryptoPsbt::from_psbt_bytes(psbt_bytes).unwrap();
        let ur_string = crypto_psbt.to_ur().unwrap();
        let result = MultiFormat::try_from_ur_string(&ur_string);
        assert!(matches!(result, Err(MultiFormatError::PsbtNotSigned)), "{result:?}");
    }

    #[test]
    fn test_unsigned_psbt_hex_returns_not_signed_via_multi_format() {
        let result = MultiFormat::try_from_string(TEST_PSBT_HEX);
        assert!(matches!(result, Err(MultiFormatError::PsbtNotSigned)), "{result:?}");
    }

    #[test]
    fn test_unsigned_psbt_base64_returns_not_signed_via_multi_format() {
        use base64::{Engine as _, prelude::BASE64_STANDARD};
        let base64 = BASE64_STANDARD.encode(hex::decode(TEST_PSBT_HEX).unwrap());
        let result = MultiFormat::try_from_string(&base64);
        assert!(matches!(result, Err(MultiFormatError::PsbtNotSigned)), "{result:?}");
    }

    #[test]
    fn test_malformed_crypto_hdkey_ur() {
        // truncated/malformed crypto-hdkey UR should return error
        let ur_string =
            "ur:crypto-hdkey/oeadgdstaslplabghydrpfmkbggufgludprfgmaotpiecffltnlpqdenos";

        let result = MultiFormat::try_from_ur_string(ur_string);
        assert!(result.is_err());
        assert!(matches!(result, Err(MultiFormatError::UnrecognizedFormat)));
    }

    #[test]
    fn test_malformed_ur_string() {
        // invalid bytewords encoding
        let result = MultiFormat::try_from_ur_string("ur:crypto-seed/invalid");
        assert!(result.is_err());
    }

    #[test]
    fn test_uppercase_single_part_ur() {
        // uppercase UR from QR scanner (BCR-2020-005 allows case-insensitive scheme)
        let ur_string = "UR:CRYPTO-OUTPUT/TAADMWTAADDLOSAOWKAXHDCLAXNSRSIMBNDRBNFTDEJSAXADLSMTWNDSAOWPLBIHFLSBEMLGMWCTDWDSFTFLDACPREAAHDCXMOCXBYKEGWNBDYADGHEMPYCFHGEYRYCATDTIWTWTLBGTSGPEGYECBDDARFHTFNLFAHTAADEHOEADAEAOAEAMTAADDYOTADLNCSGHYKAEYKAEYKAOCYGHENTSDKAXAXAYCYBGKBNBVAASIHFWGAGDEOESCLCFPSPY";
        let result = MultiFormat::try_from_string(ur_string);
        assert!(result.is_ok(), "Should parse uppercase UR: {:?}", result);
        assert!(matches!(result.unwrap(), MultiFormat::HardwareExport(_)));
    }

    #[test]
    fn test_ur_bytes_passport_json() {
        // Passport-style JSON wallet export using the "abandon" seed
        // Master fingerprint: 73c5da0a
        // BIP84 zpub from "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about"
        let passport_json = r#"{
  "xfp": "73c5da0a",
  "bip84": {
    "deriv": "m/84'/0'/0'",
    "xpub": "zpub6rFR7y4Q2AijBEqTUquhVz398htDFrtymD9xYYfG1m4wAcvPhXNfE3EfH1r1ADqtfSdVCToUG868RvUUkgDKf31mGDtKsAYz2oz2AGutZYs",
    "first": "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu"
  }
}"#;

        // CBOR-encode the JSON (as Passport does per UR spec)
        let mut cbor = Vec::new();
        let mut encoder = minicbor::Encoder::new(&mut cbor);
        encoder.bytes(passport_json.as_bytes()).unwrap();

        // create ur:bytes string
        let ur = UR::new("bytes", &cbor);
        let ur_string = ur.to_string();

        // this should parse successfully as HardwareExport
        let result = MultiFormat::try_from_string(&ur_string);
        assert!(result.is_ok(), "Failed to parse ur:bytes Passport JSON: {:?}", result);
        assert!(matches!(result.unwrap(), MultiFormat::HardwareExport(_)));
    }

    #[test]
    fn test_crypto_hdkey_ur() {
        use std::str::FromStr;

        // use child xpub (depth > 0) - pubport rejects master xpubs
        let xpub_str = "xpub6CiKnWv7PPyyeb4kCwK4fidKqVjPfD9TP6MiXnzBVGZYNanNdY3mMvywcrdDc6wK82jyBSd95vsk26QujnJWPrSaPfYeyW7NyX37HHGtfQM";
        let xpub = bitcoin::bip32::Xpub::from_str(xpub_str).unwrap();

        let crypto_hdkey = cove_ur::CryptoHdkey::from_xpub(&xpub);
        let cbor = crypto_hdkey.to_cbor().unwrap();

        let ur = UR::new("crypto-hdkey", &cbor);
        let ur_string = ur.to_string();

        let result = MultiFormat::try_from_string(&ur_string);
        assert!(result.is_ok(), "Failed to parse crypto-hdkey UR: {:?}", result);
        assert!(matches!(result.unwrap(), MultiFormat::HardwareExport(_)));
    }

    #[test]
    fn test_crypto_account_ur() {
        // BCR spec test vector (untagged) - contains P2PKH, P2SH-P2WPKH, P2WPKH, P2TR, and multisig keys
        // master fingerprint: 37b5eed4
        const BCR_SPEC_CBOR_UNTAGGED_HEX: &str = "a2011a37b5eed40287d90134d90193d9012fa403582103eb3e2863911826374de86c231a4b76f0b89dfa174afb78d7f478199884d9dd320458206456a5df2db0f6d9af72b2a1af4b25f45200ed6fcc29c3440b311d4796b70b5b06d90130a20186182cf500f500f5021a37b5eed4081a99f9cdf7d90134d90190d90194d9012fa403582102c7e4823730f6ee2cf864e2c352060a88e60b51a84e89e4c8c75ec22590ad6b690458209d2f86043276f9251a4a4f577166a5abeb16b6ec61e226b5b8fa11038bfda42d06d90130a201861831f500f500f5021a37b5eed4081aa80f7cdbd90134d90194d9012fa403582103fd433450b6924b4f7efdd5d1ed017d364be95ab2b592dc8bddb3b00c1c24f63f04582072ede7334d5acf91c6fda622c205199c595a31f9218ed30792d301d5ee9e3a8806d90130a201861854f500f500f5021a37b5eed4081a0d5de1d7d90134d90190d9019ad9012fa4035821035ccd58b63a2cdc23d0812710603592e7457573211880cb59b1ef012e168e059a04582088d3299b448f87215d96b0c226235afc027f9e7dc700284f3e912a34daeb1a2306d90130a20182182df5021a37b5eed4081a37b5eed4d90134d90190d90191d9019ad9012fa4035821032c78ebfcabdac6d735a0820ef8732f2821b4fb84cd5d6b26526938f90c0507110458207953efe16a73e5d3f9f2d4c6e49bd88e22093bbd85be5a7e862a4b98a16e0ab606d90130a201881830f500f500f501f5021a37b5eed4081a59b69b2ad90134d90191d9019ad9012fa40358210260563ee80c26844621b06b74070baf0e23fb76ce439d0237e87502ebbd3ca3460458202fa0e41c9dc43dc4518659bfcef935ba8101b57dbc0812805dd983bc1d34b81306d90130a201881830f500f500f502f5021a37b5eed4081a59b69b2ad90134d90199d9012fa403582102bbb97cf9efa176b738efd6ee1d4d0fa391a973394fbc16e4c5e78e536cd14d2d0458204b4693e1f794206ed1355b838da24949a92b63d02e58910bf3bd3d9c242281e606d90130a201861856f500f500f5021a37b5eed4081acec7070c";

        // add tag 311 (0xd90137) prefix to make it tagged CBOR
        let mut tagged_cbor = hex::decode("d90137").unwrap(); // tag 311
        tagged_cbor.extend(hex::decode(BCR_SPEC_CBOR_UNTAGGED_HEX).unwrap());

        let ur = UR::new("crypto-account", &tagged_cbor);
        let ur_string = ur.to_string();

        let result = MultiFormat::try_from_string(&ur_string);
        assert!(result.is_ok(), "Failed to parse crypto-account UR: {:?}", result);
        assert!(matches!(result.unwrap(), MultiFormat::HardwareExport(_)));
    }

    // unsigned PSBT, used for BBQr/UR transport tests that bypass the signature check
    const TEST_PSBT_HEX: &str = "70736274ff01009a020000000258e87a21b56daf0c23be8e7070456c336f7cbaa5c8757924f545887bb2abdd750000000000ffffffff838d0427d0ec650a68aa46bb0b098aea4422c071b2ca78352a077959d07cea1d0100000000ffffffff0270aaf00800000000160014d85c2b71d0060b09c9886aeb815e50991dda124d00e1f5050000000016001400aea9a2e5f0f876a588df5546e8742d1d87008f000000000000000000";

    fn make_signed_psbt_bytes() -> Vec<u8> {
        let mut psbt = Psbt::try_new(hex::decode(TEST_PSBT_HEX).unwrap()).unwrap();
        for input in &mut psbt.0.inputs {
            let mut witness = bitcoin::Witness::new();
            witness.push([0x01u8]);
            input.final_script_witness = Some(witness);
        }
        psbt.0.serialize()
    }

    #[test]
    fn test_multi_format_hex_psbt() {
        let result = MultiFormat::try_from_string(&hex::encode(make_signed_psbt_bytes()));
        assert!(result.is_ok(), "{result:?}");
        assert!(matches!(result.unwrap(), MultiFormat::SignedPsbt(_)));
    }

    #[test]
    fn test_multi_format_base64_psbt() {
        use base64::{Engine as _, prelude::BASE64_STANDARD};

        let result =
            MultiFormat::try_from_string(&BASE64_STANDARD.encode(make_signed_psbt_bytes()));
        assert!(result.is_ok(), "{result:?}");
        assert!(matches!(result.unwrap(), MultiFormat::SignedPsbt(_)));
    }

    #[test]
    fn test_multi_format_psbt_with_whitespace() {
        let result = MultiFormat::try_from_string(&format!(
            "  {}  \n",
            hex::encode(make_signed_psbt_bytes())
        ));
        assert!(result.is_ok(), "{result:?}");
        assert!(matches!(result.unwrap(), MultiFormat::SignedPsbt(_)));
    }

    /// Test that all three PSBT parsing paths produce identical PSBT bytes:
    /// 1. Base64/hex text path (via MultiFormat::try_from_string)
    /// 2. BBQR path (via QrScanner)
    /// 3. UR path (via QrScanner)
    #[test]
    fn test_all_psbt_paths_produce_identical_bytes() {
        use crate::multi_format::StringOrData;
        use crate::qr_scanner::{QrScannerFFI, ScanResult};
        use base64::{Engine as _, prelude::BASE64_STANDARD};
        use bbqr::{
            encode::Encoding,
            file_type::FileType,
            qr::Version,
            split::{Split, SplitOptions},
        };

        // path 1 goes through signed_import which validates signatures
        let original_bytes = make_signed_psbt_bytes();

        // PATH 1: Base64 text parsing
        let base64_input = BASE64_STANDARD.encode(&original_bytes);
        let path1_result = MultiFormat::try_from_string(&base64_input).expect("base64 path failed");
        let path1_bytes = match path1_result {
            MultiFormat::SignedPsbt(psbt) => psbt.0.serialize(),
            _ => panic!("Expected SignedPsbt from base64 path"),
        };

        // PATH 2: BBQR parsing
        let bbqr_split = Split::try_from_data(
            &original_bytes,
            FileType::Psbt,
            SplitOptions {
                encoding: Encoding::Zlib,
                min_split_number: 1,
                max_split_number: 1,
                min_version: Version::V01,
                max_version: Version::V40,
            },
        )
        .expect("BBQR encoding failed");

        let scanner = QrScannerFFI::new();
        let path2_result = scanner
            .scan(StringOrData::String(bbqr_split.parts[0].clone()))
            .expect("BBQR scan failed");
        let path2_bytes = match path2_result {
            ScanResult::Complete { data: MultiFormat::SignedPsbt(psbt), .. } => psbt.0.serialize(),
            _ => panic!("Expected Complete with SignedPsbt from BBQR path"),
        };

        // PATH 3: UR parsing
        let crypto_psbt = cove_ur::CryptoPsbt::from_psbt_bytes(original_bytes.clone()).unwrap();
        let ur_string = crypto_psbt.to_ur().unwrap();

        let scanner = QrScannerFFI::new();
        let path3_result = scanner.scan(StringOrData::String(ur_string)).expect("UR scan failed");
        let path3_bytes = match path3_result {
            ScanResult::Complete { data: MultiFormat::SignedPsbt(psbt), .. } => psbt.0.serialize(),
            _ => panic!("Expected Complete with SignedPsbt from UR path"),
        };

        // Verify all paths produce identical bytes
        assert_eq!(
            path1_bytes, path2_bytes,
            "Base64 path and BBQR path produce different PSBT bytes"
        );
        assert_eq!(
            path1_bytes, path3_bytes,
            "Base64 path and UR path produce different PSBT bytes"
        );
        assert_eq!(original_bytes, path1_bytes, "Parsed PSBT differs from original bytes");
    }

    /// Feeds a tag image to the reader in the `NfcConst` chunks `ios/Cove/NFCReader.swift` reads
    /// from an ISO 15693 tag, parsing the first chunk and then once the bytes read reach the
    /// message's length, and builds an `NfcMessage` from the record. The resume check is covered
    /// in `cove-nfc`'s `iso15693_tag_image` tests
    fn read_iso15693_tag(image: &[u8]) -> NfcMessage {
        let chunk_bytes = usize::from(cove_nfc::ffi::NfcConst::new().total_bytes_per_chunk());
        let reader = cove_nfc::ffi::FfiNfcReader::new();
        let mut read_bytes = Vec::new();
        let mut full_message_length = None;

        for chunk in image.chunks(chunk_bytes) {
            read_bytes.extend_from_slice(chunk);

            if full_message_length.is_some_and(|length| read_bytes.len() < length) {
                continue;
            }

            match reader.parse(std::mem::take(&mut read_bytes)).unwrap() {
                cove_nfc::ParseResult::Incomplete(parsing) => {
                    full_message_length =
                        Some(usize::from(parsing.message_info.full_message_length));
                    read_bytes = parsing.left_over_bytes;
                }

                // a single record whose payload reads as text, as the export's json record does
                cove_nfc::ParseResult::Complete(_, records) => {
                    assert_eq!(records.len(), 1);
                    let string = reader.string_from_record(records[0].clone());
                    return NfcMessage::try_new(string, None).unwrap();
                }
            }
        }

        panic!("tag ended before the message was complete");
    }

    #[test]
    fn iso15693_tag_with_coldcard_json_export_imports_its_wallet() {
        let fixture = include_str!("../crates/cove-nfc/test/data/export_bytes.txt");
        let mut image: Vec<u8> =
            fixture.split(',').map(|byte| byte.trim().parse().unwrap()).collect();

        // the tag's memory runs on past the message
        image.resize(8 * 1024, 0);

        let message = read_iso15693_tag(&image);
        let multi_format = MultiFormat::try_from_nfc_message(message).unwrap();

        let MultiFormat::HardwareExport(export) = multi_format else {
            panic!("expected a hardware export, got {multi_format:?}");
        };

        let pubport::Format::Json(json) = export.format() else {
            panic!("expected a json export, got {:?}", export.format());
        };

        // the native segwit account an import prefers, with the export's own first address
        let bip84 = json.bip84.as_ref().expect("export has a bip84 account");
        let first_address = bip84
            .external
            .at_derivation_index(0)
            .unwrap()
            .address(bitcoin::Network::Bitcoin)
            .unwrap();

        assert_eq!(bip84.fingerprint().map(|f| f.to_string()).as_deref(), Some("817e7be0"));
        assert_eq!(bip84.xpub().unwrap().to_string(), ACCOUNT_XPUB);
        assert_eq!(first_address.to_string(), "bc1q0g0vn4yqyk0zjwxw0zv5pltyyczty004zc9g7r");
    }

    #[test]
    fn malformed_psbt_import_keeps_the_payload_out_of_errors_and_logs() {
        use crate::test_support::{log_capture::LogCapture, malformed_psbt::MalformedPsbt};
        use base64::{Engine as _, prelude::BASE64_STANDARD};

        for fixture in MalformedPsbt::all() {
            fixture.assert_parser_echoes_payload();

            let mut cbor = Vec::new();
            minicbor::Encoder::new(&mut cbor).bytes(&fixture.bytes).unwrap();
            let ur = UR::new("crypto-psbt", &cbor).to_string();
            let base64 = BASE64_STANDARD.encode(&fixture.bytes);

            let capture = LogCapture::start();
            let errors = [
                MultiFormat::try_from_string(&base64).unwrap_err(),
                MultiFormat::try_from_string(&ur).unwrap_err(),
                MultiFormat::try_from_data(&fixture.bytes).unwrap_err(),
            ];
            let logs = capture.text();

            // both the text probe and the UR decoder logged their failure
            assert!(logs.contains("could not parse string as MultiFormat"), "{logs}");
            assert!(logs.contains("payload not recognized at crypto-psbt decode"), "{logs}");
            fixture.assert_absent_from("captured logs", &logs);

            for error in errors {
                fixture.assert_absent_from("error text", &error.to_string());
            }
        }
    }
}
