use std::{
    collections::HashSet,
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
const PAGE_SIZE: usize = 4096;

/// How often `database`, as redb sees it, holds each typed PIN
pub(crate) fn typed_pins(database: &[u8]) -> [usize; 3] {
    // most pages are empty, and a PIN can't reach into one
    let is_empty = |page: &[u8]| *page == [0; PAGE_SIZE][..page.len()];
    let pages: Vec<_> = database.chunks(PAGE_SIZE).collect();
    let runs = pages.split(|page| is_empty(page)).filter(|run| !run.is_empty()).map(<[_]>::concat);

    let mut found = [0; 3];
    for run in runs {
        for (found, pin) in found.iter_mut().zip([DECOY, WIPE, TURNED_OFF]) {
            *found += memchr::memmem::find_iter(&run, pin).count();
        }
    }

    found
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
    let save_rows = |rows: usize| {
        for row in 0..rows {
            save_other_data(db, [(format!("row {}", row % 7), vec![b'x'; 40 * (row + 1)])]);
        }
    };

    set("auth_type", Some("Pin"));
    save_rows(uses + 1);
    set("decoy_pin", Some(TURNED_OFF));
    save_rows(uses / 2);
    set("decoy_pin", None);
    set("decoy_pin", Some(DECOY));
    set("wipe_data_pin", Some(WIPE));
    save_rows(uses / 3);
}

/// Saves `rows` in one commit
pub(crate) fn save_other_data(
    db: &redb::Database,
    rows: impl IntoIterator<Item = (String, Vec<u8>)>,
) {
    let write_txn = db.begin_write().unwrap();
    {
        let mut table = write_txn.open_table(OTHER_TABLE).unwrap();
        for (key, value) in rows {
            table.insert(key.as_str(), value.as_slice()).unwrap();
        }
    }
    write_txn.commit().unwrap();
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    Len,
    Read,
    SetLen,
    Sync,
    WritePage,
    /// Decides which commit counts
    WriteHeader,
}

/// Where storage dies, described by the operations it was asked for until then
///
/// It can't be a position in an earlier run, since redb writes the header and the pages of a commit
/// in a new random order every time
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailurePoint {
    /// This kind of operation, after `earlier` others of the same kind
    Nth { operation: Operation, earlier: usize },
    /// Whatever follows this many header writes, often with pages of the same commit still unwritten
    AfterHeaders(usize),
}

impl FailurePoint {
    /// Every point of a run that asked for `operations`, but not every page of a commit, only the
    /// first, the last and every tenth it writes
    fn all(operations: &[Operation]) -> Vec<Self> {
        use Operation::{Len, Read, SetLen, Sync, WriteHeader, WritePage};

        let count = |operations: &[Operation], kind| {
            operations.iter().filter(|operation| **operation == kind).count()
        };
        let mut points: Vec<_> = [Len, Read, SetLen, Sync, WriteHeader]
            .into_iter()
            .flat_map(|operation| {
                (0..count(operations, operation))
                    .map(move |earlier| Self::Nth { operation, earlier })
            })
            .collect();
        points.extend((1..=count(operations, WriteHeader)).map(Self::AfterHeaders));

        // redb syncs after the pages of each commit
        let mut earlier = 0;
        for commit in operations.split(|operation| *operation == Sync) {
            let pages = count(commit, WritePage);
            let tried = (0..pages).filter(|page| page % 10 == 0 || page + 1 == pages);
            points.extend(
                tried.map(|page| Self::Nth { operation: WritePage, earlier: earlier + page }),
            );
            earlier += pages;
        }

        points
    }

    /// Whether the last of `operations` is this point
    fn is_last_of(self, operations: &[Operation]) -> bool {
        let Some((last, before)) = operations.split_last() else { return false };
        let count = |kind| before.iter().filter(|operation| **operation == kind).count();

        match self {
            Self::Nth { operation, earlier } => *last == operation && count(operation) == earlier,
            Self::AfterHeaders(headers) => {
                before.last() == Some(&Operation::WriteHeader)
                    && count(Operation::WriteHeader) == headers
            }
        }
    }
}

/// When a [`FaultyStorage`] stops working, which it does until it is opened again
#[derive(Debug, Default)]
enum Faults {
    #[default]
    Never,
    /// Never, and keeps what it was asked for
    Recording(Vec<Operation>),
    AfterOperations(usize),
    At {
        point: FailurePoint,
        operations: Vec<Operation>,
    },
    /// Stopped working at a [`FailurePoint`], the last of these operations
    Failed(Vec<Operation>),
}

/// Storage that outlives the database opened on it and can stop working at any operation, as a
/// dying disk or a killed process leaves it
#[derive(Debug, Clone)]
pub(crate) struct FaultyStorage {
    bytes: Arc<Mutex<Vec<u8>>>,
    recorded_len: RecordedLen,
    faults: Arc<Mutex<Faults>>,
    /// The storage can't get any longer, as on a disk without more room
    full: Arc<AtomicBool>,
}

impl FaultyStorage {
    /// Storage an older build used until it was killed, see [`use_older_build`]
    pub(crate) fn from_older_build(uses: usize) -> Self {
        let storage = Self::holding(Vec::new());
        let (db, _) = storage.open().unwrap();
        use_older_build(&db, uses);
        storage.kill(db);

        storage
    }

    pub(crate) fn holding(bytes: Vec<u8>) -> Self {
        Self {
            bytes: Arc::new(Mutex::new(bytes)),
            recorded_len: RecordedLen::default(),
            faults: Arc::default(),
            full: Arc::default(),
        }
    }

    pub(crate) fn open(&self) -> Result<(redb::Database, RecordedLen)> {
        *self.faults.lock() = Faults::Never;
        self.recorded_len.set(self.bytes.lock().len() as u64);

        let db = redb::Database::builder()
            .create_with_file_format_v3(true)
            .create_with_backend(self.clone())
            .map_err_str(Error::DatabaseAccess)?;

        Ok((db, self.recorded_len.clone()))
    }

    /// Leaves the storage as it is right now, the way a phone ends the app
    ///
    /// Closing `db` instead has redb write down its unused pages, which makes a small file about
    /// four times longer and takes most of a test's time in an unoptimized build
    pub(crate) fn kill(&self, db: redb::Database) {
        self.fail_after(0);

        // redb only gives up on closing after something failed
        let write_txn = db.begin_write().unwrap();
        assert!(write_txn.commit().is_err());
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
        *self.faults.lock() = Faults::AfterOperations(operations);
    }

    /// Runs `prepare` on a copy of the storage once for each of its [`FailurePoint`]s, where the
    /// storage stops working, and returns what `check` makes of the database each launch ends up with
    pub(crate) fn fail_each_operation<T: Send>(
        &self,
        prepare: impl Fn(&redb::Database, &RecordedLen) -> Result<()> + Sync,
        check: impl Fn(&Self, redb::Database) -> T + Sync,
    ) -> Vec<T> {
        let find_points = || {
            let storage = Self::holding(self.bytes());
            let (db, recorded_len) = storage.open().unwrap();
            *storage.faults.lock() = Faults::Recording(Vec::new());
            prepare(&db, &recorded_len).unwrap();

            let Faults::Recording(operations) = std::mem::take(&mut *storage.faults.lock()) else {
                panic!("the storage was opened again");
            };
            FailurePoint::all(&operations)
        };
        let points = find_points();

        // only the order within a commit may differ, or the last page of one could go untried
        assert_eq!(find_points(), points, "two runs did not ask for the same operations");

        let next = AtomicUsize::new(0);
        let outcomes = Mutex::new(Vec::new());

        // each launch has its own storage, so a few run side by side
        let run = || loop {
            let Some(&point) = points.get(next.fetch_add(1, Ordering::Relaxed)) else { return };
            let storage = Self::holding(self.bytes());
            let db = open_after(
                || storage.open(),
                |db, recorded_len| {
                    storage.fail_at(point);
                    let result = prepare(db, recorded_len);
                    storage.assert_failed_at(point);
                    assert!(result.is_err(), "failing at {point:?} went unnoticed");

                    result
                },
            )
            .expect("the database opens");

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

    fn fail_at(&self, point: FailurePoint) {
        *self.faults.lock() = Faults::At { point, operations: Vec::new() };
    }

    fn assert_failed_at(&self, point: FailurePoint) {
        match &*self.faults.lock() {
            Faults::Failed(operations) => {
                assert!(point.is_last_of(operations), "{operations:?} did not fail at {point:?}");
            }
            faults => panic!("{point:?} was never reached: {faults:?}"),
        }
    }

    fn operate(&self, operation: Operation) -> io::Result<()> {
        let mut faults = self.faults.lock();
        let fails = match &mut *faults {
            Faults::Never => false,
            Faults::Recording(operations) => {
                operations.push(operation);
                false
            }
            Faults::AfterOperations(0) | Faults::Failed(_) => true,
            Faults::AfterOperations(left) => {
                *left -= 1;
                false
            }
            Faults::At { point, operations } => {
                operations.push(operation);
                let reached = point.is_last_of(operations);
                if reached {
                    *faults = Faults::Failed(std::mem::take(operations));
                }

                reached
            }
        };

        if fails { Err(io::Error::other("injected")) } else { Ok(()) }
    }
}

impl redb::StorageBackend for FaultyStorage {
    fn len(&self) -> io::Result<u64> {
        self.operate(Operation::Len)?;
        Ok(self.bytes.lock().len() as u64)
    }

    fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        self.operate(Operation::Read)?;
        let start = offset as usize;
        Ok(self.bytes.lock()[start..start + len].to_vec())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.operate(Operation::SetLen)?;
        let mut bytes = self.bytes.lock();
        if self.full.load(Ordering::Relaxed) && len as usize > bytes.len() {
            return Err(io::ErrorKind::StorageFull.into());
        }

        bytes.resize(len as usize, 0);
        self.recorded_len.set(len);
        Ok(())
    }

    fn sync_data(&self, _eventual: bool) -> io::Result<()> {
        self.operate(Operation::Sync)
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.operate(if offset == 0 { Operation::WriteHeader } else { Operation::WritePage })?;
        let start = offset as usize;
        self.bytes.lock()[start..start + data.len()].copy_from_slice(data);
        Ok(())
    }
}

/// A main database on a disk with little room left
///
/// As on a phone, a longer file takes up room only once redb writes to the added blocks, so growing
/// it succeeds and a later write fails. The encrypted file does the same, block for block, and is
/// left out because encrypting takes most of the time in an unoptimized build
#[derive(Debug, Clone)]
pub(crate) struct SmallDisk {
    file: Arc<Mutex<Vec<u8>>>,
    /// The blocks of the file that take up room
    blocks: Arc<Mutex<HashSet<u64>>>,
    free_blocks: Arc<AtomicUsize>,
}

/// Room set aside on a [`SmallDisk`], given back when dropped
pub(crate) struct Held {
    disk: SmallDisk,
    blocks: usize,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.disk.free_blocks.fetch_add(self.blocks, Ordering::Relaxed);
    }
}

impl SmallDisk {
    const BLOCK: u64 = PAGE_SIZE as u64;

    pub(crate) fn holding(file: Vec<u8>, free_blocks: usize) -> Self {
        // a block that was never written takes up no room and reads as zeros
        let blocks = file
            .chunks(PAGE_SIZE)
            .zip(0..)
            .filter(|(block, _)| **block != [0; PAGE_SIZE][..block.len()])
            .map(|(_, index)| index)
            .collect();

        Self {
            file: Arc::new(Mutex::new(file)),
            blocks: Arc::new(Mutex::new(blocks)),
            free_blocks: Arc::new(free_blocks.into()),
        }
    }

    pub(crate) fn open(&self) -> Result<(redb::Database, RecordedLen)> {
        let recorded_len = RecordedLen::default();
        recorded_len.set(self.file.lock().len() as u64);

        let backend = SmallDiskFile { disk: self.clone(), recorded_len: recorded_len.clone() };
        let db = redb::Database::builder()
            .create_with_file_format_v3(true)
            .create_with_backend(backend)
            .map_err_str(Error::DatabaseAccess)?;

        Ok((db, recorded_len))
    }

    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.file.lock().clone()
    }

    pub(crate) fn hold(&self, len: u64) -> io::Result<Held> {
        let blocks = len.div_ceil(Self::BLOCK) as usize;
        self.free_blocks
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |free| free.checked_sub(blocks))
            .map_err(|_| io::Error::from(io::ErrorKind::StorageFull))?;

        Ok(Held { disk: self.clone(), blocks })
    }

    /// Something else on the phone uses or frees room
    pub(crate) fn set_free_blocks(&self, free_blocks: usize) {
        self.free_blocks.store(free_blocks, Ordering::Relaxed);
    }

    pub(crate) fn used_blocks(&self) -> usize {
        self.blocks.lock().len()
    }
}

