use std::str::FromStr as _;

use cove_cspp::backup_data::{
    EncryptedWalletBackup, WalletBackupVersion, WalletEntry, WalletRecordLocation,
};
use cove_cspp::master_key::{FolderKey, NamespaceKey};
use cove_cspp::wallet_crypto::WalletReadKey;
use cove_device::cloud_storage::{CloudBackupUploadStatus, CloudStorageClient, CloudStorageError};
use cove_device::keychain::{
    Keychain, KeychainError, WalletSecret as KeychainWalletSecret, WalletXprv,
};
use cove_util::ResultExt as _;
use cove_util::json::JsonDecodeError;
use tracing::{info, warn};
use zeroize::Zeroizing;

use super::payload::{convert_cloud_secret, descriptor_pair_from_cloud};
use super::{DownloadedWalletBackup, RemoteWalletBackupSummary, decode_cloud_labels_jsonl};
use crate::backup::import::{
    CloudRestoreError, CloudRestoredWallet, LabelRestoreBehavior, LabelRestoreWarning,
    restore_wallet_labels,
};
use crate::backup::model::{WalletBackup, WalletSecret};
use crate::database::Database;
use crate::manager::cloud_backup_manager::error::CloudBackupInternalError;
use crate::manager::cloud_backup_manager::{CloudBackupError, LocalWalletSecret};
use crate::wallet::metadata::{WalletId, WalletMetadata};
use crate::wallet::secret_upgrade::{
    ExistingWalletSecretUpgrade, SecretUpgradeError, SecretUpgradeScope, SecretUpgradeSource,
};
use crate::wallet_identity::{
    BackupRecoveryMaterial, CoveringWallet, CoveringWallets, LocalWalletIdentities,
    NamedWalletCoverage, WalletIdentityKey, fallback_identity_key_for_backup,
    identity_key_for_backup,
};

pub(crate) enum WalletBackupLookup<T> {
    Found(T),
    NotFound,
    UnsupportedVersion(u32),
}

/// Why reading one wallet backup failed, by the stage that failed
#[derive(Debug)]
pub(crate) enum WalletBackupReadError {
    /// The provider would not serve the record
    Download(CloudStorageError),
    /// The record downloaded but its payload or metadata does not parse
    Parse(CloudBackupError),
    /// The record does not decrypt with the key the reader holds
    Decrypt(CloudBackupError),
}

impl WalletBackupReadError {
    /// The provider error behind a failed download, so a caller can stop on one that affects
    /// every record instead of only this one
    pub(crate) fn download_error(&self) -> Option<&CloudStorageError> {
        match self {
            Self::Download(source) => Some(source),
            Self::Parse(_) | Self::Decrypt(_) => None,
        }
    }
}

impl From<WalletBackupReadError> for CloudBackupError {
    fn from(error: WalletBackupReadError) -> Self {
        match error {
            // record ids come from cloud filenames, which a user can rename to anything
            WalletBackupReadError::Download(source) => {
                CloudBackupError::cloud_storage_context("download wallet backup", source)
            }
            WalletBackupReadError::Parse(error) | WalletBackupReadError::Decrypt(error) => error,
        }
    }
}

#[derive(Clone)]
pub(crate) struct WalletBackupReader {
    cloud: Option<CloudStorageClient>,
    namespace: String,
    read_key: WalletReadKey,
}

// the key never reaches a log
impl std::fmt::Debug for WalletBackupReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalletBackupReader").field("namespace", &self.namespace).finish()
    }
}

impl WalletBackupReader {
    /// Reads the namespace `key` belongs to, so what the reader opens says something about it
    pub(crate) fn new(cloud: CloudStorageClient, key: &NamespaceKey) -> Self {
        let critical_key = Zeroizing::new(key.critical_data_key());
        Self::with_critical_key(cloud, key.namespace_id().to_owned(), critical_key)
    }

    /// [`Self::new`] for a caller handed the encryption key of a [`NamespaceKey`] on its own
    ///
    /// Nothing here can check that the two belong together, so a caller that loads a master key
    /// uses [`Self::new`]
    pub(crate) fn with_critical_key(
        cloud: CloudStorageClient,
        namespace: String,
        critical_key: Zeroizing<[u8; 32]>,
    ) -> Self {
        Self { cloud: Some(cloud), namespace, read_key: critical_key.into() }
    }

    /// The namespace this reader downloads from
    pub(crate) fn namespace(&self) -> &str {
        &self.namespace
    }

    pub(crate) async fn download(
        &self,
        record_id: &str,
    ) -> Result<DownloadedWalletBackup, CloudBackupError> {
        match self.lookup(record_id).await? {
            WalletBackupLookup::Found(wallet) => Ok(wallet),
            // record ids come from cloud filenames, which a user can rename to anything, so
            // download errors leave them out
            WalletBackupLookup::NotFound => Err(CloudBackupError::Cloud(
                "download wallet backup: not found in cloud backup".into(),
            )),
            WalletBackupLookup::UnsupportedVersion(version) => Err(CloudBackupError::Internal(
                format!("download wallet backup: unsupported wallet backup version {version}")
                    .into(),
            )),
        }
    }

    pub(crate) async fn summary(
        &self,
        record_id: &str,
    ) -> Result<WalletBackupLookup<RemoteWalletBackupSummary>, CloudBackupError> {
        match self.lookup_entry(record_id).await? {
            WalletBackupLookup::Found(entry) => {
                Ok(WalletBackupLookup::Found(RemoteWalletBackupSummary::from_entry(&entry)))
            }
            WalletBackupLookup::NotFound => Ok(WalletBackupLookup::NotFound),
            WalletBackupLookup::UnsupportedVersion(version) => {
                Ok(WalletBackupLookup::UnsupportedVersion(version))
            }
        }
    }

