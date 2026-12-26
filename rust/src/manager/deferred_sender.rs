use std::{collections::VecDeque, fmt::Debug, sync::Arc};

use flume::{SendError, Sender, TrySendError};
use parking_lot::Mutex;
use tracing::{error, trace};

use cove_tokio::task;

pub trait DebugSend: Debug + Send + Sync + 'static {}
impl<T> DebugSend for T where T: Debug + Send + Sync + 'static {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SingleOrMany<T> {
    Single(T),
    Many(Vec<T>),
}

impl<T> SingleOrMany<T> {
    /// The message type and count, for logs
    ///
    /// Payloads carry wallet names, UTXO labels, routes and typed text, so logs print this
    /// instead of the messages
    pub fn log_summary(&self) -> String {
        let type_name = std::any::type_name::<T>();
        let kind = type_name.rsplit("::").next().unwrap_or(type_name);

        match self {
            Self::Single(_) => kind.to_string(),
            Self::Many(messages) => format!("{} x {kind}", messages.len()),
        }
    }
}

impl<T> From<T> for SingleOrMany<T> {
    fn from(msg: T) -> Self {
        Self::Single(msg)
    }
}

impl<T> From<Vec<T>> for SingleOrMany<T> {
    fn from(msgs: Vec<T>) -> Self {
        Self::Many(msgs)
    }
}

#[derive(Debug, Clone)]
pub struct DeferredSender<T: DebugSend> {
    sender: MessageSender<T>,
    buffer: Vec<T>,
}

impl<T: DebugSend> DeferredSender<T> {
    pub const fn new(sender: MessageSender<T>) -> Self {
        Self { sender, buffer: vec![] }
    }

    pub fn queue(&mut self, message: T) {
        self.buffer.push(message);
    }
}

/// Sends reconcile messages in the order they were sent, even when the bounded channel is full
///
/// Each message is a delta that the UI applies over the last one, so a stale update that arrives
/// late overwrites newer state, such as a valid address replaced by the `None` from an earlier
/// keystroke. Clones share the overflow queue, so they keep one order between them
#[derive(Debug)]
pub struct MessageSender<T> {
    sender: Sender<SingleOrMany<T>>,
    overflow: Arc<Mutex<Overflow<T>>>,
}

/// The first sender owns delivery until the channel has room, even while the queue is empty
#[derive(Debug)]
enum Overflow<T> {
    Idle,
    Draining(VecDeque<SingleOrMany<T>>),
}

impl<T> Clone for MessageSender<T> {
    fn clone(&self) -> Self {
        Self { sender: self.sender.clone(), overflow: self.overflow.clone() }
    }
}

/// Hands off queued messages even if the waiting caller cancels its send
struct ResumeDrain<'a, T: DebugSend>(&'a MessageSender<T>);

impl<T: DebugSend> Drop for ResumeDrain<'_, T> {
    fn drop(&mut self) {
        if let Some(next) = self.0.next_message() {
            self.0.start_drain(next);
        }
    }
}

impl<T: DebugSend> MessageSender<T> {
    pub fn new(sender: Sender<SingleOrMany<T>>) -> Self {
        Self { sender, overflow: Arc::new(Mutex::new(Overflow::Idle)) }
    }

    pub fn send(&self, message: impl Into<SingleOrMany<T>>) {
        if let Err(err) = self.send_checked(message) {
            error!("unable to send reconcile message: {err}");
        }
    }

    /// Sends like [`send`](Self::send), but hands the message back when the receiver is gone, so
    /// a producer can stop work nobody will see
    pub fn send_checked(
        &self,
        message: impl Into<SingleOrMany<T>>,
    ) -> Result<(), SendError<SingleOrMany<T>>> {
        if let Some(first) = self.submit(message.into())? {
            self.start_drain(first);
        }

        Ok(())
    }

    /// Blocks for room without a runtime, unless an earlier sender already owns the queue
    pub fn send_blocking(&self, message: impl Into<SingleOrMany<T>>) {
        let result = self.submit(message.into()).and_then(|first| {
            let Some(first) = first else { return Ok(()) };
            let _resume = ResumeDrain(self);
            self.sender.send(first)
        });

        if let Err(err) = result {
            error!("unable to send reconcile message: {err}");
        }
    }

