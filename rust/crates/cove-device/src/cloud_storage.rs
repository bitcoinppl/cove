use std::sync::Arc;

use cove_cspp::backup_data::{EncryptedMasterKeyBackup, MasterKeyBackupVersion, remote_layout};
use once_cell::sync::OnceCell;
use tracing::warn;

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Error, thiserror::Error)]
#[uniffi::export(Display)]
pub enum CloudStorageError {
    #[error("authorization required: {0}")]
    AuthorizationRequired(String),

    /// The provider account Cloud Backup is bound to is no longer on this device, such as a
    /// Google account the user removed; authorizing it again can't succeed, only switching can
    #[error("account unavailable: {0}")]
    AccountUnavailable(String),

    #[error("not available: {0}")]
    NotAvailable(String),

    #[error("offline: {0}")]
    Offline(String),

    #[error("provider sync pending: {0}")]
    SyncPending(String),

    #[error("upload failed: {0}")]
    UploadFailed(String),

    #[error("download failed: {0}")]
    DownloadFailed(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("quota exceeded")]
    QuotaExceeded,

    #[error("invalid namespace: {0}")]
    InvalidNamespace(String),
}

impl CloudStorageError {
    /// Whether the provider is waiting on the user's account before any cloud call can succeed:
    /// either authorization or, when the bound account is gone, a switch to another account
    pub fn requires_account_action(&self) -> bool {
        matches!(self, Self::AuthorizationRequired(_) | Self::AccountUnavailable(_))
    }
}

#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum CloudAccessPolicy {
    ConsentAllowed,
    Silent,
}

/// Provider state for one cloud backup blob
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum CloudBackupUploadStatus {
    /// The blob exists and the provider reports it fully uploaded
    Uploaded,
    /// The blob exists but has not reached the provider's uploaded state
    Pending,
    /// No blob exists at any supported location
    NotFound,
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum CloudSyncHealth {
    Unknown,
    AllUploaded,
    Uploading,
    Failed(String),
    NoFiles,
    AuthorizationRequired(String),
    /// The bound provider account is no longer on this device; only switching accounts fixes it
    AccountUnavailable(String),
    Unavailable,
}

impl CloudSyncHealth {
    /// Whether the provider is waiting on the user's account, see
    /// [`CloudStorageError::requires_account_action`]
    pub fn requires_account_action(&self) -> bool {
        matches!(self, Self::AuthorizationRequired(_) | Self::AccountUnavailable(_))
    }
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Record)]
pub struct RemoteBackupLocation {
    pub relative_path: String,
}

impl From<String> for RemoteBackupLocation {
    fn from(relative_path: String) -> Self {
        Self { relative_path }
    }
}

/// Fast provider inventory that may still require an authoritative follow-up
#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Record)]
pub struct CloudStorageInventorySnapshot {
    pub names: Vec<String>,
    pub is_complete: bool,
}

#[uniffi::export(callback_interface)]
#[async_trait::async_trait]
pub trait CloudStorageAccess: Send + Sync + std::fmt::Debug + 'static {
    async fn upload_master_key_backup(
        &self,
        namespace: String,
        location: RemoteBackupLocation,
        data: Vec<u8>,
        policy: CloudAccessPolicy,
    ) -> Result<(), CloudStorageError>;

    async fn upload_wallet_backup(
        &self,
        namespace: String,
        record_id: String,
        location: RemoteBackupLocation,
        data: Vec<u8>,
        policy: CloudAccessPolicy,
    ) -> Result<(), CloudStorageError>;

    async fn download_master_key_backup(
        &self,
        namespace: String,
        locations: Vec<RemoteBackupLocation>,
        policy: CloudAccessPolicy,
    ) -> Result<Vec<u8>, CloudStorageError>;

    async fn download_wallet_backup(
        &self,
        namespace: String,
        record_id: String,
        locations: Vec<RemoteBackupLocation>,
        policy: CloudAccessPolicy,
    ) -> Result<Vec<u8>, CloudStorageError>;

    async fn delete_wallet_backup(
        &self,
        namespace: String,
        record_id: String,
        locations: Vec<RemoteBackupLocation>,
        policy: CloudAccessPolicy,
    ) -> Result<(), CloudStorageError>;

    async fn delete_namespace(
        &self,
        namespace: String,
        policy: CloudAccessPolicy,
    ) -> Result<(), CloudStorageError>;

    /// List all namespace IDs (subdirectories of cspp-namespaces/)
    async fn list_namespaces(
        &self,
        policy: CloudAccessPolicy,
    ) -> Result<Vec<String>, CloudStorageError>;

    /// List wallet backup file names for a namespace and access policy
    async fn list_wallet_files(
        &self,
        namespace: String,
        policy: CloudAccessPolicy,
    ) -> Result<Vec<String>, CloudStorageError>;

    /// List wallet backup names without waiting for provider reconciliation
    async fn list_wallet_files_snapshot(
        &self,
        namespace: String,
        policy: CloudAccessPolicy,
    ) -> Result<CloudStorageInventorySnapshot, CloudStorageError>;

    /// Return the provider state for a cloud backup blob
    async fn is_backup_uploaded(
        &self,
        namespace: String,
        record_id: String,
        locations: Vec<RemoteBackupLocation>,
        policy: CloudAccessPolicy,
    ) -> Result<CloudBackupUploadStatus, CloudStorageError>;

    async fn overall_sync_health(&self, policy: CloudAccessPolicy) -> CloudSyncHealth;
}