    /// [`Self::summary`] for a record that may never have existed, such as the one a first
    /// upload would replace
    ///
    /// The provider's settled presence answers first, so a missing record reads as `NotFound`
    /// on every platform: a consent-allowed download of a record iCloud doesn't hold waits for it
    /// to sync and ends in `SyncPending`, never `NotFound`
    pub(crate) async fn summary_if_present(
        &self,
        record_id: &str,
    ) -> Result<WalletBackupLookup<RemoteWalletBackupSummary>, CloudBackupError> {
        let presence = self
            .cloud()?
            .is_backup_uploaded(self.namespace.clone(), record_id.to_owned())
            .await
            .map_err(|source| {
                CloudBackupError::cloud_storage_context("check wallet backup", source)
            })?;

        match presence {
            CloudBackupUploadStatus::NotFound => Ok(WalletBackupLookup::NotFound),
            CloudBackupUploadStatus::Uploaded | CloudBackupUploadStatus::Pending => {
                self.summary(record_id).await
            }
        }
    }

    pub(crate) async fn lookup(
        &self,
        record_id: &str,
    ) -> Result<WalletBackupLookup<DownloadedWalletBackup>, CloudBackupError> {
        Ok(self.read(record_id).await?)
    }

    /// Reads a record, keeping which stage failed so a listing can say why a record is unreadable
    pub(crate) async fn read(
        &self,
        record_id: &str,
    ) -> Result<WalletBackupLookup<DownloadedWalletBackup>, WalletBackupReadError> {
        let entry = match self.read_entry(record_id).await? {
            WalletBackupLookup::Found(entry) => entry,
            WalletBackupLookup::NotFound => return Ok(WalletBackupLookup::NotFound),
            WalletBackupLookup::UnsupportedVersion(version) => {
                return Ok(WalletBackupLookup::UnsupportedVersion(version));
            }
        };

        // the metadata is decrypted backup content, so only the parse position is kept
        let metadata: WalletMetadata = serde_json::from_value(entry.metadata.clone())
            .map_err(JsonDecodeError::from)
            .map_err(|source| {
                WalletBackupReadError::Parse(CloudBackupError::internal_context(
                    "parse wallet metadata",
                    source,
                ))
            })?;

        if metadata.id.as_str() != entry.wallet_id {
            return Err(WalletBackupReadError::Parse(CloudBackupError::Internal(
                "wallet metadata does not match the backup identity".into(),
            )));
        }

        let location = entry.record_location(record_id);
        Ok(WalletBackupLookup::Found(DownloadedWalletBackup { location, metadata, entry }))
    }

    pub(crate) async fn lookup_entry(
        &self,
        record_id: &str,
    ) -> Result<WalletBackupLookup<WalletEntry>, CloudBackupError> {
        Ok(self.read_entry(record_id).await?)
    }

    async fn read_entry(
        &self,
        record_id: &str,
    ) -> Result<WalletBackupLookup<WalletEntry>, WalletBackupReadError> {
        let encrypted = match self.read_encrypted(record_id).await? {
            WalletBackupLookup::Found(encrypted) => encrypted,
            WalletBackupLookup::NotFound => return Ok(WalletBackupLookup::NotFound),
            WalletBackupLookup::UnsupportedVersion(version) => {
                return Ok(WalletBackupLookup::UnsupportedVersion(version));
            }
        };

        let entry = self.decrypt_entry(&encrypted).map_err(|source| {
            WalletBackupReadError::Decrypt(CloudBackupError::crypto_context(
                "decrypt wallet",
                source,
            ))
        })?;

        encrypted
            .remote_metadata
            .normalized_wallet(&self.namespace, record_id, Some(entry.wallet_id.as_str()))
            .map_err(|error| {
                WalletBackupReadError::Parse(CloudBackupError::Internal(
                    format!("normalize wallet payload: {error}").into(),
                ))
            })?;

        Ok(WalletBackupLookup::Found(entry))
    }

    pub(crate) async fn download_encrypted(
        &self,
        record_id: &str,
    ) -> Result<WalletBackupLookup<EncryptedWalletBackup>, CloudBackupError> {
        Ok(self.read_encrypted(record_id).await?)
    }

    async fn read_encrypted(
        &self,
        record_id: &str,
    ) -> Result<WalletBackupLookup<EncryptedWalletBackup>, WalletBackupReadError> {
        let wallet_json = match self.download_wallet_json(record_id).await {
            Ok(wallet_json) => wallet_json,
            Err(CloudStorageError::NotFound(_)) => return Ok(WalletBackupLookup::NotFound),
            Err(source) => {
                return Err(WalletBackupReadError::Download(source));
            }
        };

        let encrypted: EncryptedWalletBackup = serde_json::from_slice(&wallet_json)
            .map_err(JsonDecodeError::from)
            .map_err(|source| {
                WalletBackupReadError::Parse(CloudBackupError::internal_context(
                    "deserialize wallet",
                    source,
                ))
            })?;

        match encrypted.backup_version() {
            Ok(WalletBackupVersion::V1 | WalletBackupVersion::V2) => {}
            Err(unsupported) => {
                let version = unsupported.0;
                warn!("Skipping wallet backup with unsupported wallet backup version {version}");
                return Ok(WalletBackupLookup::UnsupportedVersion(version));
            }
        }

        Ok(WalletBackupLookup::Found(encrypted))
    }

    async fn download_wallet_json(&self, record_id: &str) -> Result<Vec<u8>, CloudStorageError> {
        self.cloud()?.download_wallet_backup(self.namespace.clone(), record_id.to_string()).await
    }

    fn cloud(&self) -> Result<&CloudStorageClient, CloudStorageError> {
        self.cloud.as_ref().ok_or_else(|| {
            CloudStorageError::NotAvailable("test cloud storage cannot read wallet backups".into())
        })
    }

    pub(crate) fn decrypt_entry(
        &self,
        encrypted: &EncryptedWalletBackup,
    ) -> Result<WalletEntry, cove_cspp::CsppError> {
        self.read_key.decrypt(encrypted)
    }
}

/// Reads a folder's wallets with a key found with it, which may be another folder's
///
/// The write lane and the unreadable deletes take a [`WalletBackupReader`], and this never hands
/// out the one it wraps, so a record such a key can't open is never deleted for it. Recover Other
/// Backups deletes a folder read with one only once the active backup holds each of its wallets
#[derive(Clone, Debug)]
pub(crate) struct FolderReader(WalletBackupReader);