#[derive(Debug)]
struct SmallDiskFile {
    disk: SmallDisk,
    recorded_len: RecordedLen,
}

impl redb::StorageBackend for SmallDiskFile {
    fn len(&self) -> io::Result<u64> {
        Ok(self.disk.file.lock().len() as u64)
    }

    fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let start = offset as usize;
        Ok(self.disk.file.lock()[start..start + len].to_vec())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.disk.file.lock().resize(len as usize, 0);
        self.recorded_len.set(len);

        let mut blocks = self.disk.blocks.lock();
        let before = blocks.len();
        blocks.retain(|block| block * SmallDisk::BLOCK < len);
        self.disk.free_blocks.fetch_add(before - blocks.len(), Ordering::Relaxed);
        Ok(())
    }

    fn sync_data(&self, _eventual: bool) -> io::Result<()> {
        Ok(())
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let mut written = 0;
        while written < data.len() {
            let start = offset + written as u64;
            let block = start / SmallDisk::BLOCK;
            let left_in_block = ((block + 1) * SmallDisk::BLOCK - start) as usize;
            let end = data.len().min(written + left_in_block);

            if self.disk.blocks.lock().insert(block)
                && let Err(error) = self.disk.hold(SmallDisk::BLOCK).map(std::mem::forget)
            {
                self.disk.blocks.lock().remove(&block);
                return Err(error);
            }

            self.disk.file.lock()[start as usize..][..end - written]
                .copy_from_slice(&data[written..end]);
            written = end;
        }

        Ok(())
    }
}