static REF: OnceCell<CloudStorage> = OnceCell::new();

#[derive(Debug, Clone, uniffi::Object)]
pub struct CloudStorage(Arc<Box<dyn CloudStorageAccess>>);

#[derive(Debug, Clone)]
pub struct CloudStorageClient(CloudStorage, CloudAccessPolicy);

impl CloudStorage {
    /// Whether the process has installed a cloud storage backend
    pub fn is_initialized() -> bool {
        REF.get().is_some()
    }

    /// The process cloud storage, if the platform has installed one
    pub fn try_global() -> Option<&'static Self> {
        REF.get()
    }

    pub fn global() -> &'static Self {
        Self::try_global().expect("cloud storage is not initialized")
    }

    pub fn global_explicit_client() -> CloudStorageClient {
        Self::global().client(CloudAccessPolicy::ConsentAllowed)
    }

    pub fn global_silent_client() -> CloudStorageClient {
        Self::global().client(CloudAccessPolicy::Silent)
    }

    fn client(&self, policy: CloudAccessPolicy) -> CloudStorageClient {
        CloudStorageClient(self.clone(), policy)
    }
}

#[uniffi::export]
impl CloudStorage {
    #[uniffi::constructor]
    pub fn new(cloud_storage: Box<dyn CloudStorageAccess>) -> Self {
        if let Some(me) = REF.get() {
            warn!("cloud storage is already initialized");
            return me.clone();
        }

        let me = Self(Arc::new(cloud_storage));
        REF.set(me).expect("failed to set cloud storage");

        Self::global().clone()
    }

    /// Check if any cloud backup namespaces exist
    // runtime-free: awaits only the platform's CloudStorageAccess callbacks
    pub async fn has_any_cloud_backup(
        &self,
        policy: CloudAccessPolicy,
    ) -> Result<bool, CloudStorageError> {
        Ok(!self.client(policy).list_namespaces().await?.is_empty())
    }

    /// Check if any namespace has a structurally valid master key backup
    // runtime-free: awaits only the platform's CloudStorageAccess callbacks
    pub async fn has_restorable_cloud_backup(
        &self,
        policy: CloudAccessPolicy,
    ) -> Result<bool, CloudStorageError> {
        self.client(policy).has_restorable_cloud_backup().await
    }
}

impl CloudStorageClient {
    pub async fn upload_master_key_backup(
        &self,
        namespace: String,
        data: Vec<u8>,
    ) -> Result<(), CloudStorageError> {
        validate_cloud_backup_namespace_id(&namespace)?;

        self.0
            .0
            .upload_master_key_backup(
                namespace,
                remote_layout::master_key_upload_location().into(),
                data,
                self.1,
            )
            .await
    }

    pub async fn upload_wallet_backup(
        &self,
        namespace: String,
        record_id: String,
        data: Vec<u8>,
    ) -> Result<(), CloudStorageError> {
        validate_cloud_backup_namespace_id(&namespace)?;

        let location = remote_layout::wallet_upload_location(&record_id).into();

        self.0.0.upload_wallet_backup(namespace, record_id, location, data, self.1).await
    }

