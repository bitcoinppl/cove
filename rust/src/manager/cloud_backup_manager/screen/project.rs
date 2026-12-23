//! The projection of the supervisor's runtime and facts onto the exported screen
//!
//! Which body is on screen comes from the runtime, and every control's availability from the
//! same [`AdmissionSnapshot`] dispatch decides on, which the supervisor takes once per publish.
//! The reducer is read only for presentation content it is the one writer of: the Enable and
//! restore flows, the passkey, verification and sync state, the root prompt and the progress of
//! row and other-backup work. It never decides a body or an action

use std::collections::HashSet;

use cove_device::cloud_storage::CloudSyncHealth;

use super::ScreenInputs;
use super::controls::drawn_controls;
use super::notices::Notices;
use super::types::{
    CloudBackupActionAvailability, CloudBackupActionEntry, CloudBackupActions,
    CloudBackupConfiguredScreen, CloudBackupDisableScreen, CloudBackupDriveAccountSwitchRecovery,
    CloudBackupDriveAccountSwitchScreen, CloudBackupDriveAccountSwitchStage,
    CloudBackupExtraCopiesSection, CloudBackupFinishingDisableScreen, CloudBackupInventoryControl,
    CloudBackupListedRecord, CloudBackupListedRow, CloudBackupMenuControl,
    CloudBackupNotOnDeviceSection, CloudBackupOperationKind, CloudBackupOtherBackupsControl,
    CloudBackupOtherBackupsSection, CloudBackupProgressSection, CloudBackupRecoveryKind,
    CloudBackupRecoveryOperation, CloudBackupRejection, CloudBackupRowAction,
    CloudBackupRowActionKind, CloudBackupSavedPasskeyControl, CloudBackupSavedPasskeyLifecycle,
    CloudBackupSavedPasskeyScreen, CloudBackupScreen, CloudBackupScreenAction,
    CloudBackupScreenBody, CloudBackupSection, CloudBackupUnreadableKind,
    CloudBackupVerificationControl, CloudBackupVerificationSection, CloudBackupVerificationView,
    CloudBackupWalletsControl, CloudBackupWalletsSection,
};
use crate::manager::cloud_backup_manager::actors::supervisor::Runtime;
use crate::manager::cloud_backup_manager::admission::{
    Admission, AdmissionBody, AdmissionSnapshot, CoalescibleIntent, ContinuationOwner,
    EnableIntent, Rejection, ReviewExit, SwitchAdmission, UserIntent, evaluate_admission,
};
use crate::manager::cloud_backup_manager::delete_consent::DeleteConsents;
use crate::manager::cloud_backup_manager::inventory::{
    InventoryProgress, InventoryRows, InventoryView, ListedRecord,
};
use crate::manager::cloud_backup_manager::ops::CLOUD_BACKUP_LOAD_FAILED_MESSAGE;
use crate::manager::cloud_backup_manager::{
    CORRUPTED_CLOUD_BACKUP_STATE_MESSAGE, CloudBackupConfiguredState, CloudBackupEnableContext,
    CloudBackupEnableFlow, CloudBackupEnablePromptChoice, CloudBackupExclusiveOperation,
    CloudBackupInventoryIncompleteReason, CloudBackupNoticeKind, CloudBackupOtherBackupsState,
    CloudBackupPasskeyHint, CloudBackupPasskeyState, CloudBackupPasskeyUnlockHint,
    CloudBackupRestoreAllState, CloudBackupRestoreFlow, CloudBackupRootPrompt,
    CloudBackupSettingsRowStatus, CloudBackupStateReducer, CloudBackupSyncState,
    CloudBackupVerificationSource, CloudBackupVerificationState, DeepVerificationFailure,
};
use cove_cspp::backup_data::PasskeyProviderHint;

/// The screen for the runtime, the presentation and the other inputs as they stand
///
/// Pure: the same inputs give the same screen, so the harness can compare a fresh projection with
/// what the platform was sent
///
/// Every delete it offers carries the consent minted from the inventory under the configuration
/// in `inputs`, so the confirmation can hand back exactly what the user saw
pub(crate) fn project(
    runtime: &Runtime,
    presentation: &CloudBackupStateReducer,
    inputs: &ScreenInputs,
) -> CloudBackupScreen {
    // recovery goes to the platform beside the screen, so nothing here draws it
    let ScreenInputs {
        configuration,
        admission,
        inventory,
        notices,
        provider_hint,
        show_root_presentations,
        recovery: _,
    } = inputs;

    let (configuration, show_root_presentations) = (*configuration, *show_root_presentations);
    let provider_hint = provider_hint.as_ref();
    let inventory = inventory.view();
    let consents = inventory.delete_consents(configuration);
    let body = body(runtime, admission, presentation, &inventory, &consents, provider_hint);
    let settings_row = settings_row(&body, notices, presentation);
    let root_prompt = root_prompt(&body, presentation, show_root_presentations);
    let actions = global_actions(&body, &root_prompt, notices, admission, &consents);

    let mut screen = CloudBackupScreen {
        body,
        settings_row,
        heal_notice: notices.heal,
        last_outcome: notices.last_outcome.clone(),
        root_prompt,
        actions,
    };

    if !show_root_presentations {
        screen.hide_root_presentations();
    }

    screen
}

