use cove_util::ResultExt as _;
use std::sync::Arc;

use ahash::AHashMap as HashMap;
use bitcoin::params::Params;
use bitcoin::{FeeRate as BdkFeeRate, TxOut};
use cove_ur::{CryptoPsbt, UrFountain};
use serde::{Deserialize, Serialize};
use tap::TapFallible;
use thiserror::Error;

use crate::{
    BdkTxId, Network, TxId, address::Address, amount::Amount, fees::FeeRate, psbt::Psbt,
    utxo::UtxoType,
};

type Error = ConfirmDetailsError;
type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(
    Debug, Clone, Hash, Eq, PartialEq, uniffi::Object, serde::Serialize, serde::Deserialize,
)]
pub struct ConfirmDetails {
    pub spending_amount: Amount,
    pub sending_amount: Amount,
    pub fee_total: Amount,
    pub fee_rate: FeeRate,
    #[serde(default)]
    pub fee_percentage: u64,
    pub sending_to: Address,
    pub psbt: Psbt,
    pub more_details: InputOutputDetails,
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Record, Serialize, Deserialize)]
pub struct AddressAndAmount {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub utxo_type: Option<UtxoType>,

    pub address: Arc<Address>,
    pub amount: Arc<Amount>,
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Object, Serialize, Deserialize)]
pub struct InputOutputDetails {
    pub inputs: Vec<AddressAndAmount>,
    pub outputs: Vec<AddressAndAmount>,
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Record, Serialize, Deserialize)]
pub struct SplitOutput {
    pub external: Vec<AddressAndAmount>,
    pub internal: Vec<AddressAndAmount>,
}

#[derive(Debug, Error, uniffi::Error)]
#[uniffi::export(Display)]
pub enum ConfirmDetailsError {
    #[error("unable to represent PSBT as QR code: {0}")]
    QrCodeCreation(String),
}

/// QR code export format for PSBTs
#[derive(Debug, Clone, Copy, Default, Hash, Eq, PartialEq, derive_more::Display, uniffi::Enum)]
#[uniffi::export(Display)]
pub enum QrExportFormat {
    /// `BBQr` format (Binary Bitcoin QR)
    #[default]
    #[display("BBQr")]
    Bbqr,
    /// UR format (Uniform Resources)
    #[display("UR")]
    Ur,
}

/// QR code density settings for export
///
/// Controls how much data is packed into each QR code frame.
/// Higher density = larger/more complex QRs, fewer animation frames.
/// Lower density = smaller/simpler QRs, more animation frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Object)]
pub struct QrDensity {
    level: usize,
}

impl QrDensity {
    // pair each BBQr version limit with a UR byte limit so neither control stalls at a boundary
    // a full 340-byte crypto-psbt part uses 680 Bytewords characters plus about 55 for the
    // path, fountain fields and checksum, within version 15-L's 758 alphanumeric characters
    const LEVELS: [(u8, u32); 19] = [
        (5, 25),
        (7, 75),
        (9, 125),
        (11, 175),
        (13, 250),
        (15, 340),
        (17, 400),
        (19, 410),
        (21, 420),
        (23, 430),
        (25, 440),
        (27, 450),
        (29, 460),
        (31, 470),
        (33, 480),
        (35, 485),
        (37, 490),
        (39, 495),
        (40, 500),
    ];

    const fn animation_interval_ms(self) -> u32 {
        match self.bbqr_max_version() {
            15.. => 250,
            11..15 => 300,
            9..11 => 350,
            7..9 => 400,
            0..7 => 500,
        }
    }
}

impl Default for QrDensity {
    fn default() -> Self {
        Self { level: 5 }
    }
}

#[uniffi::export]
impl QrDensity {
    #[uniffi::constructor]
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Increase density (larger QRs, fewer animation frames)
    #[must_use]
    pub fn increase(&self) -> Self {
        Self { level: (self.level + 1).min(Self::LEVELS.len() - 1) }
    }

    /// Decrease density (smaller QRs, more animation frames)
    #[must_use]
    pub fn decrease(&self) -> Self {
        Self { level: self.level.saturating_sub(1) }
    }

    #[must_use]
    pub const fn can_increase(&self) -> bool {
        self.level + 1 < Self::LEVELS.len()
    }

    #[must_use]
    pub const fn can_decrease(&self) -> bool {
        self.level > 0
    }

