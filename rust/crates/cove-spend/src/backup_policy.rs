//! Cloud Backup authorization at the head of the write queue
//!
//! Claims and generations are compared by identity. The caller supplies namespace
//! membership and rechecks row consent against the live inventory after admission.

/// Why the write lane is not running a command class right now
///
/// An admission fact, not a storage issue: it is never persisted in a failed blob row, and a
/// paused command keeps its local state as it was, so it runs again once the pause ends
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseReason {
    /// Turn Off is running or finishing
    TurnOff,
    /// A Google Drive account switch holds the backup
    AccountSwitch,
    /// A local reset is wiping Cloud Backup's local state
    LocalReset,
    /// Cloud Backup is not configured on this device
    BackupOff,
    /// The stored record could not be loaded
    LoadFailed,
    /// The command was read under an older configuration; its work is redone under the new one
    ConfigurationChanged,
    /// A reinitialize is replacing the configuration; background work runs again under the new one
    Reinitialize,
}

impl core::fmt::Display for PauseReason {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let reason = match self {
            Self::TurnOff => "Cloud Backup is turning off",
            Self::AccountSwitch => "a Google Drive account switch is waiting",
            Self::LocalReset => "Cloud Backup is resetting on this device",
            Self::BackupOff => "Cloud Backup is off",
            Self::LoadFailed => "the Cloud Backup record couldn't be loaded",
            Self::ConfigurationChanged => "the Cloud Backup configuration changed",
            Self::Reinitialize => "Cloud Backup is being set up again",
        };

        f.write_str(reason)
    }
}

/// What a write command is, which decides when the policy lets it run
///
/// Operation-owned classes carry the claim of the operation that sent them: an operation holds
/// its body until it ends, so its claim also pins the configuration it read. Classes with no
/// operation carry the configuration generation instead
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandClass<Claim, Generation, Id, Authorization> {
    /// A dirty wallet upload or another background blob write
    Ordinary {
        /// Configuration read by the producer
        generation: Generation,
    },
    /// A write by the running operation: Enable, an account switch's reinitialize, verification,
    /// passkey repair and the other configured operations, a restore's write-back of the wrapper
    /// it opened, or Turn Off's drain barrier
    Operation(Claim),
    /// Turn Off's delete of the namespace it committed to delete
    TurnOffDelete {
        /// Operation that committed the deletion
        claim: Claim,
        /// Namespace to remove
        namespace_id: Id,
    },
    /// A row or batch delete of one wallet record, which the policy runs only under its own
    /// operation and the lane runs only while the authorization still holds
    RowDelete {
        /// Operation that owns the delete
        claim: Claim,
        /// Consent for the inventory check after admission
        authorization: Authorization,
        /// Record named by the command
        record_id: Id,
    },
    /// Delete Other Backups deleting another namespace
    OtherBackupDelete(Claim),
    /// Discarding the namespace an interrupted Enable wrote
    EnableDiscard(Claim),
    /// Deleting a source namespace whose wallets the active namespace holds, once a merge or
    /// Recover Other Backups proved it and the provider reported its replacements uploaded, under
    /// `generation`
    SourceCleanup {
        /// Configuration that proved the replacement uploads
        generation: Generation,
    },
}

impl<Claim: Copy, Generation, Id, Authorization>
    CommandClass<Claim, Generation, Id, Authorization>
{
    /// The operation that sent the command, if any
    pub fn claim(&self) -> Option<Claim> {
        match self {
            Self::Operation(claim)
            | Self::TurnOffDelete { claim, .. }
            | Self::RowDelete { claim, .. }
            | Self::OtherBackupDelete(claim)
            | Self::EnableDiscard(claim) => Some(*claim),
            Self::Ordinary { .. } | Self::SourceCleanup { .. } => None,
        }
    }
}

/// What the write lane does with a command at the head of its queue
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision<TargetError> {
    /// The command may proceed to its target check
    Run,
    /// Not now; the command's local state stays as it was and the lane wakes its producer when
    /// the pause ends
    Paused(PauseReason),
    /// The command's operation ended or its configuration was replaced; it is dropped
    Stale,
    /// The policy runs it, but the row delete's authorization no longer matches the inventory, so
    /// nothing is deleted and the caller refreshes
    StaleTarget(TargetError),
}

