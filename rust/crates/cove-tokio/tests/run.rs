//! `task::run` from a thread that is not on the app runtime, as a Swift or Kotlin executor polls
//! an async export. Its own test binary, since the app runtime is a process-wide `OnceLock`

// the test builds the app runtime that `cove_tokio` then holds
#![allow(clippy::disallowed_methods)]

use std::{
    io,
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use cove_tokio::task;
use futures::{FutureExt as _, executor::block_on};

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn run_reaches_the_app_runtime_from_a_foreign_thread() {
    let (handle_sender, handle_receiver) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();

        runtime.block_on(async {
            cove_tokio::init();
            handle_sender.send(()).unwrap();
            std::future::pending::<()>().await;
        });
    });

    handle_receiver.recv().unwrap();

    // a Tokio timer panics with no reactor unless it runs on the app runtime
    let slept = block_on(task::run(async {
        tokio::time::sleep(Duration::from_millis(1)).await;
        7
    }));

    assert_eq!(slept, 7);

    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt().with_writer(move || writer.clone()).finish();
    tracing::subscriber::with_default(subscriber, || {
        block_on(task::run(async { tracing::info!("logged inside the task") }));
    });

    let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(logged.contains("logged inside the task"), "task logs missed the caller's subscriber");

    let panicked =
        block_on(AssertUnwindSafe(task::run(async { panic!("task failed") })).catch_unwind());
    let payload = panicked.unwrap_err();
    assert_eq!(payload.downcast_ref::<&str>(), Some(&"task failed"));
}
