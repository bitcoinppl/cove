use std::{
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use cove_util::result_ext::ResultExt as _;
use parking_lot::Mutex;
use redb::{ReadableTable as _, TableDefinition, TableHandle as _};

use super::{Result, leftovers::FILLER_TABLE, open_after};
use crate::database::{
    Error,
    encrypted_backend::RecordedLen,
    global_config::TABLE,
    migration::{RawKey, RawValue},
};

pub(crate) const DECOY: &str = "222222";
pub(crate) const WIPE: &str = "333333";
/// A decoy PIN that was turned off again before the update
pub(crate) const TURNED_OFF: &str = "555555";

const OTHER_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("other_data");
const NEVER: usize = usize::MAX;

/// How often `database`, as redb sees it, holds each typed PIN
pub(crate) fn typed_pins(database: &[u8]) -> [usize; 3] {
    [DECOY, WIPE, TURNED_OFF].map(|pin| memchr::memmem::find_iter(database, pin).count())
}

/// Every setting and every other row of [`FaultyStorage::from_older_build`]
pub(crate) fn rows(db: &redb::Database) -> Vec<(String, Vec<u8>)> {
    let read_txn = db.begin_read().unwrap();
    let settings = read_txn.open_table(TABLE).unwrap();
    let settings = settings.iter().unwrap().map(|row| {
        let (key, value) = row.unwrap();
        (key.value().to_string(), value.value().into_bytes())
    });
    let other = read_txn.open_table(OTHER_TABLE).unwrap();
    let other = other.iter().unwrap().map(|row| {
        let (key, value) = row.unwrap();
        (key.value().to_string(), value.value().to_vec())
    });

    settings.chain(other).collect()
}

pub(crate) fn table_names(db: &redb::Database) -> Vec<String> {
    let read_txn = db.begin_read().unwrap();

    read_txn.list_tables().unwrap().map(|table| table.name().to_string()).collect()
}

/// Saves settings and other data the way an older build does over `uses` uses, with one trick PIN
/// turned off along the way and both set at the end
pub(crate) fn use_older_build(db: &redb::Database, uses: usize) {
    let set = |key: &str, value: Option<&str>| {
        let write_txn = db.begin_write().unwrap();
        {
            let mut table = write_txn.open_table(TABLE).unwrap();
            match value {
                Some(value) => drop(table.insert(key, value.to_string()).unwrap()),
                None => drop(table.remove(key).unwrap()),
            }
        }
        write_txn.commit().unwrap();
    };
    let save_other_data = |rows: usize| {
        for row in 0..rows {
            let write_txn = db.begin_write().unwrap();
            let value = vec![b'x'; 40 * (row + 1)];
            write_txn
                .open_table(OTHER_TABLE)
                .unwrap()
                .insert(format!("row {}", row % 7).as_str(), value.as_slice())
                .unwrap();
            write_txn.commit().unwrap();
        }
    };

    set("auth_type", Some("Pin"));
    save_other_data(uses + 1);
    set("decoy_pin", Some(TURNED_OFF));
    save_other_data(uses / 2);
    set("decoy_pin", None);
    set("decoy_pin", Some(DECOY));
    set("wipe_data_pin", Some(WIPE));
    save_other_data(uses / 3);
}

const EARLY_FLAGS: TableDefinition<&str, bool> = TableDefinition::new("global_bool_config");
const EARLY_WALLETS: TableDefinition<&str, &str> = TableDefinition::new("wallets");
const EARLY_PRICES: TableDefinition<u32, &[u8]> = TableDefinition::new("historical_prices.bin");

/// An unencrypted main database that an early development build made and 1.2.5 used, with tables
/// the encryption update can't move
pub(crate) fn early_file(path: &Path, uses: usize) {
    let db = redb::Database::create(path).unwrap();
    let write_txn = db.begin_write().unwrap();
    write_txn.open_table(EARLY_FLAGS).unwrap().insert("an early flag", true).unwrap();
    write_txn.open_table(EARLY_WALLETS).unwrap().insert("wallet", "an early row").unwrap();
    {
        let mut prices = write_txn.open_table(EARLY_PRICES).unwrap();
        for block in 0..300 {
            // no digits, which a search for a typed PIN would find
            let price = vec![block as u8 | 0x80; 1 + block as usize % 90];
            prices.insert(block, price.as_slice()).unwrap();
        }
    }
    write_txn.commit().unwrap();

    use_older_build(&db, uses);
}

/// A table's name and its rows
pub(crate) type EarlyTable = (String, Vec<(Vec<u8>, Vec<u8>)>);

pub(crate) fn early_file_rows(path: &Path) -> Vec<EarlyTable> {
    early_rows(&redb::Database::open(path).unwrap())
}

/// Every table of [`early_file`] with all its rows, without the values of the trick PINs or the
/// filler of a run that stopped halfway
pub(crate) fn early_rows(db: &redb::Database) -> Vec<EarlyTable> {
    fn rows<K: redb::Key + 'static, V: redb::Value + 'static>(
        read_txn: &redb::ReadTransaction,
        table: TableDefinition<K, V>,
    ) -> Vec<(Vec<u8>, Vec<u8>)> {
        let raw = TableDefinition::<RawKey<K>, RawValue<V>>::new(table.name());
        let table = read_txn.open_table(raw).unwrap();

        table
            .iter()
            .unwrap()
            .map(|row| {
                let (key, value) = row.unwrap();
                let is_trick_pin =
                    [b"decoy_pin".as_slice(), b"wipe_data_pin"].contains(&key.value());
                let value = if is_trick_pin { Vec::new() } else { value.value().to_vec() };

                (key.value().to_vec(), value)
            })
            .collect()
    }

    let read_txn = db.begin_read().unwrap();
    table_names(db)
        .into_iter()
        .filter(|name| name != FILLER_TABLE.name())
        .map(|name| {
            let rows = match name.as_str() {
                "global_bool_config" => rows(&read_txn, EARLY_FLAGS),
                "wallets" => rows(&read_txn, EARLY_WALLETS),
                "historical_prices.bin" => rows(&read_txn, EARLY_PRICES),
                "global_config" => rows(&read_txn, TABLE),
                "other_data" => rows(&read_txn, OTHER_TABLE),
                unexpected => panic!("the file has a new table {unexpected}"),
            };

            (name, rows)
        })
        .collect()
}

/// Storage that outlives the database opened on it and fails every operation once
/// `operations_left` runs out, as a dying disk or a killed process leaves it
#[derive(Debug, Clone)]
pub(crate) struct FaultyStorage {
    bytes: Arc<Mutex<Vec<u8>>>,
    recorded_len: RecordedLen,
    operations_left: Arc<AtomicUsize>,
    /// The storage can't get any longer, as on a disk without more room
    full: Arc<AtomicBool>,
}

impl FaultyStorage {
    /// Storage an older build used, see [`use_older_build`]
    pub(crate) fn from_older_build(uses: usize) -> Self {
        let storage = Self::holding(Vec::new());
        use_older_build(&storage.open().unwrap().0, uses);

        storage
    }

    pub(crate) fn holding(bytes: Vec<u8>) -> Self {
        Self {
            bytes: Arc::new(Mutex::new(bytes)),
            recorded_len: RecordedLen::default(),
            operations_left: Arc::new(NEVER.into()),
            full: Arc::default(),
        }
    }

    pub(crate) fn open(&self) -> Result<(redb::Database, RecordedLen)> {
        self.operations_left.store(NEVER, Ordering::Relaxed);
        self.recorded_len.set(self.bytes.lock().len() as u64);

        let db = redb::Database::builder()
            .create_with_file_format_v3(true)
            .create_with_backend(self.clone())
            .map_err_str(Error::DatabaseAccess)?;

        Ok((db, self.recorded_len.clone()))
    }

    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.bytes.lock().clone()
    }

    pub(crate) fn len(&self) -> usize {
        self.bytes.lock().len()
    }

    /// How often the storage holds each typed PIN, in use or not
    pub(crate) fn typed_pins(&self) -> [usize; 3] {
        typed_pins(&self.bytes.lock())
    }

    pub(crate) fn allow_growth(&self, allow: bool) {
        self.full.store(!allow, Ordering::Relaxed);
    }

    /// Fails every operation after the next `operations`, until the storage is opened again
    pub(crate) fn fail_after(&self, operations: usize) {
        self.operations_left.store(operations, Ordering::Relaxed);
    }

    /// Runs `prepare` on a copy of the storage once for each of its operations, which fails with
    /// all later ones, and returns what `check` makes of the database each launch ends up with
    pub(crate) fn fail_each_operation<T: Send>(
        &self,
        prepare: impl Fn(&redb::Database, &RecordedLen) -> Result<()> + Sync,
        check: impl Fn(&Self, redb::Database) -> T + Sync,
    ) -> Vec<T> {
        let next = AtomicUsize::new(0);
        let outcomes = Mutex::new(Vec::new());

        // each launch has its own storage, so a few run side by side
        let run = || loop {
            let operations = next.fetch_add(1, Ordering::Relaxed);
            let storage = Self::holding(self.bytes());
            let mut failed = false;
            let db = open_after(
                || storage.open(),
                |db, recorded_len| {
                    storage.fail_after(operations);
                    let result = prepare(db, recorded_len);
                    failed = result.is_err();

                    result
                },
            )
            .expect("the database opens");

            if !failed {
                return;
            }

            let outcome = check(&storage, db);
            outcomes.lock().push(outcome);
        };

        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(run);
            }
        });

        outcomes.into_inner()
    }

    fn operate(&self) -> io::Result<()> {
        let spend = |left: usize| match left {
            NEVER => Some(NEVER),
            left => left.checked_sub(1),
        };

        self.operations_left
            .try_update(Ordering::Relaxed, Ordering::Relaxed, spend)
            .map(drop)
            .map_err(|_| io::Error::other("injected"))
    }
}

impl redb::StorageBackend for FaultyStorage {
    fn len(&self) -> io::Result<u64> {
        self.operate()?;
        Ok(self.bytes.lock().len() as u64)
    }

    fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        self.operate()?;
        let start = offset as usize;
        Ok(self.bytes.lock()[start..start + len].to_vec())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.operate()?;
        let mut bytes = self.bytes.lock();
        if self.full.load(Ordering::Relaxed) && len as usize > bytes.len() {
            return Err(io::ErrorKind::StorageFull.into());
        }

        bytes.resize(len as usize, 0);
        self.recorded_len.set(len);
        Ok(())
    }

    fn sync_data(&self, _eventual: bool) -> io::Result<()> {
        self.operate()
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.operate()?;
        let start = offset as usize;
        self.bytes.lock()[start..start + data.len()].copy_from_slice(data);
        Ok(())
    }
}
