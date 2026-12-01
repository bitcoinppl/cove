use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use tokio::task::{JoinError, JoinHandle};

/// A task that will be cancelled (aborted) when dropped
#[derive(Debug)]
pub struct AbortableTask<T>(JoinHandle<T>);

impl<T> AbortableTask<T> {
    pub const fn new(handle: JoinHandle<T>) -> Self {
        Self(handle)
    }
}

impl<T> AbortableTask<T>
where
    T: Send + 'static,
{
    pub fn spawn<F>(fut: F) -> Self
    where
        F: Future<Output = T> + Send + 'static,
    {
        Self(crate::task::spawn(fut))
    }
}

impl<T> Drop for AbortableTask<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Awaiting the task gives its result, and dropping the await, as UniFFI does when the foreign
/// caller cancels, stops the task instead of leaving it running unobserved
impl<T> Future for AbortableTask<T> {
    type Output = Result<T, JoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::channel::oneshot;

    use super::AbortableTask;

    #[test]
    fn awaiting_gives_the_result_and_giving_up_stops_the_task() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        runtime.block_on(async {
            crate::init();
            assert_eq!(AbortableTask::spawn(async { 7_u8 }).await.unwrap(), 7);

            // the task holds the sender until it finishes, which it never does on its own, so
            // the receiver hears the sender drop only once the task is stopped
            let (sender, receiver) = oneshot::channel::<()>();
            let task = AbortableTask::spawn(async move {
                let _sender = sender;
                std::future::pending::<()>().await;
            });

            let gave_up = tokio::time::timeout(Duration::from_millis(20), task).await;
            assert!(gave_up.is_err(), "the never-ending task finished");

            let stopped = tokio::time::timeout(Duration::from_secs(5), receiver).await;
            assert!(
                matches!(stopped, Ok(Err(oneshot::Canceled))),
                "the task kept running after its await was dropped"
            );
        });
    }
}
