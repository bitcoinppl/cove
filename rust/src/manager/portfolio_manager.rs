//! One authenticated portfolio generation, shared by dashboard and sidebar

mod projection;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
mod worker;

use std::sync::{Arc, LazyLock};

use cove_tokio::AbortableTask;
use cove_util::ResultExt as _;
use parking_lot::{Condvar, Mutex};
use tokio::sync::watch;

use crate::database::{Database, global_config::SelectedWalletTarget, wallet::WalletTableError};
use crate::feature_flags::UNIFIED_DASHBOARD_ENABLED;

pub(crate) use projection::Projection;
pub use projection::{PortfolioActivity, PortfolioSummary, PortfolioView, PortfolioWallet};

static GATE: LazyLock<Mutex<Gate>> = LazyLock::new(Default::default);
static DRAINED: Condvar = Condvar::new();

// an injected auth manager can own a live session without changing the release switch
fn hooks() -> Option<parking_lot::MutexGuard<'static, Gate>> {
    if UNIFIED_DASHBOARD_ENABLED {
        return Some(GATE.lock());
    }

    let gate = LazyLock::get(&GATE)?.lock();
    (gate.active.is_some() || gate.readers != 0 || gate.transitions != 0).then_some(gate)
}

#[derive(Default)]
struct Gate {
    generation: u64,
    transitions: usize,
    readers: usize,
    active: Option<Active>,
}

/// A capability is minted only while the auth manager holds its unlocked app lock
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PortfolioSession {
    target: SelectedWalletTarget,
    generation: u64,
}

struct Active {
    session: PortfolioSession,
    revision: u64,
    presentation: Presentation,
    changed: watch::Sender<PortfolioReconcileMessage>,
    worker: Worker,
    cancel: flume::Sender<()>,
    cancelled: flume::Receiver<()>,
}

enum Presentation {
    Loading,
    Unavailable,
    Ready { view: PortfolioView, delta: Option<Box<PortfolioUpdate>> },
}

#[derive(Default)]
enum Worker {
    #[default]
    Idle,
    Running,
    RefreshPending,
    DataDirty,
    RetryScheduled {
        _timer: AbortableTask<()>,
    },
}

impl Gate {
    fn revoke(&mut self) {
        if let Some(active) = self.active.take() {
            // wake a worker queued behind a busy actor without waiting for node I/O
            let _ = active.cancel.try_send(());
            active.changed.send_replace(PortfolioReconcileMessage::Cleared);
        }
    }

    fn current(&mut self, session: PortfolioSession) -> Option<&mut Active> {
        if self.active.as_ref()?.session != session {
            return None;
        }

        if !Database::global()
            .global_config
            .wallet_target()
            .is_ok_and(|target| target == session.target)
        {
            self.revoke();
            return None;
        }

        self.active.as_mut()
    }
}

/// No new manager may join during a mode or network change, lock or full wipe
pub(crate) struct PortfolioBarrier(());

impl PortfolioBarrier {
    /// Lock immediately and leave outstanding reads to drain before the next generation
    pub(crate) fn revoke() {
        if let Some(mut gate) = hooks() {
            gate.revoke();
        }
    }

    pub(crate) fn enter() -> Option<Self> {
        let mut gate = hooks()?;
        gate.transitions += 1;
        gate.revoke();

        while gate.readers != 0 {
            DRAINED.wait(&mut gate);
        }

        Some(Self(()))
    }
}

impl Drop for PortfolioBarrier {
    fn drop(&mut self) {
        GATE.lock().transitions -= 1;
    }
}

// both the blocking tick and an actor already reading its graph must drain
struct ReadPermit;

impl ReadPermit {
    fn acquire(session: PortfolioSession) -> Option<Self> {
        let mut gate = GATE.lock();
        gate.current(session)?;
        gate.readers += 1;
        Some(Self)
    }
}

impl Drop for ReadPermit {
    fn drop(&mut self) {
        let mut gate = GATE.lock();
        gate.readers -= 1;
        if gate.readers == 0 {
            DRAINED.notify_all();
        }
    }
}

/// A callback contains no wallet data and cannot carry old amounts onto a new screen
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PortfolioReconcileMessage {
    Cleared,
    Changed { revision: u64 },
}

/// The frontend resolves each notification through its original manager on the UI thread
#[uniffi::export(callback_interface)]
pub trait PortfolioReconciler: Send + Sync {
    /// Discard presentation or request the latest changes since the applied revision
    fn reconcile(&self, message: PortfolioReconcileMessage);
}