    #[must_use]
    pub const fn ur_fragment_len(&self) -> u32 {
        Self::LEVELS[self.level].1
    }

    #[must_use]
    pub const fn bbqr_max_version(&self) -> u8 {
        Self::LEVELS[self.level].0
    }

    /// Get the recommended animation interval in milliseconds for UR format
    /// Lower density (smaller fragments) = slower animation for better scanning
    #[must_use]
    pub const fn ur_animation_interval_ms(&self) -> u32 {
        self.animation_interval_ms()
    }

    /// Get the recommended animation interval in milliseconds for BBQR format
    /// Lower density (smaller max version) = slower animation for better scanning
    #[must_use]
    pub const fn bbqr_animation_interval_ms(&self) -> u32 {
        self.animation_interval_ms()
    }
}

/// Check if two `QrDensity` values are equal (for Swift Equatable conformance)
#[uniffi::export]
#[must_use]
pub fn qr_density_is_equal(lhs: &QrDensity, rhs: &QrDensity) -> bool {
    lhs == rhs
}

#[derive(Debug, Default, Clone, Hash, Eq, PartialEq)]
pub struct ExtraItem {
    pub label: Option<String>,
    pub utxo_type: Option<UtxoType>,
}

#[uniffi::export]
impl ConfirmDetails {
    #[must_use]
    pub fn id(&self) -> TxId {
        self.psbt.0.unsigned_tx.compute_txid().into()
    }

    #[must_use]
    pub fn id_hash(&self) -> String {
        self.id().0.to_raw_hash().to_string()
    }

    #[must_use]
    pub fn normalized_id(&self) -> String {
        self.psbt.0.unsigned_tx.compute_ntxid().to_string()
    }

    #[must_use]
    pub const fn spending_amount(&self) -> Amount {
        self.spending_amount
    }

    #[must_use]
    pub const fn fee_percentage(&self) -> u64 {
        self.fee_percentage
    }

    #[must_use]
    pub const fn sending_amount(&self) -> Amount {
        self.sending_amount
    }

    #[must_use]
    pub const fn fee_total(&self) -> Amount {
        self.fee_total
    }

    #[must_use]
    pub const fn fee_rate(&self) -> FeeRate {
        self.fee_rate
    }

    #[must_use]
    pub fn sending_to(&self) -> Address {
        self.sending_to.clone()
    }

    #[must_use]
    pub fn inputs(&self) -> Vec<AddressAndAmount> {
        self.more_details.inputs.clone()
    }

    #[must_use]
    pub fn outputs(&self) -> Vec<AddressAndAmount> {
        self.more_details.outputs.clone()
    }

    #[must_use]
    pub fn psbt(&self) -> Psbt {
        self.psbt.clone()
    }

    #[must_use]
    pub fn psbt_to_hex(&self) -> String {
        self.psbt.serialize_hex()
    }

    #[must_use]
    pub fn psbt_bytes(&self) -> Vec<u8> {
        self.psbt.0.serialize()
    }

    /// Exports PSBT as `BBQr` encoded QR strings
    ///
    /// # Errors
    /// Returns `ConfirmDetailsError::QrCodeCreation` if encoding fails
    pub fn psbt_to_bbqr(&self) -> Result<Vec<String>> {
        self.psbt_to_bbqr_with_max_version(15)
    }

    /// Exports PSBT as `BBQr` with specified density
    ///
    /// # Errors
    /// Returns `ConfirmDetailsError::QrCodeCreation` if encoding fails
    pub fn psbt_to_bbqr_with_density(&self, density: &QrDensity) -> Result<Vec<String>> {
        self.psbt_to_bbqr_with_max_version(density.bbqr_max_version())
    }

    fn psbt_to_bbqr_with_max_version(&self, max_version: u8) -> Result<Vec<String>> {
        use bbqr::{
            encode::Encoding,
            file_type::FileType,
            qr::Version,
            split::{Split, SplitOptions},
        };

        let data = self.psbt.0.serialize();

        let version = Version::try_from(max_version).unwrap_or(Version::V15);

        let split = Split::try_from_data(
            data.as_slice(),
            FileType::Psbt,
            SplitOptions {
                encoding: Encoding::Zlib,
                min_split_number: 1,
                max_split_number: 100,
                min_version: Version::V01,
                max_version: version,
            },
        )
        .map_err_str(ConfirmDetailsError::QrCodeCreation)?;

        Ok(split.parts)
    }

