//! Disposable portfolio rows in the encrypted app database

use bitcoin::hashes::{Hash as _, sha256};
use cove_types::WalletId;
use minicbor::encode::write::Writer;
use minicbor_serde::Serializer;
use redb::{TableDefinition, WriteTransaction};
use serde::Serialize as _;

use super::{Error, global_config::SelectedWalletTarget, wallet::WalletsTable};
use crate::manager::portfolio_manager::Projection;

const SCHEMA: u8 = 1;
type Key<'a> = (&'a str, &'a str, &'a str);
const TABLE: TableDefinition<Key<'static>, &'static [u8]> = TableDefinition::new("portfolio.cbor");

/// A durable BDK snapshot identified independently of the SQLite file and WAL layout
pub(crate) struct PortfolioKey<'a> {
    network: String,
    mode: String,
    id: &'a WalletId,
}

impl<'a> PortfolioKey<'a> {
    pub(crate) fn new(target: SelectedWalletTarget, id: &'a WalletId) -> Self {
        Self { network: target.network.to_string(), mode: target.mode.to_string(), id }
    }

    fn key(&self) -> Key<'_> {
        (&self.network, &self.mode, self.id.as_str())
    }

    /// Include descriptor and index changes even when the tip and transaction count are unchanged
    pub(crate) fn fingerprint(
        &self,
        changes: &bdk_wallet::ChangeSet,
    ) -> eyre::Result<sha256::Hash> {
        let mut engine = sha256::Hash::engine();
        (SCHEMA, self.key(), changes).serialize(&mut Serializer::new(Writer::new(&mut engine)))?;
        Ok(sha256::Hash::from_engine(engine))
    }

    pub(crate) fn read(
        &self,
        wallets: &WalletsTable,
        revision: sha256::Hash,
    ) -> Option<Projection> {
        let read = wallets.redb().begin_read().ok()?;
        let table = read.open_table(TABLE).ok()?;
        let row = table.get(self.key()).ok()??;
        let (checksum, bytes) = row.value().split_at_checked(32)?;
        if sha256::Hash::hash(bytes).as_byte_array() != checksum {
            return None;
        }

        let (version, stored, projection): (u8, [u8; 32], Projection) =
            minicbor_serde::from_slice(bytes).ok()?;
        (version == SCHEMA && stored == revision.to_byte_array()).then_some(projection)
    }

    pub(crate) fn write(
        &self,
        write: &WriteTransaction,
        revision: sha256::Hash,
        data: &Projection,
    ) -> eyre::Result<()> {
        let mut bytes = vec![0; 32];
        (SCHEMA, revision.to_byte_array(), data).serialize(&mut Serializer::new(&mut bytes))?;
        let checksum = sha256::Hash::hash(&bytes[32..]);
        bytes[..32].copy_from_slice(checksum.as_byte_array());

        write.open_table(TABLE)?.insert(self.key(), bytes.as_slice())?;
        Ok(())
    }

    pub(crate) fn remove(&self, write: &WriteTransaction) -> Result<(), Error> {
        write.open_table(TABLE)?.remove(self.key())?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::{database::Database, wallet::metadata::WalletMetadata};

    pub(crate) fn bytes(wallet: &WalletMetadata) -> Option<Vec<u8>> {
        let key = PortfolioKey::new(wallet.target(), &wallet.id);
        let read = Database::global().wallets.redb().begin_read().unwrap();
        let table = read.open_table(TABLE).ok()?;
        table.get(key.key()).unwrap().map(|row| row.value().to_vec())
    }

    pub(crate) fn replace(wallet: &WalletMetadata, bytes: &[u8]) {
        let key = PortfolioKey::new(wallet.target(), &wallet.id);
        let write = Database::global().wallets.redb().begin_write().unwrap();
        write.open_table(TABLE).unwrap().insert(key.key(), bytes).unwrap();
        write.commit().unwrap();
    }
}