/// The prompt to raise over the app, if the body has one to raise
///
/// The decoy PIN must open a Cove that gives no hint of the main wallets' Cloud Backup, so decoy
/// mode never raises one. The Cloud Backup settings that could answer it are hidden there too
fn root_prompt(
    body: &CloudBackupScreenBody,
    presentation: &CloudBackupStateReducer,
    show_root_presentations: bool,
) -> CloudBackupRootPrompt {
    if !show_root_presentations {
        return CloudBackupRootPrompt::None;
    }

    match body {
        CloudBackupScreenBody::Enabling(_) | CloudBackupScreenBody::Configured(_) => {
            presentation.root_prompt()
        }
        _ => CloudBackupRootPrompt::None,
    }
}

/// The body the runtime is in, drawn with the reducer's content for it
fn body(
    runtime: &Runtime,
    admission: &AdmissionSnapshot,
    presentation: &CloudBackupStateReducer,
    inventory: &InventoryView,
    consents: &DeleteConsents<'_>,
    provider_hint: Option<&PasskeyProviderHint>,
) -> CloudBackupScreenBody {
    use AdmissionBody as B;

    // a switch step that failed needs the user whatever the record says, since a failed
    // finalize comes after the record is gone
    if let Some(recovery) = presentation.drive_account_switch_recovery() {
        return CloudBackupScreenBody::DriveAccountSwitch(CloudBackupDriveAccountSwitchScreen {
            stage: CloudBackupDriveAccountSwitchStage::NeedsAttention(recovery),
        });
    }

    // whichever work registered it, a passkey waiting to be confirmed owns the screen while
    // nothing runs: confirming it is the only way that work goes on
    if let Some(owner) = admission.paused_on_saved_passkey() {
        return CloudBackupScreenBody::SavedPasskeyConfirmation(saved_passkey_screen(
            owner, admission,
        ));
    }

    match admission.body {
        B::Disabled => match presentation.enable_flow() {
            Some(flow) if enable_waits_on_user(flow) => {
                CloudBackupScreenBody::Enabling(flow.clone())
            }
            _ => CloudBackupScreenBody::Disabled,
        },
        // the wipe leaves Cloud Backup off, and every control says why it can't run meanwhile
        B::Resetting => CloudBackupScreenBody::Disabled,
        B::Enabling => enabling(presentation),
        B::Restoring => restoring(presentation),
        B::PendingEnableRecovery => match admission.running {
            Some(operation) if is_enable(operation) => enabling(presentation),
            Some(CloudBackupExclusiveOperation::Restore) => restoring(presentation),
            // the admission body came from this runtime, so it holds the recovery
            _ => runtime.pending_enable_recovery().cloned().map_or(
                CloudBackupScreenBody::Disabled,
                CloudBackupScreenBody::PendingEnableRecovery,
            ),
        },
        B::DriveAccountSwitch => {
            CloudBackupScreenBody::DriveAccountSwitch(CloudBackupDriveAccountSwitchScreen {
                stage: drive_account_switch_stage(admission),
            })
        }
        B::Configured => CloudBackupScreenBody::Configured(configured_screen(
            runtime,
            admission,
            presentation,
            inventory,
            consents,
            provider_hint,
        )),
        B::FinishingDisable => {
            CloudBackupScreenBody::FinishingDisable(CloudBackupFinishingDisableScreen {
                stage: runtime.finishing_disable_stage(),
            })
        }
        B::LoadFailed => CloudBackupScreenBody::LoadFailed,
        B::Corrupted => CloudBackupScreenBody::Corrupted,
    }
}

/// An Enable that stopped on a prompt the reducer holds, with no operation running
///
/// One paused on its saved passkey is not here: the paused work owns the screen, in `body`
fn enable_waits_on_user(flow: &CloudBackupEnableFlow) -> bool {
    match flow {
        CloudBackupEnableFlow::AwaitingForceNewConfirmation(..)
        | CloudBackupEnableFlow::AwaitingPasskeyChoice(_) => true,
        CloudBackupEnableFlow::AwaitingSavedPasskeyConfirmation(_)
        | CloudBackupEnableFlow::DiscoveringExistingBackup
        | CloudBackupEnableFlow::CreatingPasskey
        | CloudBackupEnableFlow::ConfirmingSavedPasskey
        | CloudBackupEnableFlow::UploadingInitialBackup { .. }
        | CloudBackupEnableFlow::RetryingUploadWithStagedMaterial { .. }
        | CloudBackupEnableFlow::WaitingForPasskeyAvailability => false,
    }
}

