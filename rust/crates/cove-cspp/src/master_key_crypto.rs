use chacha20poly1305::{ChaCha20Poly1305, KeyInit as _, Nonce, aead::Aead as _};
use cove_util::ResultExt as _;
use rand::RngExt as _;
use zeroize::Zeroizing;

use crate::backup_data::{
    EncryptedMasterKeyBackup, MasterKeyBackupVersion, PasskeyProviderHint,
    remote_payload::RemotePayloadMetadata,
};
use crate::error::CsppError;
use crate::master_key::{FolderKey, MasterKey};

/// Encrypt a master key with a PRF-derived wrapping key
///
/// The master key wrapper uses the PRF-derived wrapping key directly with a
/// random 96-bit nonce. This envelope is written rarely: normally once when
/// cloud backup is enabled, and only a few additional times for repair or
/// reinitialization flows. Higher-volume wallet backup encryption derives a
/// fresh per-backup key before using ChaCha20-Poly1305.
pub fn encrypt_master_key(
    master_key: &MasterKey,
    prf_key: &[u8; 32],
    prf_salt: &[u8; 32],
) -> Result<EncryptedMasterKeyBackup, CsppError> {
    encrypt_master_key_with_provider_hint(master_key, prf_key, prf_salt, None)
}

pub fn encrypt_master_key_with_provider_hint(
    master_key: &MasterKey,
    prf_key: &[u8; 32],
    prf_salt: &[u8; 32],
    passkey_provider_hint: Option<PasskeyProviderHint>,
) -> Result<EncryptedMasterKeyBackup, CsppError> {
    encrypt_master_key_with_remote_metadata(
        master_key,
        prf_key,
        prf_salt,
        passkey_provider_hint,
        RemotePayloadMetadata::default(),
    )
}

pub fn encrypt_master_key_with_remote_metadata(
    master_key: &MasterKey,
    prf_key: &[u8; 32],
    prf_salt: &[u8; 32],
    passkey_provider_hint: Option<PasskeyProviderHint>,
    remote_metadata: RemotePayloadMetadata,
) -> Result<EncryptedMasterKeyBackup, CsppError> {
    let cipher = ChaCha20Poly1305::new(prf_key.into());

    let mut nonce_bytes = [0u8; 12];
    rand::rng().fill(&mut nonce_bytes);
    let nonce: &Nonce = (&nonce_bytes).into();

    let ciphertext =
        cipher.encrypt(nonce, master_key.as_bytes().as_slice()).map_err_str(CsppError::Encrypt)?;

    Ok(EncryptedMasterKeyBackup {
        version: MasterKeyBackupVersion::V1.as_u32(),
        remote_metadata,
        passkey_provider_hint,
        prf_salt: *prf_salt,
        nonce: nonce_bytes,
        ciphertext,
    })
}

/// Decrypt a master key backup using a PRF-derived wrapping key
pub fn decrypt_master_key(
    backup: &EncryptedMasterKeyBackup,
    prf_key: &[u8; 32],
) -> Result<MasterKey, CsppError> {
    let cipher = ChaCha20Poly1305::new(prf_key.into());
    let nonce: &Nonce = (&backup.nonce).into();

    let plaintext = Zeroizing::new(
        cipher.decrypt(nonce, backup.ciphertext.as_slice()).map_err(|_| CsppError::WrongKey)?,
    );

    let bytes: [u8; 32] = plaintext
        .as_slice()
        .try_into()
        .map_err(|_| CsppError::Decrypt("decrypted master key is not 32 bytes".to_string()))?;

    Ok(MasterKey::from_bytes(bytes))
}

/// Decrypt the master key backup stored in `namespace_id`, sorted by whether the key it holds
/// derives that namespace
///
/// The payload's own namespace label is optional and isn't authenticated, so only the decrypted
/// key shows which namespace it belongs to
pub fn open_namespace_master_key(
    backup: &EncryptedMasterKeyBackup,
    prf_key: &[u8; 32],
    namespace_id: &str,
) -> Result<FolderKey, CsppError> {
    Ok(decrypt_master_key(backup, prf_key)?.for_namespace(namespace_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypt_decrypt_roundtrip() {
        let master_key = MasterKey::generate();
        let prf_key = [42u8; 32];
        let prf_salt = [1u8; 32];

        let encrypted = encrypt_master_key(&master_key, &prf_key, &prf_salt).unwrap();
        let decrypted = decrypt_master_key(&encrypted, &prf_key).unwrap();

        assert_eq!(master_key.as_bytes(), decrypted.as_bytes());
    }

    #[test]
    fn wrong_key_fails() {
        let master_key = MasterKey::generate();
        let prf_key = [42u8; 32];
        let wrong_key = [99u8; 32];
        let prf_salt = [1u8; 32];

        let encrypted = encrypt_master_key(&master_key, &prf_key, &prf_salt).unwrap();
        let result = decrypt_master_key(&encrypted, &wrong_key);

        assert!(matches!(result, Err(CsppError::WrongKey)));
    }

    #[test]
    fn prf_salt_is_preserved() {
        let master_key = MasterKey::generate();
        let prf_key = [42u8; 32];
        let prf_salt = [0xABu8; 32];

        let encrypted = encrypt_master_key(&master_key, &prf_key, &prf_salt).unwrap();
        assert_eq!(encrypted.prf_salt, prf_salt);
    }

    #[test]
    fn different_encryptions_produce_different_nonces() {
        let master_key = MasterKey::generate();
        let prf_key = [42u8; 32];
        let prf_salt = [1u8; 32];

        let enc1 = encrypt_master_key(&master_key, &prf_key, &prf_salt).unwrap();
        let enc2 = encrypt_master_key(&master_key, &prf_key, &prf_salt).unwrap();

        assert_ne!(enc1.nonce, enc2.nonce);
    }

    #[test]
    fn tampered_ciphertext_fails() {
        let master_key = MasterKey::generate();
        let prf_key = [42u8; 32];
        let prf_salt = [1u8; 32];

        let mut encrypted = encrypt_master_key(&master_key, &prf_key, &prf_salt).unwrap();
        encrypted.ciphertext[0] ^= 0xFF;

        let result = decrypt_master_key(&encrypted, &prf_key);
        assert!(result.is_err());
    }

    #[test]
    fn tampered_nonce_fails() {
        let master_key = MasterKey::generate();
        let prf_key = [42u8; 32];
        let prf_salt = [1u8; 32];

        let mut encrypted = encrypt_master_key(&master_key, &prf_key, &prf_salt).unwrap();
        encrypted.nonce[0] ^= 0xFF;

        let result = decrypt_master_key(&encrypted, &prf_key);
        assert!(result.is_err());
    }
}
