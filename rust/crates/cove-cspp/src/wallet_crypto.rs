use chacha20poly1305::{ChaCha20Poly1305, KeyInit as _, Nonce, aead::Aead as _};
use cove_util::ResultExt as _;
use rand::RngExt as _;
use zeroize::Zeroizing;

use crate::backup_data::{
    EncryptedWalletBackup, WalletEntry, remote_payload::RemotePayloadMetadata,
};
use crate::error::CsppError;
use crate::key_derivation::derive_wallet_key;

/// A critical data key that only decrypts wallet backups
///
/// It gives its bytes to nobody, so code holding one can't encrypt an upload with it
#[derive(Clone)]
pub struct WalletReadKey(Zeroizing<[u8; 32]>);

impl WalletReadKey {
    pub fn decrypt(&self, backup: &EncryptedWalletBackup) -> Result<WalletEntry, CsppError> {
        decrypt_wallet_backup(backup, &self.0)
    }
}

impl From<Zeroizing<[u8; 32]>> for WalletReadKey {
    fn from(critical_data_key: Zeroizing<[u8; 32]>) -> Self {
        Self(critical_data_key)
    }
}

impl std::fmt::Debug for WalletReadKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WalletReadKey(<redacted>)")
    }
}

/// Encrypt a wallet entry for cloud backup
///
/// Each encrypted wallet backup gets a random wallet salt, and that salt is
/// mixed with the critical data key through HKDF-SHA256 before encryption. This
/// gives each backup its own encryption key. The envelope must keep both the
/// generated wallet salt and generated nonce so restore can derive the same key
/// and decrypt with the nonce paired to that ciphertext.
pub fn encrypt_wallet_entry(
    entry: &WalletEntry,
    critical_data_key: &[u8; 32],
) -> Result<EncryptedWalletBackup, CsppError> {
    encrypt_wallet_entry_with_remote_metadata(
        entry,
        critical_data_key,
        RemotePayloadMetadata::default(),
    )
}

pub fn encrypt_wallet_entry_with_remote_metadata(
    entry: &WalletEntry,
    critical_data_key: &[u8; 32],
    remote_metadata: RemotePayloadMetadata,
) -> Result<EncryptedWalletBackup, CsppError> {
    let version = entry.backup_version();
    let mut wallet_salt = [0u8; 32];
    rand::rng().fill(&mut wallet_salt);
    let json = Zeroizing::new(serde_json::to_vec(entry).map_err_str(CsppError::Serialization)?);
    let wallet_key = Zeroizing::new(derive_wallet_key(critical_data_key, &wallet_salt));
    let cipher = ChaCha20Poly1305::new((&*wallet_key).into());

    let mut nonce_bytes = [0u8; 12];
    rand::rng().fill(&mut nonce_bytes);
    let nonce: &Nonce = (&nonce_bytes).into();

    let ciphertext = cipher.encrypt(nonce, json.as_slice()).map_err_str(CsppError::Encrypt)?;

    Ok(EncryptedWalletBackup {
        version: version.as_u32(),
        remote_metadata,
        wallet_salt,
        nonce: nonce_bytes,
        ciphertext,
    })
}

/// Decrypt an encrypted wallet backup
pub fn decrypt_wallet_backup(
    backup: &EncryptedWalletBackup,
    critical_data_key: &[u8; 32],
) -> Result<WalletEntry, CsppError> {
    let version = backup.backup_version()?;
    let wallet_key = Zeroizing::new(derive_wallet_key(critical_data_key, &backup.wallet_salt));
    let cipher = ChaCha20Poly1305::new((&*wallet_key).into());

    let nonce: &Nonce = (&backup.nonce).into();

    let plaintext = Zeroizing::new(
        cipher.decrypt(nonce, backup.ciphertext.as_slice()).map_err(|_| CsppError::WrongKey)?,
    );

    let entry = WalletEntry::from_json_slice(&plaintext).map_err_str(CsppError::Deserialization)?;

    if !version.supports(&entry.secret) {
        return Err(CsppError::WalletBackupVersionMismatch { version: version.as_u32() });
    }

    Ok(entry)
}

#[cfg(test)]
mod tests {
    use crate::backup_data::{DescriptorPair, WalletMode, WalletSecret};
    use crate::key_derivation::derive_wallet_key;
    use sha2::{Digest, Sha256};

    use super::*;