/// A recorded switch with no failed step that isn't paused on its saved passkey: stopped when
/// admission says it needs the user anyway, otherwise moving on its own
fn drive_account_switch_stage(admission: &AdmissionSnapshot) -> CloudBackupDriveAccountSwitchStage {
    match admission.drive_account_switch {
        SwitchAdmission::NeedsAttention { .. } => {
            CloudBackupDriveAccountSwitchStage::NeedsAttention(
                CloudBackupDriveAccountSwitchRecovery {
                    message: DRIVE_ACCOUNT_SWITCH_STOPPED_MESSAGE.into(),
                },
            )
        }
        SwitchAdmission::None => CloudBackupDriveAccountSwitchStage::Switching,
    }
}

const DRIVE_ACCOUNT_SWITCH_STOPPED_MESSAGE: &str =
    "Cloud Backup stopped while changing Google accounts. Try again to finish.";

/// The confirmation of work paused on the passkey it registered, with the exits admission takes
/// for that work and no other: Confirm continues any of them, and Discard ends any but a switch's
/// reinitialize
fn saved_passkey_screen(
    owner: ContinuationOwner,
    admission: &AdmissionSnapshot,
) -> CloudBackupSavedPasskeyScreen {
    use CloudBackupSavedPasskeyControl as C;
    use CloudBackupSavedPasskeyLifecycle as L;

    let lifecycle = match owner {
        ContinuationOwner::Enable => L::Enable,
        ContinuationOwner::Reinitialize => L::Reinitialize,
        ContinuationOwner::DriveAccountSwitch(_) => L::DriveAccountSwitch,
    };

    let (title, message) = match lifecycle {
        L::Enable => (SAVED_PASSKEY_TITLE, ENABLE_SAVED_PASSKEY_MESSAGE),
        L::Reinitialize => (NEW_SAVED_PASSKEY_TITLE, REINITIALIZE_SAVED_PASSKEY_MESSAGE),
        L::DriveAccountSwitch => {
            (NEW_SAVED_PASSKEY_TITLE, DRIVE_ACCOUNT_SWITCH_SAVED_PASSKEY_MESSAGE)
        }
    };

    // every control the confirmation has, kept where admission takes its intent
    let controls = [C::Confirm, C::Discard]
        .into_iter()
        .filter(|control| evaluate_admission(&control.intent(), admission) == Admission::Accepted)
        .collect();

    CloudBackupSavedPasskeyScreen {
        lifecycle,
        title: title.into(),
        message: message.into(),
        controls,
    }
}

const SAVED_PASSKEY_TITLE: &str = "Confirm your passkey";
const NEW_SAVED_PASSKEY_TITLE: &str = "Confirm your new passkey";

const ENABLE_SAVED_PASSKEY_MESSAGE: &str = "Your passkey was saved. Cove needs to confirm it once \
     before turning on Cloud Backup. If it doesn't appear right away, search for it in your \
     passkey or password manager app.";

// confirming uploads the new backup and switches to it, so nothing is replaced before then, and
// Discard deletes only what the reinitialize wrote
const REINITIALIZE_SAVED_PASSKEY_MESSAGE: &str = "Your new passkey was saved. Once Cove confirms \
     it, a new cloud backup protected by this passkey replaces your current one. If you cancel, \
     your current backup stays as it is.";

const DRIVE_ACCOUNT_SWITCH_SAVED_PASSKEY_MESSAGE: &str = "Cove created a passkey for Cloud \
     Backup in the selected Google account. Confirm it was saved to finish switching accounts.";

fn is_enable(operation: CloudBackupExclusiveOperation) -> bool {
    use CloudBackupExclusiveOperation as Op;

    matches!(operation, Op::Enable | Op::EnableForceNew | Op::EnableNoDiscovery)
}

/// A running Enable, with the step the reducer last heard of, or the first one before it has
fn enabling(presentation: &CloudBackupStateReducer) -> CloudBackupScreenBody {
    let flow = presentation
        .enable_flow()
        .cloned()
        .unwrap_or(CloudBackupEnableFlow::DiscoveringExistingBackup);

    CloudBackupScreenBody::Enabling(flow)
}

/// A running restore, with the progress the reducer last heard of, or the first step before it has
fn restoring(presentation: &CloudBackupStateReducer) -> CloudBackupScreenBody {
    let flow = presentation.restore_flow().cloned().unwrap_or(CloudBackupRestoreFlow::Finding);
    CloudBackupScreenBody::Restoring(flow)
}

