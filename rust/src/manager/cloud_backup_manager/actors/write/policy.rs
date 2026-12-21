//! The write policy: which command classes the write lane runs, derived from the runtime
//!
//! The supervisor derives a [`WritePolicy`] from its `Runtime` after every change and pushes it,
//! versioned, to the write supervisor. The write supervisor decides each command at the head of
//! its queue, when it is about to run, against the latest policy it received
//!
//! Nothing here is stored state that someone sets or clears: there is no holder set and no
//! unblock. A pause ends because the runtime moved on, so an old operation can't lift a newer
//! pause, and a command from an older configuration can't recreate remote data a newer one
//! deleted

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cove_spend::backup_policy;
pub(crate) use cove_spend::backup_policy::ConfiguredWriter;

use crate::manager::cloud_backup_manager::admission::PauseReason;
use crate::manager::cloud_backup_manager::model::CloudBackupExclusiveOperationClaim as Claim;
use crate::manager::cloud_backup_manager::owner::delete_authorization::{
    DeleteAuthorization, StaleTarget,
};

/// Identifies one configuration of the backup within this process
///
/// A new generation starts whenever the lifecycle body changes kind (off, configured, finishing a
/// Turn Off, switching Drive accounts, resetting) or a reinitialize replaces the configuration.
/// Commands that carry no operation claim carry the generation they read their configuration
/// under, so a command from an older configuration is dropped instead of writing to the new one.
/// Generations are process-local: a relaunch starts a fresh lane with no queued commands
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ConfigGeneration(u64);

static NEXT_CONFIG_GENERATION: AtomicU64 = AtomicU64::new(1);

impl ConfigGeneration {
    pub(crate) fn next() -> Self {
        Self(NEXT_CONFIG_GENERATION.fetch_add(1, Ordering::Relaxed))
    }
}

/// A generation this process minted, read back from the number a consent carried
impl From<u64> for ConfigGeneration {
    fn from(generation: u64) -> Self {
        Self(generation)
    }
}

impl From<ConfigGeneration> for u64 {
    fn from(generation: ConfigGeneration) -> Self {
        generation.0
    }
}

pub(crate) type CommandClass =
    backup_policy::CommandClass<Claim, ConfigGeneration, String, Arc<DeleteAuthorization>>;
pub(crate) type Decision = backup_policy::Decision<StaleTarget>;
pub(crate) type PolicyBody = backup_policy::PolicyBody<Claim, String, BTreeSet<String>>;
pub(crate) type ConfiguredWrites = backup_policy::ConfiguredWrites<Claim>;
pub(crate) type OffWrites = backup_policy::OffWrites<Claim>;

/// Which command classes may run, derived from the runtime; see the module docs
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WritePolicy {
    pub(crate) generation: ConfigGeneration,
    pub(crate) body: PolicyBody,
}

/// A policy with the version the supervisor published it as
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VersionedPolicy {
    pub(crate) version: u64,
    pub(crate) policy: WritePolicy,
}

impl WritePolicy {
    /// The policy before the supervisor published one: nothing runs yet
    pub(crate) fn starting() -> Self {
        Self { generation: ConfigGeneration(0), body: PolicyBody::Closed(PauseReason::BackupOff) }
    }

    /// Whether background (ordinary) writes run under this policy
    pub(crate) fn runs_ordinary(&self) -> bool {
        self.decide(&CommandClass::Ordinary { generation: self.generation }) == Decision::Run
    }

    /// Decides a command against this policy; see the table in `docs/cloud_backup.md`
    pub(crate) fn decide(&self, class: &CommandClass) -> Decision {
        self.body.decide(self.generation, class, BTreeSet::contains)
    }
}
