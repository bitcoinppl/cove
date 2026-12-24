//! One request at a time on an Electrum connection, for both kinds of [`super::Transport`]

use std::sync::atomic::{AtomicU64, Ordering};

use bdk_electrum::electrum_client::Error;
use parking_lot::FairMutex;

/// A connection that its requests take turns on, in the order they asked
///
/// electrum-client lets requests share a connection by having one of them read for all, but when
/// that one leaves, the others can be left waiting with nobody reading, and nothing times that
/// wait out. A request that has the connection to itself, through its retry and reconnect, never
/// waits on another. It costs little speed, since electrum-client can't send while a read is
/// blocked anyway: nothing measurable when the delay is all network, and about 6% fewer batches
/// a second with 20 ms of network delay and 10 ms of server work each
///
/// [`FairMutex`] hands the connection to whoever has waited longest, so a scan that asks again
/// right after each batch can't keep a height check waiting for more than the batch in progress
pub(crate) struct Turns<C> {
    connection: FairMutex<C>,
    /// How many times the connection failed for good, as [`Failure::Outage`] describes
    outages: AtomicU64,
}

/// A request's place in line
///
/// Records the outages seen when the request joined, so it can tell one that happened while it
/// waited, whose failure it shares, from an earlier one, after which it has to try for itself
pub(crate) struct Ticket<'a, C> {
    turns: &'a Turns<C>,
    outages_on_arrival: u64,
}

/// Why a request failed on its turn
pub(crate) enum Failure {
    /// Only this request failed, so the next one tries the connection
    Request(Error),
    /// The connection failed and couldn't be reopened, or was lost again on the retry, so everyone
    /// already in line would likely wait out the same timeouts. A server that hangs up on this one
    /// request looks the same, and fails the requests in line with it
    Outage(Error),
}

/// A request that failed because the connection did while it waited in line
///
/// It reached no server, which a broadcast has to be able to tell from one that may have
#[derive(Debug, thiserror::Error)]
#[error("the request was not sent, because the connection to the node failed first")]
pub(crate) struct NotSent;

impl From<NotSent> for Error {
    fn from(not_sent: NotSent) -> Self {
        Self::IOError(std::io::Error::new(std::io::ErrorKind::NotConnected, not_sent))
    }
}

impl<C> Turns<C> {
    pub(crate) const fn new(connection: C) -> Self {
        Self { connection: FairMutex::new(connection), outages: AtomicU64::new(0) }
    }

    /// Joins the line
    pub(crate) fn join(&self) -> Ticket<'_, C> {
        Ticket { turns: self, outages_on_arrival: self.outages.load(Ordering::SeqCst) }
    }
}

impl<C> Ticket<'_, C> {
    /// Waits for this request's turn and runs it, unless the connection failed in the meantime
    pub(crate) fn run<T>(
        self,
        request: impl FnOnce(&mut C) -> Result<T, Failure>,
    ) -> Result<T, Error> {
        let mut connection = self.turns.connection.lock();
        if self.turns.outages.load(Ordering::SeqCst) != self.outages_on_arrival {
            return Err(NotSent.into());
        }

        request(&mut connection).map_err(|failure| match failure {
            Failure::Request(error) => error,
            Failure::Outage(error) => {
                self.turns.outages.fetch_add(1, Ordering::SeqCst);
                error
            }
        })
    }
}
