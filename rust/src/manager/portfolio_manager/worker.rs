use std::time::Duration;

use act_zero::send;
use bdk_wallet::Wallet;
use eyre::{ContextCompat as _, Result, ensure};

use super::{GATE, PortfolioSession, PortfolioView, Presentation, Projection, ReadPermit, Worker};
use crate::{
    bdk_store::BdkStore,
    database::{Database, portfolio::PortfolioKey},
    wallet::{addressing::address_type_for_descriptor_type, metadata::WalletMetadata},
    wallet_lifecycle::{WalletLifecycleCoordinator, WalletStoreWriter},
};

impl PortfolioSession {
    pub(crate) fn run(self) {
        let Some(_tick) = ReadPermit::acquire(self) else { return };

        loop {
            let result = self.refresh();
            let mut gate = GATE.lock();
            let Some(active) = gate.current(self) else { return };

            // a wallet changed while we read it, so discard this mixed revision
            if matches!(active.worker, Worker::RefreshPending) {
                active.worker = Worker::Running;
                continue;
            }

            active.worker = Worker::Idle;
            match result {
                Ok(view) => active.publish(Presentation::Ready { view, delta: None }),
                Err(_) => active.publish(Presentation::Unavailable),
            }

            return;
        }
    }

    fn check(self) -> Result<()> {
        GATE.lock().current(self).context("portfolio session ended")?;
        Ok(())
    }

    fn refresh(self) -> Result<PortfolioView> {
        self.check()?;
        let wallets = Database::global().wallets.get_all(self.target.network, self.target.mode)?;
        let mut rows = Vec::with_capacity(wallets.len());

        for metadata in wallets {
            self.check()?;
            ensure!(metadata.target() == self.target, "mismatched wallet scope");
            let data = self.read_wallet(&metadata).ok();
            rows.push((metadata, data));
        }

        self.check()?;
        Ok(PortfolioView::build(&rows, cove_util::time::unix_timestamp_secs_or_zero()))
    }

    fn read_wallet(self, metadata: &WalletMetadata) -> Result<Projection> {
        let coordinator = WalletLifecycleCoordinator::global();
        match coordinator.begin_store_write(metadata.id.clone())? {
            WalletStoreWriter::Actor(actor) => {
                let cancelled =
                    GATE.lock().current(self).context("portfolio session ended")?.cancelled.clone();
                let (reply, response) = flume::bounded(1);
                send!(actor.portfolio_projection(self, reply));

                flume::Selector::new()
                    .recv(&response, |data| data.ok().flatten())
                    .recv(&cancelled, |_| None)
                    .wait_timeout(Duration::from_secs(3))?
                    .context("wallet actor unavailable")
            }

            WalletStoreWriter::Closed(_permit) => self.read_closed(metadata),
        }
    }

    fn read_closed(self, metadata: &WalletMetadata) -> Result<Projection> {
        let operation = WalletLifecycleCoordinator::global()
            .begin_persistence_operation(metadata.id.clone())?;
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

        self.check()?;
        let changes = BdkStore::portfolio_changeset(&metadata.id, &operation)?;
        ensure!(changes.network == Some(self.target.network.into()), "wrong store network");
        let descriptor = changes.descriptor.as_ref().context("missing descriptor")?;
        ensure!(
            address_type_for_descriptor_type(descriptor.desc_type()) == Some(metadata.address_type),
            "address switch pending"
        );

        let revision = key.fingerprint(&changes)?;
        self.check()?;
        if let Some(data) = key.read(wallets, revision) {
            return Ok(data);
        }

        let wallet = Wallet::load()
            .check_network(self.target.network.into())
            .load_wallet_no_persist(changes)?
            .context("missing wallet")?;
        let data = Projection::extract(&wallet);
        #[cfg(test)]
        super::test_support::before_commit(&metadata.id);

        self.check()?;
        let write = wallets.redb().begin_write()?;
        key.write(&write, revision, &data)?;

        // serialize the final commit with revocation, never with the rest of the scan
        {
            let mut gate = GATE.lock();
            gate.current(self).context("portfolio session ended")?;
            write.commit()?;
        }

        Ok(data)
    }
}
