//! Real-manager sequence-test harness for Cloud Backup
//!
//! Each harness test body runs in its own child process (see [`process`]), so the case owns the
//! Tokio runtime every `spawn_actor` lands on, the provider globals and the database file

mod account_switch_tests;
mod app;
mod batch_delete_tests;
mod clock;
mod continuation_tests;
mod crash_tests;
mod deadline;
mod detail_refresh_tests;
mod durable_writes;
mod enable_entry_tests;
mod fakes;
mod finishing_tests;
mod fixtures;
mod incident_tests;
mod interrupted_recovery_tests;
mod invariants;
mod model_tests;
mod owner_tests;
mod passkey_tests;
mod process;
mod prompt_progress;
mod recovered_enable_tests;
mod recovery_key_tests;
mod reset_tests;
mod row_delete_tests;
mod runtime;
mod tests;
mod write_policy_tests;

pub(crate) use self::durable_writes::sweep_durable_writes;
pub(crate) use self::fakes::UserPasskeys;
pub(crate) use self::process::{SweepPhase, SweptDevice, run_kill_sweep};

pub(crate) use self::app::{
    NextAction, ScreenFault, SectionKind, TestApp, launch_keychain, open_durable_state,
};
pub(crate) use self::fakes::{
    CallId, CloudCall, CloudFault, HarnessCloud, HarnessKeychain, HarnessPasskey, Hold,
    PasskeyCall, PasskeyMode,
};
pub(crate) use self::fixtures::{
    FakeAccount, SeededRecord, UnreadableSeed, assert_uploads_confirmed_in, change_a_wallet,
    finish_wipe, keychain_namespace, load_detail, persisted, save_device_passkey,
    seed_an_uploaded_wallet, seed_corrupted_record, seed_legacy_stuck_disabling,
    seed_other_namespace, seed_unreadable_records, seed_verifiable_master_key,
    seed_wallet_backup_elsewhere, verifiable_wrapper,
};
pub(crate) use self::process::{PhaseEnd, checkpoint, child_root, run_case};
