use cove_cspp::backup_data::PasskeyProviderHint;
use cove_types::network::Network;
use serde::{Deserialize, Serialize};

use crate::database::cloud_backup::PersistedCloudBackupState;
use crate::wallet::metadata::{WalletMode as LocalWalletMode, WalletType};

use super::{
    CloudBackupBatchDeleteConsent, CloudBackupFailureReason, CloudBackupInventoryIncompleteReason,
    CloudBackupNoticeKind, CloudBackupRowDeleteConsent, CloudBackupVerificationSource,
};

/// Shared settings row state projected for Swift and Kotlin presentation
#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum CloudBackupSettingsRowStatus {
    Disabled,
    Disabling,
    SettingUp,
    Restoring,
    Active,
    PasskeyMissing,
    PasskeyProviderUnsupported,
    Unverified,
    Confirming,
    VerificationRecommended,
    CheckingSync,
    Syncing,
    NoFiles,
    DriveUnavailable,
    RecoveryRequired,
    Error(String),
    AuthorizationRequired(String),
    /// The bound provider account is no longer on this device; the row opens the detail screen,
    /// which offers switching accounts
    AccountUnavailable(String),
    /// A committed Turn Off has not finished; the row opens the detail screen to finish it
    TurnOffIncomplete,
    /// An older build's Turn Off never deleted anything, so Cloud Backup was turned on again
    TurnedOnAgain,
}

/// Whether onboarding may recover a lost enable-completion event from durable state
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum CloudBackupOnboardingCompletionReadiness {
    NotReady,
    PendingEnableRecovery,
    Ready,
}

/// Whether saved passkey confirmation was user-triggered or flow-triggered
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, Serialize, Deserialize, uniffi::Enum)]
pub enum SavedPasskeyConfirmationMode {
    Automatic,
    Manual,
}

/// Context carried through enable so prompts and verification attribution stay stable
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, Serialize, Deserialize, uniffi::Record)]
pub struct CloudBackupEnableContext {
    pub saved_passkey_confirmation: SavedPasskeyConfirmationMode,
    pub verification_source: CloudBackupVerificationSource,
}

impl CloudBackupEnableContext {
    pub(crate) fn settings_manual() -> Self {
        Self {
            saved_passkey_confirmation: SavedPasskeyConfirmationMode::Manual,
            verification_source: CloudBackupVerificationSource::Settings,
        }
    }
}

/// Prompt intent for choosing between an existing passkey and a new one
#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum CloudBackupPasskeyChoiceIntent {
    Enable(CloudBackupEnableContext, Option<CloudBackupPasskeyHint>),
    RepairPasskey,
}

/// User selection for the currently visible enable prompt
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum CloudBackupEnablePromptChoice {
    UseExisting,
    CreateNew,
}

/// What an Enable found in cloud storage, which it confirms before creating a new backup
#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum CloudBackupExistingBackup {
    /// A backup whose master key this device can read, which an existing passkey may open
    Readable { passkey_hint: Option<CloudBackupPasskeyHint> },
    /// Backup folders whose master key this device can't see: one still syncing to this device,
    /// or a setup that stopped before its upload, which nothing here tells apart
    FilesUnavailable,
}

/// Root-level prompt the UI should show for the current cloud backup state
#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum CloudBackupRootPrompt {
    None,
    ExistingBackupFound(CloudBackupEnableContext, Option<CloudBackupPasskeyHint>),
    /// Backup folders are listed but their files aren't available on this device, so no passkey
    /// can open them yet; the user tries again later or creates a new backup
    BackupFilesUnavailable(CloudBackupEnableContext),
    PasskeyChoice(CloudBackupPasskeyChoiceIntent),
    MissingPasskeyReminder,
    Verification,
}