    pub async fn download_master_key_backup(
        &self,
        namespace: String,
    ) -> Result<Vec<u8>, CloudStorageError> {
        validate_cloud_backup_namespace_id(&namespace)?;

        self.0
            .0
            .download_master_key_backup(
                namespace,
                locations(remote_layout::master_key_read_locations()),
                self.1,
            )
            .await
    }

    pub async fn download_wallet_backup(
        &self,
        namespace: String,
        record_id: String,
    ) -> Result<Vec<u8>, CloudStorageError> {
        validate_cloud_backup_namespace_id(&namespace)?;

        let read_locations = locations(remote_layout::wallet_read_locations(&record_id));

        self.0.0.download_wallet_backup(namespace, record_id, read_locations, self.1).await
    }

    pub async fn delete_wallet_backup(
        &self,
        namespace: String,
        record_id: String,
    ) -> Result<(), CloudStorageError> {
        validate_cloud_backup_namespace_id(&namespace)?;

        let delete_locations = locations(remote_layout::locations_for_record_id(&record_id));

        self.0.0.delete_wallet_backup(namespace, record_id, delete_locations, self.1).await
    }

    pub async fn delete_namespace(&self, namespace: String) -> Result<(), CloudStorageError> {
        validate_cloud_backup_namespace_id(&namespace)?;

        self.0.0.delete_namespace(namespace, self.1).await
    }

    pub async fn list_namespaces(&self) -> Result<Vec<String>, CloudStorageError> {
        let mut namespaces = self.0.0.list_namespaces(self.1).await?;
        let original_count = namespaces.len();
        namespaces.retain(|namespace| is_valid_cloud_backup_namespace_id(namespace));

        let invalid_count = original_count - namespaces.len();
        if invalid_count > 0 {
            warn!(
                "Cloud storage returned {invalid_count} invalid cloud backup namespace folder(s); ignoring them"
            );
        }

        Ok(namespaces)
    }

    pub async fn list_wallet_files(
        &self,
        namespace: String,
    ) -> Result<Vec<String>, CloudStorageError> {
        validate_cloud_backup_namespace_id(&namespace)?;

        self.0.0.list_wallet_files(namespace, self.1).await
    }

    pub async fn list_wallet_backups_snapshot(
        &self,
        namespace: String,
    ) -> Result<CloudStorageInventorySnapshot, CloudStorageError> {
        validate_cloud_backup_namespace_id(&namespace)?;

        let snapshot = self.0.0.list_wallet_files_snapshot(namespace, self.1).await?;

        Ok(CloudStorageInventorySnapshot {
            names: remote_layout::dedupe_wallet_record_ids(
                snapshot.names.iter().map(String::as_str),
            ),
            is_complete: snapshot.is_complete,
        })
    }

    pub async fn is_backup_uploaded(
        &self,
        namespace: String,
        record_id: String,
    ) -> Result<CloudBackupUploadStatus, CloudStorageError> {
        validate_cloud_backup_namespace_id(&namespace)?;

        let upload_locations = locations(remote_layout::locations_for_record_id(&record_id));

        self.0.0.is_backup_uploaded(namespace, record_id, upload_locations, self.1).await
    }

    /// The provider state of the copy this app writes for `record_id`, ignoring a legacy copy
    ///
    /// The provider reports a record uploaded once any of its copies is, so an uploaded legacy
    /// copy would vouch for a new upload still staged on this device. A check of an upload this
    /// build made asks only this, so a missing written copy uploads again instead of being judged
    /// by a legacy one
    pub async fn is_written_backup_uploaded(
        &self,
        namespace: String,
        record_id: String,
    ) -> Result<CloudBackupUploadStatus, CloudStorageError> {
        validate_cloud_backup_namespace_id(&namespace)?;

        let upload_location =
            locations(vec![remote_layout::upload_location_for_record_id(&record_id)]);

        self.0.0.is_backup_uploaded(namespace, record_id, upload_location, self.1).await
    }

