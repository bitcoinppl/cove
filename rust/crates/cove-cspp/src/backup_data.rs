use cove_util::json::JsonDecodeError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, ZeroizeOnDrop};

use self::remote_payload::RemotePayloadMetadata;
use crate::serde_helpers::{base64_serde, hex_array};

pub mod remote_layout;
pub mod remote_payload;

/// Record ID for the master key in cloud backup
pub const MASTER_KEY_RECORD_ID: &str = "cspp-master-key-v1";

/// Filename prefix for the master key file in a namespace directory
pub const MASTER_KEY_FILE_PREFIX: &str = "masterkey-";

/// Filename prefix for wallet backup files in a namespace directory
pub const WALLET_FILE_PREFIX: &str = "wallet-";

/// Subdirectory name for namespace directories within the iCloud Data folder
pub const NAMESPACES_SUBDIRECTORY: &str = "cspp-namespaces";

/// Deterministic cloud record ID for a wallet: SHA-256(wallet_id) hex-encoded
pub fn wallet_record_id(wallet_id: &str) -> String {
    let hash = Sha256::digest(wallet_id.as_bytes());
    hex::encode(hash)
}

/// Cloud filename for the master key: masterkey-{SHA256(MASTER_KEY_RECORD_ID)}.json
pub fn master_key_filename() -> String {
    let hash = Sha256::digest(MASTER_KEY_RECORD_ID.as_bytes());
    format!("{MASTER_KEY_FILE_PREFIX}{}.json", hex::encode(hash))
}

/// Cloud filename for a wallet backup: wallet-{SHA256(wallet_id)}.json
pub fn wallet_filename(wallet_id: &str) -> String {
    wallet_filename_from_record_id(&wallet_record_id(wallet_id))
}

/// Cloud filename for a wallet backup from a precomputed record id
pub fn wallet_filename_from_record_id(record_id: &str) -> String {
    format!("{WALLET_FILE_PREFIX}{record_id}.json")
}

/// Extract the wallet record ID (SHA256 hex) from a wallet filename
///
/// Returns None if the filename doesn't match the expected format
pub fn wallet_record_id_from_filename(filename: &str) -> Option<&str> {
    filename.strip_prefix(WALLET_FILE_PREFIX).and_then(|rest| rest.strip_suffix(".json"))
}

/// Supported encrypted master key backup versions
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MasterKeyBackupVersion {
    V1,
}

impl MasterKeyBackupVersion {
    /// Returns the serialized backup version
    pub const fn as_u32(self) -> u32 {
        match self {
            Self::V1 => 1,
        }
    }
}

/// Encrypted master key backup version not supported by this app
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsupportedMasterKeyBackupVersion(pub u32);

impl TryFrom<u32> for MasterKeyBackupVersion {
    type Error = UnsupportedMasterKeyBackupVersion;

    fn try_from(version: u32) -> Result<Self, Self::Error> {
        match version {
            1 => Ok(Self::V1),
            version => Err(UnsupportedMasterKeyBackupVersion(version)),
        }
    }
}

/// Supported encrypted wallet backup versions
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalletBackupVersion {
    /// Baseline backup format for mnemonic, signer, descriptor, and watch-only wallets
    V1,
    /// Backup format adding extended private key support
    V2,
}

impl WalletBackupVersion {
    /// Returns the serialized backup version
    pub const fn as_u32(self) -> u32 {
        match self {
            Self::V1 => 1,
            Self::V2 => 2,
        }
    }

    fn for_secret(secret: &WalletSecret) -> Self {
        match secret {
            WalletSecret::Xprv(_) => Self::V2,
            WalletSecret::Mnemonic(_)
            | WalletSecret::TapSignerBackup(_)
            | WalletSecret::Descriptor(_)
            | WalletSecret::WatchOnly => Self::V1,
        }
    }