fn configured_screen(
    runtime: &Runtime,
    admission: &AdmissionSnapshot,
    presentation: &CloudBackupStateReducer,
    inventory: &InventoryView,
    consents: &DeleteConsents<'_>,
    provider_hint: Option<&PasskeyProviderHint>,
) -> CloudBackupConfiguredScreen {
    let configured = presentation.configured_presentation();
    let view = CloudBackupVerificationView {
        state: configured.verification.clone(),
        presentation: configured.verification_presentation.clone(),
        recovery: recovery_operation(admission.running),
    };

    let mut sections = Vec::new();

    // the verification sits near the bottom, so what to unlock before verifying again after a
    // passkey request that didn't finish goes first, where the user lands
    let unlock_hint = (configured.verification == CloudBackupVerificationState::NotCompleted)
        .then(|| CloudBackupPasskeyUnlockHint::for_provider(provider_hint))
        .flatten();

    if let Some(hint) = &unlock_hint {
        sections.push(CloudBackupSection::PasskeyUnlock(hint.clone()));
    }

    if configured.passkey != CloudBackupPasskeyState::Available {
        sections.push(CloudBackupSection::PasskeyCard(configured.passkey.clone()));
    }

    let passkey_hint = provider_hint
        .filter(|_| configured.passkey.shows_provider_hint())
        .map(CloudBackupPasskeyHint::from_provider_hint);

    // the progress section is the inventory's alone; a running verification draws in its own
    // section, where it was started, so starting one doesn't move the rows above it
    if let Some(progress) = inventory.progress {
        sections.push(CloudBackupSection::Progress(inventory_progress(progress, &configured)));
    }

    let last_sync = inventory.rows.as_ref().and_then(|rows| rows.last_sync);
    if let Some(rows) = &inventory.rows {
        push_inventory_sections(&mut sections, rows, inventory, &configured, admission, consents);
    }

    if inventory.other_backups != CloudBackupOtherBackupsState::NotChecked {
        let controls = other_backups_controls(&inventory.other_backups);
        sections.push(CloudBackupSection::OtherBackups(CloudBackupOtherBackupsSection {
            state: inventory.other_backups.clone(),
            operation: inventory.other_backups_operation.clone(),
            controls,
        }));
    }

    // verification sits below the inventory, just above Turn Off
    let controls = verification_controls(&configured, consents);
    let verification = CloudBackupVerificationSection { view, controls, unlock_hint };
    sections.push(CloudBackupSection::Verification(verification));

    sections.push(CloudBackupSection::TurnOff);

    CloudBackupConfiguredScreen {
        sections,
        menu: menu(),
        last_sync,
        sync_health: configured.sync_health,
        disable: runtime.disable_screen(),
        passkey_hint,
    }
}

/// The inventory's loading or failed section, with the account action Drive access needs when
/// that is what failed
///
/// A bound account that is gone offers only Switch: Reconnect and Check Again would ask Google
/// for the same missing account and fail again at once
fn inventory_progress(
    progress: InventoryProgress,
    configured: &CloudBackupConfiguredState,
) -> CloudBackupProgressSection {
    use CloudBackupInventoryControl as C;

    let reason = match progress {
        InventoryProgress::Checking => return CloudBackupProgressSection::InventoryChecking,
        InventoryProgress::Incomplete(reason) => reason,
    };

    let controls = match DriveAccountAction::for_inventory(reason, &configured.sync_health) {
        Some(DriveAccountAction::Switch) => vec![C::SwitchDriveAccount],
        Some(DriveAccountAction::Reconnect) => vec![C::ReconnectDrive, C::CheckAgain],
        None => vec![C::CheckAgain],
    };

    CloudBackupProgressSection::InventoryIncomplete { reason, controls }
}

/// The controls the verification section draws for the state it shows
///
/// A failure names the one recovery it allows: another verification, or a rebuild; a backup only
/// a newer Cove can read has none here
fn verification_controls(
    configured: &CloudBackupConfiguredState,
    consents: &DeleteConsents<'_>,
) -> Vec<CloudBackupVerificationControl> {
    use CloudBackupVerificationControl as C;
    use CloudBackupVerificationState as S;

    match &configured.verification {
        S::NotVerified | S::Required | S::Verified { .. } | S::NotCompleted => vec![C::Verify],
        // the delete names the records the inventory listed as undecryptable, so it waits for
        // the listing
        S::NeedsAttention { report, .. } if report.wallet_issues.decryption_failed > 0 => {
            match consents.undecryptable_batch() {
                Some(consent) => vec![C::DeleteUnreadableBackups { consent }, C::Verify],
                None => vec![C::Verify],
            }
        }
        S::NeedsAttention { .. } => vec![C::Verify],
        // the progress section draws a running verification
        S::Running => Vec::new(),
        // the wait for the upload's confirmation offers what unblocks it, if anything does
        S::AwaitingUploadConfirmation => {
            let retry = matches!(configured.sync, CloudBackupSyncState::Failed(_));
            let account = DriveAccountAction::for_sync_health(&configured.sync_health);
            let reconnect = account == Some(DriveAccountAction::Reconnect);
            let switch = account == Some(DriveAccountAction::Switch);
            [
                (retry, C::RetryUpload),
                (reconnect, C::ReconnectDrive),
                (switch, C::SwitchDriveAccount),
            ]
            .into_iter()
            .filter_map(|(drawn, control)| drawn.then_some(control))
            .collect()
        }
        S::Failed(failure) => match failure {
            // verifying again reads the same gone account, so it offers the switch instead
            DeepVerificationFailure::Retry { .. } => {
                match DriveAccountAction::for_sync_health(&configured.sync_health) {
                    Some(DriveAccountAction::Switch) => vec![C::SwitchDriveAccount],
                    _ => vec![C::Verify],
                }
            }
            DeepVerificationFailure::RecreateManifest { .. } => {
                vec![C::Recover { kind: CloudBackupRecoveryKind::RecreateManifest }]
            }
            DeepVerificationFailure::ReinitializeBackup { .. } => {
                vec![C::Recover { kind: CloudBackupRecoveryKind::ReinitializeBackup }]
            }
            // the backup is newer than this Cove: verifying again can't read it either
            DeepVerificationFailure::UnsupportedVersion { .. } => Vec::new(),
        },
    }
}