/// Keep the subscription while the screen is attached. Dropping the handle stops delivery
#[derive(uniffi::Object)]
pub struct PortfolioSubscription {
    task: Mutex<Option<AbortableTask<()>>>,
}

#[uniffi::export]
impl PortfolioSubscription {
    /// Release the reconciler without ending the authenticated session
    pub fn cancel(&self) {
        self.task.lock().take();
    }
}

/// One revision of the portfolio or an explicit absence of presentable data
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum PortfolioState {
    Cleared,
    Loading,
    Unavailable,
    Ready { revision: u64, view: PortfolioView },
}

/// Which parts of the last published view have changed
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum PortfolioUpdate {
    Unchanged,
    Replace(PortfolioState),
    Changed {
        revision: u64,
        summary: Option<PortfolioSummary>,
        wallets: Option<Vec<PortfolioWallet>>,
        activity: Option<Vec<PortfolioActivity>>,
    },
}

/// The dashboard and sidebar share a bounded refresh worker within one unlock
#[derive(uniffi::Object)]
pub struct PortfolioManager {
    session: PortfolioSession,
    notifications: watch::Receiver<PortfolioReconcileMessage>,
}

impl PortfolioManager {
    pub(crate) fn authenticated(_app: super::auth_manager::UnlockedApp<'_>) -> Option<Arc<Self>> {
        let mut gate = GATE.lock();
        if gate.transitions != 0 {
            return None;
        }

        let Ok(target) = Database::global().global_config.wallet_target() else {
            gate.revoke();
            return None;
        };

        if gate.active.as_ref().is_some_and(|a| a.session.target != target) {
            gate.revoke();
        }

        if gate.active.is_none() {
            if gate.readers != 0 {
                return None;
            }

            gate.generation = gate.generation.checked_add(1)?;
            let session = PortfolioSession { target, generation: gate.generation };
            let (changed, _) = watch::channel(PortfolioReconcileMessage::Changed { revision: 0 });
            let (cancel, cancelled) = flume::bounded(1);
            gate.active = Some(Active {
                session,
                changed,
                cancel,
                cancelled,
                worker: Worker::Idle,
                presentation: Presentation::Loading,
                revision: 0,
            });
        }

        let active = gate.active.as_mut()?;
        let manager =
            Arc::new(Self { session: active.session, notifications: active.changed.subscribe() });
        active.request();
        Some(manager)
    }
}

#[uniffi::export]
impl PortfolioManager {
    /// Initial snapshot, empty after revocation
    pub fn state(&self) -> PortfolioState {
        GATE.lock().current(self.session).map_or(PortfolioState::Cleared, |active| active.state())
    }

    /// Read deltas only for the same generation and base revision, replacing after missed events
    pub fn changes_since(&self, revision: u64) -> PortfolioUpdate {
        let mut gate = GATE.lock();
        let Some(active) = gate.current(self.session) else {
            return PortfolioUpdate::Replace(PortfolioState::Cleared);
        };

        let Presentation::Ready { delta, .. } = &active.presentation else {
            return PortfolioUpdate::Replace(active.state());
        };

        if active.revision == revision {
            return PortfolioUpdate::Unchanged;
        }

        if revision.checked_add(1) == Some(active.revision)
            && let Some(delta) = delta
        {
            return delta.as_ref().clone();
        }

        PortfolioUpdate::Replace(active.state())
    }

    /// Rebuild from existing local sync results, coalescing concurrent requests
    pub fn dispatch(&self, action: PortfolioAction) {
        match action {
            PortfolioAction::Refresh => {
                if let Some(active) = GATE.lock().current(self.session) {
                    active.request();
                }
            }
        }
    }

    /// Updates stop on cancellation, handle release or generation revocation
    pub fn listen_for_updates(
        &self,
        reconciler: Box<dyn PortfolioReconciler>,
    ) -> Arc<PortfolioSubscription> {
        let mut changes = self.notifications.clone();
        let session = self.session;
        let task = AbortableTask::spawn(async move {
            changes.mark_changed();
            while changes.changed().await.is_ok() {
                let message = *changes.borrow_and_update();
                if message == PortfolioReconcileMessage::Cleared
                    || GATE.lock().current(session).is_none()
                {
                    reconciler.reconcile(PortfolioReconcileMessage::Cleared);
                    break;
                }

                reconciler.reconcile(message);
            }
        });

        Arc::new(PortfolioSubscription { task: Mutex::new(Some(task)) })
    }
}