    fn test_entry() -> WalletEntry {
        WalletEntry {
            wallet_id: "test-wallet-123".to_string(),
            secret: WalletSecret::Mnemonic("abandon abandon abandon".to_string()),
            metadata: serde_json::json!({"name": "Test Wallet", "network": "bitcoin"}),
            descriptors: Some(DescriptorPair {
                external: "wpkh(xpub/0/*)".to_string(),
                internal: "wpkh(xpub/1/*)".to_string(),
            }),
            xpub: Some("xpub661MyMwAqRbcF...".to_string()),
            wallet_mode: WalletMode::Main,
            labels_zstd_jsonl: None,
            labels_count: 0,
            labels_hash: None,
            labels_uncompressed_size: None,
            content_revision_hash: "test-content-hash".to_string(),
            updated_at: 42,
        }
    }

    #[test]
    fn encrypt_decrypt_roundtrip() {
        let entry = test_entry();
        let critical_key = [42u8; 32];

        let encrypted = encrypt_wallet_entry(&entry, &critical_key).unwrap();
        let decrypted = decrypt_wallet_backup(&encrypted, &critical_key).unwrap();

        assert_eq!(decrypted.wallet_id, "test-wallet-123");
        assert!(
            matches!(decrypted.secret, WalletSecret::Mnemonic(ref m) if m == "abandon abandon abandon")
        );
        assert_eq!(decrypted.wallet_mode, WalletMode::Main);
        assert_eq!(encrypted.version, 1);
    }

    #[test]
    fn xprv_wallet_encrypt_decrypt_roundtrip() {
        let mut entry = test_entry();
        let xprv = "xprv9s21ZrQH143K4BwRCYKSEPwcAMYweWkfKLURabnnv2GLNhJN1LSCgDQyGWyNcat72najQKwyshCBXWfHHVbcdxPAZPqByMyWDbWp5SjCfEa";
        entry.secret = WalletSecret::Xprv(xprv.to_string());
        let critical_key = [42u8; 32];

        let encrypted = encrypt_wallet_entry(&entry, &critical_key).unwrap();
        let decrypted = decrypt_wallet_backup(&encrypted, &critical_key).unwrap();

        assert_eq!(encrypted.version, 2);
        assert!(matches!(decrypted.secret, WalletSecret::Xprv(ref value) if value == xprv));
    }

    #[test]
    fn version_two_accepts_baseline_secret_content() {
        let entry = test_entry();
        let critical_key = [42u8; 32];
        let mut encrypted = encrypt_wallet_entry(&entry, &critical_key).unwrap();
        encrypted.version = 2;

        let decrypted = decrypt_wallet_backup(&encrypted, &critical_key).unwrap();

        assert!(matches!(decrypted.secret, WalletSecret::Mnemonic(_)));
    }

    #[test]
    fn version_one_rejects_xprv_content() {
        let mut entry = test_entry();
        entry.secret = WalletSecret::Xprv("xprv-test".to_string());
        let critical_key = [42u8; 32];
        let mut encrypted = encrypt_wallet_entry(&entry, &critical_key).unwrap();
        encrypted.version = 1;

        let error = decrypt_wallet_backup(&encrypted, &critical_key).unwrap_err();

        assert!(matches!(error, CsppError::WalletBackupVersionMismatch { version: 1 }));
    }

    #[test]
    fn unsupported_version_is_rejected_before_decryption() {
        let entry = test_entry();
        let critical_key = [42u8; 32];
        let wrong_key = [99u8; 32];
        let mut encrypted = encrypt_wallet_entry(&entry, &critical_key).unwrap();
        encrypted.version = 99;

        let error = decrypt_wallet_backup(&encrypted, &wrong_key).unwrap_err();

        assert!(matches!(error, CsppError::UnsupportedWalletBackupVersion(99)));
    }

    #[test]
    fn different_wallet_salts_produce_different_ciphertext() {
        let entry = test_entry();
        let critical_key = [42u8; 32];

        let enc1 = encrypt_wallet_entry(&entry, &critical_key).unwrap();
        let enc2 = encrypt_wallet_entry(&entry, &critical_key).unwrap();

        // random salts mean different derived keys and different ciphertext
        assert_ne!(enc1.wallet_salt, enc2.wallet_salt);
    }

