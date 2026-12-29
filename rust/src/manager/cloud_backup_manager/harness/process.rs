//! Child-process isolation and the crash boundary
//!
//! A harness test re-executes the test binary for each phase. The parent owns the case data
//! root; each child opens the database, keychain and fake cloud stored there. A phase that ends
//! at a crash point is killed with SIGKILL by the parent once the child reports the checkpoint,
//! so no destructor, `Drop` or graceful cleanup runs, and the next phase resumes on exactly the
//! durable state at the kill

use std::io::{BufRead as _, BufReader, Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use super::clock::CLOCK_FILE;
use super::deadline::{Deadline, WAIT_LIMIT};
use super::fakes::{CLOUD_FILE, KEYCHAIN_FILE, PASSKEYS_FILE};
use crate::database::test_support::BORROWED_TEST_ROOT_ENV;

const PHASE_ENV: &str = "COVE_HARNESS_PHASE";
const KILL_AT_ENV: &str = "COVE_HARNESS_KILL_AT";
pub(crate) const WAIT_LIMIT_MS_ENV: &str = "COVE_HARNESS_WAIT_LIMIT_MS";
/// Short, but long enough for a loaded machine to start the runtime, which waits under it too
const TIMEOUT_PROOF_WAIT_LIMIT_MS: &str = "1000";
pub(crate) const KILL_BEFORE_WRITE_ENV: &str = "COVE_HARNESS_KILL_BEFORE_WRITE";
const CHECKPOINT_PREFIX: &str = "COVE_HARNESS_CHECKPOINT ";
/// A swept child prints this before each durable write, with what the write is
pub(crate) const DURABLE_WRITE_PREFIX: &str = "COVE_HARNESS_DURABLE_WRITE ";
pub(crate) const DEADLINE_PREFIX: &str = "COVE_HARNESS_DEADLINE ";
/// A child prints this when it starts its phase body; libtest reports a test it filtered out
/// or ignored as run, so only this line shows the body ran
const PHASE_START_PREFIX: &str = "COVE_HARNESS_PHASE_START ";

/// The longest a whole phase may run, a backstop for a hang outside any armed [`Deadline`]
const PHASE_LIMIT: Duration = Duration::from_secs(30);

/// The most runs of a sweep at once; each is a whole app launch, and the other sweeps and tests
/// run beside it
const MAX_SWEEP_RUNNERS: usize = 4;

/// Far more durable writes than any swept scenario makes, so a sweep that never finishes fails
const MAX_SWEPT_WRITES: usize = 500;

/// How the parent ends one phase of a case
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PhaseEnd {
    /// The child runs its body to completion and must exit successfully
    Exit,
    /// The parent kills the child with SIGKILL when it reaches this [`checkpoint`]
    KillAt(&'static str),
    /// The child must hang on a wait whose name contains this text, and the deadline must end
    /// it; the phase runs with a short wait limit so the proof stays fast
    TimesOutOn(&'static str),
}

type PersistHook = Box<dyn Fn() + Send + Sync>;

fn persist_hooks() -> &'static Mutex<Vec<PersistHook>> {
    static HOOKS: OnceLock<Mutex<Vec<PersistHook>>> = OnceLock::new();
    HOOKS.get_or_init(Mutex::default)
}

/// Register a fake's flush so every checkpoint leaves its file current
pub(crate) fn on_checkpoint(hook: impl Fn() + Send + Sync + 'static) {
    persist_hooks().lock().push(Box::new(hook));
}

/// Save every fake's state to its file
pub(crate) fn flush_fakes() {
    for hook in persist_hooks().lock().iter() {
        hook();
    }
}

/// The data root a child phase works in
pub(crate) fn child_root() -> Option<PathBuf> {
    std::env::var_os(PHASE_ENV)?;
    std::env::var_os(BORROWED_TEST_ROOT_ENV).map(PathBuf::from)
}

/// A named point the parent can kill the process at
///
/// Outside the phase that names it as its kill point, this is a no-op, so the same body can run
/// in a crash phase and in a clean one
pub(crate) fn checkpoint(name: &str) {
    if std::env::var(KILL_AT_ENV).ok().as_deref() != Some(name) {
        return;
    }

    flush_fakes();

    // libtest has already printed `test <name> ... ` without a newline, so the marker starts a
    // line of its own
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "\n{CHECKPOINT_PREFIX}{name}").expect("report checkpoint");
    stdout.flush().expect("flush checkpoint");
    drop(stdout);

    // the parent kills this process; parking keeps every task and thread exactly where it is, and
    // the deadline ends it if the parent never does
    let _deadline = Deadline::arm(format!("the parent to kill this phase at checkpoint {name}"));
    loop {
        std::thread::park();
    }
}

/// A spawned phase; killed if the parent stops before the child is reaped
struct PhaseChild(Option<Child>);

impl PhaseChild {
    fn kill(&mut self) {
        if let Some(child) = self.0.as_mut() {
            // the child may already have exited, which is what kill is for
            let _ = child.kill();
        }
    }

    /// Reap the child within [`WAIT_LIMIT`]
    fn wait(mut self, what: &str) -> ExitStatus {
        let mut child = self.0.take().expect("phase child not yet reaped");
        let (sender, receiver) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let _ = sender.send(child.wait().expect("wait for harness child"));
        });

        receiver
            .recv_timeout(WAIT_LIMIT)
            .unwrap_or_else(|_| panic!("{what}: the child did not exit within {WAIT_LIMIT:?}"))
    }
}

