//! Each request suspends until the simulation delivers its reply or drops the executor

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use bitcoin::{Psbt, Transaction};
use futures::channel::oneshot;
use tokio::sync::watch;
use url::Url;

use super::super::payjoin::{
    FallbackReason, PayjoinSessionId,
    io::{PayjoinClock, PayjoinIo, PayjoinTransport, PayjoinWalletSink},
};

pub(crate) struct Clock {
    time: watch::Sender<(Instant, u64)>,
}

impl Clock {
    pub(crate) fn new() -> Self {
        Self { time: watch::Sender::new((Instant::now(), 1_800_000_000)) }
    }

    pub(crate) fn advance(&self, seconds: u64) {
        self.time.send_modify(|(now, wall)| {
            *now += Duration::from_secs(seconds);
            *wall += seconds;
        });
    }

    pub(crate) fn skew(&self, seconds: i64) {
        self.time.send_modify(|(_, wall)| *wall = wall.checked_add_signed(seconds).unwrap());
    }
}

#[async_trait::async_trait]
impl PayjoinClock for Clock {
    fn now(&self) -> Instant {
        self.time.borrow().0
    }

    fn unix_now_secs(&self) -> u64 {
        self.time.borrow().1
    }

    async fn sleep_until(&self, at: Instant) {
        self.time.subscribe().wait_for(|(now, _)| *now >= at).await.unwrap();
    }
}

pub(crate) struct Pending {
    pub(crate) request: payjoin::Request,
    pub(crate) timeout: Duration,
    pub(crate) respond: oneshot::Sender<eyre::Result<Vec<u8>>>,
}

impl Pending {
    pub(crate) fn relay(&self) -> Url {
        let url = Url::parse(&self.request.url).unwrap();
        assert_eq!(url.path(), "/https://directory.test/");
        url.join("/").unwrap()
    }
}

pub(crate) enum Delivery {
    Sign(Box<Psbt>),
    Fallback,
    Unsaved(FallbackReason),
}

#[derive(Clone)]
struct Transport(flume::Sender<Pending>);

#[async_trait::async_trait]
impl PayjoinTransport for Transport {
    async fn post(&self, request: payjoin::Request, timeout: Duration) -> eyre::Result<Vec<u8>> {
        let (respond, reply) = oneshot::channel();
        self.0.send(Pending { request, timeout, respond }).unwrap();
        reply.await.expect("simulation dropped an active request")
    }
}

struct Wallet {
    id: PayjoinSessionId,
    original: Transaction,
    messages: flume::Sender<Delivery>,
}

impl PayjoinWalletSink for Wallet {
    fn success(&self, id: PayjoinSessionId, proposal: Psbt, fallback: Transaction) {
        assert_eq!(id, self.id);
        assert_eq!(fallback, self.original);
        self.messages.send(Delivery::Sign(Box::new(proposal))).unwrap();
    }

    fn fallback(&self, id: PayjoinSessionId, tx: Transaction) {
        assert_eq!(id, self.id);
        assert_eq!(tx, self.original);
        self.messages.send(Delivery::Fallback).unwrap();
    }

    fn fallback_not_saved(&self, id: PayjoinSessionId, reason: FallbackReason) {
        assert_eq!(id, self.id);
        self.messages.send(Delivery::Unsaved(reason)).unwrap();
    }
}

pub(crate) fn connect(
    clock: Arc<Clock>,
    id: PayjoinSessionId,
    original: Transaction,
) -> (PayjoinIo, flume::Receiver<Pending>, flume::Receiver<Delivery>) {
    let (requests, pending) = flume::unbounded();
    let (messages, delivered) = flume::unbounded();
    let io = PayjoinIo {
        clock,
        wallet: Box::new(Wallet { id, original, messages }),
        transport: Arc::new(move || Ok(Box::new(Transport(requests.clone())))),
    };
    (io, pending, delivered)
}
