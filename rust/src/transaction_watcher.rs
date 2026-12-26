use std::{sync::Arc, time::Duration};

use act_zero::*;
use bitcoin::Txid;
use cove_types::Network;
use tracing::{debug, error, info, trace, warn};

use crate::{
    database::Database,
    manager::wallet_manager::actor::WalletActor,
    node::{
        client::{Error as NodeError, NodeClient, NodeClientOptions},
        client_builder::NodeClientBuilder,
    },
};

pub const TRANSACTION_WATCHER_TERMINAL_CONFIRMATIONS: u32 = 3;

/// Watches a transaction until it reaches the terminal confirmation count
#[derive(Debug)]
pub struct TransactionWatcher {
    wallet_actor: WeakAddr<WalletActor>,
    addr: WeakAddr<Self>,
    tx_id: Txid,
    options: NodeClientOptions,
    network: Network,
    client: Option<NodeClient>,
    keep_watching: bool,
    // polls that failed since the node last answered, so the log shows a node that keeps failing
    consecutive_failures: u32,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub enum TransactionWatcherEvent {
    ConfirmedObserved { tx_id: Txid },
}

#[derive(Debug)]
enum TransactionWatcherPollResult {
    Pending(NodeClient),
    Confirmed(NodeClient),
    Failed(NodeError),
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum TransactionWatcherPollKind {
    Pending,
    Confirmed,
    Failed,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct TransactionWatcherPollPlan {
    keep_connection: bool,
    notify_confirmed: bool,
    wait_time: Duration,
}

#[async_trait::async_trait]
impl Actor for TransactionWatcher {
    async fn started(&mut self, addr: Addr<Self>) -> ActorResult<()> {
        self.addr = addr.downgrade();
        send!(self.addr.poll());

        Produces::ok(())
    }

    async fn error(&mut self, error: ActorError) -> bool {
        error!("TransactionWatcher Error: {error:?}");
        false
    }
}

impl TransactionWatcher {
    pub fn new(
        wallet_actor: WeakAddr<WalletActor>,
        tx_id: Txid,
        options: NodeClientOptions,
        network: Network,
    ) -> Self {
        #[cfg(test)]
        crate::manager::portfolio_manager::test_support::record_watcher();
        debug!("creating transaction watcher for {tx_id}");
        Self {
            wallet_actor,
            addr: Default::default(),
            tx_id,
            options,
            network,
            client: None,
            keep_watching: true,
            consecutive_failures: 0,
        }
    }

    fn poll_node(&self) -> crate::node::Node {
        Database::global().global_config.selected_node_for_network(self.network)
    }

    pub async fn poll(&mut self) -> ActorResult<()> {
        if !self.keep_watching {
            return Produces::ok(());
        }

        let selected_node = self.poll_node();
        let connection_identity = selected_node.connection_identity();
        let client = self
            .client
            .take()
            .filter(|client| client.connection_identity() == &connection_identity);
        let builder = NodeClientBuilder { node: selected_node, options: self.options };
        let tx_id = self.tx_id;

        trace!("checking txn: {tx_id}");
        self.addr.send_fut_with(|addr| async move {
            let result = poll_transaction(client, builder, tx_id).await;
            send!(addr.handle_poll_result(result));
        });

        Produces::ok(())
    }

    async fn handle_poll_result(
        &mut self,
        result: TransactionWatcherPollResult,
    ) -> ActorResult<()> {
        if !self.keep_watching {
            return Produces::ok(());
        }

        let kind = match result {
            TransactionWatcherPollResult::Pending(client) => {
                self.client = Some(client);
                self.record_poll_success();
                TransactionWatcherPollKind::Pending
            }

            TransactionWatcherPollResult::Confirmed(client) => {
                self.client = Some(client);
                self.record_poll_success();
                TransactionWatcherPollKind::Confirmed
            }

            TransactionWatcherPollResult::Failed(error) => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);

                // polls repeat until the node answers, so log only the start of a failure run
                if self.consecutive_failures == 1 {
                    warn!("failed to check txn {}, will keep retrying: {error:?}", self.tx_id);
                }

                self.client = None;
                TransactionWatcherPollKind::Failed
            }
        };

        let plan = poll_plan(kind, self.normal_wait_time());
        debug_assert_eq!(self.client.is_some(), plan.keep_connection);

        if plan.notify_confirmed {
            info!("found txn: {}", self.tx_id);
            send!(self.wallet_actor.handle_transaction_watcher_event(
                TransactionWatcherEvent::ConfirmedObserved { tx_id: self.tx_id }
            ));
        }

        self.schedule_poll(plan.wait_time);

        Produces::ok(())
    }

    pub async fn stop_watching(&mut self) -> ActorResult<()> {
        debug!("stop_watching for txn {}", self.tx_id);
        self.keep_watching = false;
        self.client = None;
        Produces::ok(())
    }