/// The lifecycle body as the write lane needs it
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyBody<Claim, Id, Set> {
    /// Backup is active
    Configured {
        /// Current writer, if any
        op: Option<ConfiguredWrites<Claim>>,
    },
    /// Disabled, corrupted, or recovering an interrupted Enable
    Off {
        /// Setup or recovery in progress
        op: Option<OffWrites<Claim>>,
    },
    /// Turn Off has committed the deletion
    FinishingDisable {
        /// Primary namespace to delete
        namespace_id: Id,
        /// Backups made with another passkey the commit deletes before `namespace_id`
        other_namespace_ids: Set,
        /// Operation completing the deletion
        op: Option<Claim>,
    },
    /// Drive is switching accounts
    AccountSwitch {
        /// Operation that owns the switch
        op: Option<Claim>,
    },
    /// Nothing runs: the record failed to load or a reset is wiping local state
    Closed(PauseReason),
}

/// The running configured operation and what it may write
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfiguredWrites<Claim> {
    /// Identity of the operation
    pub claim: Claim,
    /// Commands this operation may issue
    pub kind: ConfiguredWriter,
}

/// How a configured operation writes
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfiguredWriter {
    /// Turn Off before its commit: background writes pause until it commits or ends
    TurnOff,
    /// A reinitialize replacing the configuration: background writes and source cleanup pause
    /// until it ends, and it drains the lane before it reads the namespaces it may promote
    Reinitialize,
    /// Remove a wallet record
    RowDelete,
    /// Recover or remove another backup
    OtherBackups,
    /// Discarding a stopped reinitialize deletes the namespace it wrote, never the active one
    Discard,
    /// Every other configured operation writes only through its claim
    Other,
}

/// The running operation while the backup is off
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OffWrites<Claim> {
    /// Write a new backup
    Enable(Claim),
    /// Remove an interrupted backup
    Discard(Claim),
    /// A restore, whose only write is the master key wrapper its passkey opened, written back
    /// before it activates the namespace
    Restore(Claim),
}