/// What Google Drive needs from the user before it can be read again; the iCloud provider never
/// reports either
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DriveAccountAction {
    /// Authorize the bound account again
    Reconnect,
    /// The bound account is no longer on this device, so only another account can be used
    Switch,
}

impl DriveAccountAction {
    fn for_sync_health(sync_health: &CloudSyncHealth) -> Option<Self> {
        match sync_health {
            CloudSyncHealth::AuthorizationRequired(_) => Some(Self::Reconnect),
            CloudSyncHealth::AccountUnavailable(_) => Some(Self::Switch),
            _ => None,
        }
    }

    /// A gone account from either the listing or sync health outranks a Reconnect from the
    /// other, since Reconnect can't succeed while the account is gone
    fn for_inventory(
        reason: CloudBackupInventoryIncompleteReason,
        sync_health: &CloudSyncHealth,
    ) -> Option<Self> {
        let from_reason = match reason {
            CloudBackupInventoryIncompleteReason::AuthorizationRequired => Some(Self::Reconnect),
            CloudBackupInventoryIncompleteReason::AccountUnavailable => Some(Self::Switch),
            _ => None,
        };

        [from_reason, Self::for_sync_health(sync_health)]
            .into_iter()
            .flatten()
            .max_by_key(|action| *action == Self::Switch)
    }
}

/// Recover and Delete while there are other backups to act on, and Check Again after a check
/// that failed
fn other_backups_controls(
    state: &CloudBackupOtherBackupsState,
) -> Vec<CloudBackupOtherBackupsControl> {
    use CloudBackupOtherBackupsControl as C;

    match state {
        CloudBackupOtherBackupsState::Loaded { summary } if summary.namespace_count > 0 => {
            vec![C::Recover, C::Delete]
        }
        // checking again would ask Google for the same missing account; the inventory's section
        // offers the switch that fixes both
        CloudBackupOtherBackupsState::LoadFailed {
            reason: CloudBackupInventoryIncompleteReason::AccountUnavailable,
        } => Vec::new(),
        CloudBackupOtherBackupsState::LoadFailed { .. } => vec![C::CheckAgain],
        CloudBackupOtherBackupsState::NotChecked
        | CloudBackupOtherBackupsState::Checking
        | CloudBackupOtherBackupsState::Loaded { .. } => Vec::new(),
    }
}

/// Android's top-bar menu: the account switch, for any configured backup
///
/// A rebuild is not a menu entry: on a backup that verifies, recreating the index or
/// reinitializing replaces what the cloud holds with this device's wallets, so it is offered only
/// as the recovery a failed verification names
fn menu() -> Vec<CloudBackupMenuControl> {
    vec![CloudBackupMenuControl::SwitchDriveAccount]
}

