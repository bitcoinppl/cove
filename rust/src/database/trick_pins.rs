//! The saved decoy and wipe data PINs
//!
//! Builds before trick PINs were hashed saved them as typed, under the same keys. Opening the
//! database replaces those values, see [`hash_plain_pins`]

use cove_util::result_ext::ResultExt as _;
use redb::TableError;
use tracing::error;

use super::{
    Error,
    global_config::{GlobalConfigKey, GlobalConfigTableError, TABLE},
};
use crate::auth::trick_pin::{SavedPin, TrickPin};
#[cfg(test)]
use crate::manager::cloud_backup_manager::harness::checkpoint;

type Result<T, E = Error> = std::result::Result<T, E>;

/// Open the main database with every trick PIN hashed
///
/// A failure here never keeps the database shut. The PINs stay as they were and keep working, and
/// the next launch tries again
pub(crate) fn open_with_hashed_pins(
    open: impl Fn() -> Result<redb::Database>,
) -> Result<redb::Database> {
    let db = open()?;
    let Err(error) = hash_plain_pins(&db) else { return Ok(db) };
    error!("unable to hash the saved PINs, trying again on the next launch: {error}");

    // redb refuses every read and write after one fails, the app PIN's included, until it is
    // opened again
    drop(db);
    open()
}

