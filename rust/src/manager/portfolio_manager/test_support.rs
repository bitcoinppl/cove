use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use cove_types::WalletId;
use parking_lot::Mutex;

static WATCHERS: AtomicUsize = AtomicUsize::new(0);
static REQUESTS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn record_watcher() {
    WATCHERS.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn record_node() {
    REQUESTS.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn traffic() -> (usize, usize) {
    (WATCHERS.load(Ordering::Relaxed), REQUESTS.load(Ordering::Relaxed))
}

struct Pause {
    id: WalletId,
    entered: flume::Sender<()>,
    resume: flume::Receiver<()>,
}

static PAUSE: Mutex<Option<Pause>> = Mutex::new(None);

pub(crate) fn pause(id: &WalletId) -> (flume::Receiver<()>, flume::Sender<()>) {
    let (entered, wait) = flume::bounded(1);
    let (release, resume) = flume::bounded(1);
    *PAUSE.lock() = Some(Pause { id: id.clone(), entered, resume });
    (wait, release)
}

pub(crate) fn before_commit(id: &WalletId) {
    let pause = PAUSE.lock().take_if(|pause| pause.id == *id);
    if let Some(pause) = pause {
        pause.entered.send(()).unwrap();
        pause.resume.recv_timeout(Duration::from_secs(15)).unwrap();
    }
}
