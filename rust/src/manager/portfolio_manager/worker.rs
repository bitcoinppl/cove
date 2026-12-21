use std::time::Duration;

use act_zero::send;
use bdk_wallet::Wallet;
use cove_tokio::AbortableTask;
use eyre::{ContextCompat as _, Result, ensure};

use super::{
    Active, GATE, PortfolioSession, PortfolioView, Presentation, Projection, ReadPermit, Worker,
};
use crate::{
    bdk_store::{BdkStore, file_store_data_path},
    database::{Database, portfolio::PortfolioKey},
    wallet::{
        addressing::address_type_for_descriptor_type,
        metadata::{StoreType, WalletMetadata},
    },
    wallet_lifecycle::{
        WalletLifecycleCoordinator, WalletLifecycleFailure, WalletPersistenceOperation,
        WalletStoreWriter,
    },
};

enum ReadFailure {
    Busy,
    Unavailable,
}

impl From<WalletLifecycleFailure> for ReadFailure {
    fn from(error: WalletLifecycleFailure) -> Self {
        match error {
            WalletLifecycleFailure::ConstructionInProgress { .. }
            | WalletLifecycleFailure::ManagerClosing { .. }
            | WalletLifecycleFailure::CoordinatorBusy => Self::Busy,
            _ => Self::Unavailable,
        }
    }
}

struct Snapshot {
    view: PortfolioView,
    retry: bool,
}

impl Active {
    pub(crate) fn start_worker(&mut self, backoff: Duration) {
        self.worker = Worker::Running;
        let session = self.session;
        cove_tokio::task::spawn_blocking(move || session.run(backoff));
    }

    // at most one timer per session, with no wallet permits or worker threads held while waiting
    fn retry(&mut self, backoff: Duration) {
        let session = self.session;
        let timer = AbortableTask::spawn(async move {
            tokio::time::sleep(backoff).await;
            let mut gate = GATE.lock();
            if let Some(active) = gate.current(session)
                && matches!(active.worker, Worker::RetryScheduled { .. })
            {
                active.start_worker((backoff * 2).min(Duration::from_secs(8)));
            }
        });

        self.worker = Worker::RetryScheduled { _timer: timer };
    }
}

impl PortfolioSession {
    fn run(self, backoff: Duration) {
        let Some(_tick) = ReadPermit::acquire(self) else { return };

        loop {
            let result = self.refresh();
            let mut gate = GATE.lock();
            let Some(active) = gate.current(self) else { return };

            // only changes to the underlying data invalidate a completed snapshot
            if matches!(active.worker, Worker::DataDirty) {
                active.worker = Worker::Running;
                continue;
            }

            let retry = match result {
                Ok(Snapshot { view, retry }) => {
                    active.publish(Presentation::Ready { view, delta: None });
                    retry
                }

                Err(_) => {
                    active.publish(Presentation::Unavailable);
                    false
                }
            };

            if matches!(active.worker, Worker::RefreshPending) {
                active.worker = Worker::Running;
                continue;
            }

            if retry {
                active.retry(backoff);
            } else {
                active.worker = Worker::Idle;
            }

            return;
        }
    }

    fn check(self) -> Result<()> {
        GATE.lock().current(self).context("portfolio session ended")?;
        Ok(())
    }

    fn refresh(self) -> Result<Snapshot> {
        self.check()?;
        let wallets = Database::global().wallets.get_all(self.target.network, self.target.mode)?;
        let mut rows = Vec::with_capacity(wallets.len());
        let mut retry = false;

        for metadata in wallets {
            self.check()?;
            ensure!(metadata.target() == self.target, "mismatched wallet scope");
            let data = match self.read_wallet(&metadata) {
                Ok(data) => Some(data),
                Err(ReadFailure::Unavailable) => None,
                Err(ReadFailure::Busy) => {
                    retry = true;
                    None
                }
            };

            rows.push((metadata, data));
        }

        self.check()?;
        let view = PortfolioView::build(&rows, cove_util::time::unix_timestamp_secs_or_zero());
        Ok(Snapshot { view, retry })
    }

    fn read_wallet(self, metadata: &WalletMetadata) -> Result<Projection, ReadFailure> {
        let coordinator = WalletLifecycleCoordinator::global();
        match coordinator.begin_store_write(metadata.id.clone())? {
            WalletStoreWriter::Actor(actor) => {
                let cancelled =
                    GATE.lock().current(self).ok_or(ReadFailure::Unavailable)?.cancelled.clone();
                let (reply, response) = flume::bounded(1);
                let inventory = metadata.clone();
                send!(actor.portfolio_projection(self, inventory, reply));

                flume::Selector::new()
                    .recv(&response, |data| {
                        data.map_err(|_| ReadFailure::Busy)?.ok_or(ReadFailure::Unavailable)
                    })
                    .recv(&cancelled, |_| Err(ReadFailure::Unavailable))
                    .wait_timeout(Duration::from_secs(3))
                    .map_err(|_| ReadFailure::Busy)?
            }

            WalletStoreWriter::Closed(_permit) => {
                let operation = coordinator.begin_persistence_operation(metadata.id.clone())?;
                self.read_closed(metadata, &operation).map_err(|_| ReadFailure::Unavailable)
            }
        }
    }

    fn read_closed(
        self,
        metadata: &WalletMetadata,
        operation: &WalletPersistenceOperation,
    ) -> Result<Projection> {
        self.check()?;
        let db = Database::global();
        let wallets = &db.wallets;
        let key = PortfolioKey::new(self.target, &metadata.id);

        // deletion may have completed after inventory but before this wallet's permit
        ensure!(
            wallets.get(&metadata.id, self.target.network, self.target.mode)?.as_ref()
                == Some(metadata),
            "wallet changed during refresh"
        );

        // migration creates an empty SQLite wallet before clearing the old scan timestamps
        ensure!(
            metadata.internal.store_type == StoreType::Sqlite
                && !file_store_data_path(&metadata.id).try_exists()?,
            "wallet migration incomplete"
        );

        self.check()?;
        let changes = BdkStore::portfolio_changeset(&metadata.id, operation)?;
        ensure!(changes.network == Some(self.target.network.into()), "wrong store network");
        let descriptor = changes.descriptor.as_ref().context("missing descriptor")?;
        ensure!(
            address_type_for_descriptor_type(descriptor.desc_type()) == Some(metadata.address_type),
            "address switch pending"
        );

        let revision = key.fingerprint(&changes)?;
        #[cfg(test)]
        super::test_support::after_read(&metadata.id);
        self.check()?;
        if let Some(data) = key.read(wallets, revision) {
            return Ok(data);
        }

        let wallet = Wallet::load()
            .check_network(self.target.network.into())
            .load_wallet_no_persist(changes)?
            .context("missing wallet")?;
        let data = Projection::extract(&wallet);

        self.check()?;
        let cache = || -> Result<()> {
            let write = wallets.redb().begin_write()?;
            key.write(&write, revision, &data)?;
            #[cfg(test)]
            super::test_support::check_commit(&metadata.id)?;

            // serialize the final commit with revocation, never with the rest of the scan
            let mut gate = GATE.lock();
            gate.current(self).context("portfolio session ended")?;
            write.commit()?;
            Ok(())
        };

        if cache().is_err() {
            tracing::warn!("Unable to cache portfolio snapshot");
        }

        self.check()?;
        Ok(data)
    }
}