/// The wallets, Not on This Device and Extra Copies sections, in that order
fn push_inventory_sections(
    sections: &mut Vec<CloudBackupSection>,
    rows: &InventoryRows,
    inventory: &InventoryView,
    configured: &CloudBackupConfiguredState,
    admission: &AdmissionSnapshot,
    consents: &DeleteConsents<'_>,
) {
    let (extra_copies, not_on_device): (Vec<_>, Vec<_>) = rows
        .listed
        .iter()
        .map(|listed| listed_row(listed, rows.copy_has_current_backup(listed), admission, consents))
        .partition(|row| matches!(row.record, CloudBackupListedRecord::ExtraCopy { .. }));

    // the list of wallets waiting to upload offers to upload them, unless the bound account is
    // gone, where an upload can't start and the switch is the way forward
    let account_gone = DriveAccountAction::for_sync_health(&configured.sync_health)
        == Some(DriveAccountAction::Switch);
    let controls = if rows.needs_sync.is_empty() || account_gone {
        Vec::new()
    } else {
        vec![CloudBackupWalletsControl::SyncNow]
    };

    sections.push(CloudBackupSection::Wallets(CloudBackupWalletsSection {
        up_to_date: rows.up_to_date.clone(),
        needs_sync: rows.needs_sync.clone(),
        sync: configured.sync.clone(),
        controls,
    }));

    if !not_on_device.is_empty() || inventory.restore_all != CloudBackupRestoreAllState::NotShown {
        sections.push(CloudBackupSection::NotOnDevice(CloudBackupNotOnDeviceSection {
            rows: not_on_device,
            restore_all: inventory.restore_all.clone(),
            operation: inventory.cloud_only_operation.clone(),
        }));
    }

    if !extra_copies.is_empty() {
        sections.push(CloudBackupSection::ExtraCopies(CloudBackupExtraCopiesSection {
            rows: extra_copies,
        }));
    }
}

/// The rebuild a verification recovery runs, read from the running operation
fn recovery_operation(
    running: Option<CloudBackupExclusiveOperation>,
) -> CloudBackupRecoveryOperation {
    use CloudBackupExclusiveOperation as Op;

    match running {
        Some(Op::RecreateManifest) => CloudBackupRecoveryOperation::RecreatingManifest,
        Some(Op::ReinitializeBackup | Op::VerifyReinitializedBackup) => {
            CloudBackupRecoveryOperation::ReinitializingBackup
        }
        _ => CloudBackupRecoveryOperation::Idle,
    }
}

/// A listed row with the controls its kind allows; `copy_replaced` says a wallet an
/// extra copy copies has its own current backup
///
/// Whether a row offers Delete is the consent's rule, so the projection and dispatch decide it the
/// same way, and the Delete carries the consent that names what it confirms
fn listed_row(
    listed: &ListedRecord,
    copy_replaced: bool,
    admission: &AdmissionSnapshot,
    consents: &DeleteConsents<'_>,
) -> CloudBackupListedRow {
    use CloudBackupRowActionKind as R;
    use CloudBackupUnreadableKind::{Decrypt, NotDownloadable, Parse, Provider};

    let ListedRecord { record_id, record, .. } = listed.clone();
    let restore = (R::Restore, UserIntent::RestoreCloudWallet(record_id.clone()));
    let check_again = (R::CheckAgain, UserIntent::RefreshDetail);
    let verify = (
        R::Verify,
        UserIntent::StartVerification {
            source: CloudBackupVerificationSource::CloudBackupDetail,
            discoverable: false,
        },
    );
    let delete = consents.row(listed, copy_replaced).map(|consent| {
        let kind = R::Delete { confirmation: consent.confirmation(), consent: consent.clone() };
        (kind, UserIntent::DeleteCloudWallet(consent))
    });

    let controls = match &record {
        CloudBackupListedRecord::NotOnDevice { .. } => {
            std::iter::once(restore).chain(delete).collect()
        }
        // an extra copy may go only once a wallet it copies has its own current backup
        CloudBackupListedRecord::ExtraCopy { .. } => match delete {
            Some(delete) => vec![delete],
            None => vec![(R::BackUpFirst, UserIntent::SyncUnsynced), check_again],
        },
        CloudBackupListedRecord::Unsupported => delete.into_iter().collect(),
        // only a failure of the key this configuration verified can be deleted; otherwise the
        // key is verified first
        CloudBackupListedRecord::Unreadable { kind: Decrypt | Parse, .. } => {
            vec![delete.unwrap_or(verify), check_again]
        }
        CloudBackupListedRecord::Unreadable { kind: NotDownloadable | Provider, .. } => {
            vec![check_again]
        }
        // Verify saves only the namespace's own key, so a wallet under another key is reached by
        // its own Restore, which reads with the key the wrapper holds
        CloudBackupListedRecord::Unchecked => vec![verify, restore],
    };

    let actions = controls
        .into_iter()
        .map(|(action, intent): (_, UserIntent)| CloudBackupRowAction {
            action,
            availability: availability(&intent, admission),
        })
        .collect();

    CloudBackupListedRow { record_id, record, actions }
}

/// One entry for each action the body, its sections, the root prompt and the heal notice draw,
/// with what admission decides for it
fn global_actions(
    body: &CloudBackupScreenBody,
    root_prompt: &CloudBackupRootPrompt,
    notices: &Notices,
    admission: &AdmissionSnapshot,
    consents: &DeleteConsents<'_>,
) -> CloudBackupActions {
    let mut seen = HashSet::new();
    let entries = drawn_controls(body, root_prompt, notices.heal.as_ref())
        .into_iter()
        .map(|drawn| drawn.action)
        .filter(|action| seen.insert(*action))
        .filter_map(|action| {
            let intent = intent_for(action, admission, consents)?;
            Some(CloudBackupActionEntry { action, availability: availability(&intent, admission) })
        })
        .collect();

    CloudBackupActions { entries }
}