impl<Claim: Eq, Id: Eq, Set> PolicyBody<Claim, Id, Set> {
    /// Decide against the latest lifecycle body and configuration generation
    pub fn decide<Generation: Eq, Authorization, TargetError>(
        &self,
        current: Generation,
        class: &CommandClass<Claim, Generation, Id, Authorization>,
        contains: impl FnOnce(&Set, &Id) -> bool,
    ) -> Decision<TargetError> {
        use CommandClass as C;
        use PolicyBody as B;

        match class {
            C::Ordinary { generation } | C::SourceCleanup { generation } => {
                if *generation != current {
                    return Decision::Stale;
                }

                match self {
                    B::Configured {
                        op: Some(ConfiguredWrites { kind: ConfiguredWriter::TurnOff, .. }),
                    } => Decision::Paused(PauseReason::TurnOff),
                    B::Configured {
                        op: Some(ConfiguredWrites { kind: ConfiguredWriter::Reinitialize, .. }),
                    } => Decision::Paused(PauseReason::Reinitialize),
                    B::Configured { .. } => Decision::Run,
                    B::Off { .. } => Decision::Paused(PauseReason::BackupOff),
                    B::FinishingDisable { .. } => Decision::Paused(PauseReason::TurnOff),
                    B::AccountSwitch { .. } => Decision::Paused(PauseReason::AccountSwitch),
                    B::Closed(reason) => Decision::Paused(*reason),
                }
            }

            C::Operation(claim) => match self {
                B::Configured { op: Some(op) } if op.claim == *claim => Decision::Run,
                B::Off { op: Some(OffWrites::Enable(running) | OffWrites::Restore(running)) }
                | B::AccountSwitch { op: Some(running) }
                | B::FinishingDisable { op: Some(running), .. }
                    if running == claim =>
                {
                    Decision::Run
                }
                _ => Decision::Stale,
            },

            C::TurnOffDelete { claim, namespace_id } => match self {
                B::FinishingDisable {
                    namespace_id: committed,
                    other_namespace_ids,
                    op: Some(running),
                } if running == claim
                    && (committed == namespace_id
                        || contains(other_namespace_ids, namespace_id)) =>
                {
                    Decision::Run
                }
                _ => Decision::Stale,
            },

            C::RowDelete { claim, .. } => match self {
                B::Configured {
                    op: Some(ConfiguredWrites { claim: running, kind: ConfiguredWriter::RowDelete }),
                } if running == claim => Decision::Run,
                _ => Decision::Stale,
            },

            C::OtherBackupDelete(claim) => match self {
                B::Configured {
                    op:
                        Some(ConfiguredWrites { claim: running, kind: ConfiguredWriter::OtherBackups }),
                } if running == claim => Decision::Run,
                _ => Decision::Stale,
            },

            C::EnableDiscard(claim) => match self {
                B::Off { op: Some(OffWrites::Discard(running)) }
                | B::Configured {
                    op: Some(ConfiguredWrites { claim: running, kind: ConfiguredWriter::Discard }),
                } if running == claim => Decision::Run,
                _ => Decision::Stale,
            },
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;
    use CommandClass as C;
    use ConfiguredWriter as Writer;
    use Decision::{Paused, Run, Stale};
    use PolicyBody as B;

    // only identity and set membership enter the table, not the contents of a claim or consent
    type Body = PolicyBody<u64, u64, Option<u64>>;
    type Command = CommandClass<u64, u64, u64, ()>;

    #[kani::proof]
    fn write_authorization() {
        let body: Body = kani::any();
        let command: Command = kani::any();
        let current = kani::any();
        let decision: Decision<()> =
            body.decide(current, &command, |other, target| *other == Some(*target));
        let runs = decision == Run;

        if let C::Ordinary { generation } | C::SourceCleanup { generation } = command {
            let pause = match body {
                B::Closed(reason) => Some(reason),
                B::Off { .. } => Some(PauseReason::BackupOff),
                B::AccountSwitch { .. } => Some(PauseReason::AccountSwitch),
                B::FinishingDisable { .. } => Some(PauseReason::TurnOff),
                B::Configured { op } => match op.map(|op| op.kind) {
                    Some(Writer::TurnOff) => Some(PauseReason::TurnOff),
                    Some(Writer::Reinitialize) => Some(PauseReason::Reinitialize),
                    _ => None,
                },
            };

            assert!((decision == Stale) == (current != generation));
            if current == generation {
                assert!(decision == pause.map_or(Run, Paused));
            }

            kani::cover!(runs && matches!(command, C::SourceCleanup { .. }));
            kani::cover!(decision == Stale && matches!(command, C::Ordinary { .. }));
            kani::cover!(decision == Paused(PauseReason::BackupOff));
            return;
        }

        let allowed = match body {
            B::Closed(_) => false,
            B::Configured { op } => op.is_some_and(|op| {
                command.claim() == Some(op.claim)
                    && matches!(
                        (&command, op.kind),
                        (C::Operation(_), _)
                            | (C::RowDelete { .. }, Writer::RowDelete)
                            | (C::OtherBackupDelete(_), Writer::OtherBackups)
                            | (C::EnableDiscard(_), Writer::Discard)
                    )
            }),
            B::Off { op } => match op {
                Some(OffWrites::Enable(id) | OffWrites::Restore(id)) => command == C::Operation(id),
                Some(OffWrites::Discard(id)) => command == C::EnableDiscard(id),
                None => false,
            },
            B::AccountSwitch { op } => op.is_some_and(|id| command == C::Operation(id)),
            B::FinishingDisable { namespace_id, other_namespace_ids, op } => op.is_some_and(|id| {
                command == C::Operation(id)
                    || matches!(command, C::TurnOffDelete { claim, namespace_id: target }
                        if claim == id && (target == namespace_id || other_namespace_ids == Some(target)))
            }),
        };

        assert!(decision == if allowed { Run } else { Stale });
        kani::cover!(runs && matches!(command, C::RowDelete { .. }));
        kani::cover!(runs && matches!(command, C::OtherBackupDelete(_)));
        kani::cover!(
            runs && matches!(
                (&body, &command),
                (
                    B::FinishingDisable { namespace_id, .. },
                    C::TurnOffDelete { namespace_id: target, .. }
                ) if target == namespace_id
            )
        );
        kani::cover!(
            runs && matches!(
                (&body, &command),
                (
                    B::FinishingDisable { namespace_id, other_namespace_ids, .. },
                    C::TurnOffDelete { namespace_id: target, .. }
                ) if target != namespace_id && *other_namespace_ids == Some(*target)
            )
        );
        kani::cover!(
            !runs
                && matches!(
                    (&body, &command),
                    (
                        B::FinishingDisable { namespace_id, other_namespace_ids, op: Some(id) },
                        C::TurnOffDelete { claim, namespace_id: target }
                    ) if claim == id && target != namespace_id && *other_namespace_ids == Some(*namespace_id)
                )
        );
        kani::cover!(runs && matches!(command, C::EnableDiscard(_)));
        kani::cover!(runs && matches!(command, C::Operation(_)));
        kani::cover!(!runs && matches!(body, B::Closed(_)));
    }
}