impl FolderReader {
    pub(crate) fn new(cloud: CloudStorageClient, key: &FolderKey) -> Self {
        Self(WalletBackupReader {
            cloud: Some(cloud),
            namespace: key.namespace_id().to_owned(),
            read_key: key.wallet_read_key(),
        })
    }

    pub(crate) fn namespace(&self) -> &str {
        self.0.namespace()
    }

    pub(crate) async fn download(
        &self,
        record_id: &str,
    ) -> Result<DownloadedWalletBackup, CloudBackupError> {
        self.0.download(record_id).await
    }

    pub(crate) async fn lookup(
        &self,
        record_id: &str,
    ) -> Result<WalletBackupLookup<DownloadedWalletBackup>, CloudBackupError> {
        self.0.lookup(record_id).await
    }

    pub(crate) async fn read(
        &self,
        record_id: &str,
    ) -> Result<WalletBackupLookup<DownloadedWalletBackup>, WalletBackupReadError> {
        self.0.read(record_id).await
    }
}

/// Restores the downloaded backups of one run, such as onboarding's restore, an enable merge or
/// Recover Other Backups, deciding each one against the local wallets and the wallets this run
/// already wrote
///
/// Every restore that writes a wallet goes through [`Self::commit`], which queues that wallet's
/// upload as soon as it is written: the active backup holds none of it until the wallet uploads,
/// so a run that is cancelled, returns early or fails its own upload still backs it up later
pub(crate) struct WalletRestoreSession<'a> {
    local_wallets: LocalWalletIdentities,
    on_commit: Box<dyn Fn(&WalletId) + Send + Sync + 'a>,
}

/// What restoring one cloud backup did to the local wallets
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WalletRestoreOutcome {
    /// The backup was restored as a new local wallet, under the backup's own wallet id or, when
    /// local data held that id, under a new one
    Restored {
        wallet: CloudRestoredWallet,
        location: WalletRecordLocation,
        labels_warning: Option<LabelRestoreWarning>,
    },
    /// The local wallet `wallet`, with the backup's identity, now holds its secret as well, and
    /// the backup's labels where it had none; `wallet` is its metadata after the upgrade, and
    /// its own backup is stale until it uploads again
    SecretAdded {
        wallet: Box<WalletMetadata>,
        covered_by: CoveringWallets,
        labels_warning: Option<LabelRestoreWarning>,
    },
    /// Local wallets already hold everything the backup can recover; `covered_by` names them
    AlreadyOnDevice { covered_by: CoveringWallets },
}

/// What restoring one downloaded backup will write, decided before anything is written
///
/// A caller that must read more before the write, such as the labels of the record a wallet
/// gaining a secret will upload over, reads them between [`DownloadedWalletBackup::plan_restore`]
/// and [`Self::commit`]
pub(crate) enum WalletRestorePlan<'b> {
    AlreadyOnDevice {
        covered_by: CoveringWallets,
    },
    /// Adds the backup's secret to the one local wallet with the backup's exact identity
    AddSecret {
        backup: &'b DownloadedWalletBackup,
        upgrade: Box<ExistingWalletSecretUpgrade>,
    },
    RestoreNew {
        backup: &'b DownloadedWalletBackup,
    },
}

impl<'a> WalletRestoreSession<'a> {
    /// A session over `local_wallets`, calling `on_commit` with each wallet a restore writes
    pub(crate) fn new(
        local_wallets: LocalWalletIdentities,
        on_commit: impl Fn(&WalletId) + Send + Sync + 'a,
    ) -> Self {
        Self { local_wallets, on_commit: Box::new(on_commit) }
    }

    /// Restores a downloaded backup unless the local wallets, or ones this session restored,
    /// already hold everything it can recover
    pub(crate) fn restore(
        &mut self,
        backup: &DownloadedWalletBackup,
    ) -> Result<WalletRestoreOutcome, CloudBackupError> {
        let plan = self.plan(backup)?;
        self.commit(plan, None)
    }

    /// What restoring `backup` would write, against the local wallets and those this session
    /// restored
    pub(crate) fn plan<'b>(
        &self,
        backup: &'b DownloadedWalletBackup,
    ) -> Result<WalletRestorePlan<'b>, CloudBackupError> {
        backup.plan_restore(&self.local_wallets)
    }

    /// How much of `backup` the local wallets, and those this session restored, already hold
    pub(crate) fn coverage_of(&self, backup: &DownloadedWalletBackup) -> NamedWalletCoverage {
        backup.local_coverage(&self.local_wallets)
    }

    /// Writes `plan`, queues the upload of the wallet it wrote, and records that wallet's
    /// identity as stored, so a later copy of it in this run is skipped only for what it holds
    ///
    /// `extra_labels` go to a wallet that gains a secret, after the backup's own labels
    pub(crate) fn commit(
        &mut self,
        plan: WalletRestorePlan<'_>,
        extra_labels: Option<&WalletEntry>,
    ) -> Result<WalletRestoreOutcome, CloudBackupError> {
        let outcome = plan.commit(extra_labels)?;
        let written = match &outcome {
            WalletRestoreOutcome::Restored { wallet, .. } => wallet.metadata(),
            WalletRestoreOutcome::SecretAdded { wallet, .. } => wallet.as_ref(),
            WalletRestoreOutcome::AlreadyOnDevice { .. } => return Ok(outcome),
        };

        (self.on_commit)(&written.id);

        // the wallet is written and queued by now, so an unreadable identity can't fail the
        // restore; the session then claims only the wallet id, never the seed, so a later copy of
        // the wallet restores beside it rather than being skipped for a seed it may not hold
        if let Err(error) = self.local_wallets.insert_wallet(written.clone(), Keychain::global()) {
            warn!("Restored wallet identity unreadable, tracking it by wallet id: {error}");
            let covering = CoveringWallet { id: written.id.clone(), name: written.name.clone() };
            let key = WalletIdentityKey::WalletId {
                id: written.id.clone(),
                network: written.network,
                mode: written.wallet_mode,
            };
            self.local_wallets.insert(covering, key);
        }

        Ok(outcome)
    }
}