impl Drop for PhaseChild {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Run one harness case
///
/// `test_path` is `concat!(module_path!(), "::", "<test fn>")`. In the parent this spawns one
/// child per entry of `phases`, in order, on one data root. In a child it runs `body` with the
/// phase index. A phase body must not assume anything in memory survived the previous phase.
/// A phase that does not finish within [`PHASE_LIMIT`], or a wait inside it that makes no
/// progress within [`WAIT_LIMIT`], fails the test with what it was waiting on. A body that
/// returns stops the case runtime before the child exits; see [`super::runtime::shutdown`]
pub(crate) fn run_case(test_path: &str, phases: &[PhaseEnd], body: impl FnOnce(usize)) {
    run_device_case(test_path, phases.iter().map(|end| (SweptDevice::Same, *end)), body);
}

/// Fork new-device reads from the account before any retry changes the original device's files
pub(crate) fn run_device_case(
    test_path: &str,
    phases: impl IntoIterator<Item = (SweptDevice, PhaseEnd)>,
    body: impl FnOnce(usize),
) {
    if run_as_child(body) {
        return;
    }

    let test_name = test_name(test_path);
    let root = crate::database::test_support::harness_case_root(test_name);

    for (index, (device, end)) in phases.into_iter().enumerate() {
        let copy;
        let phase_root = if device == SweptDevice::Same {
            &root
        } else {
            copy = crate::database::test_support::harness_case_root(test_name);
            copy_seed(device, &root, &copy).expect("copy account for the new device");
            &copy
        };

        let phase = Phase { test_name, root: phase_root, index };
        if let Err(failure) = phase.run(end.into(), |line| println!("[phase {index}] {line}")) {
            panic!("{failure}");
        }
    }
}

/// Run a scenario once for each durable write it makes, killed right before that write, and then
/// its recovery in a new process on what the kill left
///
/// `body` runs once for [`SweepPhase::Seed`], and every run starts on a copy of what that left on
/// `device`. It then runs for [`SweepPhase::Scenario`] in the process that dies, which must call
/// [`super::sweep_durable_writes`] where the writes to sweep begin, and for
/// [`SweepPhase::Recovery`] in the next one. The last run is not killed, and its recovery starts
/// from the finished scenario. Every failing run is reported, not only the first. The parent
/// returns the writes of the finished run in order, so the caller can check the scenario reached
/// the ones it is about; a child returns `None`
pub(crate) fn run_kill_sweep(
    test_path: &str,
    device: SweptDevice,
    body: impl FnOnce(SweepPhase),
) -> Option<Vec<String>> {
    let as_child = |index: usize| body(SweepPhase::ALL[index]);
    if run_as_child(as_child) {
        return None;
    }

    let test_name = test_name(test_path);
    let seed = crate::database::test_support::harness_case_root(test_name);
    let seeding = Phase { test_name, root: &seed, index: SweepPhase::Seed as usize };
    if let Err(failure) = seeding.run(End::Exit, |line| println!("[seed] {line}")) {
        panic!("{failure}");
    }

    let next = AtomicUsize::new(1);
    let finished: Mutex<Option<(usize, Vec<String>)>> = Mutex::default();
    let failures: Mutex<Vec<(usize, String)>> = Mutex::default();
    let runners = std::thread::available_parallelism().map_or(2, |cores| cores.get() / 2);

    std::thread::scope(|scope| {
        for _ in 0..runners.clamp(2, MAX_SWEEP_RUNNERS) {
            scope.spawn(|| {
                loop {
                    let nth = next.fetch_add(1, Ordering::SeqCst);
                    let done = finished.lock().as_ref().is_some_and(|(last, _)| nth > *last);
                    if done {
                        return;
                    }

                    assert!(nth <= MAX_SWEPT_WRITES, "{test_name} never ran out of writes");

                    let run = run_swept(test_name, device, &seed, nth);
                    if let Some(failure) = run.failure {
                        failures.lock().push((nth, failure));
                    }

                    if !run.killed {
                        let mut finished = finished.lock();
                        if finished.as_ref().is_none_or(|(last, _)| nth < *last) {
                            *finished = Some((nth, run.writes));
                        }
                    }
                }
            });
        }
    });

    let mut failures = failures.into_inner();
    failures.sort_by_key(|(nth, _)| *nth);
    let report = failures.iter().map(|(_, failure)| failure.as_str()).collect::<Vec<_>>();
    assert!(report.is_empty(), "{} runs failed\n{}", report.len(), report.join("\n\n"));

    let (last, writes) = finished.into_inner().expect("a run finished without a kill");
    assert_eq!(last, writes.len() + 1, "the sweep ended before the scenario's last write");
    println!("{test_name} was killed before each of {} writes: {writes:#?}", writes.len());

    Some(writes)
}

/// Which process of a kill sweep a body runs in
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SweepPhase {
    Seed,
    Scenario,
    Recovery,
}

impl SweepPhase {
    const ALL: [Self; 3] = [Self::Seed, Self::Scenario, Self::Recovery];
}

/// The device a sweep's scenario runs on
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SweptDevice {
    /// The one the seed ran on, with everything it stored
    Same,
    /// A new one signed in to the same accounts, so only the provider's contents and the user's
    /// passkeys are left of the seed
    New,
    /// The one the seed ran on with the app installed again, as iOS leaves it: the keychain
    /// survives, and every file of the app is gone
    Reinstalled,
}

impl SweptDevice {
    fn keeps(self, file: &std::ffi::OsStr) -> bool {
        let account = [CLOUD_FILE, PASSKEYS_FILE, CLOCK_FILE].iter().any(|kept| file == *kept);
        match self {
            Self::Same => true,
            Self::New => account,
            Self::Reinstalled => account || file == KEYCHAIN_FILE,
        }
    }
}

/// Copies what `device` keeps of the seed into an empty root
fn copy_seed(device: SweptDevice, from: &Path, to: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        if device.keeps(&entry.file_name()) {
            copy_entry(&entry, &to.join(entry.file_name()))?;
        }
    }