    pub(crate) fn supports(self, secret: &WalletSecret) -> bool {
        match self {
            Self::V1 => !matches!(secret, WalletSecret::Xprv(_)),
            Self::V2 => true,
        }
    }
}

/// Encrypted wallet backup version not supported by this app
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsupportedWalletBackupVersion(
    /// Unsupported numeric backup version
    pub u32,
);

impl TryFrom<u32> for WalletBackupVersion {
    type Error = UnsupportedWalletBackupVersion;

    fn try_from(version: u32) -> Result<Self, Self::Error> {
        match version {
            1 => Ok(Self::V1),
            2 => Ok(Self::V2),
            version => Err(UnsupportedWalletBackupVersion(version)),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PasskeyRegistrationPlatform {
    Ios,
    Android,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PasskeyProviderHint {
    pub aaguid: String,
    pub registered_platform: PasskeyRegistrationPlatform,
    pub registered_at: u64,
    pub name_suffix: String,
}

/// Wallet data to be encrypted and uploaded to cloud backup
#[derive(Debug, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct WalletEntry {
    pub wallet_id: String,
    pub secret: WalletSecret,
    #[zeroize(skip)]
    pub metadata: serde_json::Value,
    pub descriptors: Option<DescriptorPair>,
    pub xpub: Option<String>,
    #[zeroize(skip)]
    pub wallet_mode: WalletMode,
    #[serde(with = "base64_serde::option")]
    #[serde(default)]
    pub labels_zstd_jsonl: Option<Vec<u8>>,
    #[serde(default)]
    pub labels_count: u32,
    #[serde(default)]
    pub labels_hash: Option<String>,
    #[serde(default)]
    pub labels_uncompressed_size: Option<u32>,
    #[serde(default)]
    pub content_revision_hash: String,
    #[serde(default)]
    pub updated_at: u64,
}

/// Whether the provider returned the file under the decrypted wallet's own record ID
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalletRecordLocation {
    /// The provider holds this wallet at its expected location
    Canonical,
    /// The file can be recovered but the wallet still needs its own upload
    Renamed,
}

impl WalletEntry {
    /// Classify a download using the wallet identity inside the encrypted payload
    pub fn record_location(&self, downloaded_id: &str) -> WalletRecordLocation {
        if wallet_record_id(&self.wallet_id) == downloaded_id {
            WalletRecordLocation::Canonical
        } else {
            WalletRecordLocation::Renamed
        }
    }

    /// Deserializes a wallet entry and fills compatibility metadata for old payloads
    ///
    /// The bytes are decrypted backup content, so a failure keeps only its category and position
    pub fn from_json_slice(bytes: &[u8]) -> Result<Self, JsonDecodeError> {
        let mut entry: Self = serde_json::from_slice(bytes).map_err(JsonDecodeError::from)?;

        if entry.content_revision_hash.is_empty() {
            entry.content_revision_hash = hex::encode(Sha256::digest(bytes));
        }

        Ok(entry)
    }

    pub(crate) fn backup_version(&self) -> WalletBackupVersion {
        WalletBackupVersion::for_secret(&self.secret)
    }
}

/// Secret material for a wallet
#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub enum WalletSecret {
    Mnemonic(String),
    /// A BIP32 extended private key
    Xprv(String),
    TapSignerBackup(Vec<u8>),
    Descriptor(String),
    WatchOnly,
}

impl std::fmt::Debug for WalletSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Mnemonic(_) => write!(f, "Mnemonic(****)"),
            Self::Xprv(_) => write!(f, "Xprv(****)"),
            Self::TapSignerBackup(_) => write!(f, "TapSignerBackup(****)"),
            Self::Descriptor(_) => write!(f, "Descriptor(****)"),
            Self::WatchOnly => write!(f, "WatchOnly"),
        }
    }
}

/// External and internal public descriptor strings
#[derive(Debug, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct DescriptorPair {
    pub external: String,
    pub internal: String,
}