impl WalletRestorePlan<'_> {
    /// The local wallet that gains the backup's secret, when the plan adds one
    pub(crate) fn secret_target(&self) -> Option<CoveringWallet> {
        match self {
            Self::AddSecret { upgrade, .. } => Some(upgrade.target()),
            Self::AlreadyOnDevice { .. } | Self::RestoreNew { .. } => None,
        }
    }

    /// Writes what the plan decided
    ///
    /// A wallet that gains the secret also gains the backup's labels, then `extra_labels`, for
    /// every item it has no label for. An upgrade that turns out impossible restores the backup
    /// as its own wallet, so its secret never stays only in the cloud
    fn commit(
        self,
        extra_labels: Option<&WalletEntry>,
    ) -> Result<WalletRestoreOutcome, CloudBackupError> {
        let (backup, upgrade) = match self {
            Self::AlreadyOnDevice { covered_by } => {
                return Ok(WalletRestoreOutcome::AlreadyOnDevice { covered_by });
            }
            Self::RestoreNew { backup } => return backup.restore_new(),
            Self::AddSecret { backup, upgrade } => (backup, upgrade),
        };

        let database = Database::global();
        let keychain = Keychain::global();
        let covered_by = CoveringWallets::one(upgrade.target(), BackupRecoveryMaterial::Secret);
        let source = SecretUpgradeSource::CloudBackup { verified: backup.metadata.verified };

        match upgrade.apply(&database, keychain, source) {
            Ok(upgraded) => {
                let labels_warning = add_missing_labels(&backup.entry, &upgraded);
                let extra_warning =
                    extra_labels.and_then(|entry| add_missing_labels(entry, &upgraded));

                Ok(WalletRestoreOutcome::SecretAdded {
                    wallet: Box::new(upgraded),
                    covered_by,
                    labels_warning: labels_warning.or(extra_warning),
                })
            }

            // the local wallet gained a readable secret after coverage was read
            Err(SecretUpgradeError::AlreadyHoldsSecret(_)) => {
                info!("Cloud wallet secret was added locally meanwhile");
                Ok(WalletRestoreOutcome::AlreadyOnDevice { covered_by })
            }

            // the backup may hold the only readable copy of this secret, so it restores as its own
            // wallet beside the local one instead of being blocked by it
            Err(SecretUpgradeError::UnreadableSecret(local_id)) => {
                info!(
                    "Cloud wallet secret not added: local wallet id={local_id} holds an unreadable secret, restoring as new"
                );
                backup.restore_new()
            }

            Err(error) => {
                secret_upgrade_fallback("add secret to local wallet", error)?;
                backup.restore_new()
            }
        }
    }
}

/// Adds the labels `entry` holds for items the local wallet `wallet` has none for
///
/// A wallet that gained a secret uploads next, replacing any backup record under its id with
/// its own labels, so labels only that record held would otherwise be lost; labels the wallet
/// already has stay, since they may be newer edits made on this device
///
/// The secret is already added by then, so a failure here is a warning, never an error
fn add_missing_labels(entry: &WalletEntry, wallet: &WalletMetadata) -> Option<LabelRestoreWarning> {
    let warning = match decode_cloud_labels_jsonl(entry) {
        Ok(labels_jsonl) => {
            restore_wallet_labels(
                &wallet.id,
                &wallet.name,
                labels_jsonl.as_deref(),
                LabelRestoreBehavior::AddMissingToExistingWallet,
            )
            .warning
        }
        Err(error) => {
            Some(LabelRestoreWarning { wallet_name: wallet.name.clone(), error: error.to_string() })
        }
    };

    if let Some(warning) = &warning {
        warn!("Failed to add backup labels to upgraded wallet: {}", warning.error);
    }

    warning
}

/// Whether adding a secret to a matching local wallet failing with `error` leaves the backup to
/// restore as its own wallet, which `Ok` means
///
/// A local wallet whose data can't be compared never keeps the backup's secret in the cloud, so
/// the backup restores as its own wallet, unless the keychain can't be read at all, when nothing
/// can be written until it can
fn secret_upgrade_fallback(
    context: &str,
    error: SecretUpgradeError,
) -> Result<(), CloudBackupError> {
    match error {
        SecretUpgradeError::Keychain(KeychainError::Read(_)) => {
            warn!("Cloud wallet not added, the keychain is unreadable: {context}");
            Err(CloudBackupError::LocalKeychainUnavailable)
        }
        SecretUpgradeError::Identity(_) => {
            info!("Cloud wallet not added, the local wallet can't be compared: {error}");
            Ok(())
        }
        error => Err(CloudBackupError::internal_context(context, error)),
    }
}

/// Keep an unreadable keychain typed so the reader learns that unlocking and retrying can work
fn cloud_restore_error(context: &str, error: CloudRestoreError) -> CloudBackupError {
    match error {
        CloudRestoreError::LocalKeychainUnavailable => CloudBackupError::LocalKeychainUnavailable,
        CloudRestoreError::Backup(error) => {
            CloudBackupError::Internal(CloudBackupInternalError::context(context, error))
        }
    }
}

impl DownloadedWalletBackup {
    /// Plan against an empty device and try the import without opening local storage
    pub(crate) fn check_startup_restore(&self) -> Result<(), CloudBackupError> {
        self.plan_restore(&LocalWalletIdentities::default())?;
        crate::backup::import::check_startup_import(&self.metadata, &self.restore_model()?)
            .map_err(|error| CloudBackupError::internal_context("prepare startup restore", error))
    }

    /// Restores a cloud-only record against the current local wallets, adding its secret to a
    /// matching local wallet that lacks it
    ///
    /// `local_wallets` must be read after the download, since a local wallet can be deleted or
    /// added while it waits
    pub(crate) fn restore_cloud_only(
        &self,
        local_wallets: &LocalWalletIdentities,
    ) -> Result<WalletRestoreOutcome, CloudBackupError> {
        self.plan_restore(local_wallets)?.commit(None)
    }

    /// What restoring this backup against `local_wallets` would write
    ///
    /// A seed backup is a duplicate only of a wallet that holds the seed. A local watch-only or
    /// cold wallet shares a secret backup's identity without holding its secret, so skipping the
    /// backup as a duplicate would leave the only copy of that secret in the cloud: the secret is
    /// added to the one local wallet with the backup's exact identity, or the backup restores as
    /// its own wallet
    pub(crate) fn plan_restore(
        &self,
        local_wallets: &LocalWalletIdentities,
    ) -> Result<WalletRestorePlan<'_>, CloudBackupError> {
        let (identity_key, identity_error) = self.identity_key();