    Ok(())
}

fn copy_entry(entry: &std::fs::DirEntry, to: &Path) -> std::io::Result<()> {
    if !entry.file_type()?.is_dir() {
        std::fs::copy(entry.path(), to)?;
        return Ok(());
    }

    std::fs::create_dir(to)?;
    for child in std::fs::read_dir(entry.path())? {
        let child = child?;
        copy_entry(&child, &to.join(child.file_name()))?;
    }

    Ok(())
}

/// One run of a sweep's scenario and its recovery
struct SweptRun {
    /// Whether the scenario reached the write it was to be killed at
    killed: bool,
    /// The scenario's writes, up to and including that one
    writes: Vec<String>,
    failure: Option<String>,
}

fn run_swept(test_name: &str, device: SweptDevice, seed: &Path, nth: usize) -> SweptRun {
    let root = crate::database::test_support::harness_case_root(test_name);
    copy_seed(device, seed, &root).expect("copy the seeded root");

    let output = Mutex::new(Vec::new());
    let run = |phase: SweepPhase, end: End| {
        let index = phase as usize;
        let phase = Phase { test_name, root: &root, index };
        phase.run(end, |line| output.lock().push(format!("[phase {index}] {line}")))
    };

    let scenario = run(SweepPhase::Scenario, End::KillBeforeWrite(nth));
    let (writes, failure) = match scenario {
        Ok(writes) => (writes, run(SweepPhase::Recovery, End::Exit).err()),
        Err(failure) => (Vec::new(), Some(failure)),
    };

    let killed = writes.len() == nth;
    let failure = failure.map(|failure| {
        let at = match writes.last() {
            Some(write) if killed => format!("killed before write {nth}, {write}"),
            _ => "not killed".to_string(),
        };

        format!("{at}: {failure}\n{}", output.into_inner().join("\n"))
    });

    // a sweep makes many roots, and only a failing one is worth keeping
    if failure.is_none() {
        let _ = std::fs::remove_dir_all(&root);
    }

    SweptRun { killed, writes, failure }
}

