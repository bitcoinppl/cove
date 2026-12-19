//! One node request for a committed payment, including across wallet reopen

use std::{collections::HashMap, sync::LazyLock};

use bitcoin::{Transaction, Txid};
use cove_tokio::FutureTimeoutExt as _;
use cove_types::WalletId;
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
pub(crate) fn start(wallet: WalletId, tx: Transaction) -> Request {
    let key = (wallet, tx.compute_txid());
    let mut active = ACTIVE.lock();

    if let Some(request) = active.get(&key) {
        return request.clone();
    }

    let node = Database::global().global_config.selected_node();
    let request = broadcast(node, tx).boxed().shared();
    active.insert(key.clone(), request.clone());

    // a destructive close can terminate the actor before the node accepts its transaction
    let pending = request.clone();
    cove_tokio::task::spawn(async move {
        let result = pending.await;
        ACTIVE.lock().remove(&key);

        if let Err(error) = result {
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

    let selected = Database::global().global_config.selected_node();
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