/// Distinguishes main vs decoy wallets in cloud backup
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WalletMode {
    Main,
    Decoy,
}

/// Encrypted wallet backup envelope, uploaded to cloud storage
///
/// The wallet salt derives a new encryption key from the critical data key for
/// this envelope. The nonce is used with that derived key for
/// ChaCha20-Poly1305.
#[derive(Debug, Serialize, Deserialize)]
pub struct EncryptedWalletBackup {
    #[serde(default = "remote_payload::backup_envelope_version_v1")]
    pub version: u32,
    #[serde(default, flatten)]
    pub remote_metadata: RemotePayloadMetadata,
    /// Random HKDF salt that derives this backup's new encryption key from the critical data key
    #[serde(with = "hex_array")]
    pub wallet_salt: [u8; 32],
    /// Random ChaCha20-Poly1305 nonce used with this backup's derived key
    #[serde(with = "hex_array")]
    pub nonce: [u8; 12],
    /// Encrypted WalletEntry JSON
    #[serde(with = "base64_serde")]
    pub ciphertext: Vec<u8>,
}

impl EncryptedWalletBackup {
    /// Returns the parsed backup version when supported by this app
    pub fn backup_version(&self) -> Result<WalletBackupVersion, UnsupportedWalletBackupVersion> {
        self.version.try_into()
    }
}

/// Encrypted master key backup envelope, uploaded to cloud storage
///
/// The PRF salt lets the selected passkey re-derive the wrapping key used for
/// this envelope. The nonce is used directly with that PRF-derived wrapping key.
/// Unlike wallet backups, this wrapper does not derive a new data key per
/// encryption because it is written infrequently: normally once, plus a few more
/// times during repair or reinitialization flows.
#[derive(Debug, Serialize, Deserialize)]
pub struct EncryptedMasterKeyBackup {
    #[serde(default = "remote_payload::backup_envelope_version_v1")]
    pub version: u32,
    #[serde(default, flatten)]
    pub remote_metadata: RemotePayloadMetadata,
    #[serde(default)]
    pub passkey_provider_hint: Option<PasskeyProviderHint>,
    /// Salt used with the passkey PRF to re-derive the existing wrapping key
    #[serde(with = "hex_array")]
    pub prf_salt: [u8; 32],
    /// Random ChaCha20-Poly1305 nonce used with the PRF-derived wrapping key
    #[serde(with = "hex_array")]
    pub nonce: [u8; 12],
    /// Encrypted master key bytes
    #[serde(with = "base64_serde")]
    pub ciphertext: Vec<u8>,
}

impl EncryptedMasterKeyBackup {
    /// Returns the parsed backup version when supported by this app
    pub fn backup_version(
        &self,
    ) -> Result<MasterKeyBackupVersion, UnsupportedMasterKeyBackupVersion> {
        self.version.try_into()
    }

