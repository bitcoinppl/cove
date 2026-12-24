//! One node request for a committed payment, including across wallet reopen

use std::{collections::HashMap, sync::LazyLock};

use bitcoin::{Transaction, Txid};
use cove_tokio::FutureTimeoutExt as _;
use cove_types::{Network, WalletId};
use cove_util::ResultExt as _;
use futures::{
    FutureExt as _,
    future::{BoxFuture, Shared},
};
use parking_lot::Mutex;
use tracing::warn;

use crate::{
    database::Database,
    manager::wallet_manager::Error,
    node::{Node, client::NodeClient},
};

type Request = Shared<BoxFuture<'static, Result<(), Error>>>;
type Payments = HashMap<(WalletId, Txid), Request>;

static ACTIVE: LazyLock<Mutex<Payments>> = LazyLock::new(Mutex::default);

/// Join the previous wallet actor's request if it still owns this transaction
pub(crate) fn start(wallet: WalletId, network: Network, tx: Transaction) -> Request {
    let key = (wallet, tx.compute_txid());
    let mut active = ACTIVE.lock();

    if let Some(request) = active.get(&key) {
        return request.clone();
    }

    let node = Database::global().global_config.selected_node_for_network(network);
    let request_key = key.clone();
    let request = async move {
        let result = broadcast(node, tx).await;

        // leave before anyone can see the result, so a retry after a refusal sends again instead
        // of joining this finished request
        ACTIVE.lock().remove(&request_key);
        result
    }
    .boxed()
    .shared();
    active.insert(key.clone(), request.clone());

    // a destructive close can terminate the actor before the node accepts its transaction
    let pending = request.clone();
    cove_tokio::task::spawn(async move {
        if let Err(error) = pending.await {
            warn!("failed to broadcast committed Payjoin transaction {}: {error}", key.1);
        }
    });

    request
}

async fn broadcast(node: Node, tx: Transaction) -> Result<(), Error> {
    let timeout = node.route().map_err_str(Error::NodeConnectionFailed)?.timeouts().request;
    let client = async {
        let client =
            NodeClient::for_payjoin(&node).await.map_err_str(Error::NodeConnectionFailed)?;
        client.check_url().await.map_err_str(Error::NodeConnectionFailed)?;
        Ok::<_, Error>(client)
    }
    .with_timeout(timeout)
    .await
    .map_err(|_| Error::NodeConnectionFailed("node connection timed out".to_string()))??;

    let selected = Database::global().global_config.selected_node_for_network(node.network);
    if client.connection_identity() != &selected.connection_identity() {
        return Err(Error::NodeConnectionFailed("the selected node changed".to_string()));
    }

    // Electrum runs blocking I/O. Its socket timeout must end the send before a retry can start
    let txid = tx.compute_txid();
    if let Err(error) = client.broadcast_transaction(tx).await {
        let known = client.get_transaction(txid).with_timeout(timeout).await;
        if !matches!(known, Ok(Ok(Some(found))) if found.compute_txid() == txid) {
            return Err(Error::BroadcastError(format!(
                "failed to broadcast committed Payjoin transaction: {error}"
            )));
        }
    }

    Ok(())
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::{ACTIVE, WalletId};
    use crate::test_support::fake_node::wait_until;

    /// Wait for detached requests to finish before simulating a new app process
    pub(crate) async fn drain_wallet_requests(id: &WalletId) {
        wait_until("the previous process to release its node requests", || {
            !ACTIVE.lock().keys().any(|(wallet, _)| wallet == id)
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        database::Database,
        manager::wallet_manager::{Error, fake_node_tests::Fixture},
        test_support::fake_node::{FakeNode, wait_until},
    };
    use bitcoin::{
        Amount, OutPoint, ScriptBuf, Transaction, TxIn, TxOut, Txid, absolute::LockTime,
        hashes::Hash as _, transaction::Version,
    };
    use cove_types::WalletId;

    /// A payment every node refuses, because it spends a coin that never existed
    fn spend_of_an_unknown_coin() -> Transaction {
        let coin = OutPoint { txid: Txid::from_byte_array([7; 32]), vout: 0 };

        Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn { previous_output: coin, ..TxIn::default() }],
            output: vec![TxOut { value: Amount::from_sat(1_000), script_pubkey: ScriptBuf::new() }],
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn retry_right_after_a_refusal_sends_the_same_payment_again() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fx = Fixture::signet();
        let (wallet, network, tx) = (WalletId::new(), fx.network, spend_of_an_unknown_coin());
        let payment = tx.clone();

        // the app's runtime has one thread, so nothing else on it can run between seeing the
        // refusal and retrying
        let (refused, retried) = cove_tokio::task::spawn(async move {
            let refused = super::start(wallet.clone(), network, payment.clone()).await;
            let retried = super::start(wallet, network, payment).await;
            (refused, retried)
        })
        .await
        .unwrap();

        assert!(matches!(refused, Err(Error::BroadcastError(_))), "{refused:?}");
        assert_eq!(retried, refused);
        assert_eq!(fx.node.esplora_broadcast_attempts(), [tx.clone(), tx]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn calls_during_a_running_request_send_the_payment_once() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fx = Fixture::signet();
        let (wallet, tx) = (WalletId::new(), spend_of_an_unknown_coin());
        let (gate, _rule) = fx.node.on("/tx").hold();

        let first = super::start(wallet.clone(), fx.network, tx.clone());
        wait_until("the node to hold the payment", || gate.waiting() == 1).await;
        let second = super::start(wallet, fx.network, tx.clone());
        gate.open();

        let (first, second) = tokio::join!(first, second);
        assert!(matches!(first, Err(Error::BroadcastError(_))), "{first:?}");
        assert_eq!(second, first);
        assert_eq!(fx.node.esplora_broadcast_attempts(), [tx]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn payjoin_node_replaced_before_dispatch_blocks_both_nodes() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fx = Fixture::signet();
        let selected = Database::global().global_config.selected_node_for_network(fx.network);
        let other = FakeNode::start(fx.network.into());
        other.select_esplora();
        let tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![],
            output: vec![],
        };

        let result = super::broadcast(selected, tx).await;
        assert_eq!(result, Err(Error::NodeConnectionFailed("the selected node changed".into())));
        assert!(fx.node.esplora_broadcast_attempts().is_empty());
        assert!(other.esplora_broadcast_attempts().is_empty());
    }
}
