//! External effects of a sender negotiation

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use act_zero::{WeakAddr, send};
use bitcoin::{Psbt, Transaction};
use eyre::Result;

use super::{
    FallbackReason, PayjoinSessionId, WalletActor, http_post, routed_client, unix_now_secs,
};

/// One route snapshot for a POST round or a single long poll
#[async_trait::async_trait]
pub(crate) trait PayjoinTransport: Send + Sync {
    async fn post(&self, req: payjoin::Request, timeout: Duration) -> Result<Vec<u8>>;
}

struct RoutedPayjoinTransport(reqwest::Client);

#[async_trait::async_trait]
impl PayjoinTransport for RoutedPayjoinTransport {
    async fn post(&self, req: payjoin::Request, timeout: Duration) -> Result<Vec<u8>> {
        http_post(&self.0, req, timeout).await
    }
}

/// Wall time reconstructs a deadline once, then only monotonic time drives the actor
#[async_trait::async_trait]
pub(crate) trait PayjoinClock: Send + Sync {
    fn now(&self) -> Instant;
    fn unix_now_secs(&self) -> u64;
    async fn sleep_until(&self, at: Instant);
}

pub(crate) struct SystemPayjoinClock;

#[async_trait::async_trait]
impl PayjoinClock for SystemPayjoinClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn unix_now_secs(&self) -> u64 {
        unix_now_secs()
    }

    async fn sleep_until(&self, at: Instant) {
        tokio::time::sleep_until(at.into()).await;
    }
}

/// The wallet owns proposal signing, fallback recovery and broadcast
pub(crate) trait PayjoinWalletSink: Send + Sync {
    fn success(&self, id: PayjoinSessionId, proposal: Psbt, fallback: Transaction);
    fn fallback(&self, id: PayjoinSessionId, tx: Transaction);
    fn fallback_not_saved(&self, id: PayjoinSessionId, reason: FallbackReason);
}

impl PayjoinWalletSink for WeakAddr<WalletActor> {
    fn success(&self, id: PayjoinSessionId, proposal: Psbt, fallback: Transaction) {
        send!(self.handle_payjoin_success(id, proposal, fallback));
    }

    fn fallback(&self, id: PayjoinSessionId, tx: Transaction) {
        send!(self.handle_payjoin_fallback(id, tx));
    }

    fn fallback_not_saved(&self, id: PayjoinSessionId, reason: FallbackReason) {
        send!(self.payjoin_fallback_not_saved(id, reason));
    }
}

pub(crate) type TransportFactory =
    Arc<dyn Fn() -> Result<Box<dyn PayjoinTransport>, String> + Send + Sync>;

pub(crate) struct PayjoinIo {
    pub(crate) wallet: Box<dyn PayjoinWalletSink>,
    pub(crate) clock: Arc<dyn PayjoinClock>,
    pub(crate) transport: TransportFactory,
}

impl From<WeakAddr<WalletActor>> for PayjoinIo {
    fn from(wallet: WeakAddr<WalletActor>) -> Self {
        Self {
            wallet: Box::new(wallet),
            clock: Arc::new(SystemPayjoinClock),

            // resolve Tor inside each request future, including after a restart
            transport: Arc::new(|| Ok(Box::new(RoutedPayjoinTransport(routed_client()?)))),
        }
    }
}