/// The intent a control dispatches, as admission sees it, or `None` for the batch delete with
/// nothing listed, which draws no control
///
/// Payloads that don't change admission take a fixed value: a verification source decides what
/// the started work does, not whether it may start. A prompt choice and a review id do decide, so
/// each Enable prompt choice has its own action, and Confirm carries the review under review. The
/// batch delete carries the consent its control draws
fn intent_for(
    action: CloudBackupScreenAction,
    admission: &AdmissionSnapshot,
    consents: &DeleteConsents<'_>,
) -> Option<UserIntent> {
    use CloudBackupScreenAction as A;
    use UserIntent as I;

    let intent = match action {
        A::Enable => I::Enable(EnableIntent::Standard, CloudBackupEnableContext::settings_manual()),
        A::RestoreFromCloudBackup => I::RestoreFromCloudBackup,
        A::CancelRestore => I::CancelRestore,
        A::ConfirmSavedPasskey => I::ConfirmSavedPasskey,
        A::AcceptEnablePromptUseExisting => {
            I::AcceptEnablePrompt(CloudBackupEnablePromptChoice::UseExisting)
        }
        A::AcceptEnablePromptCreateNew => {
            I::AcceptEnablePrompt(CloudBackupEnablePromptChoice::CreateNew)
        }
        A::DiscardPendingEnable => I::DiscardPendingEnable,
        A::ConfirmPendingEnableCleanup => I::ConfirmPendingEnableCleanup,
        A::Verify => I::StartVerification {
            source: CloudBackupVerificationSource::CloudBackupDetail,
            discoverable: false,
        },
        A::RepairPasskey => I::RepairPasskey { no_discovery: false },
        A::SyncUnsynced => I::SyncUnsynced,
        A::RefreshDetail => I::RefreshDetail,
        A::RecreateManifest => I::RecreateManifest,
        A::ReinitializeBackup => I::ReinitializeBackup,
        A::StartRestoreAll => I::StartRestoreAll,
        A::RetryRestoreAllRemaining => I::RetryRestoreAllRemaining,
        A::CancelRestoreAll => I::CancelRestoreAll,
        A::DeleteUnreadableBackups => {
            I::DeleteUndecryptableWalletBackups(consents.undecryptable_batch()?)
        }
        A::RecoverOtherBackups => I::RecoverOtherBackups,
        A::DeleteOtherBackups => I::DeleteOtherBackups,
        A::TurnOff => I::TurnOff,
        A::ConfirmDisable => {
            I::ConfirmDisable { review_id: admission.turn_off.review_id().unwrap_or_default() }
        }
        A::CancelDisable => I::CancelDisable,
        A::RestoreFirst => I::LeaveReview {
            review_id: admission.turn_off.review_id().unwrap_or_default(),
            to: ReviewExit::RestoreFirst,
        },
        A::VerifyFirst => I::LeaveReview {
            review_id: admission.turn_off.review_id().unwrap_or_default(),
            to: ReviewExit::VerifyFirst,
        },
        A::ResumeDisable => I::ResumeDisable,
        A::StopUsingOnThisDevice => I::StopUsingOnThisDevice,
        A::DismissHealNotice => I::DismissNotice(CloudBackupNoticeKind::Heal),
        A::ReconnectDrive => I::ReconnectDrive,
        A::SwitchDriveAccount => I::SwitchDriveAccount,
        A::RetryDriveAccountSwitchRecovery => I::RetryDriveAccountSwitchRecovery,
        A::CancelDriveAccountSwitch => I::CancelDriveAccountSwitch,
        A::RetryLoad => I::RetryLoad,
        A::ResetOnThisDevice => I::ResetOnThisDevice,
    };

    Some(intent)
}

/// Whether a control is enabled: a tap that would coalesce into the same running work shows that
/// work as the reason, and a tap that joins a refresh or sync stays enabled
fn availability(
    intent: &UserIntent,
    admission: &AdmissionSnapshot,
) -> CloudBackupActionAvailability {
    match evaluate_admission(intent, admission) {
        Admission::Accepted
        | Admission::Coalesced(
            CoalescibleIntent::RefreshDetail | CoalescibleIntent::SyncUnsynced,
        ) => CloudBackupActionAvailability::Available,
        Admission::Coalesced(CoalescibleIntent::RepeatOfRunning(operation)) => {
            CloudBackupActionAvailability::Unavailable {
                reason: CloudBackupRejection::OperationRunning { operation: operation.into() },
            }
        }
        Admission::Rejected(rejection) => {
            CloudBackupActionAvailability::Unavailable { reason: rejection.into() }
        }
    }
}