/// User intents for the local portfolio
#[derive(Debug, Clone, Copy, uniffi::Enum)]
pub enum PortfolioAction {
    Refresh,
}

impl Active {
    fn state(&self) -> PortfolioState {
        match &self.presentation {
            Presentation::Ready { view, .. } => {
                PortfolioState::Ready { revision: self.revision, view: view.clone() }
            }
            Presentation::Unavailable => PortfolioState::Unavailable,
            Presentation::Loading => PortfolioState::Loading,
        }
    }

    fn publish(&mut self, mut next: Presentation) {
        match (&self.presentation, &mut next) {
            (Presentation::Loading, Presentation::Loading)
            | (Presentation::Unavailable, Presentation::Unavailable) => return,
            (Presentation::Ready { view: old, .. }, Presentation::Ready { view: new, delta }) => {
                if old == new {
                    return;
                }

                *delta = Some(Box::new(PortfolioUpdate::Changed {
                    revision: self.revision + 1,
                    summary: (old.summary != new.summary).then(|| new.summary.clone()),
                    wallets: (old.wallets != new.wallets).then(|| new.wallets.clone()),
                    activity: (old.activity != new.activity).then(|| new.activity.clone()),
                }));
            }
            _ => {}
        }

        self.revision += 1;
        self.presentation = next;
        self.changed.send_replace(PortfolioReconcileMessage::Changed { revision: self.revision });
    }

    fn request(&mut self) {
        match self.worker {
            Worker::Idle | Worker::RetryScheduled { .. } => {
                self.start_worker(std::time::Duration::from_millis(250));
            }
            Worker::Running => self.worker = Worker::RefreshPending,
            Worker::RefreshPending | Worker::DataDirty => {}
        }
    }

    fn data_changed(&mut self) {
        match self.worker {
            Worker::Running | Worker::RefreshPending => self.worker = Worker::DataDirty,
            _ => self.request(),
        }
    }
}

/// Serialize metadata changes with publication, so hiding or removing a wallet also clears its view
pub(crate) fn commit_wallets(
    write: redb::WriteTransaction,
    target: SelectedWalletTarget,
    clear: bool,
) -> Result<(), crate::database::Error> {
    let mut gate = hooks();
    write.commit().map_err_str(WalletTableError::SaveError)?;
    if let Some(gate) = &mut gate {
        gate.changed(target, clear);
    }

    Ok(())
}

/// Leave even previously cached rows untouched when this build has no portfolio
pub(crate) fn remove_projection(
    write: &redb::WriteTransaction,
    target: SelectedWalletTarget,
    id: &cove_types::WalletId,
) -> Result<(), crate::database::Error> {
    if hooks().is_some() {
        crate::database::portfolio::PortfolioKey::new(target, id).remove(write)?;
    }

    Ok(())
}

/// Persisted wallet changes supersede any tick that read the previous data
pub(crate) fn wallets_changed(target: SelectedWalletTarget, clear: bool) {
    if let Some(mut gate) = hooks() {
        gate.changed(target, clear);
    }
}

impl Gate {
    fn changed(&mut self, target: SelectedWalletTarget, clear: bool) {
        if let Some(active) = &mut self.active
            && active.session.target == target
        {
            if clear {
                active.publish(Presentation::Loading);
            }

            active.data_changed();
        }
    }
}

/// Actor messages carry the original capability even if the wallet is still open after unlock
pub(crate) fn project_open(
    session: PortfolioSession,
    wallet: &crate::wallet::Wallet,
    inventory: &crate::wallet::metadata::WalletMetadata,
) -> Option<Projection> {
    let _read = ReadPermit::acquire(session)?;
    if inventory.target() != session.target
        || &wallet.metadata != inventory
        || !wallet.uses_persistent_storage()
    {
        return None;
    }

    let descriptor = wallet.bdk.public_descriptor(bdk_wallet::KeychainKind::External);
    if crate::wallet::addressing::address_type_for_descriptor_type(descriptor.desc_type())
        != Some(inventory.address_type)
    {
        return None;
    }

    let data = Projection::extract(&wallet.bdk);
    GATE.lock().current(session)?;
    Some(data)
}