    /// Exports PSBT as an animated UR with specified density
    ///
    /// After a first pass of the plain fragments the frames mix in fountain parts, so a hardware
    /// wallet that keeps missing a frame completes from a mixed part instead of stalling
    ///
    /// # Errors
    /// Returns `ConfirmDetailsError::QrCodeCreation` if encoding fails
    pub fn psbt_to_ur_with_density(&self, density: &QrDensity) -> Result<Arc<UrFountain>> {
        self.psbt_to_ur(density.ur_fragment_len()).map(Arc::new)
    }
}

impl ConfirmDetails {
    fn psbt_to_ur(&self, max_fragment_len: u32) -> Result<UrFountain> {
        let crypto_psbt = CryptoPsbt::new(self.psbt.0.clone());

        // encode untagged crypto-psbt CBOR for hardware-wallet interop
        let cbor_psbt = crypto_psbt
            .encode()
            .map_err_prefix("CBOR encoding failed", ConfirmDetailsError::QrCodeCreation)?;

        UrFountain::new("crypto-psbt", &cbor_psbt, max_fragment_len as usize)
            .map_err_str(ConfirmDetailsError::QrCodeCreation)
    }
}

impl AddressAndAmount {
    /// Creates an `AddressAndAmount` from a transaction output
    ///
    /// # Errors
    /// Returns an error if the script cannot be converted to an address
    pub fn try_new(tx_out: &TxOut, network: Network) -> eyre::Result<Self> {
        let address = bitcoin::Address::from_script(&tx_out.script_pubkey, Params::from(network))?;
        Ok(Self {
            label: None,
            utxo_type: None,
            address: Arc::new(address.into()),
            amount: Arc::new(tx_out.value.into()),
        })
    }

    /// Creates an `AddressAndAmount` from a transaction output with optional extra data
    ///
    /// # Errors
    /// Returns an error if the script cannot be converted to an address
    pub fn try_new_with_extra_opt(
        tx_out: &TxOut,
        network: Network,
        extra: Option<ExtraItem>,
    ) -> eyre::Result<Self> {
        match extra {
            Some(extra) => Self::try_new_with_extra(tx_out, network, extra),
            None => Self::try_new(tx_out, network),
        }
    }

    /// Creates an `AddressAndAmount` from a transaction output with extra data
    ///
    /// # Errors
    /// Returns an error if the script cannot be converted to an address
    pub fn try_new_with_extra(
        tx_out: &TxOut,
        network: Network,
        extra: ExtraItem,
    ) -> eyre::Result<Self> {
        let address = bitcoin::Address::from_script(&tx_out.script_pubkey, Params::from(network))?;
        Ok(Self {
            label: extra.label,
            utxo_type: extra.utxo_type,
            address: Arc::new(address.into()),
            amount: Arc::new(tx_out.value.into()),
        })
    }
}

impl InputOutputDetails {
    #[must_use]
    pub fn new(psbt: &Psbt, network: Network) -> Self {
        Self::new_with_labels_opt(psbt, network, None)
    }

    #[must_use]
    pub fn new_with_labels(
        psbt: &Psbt,
        network: Network,
        extra: HashMap<&BdkTxId, ExtraItem>,
    ) -> Self {
        Self::new_with_labels_opt(psbt, network, Some(extra))
    }

    fn new_with_labels_opt(
        psbt: &Psbt,
        network: Network,
        extra_map: Option<HashMap<&BdkTxId, ExtraItem>>,
    ) -> Self {
        let mut extra_map = extra_map;

        let inputs = psbt
            .utxos()
            .iter()
            .map(|(tx_in, tx_out)| {
                let extra = extra_map
                    .as_mut()
                    .and_then(|extras| extras.remove(&tx_in.previous_output.txid))
                    .unwrap_or_default();

                AddressAndAmount::try_new_with_extra(tx_out, network, extra)
            })
            .filter_map(|r| {
                r.tap_err(|e| tracing::warn!("Failed to parse transaction input: {e}")).ok()
            })
            .collect();

        let outputs = psbt
            .unsigned_tx
            .output
            .iter()
            .map(|output| AddressAndAmount::try_new(output, network))
            .filter_map(|r| {
                r.tap_err(|e| tracing::warn!("Failed to parse transaction output: {e}")).ok()
            })
            .collect();

        Self { inputs, outputs }
    }
}