/// User intent routed from Swift or Kotlin into the Rust cloud backup manager
#[derive(Debug, Clone)]
pub enum CloudBackupManagerAction {
    EnableCloudBackup(CloudBackupEnableContext),
    EnableCloudBackupForceNew(CloudBackupEnableContext),
    EnableCloudBackupNoDiscovery(CloudBackupEnableContext),
    ConfirmSavedPasskey,
    DiscardPendingEnableCloudBackup,
    ConfirmPendingEnableCleanup,
    DismissPasskeyChoicePrompt,
    DismissMissingPasskeyReminder,
    RestoreFromCloudBackup,
    CancelRestore,
    StartVerification(CloudBackupVerificationSource),
    StartVerificationDiscoverable(CloudBackupVerificationSource),
    DismissVerificationPrompt,
    RecreateManifest,
    ReinitializeBackup,
    RepairPasskey,
    RepairPasskeyNoDiscovery,
    SyncUnsynced,
    RestoreCloudWallet(RecordId),
    StartRestoreAll,
    RetryRestoreAllRemaining,
    CancelRestoreAll,
    DeleteCloudWallet(CloudBackupRowDeleteConsent),
    DeleteUndecryptableWalletBackups(CloudBackupBatchDeleteConsent),
    RecoverOtherBackups,
    DeleteOtherBackups,
    DisableCloudBackup,
    /// Confirms the review the user saw; a stale id is rejected
    ConfirmDisable {
        review_id: u64,
    },
    /// Every way out of the Turn Off review or drain: Cancel, backdrop, back, screen pop
    CancelDisable,
    /// Restore Them First on the review the user saw: ends it and restores the wallets it found
    /// only in the cloud; a stale id is rejected
    RestoreBeforeTurnOff {
        review_id: u64,
    },
    /// Verify First on the review the user saw: ends it and verifies the backups it couldn't
    /// check; a stale id is rejected
    VerifyBeforeTurnOff {
        review_id: u64,
    },
    /// Try Again on a committed Turn Off
    ResumeDisable,
    /// Finishes a committed Turn Off locally and leaves the remote data
    StopUsingOnThisDevice,
    DismissNotice(CloudBackupNoticeKind),
    /// Google Drive authorization, separate from verification
    ReconnectDrive,
    /// Moves Cloud Backup to another Google Drive account; Android only
    SwitchDriveAccount,
    /// Try Again on a Google Drive account switch that needs attention
    RetryDriveAccountSwitchRecovery,
    /// Restores the previous Google Drive account of a switch that needs attention
    CancelDriveAccountSwitch,
    RefreshDetail,
    EnterDetail,
    /// The detail screen went away; a Turn Off review still open is cancelled
    LeaveDetail,
    /// Runs the failed load again
    RetryLoad,
    /// Resets a corrupted Cloud Backup on this device
    ResetOnThisDevice,
    PromptEnablePasskeyChoice(CloudBackupEnableContext),
    AcceptEnablePrompt(CloudBackupEnablePromptChoice),
}

/// Restore summary shown after cloud backup onboarding restore completes
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CloudBackupRestoreReport {
    pub wallets_restored: u32,
    pub wallets_failed: u32,
    pub failed_wallet_errors: Vec<String>,
    pub labels_failed_wallet_names: Vec<String>,
    pub labels_failed_errors: Vec<String>,
    /// Whether the restored wallets have no Cloud Backup, since every folder they came from holds
    /// another backup's key and none could become this device's backup
    pub restored_without_backup: bool,
}

/// Completed and total counts for long-running cloud backup work
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, uniffi::Record)]
pub struct CloudBackupProgress {
    pub completed: u32,
    pub total: u32,
}

/// Cloud backup record identifier exposed through UniFFI as an opaque string
#[derive(Debug, Clone, PartialEq, Eq, Hash, derive_more::From, derive_more::Into)]
pub struct RecordId(String);

uniffi::custom_newtype!(RecordId, String);

impl RecordId {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// Per-wallet cloud backup sync state shown in backup detail
#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum CloudBackupWalletStatus {
    Dirty,
    Uploading,
    UploadedPendingConfirmation,
    Confirmed,
    Failed,
    DeletedFromDevice,
    /// Cloud-only record whose wallet already exists on this device under another record ID,
    /// so it can be deleted but not restored
    AlreadyOnDevice,
    UnsupportedVersion,
    RemoteStateUnknown,
    /// The cloud copy holds this wallet's key or TAPSIGNER backup and this device doesn't, so the
    /// copy is kept as it is and uploads from this device leave it unchanged
    SecretMissingLocally,
}

/// Privacy-safe restore failure associated with a cloud-only wallet row
#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Record)]
pub struct CloudBackupWalletRestoreFailure {
    pub message: String,
}

/// Wallet row in cloud backup detail, combining local wallet metadata and sync state
#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Record)]
pub struct CloudBackupWalletItem {
    pub name: String,
    pub network: Option<Network>,
    pub wallet_mode: Option<LocalWalletMode>,
    pub wallet_type: Option<WalletType>,
    pub fingerprint: Option<String>,
    pub label_count: Option<u32>,
    pub backup_updated_at: Option<u64>,
    pub sync_status: CloudBackupWalletStatus,
    pub restore_failure: Option<CloudBackupWalletRestoreFailure>,
    /// Deterministic cloud record ID for the wallet backup represented by this item
    pub record_id: String,
}

/// Backup detail grouped by local wallet sync status and remote-only inventory
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CloudBackupDetail {
    pub last_sync: Option<u64>,
    pub up_to_date: Vec<CloudBackupWalletItem>,
    pub needs_sync: Vec<CloudBackupWalletItem>,
}