    /// Waits for room unless an earlier sender already owns the queue
    pub async fn send_async(&self, message: impl Into<SingleOrMany<T>>) {
        let result = match self.submit(message.into()) {
            Ok(None) => return,
            Ok(Some(first)) => {
                let _resume = ResumeDrain(self);
                self.sender.send_async(first).await
            }

            Err(err) => Err(err),
        };

        if let Err(err) = result {
            error!("unable to send reconcile message: {err}");
        }
    }

    /// Returns the first waiting message only to the sender responsible for draining
    fn submit(
        &self,
        message: SingleOrMany<T>,
    ) -> Result<Option<SingleOrMany<T>>, SendError<SingleOrMany<T>>> {
        trace!("send: {}", message.log_summary());

        let mut overflow = self.overflow.lock();
        if let Overflow::Draining(queue) = &mut *overflow {
            if self.sender.is_disconnected() {
                return Err(SendError(message));
            }

            queue.push_back(message);
            return Ok(None);
        }

        match self.sender.try_send(message) {
            Ok(()) => Ok(None),
            Err(TrySendError::Full(message)) => {
                // reserve the head before releasing the lock, never hold it while waiting
                *overflow = Overflow::Draining(VecDeque::new());
                Ok(Some(message))
            }

            Err(TrySendError::Disconnected(message)) => Err(SendError(message)),
        }
    }

    fn next_message(&self) -> Option<SingleOrMany<T>> {
        let mut overflow = self.overflow.lock();
        let Overflow::Draining(queue) = &mut *overflow else { return None };

        if !self.sender.is_disconnected()
            && let Some(next) = queue.pop_front()
        {
            return Some(next);
        }

        *overflow = Overflow::Idle;
        None
    }

    fn start_drain(&self, first: SingleOrMany<T>) {
        let sender = self.clone();
        let drain = async move {
            let mut pending = Some(first);
            while let Some(message) = pending {
                if let Err(err) = sender.sender.send_async(message).await {
                    error!("unable to send reconcile message: {err}");
                }

                pending = sender.next_message();
            }
        };

        if cove_tokio::is_tokio_initialized() {
            task::spawn(drain);
        } else {
            // synchronous managers can queue followers before app runtime initialization
            std::thread::spawn(move || futures::executor::block_on(drain));
        }
    }
}

impl<T: DebugSend> Drop for DeferredSender<T> {
    fn drop(&mut self) {
        let mut msgs = std::mem::take(&mut self.buffer);
        match msgs.len() {
            0 => {}
            1 => self.sender.send(SingleOrMany::Single(msgs.pop().expect("just checked len"))),
            _ => self.sender.send(SingleOrMany::Many(msgs)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MessageSender, SingleOrMany};
    use futures::FutureExt as _;

    #[tokio::test]
    async fn pending_async_send_reserves_its_place_before_unlock() {
        crate::test_support::ensure_tokio_runtime();
        let (tx, rx) = flume::bounded(1);
        let sender = MessageSender::new(tx);
        sender.send(1);
        let first = sender.send_async(2);
        tokio::pin!(first);
        assert!(futures::poll!(&mut first).is_pending());

        // a later send must join the queue, not compete for the next channel slot
        assert_eq!(sender.clone().send_async(3).now_or_never(), Some(()));
        sender.send_blocking(4);
        assert_eq!(rx.recv_async().await.unwrap(), SingleOrMany::Single(1));
        first.await;

        for value in 2..=4 {
            assert_eq!(rx.recv_async().await.unwrap(), SingleOrMany::Single(value));
        }
    }

    #[test]
    fn cancelling_a_waiter_releases_followers_in_order() {
        let (tx, rx) = flume::bounded(1);
        let sender = MessageSender::new(tx);
        sender.send_blocking(1);

        {
            let mut waiting = Box::pin(sender.send_async(2));
            assert!(waiting.as_mut().now_or_never().is_none());
            sender.send_checked(3).unwrap();
            sender.send_blocking(4);
        }

        for value in [1, 3, 4] {
            assert_eq!(rx.recv().unwrap(), SingleOrMany::Single(value));
        }
    }

    #[test]
    fn log_summary_names_the_type_and_count_without_payloads() {
        let single = SingleOrMany::Single("abandon ability able".to_string());
        let many = SingleOrMany::Many(vec!["abandon".to_string(), "ability".to_string()]);

        assert_eq!(single.log_summary(), "String");
        assert_eq!(many.log_summary(), "2 x String");
    }
}