/// The Settings row for each body
fn settings_row(
    body: &CloudBackupScreenBody,
    notices: &Notices,
    presentation: &CloudBackupStateReducer,
) -> CloudBackupSettingsRowStatus {
    use CloudBackupSettingsRowStatus as Row;

    match body {
        CloudBackupScreenBody::Disabled => Row::Disabled,
        CloudBackupScreenBody::Enabling(_)
        | CloudBackupScreenBody::SavedPasskeyConfirmation(CloudBackupSavedPasskeyScreen {
            lifecycle: CloudBackupSavedPasskeyLifecycle::Enable,
            ..
        }) => Row::SettingUp,
        CloudBackupScreenBody::Restoring(_) => Row::Restoring,
        CloudBackupScreenBody::Configured(_) if notices.heal.is_some() => Row::TurnedOnAgain,
        CloudBackupScreenBody::Configured(screen)
            if screen.disable == CloudBackupDisableScreen::Draining =>
        {
            Row::Disabling
        }
        // the backup stays configured while a reinitialize or a switch waits on its new passkey
        CloudBackupScreenBody::Configured(_)
        | CloudBackupScreenBody::SavedPasskeyConfirmation(CloudBackupSavedPasskeyScreen {
            lifecycle:
                CloudBackupSavedPasskeyLifecycle::Reinitialize
                | CloudBackupSavedPasskeyLifecycle::DriveAccountSwitch,
            ..
        })
        | CloudBackupScreenBody::DriveAccountSwitch(CloudBackupDriveAccountSwitchScreen {
            stage: CloudBackupDriveAccountSwitchStage::Switching,
        }) => presentation.configured_settings_row(),
        CloudBackupScreenBody::DriveAccountSwitch(_)
        | CloudBackupScreenBody::PendingEnableRecovery(_) => Row::RecoveryRequired,
        CloudBackupScreenBody::FinishingDisable(_) => Row::TurnOffIncomplete,
        CloudBackupScreenBody::LoadFailed => Row::Error(CLOUD_BACKUP_LOAD_FAILED_MESSAGE.into()),
        CloudBackupScreenBody::Corrupted => Row::Error(CORRUPTED_CLOUD_BACKUP_STATE_MESSAGE.into()),
    }
}

impl From<Rejection> for CloudBackupRejection {
    fn from(rejection: Rejection) -> Self {
        match rejection {
            Rejection::CloudBackupOff => Self::CloudBackupOff,
            Rejection::AlreadyOn => Self::AlreadyOn,
            Rejection::SetupNotFinished => Self::SetupNotFinished,
            // the exported reasons name no corrupted record; both say the record can't be used
            Rejection::LoadFailed | Rejection::Corrupted => Self::LoadFailed,
            Rejection::TurnOffCommitted => Self::TurnOffCommitted,
            Rejection::OperationRunning(operation) => {
                Self::OperationRunning { operation: operation.into() }
            }
            Rejection::DetailInventoryNotLoaded => Self::InventoryNotLoaded,
            Rejection::OtherBackupsNotLoaded => Self::OtherBackupsNotLoaded,
            Rejection::RestoreAllUnavailable => Self::RestoreAllUnavailable,
            Rejection::NothingToCancel => Self::NothingToCancel,
            Rejection::NothingToContinue => Self::NothingToContinue,
            Rejection::Resetting => Self::Resetting,
            Rejection::ReviewStale => Self::ReviewStale,
            Rejection::TryAgainFirst => Self::TryAgainFirst,
            Rejection::DriveAccountSwitch => {
                Self::OperationRunning { operation: CloudBackupOperationKind::DriveAccountSwitch }
            }
        }
    }
}

impl From<CloudBackupExclusiveOperation> for CloudBackupOperationKind {
    fn from(operation: CloudBackupExclusiveOperation) -> Self {
        use CloudBackupExclusiveOperation as Op;

        match operation {
            Op::Enable | Op::EnableForceNew | Op::EnableNoDiscovery => Self::Enable,
            Op::Restore => Self::Restore,
            Op::Disable => Self::TurnOff,
            Op::RecreateManifest => Self::RecreateManifest,
            Op::ReinitializeBackup | Op::VerifyReinitializedBackup => Self::Reinitialize,
            Op::RepairPasskey => Self::RepairPasskey,
            Op::Verify => Self::Verify,
            Op::RecoverOtherBackups => Self::RecoverOtherBackups,
            Op::DeleteOtherBackups => Self::DeleteOtherBackups,
            Op::RestoreCloudWallet => Self::RestoreCloudWallet,
            Op::RestoreAllCloudWallets => Self::RestoreAll,
            Op::DeleteCloudWallet | Op::DeleteUndecryptableWalletBackups => Self::DeleteRecords,
            Op::DiscardPendingEnable => Self::DiscardPendingEnable,
        }
    }
}