/// Runs `body` when this process is a phase child, and says whether it was
fn run_as_child(body: impl FnOnce(usize)) -> bool {
    let Some(phase) = std::env::var_os(PHASE_ENV) else { return false };
    let phase = phase.to_str().and_then(|phase| phase.parse().ok()).expect("phase index");
    println!("\n{PHASE_START_PREFIX}{phase}");
    body(phase);
    super::runtime::shutdown();
    true
}

/// libtest names tests without the crate segment that `module_path!` includes
fn test_name(test_path: &str) -> &str {
    test_path.split_once("::").map_or(test_path, |(_, rest)| rest)
}

/// How the parent ends a phase, including the ends only a sweep uses
#[derive(Debug, Clone, Copy)]
enum End {
    Exit,
    KillAt(&'static str),
    TimesOutOn(&'static str),
    /// Kill before the durable write with this 1-based position, or let the phase exit when it
    /// makes fewer
    KillBeforeWrite(usize),
}

impl From<PhaseEnd> for End {
    fn from(end: PhaseEnd) -> Self {
        match end {
            PhaseEnd::Exit => Self::Exit,
            PhaseEnd::KillAt(name) => Self::KillAt(name),
            PhaseEnd::TimesOutOn(what) => Self::TimesOutOn(what),
        }
    }
}

/// One phase of a case, to run in a child process
struct Phase<'a> {
    test_name: &'a str,
    root: &'a Path,
    index: usize,
}

impl Phase<'_> {
    /// Runs the phase to its end and returns the durable writes a sweep counted, or why it failed
    fn run(&self, end: End, log: impl Fn(&str)) -> Result<Vec<String>, String> {
        let Self { test_name, root, index } = *self;
        let label = format!("harness phase {index} of {test_name}");
        let mut command = Command::new(std::env::current_exe().expect("current test binary"));
        command
            // an ignored case runs its phases when the parent was asked to run it
            .args([test_name, "--exact", "--include-ignored", "--nocapture", "--test-threads=1"])
            .env(PHASE_ENV, index.to_string())
            .env(BORROWED_TEST_ROOT_ENV, root)
            .env_remove(KILL_AT_ENV)
            .env_remove(KILL_BEFORE_WRITE_ENV)
            .env_remove(WAIT_LIMIT_MS_ENV)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        match end {
            End::Exit => {}
            End::KillAt(name) => {
                command.env(KILL_AT_ENV, name);
            }

            End::TimesOutOn(_) => {
                command.env(WAIT_LIMIT_MS_ENV, TIMEOUT_PROOF_WAIT_LIMIT_MS);
            }

            End::KillBeforeWrite(nth) => {
                command.env(KILL_BEFORE_WRITE_ENV, nth.to_string());
            }
        }

        let mut child = command.spawn().expect("spawn harness child");
        let stdout = child.stdout.take().expect("child stdout");
        let stderr = child.stderr.take().expect("child stderr");
        let mut child = PhaseChild(Some(child));
        let output = forward_lines(stdout, stderr);
        let due = Instant::now() + PHASE_LIMIT;
        let mut ran = false;
        let mut reached = None;
        let mut expired = None;
        let mut writes = Vec::new();
        let waiting_on = match end {
            End::Exit => "exit".to_string(),
            End::KillAt(name) => format!("checkpoint {name}"),
            End::TimesOutOn(what) => format!("its deadline on {what}"),
            End::KillBeforeWrite(nth) => format!("durable write {nth} or its exit"),
        };

        loop {
            let line = match output.recv_timeout(due.saturating_duration_since(Instant::now())) {
                Ok(line) => line,
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    child.kill();
                    return Err(format!(
                        "{label} did not reach {waiting_on} within {PHASE_LIMIT:?}"
                    ));
                }
            };

            log(&line);
            ran |= line.starts_with(PHASE_START_PREFIX);

            if let Some((_, what)) = line.split_once(DEADLINE_PREFIX) {
                expired = Some(what.to_string());
            }

            if let Some(write) = line.strip_prefix(DURABLE_WRITE_PREFIX) {
                writes.push(write.to_string());
                if matches!(end, End::KillBeforeWrite(nth) if writes.len() == nth) {
                    child.kill();
                    break;
                }
            }

            if let Some((_, name)) = line.split_once(CHECKPOINT_PREFIX) {
                reached = Some(name.to_string());
                if matches!(end, End::KillAt(kill_at) if kill_at == name) {
                    child.kill();
                    break;
                }
            }
        }

