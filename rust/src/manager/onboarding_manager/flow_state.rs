use std::sync::Arc;

use tracing::warn;

use crate::{
    manager::cloud_backup_manager::{
        CloudBackupRestoreEvent, CloudBackupRestoreFlow, CloudBackupRestoreReport,
    },
    network::Network,
    wallet::metadata::{WalletId, WalletMode},
    word_validator::WordValidator,
};

use super::{
    CloudCheckIssue, CloudCheckOutcome, CloudRestoreProviderHint, Message, OnboardingAction,
    OnboardingBranch, OnboardingCloudRestoreState, OnboardingError, OnboardingProgress,
    OnboardingRestoreFailure, OnboardingRestoreState, OnboardingState, OnboardingStep,
    OnboardingStorageSelection,
};
use crate::manager::deferred_sender::DeferredSender;

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum CompletionTarget {
    SelectLatestOrNew,
    SelectWallet { wallet_id: WalletId, post_onboarding: PostOnboardingDestination },
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum PostOnboardingDestination {
    None,
    VerifyWords,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum TermsContext {
    SelectLatestOrNew,
    Imported(WalletId),
    Created(OnboardingProgress),
}

#[derive(Clone, derive_more::Debug)]
pub(crate) struct CreatedWalletFlow {
    pub(crate) branch: OnboardingBranch,
    pub(crate) wallet_id: WalletId,
    pub(crate) network: Network,
    pub(crate) wallet_mode: WalletMode,
    #[debug("<redacted len={}>", created_words.len())]
    pub(crate) created_words: Vec<String>,
    pub(crate) word_validator: Arc<WordValidator>,
    pub(crate) cloud_backup_enabled: bool,
    pub(crate) secret_words_saved: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum CloudBackupFlow {
    CreatedWallet(CreatedWalletFlow),
    SoftwareImport { wallet_id: WalletId },
    HardwareImport { wallet_id: WalletId },
}

#[derive(Debug, Clone, strum::AsRefStr)]
pub(crate) enum FlowState {
    CloudCheck { origin: RestoreOrigin },
    RestoreOffer { origin: RestoreOrigin, error: Option<OnboardingError> },
    RestoreOffline { origin: RestoreOrigin },
    RestoreUnavailable { origin: RestoreOrigin },
    Restoring { origin: RestoreOrigin, attempt_id: u64, flow: CloudBackupRestoreFlow },
    RestoreComplete(CloudBackupRestoreReport),
    RestoreFailed { origin: RestoreOrigin, failure: OnboardingRestoreFailure },
    Welcome { error: Option<OnboardingError> },
    BitcoinChoice { error: Option<OnboardingError> },
    StorageChoice { error: Option<OnboardingError> },
    CreatingWallet(CreatedWalletFlow),
    BackupWallet(CreatedWalletFlow),
    CloudBackup(CloudBackupFlow),
    CloudBackupSuccess(CloudBackupFlow),
    SecretWords(CreatedWalletFlow),
    ExchangeFunding(CreatedWalletFlow),
    HardwareImport,
    SoftwareImport { error: Option<OnboardingError> },
    Terms { context: TermsContext, error: Option<OnboardingError> },
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum TransitionCommand {
    None,
    RequestCloudCheck,
    StartCloudCheck,
    CreateWallet(OnboardingBranch),
    StartRestore { attempt_id: u64 },
    BeginCloudBackupEnable(OnboardingCloudBackupEnableStart),
    CompleteOnboarding(CompletionTarget),
}

#[derive(Debug, Clone, strum::AsRefStr)]
pub(crate) enum InternalEvent {
    CloudCheckRequested,
    OfflineCloudCheckRetryRequested,
    CloudCheckFinished { outcome: CloudCheckOutcome, connected: bool },
    Restore { attempt_id: u64, event: CloudBackupRestoreEvent },
    RestoreInterrupted { attempt_id: u64 },
    WalletCreated { flow: CreatedWalletFlow },
    WalletCreationFailed { branch: OnboardingBranch, error: String },
    CompletionFailed { error: String },
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum CloudCheckState {
    Idle,
    InFlight,
    InFlightWithRetryQueued,
}

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
enum CloudBackupEnableIntent {
    #[default]
    Idle,
    WaitingForDiscovery,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum CloudRestoreDiscovery {
    Checking,
    BackupFound(Option<CloudRestoreProviderHint>),
    NoBackupFound,
    Inconclusive(CloudCheckIssue),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OnboardingCloudBackupEnableStart {
    ConfirmKnownBackup(Option<CloudRestoreProviderHint>),
    /// Backup folders were listed but none had its master key file, so no passkey could open one:
    /// they may have been syncing here or be left by a setup that stopped early
    ///
    /// The files may have arrived since the restore check, so Enable lists the cloud again rather
    /// than offering to create a new backup from what that check saw
    CheckCloudAgain,
    ChooseExistingOrNew,
    CreateNewPasskey,
}

impl OnboardingCloudBackupEnableStart {
    pub(crate) fn from_discovery(discovery: CloudRestoreDiscovery) -> Option<Self> {
        match discovery {
            CloudRestoreDiscovery::Checking => None,
            CloudRestoreDiscovery::BackupFound(hint) => Some(Self::ConfirmKnownBackup(hint)),
            CloudRestoreDiscovery::Inconclusive(CloudCheckIssue::BackupMetadataPending) => {
                Some(Self::CheckCloudAgain)
            }
            CloudRestoreDiscovery::Inconclusive(_) => Some(Self::ChooseExistingOrNew),
            CloudRestoreDiscovery::NoBackupFound => Some(Self::CreateNewPasskey),
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum RestoreOrigin {
    Welcome,
    BitcoinChoice,
    StorageChoice,
    HardwareImport,
    SoftwareImport,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum RestoreOffer {
    Available,
    AlertDismissed,
    Suppressed,
}

#[derive(Debug, Clone)]
pub(crate) struct InternalState {
    pub(crate) flow: FlowState,
    pub(crate) cloud_check: CloudCheckState,
    pub(crate) cloud_restore_discovery: CloudRestoreDiscovery,
    pub(crate) restore_offer: RestoreOffer,
    pub(crate) next_restore_attempt_id: u64,
    pub(crate) ui: OnboardingState,
    cloud_backup_enable_intent: CloudBackupEnableIntent,
}

impl InternalState {
    pub(crate) fn new(flow: FlowState) -> Self {
        let cloud_restore_discovery = CloudRestoreDiscovery::Checking;
        let restore_offer = RestoreOffer::Available;
        let ui = flow.ui_state(&cloud_restore_discovery, restore_offer);

        Self {
            flow,
            cloud_check: CloudCheckState::Idle,
            cloud_restore_discovery,
            restore_offer,
            next_restore_attempt_id: 1,
            ui,
            cloud_backup_enable_intent: CloudBackupEnableIntent::Idle,
        }
    }

    pub(crate) fn apply_user_action(
        &mut self,
        action: OnboardingAction,
        deferred: &mut DeferredSender<Message>,
    ) -> TransitionCommand {
        if matches!(action, OnboardingAction::BeginCloudBackupEnable)
            && self.cloud_restore_discovery == CloudRestoreDiscovery::Checking
            && matches!(self.flow, FlowState::CloudBackup(_))
        {
            self.cloud_backup_enable_intent = CloudBackupEnableIntent::WaitingForDiscovery;

            // onboarding restored from saved progress, such as after the app was killed during an
            // enable, never started discovery, so the enable starts it rather than waiting on a
            // check that would never finish
            return self.request_cloud_check();
        }

        // ids are only compared for equality, so allocating one per action is harmless
        let restore_attempt_id = self.next_restore_attempt_id;
        self.next_restore_attempt_id = self.next_restore_attempt_id.wrapping_add(1);
        let skip_restore = matches!(action, OnboardingAction::SkipRestore);
        let dismiss_alert = matches!(action, OnboardingAction::DismissCloudRestoreAlert);
        let command = self.flow.apply_user_action(
            action,
            self.cloud_restore_discovery.clone(),
            restore_attempt_id,
        );

        if matches!(command, TransitionCommand::CreateWallet(_)) || skip_restore {
            self.restore_offer = RestoreOffer::Suppressed;
        } else if dismiss_alert
            && self.restore_offer == RestoreOffer::Available
            && matches!(self.flow, FlowState::HardwareImport | FlowState::SoftwareImport { .. })
        {
            self.restore_offer = RestoreOffer::AlertDismissed;
        }

        let command = if command == TransitionCommand::RequestCloudCheck {
            self.cloud_restore_discovery = CloudRestoreDiscovery::Checking;
            self.request_cloud_check()
        } else {
            command
        };

        if !matches!(self.flow, FlowState::CloudBackup(_)) {
            self.cloud_backup_enable_intent = CloudBackupEnableIntent::Idle;
        }

        self.sync_ui(deferred);
        command
    }

    pub(crate) fn apply_event(
        &mut self,
        event: InternalEvent,
        deferred: &mut DeferredSender<Message>,
    ) -> TransitionCommand {
        match event {
            InternalEvent::CloudCheckRequested => self.request_cloud_check(),
            InternalEvent::OfflineCloudCheckRetryRequested => {
                self.request_offline_cloud_check_retry(deferred)
            }
            InternalEvent::CloudCheckFinished { outcome, connected } => {
                self.finish_cloud_check(outcome, connected, deferred)
            }
            event => {
                self.flow.apply_event(event, &mut self.cloud_restore_discovery, self.restore_offer);
                self.sync_ui(deferred);
                TransitionCommand::None
            }
        }
    }

    fn prepare_offline_cloud_check_retry(
        &mut self,
        deferred: &mut DeferredSender<Message>,
    ) -> bool {
        if self.cloud_restore_discovery
            != CloudRestoreDiscovery::Inconclusive(CloudCheckIssue::Offline)
            || !self.flow.prepare_for_cloud_check_retry()
        {
            return false;
        }

        self.cloud_restore_discovery = CloudRestoreDiscovery::Checking;
        self.sync_ui(deferred);
        true
    }

    fn request_cloud_check(&mut self) -> TransitionCommand {
        if self.cloud_check != CloudCheckState::Idle {
            return TransitionCommand::None;
        }

        self.cloud_check = CloudCheckState::InFlight;
        TransitionCommand::StartCloudCheck
    }

    fn request_offline_cloud_check_retry(
        &mut self,
        deferred: &mut DeferredSender<Message>,
    ) -> TransitionCommand {
        match self.cloud_check {
            CloudCheckState::InFlight | CloudCheckState::InFlightWithRetryQueued => {
                self.cloud_check = CloudCheckState::InFlightWithRetryQueued;
                TransitionCommand::None
            }
            CloudCheckState::Idle => {
                if !self.prepare_offline_cloud_check_retry(deferred) {
                    return TransitionCommand::None;
                }

                self.cloud_check = CloudCheckState::InFlight;
                TransitionCommand::StartCloudCheck
            }
        }
    }

    fn finish_cloud_check(
        &mut self,
        outcome: CloudCheckOutcome,
        connected: bool,
        deferred: &mut DeferredSender<Message>,
    ) -> TransitionCommand {
        let should_retry_offline_cloud_check = self.cloud_check
            == CloudCheckState::InFlightWithRetryQueued
            && connected
            && outcome == CloudCheckOutcome::Inconclusive(CloudCheckIssue::Offline);
        self.flow.apply_event(
            InternalEvent::CloudCheckFinished { outcome, connected },
            &mut self.cloud_restore_discovery,
            self.restore_offer,
        );
        self.cloud_check = CloudCheckState::Idle;

        if should_retry_offline_cloud_check && self.prepare_offline_cloud_check_retry(deferred) {
            self.cloud_check = CloudCheckState::InFlight;
            return TransitionCommand::StartCloudCheck;
        }

        let enable_was_requested = std::mem::take(&mut self.cloud_backup_enable_intent)
            == CloudBackupEnableIntent::WaitingForDiscovery;

        self.sync_ui(deferred);
        if enable_was_requested && matches!(self.flow, FlowState::CloudBackup(_)) {
            return self.cloud_restore_discovery.clone().enable_command();
        }

        TransitionCommand::None
    }

    pub(crate) fn sync_ui(&mut self, deferred: &mut DeferredSender<Message>) {
        let next = self.flow.ui_state(&self.cloud_restore_discovery, self.restore_offer);
        let old = &self.ui;

        deferred.queue_change(&old.branch, &next.branch, Message::Branch);
        deferred.queue_change(&old.created_words, &next.created_words, Message::CreatedWords);
        deferred.queue_change(
            &old.cloud_backup_enabled,
            &next.cloud_backup_enabled,
            Message::CloudBackupEnabled,
        );
        deferred.queue_change(
            &old.secret_words_saved,
            &next.secret_words_saved,
            Message::SecretWordsSaved,
        );
        deferred.queue_change(
            &old.cloud_restore_state,
            &next.cloud_restore_state,
            Message::CloudRestoreState,
        );
        deferred.queue_change(
            &old.cloud_restore_issue,
            &next.cloud_restore_issue,
            Message::CloudRestoreIssueChanged,
        );
        deferred.queue_change(
            &old.cloud_restore_provider_hint,
            &next.cloud_restore_provider_hint,
            Message::CloudRestoreProviderHintChanged,
        );
        deferred.queue_change(
            &old.should_offer_cloud_restore,
            &next.should_offer_cloud_restore,
            Message::ShouldOfferCloudRestore,
        );
        deferred.queue_change(
            &old.cloud_restore_alert_visible,
            &next.cloud_restore_alert_visible,
            Message::CloudRestoreAlertVisible,
        );
        deferred.queue_change(
            &old.restore_state,
            &next.restore_state,
            Message::RestoreStateChanged,
        );
        deferred.queue_change(&old.error, &next.error, Message::ErrorChanged);
        deferred.queue_change(&old.step, &next.step, Message::Step);

        self.ui = next;
    }
}

impl FlowState {
    pub(crate) fn terms(context: TermsContext) -> Self {
        Self::Terms { context, error: None }
    }

    pub(crate) fn apply_user_action(
        &mut self,
        action: OnboardingAction,
        discovery: CloudRestoreDiscovery,
        attempt_id: u64,
    ) -> TransitionCommand {
        use OnboardingAction as A;
        use OnboardingStorageSelection as Storage;

        let current = std::mem::replace(self, Self::Welcome { error: None });
        let mut command = TransitionCommand::None;

        *self = match (current, action) {
            (Self::Welcome { .. }, A::ContinueFromWelcome)
            | (Self::StorageChoice { .. }, A::Back) => Self::BitcoinChoice { error: None },

            (Self::BitcoinChoice { .. }, A::SelectHasBitcoin { has_bitcoin: true })
            | (Self::SoftwareImport { .. } | Self::HardwareImport, A::Back) => {
                Self::StorageChoice { error: None }
            }

            (Self::BitcoinChoice { .. }, A::Back) => Self::Welcome { error: None },
            (Self::BitcoinChoice { .. }, A::SelectHasBitcoin { has_bitcoin: false }) => {
                command = TransitionCommand::CreateWallet(OnboardingBranch::NewUser);
                Self::BitcoinChoice { error: None }
            }

            (Self::StorageChoice { .. }, A::SelectStorage { selection: Storage::Exchange }) => {
                command = TransitionCommand::CreateWallet(OnboardingBranch::Exchange);
                Self::StorageChoice { error: None }
            }

            (
                Self::StorageChoice { .. },
                A::SelectStorage { selection: Storage::HardwareWallet },
            ) => Self::HardwareImport,
            (
                Self::StorageChoice { .. },
                A::SelectStorage { selection: Storage::SoftwareWallet },
            ) => Self::SoftwareImport { error: None },
            (Self::SoftwareImport { .. }, A::CreateSoftwareWallet) => {
                command = TransitionCommand::CreateWallet(OnboardingBranch::SoftwareCreate);
                Self::SoftwareImport { error: None }
            }

            (Self::CreatingWallet(flow), A::ContinueWalletCreation)
            | (Self::SecretWords(flow) | Self::ExchangeFunding(flow), A::Back) => {
                Self::BackupWallet(flow)
            }
            (Self::BackupWallet(flow), A::ShowSecretWords) => Self::SecretWords(flow),
            (Self::SecretWords(mut flow), A::SecretWordsSaved) => {
                flow.secret_words_saved = true;
                Self::BackupWallet(flow)
            }

            (
                state @ Self::BackupWallet(CreatedWalletFlow { secret_words_saved: true, .. }),
                A::SecretWordsSaved,
            )
            | (
                state @ (Self::HardwareImport | Self::SoftwareImport { .. }),
                A::DismissCloudRestoreAlert,
            ) => state,

            (Self::BackupWallet(flow), A::OpenCloudBackup) => {
                Self::CloudBackup(CloudBackupFlow::CreatedWallet(flow))
            }
            (Self::SoftwareImport { .. }, A::SoftwareImportCompleted { wallet_id }) => {
                Self::CloudBackup(CloudBackupFlow::SoftwareImport { wallet_id })
            }

            (Self::HardwareImport, A::HardwareImportCompleted { wallet_id }) => {
                Self::CloudBackup(CloudBackupFlow::HardwareImport { wallet_id })
            }

            (state @ Self::CloudBackup(_), A::BeginCloudBackupEnable) => {
                command = discovery.enable_command();
                state
            }

            (Self::CloudBackup(mut backup), A::CloudBackupEnabled) => {
                if let CloudBackupFlow::CreatedWallet(flow) = &mut backup {
                    flow.cloud_backup_enabled = true;
                }

                Self::CloudBackupSuccess(backup)
            }

            (Self::CloudBackup(backup), A::SkipCloudBackup)
            | (Self::CloudBackupSuccess(backup), A::ContinueFromCloudBackupSuccess) => match backup
            {
                CloudBackupFlow::CreatedWallet(flow) => Self::BackupWallet(flow),
                CloudBackupFlow::SoftwareImport { wallet_id }
                | CloudBackupFlow::HardwareImport { wallet_id } => {
                    Self::terms(TermsContext::Imported(wallet_id))
                }
            },

            (Self::BackupWallet(flow), A::ContinueFromBackup)
                if flow.secret_words_saved || flow.cloud_backup_enabled =>
            {
                if flow.branch == OnboardingBranch::Exchange {
                    Self::ExchangeFunding(flow)
                } else {
                    Self::terms(TermsContext::Created((&flow).into()))
                }
            }

            (Self::ExchangeFunding(flow), A::ContinueFromExchangeFunding) => {
                Self::terms(TermsContext::Created((&flow).into()))
            }

            (Self::BitcoinChoice { .. }, A::OpenCloudRestore) => {
                Self::restore_entry_for(discovery, RestoreOrigin::BitcoinChoice)
            }
            (Self::StorageChoice { .. }, A::OpenCloudRestore) => {
                Self::restore_entry_for(discovery, RestoreOrigin::StorageChoice)
            }
            (Self::HardwareImport, A::OpenCloudRestore) => {
                Self::restore_entry_for(discovery, RestoreOrigin::HardwareImport)
            }
            (Self::SoftwareImport { .. }, A::OpenCloudRestore) => {
                Self::restore_entry_for(discovery, RestoreOrigin::SoftwareImport)
            }
            (Self::RestoreUnavailable { origin }, A::CheckCloudRestoreAgain) => {
                command = TransitionCommand::RequestCloudCheck;
                Self::CloudCheck { origin }
            }

            (
                Self::CloudCheck { origin } | Self::RestoreUnavailable { origin },
                A::ContinueSetup,
            )
            | (Self::RestoreOffer { origin, .. }, A::SkipRestore | A::Back)
            | (
                Self::RestoreOffline { origin } | Self::RestoreUnavailable { origin },
                A::ContinueWithoutCloudRestore | A::Back,
            )
            | (Self::RestoreFailed { origin, .. }, A::SkipRestore) => origin.flow_state(),

            (Self::RestoreOffer { origin, .. }, A::StartRestore)
            | (Self::RestoreFailed { origin, .. }, A::RetryRestore) => {
                command = TransitionCommand::StartRestore { attempt_id };
                Self::Restoring { origin, attempt_id, flow: CloudBackupRestoreFlow::Finding }
            }

            (Self::RestoreComplete(_), A::ContinueFromRestoreComplete) => {
                Self::terms(TermsContext::SelectLatestOrNew)
            }
            (Self::Terms { context, .. }, A::AcceptTerms) => {
                command = TransitionCommand::CompleteOnboarding(context.completion_target());
                Self::terms(context)
            }

            (state, action) => {
                warn!("Onboarding: invalid action={} flow={}", action.as_ref(), state.as_ref());
                state
            }
        };

        command
    }

    pub(crate) fn apply_event(
        &mut self,
        event: InternalEvent,
        cloud_restore_discovery: &mut CloudRestoreDiscovery,
        restore_offer: RestoreOffer,
    ) {
        use InternalEvent as Event;

        match event {
            Event::CloudCheckFinished { outcome, .. } => {
                *cloud_restore_discovery = outcome.into();
                let origin = match self {
                    Self::CloudCheck { origin } => *origin,
                    _ if restore_offer == RestoreOffer::Suppressed
                        || !matches!(
                            cloud_restore_discovery,
                            CloudRestoreDiscovery::BackupFound(_)
                        ) =>
                    {
                        return;
                    }
                    Self::Welcome { .. } => RestoreOrigin::Welcome,
                    Self::BitcoinChoice { .. } => RestoreOrigin::BitcoinChoice,
                    Self::StorageChoice { .. } => RestoreOrigin::StorageChoice,
                    _ => return,
                };

                *self = Self::restore_entry_for(cloud_restore_discovery.clone(), origin);
            }

            Event::Restore { attempt_id, event } => {
                let Self::Restoring { origin, attempt_id: current, flow } = self else { return };
                if *current != attempt_id {
                    return;
                }

                match event {
                    CloudBackupRestoreEvent::Progress(progress) => *flow = progress,
                    CloudBackupRestoreEvent::Complete(report) => {
                        *self = Self::RestoreComplete(report);
                    }

                    CloudBackupRestoreEvent::NoBackupFound => {
                        *cloud_restore_discovery = CloudRestoreDiscovery::NoBackupFound;
                        *self = Self::RestoreUnavailable { origin: *origin };
                    }

                    CloudBackupRestoreEvent::Failed(reason) => {
                        *self = Self::RestoreFailed {
                            origin: *origin,
                            failure: OnboardingRestoreFailure::Failed(reason),
                        };
                    }
                }
            }

            Event::RestoreInterrupted { attempt_id } => {
                if let Self::Restoring { origin, attempt_id: current, .. } = self
                    && *current == attempt_id
                {
                    warn!(
                        "Onboarding: restore attempt {attempt_id} ended without a terminal event"
                    );
                    *self = Self::RestoreFailed {
                        origin: *origin,
                        failure: OnboardingRestoreFailure::Interrupted,
                    };
                }
            }

            Event::WalletCreated { flow } if self.creation_error(flow.branch).is_some() => {
                *self = Self::CreatingWallet(flow);
            }

            Event::WalletCreationFailed { branch, error }
                if let Some(slot) = self.creation_error(branch) =>
            {
                warn!("Onboarding: wallet creation failed for {branch:?}: {error}");
                *slot = Some(OnboardingError::WalletCreationFailed);
            }

            Event::CompletionFailed { error } if let Self::Terms { error: slot, .. } = self => {
                warn!("Onboarding completion failed: {error}");
                *slot = Some(OnboardingError::CompletionFailed);
            }

            _ => warn!("Onboarding: invalid event={} flow={}", event.as_ref(), self.as_ref()),
        }
    }

    fn creation_error(&mut self, branch: OnboardingBranch) -> Option<&mut Option<OnboardingError>> {
        match (self, branch) {
            (Self::BitcoinChoice { error }, OnboardingBranch::NewUser)
            | (Self::StorageChoice { error }, OnboardingBranch::Exchange)
            | (Self::SoftwareImport { error }, OnboardingBranch::SoftwareCreate) => Some(error),
            _ => None,
        }
    }

    pub(crate) fn ui_state(
        &self,
        cloud_restore_discovery: &CloudRestoreDiscovery,
        restore_offer: RestoreOffer,
    ) -> OnboardingState {
        use OnboardingStep as Step;

        let should_offer_cloud_restore = restore_offer != RestoreOffer::Suppressed
            && matches!(cloud_restore_discovery, CloudRestoreDiscovery::BackupFound(_));
        let cloud_restore_alert_visible = should_offer_cloud_restore
            && restore_offer == RestoreOffer::Available
            && matches!(self, Self::HardwareImport | Self::SoftwareImport { .. });

        let mut state = OnboardingState {
            cloud_restore_state: cloud_restore_discovery.ui_state(),
            cloud_restore_issue: cloud_restore_discovery.issue(),
            cloud_restore_provider_hint: cloud_restore_discovery.provider_hint(),
            should_offer_cloud_restore,
            cloud_restore_alert_visible,
            ..OnboardingState::default()
        };

        state.step = match self {
            Self::CloudCheck { .. } => Step::CloudCheck,
            Self::RestoreOffer { .. } => Step::RestoreOffer,
            Self::RestoreOffline { .. } => Step::RestoreOffline,
            Self::RestoreUnavailable { .. } => Step::RestoreUnavailable,
            Self::Restoring { flow, .. } => {
                state.restore_state = OnboardingRestoreState::Restoring(flow.clone());
                Step::Restoring
            }

            Self::RestoreComplete(report) => {
                state.restore_state = OnboardingRestoreState::Complete(report.clone());
                Step::RestoreComplete
            }

            Self::RestoreFailed { failure, .. } => {
                state.restore_state = OnboardingRestoreState::Failed { failure: *failure };
                Step::RestoreFailed
            }

            Self::Welcome { .. } => Step::Welcome,
            Self::BitcoinChoice { .. } => Step::BitcoinChoice,
            Self::StorageChoice { .. } => Step::StorageChoice,
            Self::CreatingWallet(_) => Step::CreatingWallet,
            Self::BackupWallet(_) => Step::BackupWallet,
            Self::CloudBackup(_) => Step::CloudBackup,
            Self::CloudBackupSuccess(_) => Step::CloudBackupSuccess,
            Self::SecretWords(_) => Step::SecretWords,
            Self::ExchangeFunding(_) => Step::ExchangeFunding,
            Self::HardwareImport => Step::HardwareImport,
            Self::SoftwareImport { .. } => Step::SoftwareImport,
            Self::Terms { .. } => Step::Terms,
        };

        state.error = match self {
            Self::RestoreOffer { error, .. }
            | Self::Welcome { error }
            | Self::BitcoinChoice { error }
            | Self::StorageChoice { error }
            | Self::SoftwareImport { error }
            | Self::Terms { error, .. } => *error,
            _ => None,
        };

        state.branch = match self {
            Self::SoftwareImport { .. }
            | Self::CloudBackup(CloudBackupFlow::SoftwareImport { .. })
            | Self::CloudBackupSuccess(CloudBackupFlow::SoftwareImport { .. }) => {
                Some(OnboardingBranch::SoftwareImport)
            }
            Self::HardwareImport
            | Self::CloudBackup(CloudBackupFlow::HardwareImport { .. })
            | Self::CloudBackupSuccess(CloudBackupFlow::HardwareImport { .. }) => {
                Some(OnboardingBranch::Hardware)
            }
            _ => self.created_wallet().map(|flow| {
                state.created_words = flow.created_words.clone();
                state.cloud_backup_enabled = flow.cloud_backup_enabled;
                state.secret_words_saved = flow.secret_words_saved;
                flow.branch
            }),
        };

        state
    }

    fn created_wallet(&self) -> Option<&CreatedWalletFlow> {
        match self {
            Self::CreatingWallet(flow)
            | Self::BackupWallet(flow)
            | Self::CloudBackup(CloudBackupFlow::CreatedWallet(flow))
            | Self::CloudBackupSuccess(CloudBackupFlow::CreatedWallet(flow))
            | Self::SecretWords(flow)
            | Self::ExchangeFunding(flow) => Some(flow),
            _ => None,
        }
    }

    pub(crate) fn current_wallet_id(&self) -> Option<WalletId> {
        match self {
            Self::CloudBackup(backup) | Self::CloudBackupSuccess(backup) => match backup {
                CloudBackupFlow::SoftwareImport { wallet_id }
                | CloudBackupFlow::HardwareImport { wallet_id }
                | CloudBackupFlow::CreatedWallet(CreatedWalletFlow { wallet_id, .. }) => {
                    Some(wallet_id.clone())
                }
            },

            Self::Terms {
                context:
                    TermsContext::Imported(wallet_id)
                    | TermsContext::Created(OnboardingProgress::CreatedWallet { wallet_id, .. }),
                ..
            } => Some(wallet_id.clone()),
            _ => self.created_wallet().map(|flow| flow.wallet_id.clone()),
        }
    }

    pub(crate) fn word_validator(&self) -> Option<Arc<WordValidator>> {
        self.created_wallet().map(|flow| flow.word_validator.clone())
    }

    pub(crate) fn persisted_progress(&self) -> Option<OnboardingProgress> {
        match self {
            Self::Terms { context: TermsContext::Created(progress), .. } => Some(progress.clone()),
            _ => self.created_wallet().map(OnboardingProgress::from),
        }
    }

    fn restore_entry_for(
        cloud_restore_discovery: CloudRestoreDiscovery,
        origin: RestoreOrigin,
    ) -> Self {
        match cloud_restore_discovery {
            CloudRestoreDiscovery::Checking => Self::CloudCheck { origin },
            CloudRestoreDiscovery::BackupFound(_) => Self::RestoreOffer { origin, error: None },
            CloudRestoreDiscovery::NoBackupFound => Self::RestoreUnavailable { origin },
            CloudRestoreDiscovery::Inconclusive(issue) => {
                Self::restore_inconclusive_entry_for(issue, origin)
            }
        }
    }

    fn restore_inconclusive_entry_for(issue: CloudCheckIssue, origin: RestoreOrigin) -> Self {
        match issue {
            CloudCheckIssue::Offline => Self::RestoreOffline { origin },
            CloudCheckIssue::CloudUnavailable
            | CloudCheckIssue::BackupMetadataPending
            | CloudCheckIssue::Unknown => Self::RestoreOffer { origin, error: None },
        }
    }

    fn prepare_for_cloud_check_retry(&mut self) -> bool {
        match self {
            Self::RestoreOffer { origin, .. } | Self::RestoreOffline { origin } => {
                *self = Self::CloudCheck { origin: *origin };
                true
            }

            Self::CloudCheck { .. }
            | Self::Welcome { .. }
            | Self::BitcoinChoice { .. }
            | Self::StorageChoice { .. }
            | Self::HardwareImport
            | Self::SoftwareImport { .. } => true,
            _ => false,
        }
    }
}

impl TermsContext {
    pub(crate) fn completion_target(&self) -> CompletionTarget {
        let (wallet_id, post_onboarding) = match self {
            Self::SelectLatestOrNew => return CompletionTarget::SelectLatestOrNew,
            Self::Imported(wallet_id) => (wallet_id, PostOnboardingDestination::None),
            Self::Created(OnboardingProgress::CreatedWallet {
                wallet_id,
                cloud_backup_enabled,
                ..
            }) => {
                let destination = if *cloud_backup_enabled {
                    PostOnboardingDestination::None
                } else {
                    PostOnboardingDestination::VerifyWords
                };

                (wallet_id, destination)
            }
        };

        CompletionTarget::SelectWallet { wallet_id: wallet_id.clone(), post_onboarding }
    }
}

impl CloudRestoreDiscovery {
    fn enable_command(self) -> TransitionCommand {
        OnboardingCloudBackupEnableStart::from_discovery(self)
            .map_or(TransitionCommand::None, TransitionCommand::BeginCloudBackupEnable)
    }

    pub(crate) fn ui_state(&self) -> OnboardingCloudRestoreState {
        match self {
            Self::Checking => OnboardingCloudRestoreState::Checking,
            Self::BackupFound(_) => OnboardingCloudRestoreState::BackupFound,
            Self::NoBackupFound => OnboardingCloudRestoreState::NoBackupFound,
            Self::Inconclusive(_) => OnboardingCloudRestoreState::Inconclusive,
        }
    }

    fn issue(&self) -> Option<CloudCheckIssue> {
        match self {
            Self::Inconclusive(issue) => Some(*issue),
            _ => None,
        }
    }

    fn provider_hint(&self) -> Option<CloudRestoreProviderHint> {
        match self {
            Self::BackupFound(hint) => hint.clone(),
            _ => None,
        }
    }
}

impl From<CloudCheckOutcome> for CloudRestoreDiscovery {
    fn from(value: CloudCheckOutcome) -> Self {
        match value {
            CloudCheckOutcome::BackupFound(hint) => Self::BackupFound(hint),
            CloudCheckOutcome::NoBackupConfirmed => Self::NoBackupFound,
            CloudCheckOutcome::Inconclusive(issue) => Self::Inconclusive(issue),
        }
    }
}

impl RestoreOrigin {
    fn flow_state(self) -> FlowState {
        match self {
            Self::Welcome => FlowState::Welcome { error: None },
            Self::BitcoinChoice => FlowState::BitcoinChoice { error: None },
            Self::StorageChoice => FlowState::StorageChoice { error: None },
            Self::HardwareImport => FlowState::HardwareImport,
            Self::SoftwareImport => FlowState::SoftwareImport { error: None },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::deferred_sender::{MessageSender, SingleOrMany};

    #[test]
    fn in_flight_cloud_check_retry_request_queues_single_retry() {
        let mut state = InternalState::new(FlowState::Welcome { error: None });

        let (command, messages) = apply_event(&mut state, InternalEvent::CloudCheckRequested);

        assert_eq!(command, TransitionCommand::StartCloudCheck);
        assert_eq!(state.cloud_check, CloudCheckState::InFlight);
        assert!(messages.is_empty());

        let (command, messages) = apply_event(&mut state, InternalEvent::CloudCheckRequested);

        assert_eq!(command, TransitionCommand::None);
        assert_eq!(state.cloud_check, CloudCheckState::InFlight);
        assert!(messages.is_empty());

        let (command, messages) =
            apply_event(&mut state, InternalEvent::OfflineCloudCheckRetryRequested);

        assert_eq!(command, TransitionCommand::None);
        assert_eq!(state.cloud_check, CloudCheckState::InFlightWithRetryQueued);
        assert!(messages.is_empty());

        let (command, messages) =
            apply_event(&mut state, InternalEvent::OfflineCloudCheckRetryRequested);

        assert_eq!(command, TransitionCommand::None);
        assert_eq!(state.cloud_check, CloudCheckState::InFlightWithRetryQueued);
        assert!(messages.is_empty());
    }

    #[test]
    fn continue_setup_during_check_keeps_late_discovery_active() {
        let mut state =
            InternalState::new(FlowState::CloudCheck { origin: RestoreOrigin::Welcome });

        assert_eq!(
            apply_event(&mut state, InternalEvent::CloudCheckRequested).0,
            TransitionCommand::StartCloudCheck
        );

        let (command, _) = apply_action(&mut state, OnboardingAction::ContinueSetup);

        assert_eq!(command, TransitionCommand::None);
        assert_eq!(state.cloud_check, CloudCheckState::InFlight);
        assert_eq!(state.cloud_restore_discovery, CloudRestoreDiscovery::Checking);
        assert!(matches!(state.flow, FlowState::Welcome { error: None }));

        let (command, _) = apply_event(
            &mut state,
            InternalEvent::CloudCheckFinished {
                outcome: CloudCheckOutcome::BackupFound(None),
                connected: true,
            },
        );

        assert_eq!(command, TransitionCommand::None);
        assert_eq!(state.cloud_check, CloudCheckState::Idle);
        assert!(matches!(
            state.flow,
            FlowState::RestoreOffer { origin: RestoreOrigin::Welcome, error: None }
        ));
    }

    #[test]
    fn enable_requested_during_cloud_check_starts_after_discovery_finishes() {
        let mut state =
            InternalState::new(FlowState::CloudBackup(CloudBackupFlow::SoftwareImport {
                wallet_id: WalletId::preview_new(),
            }));

        assert_eq!(
            apply_event(&mut state, InternalEvent::CloudCheckRequested).0,
            TransitionCommand::StartCloudCheck
        );
        assert_eq!(
            apply_action(&mut state, OnboardingAction::BeginCloudBackupEnable).0,
            TransitionCommand::None
        );

        let (command, _) = apply_event(
            &mut state,
            InternalEvent::CloudCheckFinished {
                outcome: CloudCheckOutcome::NoBackupConfirmed,
                connected: true,
            },
        );

        assert_eq!(
            command,
            TransitionCommand::BeginCloudBackupEnable(
                OnboardingCloudBackupEnableStart::CreateNewPasskey
            )
        );
        assert_eq!(state.cloud_check, CloudCheckState::Idle);
    }

    #[test]
    fn enable_from_restored_progress_starts_the_discovery_it_waits_for() {
        let mut state =
            InternalState::new(FlowState::CloudBackup(CloudBackupFlow::SoftwareImport {
                wallet_id: WalletId::preview_new(),
            }));

        assert_eq!(
            apply_action(&mut state, OnboardingAction::BeginCloudBackupEnable).0,
            TransitionCommand::StartCloudCheck
        );
        assert_eq!(state.cloud_check, CloudCheckState::InFlight);

        let (command, _) = apply_event(
            &mut state,
            InternalEvent::CloudCheckFinished {
                outcome: CloudCheckOutcome::NoBackupConfirmed,
                connected: true,
            },
        );

        assert_eq!(
            command,
            TransitionCommand::BeginCloudBackupEnable(
                OnboardingCloudBackupEnableStart::CreateNewPasskey
            )
        );
    }

    #[test]
    fn repeated_enable_requests_during_cloud_check_coalesce() {
        let mut state =
            InternalState::new(FlowState::CloudBackup(CloudBackupFlow::SoftwareImport {
                wallet_id: WalletId::preview_new(),
            }));
        assert_eq!(
            apply_event(&mut state, InternalEvent::CloudCheckRequested).0,
            TransitionCommand::StartCloudCheck
        );

        for _ in 0..2 {
            assert_eq!(
                apply_action(&mut state, OnboardingAction::BeginCloudBackupEnable).0,
                TransitionCommand::None
            );
        }

        assert_eq!(
            apply_event(
                &mut state,
                InternalEvent::CloudCheckFinished {
                    outcome: CloudCheckOutcome::BackupFound(None),
                    connected: true,
                },
            )
            .0,
            TransitionCommand::BeginCloudBackupEnable(
                OnboardingCloudBackupEnableStart::ConfirmKnownBackup(None)
            )
        );
        assert_eq!(
            apply_event(
                &mut state,
                InternalEvent::CloudCheckFinished {
                    outcome: CloudCheckOutcome::BackupFound(None),
                    connected: true,
                },
            )
            .0,
            TransitionCommand::None
        );
    }

    #[test]
    fn late_backup_found_offers_restore_from_choice_steps() {
        let cases = [
            (FlowState::BitcoinChoice { error: None }, RestoreOrigin::BitcoinChoice),
            (FlowState::StorageChoice { error: None }, RestoreOrigin::StorageChoice),
        ];

        for (flow, expected_origin) in cases {
            let mut state = InternalState::new(flow);

            assert_eq!(
                apply_event(&mut state, InternalEvent::CloudCheckRequested).0,
                TransitionCommand::StartCloudCheck
            );

            let (command, _) = apply_event(
                &mut state,
                InternalEvent::CloudCheckFinished {
                    outcome: CloudCheckOutcome::BackupFound(None),
                    connected: true,
                },
            );

            assert_eq!(command, TransitionCommand::None);
            assert_eq!(state.cloud_check, CloudCheckState::Idle);
            assert_eq!(state.cloud_restore_discovery, CloudRestoreDiscovery::BackupFound(None));
            assert!(matches!(
                state.flow,
                FlowState::RestoreOffer { origin, error: None }
                    if origin == expected_origin
            ));
            assert_eq!(state.ui.step, OnboardingStep::RestoreOffer);
        }
    }

    #[test]
    fn late_backup_found_shows_once_only_alert_on_import_steps() {
        let cases = [
            (FlowState::HardwareImport, OnboardingStep::HardwareImport),
            (FlowState::SoftwareImport { error: None }, OnboardingStep::SoftwareImport),
        ];

        for (flow, expected_step) in cases {
            let mut state = InternalState::new(flow);

            assert_eq!(
                apply_event(&mut state, InternalEvent::CloudCheckRequested).0,
                TransitionCommand::StartCloudCheck
            );

            let (command, _) = apply_event(
                &mut state,
                InternalEvent::CloudCheckFinished {
                    outcome: CloudCheckOutcome::BackupFound(None),
                    connected: true,
                },
            );

            assert_eq!(command, TransitionCommand::None);
            assert_eq!(state.ui.step, expected_step);
            assert!(state.ui.should_offer_cloud_restore);
            assert!(state.ui.cloud_restore_alert_visible);

            let (command, _) = apply_action(&mut state, OnboardingAction::DismissCloudRestoreAlert);

            assert_eq!(command, TransitionCommand::None);
            assert_eq!(state.restore_offer, RestoreOffer::AlertDismissed);
            assert!(!state.ui.cloud_restore_alert_visible);

            assert_eq!(
                apply_event(&mut state, InternalEvent::CloudCheckRequested).0,
                TransitionCommand::StartCloudCheck
            );
            let (command, _) = apply_event(
                &mut state,
                InternalEvent::CloudCheckFinished {
                    outcome: CloudCheckOutcome::BackupFound(None),
                    connected: true,
                },
            );

            assert_eq!(command, TransitionCommand::None);
            assert_eq!(state.ui.step, expected_step);
            assert!(state.ui.should_offer_cloud_restore);
            assert!(!state.ui.cloud_restore_alert_visible);
        }
    }

    #[test]
    fn check_again_from_empty_reenters_checking_with_owned_request() {
        let mut state =
            InternalState::new(FlowState::RestoreUnavailable { origin: RestoreOrigin::Welcome });
        state.cloud_restore_discovery = CloudRestoreDiscovery::NoBackupFound;

        let (command, _) = apply_action(&mut state, OnboardingAction::CheckCloudRestoreAgain);

        assert_eq!(command, TransitionCommand::StartCloudCheck);
        assert_eq!(state.cloud_check, CloudCheckState::InFlight);
        assert_eq!(state.cloud_restore_discovery, CloudRestoreDiscovery::Checking);
        assert!(matches!(state.flow, FlowState::CloudCheck { origin: RestoreOrigin::Welcome }));
        assert_eq!(state.ui.step, OnboardingStep::CloudCheck);
        assert_eq!(state.ui.cloud_restore_state, OnboardingCloudRestoreState::Checking);

        let (command, _) = apply_action(&mut state, OnboardingAction::CheckCloudRestoreAgain);

        assert_eq!(command, TransitionCommand::None);
        assert_eq!(state.cloud_check, CloudCheckState::InFlight);
    }

    #[test]
    fn queued_cloud_check_retry_is_consumed_by_offline_finish() {
        let mut state =
            InternalState::new(FlowState::CloudCheck { origin: RestoreOrigin::Welcome });

        assert_eq!(
            apply_event(&mut state, InternalEvent::CloudCheckRequested).0,
            TransitionCommand::StartCloudCheck
        );
        assert_eq!(
            apply_event(&mut state, InternalEvent::OfflineCloudCheckRetryRequested).0,
            TransitionCommand::None
        );
        assert_eq!(state.cloud_check, CloudCheckState::InFlightWithRetryQueued);

        let (command, messages) = apply_event(
            &mut state,
            InternalEvent::CloudCheckFinished {
                outcome: CloudCheckOutcome::Inconclusive(CloudCheckIssue::Offline),
                connected: true,
            },
        );

        assert_eq!(command, TransitionCommand::StartCloudCheck);
        assert_eq!(state.cloud_check, CloudCheckState::InFlight);
        assert_eq!(state.cloud_restore_discovery, CloudRestoreDiscovery::Checking);
        assert!(matches!(state.flow, FlowState::CloudCheck { origin: RestoreOrigin::Welcome }));
        assert_eq!(state.ui.step, OnboardingStep::CloudCheck);
        assert_eq!(state.ui.cloud_restore_issue, None);
        assert!(messages.is_empty());
    }

    #[test]
    fn idle_cloud_check_transitions_start_finish_and_retry() {
        let mut state = InternalState::new(FlowState::Welcome { error: None });

        let (command, messages) = apply_event(&mut state, InternalEvent::CloudCheckRequested);

        assert_eq!(command, TransitionCommand::StartCloudCheck);
        assert_eq!(state.cloud_check, CloudCheckState::InFlight);
        assert!(messages.is_empty());

        let (command, _) = apply_event(
            &mut state,
            InternalEvent::CloudCheckFinished {
                outcome: CloudCheckOutcome::NoBackupConfirmed,
                connected: true,
            },
        );

        assert_eq!(command, TransitionCommand::None);
        assert_eq!(state.cloud_check, CloudCheckState::Idle);
        assert_eq!(state.cloud_restore_discovery, CloudRestoreDiscovery::NoBackupFound);
        assert!(matches!(state.flow, FlowState::Welcome { error: None }));

        state.cloud_restore_discovery =
            CloudRestoreDiscovery::Inconclusive(CloudCheckIssue::Offline);
        let (mut deferred, _) = deferred_sender();
        state.sync_ui(&mut deferred);

        let (command, _) = apply_event(&mut state, InternalEvent::OfflineCloudCheckRetryRequested);

        assert_eq!(command, TransitionCommand::StartCloudCheck);
        assert_eq!(state.cloud_check, CloudCheckState::InFlight);
        assert_eq!(state.cloud_restore_discovery, CloudRestoreDiscovery::Checking);
        assert!(matches!(state.flow, FlowState::Welcome { error: None }));
        assert_eq!(state.ui.cloud_restore_state, OnboardingCloudRestoreState::Checking);
        assert_eq!(state.ui.cloud_restore_issue, None);
    }

    fn apply_event(
        state: &mut InternalState,
        event: InternalEvent,
    ) -> (TransitionCommand, Vec<SingleOrMany<Message>>) {
        let (mut deferred, receiver) = deferred_sender();
        let command = state.apply_event(event, &mut deferred);
        drop(deferred);

        (command, receiver.try_iter().collect())
    }

    fn apply_action(
        state: &mut InternalState,
        action: OnboardingAction,
    ) -> (TransitionCommand, Vec<SingleOrMany<Message>>) {
        let (mut deferred, receiver) = deferred_sender();
        let command = state.apply_user_action(action, &mut deferred);
        drop(deferred);

        (command, receiver.try_iter().collect())
    }

    fn deferred_sender() -> (DeferredSender<Message>, flume::Receiver<SingleOrMany<Message>>) {
        let (sender, receiver) = flume::bounded(16);
        (DeferredSender::new(MessageSender::new(sender)), receiver)
    }
}