    pub(crate) async fn is_watching(&mut self) -> ActorResult<bool> {
        Produces::ok(self.keep_watching)
    }

    fn schedule_poll(&self, wait_time: Duration) {
        self.addr.send_fut_with(move |addr| async move {
            tokio::time::sleep(wait_time).await;
            send!(addr.poll());
        });
    }

    fn record_poll_success(&mut self) {
        if self.consecutive_failures > 0 {
            info!(
                "checking txn {} recovered after {} failed polls",
                self.tx_id, self.consecutive_failures
            );
        }

        self.consecutive_failures = 0;
    }

    fn normal_wait_time(&self) -> Duration {
        match self.network {
            Network::Bitcoin | Network::Testnet | Network::Testnet4 => Duration::from_secs(20),
            Network::Signet => Duration::from_secs(10),
        }
    }
}

#[cfg(test)]
mod test_support {
    use super::*;
    use tokio::sync::{Notify, oneshot};

    impl TransactionWatcher {
        pub(crate) async fn probe(&mut self) -> ActorResult<()> {
            Produces::ok(())
        }

        /// Polls that failed since the node last answered; nonzero once a failure scheduled its retry
        pub(crate) async fn consecutive_failures_for_test(&mut self) -> ActorResult<u32> {
            Produces::ok(self.consecutive_failures)
        }

        pub(crate) async fn block_for_test(
            &mut self,
            started: oneshot::Sender<()>,
            release: Arc<Notify>,
        ) -> ActorResult<()> {
            let _ = started.send(());
            release.notified().await;
            Produces::ok(())
        }
    }
}

fn poll_plan(
    kind: TransactionWatcherPollKind,
    normal_wait_time: Duration,
) -> TransactionWatcherPollPlan {
    match kind {
        TransactionWatcherPollKind::Pending => TransactionWatcherPollPlan {
            keep_connection: true,
            notify_confirmed: false,
            wait_time: normal_wait_time,
        },
        TransactionWatcherPollKind::Confirmed => TransactionWatcherPollPlan {
            keep_connection: true,
            notify_confirmed: true,
            wait_time: normal_wait_time,
        },
        TransactionWatcherPollKind::Failed => TransactionWatcherPollPlan {
            keep_connection: false,
            notify_confirmed: false,
            wait_time: Duration::from_secs(30),
        },
    }
}

async fn poll_transaction(
    client: Option<NodeClient>,
    builder: NodeClientBuilder,
    tx_id: Txid,
) -> TransactionWatcherPollResult {
    let client = match client {
        Some(client) => client,
        None => match builder.build().await {
            Ok(client) => client,
            Err(error) => return TransactionWatcherPollResult::Failed(error),
        },
    };

    match client.get_confirmed_transaction(Arc::new(tx_id)).await {
        Ok(Some(_)) => TransactionWatcherPollResult::Confirmed(client),
        Ok(None) => TransactionWatcherPollResult::Pending(client),
        Err(error) => TransactionWatcherPollResult::Failed(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn poll_node_follows_the_watched_network() {
        use bitcoin::hashes::Hash as _;

        let _guard = crate::test_support::global_state_test_lock().lock().await;
        crate::database::test_support::init_test_database();
        let config = &Database::global().global_config;
        let network = match config.selected_network() {
            Network::Signet => Network::Bitcoin,
            _ => Network::Signet,
        };

        let watcher = TransactionWatcher::new(
            WeakAddr::default(),
            Txid::all_zeros(),
            NodeClientOptions { batch_size: 10 },
            network,
        );

        assert_eq!(watcher.poll_node(), config.selected_node_for_network(network));
    }

    #[test]
    fn failed_poll_discards_connection_and_retries() {
        let plan = poll_plan(TransactionWatcherPollKind::Failed, Duration::from_secs(20));

        assert!(!plan.keep_connection);
        assert!(!plan.notify_confirmed);
        assert_eq!(plan.wait_time, Duration::from_secs(30));
    }

    #[test]
    fn pending_poll_keeps_connection_without_notifying() {
        let normal_wait_time = Duration::from_secs(20);
        let plan = poll_plan(TransactionWatcherPollKind::Pending, normal_wait_time);

        assert!(plan.keep_connection);
        assert!(!plan.notify_confirmed);
        assert_eq!(plan.wait_time, normal_wait_time);
    }

    #[test]
    fn confirmed_poll_notifies_and_keeps_watching() {
        let normal_wait_time = Duration::from_secs(10);
        let plan = poll_plan(TransactionWatcherPollKind::Confirmed, normal_wait_time);

        assert!(plan.keep_connection);
        assert!(plan.notify_confirmed);
        assert_eq!(plan.wait_time, normal_wait_time);
    }
}