    /// The passkey provider hint this wrapper carries, when its metadata belongs to
    /// `namespace_id`
    ///
    /// A hint copied from another namespace's wrapper would point the user at the wrong passkey
    pub fn passkey_provider_hint_for(
        &self,
        namespace_id: &str,
    ) -> Result<Option<&PasskeyProviderHint>, remote_payload::RemotePayloadError> {
        self.remote_metadata.normalized_master_key(namespace_id)?;
        Ok(self.passkey_provider_hint.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn different_wallet_ids_produce_different_record_ids() {
        let id1 = wallet_record_id("wallet-a");
        let id2 = wallet_record_id("wallet-b");
        assert_ne!(id1, id2);
    }

    #[test]
    fn wallet_entry_json_roundtrip() {
        let entry = WalletEntry {
            wallet_id: "test-wallet".to_string(),
            secret: WalletSecret::Mnemonic("abandon abandon abandon".to_string()),
            metadata: serde_json::json!({"name": "Test Wallet"}),
            descriptors: Some(DescriptorPair {
                external: "wpkh(xpub/0/*)".to_string(),
                internal: "wpkh(xpub/1/*)".to_string(),
            }),
            xpub: Some("xpub661MyMwAqRbcF...".to_string()),
            wallet_mode: WalletMode::Main,
            labels_zstd_jsonl: Some(vec![1, 2, 3]),
            labels_count: 2,
            labels_hash: Some("labels-hash".to_string()),
            labels_uncompressed_size: Some(123),
            content_revision_hash: "content-hash".to_string(),
            updated_at: 42,
        };

        let json = serde_json::to_string(&entry).unwrap();
        let decoded: WalletEntry = serde_json::from_str(&json).unwrap();

        assert_eq!(decoded.wallet_id, "test-wallet");
        assert!(
            matches!(decoded.secret, WalletSecret::Mnemonic(ref m) if m == "abandon abandon abandon")
        );
        assert!(decoded.descriptors.is_some());
        assert_eq!(decoded.wallet_mode, WalletMode::Main);
        assert_eq!(decoded.labels_zstd_jsonl, Some(vec![1, 2, 3]));
        assert_eq!(decoded.labels_count, 2);
        assert_eq!(decoded.labels_hash.as_deref(), Some("labels-hash"));
        assert_eq!(decoded.labels_uncompressed_size, Some(123));
        assert_eq!(decoded.content_revision_hash, "content-hash");
        assert_eq!(decoded.updated_at, 42);
    }

    #[test]
    fn wallet_entry_json_defaults_missing_new_fields() {
        let json = serde_json::json!({
            "wallet_id": "test-wallet",
            "secret": "WatchOnly",
            "metadata": {"name": "Test Wallet"},
            "descriptors": null,
            "xpub": null,
            "wallet_mode": "Main"
        });

        let decoded = serde_json::from_value::<WalletEntry>(json).unwrap();

        assert_eq!(decoded.labels_zstd_jsonl, None);
        assert_eq!(decoded.labels_count, 0);
        assert_eq!(decoded.labels_hash, None);
        assert_eq!(decoded.labels_uncompressed_size, None);
        assert_eq!(decoded.content_revision_hash, "");
        assert_eq!(decoded.updated_at, 0);
    }

    #[test]
    fn wallet_entry_from_json_slice_infers_legacy_content_revision_hash() {
        let json = serde_json::json!({
            "wallet_id": "test-wallet",
            "secret": "WatchOnly",
            "metadata": {"name": "Test Wallet"},
            "descriptors": null,
            "xpub": null,
            "wallet_mode": "Main"
        });

        let bytes = serde_json::to_vec(&json).unwrap();

        let decoded = WalletEntry::from_json_slice(&bytes).unwrap();

        assert_eq!(decoded.content_revision_hash, hex::encode(Sha256::digest(&bytes)));
    }

    #[test]
    fn encrypted_wallet_backup_json_roundtrip() {
        let backup = EncryptedWalletBackup {
            version: 1,
            remote_metadata: RemotePayloadMetadata::default(),
            wallet_salt: [0xAA; 32],
            nonce: [0xBB; 12],
            ciphertext: vec![1, 2, 3, 4, 5],
        };

        let json = serde_json::to_string(&backup).unwrap();
        let decoded: EncryptedWalletBackup = serde_json::from_str(&json).unwrap();

        assert_eq!(decoded.version, 1);
        assert_eq!(decoded.wallet_salt, [0xAA; 32]);
        assert_eq!(decoded.nonce, [0xBB; 12]);
        assert_eq!(decoded.ciphertext, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn wallet_backup_versions_are_typed() {
        assert_eq!(WalletBackupVersion::try_from(1), Ok(WalletBackupVersion::V1));
        assert_eq!(WalletBackupVersion::try_from(2), Ok(WalletBackupVersion::V2));
        assert_eq!(WalletBackupVersion::V1.as_u32(), 1);
        assert_eq!(WalletBackupVersion::V2.as_u32(), 2);
        assert_eq!(WalletBackupVersion::try_from(3), Err(UnsupportedWalletBackupVersion(3)));
    }

    #[test]
    fn encrypted_wallet_backup_json_defaults_missing_payload_metadata() {
        let json = serde_json::json!({
            "wallet_salt": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "nonce": "bbbbbbbbbbbbbbbbbbbbbbbb",
            "ciphertext": "AQIDBAU="
        });

        let decoded: EncryptedWalletBackup = serde_json::from_value(json).unwrap();

        assert_eq!(decoded.version, 1);
        assert_eq!(decoded.remote_metadata, RemotePayloadMetadata::default());
    }

    #[test]
    fn encrypted_master_key_backup_json_roundtrip() {
        let backup = EncryptedMasterKeyBackup {
            version: 1,
            remote_metadata: RemotePayloadMetadata::default(),
            passkey_provider_hint: Some(PasskeyProviderHint {
                aaguid: "ea9b8d66-4d01-1d21-3ce4-b6b48cb575d4".into(),
                registered_platform: PasskeyRegistrationPlatform::Android,
                registered_at: 1_777_661_234,
                name_suffix: "09IX".into(),
            }),
            prf_salt: [0xCC; 32],
            nonce: [0xDD; 12],
            ciphertext: vec![10, 20, 30],
        };

        let json = serde_json::to_string(&backup).unwrap();
        let decoded: EncryptedMasterKeyBackup = serde_json::from_str(&json).unwrap();

        assert_eq!(decoded.passkey_provider_hint, backup.passkey_provider_hint);
        assert_eq!(decoded.prf_salt, [0xCC; 32]);
        assert_eq!(decoded.nonce, [0xDD; 12]);
        assert_eq!(decoded.ciphertext, vec![10, 20, 30]);
    }

    #[test]
    fn encrypted_master_key_backup_json_defaults_missing_payload_metadata() {
        let json = serde_json::json!({
            "prf_salt": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            "nonce": "dddddddddddddddddddddddd",
            "ciphertext": "ChQe"
        });

        let decoded: EncryptedMasterKeyBackup = serde_json::from_value(json).unwrap();

        assert_eq!(decoded.version, 1);
        assert_eq!(decoded.remote_metadata, RemotePayloadMetadata::default());
        assert_eq!(decoded.passkey_provider_hint, None);
    }

    #[test]
    fn wallet_filename_from_record_id_format() {
        let filename = wallet_filename_from_record_id("abc123");
        assert_eq!(filename, "wallet-abc123.json");
    }

    #[test]
    fn wallet_record_id_from_filename_roundtrip() {
        let wallet_id = "my-wallet-123";
        let record_id = wallet_record_id(wallet_id);
        let filename = wallet_filename(wallet_id);
        let extracted = wallet_record_id_from_filename(&filename).unwrap();
        assert_eq!(extracted, record_id);
    }

    #[test]
    fn wallet_record_id_from_filename_rejects_masterkey() {
        let filename = master_key_filename();
        assert!(wallet_record_id_from_filename(&filename).is_none());
    }

    #[test]
    fn wallet_secret_variants_roundtrip() {
        for (secret, tag) in [
            (WalletSecret::Mnemonic("test words".to_string()), "Mnemonic"),
            (WalletSecret::Xprv("xprv-test".to_string()), "Xprv"),
            (WalletSecret::TapSignerBackup(vec![1, 2, 3]), "TapSignerBackup"),
            (WalletSecret::Descriptor("wpkh(...)".to_string()), "Descriptor"),
            (WalletSecret::WatchOnly, "WatchOnly"),
        ] {
            let json = serde_json::to_string(&secret).unwrap();
            assert!(json.contains(tag), "JSON should contain tag {tag}: {json}");
            let _decoded: WalletSecret = serde_json::from_str(&json).unwrap();
        }
    }
}