    #[test]
    fn reencrypting_with_fresh_random_salt_stays_decryptable() {
        let entry = test_entry();
        let critical_key = [42u8; 32];

        let enc1 = encrypt_wallet_entry(&entry, &critical_key).unwrap();
        let enc2 = encrypt_wallet_entry(&entry, &critical_key).unwrap();

        assert_ne!(enc1.wallet_salt, enc2.wallet_salt);
        assert_ne!(enc1.nonce, enc2.nonce);

        let dec1 = decrypt_wallet_backup(&enc1, &critical_key).unwrap();
        let dec2 = decrypt_wallet_backup(&enc2, &critical_key).unwrap();

        assert_eq!(dec1.wallet_id, entry.wallet_id);
        assert_eq!(dec2.wallet_id, entry.wallet_id);
        assert_eq!(dec1.wallet_mode, entry.wallet_mode);
        assert_eq!(dec2.wallet_mode, entry.wallet_mode);
        assert!(
            matches!(dec1.secret, WalletSecret::Mnemonic(ref m) if m == "abandon abandon abandon")
        );
        assert!(
            matches!(dec2.secret, WalletSecret::Mnemonic(ref m) if m == "abandon abandon abandon")
        );
    }

    #[test]
    fn wrong_key_fails() {
        let entry = test_entry();
        let critical_key = [42u8; 32];
        let wrong_key = [99u8; 32];

        let encrypted = encrypt_wallet_entry(&entry, &critical_key).unwrap();
        let result = decrypt_wallet_backup(&encrypted, &wrong_key);

        assert!(matches!(result, Err(CsppError::WrongKey)));
    }

    #[test]
    fn decrypt_wallet_backup_normalizes_legacy_wallet_entry() {
        let critical_key = [42u8; 32];
        let wallet_salt = [7u8; 32];
        let nonce_bytes = [9u8; 12];
        let legacy_json = serde_json::json!({
            "wallet_id": "legacy-wallet",
            "secret": "WatchOnly",
            "metadata": {"name": "Legacy Wallet"},
            "descriptors": null,
            "xpub": null,
            "wallet_mode": "Main"
        });

        let plaintext = serde_json::to_vec(&legacy_json).unwrap();
        let wallet_key = derive_wallet_key(&critical_key, &wallet_salt);
        let cipher = ChaCha20Poly1305::new((&wallet_key).into());
        let nonce: &Nonce = (&nonce_bytes).into();
        let ciphertext = cipher.encrypt(nonce, plaintext.as_slice()).unwrap();
        let encrypted = EncryptedWalletBackup {
            version: 1,
            remote_metadata: RemotePayloadMetadata::default(),
            wallet_salt,
            nonce: nonce_bytes,
            ciphertext,
        };

        let decoded = decrypt_wallet_backup(&encrypted, &critical_key).unwrap();

        assert_eq!(decoded.wallet_id, "legacy-wallet");
        assert_eq!(decoded.labels_count, 0);
        assert_eq!(decoded.updated_at, 0);
        assert_eq!(decoded.content_revision_hash, hex::encode(Sha256::digest(&plaintext)));
    }

    #[test]
    fn all_secret_variants_roundtrip() {
        let critical_key = [42u8; 32];

        let secrets = vec![
            WalletSecret::Mnemonic("test words".to_string()),
            WalletSecret::TapSignerBackup(vec![1, 2, 3]),
            WalletSecret::Descriptor("wpkh(...)".to_string()),
            WalletSecret::WatchOnly,
        ];

        for secret in secrets {
            let entry = WalletEntry {
                wallet_id: "test".to_string(),
                secret,
                metadata: serde_json::json!({}),
                descriptors: None,
                xpub: None,
                wallet_mode: WalletMode::Decoy,
                labels_zstd_jsonl: None,
                labels_count: 0,
                labels_hash: None,
                labels_uncompressed_size: None,
                content_revision_hash: "test-content-hash".to_string(),
                updated_at: 42,
            };

            let encrypted = encrypt_wallet_entry(&entry, &critical_key).unwrap();
            let decrypted = decrypt_wallet_backup(&encrypted, &critical_key).unwrap();
            assert_eq!(decrypted.wallet_id, "test");
            assert_eq!(decrypted.wallet_mode, WalletMode::Decoy);
        }
    }

    #[test]
    fn tampered_ciphertext_fails() {
        let entry = test_entry();
        let critical_key = [42u8; 32];

        let mut encrypted = encrypt_wallet_entry(&entry, &critical_key).unwrap();
        encrypted.ciphertext[0] ^= 0xFF;

        let result = decrypt_wallet_backup(&encrypted, &critical_key);
        assert!(result.is_err());
    }

    #[test]
    fn tampered_nonce_fails() {
        let entry = test_entry();
        let critical_key = [42u8; 32];

        let mut encrypted = encrypt_wallet_entry(&entry, &critical_key).unwrap();
        encrypted.nonce[0] ^= 0xFF;

        let result = decrypt_wallet_backup(&encrypted, &critical_key);
        assert!(result.is_err());
    }
}