impl ExtraItem {
    #[must_use]
    pub const fn new(label: Option<String>, utxo_type: Option<UtxoType>) -> Self {
        Self { label, utxo_type }
    }
}

// MARK: CONFIRM DETAILS PREVIEW
mod ffi_preview {
    use crate::psbt::BdkPsbt;

    use super::Psbt;

    pub fn psbt_preview_new() -> Psbt {
        let psbt_hex = "70736274ff01009a020000000258e87a21b56daf0c23be8e7070456c336f7cbaa5c8757924f545887bb2abdd750000000000ffffffff838d0427d0ec650a68aa46bb0b098aea4422c071b2ca78352a077959d07cea1d0100000000ffffffff0270aaf00800000000160014d85c2b71d0060b09c9886aeb815e50991dda124d00e1f5050000000016001400aea9a2e5f0f876a588df5546e8742d1d87008f000000000000000000";
        let psbt_bytes = hex::decode(psbt_hex).expect("unable to decode psbt hex");

        BdkPsbt::deserialize(&psbt_bytes).expect("unable to deserialize psbt").into()
    }
}

/// Preview `ConfirmDetails` for `SwiftUI` previews
#[uniffi::export]
#[must_use]
pub fn confirm_details_preview_new() -> ConfirmDetails {
    let psbt = ffi_preview::psbt_preview_new();
    let more_details = InputOutputDetails::new(&psbt, Network::Bitcoin);

    ConfirmDetails {
        spending_amount: Amount::from_sat(20448),
        sending_amount: Amount::from_sat(20448 - 658),
        fee_total: Amount::from_sat(658),
        fee_rate: BdkFeeRate::from_sat_per_vb_u32(3).into(),
        fee_percentage: 3,
        sending_to: Address::preview_new(),
        psbt,
        more_details,
    }
}

#[cfg(test)]
mod tests {
    use foundation_ur::{Decoder as UrDecoder, UR};

    use super::*;

    #[test]
    fn density_steps_are_reversible_and_stop_at_both_limits() {
        let default = QrDensity::new();
        assert_eq!((default.bbqr_max_version(), default.ur_fragment_len()), (15, 340));
        assert_eq!(
            (default.bbqr_animation_interval_ms(), default.ur_animation_interval_ms()),
            (250, 250)
        );

        assert_eq!(default.decrease().ur_animation_interval_ms(), 300);

        let mut density = (0..5).fold(default, |d, _| d.decrease());
        assert_eq!((density.bbqr_max_version(), density.ur_fragment_len()), (5, 25));
        assert!(!density.can_decrease());
        assert_eq!(density.decrease(), density);
        assert_eq!(
            (density.bbqr_animation_interval_ms(), density.ur_animation_interval_ms()),
            (500, 500)
        );

        for version in (7..=39).step_by(2).chain([40]) {
            assert!(density.can_increase());
            let next = density.increase();
            assert_eq!(next.bbqr_max_version(), version);
            assert!(next.ur_fragment_len() > density.ur_fragment_len());
            assert!(next.ur_animation_interval_ms() <= density.ur_animation_interval_ms());
            assert_eq!(next.ur_animation_interval_ms(), next.bbqr_animation_interval_ms());
            assert!(next.can_decrease());
            assert_eq!(next.decrease(), density);

            if version == 15 {
                assert_eq!(next, default);
            }

            density = next;
        }

        assert_eq!(density.ur_fragment_len(), 500);
        assert!(!density.can_increase());
        assert_eq!(density.increase(), density);
    }

