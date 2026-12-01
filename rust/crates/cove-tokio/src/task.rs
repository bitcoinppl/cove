use crate::TOKIO;

use act_zero::{Actor, Addr};
use core::future::Future;
use futures::task::{Spawn, SpawnError};
use tokio::task::{JoinError, JoinHandle};
use tracing::instrument::WithSubscriber as _;

struct CustomRuntime;

impl Spawn for CustomRuntime {
    fn spawn_obj(&self, future: futures::future::FutureObj<'static, ()>) -> Result<(), SpawnError> {
        spawn(future);
        Ok(())
    }
}

pub fn spawn<T>(task: T) -> JoinHandle<T::Output>
where
    T: Future + Send + 'static,
    T::Output: Send + 'static,
{
    TOKIO.get().expect("tokio runtime not initialized").spawn(task)
}

/// Run `task` on the app runtime and wait for its output
///
/// An async UniFFI export without `async_runtime = "tokio"` is polled by Swift or Kotlin on a
/// thread with no Tokio runtime, so it awaits its work through this to reach a reactor and timers.
/// The task logs to the caller's tracing subscriber, and a panic in it resumes in the caller
pub async fn run<T>(task: T) -> T::Output
where
    T: Future + Send + 'static,
    T::Output: Send + 'static,
{
    // a test's thread-local log capture still sees what the task logs
    match spawn(task.with_current_subscriber()).await {
        Ok(output) => output,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => panic!("the app runtime shut down while running a task"),
    }
}

pub fn block_on<T>(task: T) -> T::Output
where
    T: Future + Send + 'static,
    T::Output: Send + 'static,
{
    let handle = TOKIO.get().expect("tokio runtime not initialized");
    handle.block_on(task)
}

/// Run `f` on a blocking thread; the returned handle answers with its result
pub fn spawn_blocking<F, R>(f: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    TOKIO.get().expect("tokio runtime not initialized").spawn_blocking(f)
}

/// Log a join failure at the task owner unless it is the normal cancellation of an aborted task
///
/// Release builds abort on panic, so this mostly surfaces panics in debug and test builds; the
/// panic hook records the location either way
pub fn log_unexpected_join_error(operation: &str, error: &JoinError) {
    if error.is_cancelled() {
        return;
    }

    // the join error's Display carries the panic payload, which can hold secrets
    tracing::error!("{operation} task panicked");
}

/// Provides an infallible way to spawn an actor onto the Tokio runtime,
/// equivalent to `Addr::new`.
pub fn spawn_actor<T: Actor>(actor: T) -> Addr<T> {
    Addr::new(&CustomRuntime, actor).unwrap()
}
