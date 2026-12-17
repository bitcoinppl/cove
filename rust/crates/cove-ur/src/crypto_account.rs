//! crypto-account: Account descriptor with multiple output descriptors
//! `BCR-2020-015`: <https://github.com/BlockchainCommons/Research/blob/master/papers/bcr-2020-015-account.md>

use minicbor::{Decoder, data::Tag};
use pubport::descriptor::ScriptType;
use tracing::warn;

use crate::{
    crypto_hdkey::CryptoHdkey,
    crypto_output::CryptoOutput,
    error::{Result, ToUrError, UrError},
    registry::{
        CRYPTO_ACCOUNT, CRYPTO_HDKEY, CRYPTO_OUTPUT, PAY_TO_PUBKEY_HASH, SCRIPT_HASH, TAPROOT,
        WITNESS_PUBKEY_HASH, account_keys, cbor_type, hdkey_keys, lengths,
    },
};

/// crypto-account: Account with multiple output descriptors for different script types
/// `BCR-2020-015`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CryptoAccount {
    /// Master key fingerprint (4 bytes)
    pub master_fingerprint: [u8; 4],
    /// Output descriptors for different script types
    pub output_descriptors: Vec<OutputDescriptor>,
}

/// An output descriptor containing a script type and HD key
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputDescriptor {
    /// Script type (P2PKH, P2WPKH, P2SH-P2WPKH, P2TR)
    pub script_type: ScriptType,
    /// The HD key for this descriptor
    pub hdkey: CryptoHdkey,
}

impl CryptoAccount {
    /// Decode from CBOR bytes (with or without tag 311)
    ///
    /// Some hardware wallets (like Jade Plus) send crypto-account without the outer tag,
    /// while others include it. This method handles both cases.
    ///
    /// # Errors
    ///
    /// Returns an error if the CBOR data is invalid, has an unexpected tag, or is missing
    /// required fields like `master_fingerprint`
    pub fn from_cbor(cbor: &[u8]) -> Result<Self> {
        let first_byte =
            *cbor.first().ok_or_else(|| UrError::CborDecodeError("Empty CBOR data".to_string()))?;

        // if first byte indicates a map, this is untagged format
        if cbor_type::is_map(first_byte) {
            return Self::from_cbor_untagged(cbor);
        }

        let mut decoder = Decoder::new(cbor);

        // read and verify tag 311
        let tag = decoder.tag().map_err_cbor_decode()?;

        if tag != Tag::new(CRYPTO_ACCOUNT) {
            warn!("CryptoAccount: expected tag {}, got {}", CRYPTO_ACCOUNT, tag.as_u64());
            return Err(UrError::InvalidTag { expected: CRYPTO_ACCOUNT, actual: tag.as_u64() });
        }

        Self::decode_inner(&mut decoder, cbor)
    }

    /// Decode from CBOR bytes without the outer tag (for when tag is already consumed)
    ///
    /// # Errors
    ///
    /// Returns an error if the CBOR data is invalid or missing required fields
    pub fn from_cbor_untagged(cbor: &[u8]) -> Result<Self> {
        let mut decoder = Decoder::new(cbor);
        Self::decode_inner(&mut decoder, cbor)
    }

    fn decode_inner(decoder: &mut Decoder, cbor: &[u8]) -> Result<Self> {
        // read map
        let map_len = decoder
            .map()
            .map_err_cbor_decode()?
            .ok_or_else(|| UrError::CborDecodeError("Expected definite-length map".to_string()))?;

        let mut master_fingerprint = None;
        let mut output_descriptors = Vec::new();

        for _ in 0..map_len {
            let key = decoder.u32().map_err_cbor_decode()?;

            match key {
                account_keys::MASTER_FINGERPRINT => {
                    // master fingerprint as uint32
                    let fp = decoder.u32().map_err_cbor_decode()?;
                    master_fingerprint = Some(fp.to_be_bytes());
                }
                account_keys::OUTPUT_DESCRIPTORS => {
                    // array of output descriptors
                    let arr_len = decoder.array().map_err_cbor_decode()?.ok_or_else(|| {
                        UrError::CborDecodeError("Expected definite-length array".to_string())
                    })?;

                    for _ in 0..arr_len {
                        // each descriptor is wrapped in script type tags then hdkey tag
                        let pos = decoder.position();
                        if let Some(descriptor) = decode_output_descriptor(&cbor[pos..])? {
                            output_descriptors.push(descriptor);
                        }
                        // skip over the descriptor structure
                        decoder.skip().map_err_cbor_decode()?;
                    }
                }
                _ => {
                    // skip unknown fields
                    decoder.skip().map_err_cbor_decode()?;
                }
            }
        }

        let master_fingerprint = master_fingerprint
            .ok_or_else(|| UrError::MissingField("master_fingerprint".to_string()))?;

        Ok(Self { master_fingerprint, output_descriptors })
    }