    /// The provider state of the copy reads of `record_id` resolve to: the copy this app writes,
    /// or an older build's copy only when nothing is at the written location
    ///
    /// For a record this app may not have written, such as a master key wrapper an older build or
    /// another device wrote, which would otherwise never count as uploaded. The written copy is
    /// asked first, so a legacy copy never vouches for a new upload still staged on this device
    pub async fn is_current_backup_uploaded(
        &self,
        namespace: String,
        record_id: String,
    ) -> Result<CloudBackupUploadStatus, CloudStorageError> {
        let written = self.is_written_backup_uploaded(namespace.clone(), record_id.clone()).await?;
        if written != CloudBackupUploadStatus::NotFound {
            return Ok(written);
        }

        self.is_backup_uploaded(namespace, record_id).await
    }

    pub async fn overall_sync_health(&self) -> CloudSyncHealth {
        self.0.0.overall_sync_health(self.1).await
    }

    pub async fn list_wallet_backups(
        &self,
        namespace: String,
    ) -> Result<Vec<String>, CloudStorageError> {
        validate_cloud_backup_namespace_id(&namespace)?;

        let filenames = self.0.0.list_wallet_files(namespace, self.1).await?;
        Ok(remote_layout::dedupe_wallet_record_ids(filenames.iter().map(String::as_str)))
    }

    pub async fn has_any_cloud_backup(&self) -> Result<bool, CloudStorageError> {
        Ok(!self.list_namespaces().await?.is_empty())
    }

    pub async fn has_restorable_cloud_backup(&self) -> Result<bool, CloudStorageError> {
        let namespaces = self.list_namespaces().await?;
        let mut fallback_error = None;

        for namespace in namespaces {
            let master_json = match self.download_master_key_backup(namespace.clone()).await {
                Ok(master_json) => master_json,
                Err(CloudStorageError::NotFound(_)) => continue,
                Err(error) => {
                    fallback_error.get_or_insert(error);
                    continue;
                }
            };

            match validate_restorable_master_key_backup(&namespace, &master_json) {
                Ok(()) => return Ok(true),
                Err(error) => {
                    warn!(
                        "Cloud storage returned unreadable cloud backup master key; ignoring namespace"
                    );
                    fallback_error.get_or_insert(error);
                }
            }
        }

        if let Some(error) = fallback_error {
            return Err(error);
        }

        Ok(false)
    }
}

fn locations(relative_paths: Vec<String>) -> Vec<RemoteBackupLocation> {
    relative_paths.into_iter().map(RemoteBackupLocation::from).collect()
}

pub fn validate_cloud_backup_namespace_id(namespace: &str) -> Result<(), CloudStorageError> {
    if is_valid_cloud_backup_namespace_id(namespace) {
        return Ok(());
    }

    Err(CloudStorageError::InvalidNamespace("expected 32 lowercase hex characters".into()))
}

