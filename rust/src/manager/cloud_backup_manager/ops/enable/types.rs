use cove_cspp::master_key::NamespaceKey;
use zeroize::Zeroizing;

use crate::manager::cloud_backup_manager::actors::{
    CleanupSourceNamespace, CloudBackupUploadedWallet, CloudBackupWriteCompletion,
};
use crate::manager::cloud_backup_manager::wallets::{
    NamespaceMatch, PreparedWalletBackup, StagedPrfKey, UnpersistedPrfKey,
};
use crate::manager::cloud_backup_manager::{
    CloudBackupEnableContext, CloudBackupError, CloudBackupExistingBackup, CloudBackupPasskeyHint,
    PendingEnablePasskeyMetadata, PendingEnableSession, PendingVerificationUpload,
};

pub(crate) struct MergeNamespace {
    pub(crate) matched: NamespaceMatch,
    pub(crate) wallet_record_ids: Vec<String>,
}

pub(crate) enum EnablePasskeyAcquisition {
    Ready(StagedPrfKey),
    Cancelled,
}

pub(crate) enum EnablePasskeyRegistrationFlow {
    ForceNew,
    NoDiscovery,
}

pub(crate) struct CloudBackupRegisteredEnablePasskey {
    pub(crate) master_key: Zeroizing<cove_cspp::master_key::MasterKey>,
    pub(crate) passkey: Zeroizing<StagedPrfKey>,
    pub(crate) context: CloudBackupEnableContext,
}

pub(crate) enum CloudBackupEnablePasskeyRegistration {
    Registered(CloudBackupRegisteredEnablePasskey),
    Cancelled { context: CloudBackupEnableContext },
}

pub(crate) enum CloudBackupEnablePasskeyPreparation {
    Ready(CloudBackupReadyEnableUpload),
    Registered(CloudBackupRegisteredEnablePasskey),
    Cancelled { context: CloudBackupEnableContext },
}

pub(crate) enum CloudBackupEnablePreparation {
    CreateNew {
        context: CloudBackupEnableContext,
    },
    ExistingBackupFound {
        context: CloudBackupEnableContext,
        existing: CloudBackupExistingBackup,
    },
    /// No passkey opened a readable backup, for the reason `error` gives: the chosen passkey
    /// opened none of them, or this device has none to choose
    ExistingPasskeyFailed {
        context: CloudBackupEnableContext,
        passkey_hint: Option<CloudBackupPasskeyHint>,
        error: CloudBackupError,
    },
    PasskeyChoice {
        context: CloudBackupEnableContext,
        passkey_hint: Option<CloudBackupPasskeyHint>,
    },
    Recover {
        context: CloudBackupEnableContext,
        matches: Vec<NamespaceMatch>,
    },
}

/// How Enable goes on from the existing folders a passkey opened
pub(crate) enum CloudBackupEnableRecoveryStep {
    /// Merge the folders into one of them
    Recover(CloudBackupEnableRecoveryPreparation),
    /// No opened folder has its own key, so its wallets were restored here and the backup is a
    /// new folder
    CreateNew { context: CloudBackupEnableContext },
}

pub(crate) struct CloudBackupEnableRecoveryPreparation {
    pub(crate) context: CloudBackupEnableContext,
    pub(crate) merge_namespaces: Vec<MergeNamespace>,
    pub(crate) active_index: usize,
    /// The key of the folder the others merge into, which derives it
    pub(crate) active_key: NamespaceKey,
}

pub(crate) struct CloudBackupEnableRecoveryCompletion {
    pub(crate) context: CloudBackupEnableContext,
    pub(crate) namespace_id: String,
    pub(crate) passkey: PendingEnablePasskeyMetadata,
    pub(crate) active_critical_key: Zeroizing<[u8; 32]>,
    /// Records the wrapper written back to the namespace before its wallets for confirmation
    pub(crate) wrapper_completion: CloudBackupWriteCompletion,
    pub(crate) uploaded_wallets: Vec<CloudBackupUploadedWallet>,
    pub(crate) pending_uploads: Vec<PendingVerificationUpload>,
    pub(crate) cleanup_sources: Vec<CleanupSourceNamespace>,
}

impl CloudBackupEnableRecoveryPreparation {
    pub(crate) fn recovered_passkey_metadata(&self) -> PendingEnablePasskeyMetadata {
        let matched = &self.merge_namespaces[self.active_index].matched;

        PendingEnablePasskeyMetadata {
            credential_id: matched.credential_id.clone(),
            prf_salt: matched.prf_salt,
            provider_hint: matched.provider_hint.clone(),
        }
    }
}

impl std::fmt::Debug for CloudBackupEnableRecoveryCompletion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudBackupEnableRecoveryCompletion")
            .field("context", &self.context)
            .field("namespace_id", &"<redacted>")
            .field(
                "credential_id",
                &format_args!("<redacted len={}>", self.passkey.credential_id.len()),
            )
            .field("prf_salt", &"<redacted>")
            .field("active_critical_key", &"<redacted>")
            .field("uploaded_wallets_count", &self.uploaded_wallets.len())
            .field("pending_uploads_count", &self.pending_uploads.len())
            .field("cleanup_sources_count", &self.cleanup_sources.len())
            .finish()
    }
}

pub(crate) enum CloudBackupNoDiscoveryEnablePreparation {
    RegisterPasskey { context: CloudBackupEnableContext },
    ExistingBackupFound { context: CloudBackupEnableContext, existing: CloudBackupExistingBackup },
}

pub(crate) struct CloudBackupReadyEnableUpload {
    pub(crate) master_key: Zeroizing<cove_cspp::master_key::MasterKey>,
    pub(crate) passkey: Zeroizing<UnpersistedPrfKey>,
    pub(crate) context: CloudBackupEnableContext,
}

pub(crate) struct CloudBackupUploadedEnableBackup {
    pub(crate) master_key: Zeroizing<cove_cspp::master_key::MasterKey>,
    pub(crate) passkey: Zeroizing<UnpersistedPrfKey>,
    pub(crate) context: CloudBackupEnableContext,
    pub(crate) namespace_id: String,
    pub(crate) encrypted_master: cove_cspp::backup_data::EncryptedMasterKeyBackup,
    pub(crate) master_key_wrapper_revision: String,
    pub(crate) uploaded_at: u64,
    pub(crate) uploaded_wallets: Vec<PreparedWalletBackup>,
    pub(crate) pending_uploads: Vec<PendingVerificationUpload>,
}

pub(crate) enum CloudBackupSavedPasskeyConfirmation {
    Confirmed(CloudBackupReadyEnableUpload),
    Retry { pending: PendingEnableSession, error: CloudBackupError },
    Failed(CloudBackupError),
}

impl EnablePasskeyRegistrationFlow {
    pub(crate) fn log_context(&self) -> &'static str {
        match self {
            Self::ForceNew => "Enable force new",
            Self::NoDiscovery => "Enable (no discovery)",
        }
    }

    pub(crate) fn cancelled_context(&self) -> &'static str {
        match self {
            Self::ForceNew => "Enable force new cancelled before passkey setup finished",
            Self::NoDiscovery => "Enable (no discovery) cancelled before passkey setup finished",
        }
    }

    pub(crate) fn failed_context(&self) -> &'static str {
        match self {
            Self::ForceNew => "Enable force new failed before passkey setup finished",
            Self::NoDiscovery => "Enable (no discovery) failed before passkey setup finished",
        }
    }
}