    /// Get the preferred output descriptor (`BIP84` `P2WPKH` > `BIP49` `P2SH-P2WPKH` > `BIP44` `P2PKH`)
    /// Returns `None` if only `P2TR` is available
    #[must_use]
    pub fn get_preferred_descriptor(&self) -> Option<&OutputDescriptor> {
        self.output_descriptors
            .iter()
            .find(|d| d.script_type == ScriptType::P2wpkh)
            .or_else(|| {
                self.output_descriptors.iter().find(|d| d.script_type == ScriptType::P2shP2wpkh)
            })
            .or_else(|| self.output_descriptors.iter().find(|d| d.script_type == ScriptType::P2pkh))
    }

    /// Check if this account only has `P2TR` (taproot) descriptors
    #[must_use]
    pub fn is_taproot_only(&self) -> bool {
        !self.output_descriptors.is_empty()
            && self.output_descriptors.iter().all(|d| d.script_type == ScriptType::P2tr)
    }

    /// Convert to pubport `Json` format for multi-account discovery
    /// Returns `None` if no supported descriptors are found
    #[must_use]
    pub fn to_pubport_json(&self, network: bitcoin::Network) -> Option<pubport::formats::Json> {
        use pubport::{Format, descriptor::Descriptors, formats::Json};

        let mut bip44: Option<Descriptors> = None;
        let mut bip49: Option<Descriptors> = None;
        let mut bip84: Option<Descriptors> = None;
        let mut bip86: Option<Descriptors> = None;
        let mut skipped = Vec::new();

        for output_desc in &self.output_descriptors {
            // use CryptoOutput to generate descriptor string
            let crypto_output = CryptoOutput { descriptor: output_desc.clone() };
            let Ok(desc_string) = crypto_output.descriptor_string(network) else {
                skipped.push((&output_desc.script_type, "descriptor string"));
                continue;
            };

            // parse with pubport to get Descriptors
            let Ok(Format::Descriptor(descriptors) | Format::KeyExpression(descriptors)) =
                Format::try_new_from_str(&desc_string)
            else {
                skipped.push((&output_desc.script_type, "descriptor parse"));
                continue;
            };

            match output_desc.script_type {
                ScriptType::P2pkh => bip44 = Some(descriptors),
                ScriptType::P2shP2wpkh => bip49 = Some(descriptors),
                ScriptType::P2wpkh => bip84 = Some(descriptors),
                ScriptType::P2tr => bip86 = Some(descriptors),
            }
        }

        // one summary per account, the descriptor strings themselves are never logged
        if !skipped.is_empty() {
            tracing::warn!(
                "crypto-account skipped {} of {} descriptors: {skipped:?}",
                skipped.len(),
                self.output_descriptors.len()
            );
        }

        // require at least one supported descriptor (non-taproot)
        if bip44.is_none() && bip49.is_none() && bip84.is_none() {
            return None;
        }

        Some(Json { bip44, bip49, bip84, bip86 })
    }
}