pub fn is_valid_cloud_backup_namespace_id(namespace: &str) -> bool {
    namespace.len() == 32 && namespace.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate_restorable_master_key_backup(
    namespace: &str,
    master_json: &[u8],
) -> Result<(), CloudStorageError> {
    let encrypted: EncryptedMasterKeyBackup = serde_json::from_slice(master_json)
        .map_err(|_| CloudStorageError::DownloadFailed("master key backup is unreadable".into()))?;

    encrypted.remote_metadata.normalized_master_key(namespace).map_err(|_| {
        CloudStorageError::DownloadFailed("master key backup metadata is invalid".into())
    })?;

    match encrypted.backup_version() {
        Ok(MasterKeyBackupVersion::V1) => Ok(()),
        Err(unsupported) => {
            let version = unsupported.0;
            Err(CloudStorageError::DownloadFailed(format!(
                "master key backup version {version} is not supported"
            )))
        }
    }
}

#[uniffi::export]
pub fn cloud_backup_locations_sync_health(
    namespace_locations: Vec<Vec<String>>,
) -> CloudSyncHealth {
    if namespace_locations
        .iter()
        .all(|locations| !remote_layout::has_backup_location(locations.iter().map(String::as_str)))
    {
        return CloudSyncHealth::NoFiles;
    }

    if namespace_locations.iter().all(|locations| {
        remote_layout::has_master_key_location(locations.iter().map(String::as_str))
    }) {
        return CloudSyncHealth::AllUploaded;
    }

    CloudSyncHealth::Failed("cloud backup is incomplete".into())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        future::Future,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        task::{Context, Poll, Waker},
    };

    use super::*;

    const VALID_NAMESPACE: &str = "0123456789abcdef0123456789abcdef";

    /// The wallet whose current backup copy the test storage reports staged on the device
    const STAGED_RECORD_WALLET_ID: &str = "wallet-staged";

    #[derive(Debug)]
    struct TestCloudStorage {
        expected_policy: CloudAccessPolicy,
        expected_policy_used: Arc<AtomicBool>,
        namespaces: Vec<String>,
        wallet_files: Option<Vec<String>>,
        master_key_backups: HashMap<String, Result<Vec<u8>, CloudStorageError>>,
    }

    #[async_trait::async_trait]
    impl CloudStorageAccess for TestCloudStorage {
        async fn upload_master_key_backup(
            &self,
            _namespace: String,
            _location: RemoteBackupLocation,
            _data: Vec<u8>,
            _policy: CloudAccessPolicy,
        ) -> Result<(), CloudStorageError> {
            panic!("unused in test")
        }

        async fn upload_wallet_backup(
            &self,
            _namespace: String,
            _record_id: String,
            _location: RemoteBackupLocation,
            _data: Vec<u8>,
            _policy: CloudAccessPolicy,
        ) -> Result<(), CloudStorageError> {
            panic!("unused in test")
        }

        async fn download_master_key_backup(
            &self,
            namespace: String,
            locations: Vec<RemoteBackupLocation>,
            policy: CloudAccessPolicy,
        ) -> Result<Vec<u8>, CloudStorageError> {
            if policy != self.expected_policy {
                panic!("unexpected cloud access policy")
            }

            let expected_locations =
                locations_from_strings(remote_layout::master_key_read_locations());
            assert_eq!(locations, expected_locations);

            self.master_key_backups
                .get(&namespace)
                .cloned()
                .unwrap_or_else(|| Err(CloudStorageError::NotFound("master key backup".into())))
        }

        async fn download_wallet_backup(
            &self,
            _namespace: String,
            _record_id: String,
            _locations: Vec<RemoteBackupLocation>,
            _policy: CloudAccessPolicy,
        ) -> Result<Vec<u8>, CloudStorageError> {
            panic!("unused in test")
        }

        async fn delete_wallet_backup(
            &self,
            _namespace: String,
            _record_id: String,
            _locations: Vec<RemoteBackupLocation>,
            _policy: CloudAccessPolicy,
        ) -> Result<(), CloudStorageError> {
            panic!("unused in test")
        }

        async fn delete_namespace(
            &self,
            _namespace: String,
            _policy: CloudAccessPolicy,
        ) -> Result<(), CloudStorageError> {
            panic!("unused in test")
        }

        async fn list_namespaces(
            &self,
            policy: CloudAccessPolicy,
        ) -> Result<Vec<String>, CloudStorageError> {
            if policy == self.expected_policy {
                self.expected_policy_used.store(true, Ordering::Release);
                Ok(self.namespaces.clone())
            } else {
                panic!("unexpected cloud access policy")
            }
        }

        async fn list_wallet_files(
            &self,
            _namespace: String,
            _policy: CloudAccessPolicy,
        ) -> Result<Vec<String>, CloudStorageError> {
            if let Some(files) = &self.wallet_files {
                return Ok(files.clone());
            }

            panic!("unused in test")
        }

        async fn list_wallet_files_snapshot(
            &self,
            namespace: String,
            policy: CloudAccessPolicy,
        ) -> Result<CloudStorageInventorySnapshot, CloudStorageError> {
            Ok(CloudStorageInventorySnapshot {
                names: self.list_wallet_files(namespace, policy).await?,
                is_complete: true,
            })
        }

        // a legacy copy has uploaded; the current copy is staged on the device for
        // `STAGED_RECORD_WALLET_ID`'s record and absent for any other
        async fn is_backup_uploaded(
            &self,
            _namespace: String,
            record_id: String,
            locations: Vec<RemoteBackupLocation>,
            _policy: CloudAccessPolicy,
        ) -> Result<CloudBackupUploadStatus, CloudStorageError> {
            let legacy = RemoteBackupLocation::from(
                remote_layout::legacy_wallet_location_from_record_id(&record_id),
            );
            let current_staged =
                record_id == cove_cspp::backup_data::wallet_record_id(STAGED_RECORD_WALLET_ID);

            Ok(if locations.contains(&legacy) {
                CloudBackupUploadStatus::Uploaded
            } else if current_staged {
                CloudBackupUploadStatus::Pending
            } else {
                CloudBackupUploadStatus::NotFound
            })
        }

        async fn overall_sync_health(&self, _policy: CloudAccessPolicy) -> CloudSyncHealth {
            panic!("unused in test")
        }
    }

    fn block_on_ready<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut future = std::pin::pin!(future);
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("future unexpectedly pending"),
        }
    }

    fn test_storage(
        expected_policy: CloudAccessPolicy,
        namespaces: Vec<String>,
    ) -> TestCloudStorage {
        TestCloudStorage {
            expected_policy,
            expected_policy_used: Arc::new(AtomicBool::new(false)),
            namespaces,
            wallet_files: None,
            master_key_backups: HashMap::new(),
        }
    }

    fn cloud_with_storage(storage: TestCloudStorage) -> CloudStorage {
        CloudStorage(Arc::new(Box::new(storage)))
    }

    fn locations_from_strings(locations: Vec<String>) -> Vec<RemoteBackupLocation> {
        locations.into_iter().map(RemoteBackupLocation::from).collect()
    }

    fn master_key_backup(namespace: &str) -> Vec<u8> {
        let master_key = cove_cspp::master_key::MasterKey::generate();
        let encrypted = cove_cspp::master_key_crypto::encrypt_master_key_with_remote_metadata(
            &master_key,
            &[7; 32],
            &[9; 32],
            None,
            cove_cspp::backup_data::remote_payload::RemotePayloadMetadata::master_key(namespace, 1),
        )
        .expect("encrypt master key");

        serde_json::to_vec(&encrypted).expect("serialize master key backup")
    }

    #[test]
    fn current_backup_upload_ignores_a_legacy_copy_unless_nothing_was_written() {
        let cloud = cloud_with_storage(test_storage(CloudAccessPolicy::Silent, Vec::new()));
        let client = cloud.client(CloudAccessPolicy::Silent);
        let staged = cove_cspp::backup_data::wallet_record_id(STAGED_RECORD_WALLET_ID);
        let legacy_only = cove_cspp::backup_data::wallet_record_id("wallet-legacy-only");

        let any_copy =
            block_on_ready(client.is_backup_uploaded(VALID_NAMESPACE.into(), staged.clone()))
                .expect("upload state");
        let current_copy = block_on_ready(
            client.is_current_backup_uploaded(VALID_NAMESPACE.into(), staged.clone()),
        )
        .expect("upload state");
        let written_copy =
            block_on_ready(client.is_written_backup_uploaded(VALID_NAMESPACE.into(), staged))
                .expect("upload state");
        let never_written_current = block_on_ready(
            client.is_current_backup_uploaded(VALID_NAMESPACE.into(), legacy_only.clone()),
        )
        .expect("upload state");
        let never_written_written =
            block_on_ready(client.is_written_backup_uploaded(VALID_NAMESPACE.into(), legacy_only))
                .expect("upload state");

        assert!(matches!(any_copy, CloudBackupUploadStatus::Uploaded));
        assert!(matches!(current_copy, CloudBackupUploadStatus::Pending));
        assert!(matches!(written_copy, CloudBackupUploadStatus::Pending));
        assert!(matches!(never_written_current, CloudBackupUploadStatus::Uploaded));
        assert!(matches!(never_written_written, CloudBackupUploadStatus::NotFound));
    }

    #[test]
    fn silent_client_forwards_silent_policy() {
        let expected_policy_used = Arc::new(AtomicBool::new(false));
        let cloud = CloudStorage(Arc::new(Box::new(TestCloudStorage {
            expected_policy: CloudAccessPolicy::Silent,
            expected_policy_used: expected_policy_used.clone(),
            namespaces: vec![VALID_NAMESPACE.into()],
            wallet_files: None,
            master_key_backups: HashMap::new(),
        })));

        assert!(
            block_on_ready(cloud.client(CloudAccessPolicy::Silent).has_any_cloud_backup())
                .expect("cloud check should succeed")
        );
        assert!(expected_policy_used.load(Ordering::Acquire));
    }

    #[test]
    fn explicit_client_forwards_consent_allowed_policy() {
        let expected_policy_used = Arc::new(AtomicBool::new(false));
        let cloud = CloudStorage(Arc::new(Box::new(TestCloudStorage {
            expected_policy: CloudAccessPolicy::ConsentAllowed,
            expected_policy_used: expected_policy_used.clone(),
            namespaces: vec![VALID_NAMESPACE.into()],
            wallet_files: None,
            master_key_backups: HashMap::new(),
        })));

        assert!(
            block_on_ready(cloud.client(CloudAccessPolicy::ConsentAllowed).has_any_cloud_backup())
                .expect("cloud check should succeed")
        );
        assert!(expected_policy_used.load(Ordering::Acquire));
    }

    #[test]
    fn list_wallet_backups_dedupes_legacy_and_kind_prefixed_locations() {
        let cloud = CloudStorage(Arc::new(Box::new(TestCloudStorage {
            expected_policy: CloudAccessPolicy::Silent,
            expected_policy_used: Arc::new(AtomicBool::new(false)),
            namespaces: vec![VALID_NAMESPACE.into()],
            wallet_files: Some(vec![
                "wallet-record-a.json".into(),
                "wallets/wallet-record-a.json".into(),
                "wallet-record-b.json".into(),
                "master-key/masterkey-record.json".into(),
            ]),
            master_key_backups: HashMap::new(),
        })));

        let record_ids = block_on_ready(
            cloud.client(CloudAccessPolicy::Silent).list_wallet_backups(VALID_NAMESPACE.into()),
        )
        .expect("list wallet backups");

        assert_eq!(record_ids, vec!["record-a".to_string(), "record-b".to_string()]);
    }

    #[test]
    fn wallet_backup_snapshot_preserves_completeness_and_dedupes_locations() {
        let cloud = CloudStorage(Arc::new(Box::new(TestCloudStorage {
            expected_policy: CloudAccessPolicy::Silent,
            expected_policy_used: Arc::new(AtomicBool::new(false)),
            namespaces: vec![VALID_NAMESPACE.into()],
            wallet_files: Some(vec![
                "wallet-record-a.json".into(),
                "wallets/wallet-record-a.json".into(),
                "wallet-record-b.json".into(),
            ]),
            master_key_backups: HashMap::new(),
        })));

        let snapshot = block_on_ready(
            cloud
                .client(CloudAccessPolicy::Silent)
                .list_wallet_backups_snapshot(VALID_NAMESPACE.into()),
        )
        .expect("list wallet backup snapshot");

        assert!(snapshot.is_complete);
        assert_eq!(snapshot.names, vec!["record-a".to_string(), "record-b".to_string()]);
    }

    #[test]
    fn namespace_validator_accepts_derived_shape() {
        assert!(validate_cloud_backup_namespace_id(VALID_NAMESPACE).is_ok());
    }

    #[test]
    fn namespace_validator_rejects_path_or_non_derived_shapes() {
        let invalid_namespaces =
            ["", "../secret", "namespace-a", "0123456789ABCDEF0123456789ABCDEF"];

        for namespace in invalid_namespaces {
            let error = validate_cloud_backup_namespace_id(namespace).unwrap_err();

            assert!(matches!(error, CloudStorageError::InvalidNamespace(_)));
        }
    }

    #[test]
    fn list_namespaces_filters_invalid_provider_ids() {
        let cloud = CloudStorage(Arc::new(Box::new(TestCloudStorage {
            expected_policy: CloudAccessPolicy::Silent,
            expected_policy_used: Arc::new(AtomicBool::new(false)),
            namespaces: vec!["../secret".into(), VALID_NAMESPACE.into()],
            wallet_files: None,
            master_key_backups: HashMap::new(),
        })));

        let namespaces =
            block_on_ready(cloud.client(CloudAccessPolicy::Silent).list_namespaces()).unwrap();

        assert_eq!(namespaces, vec![VALID_NAMESPACE.to_string()]);
    }

    #[test]
    fn has_any_cloud_backup_filters_invalid_provider_ids() {
        let cloud = CloudStorage(Arc::new(Box::new(TestCloudStorage {
            expected_policy: CloudAccessPolicy::Silent,
            expected_policy_used: Arc::new(AtomicBool::new(false)),
            namespaces: vec!["../secret".into()],
            wallet_files: None,
            master_key_backups: HashMap::new(),
        })));

        let has_backup =
            block_on_ready(cloud.has_any_cloud_backup(CloudAccessPolicy::Silent)).unwrap();

        assert!(!has_backup);
    }

    #[test]
    fn restorable_cloud_backup_requires_valid_downloadable_master_key() {
        let mut storage =
            test_storage(CloudAccessPolicy::ConsentAllowed, vec![VALID_NAMESPACE.into()]);
        storage
            .master_key_backups
            .insert(VALID_NAMESPACE.into(), Ok(master_key_backup(VALID_NAMESPACE)));
        let cloud = cloud_with_storage(storage);

        let has_backup =
            block_on_ready(cloud.has_restorable_cloud_backup(CloudAccessPolicy::ConsentAllowed))
                .unwrap();

        assert!(has_backup);
    }

    #[test]
    fn restorable_cloud_backup_ignores_invalid_namespaces_and_missing_master_keys() {
        let cloud = cloud_with_storage(test_storage(
            CloudAccessPolicy::Silent,
            vec!["../secret".into(), VALID_NAMESPACE.into()],
        ));

        let has_backup =
            block_on_ready(cloud.has_restorable_cloud_backup(CloudAccessPolicy::Silent)).unwrap();

        assert!(!has_backup);
    }

    #[test]
    fn try_global_is_none_until_new_installs_a_backend() {
        // Other tests in this process may have already installed a backend via CloudStorage::new.
        // When none has, try_global must not panic.
        if CloudStorage::is_initialized() {
            assert!(CloudStorage::try_global().is_some());
        } else {
            assert!(CloudStorage::try_global().is_none());
        }
    }

    #[test]
    fn restorable_cloud_backup_reports_unreadable_master_key_when_no_valid_backup_exists() {
        let mut storage = test_storage(CloudAccessPolicy::Silent, vec![VALID_NAMESPACE.into()]);
        storage.master_key_backups.insert(VALID_NAMESPACE.into(), Ok(b"not json".to_vec()));
        let cloud = cloud_with_storage(storage);

        let error = block_on_ready(cloud.has_restorable_cloud_backup(CloudAccessPolicy::Silent))
            .unwrap_err();

        assert_eq!(
            error,
            CloudStorageError::DownloadFailed("master key backup is unreadable".into())
        );
    }

    #[test]
    fn restorable_cloud_backup_continues_after_namespace_download_error() {
        let other_namespace = "fedcba9876543210fedcba9876543210";
        let mut storage = test_storage(
            CloudAccessPolicy::Silent,
            vec![VALID_NAMESPACE.into(), other_namespace.into()],
        );
        storage
            .master_key_backups
            .insert(VALID_NAMESPACE.into(), Err(CloudStorageError::Offline("offline".into())));
        storage
            .master_key_backups
            .insert(other_namespace.into(), Ok(master_key_backup(other_namespace)));
        let cloud = cloud_with_storage(storage);

        let has_backup =
            block_on_ready(cloud.has_restorable_cloud_backup(CloudAccessPolicy::Silent)).unwrap();

        assert!(has_backup);
    }

    #[test]
    fn restorable_cloud_backup_rejects_wrong_namespace_master_key_metadata() {
        let other_namespace = "fedcba9876543210fedcba9876543210";
        let mut storage = test_storage(CloudAccessPolicy::Silent, vec![VALID_NAMESPACE.into()]);
        storage
            .master_key_backups
            .insert(VALID_NAMESPACE.into(), Ok(master_key_backup(other_namespace)));
        let cloud = cloud_with_storage(storage);

        let error = block_on_ready(cloud.has_restorable_cloud_backup(CloudAccessPolicy::Silent))
            .unwrap_err();

        assert_eq!(
            error,
            CloudStorageError::DownloadFailed("master key backup metadata is invalid".into())
        );
    }

    #[test]
    fn backup_locations_sync_health_uses_remote_layout_policy() {
        assert_eq!(cloud_backup_locations_sync_health(Vec::new()), CloudSyncHealth::NoFiles);
        assert_eq!(
            cloud_backup_locations_sync_health(vec![vec![remote_layout::master_key_location()]]),
            CloudSyncHealth::AllUploaded,
        );
        assert_eq!(
            cloud_backup_locations_sync_health(vec![vec![
                remote_layout::wallet_location_from_record_id("record-a")
            ]]),
            CloudSyncHealth::Failed("cloud backup is incomplete".into()),
        );
    }
}