        let status = child.wait(&label);

        // a child that filtered or ignored its test exits successfully having run nothing
        if !ran {
            return Err(format!("{label} never started its phase body ({status})"));
        }

        if let End::TimesOutOn(expected) = end {
            let Some(expired) = expired else {
                return Err(format!("{label} ended without a deadline"));
            };
            if !expired.contains(expected) {
                return Err(format!("{label} timed out on {expired}, not {expected}"));
            }
            if status.success() {
                return Err(format!("{label} reported a deadline but exited successfully"));
            }

            return Ok(writes);
        }

        if let Some(what) = expired {
            return Err(format!("{label} timed out waiting on {what}"));
        }

        let ended = match end {
            End::Exit => status.success(),
            End::KillAt(name) => {
                if reached.as_deref() != Some(name) {
                    return Err(format!("{label} never reached checkpoint {name} ({status})"));
                }

                true
            }
            End::KillBeforeWrite(nth) => writes.len() == nth || status.success(),
            End::TimesOutOn(_) => unreachable!("returned above"),
        };

        if ended { Ok(writes) } else { Err(format!("{label} failed: {status}")) }
    }
}

/// Forward the child's output lines from reader threads, so the parent can wait with a deadline
///
/// Panics go to stderr, so a failing phase explains itself only with both; the channel closes once
/// both streams have
fn forward_lines(stdout: ChildStdout, stderr: ChildStderr) -> Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    forward(stdout, sender.clone());
    forward(stderr, sender);
    receiver
}

fn forward(stream: impl Read + Send + 'static, lines: Sender<String>) {
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { break };
            if lines.send(line).is_err() {
                return;
            }
        }
    });
}