/// Decode an output descriptor from CBOR
/// Returns `None` for unsupported script types, `Some` for supported ones
///
/// `BCR-2020-015` structure: `tag(308) tag(script_type) tag(303) {hdkey_map}`
/// Where:
/// - 308 = crypto-output wrapper
/// - `script_type` = 403 (`P2PKH`), 404 (`P2WPKH`), 400 (`P2SH`), 409 (`P2TR`)
/// - 303 = crypto-hdkey
///
/// # Errors
///
/// Returns an error if the CBOR structure is invalid or the hdkey cannot be decoded
pub(crate) fn decode_output_descriptor(cbor: &[u8]) -> Result<Option<OutputDescriptor>> {
    let mut decoder = Decoder::new(cbor);

    // read the first tag - might be crypto-output (308) wrapper or direct script type
    let first_tag = decoder.tag().map_err_cbor_decode()?;

    // if it's crypto-output wrapper (308), read the next tag for script type
    let script_type_tag = if first_tag.as_u64() == CRYPTO_OUTPUT {
        decoder.tag().map_err_cbor_decode()?
    } else {
        first_tag
    };

    let script_type = match script_type_tag.as_u64() {
        PAY_TO_PUBKEY_HASH => {
            // P2PKH (BIP44)
            ScriptType::P2pkh
        }
        WITNESS_PUBKEY_HASH => {
            // P2WPKH (BIP84)
            ScriptType::P2wpkh
        }
        TAPROOT => {
            // P2TR (BIP86) - supported but Cove doesn't use it yet
            ScriptType::P2tr
        }
        SCRIPT_HASH => {
            // P2SH wrapper - check for nested P2WPKH
            let nested_tag = decoder.tag().map_err_cbor_decode()?;

            if nested_tag.as_u64() == WITNESS_PUBKEY_HASH {
                // P2SH-P2WPKH (BIP49)
                ScriptType::P2shP2wpkh
            } else {
                // some other P2SH type - skip
                return Ok(None);
            }
        }
        _ => {
            // unknown script type - skip
            return Ok(None);
        }
    };

    // now read the hdkey tag
    let hdkey_tag = decoder.tag().map_err_cbor_decode()?;

    if hdkey_tag.as_u64() != CRYPTO_HDKEY {
        return Err(UrError::InvalidTag { expected: CRYPTO_HDKEY, actual: hdkey_tag.as_u64() });
    }

    // decode the hdkey (without tag since we already consumed it)
    let pos = decoder.position();
    let hdkey = decode_hdkey_untagged(&cbor[pos..])?;

    Ok(Some(OutputDescriptor { script_type, hdkey }))
}