/// Summary state for backup namespaces that do not match the active device
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum CloudBackupOtherBackupsState {
    NotChecked,
    Checking,
    Loaded { summary: CloudBackupOtherBackupsSummary },
    LoadFailed { reason: CloudBackupInventoryIncompleteReason },
}

/// Aggregate count of recoverable backup data in other namespaces
#[derive(Debug, Clone, PartialEq, Eq, Default, uniffi::Record)]
pub struct CloudBackupOtherBackupsSummary {
    pub namespace_count: u32,
    pub wallet_count: u32,
    pub passkey_hints: Vec<CloudBackupPasskeyHint>,
}

/// User-facing passkey hint that avoids exposing credential bytes
#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Record)]
pub struct CloudBackupPasskeyHint {
    pub provider_name: Option<String>,
    pub name_suffix: String,
    pub registered_at: u64,
}

impl CloudBackupPasskeyHint {
    pub(crate) fn from_provider_hint(hint: &cove_cspp::backup_data::PasskeyProviderHint) -> Self {
        Self {
            provider_name: hint.known_provider().map(|provider| provider.display_name().into()),
            name_suffix: hint.name_suffix.clone(),
            registered_at: hint.registered_at,
        }
    }

    /// The passkey hint a master key wrapper advertises
    ///
    /// Fails when the wrapper metadata does not belong to `namespace_id`, because
    /// a hint copied from another namespace would point the user at the wrong passkey
    pub(crate) fn from_master_key_wrapper(
        encrypted: &cove_cspp::backup_data::EncryptedMasterKeyBackup,
        namespace_id: &str,
    ) -> Result<Option<Self>, cove_cspp::backup_data::remote_payload::RemotePayloadError> {
        Ok(encrypted.passkey_provider_hint_for(namespace_id)?.map(Self::from_provider_hint))
    }

    /// Whether this hint was registered after `other`, so it describes the newer passkey
    pub(crate) fn is_newer_than(&self, other: &Self) -> bool {
        self.registered_at > other.registered_at
    }
}

/// The password manager to unlock before trying a passkey request that didn't finish again
///
/// A locked third-party password manager, such as 1Password, ends a passkey request with no
/// prompt to unlock it; on iOS the system shows "Unable to use passkey" and Cove only sees the
/// request end, the same as a cancel. So the copy for a request that didn't finish names what to
/// unlock. There is none for a passkey in the device's own password manager, which unlocks with
/// the device
#[derive(Debug, Clone, Hash, PartialEq, Eq, uniffi::Enum)]
pub enum CloudBackupPasskeyUnlockHint {
    /// The passkey was created in this password manager, which has a lock of its own
    Provider { name: String },
    /// Where the passkey was created isn't known, so it may be in a password manager with a lock
    /// of its own: this device stored no hint, or the registration's AAGUID named no provider
    PasswordManager,
}

impl CloudBackupPasskeyUnlockHint {
    /// What to unlock for the passkey `hint` says was created, or for an unknown passkey when this
    /// device stored no hint
    ///
    /// Reads only the provider the AAGUID names: iOS can zero a third-party provider's AAGUID,
    /// so a zero one, which the passkey card reads as Apple Passwords, may still be 1Password
    pub(crate) fn for_provider(hint: Option<&PasskeyProviderHint>) -> Option<Self> {
        let Some(provider) = hint.and_then(PasskeyProviderHint::reported_provider) else {
            return Some(Self::PasswordManager);
        };

        provider.has_own_lock().then(|| Self::Provider { name: provider.display_name().into() })
    }

    /// What to unlock for the passkey this device's keychain holds now
    pub(crate) fn for_active_passkey() -> Option<Self> {
        let hint = super::CloudBackupKeychain::global().active_provider_hint();
        Self::for_provider(hint.as_ref())
    }
}

/// Operation state for recovering or deleting other backup namespaces
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum OtherBackupsOperation {
    Idle,
    Recovering,
    Recovered { wallets_restored: u32, wallets_failed: u32, failed_wallet_errors: Vec<String> },
    Deleting,
    Deleted,
    Failed { error: String },
}

/// Outcome of deep verification before projection into UI state
#[derive(Debug, Clone, uniffi::Enum)]
pub enum DeepVerificationResult {
    Verified(DeepVerificationReport),
    NeedsAttention(DeepVerificationReport),
    AwaitingUploadConfirmation(DeepVerificationReport),
    PasskeyConfirmed(Option<CloudBackupDetail>),
    PasskeyMissing(Option<CloudBackupDetail>),
    /// The passkey request did not complete; nothing is marked missing and nothing retries
    NotCompleted(Option<CloudBackupDetail>),
    NotEnabled,
    Failed(DeepVerificationFailure),
}