    #[test]
    fn default_full_frames_fit_version_15_at_low_error_correction() {
        use bbqr::qr::Version;
        use bitcoin::{ScriptBuf, WPubkeyHash, hashes::Hash as _};

        // a batch payment large enough that BBQr cannot choose a smaller version at the same count
        let mut details = confirm_details_preview_new();
        let psbt = &mut details.psbt.0;

        for n in 0..69u8 {
            psbt.unsigned_tx.output.push(TxOut {
                value: bitcoin::Amount::from_sat(1000),
                script_pubkey: ScriptBuf::new_p2wpkh(&WPubkeyHash::hash(&[n])),
            });

            psbt.outputs.push(Default::default());
        }

        let density = QrDensity::new();
        let bbqr = details.psbt_to_bbqr_with_density(&density).unwrap();
        let ur = details.psbt_to_ur_with_density(&density).unwrap();
        assert_eq!(bbqr.len(), 4);
        assert_eq!(ur.sequence_count(), 7);

        let smaller = details.psbt_to_ur_with_density(&density.decrease()).unwrap();
        let larger = details.psbt_to_ur_with_density(&density.increase()).unwrap();
        assert_eq!((smaller.sequence_count(), larger.sequence_count()), (10, 6));

        // the capacity table assumes QR alphanumeric mode, including the header and checksums
        let assert_v15 = |frame: &str| {
            assert!(frame.bytes().all(|b| b.is_ascii_uppercase()
                || b.is_ascii_digit()
                || b" $%*+-./:".contains(&b)));
            assert!(frame.len() > Version::V14.data_capacity());
            assert!(frame.len() <= Version::V15.data_capacity());
        };

        for frame in &bbqr[..3] {
            assert_v15(frame);
        }

        for index in 0..ur.sequence_count() {
            assert_v15(&ur.frame(index));
        }

        // a later mixed part has a longer sequence number in both the path and CBOR
        assert_v15(&ur.frame(ur.sequence_count() + 5 * 250 + 4));
    }

    /// What a receiver decodes from three passes of the export's frames, skipping the frames
    /// whose 1-based sequence number `missed` names, or `None` if they never complete it
    fn decode(fountain: &UrFountain, missed: impl Fn(u32) -> bool) -> Option<Vec<u8>> {
        let mut decoder = UrDecoder::default();
        for index in 0..3 * fountain.sequence_count() {
            let frame = fountain.frame(index).to_ascii_lowercase();
            let ur = UR::parse(&frame).unwrap();
            assert_eq!(ur.as_type(), "crypto-psbt");

            let sequence = ur.sequence().expect("the export shows multi-part URs");
            if missed(sequence) {
                continue;
            }

            decoder.receive(ur).unwrap();

            if decoder.is_complete() {
                return Some(decoder.message().unwrap().unwrap().to_vec());
            }
        }

        None
    }

    fn assert_untagged_crypto_psbt(confirm_details: &ConfirmDetails, cbor: &[u8]) {
        // cbor major type 2 is byte string
        assert_eq!(cbor[0] >> 5, 2);

        let crypto_psbt = CryptoPsbt::decode(cbor.to_vec()).unwrap();
        assert_eq!(crypto_psbt.to_psbt_bytes(), confirm_details.psbt.0.serialize());
    }

    #[test]
    fn psbt_to_ur_exports_untagged_crypto_psbt() {
        let confirm_details = confirm_details_preview_new();

        let fountain = confirm_details.psbt_to_ur_with_density(&QrDensity::new()).unwrap();
        assert_eq!(fountain.sequence_count(), 1);

        let cbor = decode(&fountain, |_| false).expect("the one frame completes the message");
        assert_untagged_crypto_psbt(&confirm_details, &cbor);
    }

    #[test]
    fn psbt_to_ur_exports_multi_part_untagged_crypto_psbt() {
        let confirm_details = confirm_details_preview_new();

        let fountain = confirm_details.psbt_to_ur_with_density(&QrDensity { level: 0 }).unwrap();
        assert!(fountain.sequence_count() > 3, "got {} parts", fountain.sequence_count());

        let cbor = decode(&fountain, |_| false).expect("the plain fragments complete the message");
        assert_untagged_crypto_psbt(&confirm_details, &cbor);
    }

    #[test]
    fn psbt_to_ur_completes_for_a_receiver_that_never_reads_one_fragment() {
        let confirm_details = confirm_details_preview_new();
        let fountain = confirm_details.psbt_to_ur_with_density(&QrDensity { level: 0 }).unwrap();
        let count = fountain.sequence_count();

        assert!(count > 3, "got {count} parts");

        // the receiver never reads fragment 2, as the stalled scan kept missing one hard-to-read
        // frame, so only a mixed part that holds it can fill it
        let cbor = decode(&fountain, |sequence| sequence == 2)
            .expect("a mixed part fills in the fragment the receiver never reads");

        assert_untagged_crypto_psbt(&confirm_details, &cbor);
    }
}