/// Replace each trick PIN an older build saved as typed with its verifier
///
/// Both replacements commit together, so a stop at any point leaves every value either as it was
/// or replaced. A database with nothing to replace is only read
pub(crate) fn hash_plain_pins(db: &redb::Database) -> Result<()> {
    let plain = {
        let read_txn = db.begin_read().map_err_str(Error::DatabaseAccess)?;
        let table = match read_txn.open_table(TABLE) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(()),
            Err(error) => return Err(Error::TableAccess(error.to_string())),
        };

        let mut plain = Vec::new();
        for pin in TrickPin::ALL {
            let key: &str = GlobalConfigKey::from(pin).into();
            let value = table.get(key).map_err_str(GlobalConfigTableError::Read)?;

            match value.and_then(|value| SavedPin::parse(&value.value())) {
                Some(SavedPin::Plain(typed)) => plain.push((key, typed)),
                Some(SavedPin::Damaged) => error!("the saved {pin} PIN is damaged"),
                Some(SavedPin::Hashed(_)) | None => {}
            }
        }

        plain
    };

    if plain.is_empty() {
        return Ok(());
    }

    #[cfg(test)]
    checkpoint("PINs read");

    let mut hashed = Vec::new();
    for (key, typed) in plain {
        hashed.push((key, typed.hash().map_err_str(GlobalConfigTableError::Save)?));
    }

    #[cfg(test)]
    checkpoint("PINs hashed");

    let write_txn = db.begin_write().map_err_str(Error::DatabaseAccess)?;

    {
        let mut table = write_txn.open_table(TABLE).map_err_str(Error::TableAccess)?;
        for (key, hash) in hashed {
            table
                .insert(key, hash.as_str().to_string())
                .map_err_str(GlobalConfigTableError::Save)?;

            #[cfg(test)]
            checkpoint(key);
        }
    }

    write_txn.commit().map_err_str(Error::DatabaseAccess)?;

    #[cfg(test)]
    checkpoint("PINs saved");

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use parking_lot::Mutex;

    use super::*;
    use crate::auth::test_support::with_failing_hashes;

    const DECOY: &str = "222222";
    const WIPE: &str = "333333";
    const NEVER: usize = usize::MAX;

    /// Storage that outlives the database opened on it and fails every operation once
    /// `operations_left` runs out, as a dying disk or a killed process leaves it
    #[derive(Debug, Clone)]
    struct FaultyStorage {
        bytes: Arc<Mutex<Vec<u8>>>,
        operations_left: Arc<AtomicUsize>,
    }

    impl FaultyStorage {
        /// Storage with both PINs and another setting saved by an older build
        fn from_older_build() -> Self {
            let storage =
                Self { bytes: Arc::default(), operations_left: AtomicUsize::new(NEVER).into() };
            let db = storage.open().unwrap();
            let write_txn = db.begin_write().unwrap();
            {
                let mut table = write_txn.open_table(TABLE).unwrap();
                for (key, value) in
                    [("decoy_pin", DECOY), ("wipe_data_pin", WIPE), ("auth_type", "Pin")]
                {
                    table.insert(key, value.to_string()).unwrap();
                }
            }
            write_txn.commit().unwrap();

            storage
        }

        fn copy(&self) -> Self {
            Self {
                bytes: Arc::new(Mutex::new(self.bytes.lock().clone())),
                operations_left: AtomicUsize::new(NEVER).into(),
            }
        }

        fn open(&self) -> Result<redb::Database> {
            self.operations_left.store(NEVER, Ordering::Relaxed);

            redb::Database::builder()
                .create_with_file_format_v3(true)
                .create_with_backend(self.clone())
                .map_err_str(Error::DatabaseAccess)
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
            self.bytes.lock().resize(len as usize, 0);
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

    /// Asserts each PIN is itself and works, and returns whether both are hashed
    fn both_hashed(db: &redb::Database) -> bool {
        let read_txn = db.begin_read().unwrap();
        let table = read_txn.open_table(TABLE).unwrap();
        assert_eq!(table.get("auth_type").unwrap().unwrap().value(), "Pin");

        let [decoy, wipe] = [("decoy_pin", DECOY, WIPE), ("wipe_data_pin", WIPE, DECOY)].map(
            |(key, pin, other)| {
                let value = table.get(key).unwrap().expect("the PIN is still set").value();
                let saved = SavedPin::parse(&value).expect("the PIN is still set");
                assert_eq!(saved.matches(pin), Ok(true), "{key} stopped working");
                assert_eq!(saved.matches(other), Ok(false), "{key} became the other PIN");

                matches!(saved, SavedPin::Hashed(_))
            },
        );

        assert_eq!(decoy, wipe, "both PINs are replaced together");
        decoy
    }

    /// Storage dies at each operation in turn. The same launch must still get a working database
    /// with both PINs in it, and the next one must finish
    #[test]
    fn a_storage_failure_at_any_point_keeps_both_pins_until_a_launch_finishes() {
        let older = FaultyStorage::from_older_build();
        let mut replaced_despite_failure = 0;

        for operations in 0.. {
            let storage = older.copy();
            let opened = AtomicUsize::new(0);
            let db = open_with_hashed_pins(|| {
                let db = storage.open()?;
                if opened.fetch_add(1, Ordering::Relaxed) == 0 {
                    storage.operations_left.store(operations, Ordering::Relaxed);
                }

                Ok(db)
            })
            .expect("the database opens");

            let hashed = both_hashed(&db);
            if opened.into_inner() == 1 {
                assert!(hashed, "a launch without a failure replaces both PINs");
                assert!(operations > 5, "only {operations} operations could fail");
                break;
            }

            replaced_despite_failure += usize::from(hashed);
            drop(db);
            assert!(both_hashed(&open_with_hashed_pins(|| storage.open()).unwrap()));
        }

        assert!(replaced_despite_failure > 0, "no failure came after the PINs were on disk");
    }

    #[test]
    fn a_hashing_failure_keeps_both_pins_as_they_were() {
        let storage = FaultyStorage::from_older_build();

        let db = with_failing_hashes(|| open_with_hashed_pins(|| storage.open())).unwrap();
        assert!(!both_hashed(&db));
        drop(db);

        assert!(both_hashed(&open_with_hashed_pins(|| storage.open()).unwrap()));
    }

    /// Later launches find nothing to replace, so they write nothing
    #[test]
    fn a_finished_replacement_is_left_alone() {
        let storage = FaultyStorage::from_older_build();
        drop(open_with_hashed_pins(|| storage.open()).unwrap());

        let values = |db: &redb::Database| {
            let table = db.begin_read().unwrap().open_table(TABLE).unwrap();
            ["decoy_pin", "wipe_data_pin"].map(|key| table.get(key).unwrap().unwrap().value())
        };
        let db = storage.open().unwrap();
        let before = (values(&db), storage.bytes.lock().clone());
        hash_plain_pins(&db).unwrap();

        assert!((values(&db), storage.bytes.lock().clone()) == before);
    }
}