/// Counts and repairs observed during a deep verification pass
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DeepVerificationReport {
    /// Cloud master key PRF wrapping was repaired
    pub master_key_wrapper_repaired: bool,
    /// Local keychain was repaired from verified cloud master key
    pub local_master_key_repaired: bool,
    /// credential_id was recovered via discoverable auth
    pub credential_recovered: bool,
    pub wallets_verified: u32,
    pub wallet_issues: CloudBackupWalletVerificationIssues,
    /// May be None if wallet list was missing but master key verified
    pub detail: Option<CloudBackupDetail>,
}

/// Wallet-file issues found during deep verification
#[derive(Debug, Clone, Default, Hash, PartialEq, Eq, uniffi::Record)]
pub struct CloudBackupWalletVerificationIssues {
    pub missing: u32,
    pub download_failed: u32,
    pub invalid: u32,
    pub decryption_failed: u32,
    pub unsupported: u32,
    pub unreadable: u32,
}

impl CloudBackupWalletVerificationIssues {
    pub(crate) fn is_empty(&self) -> bool {
        self.missing == 0
            && self.download_failed == 0
            && self.invalid == 0
            && self.decryption_failed == 0
            && self.unsupported == 0
            && self.unreadable == 0
    }
}

/// Persisted verification metadata projected into prompts and detail state
#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum CloudBackupVerificationMetadata {
    NotConfigured,
    ConfiguredNeverVerified,
    Verified(u64),
    NeedsAttention {
        checked_at: u64,
        wallets_verified: u32,
        wallet_issues: CloudBackupWalletVerificationIssues,
    },
    NeedsVerification,
}

impl From<&PersistedCloudBackupState> for CloudBackupVerificationMetadata {
    fn from(db_state: &PersistedCloudBackupState) -> Self {
        if db_state.is_unverified() {
            return Self::NeedsVerification;
        }

        if !db_state.is_configured() {
            return Self::NotConfigured;
        }

        if let Some((checked_at, wallets_verified, issues)) =
            db_state.verification_needs_attention()
        {
            return Self::NeedsAttention {
                checked_at,
                wallets_verified,
                wallet_issues: CloudBackupWalletVerificationIssues {
                    missing: issues.missing,
                    download_failed: issues.download_failed,
                    invalid: issues.invalid,
                    decryption_failed: issues.decryption_failed,
                    unsupported: issues.unsupported,
                    unreadable: issues.unreadable,
                },
            };
        }

        match db_state.last_verified_at() {
            Some(last_verified_at) => Self::Verified(last_verified_at),
            None => Self::ConfiguredNeverVerified,
        }
    }
}

/// Trust failure that tells the UI which recovery path is valid
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepVerificationFailure {
    /// Transient iCloud/network/passkey error — safe to retry
    Retry {
        reason: CloudBackupFailureReason,
        detail: Option<CloudBackupDetail>,
        retry_action: Option<CloudBackupRetryAction>,
    },
    /// Manifest missing, master key verified intact — recreate from local wallets
    RecreateManifest { message: String, warning: String, detail: Option<CloudBackupDetail> },
    /// No verified cloud or local master key available — full re-enable needed
    ReinitializeBackup { message: String, warning: String, detail: Option<CloudBackupDetail> },
    /// Backup uses a newer format — do not overwrite
    UnsupportedVersion { message: String, detail: Option<CloudBackupDetail> },
}

impl DeepVerificationFailure {
    pub(crate) fn retry(
        reason: CloudBackupFailureReason,
        detail: Option<CloudBackupDetail>,
        retry_action: Option<CloudBackupRetryAction>,
    ) -> Self {
        Self::Retry { reason, detail, retry_action }
    }

    pub(crate) fn detail(&self) -> Option<&CloudBackupDetail> {
        match self {
            Self::Retry { detail, .. }
            | Self::RecreateManifest { detail, .. }
            | Self::ReinitializeBackup { detail, .. }
            | Self::UnsupportedVersion { detail, .. } => detail.as_ref(),
        }
    }
}

/// Retry action the UI should dispatch for a retryable verification failure
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, uniffi::Enum)]
pub enum CloudBackupRetryAction {
    Verify,
    VerifyDiscoverable,
}

/// Top-level state snapshot exposed to platform managers
#[derive(Debug, Clone)]
pub struct CloudBackupState {
    pub lifecycle: super::CloudBackupLifecycle,
}

impl Default for CloudBackupState {
    fn default() -> Self {
        Self { lifecycle: super::CloudBackupLifecycle::Disabled }
    }
}