        // the wallet id comes from decrypted backup content, so these logs leave it out
        match local_wallets.coverage(&identity_key, self.recovery_material()) {
            NamedWalletCoverage::Covered(covered_by) => {
                info!("Cloud wallet is already on this device");
                return Ok(WalletRestorePlan::AlreadyOnDevice { covered_by });
            }
            NamedWalletCoverage::SecretMissing => {
                info!("Cloud wallet matches a local wallet without its secret, adding the secret");

                if let Some(upgrade) = self.find_secret_upgrade()? {
                    return Ok(WalletRestorePlan::AddSecret {
                        backup: self,
                        upgrade: Box::new(upgrade),
                    });
                }
            }
            NamedWalletCoverage::Absent => {
                info!("Cloud wallet has no local match, restoring as new");
            }
        }

        if let Some(error) = identity_error {
            return Err(error);
        }

        Ok(WalletRestorePlan::RestoreNew { backup: self })
    }

    /// How much of this backup the local wallets in `identities` already hold
    pub(crate) fn local_coverage(&self, identities: &LocalWalletIdentities) -> NamedWalletCoverage {
        let (identity_key, _) = self.identity_key();

        identities.coverage(&identity_key, self.recovery_material())
    }

    /// The key a restore matches against local wallets, plus the error that forced the fallback
    /// key when the backup's own public identity could not be read
    ///
    /// A secret backup keys on the master fingerprint of its secret, which is what a local wallet
    /// must hold to cover it, read from the secret when the record's metadata lacks it
    fn identity_key(&self) -> (WalletIdentityKey, Option<CloudBackupError>) {
        if let Some(secret_key) = self.secret_identity_key() {
            return (secret_key, None);
        }

        match self.duplicate_key() {
            Ok(identity_key) => (identity_key, None),
            Err(error) => (self.fallback_duplicate_key(), Some(error)),
        }
    }

    /// The hot-fingerprint key of this backup's secret, or `None` for a public-only backup
    fn secret_identity_key(&self) -> Option<WalletIdentityKey> {
        use crate::wallet_secret::WalletSecretExt as _;

        // a hot-typed record can hold no secret, and a secret is held whatever the type says
        if self.recovery_material() != BackupRecoveryMaterial::Secret {
            return None;
        }

        let metadata = &self.metadata;
        let fingerprint = match metadata.master_fingerprint.as_deref().copied() {
            Some(fingerprint) => fingerprint,

            // an unparseable secret also fails its restore, which then reports the error
            None => {
                let secret = self.signing_secret().ok().flatten()?;
                secret.xpub(metadata.network).fingerprint().into()
            }
        };

        Some(WalletIdentityKey::HotFingerprint {
            fingerprint,
            network: metadata.network,
            mode: metadata.wallet_mode,
        })
    }

    fn recovery_material(&self) -> BackupRecoveryMaterial {
        match convert_cloud_secret(&self.entry.secret) {
            LocalWalletSecret::Mnemonic(_) | LocalWalletSecret::Xprv(_) => {
                BackupRecoveryMaterial::Secret
            }
            _ => BackupRecoveryMaterial::PublicOnly,
        }
    }

    /// The backup's signing secret, or `None` for a public-only backup
    fn signing_secret(&self) -> Result<Option<KeychainWalletSecret>, CloudBackupError> {
        let secret = match &convert_cloud_secret(&self.entry.secret) {
            LocalWalletSecret::Mnemonic(words) => {
                let mnemonic = bip39::Mnemonic::from_str(words).map_err(|source| {
                    CloudBackupError::internal_context("invalid mnemonic", source)
                })?;

                KeychainWalletSecret::Mnemonic(mnemonic)
            }
            LocalWalletSecret::Xprv(value) => {
                let xpriv = WalletXprv::parse(value.as_str()).map_err_prefix(
                    "invalid extended private key",
                    CloudBackupInternalError::from,
                )?;

                KeychainWalletSecret::Xpriv(xpriv)
            }
            _ => return Ok(None),
        };

        Ok(Some(secret))
    }

    /// The upgrade that adds this backup's secret to the local wallet with its exact public
    /// identity
    ///
    /// Returns `None` when no single local wallet has that identity, such as another account
    /// under the same fingerprint, so the backup restores as a new wallet
    ///
    /// The upgrade writes only to the existing wallet and rolls itself back on failure, so it
    /// needs no restore journal for the backup's own wallet ID
    fn find_secret_upgrade(&self) -> Result<Option<ExistingWalletSecretUpgrade>, CloudBackupError> {
        let Some(secret) = self.signing_secret()? else {
            info!("Cloud wallet has no signing secret, restoring as new");
            return Ok(None);
        };

        let metadata = &self.metadata;
        let scope = SecretUpgradeScope::CloudBackup { address_type: metadata.address_type };
        let found = ExistingWalletSecretUpgrade::find(
            &Database::global(),
            Keychain::global(),
            &secret,
            metadata.network,
            metadata.wallet_mode,
            scope,
        );

        match found {
            Ok(Some(upgrade)) => Ok(Some(upgrade)),
            Ok(None) => {
                info!("Cloud wallet has no single local wallet to upgrade, restoring as new");
                Ok(None)
            }

            // several local wallets share this identity, such as one seed watched under two
            // address types, so the seed restores as its own hot wallet instead of being stuck
            Err(SecretUpgradeError::IdentityCollision) => {
                info!("Cloud wallet matches several local wallets, restoring as new");
                Ok(None)
            }

            Err(error) => {
                secret_upgrade_fallback("find wallet for secret", error)?;
                Ok(None)
            }
        }
    }

    /// Restores the backup as its own new wallet
    fn restore_new(&self) -> Result<WalletRestoreOutcome, CloudBackupError> {
        let (wallet, labels_warning) = self.restore()?;
        Ok(WalletRestoreOutcome::Restored { wallet, location: self.location, labels_warning })
    }

    /// The backup's public keys alone, which is all its identity keys read
    fn public_backup_model(&self) -> WalletBackup {
        WalletBackup {
            metadata: self.entry.metadata.clone(),
            secret: WalletSecret::None,
            descriptors: descriptor_pair_from_cloud(&self.entry.descriptors),
            xpub: self.entry.xpub.clone(),
            labels_jsonl: None,
        }
    }

    fn duplicate_key(&self) -> Result<WalletIdentityKey, CloudBackupError> {
        identity_key_for_backup(&self.metadata, &self.public_backup_model()).map_err(|source| {
            CloudBackupError::internal_context("cloud wallet duplicate identity", source)
        })
    }

    fn fallback_duplicate_key(&self) -> WalletIdentityKey {
        fallback_identity_key_for_backup(&self.metadata)
    }

    fn restore_model(&self) -> Result<WalletBackup, CloudBackupError> {
        Ok(WalletBackup {
            metadata: self.entry.metadata.clone(),
            secret: convert_cloud_secret(&self.entry.secret),
            descriptors: descriptor_pair_from_cloud(&self.entry.descriptors),
            xpub: self.entry.xpub.clone(),
            labels_jsonl: decode_cloud_labels_jsonl(&self.entry)?,
        })
    }

    /// Restores the backup as a new local wallet, returning it with any label import warning
    ///
    /// The wallet lands under a new wallet id when local data holds the backup's id, so labels
    /// and every later step use the restored wallet's id, never the backup's
    fn restore(
        &self,
    ) -> Result<(CloudRestoredWallet, Option<LabelRestoreWarning>), CloudBackupError> {
        let backup_model = self.restore_model()?;

        let wallet = match self.signing_secret()? {
            Some(KeychainWalletSecret::Mnemonic(mnemonic)) => {
                crate::backup::import::restore_cloud_mnemonic_wallet(&self.metadata, mnemonic)
                    .map_err(|error| cloud_restore_error("restore mnemonic wallet", error))?
            }
            Some(KeychainWalletSecret::Xpriv(xpriv)) => {
                crate::backup::import::restore_cloud_xpriv_wallet(&self.metadata, xpriv).map_err(
                    |error| cloud_restore_error("restore extended-private-key wallet", error),
                )?
            }
            None => crate::backup::import::restore_cloud_descriptor_wallet(
                &self.metadata,
                &backup_model,
            )
            .map_err(|error| cloud_restore_error("restore descriptor wallet", error))?,
        };

        let restored = wallet.metadata();
        let labels_outcome = restore_wallet_labels(
            &restored.id,
            &restored.name,
            backup_model.labels_jsonl.as_deref(),
            LabelRestoreBehavior::PreserveCloudBackupClean,
        );
        if let Some(warning) = &labels_outcome.warning {
            warn!("Failed to restore labels for restored wallet: {}", warning.error);
        }

        Ok((wallet, labels_outcome.warning))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cove_cspp::backup_data::WalletSecret;
    use cove_device::keychain::Keychain;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::wallet::metadata::WalletMetadata;

    fn test_keychain() -> &'static Keychain {
        crate::test_support::init_test_keychain();
        Keychain::global()
    }

    fn public_descriptors(account: u32) -> cove_cspp::backup_data::DescriptorPair {
        let xpub = "xpub6CiKnWv7PPyyeb4kCwK4fidKqVjPfD9TP6MiXnzBVGZYNanNdY3mMvywcrdDc6wK82jyBSd95vsk26QujnJWPrSaPfYeyW7NyX37HHGtfQM";

        cove_cspp::backup_data::DescriptorPair {
            external: format!("wpkh([817e7be0/84h/0h/{account}h]{xpub}/0/*)"),
            internal: format!("wpkh([817e7be0/84h/0h/{account}h]{xpub}/1/*)"),
        }
    }

    fn public_metadata(name: &str) -> WalletMetadata {
        let mut metadata = WalletMetadata::preview_new();
        metadata.name = name.to_string();
        metadata.wallet_type = crate::wallet::metadata::WalletType::Cold;
        metadata.master_fingerprint =
            Some(Arc::new(crate::wallet::fingerprint::Fingerprint::from(
                bdk_wallet::bitcoin::bip32::Fingerprint::from_str("817e7be0").unwrap(),
            )));
        metadata
    }

    fn test_wallet_entry(metadata: &WalletMetadata) -> WalletEntry {
        WalletEntry {
            wallet_id: metadata.id.to_string(),
            secret: WalletSecret::WatchOnly,
            metadata: serde_json::to_value(metadata).unwrap(),
            descriptors: None,
            xpub: None,
            wallet_mode: cove_cspp::backup_data::WalletMode::Main,
            labels_zstd_jsonl: None,
            labels_count: 0,
            labels_hash: None,
            labels_uncompressed_size: None,
            content_revision_hash: "test-revision".into(),
            updated_at: 42,
        }
    }

    fn test_public_wallet(metadata: &WalletMetadata, account: u32) -> DownloadedWalletBackup {
        let mut entry = test_wallet_entry(metadata);
        entry.descriptors = Some(public_descriptors(account));

        DownloadedWalletBackup {
            location: WalletRecordLocation::Canonical,
            metadata: metadata.clone(),
            entry,
        }
    }

    fn test_invalid_public_wallet(metadata: &WalletMetadata) -> DownloadedWalletBackup {
        let mut entry = test_wallet_entry(metadata);
        entry.descriptors = Some(cove_cspp::backup_data::DescriptorPair {
            external: "not a descriptor".to_string(),
            internal: "also not a descriptor".to_string(),
        });

        DownloadedWalletBackup {
            location: WalletRecordLocation::Canonical,
            metadata: metadata.clone(),
            entry,
        }
    }

    #[test]
    fn startup_accepts_a_watch_only_copy_with_hot_wallet_metadata() {
        let mut metadata = public_metadata("watch only");
        metadata.wallet_type = crate::wallet::metadata::WalletType::Hot;
        let mut wallet = test_public_wallet(&metadata, 0);
        wallet.check_startup_restore().expect("watch-only descriptors can restore");
        assert_eq!(wallet.recovery_material(), BackupRecoveryMaterial::PublicOnly);

        wallet.entry.descriptors = None;
        assert!(wallet.check_startup_restore().is_err());
    }

    #[test]
    fn startup_requires_importable_public_keys_and_readable_labels() {
        let metadata = public_metadata("cold wallet");
        let mut wallet = test_public_wallet(&metadata, 0);
        wallet.check_startup_restore().expect("valid public descriptors");

        wallet.entry.labels_zstd_jsonl = Some(vec![1, 2, 3]);
        assert!(wallet.check_startup_restore().is_err());
        wallet.entry.labels_zstd_jsonl = None;

        wallet.entry.xpub = Some("invalid xpub".into());
        assert!(wallet.check_startup_restore().is_err());
        wallet.entry.xpub = None;

        wallet.entry.descriptors = None;
        assert!(wallet.check_startup_restore().is_err());
    }

    #[test]
    fn decrypt_entry_round_trips_encrypted_wallet_entry() {
        let metadata = WalletMetadata::preview_new();
        let entry = test_wallet_entry(&metadata);
        let critical_key = [7; 32];
        let encrypted =
            cove_cspp::wallet_crypto::encrypt_wallet_entry(&entry, &critical_key).unwrap();
        let reader = WalletBackupReader {
            cloud: None,
            namespace: "test-namespace".into(),
            read_key: Zeroizing::new(critical_key).into(),
        };

        let decrypted = reader.decrypt_entry(&encrypted).unwrap();

        assert_eq!(decrypted.wallet_id, entry.wallet_id);
        assert_eq!(decrypted.content_revision_hash, entry.content_revision_hash);
    }

    /// A session over local wallets that each hold one of `keys`, counting the wallets it writes
    fn session_with(
        keys: impl IntoIterator<Item = WalletIdentityKey>,
    ) -> (WalletRestoreSession<'static>, Arc<AtomicUsize>) {
        let mut local_wallets = LocalWalletIdentities::default();
        for (index, key) in keys.into_iter().enumerate() {
            let wallet = CoveringWallet {
                id: WalletId::from(format!("local-wallet-{index}")),
                name: format!("Local wallet {index}"),
            };
            local_wallets.insert(wallet, key);
        }

        let committed = Arc::new(AtomicUsize::new(0));
        let counter = committed.clone();
        let session = WalletRestoreSession::new(local_wallets, move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        });

        (session, committed)
    }

    #[test]
    fn restore_session_skips_duplicate_wallet() {
        let metadata = public_metadata("Existing account 0");
        let wallet = test_public_wallet(&metadata, 0);
        let (mut session, committed) = session_with([wallet.duplicate_key().unwrap()]);

        let outcome = session.restore(&wallet).unwrap();

        assert!(matches!(outcome, WalletRestoreOutcome::AlreadyOnDevice { .. }), "{outcome:?}");
        assert_eq!(committed.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn restore_session_skips_duplicate_wallet_with_invalid_public_identity() {
        let metadata = public_metadata("Existing malformed public wallet");
        let wallet = test_invalid_public_wallet(&metadata);
        let (mut session, committed) = session_with([wallet.fallback_duplicate_key()]);

        let outcome = session.restore(&wallet).unwrap();

        assert!(matches!(outcome, WalletRestoreOutcome::AlreadyOnDevice { .. }), "{outcome:?}");
        assert_eq!(committed.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn restore_session_does_not_skip_same_fingerprint_different_cloud_identity() {
        let existing_metadata = public_metadata("Existing account 0");
        let existing_wallet = test_public_wallet(&existing_metadata, 0);
        let incoming_metadata = public_metadata("Incoming account 1");
        let incoming_wallet = test_public_wallet(&incoming_metadata, 1);
        let (session, _) = session_with([existing_wallet.duplicate_key().unwrap()]);

        assert_eq!(session.coverage_of(&incoming_wallet), NamedWalletCoverage::Absent);
    }

    #[test]
    fn restore_session_tracks_restored_wallet_identity() {
        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::database::test_support::init_test_database();
        test_keychain();

        let metadata = WalletMetadata::preview_new();
        let mut entry = test_wallet_entry(&metadata);
        entry.xpub = Some(
            "xpub6CiKnWv7PPyyeb4kCwK4fidKqVjPfD9TP6MiXnzBVGZYNanNdY3mMvywcrdDc6wK82jyBSd95vsk26QujnJWPrSaPfYeyW7NyX37HHGtfQM"
                .into(),
        );
        let wallet =
            DownloadedWalletBackup { location: WalletRecordLocation::Canonical, metadata, entry };
        let (mut session, committed) = session_with([]);

        let first_outcome = session.restore(&wallet).unwrap();
        let second_outcome = session.restore(&wallet).unwrap();

        assert!(matches!(
            first_outcome,
            WalletRestoreOutcome::Restored { labels_warning: None, .. }
        ));
        assert!(
            matches!(second_outcome, WalletRestoreOutcome::AlreadyOnDevice { .. }),
            "{second_outcome:?}"
        );
        assert_eq!(committed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn legacy_wallet_summary_omits_missing_updated_at() {
        let metadata = WalletMetadata::preview_new();
        let mut entry = test_wallet_entry(&metadata);
        entry.updated_at = 0;

        let summary = RemoteWalletBackupSummary::from_entry(&entry);

        assert_eq!(summary.updated_at, None);
    }

    // regression for #988: a restored master key is stored for the wallet's network, not in the
    // form the backup carried
    #[test]
    fn cloud_restore_stores_master_key_in_wallet_network_form() {
        use bdk_wallet::bitcoin::{NetworkKind, bip32::Xpriv};
        use cove_types::Network;

        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::database::test_support::delete_database();
        test_keychain();
        crate::test_support::shared_mock_keychain().reset();

        let cases = [
            (Network::Bitcoin, NetworkKind::Test, "xprv", 71),
            (Network::Signet, NetworkKind::Main, "tprv", 72),
        ];

        for (network, key_network, expected_prefix, seed) in cases {
            let xpriv = Xpriv::new_master(key_network, &[seed; 32]).unwrap();
            let mut metadata = WalletMetadata::preview_new();
            metadata.name = format!("Cloud xprv wallet {seed}");
            metadata.network = network;
            metadata.wallet_type = crate::wallet::metadata::WalletType::Hot;
            metadata.master_fingerprint = None;

            let mut entry = test_wallet_entry(&metadata);
            entry.secret = WalletSecret::Xprv(xpriv.to_string());
            let wallet = DownloadedWalletBackup {
                location: WalletRecordLocation::Canonical,
                metadata: metadata.clone(),
                entry,
            };
            let (mut session, _) = session_with([]);

            let outcome = session.restore(&wallet).unwrap();
            assert!(matches!(outcome, WalletRestoreOutcome::Restored { labels_warning: None, .. }));

            let stored = Keychain::global().get_wallet_secret(&metadata.id).unwrap().unwrap();
            let stored = stored.as_xprv().unwrap();

            assert!(stored.expose().starts_with(expected_prefix), "{network:?}");
            assert_eq!(stored.to_xpriv().private_key, xpriv.private_key);
            assert_eq!(stored.to_xpriv().chain_code, xpriv.chain_code);
        }
    }

    // regression for #987: a wallet switched to wrapped segwit before that type had an origin
    // format kept its native segwit origin, and its backup carries it. The restored wallet gets
    // its BIP-49 origin when it first loads
    #[test]
    fn restored_wrapped_segwit_wallet_with_a_stale_origin_is_repaired_on_first_load() {
        use cove_types::Network;

        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::test_support::ensure_tokio_runtime();
        crate::database::test_support::delete_database();
        crate::app::reconcile::test_support::init_noop_updater();
        crate::test_support::init_test_keychain();
        crate::test_support::shared_mock_keychain().reset();
        Database::global().global_config.set_selected_network(Network::Bitcoin).unwrap();
        Database::global().global_config.set_main_mode().unwrap();

        let mut metadata = WalletMetadata::preview_new();
        metadata.name = "Switched to wrapped segwit".to_string();
        metadata.network = Network::Bitcoin;
        metadata.wallet_type = crate::wallet::metadata::WalletType::Hot;
        metadata.address_type = crate::wallet::WalletAddressType::WrappedSegwit;
        metadata.origin = Some("wpkh([73c5da0a/84'/0'/0'])".to_string());
        metadata.master_fingerprint = None;

        let mut entry = test_wallet_entry(&metadata);
        entry.secret = WalletSecret::Mnemonic(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about"
                .to_string(),
        );
        let wallet = DownloadedWalletBackup {
            location: WalletRecordLocation::Canonical,
            metadata: metadata.clone(),
            entry,
        };
        let (mut session, _) = session_with([]);

        let outcome = session.restore(&wallet).unwrap();
        assert!(matches!(outcome, WalletRestoreOutcome::Restored { labels_warning: None, .. }));

        let loaded = crate::wallet::Wallet::load_for_test(metadata.id.clone())
            .map(|_| ())
            .map_err(|error| error.to_string());
        let stored = Database::global()
            .wallets
            .get(&metadata.id, metadata.network, metadata.wallet_mode)
            .unwrap()
            .and_then(|stored| stored.origin);
        crate::wallet::test_support::remove_wallet(&metadata.id);

        loaded.expect("the restored wallet loads");
        assert_eq!(stored.as_deref(), Some("sh(wpkh([73c5da0a/49'/0'/0']))"));
    }

    // the abbreviated origin cannot carry a Taproot script tree's keys, so loading a restored
    // script-tree wallet must keep the complete origin its backup carries
    #[test]
    fn restored_taproot_script_tree_wallet_keeps_its_origin_on_load() {
        use cove_types::Network;

        let _guard = crate::test_support::global_state_test_lock().blocking_lock();
        crate::test_support::ensure_tokio_runtime();
        crate::database::test_support::delete_database();
        crate::app::reconcile::test_support::init_noop_updater();
        crate::test_support::init_test_keychain();
        crate::test_support::shared_mock_keychain().reset();
        Database::global().global_config.set_selected_network(Network::Bitcoin).unwrap();
        Database::global().global_config.set_main_mode().unwrap();

        let complete_origin = "tr([817e7be0/86'/0'/0'],pk([817e7be0/86'/0'/1']))";
        let mut metadata = public_metadata("Taproot script tree");
        metadata.origin = Some(complete_origin.to_string());

        let internal_key = "[817e7be0/86h/0h/0h]xpub6CiKnWv7PPyyeb4kCwK4fidKqVjPfD9TP6MiXnzBVGZYNanNdY3mMvywcrdDc6wK82jyBSd95vsk26QujnJWPrSaPfYeyW7NyX37HHGtfQM";
        let leaf_key = "[817e7be0/86h/0h/1h]xpub6CCKAvUTNursEnaJ8k1d27LfqEUzeAx2N9wFqYE3W1xh7nqgJEBEbLSSmohwDxzsSvcsYqiQqFzRvta65Njbe5o84bF5YXHFqfSH2Dkhonm";
        let mut entry = test_wallet_entry(&metadata);
        entry.descriptors = Some(cove_cspp::backup_data::DescriptorPair {
            external: format!("tr({internal_key}/0/*,pk({leaf_key}/0/*))"),
            internal: format!("tr({internal_key}/1/*,pk({leaf_key}/1/*))"),
        });
        let wallet = DownloadedWalletBackup {
            location: WalletRecordLocation::Canonical,
            metadata: metadata.clone(),
            entry,
        };
        let (mut session, _) = session_with([]);

        let outcome = session.restore(&wallet).unwrap();
        assert!(matches!(outcome, WalletRestoreOutcome::Restored { labels_warning: None, .. }));

        let loaded = crate::wallet::Wallet::load_for_test(metadata.id.clone())
            .map(|_| ())
            .map_err(|error| error.to_string());
        let stored = Database::global()
            .wallets
            .get(&metadata.id, metadata.network, metadata.wallet_mode)
            .unwrap()
            .and_then(|stored| stored.origin);
        crate::wallet::test_support::remove_wallet(&metadata.id);

        loaded.expect("the restored wallet loads");
        assert_eq!(stored.as_deref(), Some(complete_origin));
    }
}