/// Decode a `CryptoHdkey` without the outer tag
fn decode_hdkey_untagged(cbor: &[u8]) -> Result<CryptoHdkey> {
    let mut decoder = Decoder::new(cbor);

    // read map
    let map_len = decoder
        .map()
        .map_err_cbor_decode()?
        .ok_or_else(|| UrError::CborDecodeError("Expected definite-length map".to_string()))?;

    let mut is_master = None;
    let mut is_private = None;
    let mut key_data = None;
    let mut chain_code = None;
    let mut use_info = None;
    let mut origin = None;
    let mut children = None;
    let mut parent_fingerprint = None;
    let mut name = None;
    let mut source = None;

    for _ in 0..map_len {
        let key = decoder.u32().map_err_cbor_decode()?;

        match key {
            hdkey_keys::IS_MASTER => {
                is_master = Some(decoder.bool().map_err_cbor_decode()?);
            }
            hdkey_keys::IS_PRIVATE => {
                is_private = Some(decoder.bool().map_err_cbor_decode()?);
            }
            hdkey_keys::KEY_DATA => {
                key_data = Some(decoder.bytes().map_err_cbor_decode()?.to_vec());
            }
            hdkey_keys::CHAIN_CODE => {
                let bytes = decoder.bytes().map_err_cbor_decode()?.to_vec();
                if bytes.len() != lengths::CHAIN_CODE {
                    return Err(UrError::InvalidPayloadLength(format!(
                        "chain_code must be {} bytes, got {}",
                        lengths::CHAIN_CODE,
                        bytes.len()
                    )));
                }
                chain_code = Some(bytes);
            }
            hdkey_keys::USE_INFO => {
                // use_info - skip for now
                let pos = decoder.position();
                use_info = Some(crate::coin_info::CryptoCoinInfo::from_cbor(&cbor[pos..]).ok());
                decoder.skip().map_err_cbor_decode()?;
            }
            hdkey_keys::ORIGIN => {
                // origin - skip for now
                let pos = decoder.position();
                origin = Some(crate::keypath::CryptoKeypath::from_cbor(&cbor[pos..]).ok());
                decoder.skip().map_err_cbor_decode()?;
            }
            hdkey_keys::CHILDREN => {
                // children - skip for now
                let pos = decoder.position();
                children = Some(crate::keypath::CryptoKeypath::from_cbor(&cbor[pos..]).ok());
                decoder.skip().map_err_cbor_decode()?;
            }
            hdkey_keys::PARENT_FINGERPRINT => {
                let fp = decoder.u32().map_err_cbor_decode()?;
                parent_fingerprint = Some(fp.to_be_bytes());
            }
            hdkey_keys::NAME => {
                name = Some(decoder.str().map_err_cbor_decode()?.to_string());
            }
            hdkey_keys::SOURCE => {
                source = Some(decoder.str().map_err_cbor_decode()?.to_string());
            }
            _ => {
                decoder.skip().map_err_cbor_decode()?;
            }
        }
    }

    // is_master and is_private default to false if not present (BCR-2020-007)
    let is_master = is_master.unwrap_or(false);
    let is_private = is_private.unwrap_or(false);
    let key_data = key_data.ok_or_else(|| UrError::MissingField("key_data".to_string()))?;

    // validate key data length
    // private keys are 32 bytes, public keys are 33 bytes (compressed)
    let expected_len = if is_private { lengths::PRIVATE_KEY } else { lengths::COMPRESSED_PUBKEY };
    if key_data.len() != expected_len {
        return Err(UrError::InvalidKeyDataLength {
            expected: expected_len as u64,
            actual: key_data.len() as u64,
        });
    }

    // optional metadata that fails to decode is dropped, one summary per key names which
    let dropped = [
        ("use_info", matches!(use_info, Some(None))),
        ("origin", matches!(origin, Some(None))),
        ("children", matches!(children, Some(None))),
    ]
    .into_iter()
    .filter_map(|(field, dropped)| dropped.then_some(field))
    .collect::<Vec<_>>();

    if !dropped.is_empty() {
        tracing::warn!("crypto-account hdkey dropped malformed optional fields: {dropped:?}");
    }

    Ok(CryptoHdkey {
        is_master,
        is_private,
        key_data,
        chain_code,
        use_info: use_info.flatten(),
        origin: origin.flatten(),
        children: children.flatten(),
        parent_fingerprint,
        name,
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BCR-2020-015 official test vector
    /// BIP39 seed: "shield group erode awake lock sausage cash glare wave crew flame glove"
    /// Master fingerprint: 37b5eed4
    /// Contains: P2PKH (44'), P2SH-P2WPKH (49'), P2WPKH (84'), P2TR (86'), multisig keys
    const BCR_SPEC_CBOR_HEX: &str = "a2011a37b5eed40287d90134d90193d9012fa403582103eb3e2863911826374de86c231a4b76f0b89dfa174afb78d7f478199884d9dd320458206456a5df2db0f6d9af72b2a1af4b25f45200ed6fcc29c3440b311d4796b70b5b06d90130a20186182cf500f500f5021a37b5eed4081a99f9cdf7d90134d90190d90194d9012fa403582102c7e4823730f6ee2cf864e2c352060a88e60b51a84e89e4c8c75ec22590ad6b690458209d2f86043276f9251a4a4f577166a5abeb16b6ec61e226b5b8fa11038bfda42d06d90130a201861831f500f500f5021a37b5eed4081aa80f7cdbd90134d90194d9012fa403582103fd433450b6924b4f7efdd5d1ed017d364be95ab2b592dc8bddb3b00c1c24f63f04582072ede7334d5acf91c6fda622c205199c595a31f9218ed30792d301d5ee9e3a8806d90130a201861854f500f500f5021a37b5eed4081a0d5de1d7d90134d90190d9019ad9012fa4035821035ccd58b63a2cdc23d0812710603592e7457573211880cb59b1ef012e168e059a04582088d3299b448f87215d96b0c226235afc027f9e7dc700284f3e912a34daeb1a2306d90130a20182182df5021a37b5eed4081a37b5eed4d90134d90190d90191d9019ad9012fa4035821032c78ebfcabdac6d735a0820ef8732f2821b4fb84cd5d6b26526938f90c0507110458207953efe16a73e5d3f9f2d4c6e49bd88e22093bbd85be5a7e862a4b98a16e0ab606d90130a201881830f500f500f501f5021a37b5eed4081a59b69b2ad90134d90191d9019ad9012fa40358210260563ee80c26844621b06b74070baf0e23fb76ce439d0237e87502ebbd3ca3460458202fa0e41c9dc43dc4518659bfcef935ba8101b57dbc0812805dd983bc1d34b81306d90130a201881830f500f500f502f5021a37b5eed4081a59b69b2ad90134d90199d9012fa403582102bbb97cf9efa176b738efd6ee1d4d0fa391a973394fbc16e4c5e78e536cd14d2d0458204b4693e1f794206ed1355b838da24949a92b63d02e58910bf3bd3d9c242281e606d90130a201861856f500f500f5021a37b5eed4081acec7070c";

    #[test]
    fn test_crypto_account_bcr_spec_vector() {
        // decode CBOR hex
        let cbor = hex::decode(BCR_SPEC_CBOR_HEX).unwrap();

        // BCR spec vector is untagged (starts with map, no tag 311)
        // from_cbor should auto-detect this
        let account = CryptoAccount::from_cbor(&cbor).unwrap();

        // verify master fingerprint = 37b5eed4
        assert_eq!(account.master_fingerprint, [0x37, 0xb5, 0xee, 0xd4]);

        // verify we have output descriptors
        assert!(!account.output_descriptors.is_empty(), "Should have output descriptors");

        // collect script types found
        let script_types: Vec<_> =
            account.output_descriptors.iter().map(|d| &d.script_type).collect();

        // verify we have the expected script types (at minimum P2PKH and P2WPKH)
        assert!(script_types.contains(&&ScriptType::P2pkh), "Should contain P2PKH descriptor");
        assert!(script_types.contains(&&ScriptType::P2wpkh), "Should contain P2WPKH descriptor");

        // verify get_preferred_descriptor returns P2WPKH (highest priority)
        let preferred =
            account.get_preferred_descriptor().expect("Should have preferred descriptor");
        assert_eq!(
            preferred.script_type,
            ScriptType::P2wpkh,
            "Preferred descriptor should be P2WPKH"
        );

        // verify is_taproot_only returns false (we have non-taproot descriptors)
        assert!(
            !account.is_taproot_only(),
            "Should not be taproot-only since we have P2PKH and P2WPKH"
        );

        // verify each output descriptor has valid hdkey data
        for descriptor in &account.output_descriptors {
            assert!(!descriptor.hdkey.key_data.is_empty(), "HD key should have key data");
            // public keys are 33 bytes compressed
            assert_eq!(descriptor.hdkey.key_data.len(), 33, "Public key should be 33 bytes");
        }
    }

    #[test]
    fn test_to_pubport_json_with_bcr_spec_vector() {
        let cbor = hex::decode(BCR_SPEC_CBOR_HEX).unwrap();
        let account = CryptoAccount::from_cbor(&cbor).unwrap();

        // convert to pubport Json format
        let json = account
            .to_pubport_json(bitcoin::Network::Bitcoin)
            .expect("Should convert to Json format");

        // verify we have bip84 (P2WPKH) - preferred type
        assert!(json.bip84.is_some(), "Should have BIP84 (P2WPKH) descriptor");

        // verify we have bip44 (P2PKH)
        assert!(json.bip44.is_some(), "Should have BIP44 (P2PKH) descriptor");

        // verify we have bip49 (P2SH-P2WPKH)
        assert!(json.bip49.is_some(), "Should have BIP49 (P2SH-P2WPKH) descriptor");

        // verify bip86 (P2TR) is present (BCR spec vector has taproot)
        assert!(json.bip86.is_some(), "Should have BIP86 (P2TR) descriptor");

        // verify the descriptors are valid by checking external/internal
        let bip84 = json.bip84.as_ref().unwrap();
        assert!(!bip84.external.to_string().is_empty(), "BIP84 external should be valid");
        assert!(!bip84.internal.to_string().is_empty(), "BIP84 internal should be valid");
    }

    #[test]
    fn test_to_pubport_json_taproot_only_returns_none() {
        let taproot_account = CryptoAccount {
            master_fingerprint: [0x12, 0x34, 0x56, 0x78],
            output_descriptors: vec![OutputDescriptor {
                script_type: ScriptType::P2tr,
                hdkey: CryptoHdkey {
                    is_master: false,
                    is_private: false,
                    key_data: vec![0x02; 33],
                    chain_code: Some(vec![0x00; 32]),
                    use_info: None,
                    origin: None,
                    children: None,
                    parent_fingerprint: None,
                    name: None,
                    source: None,
                },
            }],
        };

        // taproot-only should return None (no supported non-taproot descriptors)
        assert!(
            taproot_account.to_pubport_json(bitcoin::Network::Bitcoin).is_none(),
            "Taproot-only account should return None for to_pubport_json"
        );
    }

    #[test]
    fn test_crypto_account_taproot_only() {
        // create a crypto-account with only P2TR descriptors
        // this tests the is_taproot_only() function

        // for this test, we'll create one manually since the BCR spec vector has multiple types
        let taproot_account = CryptoAccount {
            master_fingerprint: [0x12, 0x34, 0x56, 0x78],
            output_descriptors: vec![OutputDescriptor {
                script_type: ScriptType::P2tr,
                hdkey: CryptoHdkey {
                    is_master: false,
                    is_private: false,
                    key_data: vec![0x02; 33], // dummy 33-byte key
                    chain_code: Some(vec![0x00; 32]),
                    use_info: None,
                    origin: None,
                    children: None,
                    parent_fingerprint: None,
                    name: None,
                    source: None,
                },
            }],
        };

        assert!(taproot_account.is_taproot_only(), "Account with only P2TR should be taproot-only");
        assert!(
            taproot_account.get_preferred_descriptor().is_none(),
            "Taproot-only account should return None for preferred descriptor"
        );
    }

    #[test]
    fn test_crypto_account_empty() {
        // test an account with no output descriptors
        let empty_account = CryptoAccount {
            master_fingerprint: [0x00, 0x00, 0x00, 0x00],
            output_descriptors: vec![],
        };

        assert!(!empty_account.is_taproot_only(), "Empty account should not be taproot-only");
        assert!(
            empty_account.get_preferred_descriptor().is_none(),
            "Empty account should return None for preferred descriptor"
        );
    }

    /// Test malformed CBOR: wrong tag
    #[test]
    fn test_crypto_account_wrong_tag() {
        use crate::registry::CRYPTO_SEED;
        use minicbor::{Encoder, data::Tag};

        let mut cbor = Vec::new();
        let mut encoder = Encoder::new(&mut cbor);

        // use wrong tag (CRYPTO_SEED instead of CRYPTO_ACCOUNT)
        encoder.tag(Tag::new(CRYPTO_SEED)).unwrap();
        encoder.map(1).unwrap();
        encoder.u32(account_keys::MASTER_FINGERPRINT).unwrap();
        encoder.u32(0x1234_5678).unwrap();

        let result = CryptoAccount::from_cbor(&cbor);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), UrError::InvalidTag { expected: 311, actual: 300 }));
    }

    /// Test malformed CBOR: missing master fingerprint
    #[test]
    fn test_crypto_account_missing_fingerprint() {
        use minicbor::{Encoder, data::Tag};

        let mut cbor = Vec::new();
        let mut encoder = Encoder::new(&mut cbor);

        // correct tag but missing master fingerprint
        encoder.tag(Tag::new(CRYPTO_ACCOUNT)).unwrap();
        encoder.map(1).unwrap();
        encoder.u32(account_keys::OUTPUT_DESCRIPTORS).unwrap(); // only output_descriptors, no fingerprint
        encoder.array(0).unwrap();

        let result = CryptoAccount::from_cbor(&cbor);
        assert!(result.is_err());
        match result.unwrap_err() {
            UrError::MissingField(field) => assert_eq!(field, "master_fingerprint"),
            _ => panic!("Expected MissingField error"),
        }
    }

    /// Test malformed CBOR: corrupted structure
    #[test]
    fn test_crypto_account_corrupted_cbor() {
        // completely invalid CBOR
        let invalid_cbor = vec![0xFF, 0xFF, 0xFF];
        let result = CryptoAccount::from_cbor(&invalid_cbor);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), UrError::CborDecodeError(_)));
    }

    /// Test malformed CBOR: truncated data
    #[test]
    fn test_crypto_account_truncated_cbor() {
        let cbor = hex::decode(BCR_SPEC_CBOR_HEX).unwrap();

        // truncate the CBOR data
        let truncated = &cbor[..cbor.len() - 20];
        let result = CryptoAccount::from_cbor(truncated);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), UrError::CborDecodeError(_)));
    }

    #[test]
    fn test_crypto_account_rejects_unbounded_keypath_without_aborting() {
        // untagged account: {1: 0x37b5eed4, 2: [#6.404 #6.303 {6: #6.304 {1: array(2^60)}}]}
        let cbor =
            hex::decode("a2011a37b5eed40281d90194d9012fa106d90130a1019b1000000000000000").unwrap();
        let result = CryptoAccount::from_cbor(&cbor);
        assert!(matches!(result, Err(UrError::CborDecodeError(_))), "{result:?}");
    }
}
