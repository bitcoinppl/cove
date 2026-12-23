//! Every durable write of a scenario, so a sweep can kill the process before each one
//!
//! The local stores share no transaction: each keychain item, each redb commit, each provider
//! write and each passkey registration lands on its own. A process that dies leaves exactly the
//! writes that landed before it, so stopping before write n, for every n, reaches every durable
//! state a kill can leave between two of these writes. BDK's sqlite files and the wallet restore
//! markers are written between them and are not counted; `backup/recovery/tests.rs` covers those

use std::io::Write as _;

use parking_lot::Mutex;

use super::deadline::Deadline;
use super::process::{DURABLE_WRITE_PREFIX, KILL_BEFORE_WRITE_ENV, flush_fakes};
use crate::database::encrypted_backend::test_support::before_each_commit;

static SWEEP: Mutex<Sweep> = Mutex::new(Sweep::Idle);

#[derive(Debug, Clone, Copy)]
enum Sweep {
    /// The scenario is still seeding, or this phase is not swept
    Idle,
    Counting {
        written: usize,
        kill_before: usize,
    },
    /// The process is waiting for its kill, so nothing more may land
    Stopped,
}

/// Count durable writes from here on, and stop before the one this phase is to be killed at
///
/// In a phase no sweep kills this does nothing, so one body can serve both
pub(crate) fn sweep_durable_writes() {
    let Some(kill_before) = std::env::var_os(KILL_BEFORE_WRITE_ENV) else { return };
    let kill_before =
        kill_before.to_str().and_then(|nth| nth.parse().ok()).expect("the write to kill before");

    // seeds go straight into the fakes' memory, and the kill must find them on disk
    flush_fakes();
    before_each_commit(|| before_durable_write("database commit"));
    *SWEEP.lock() = Sweep::Counting { written: 0, kill_before };
}

/// `label` is about to land; the process stops here when this is the write to die before
pub(crate) fn before_durable_write(label: &str) {
    {
        let mut sweep = SWEEP.lock();
        match &mut *sweep {
            Sweep::Idle => return,
            Sweep::Stopped => {}
            Sweep::Counting { written, kill_before } => {
                *written += 1;
                let stops = written == kill_before;

                // libtest has printed `test <name> ... ` without a newline, so start a line
                let mut stdout = std::io::stdout().lock();
                writeln!(stdout, "\n{DURABLE_WRITE_PREFIX}{label}").expect("report the write");
                stdout.flush().expect("flush the write report");

                if !stops {
                    return;
                }

                *sweep = Sweep::Stopped;
            }
        }
    }

    let _deadline = Deadline::arm(format!("the parent to kill this phase before {label}"));
    loop {
        std::thread::park();
    }
}
