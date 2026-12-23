use rand::RngExt as _;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::wallet_crypto::WalletReadKey;

#[derive(Zeroize, ZeroizeOnDrop)]
pub struct MasterKey([u8; 32]);

impl MasterKey {
    /// Generate a new random master key
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        rand::rng().fill(&mut bytes);
        Self(bytes)
    }

    /// Construct from raw bytes
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Derive the encryption key for non-critical sensitive data (e.g. not mnemonics or private keys)
    pub fn sensitive_data_key(&self) -> [u8; 32] {
        crate::key_derivation::derive_sensitive_data_key(&self.0)
    }

    /// Derive the critical data encryption key
    pub fn critical_data_key(&self) -> [u8; 32] {
        crate::key_derivation::derive_critical_data_key(&self.0)
    }

    /// Derive the namespace identifier for cloud backup directory namespacing
    pub fn namespace_id(&self) -> String {
        crate::key_derivation::derive_namespace_id(&self.0)
    }

    /// Sorts this key by whether it derives `namespace_id`, the namespace it was read from or is
    /// about to be used with
    pub fn for_namespace(self, namespace_id: &str) -> FolderKey {
        let key = NamespaceKey::from(self);
        if key.namespace_id == namespace_id {
            return FolderKey::Owned(key);
        }

        FolderKey::ReadOnly(ReadOnlyKey {
            master_key: key.master_key,
            namespace_id: namespace_id.to_owned(),
        })
    }
}

/// A master key together with the one namespace it derives
///
/// The namespace always comes from the key, so whoever saves a key or writes to a cloud backup
/// with this type can't name a namespace the key doesn't belong to
pub struct NamespaceKey {
    master_key: MasterKey,
    namespace_id: String,
}

impl NamespaceKey {
    /// The namespace this key derives
    pub fn namespace_id(&self) -> &str {
        &self.namespace_id
    }

    pub fn master_key(&self) -> &MasterKey {
        &self.master_key
    }

    /// Derive the critical data encryption key
    pub fn critical_data_key(&self) -> [u8; 32] {
        self.master_key.critical_data_key()
    }
}

impl From<MasterKey> for NamespaceKey {
    fn from(master_key: MasterKey) -> Self {
        let namespace_id = master_key.namespace_id();
        Self { master_key, namespace_id }
    }
}

impl Clone for NamespaceKey {
    fn clone(&self) -> Self {
        Self {
            master_key: MasterKey::from_bytes(*self.master_key.as_bytes()),
            namespace_id: self.namespace_id.clone(),
        }
    }
}

impl std::fmt::Debug for NamespaceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NamespaceKey(<redacted>)")
    }
}

/// A master key found with a namespace it doesn't derive
///
/// It may be the only key that reads the wallets stored there, so it stays usable for reading,
/// through [`FolderKey::wallet_read_key`]. Its bytes have no accessor and it can't become a
/// [`NamespaceKey`], so nothing can save it or encrypt an upload with it
///
/// ```
/// use cove_cspp::master_key::{FolderKey, MasterKey};
///
/// let FolderKey::ReadOnly(_key) = MasterKey::generate().for_namespace("another") else { panic!() };
/// ```
///
/// ```compile_fail
/// use cove_cspp::master_key::{FolderKey, MasterKey};
///
/// let FolderKey::ReadOnly(_key) = MasterKey::generate().for_namespace("another") else { panic!() };
/// let _ = _key.critical_data_key();
/// ```
pub struct ReadOnlyKey {
    master_key: MasterKey,
    namespace_id: String,
}

/// A master key sorted by whether it derives the namespace it was found with
pub enum FolderKey {
    /// The key derives the namespace, so it may be saved and written with
    Owned(NamespaceKey),
    /// The key derives another namespace, so it only reads
    ReadOnly(ReadOnlyKey),
}

impl FolderKey {
    /// The namespace the key was found with
    pub fn namespace_id(&self) -> &str {
        match self {
            Self::Owned(key) => &key.namespace_id,
            Self::ReadOnly(key) => &key.namespace_id,
        }
    }

    /// The key that reads the namespace's wallets and can do nothing else
    pub fn wallet_read_key(&self) -> WalletReadKey {
        let master_key = match self {
            Self::Owned(key) => &key.master_key,
            Self::ReadOnly(key) => &key.master_key,
        };

        WalletReadKey::from(Zeroizing::new(master_key.critical_data_key()))
    }

    pub fn owned(&self) -> Option<&NamespaceKey> {
        match self {
            Self::Owned(key) => Some(key),
            Self::ReadOnly(_) => None,
        }
    }

    pub fn into_owned(self) -> Option<NamespaceKey> {
        match self {
            Self::Owned(key) => Some(key),
            Self::ReadOnly(_) => None,
        }
    }
}

impl std::fmt::Debug for FolderKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Owned(_) => f.write_str("Owned(<redacted>)"),
            Self::ReadOnly(_) => f.write_str("ReadOnly(<redacted>)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup_data::WalletEntry;
    use crate::wallet_crypto::encrypt_wallet_entry;

    #[test]
    fn different_keys_different_namespace_ids() {
        let key_a = MasterKey::generate();
        let key_b = MasterKey::generate();
        assert_ne!(key_a.namespace_id(), key_b.namespace_id());
    }

    #[test]
    fn a_key_is_owned_only_by_the_namespace_it_derives() {
        let bytes = [42; 32];
        let namespace = "09de28c398e0c687af61e0aef0dc89d4";
        let entry: WalletEntry = serde_json::from_value(serde_json::json!({
            "wallet_id": "wallet",
            "secret": "WatchOnly",
            "metadata": {},
            "descriptors": null,
            "xpub": null,
            "wallet_mode": "Main",
            "labels_zstd_jsonl": null,
            "content_revision_hash": "revision",
            "updated_at": 1,
        }))
        .unwrap();
        let critical_data_key = MasterKey::from_bytes(bytes).critical_data_key();
        let backup = encrypt_wallet_entry(&entry, &critical_data_key).unwrap();

        let owned = MasterKey::from_bytes(bytes).for_namespace(namespace);
        assert_eq!(owned.owned().map(NamespaceKey::namespace_id), Some(namespace));

        // a prefix, another case and another key's namespace are all another namespace
        let other = MasterKey::from_bytes([1; 32]).namespace_id();
        for found_with in ["", &namespace[..31], &namespace.to_uppercase(), &other] {
            let key = MasterKey::from_bytes(bytes).for_namespace(found_with);

            assert_eq!(key.namespace_id(), found_with);
            assert_eq!(key.wallet_read_key().decrypt(&backup).unwrap().wallet_id, "wallet");
            assert!(key.into_owned().is_none(), "{found_with}");
        }
    }
}
