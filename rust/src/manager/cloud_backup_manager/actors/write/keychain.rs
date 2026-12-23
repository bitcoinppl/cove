//! Keychain writes a producer proved off the actor, saved as a write-lane effect
//!
//! Verification and missing-key recovery prove a passkey and a master key without writing the
//! keychain themselves. They hand the writes to the lane with the authority they read first, and
//! the lane decides them at its queue head like any command: a finished operation or a replaced
//! configuration is stale, and background work waits while Turn Off, an account switch or a reset
//! runs. The save then runs on a blocking thread as the lane's in-flight command, so Turn Off's
//! drain and a reset's wait for an idle lane both wait for it instead of clearing beside it

use cove_cspp::master_key::NamespaceKey;
use cove_device::keychain::Keychain;

use crate::manager::cloud_backup_manager::CloudBackupError;
use crate::manager::cloud_backup_manager::keychain::CloudBackupKeychain;

/// A keychain write a producer prepared for the lane to save, for the [`NamespaceKey`] it proved
///
/// Every write is saved with that key, so neither the key nor the passkey details that opened it
/// can be saved for a namespace the key doesn't derive
pub(crate) enum OwnedKeychainWrite {
    /// The passkey that just decrypted the cloud master key, with the hint of where it was
    /// created that the wrapper it decrypted carries
    Passkey {
        credential_id: Vec<u8>,
        prf_salt: [u8; 32],
        provider_hint: Option<cove_cspp::backup_data::PasskeyProviderHint>,
    },
    /// The proved key itself, replacing a missing or stale local key
    MasterKey,
}

impl std::fmt::Debug for OwnedKeychainWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Passkey { .. } => f.write_str("Passkey(<redacted>)"),
            Self::MasterKey => f.write_str("MasterKey"),
        }
    }
}

/// What a keychain save did
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeychainSave {
    Saved,
    /// The keychain holds another namespace now, so these keys were not saved
    NamespaceChanged,
}

/// Saves `writes` if the keychain still holds the namespace `key` derives
///
/// A reinitialize replaces the namespace inside one configuration generation, so the generation
/// alone doesn't prove the keys still belong here. Blocks on platform keychain calls, so the lane
/// runs it on a blocking thread
pub(crate) fn save_owned_keychain_writes(
    key: &NamespaceKey,
    writes: Vec<OwnedKeychainWrite>,
) -> Result<KeychainSave, CloudBackupError> {
    let cloud_keychain = CloudBackupKeychain::new(Keychain::global().clone());
    let current = cloud_keychain.namespace_id().map_err(|source| {
        CloudBackupError::internal_context("read cloud backup namespace", source)
    })?;

    if current.as_deref() != Some(key.namespace_id()) {
        return Ok(KeychainSave::NamespaceChanged);
    }

    for write in writes {
        match write {
            OwnedKeychainWrite::Passkey { credential_id, prf_salt, provider_hint } => {
                cloud_keychain
                    .save_passkey_and_hint(&credential_id, prf_salt, provider_hint.as_ref())
                    .map_err(|source| {
                        CloudBackupError::internal_context("save cloud backup passkey", source)
                    })?;
            }

            OwnedKeychainWrite::MasterKey => {
                cloud_keychain.save_master_key(key).map_err(|source| {
                    CloudBackupError::internal_context("save local master key", source)
                })?;
            }
        }
    }

    Ok(KeychainSave::Saved)
}
