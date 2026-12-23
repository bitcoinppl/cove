//! The saved decoy and wipe data PINs
//!
//! Builds before trick PINs were hashed saved them as typed, under the same keys. Opening the
//! database replaces those values, see [`hash_plain_pins`], then clears the copies that stay
//! behind in the app's files, see [`leftovers`] and [`kept_files`]

pub(crate) mod kept_files;
pub(crate) mod leftovers;
mod room;
#[cfg(test)]
pub(crate) mod test_support;

use std::path::Path;

use cove_util::result_ext::ResultExt as _;
use redb::TableError;
use tracing::error;

use super::{
    Error,
    encrypted_backend::RecordedLen,
    global_config::{GlobalConfigKey, GlobalConfigTableError, TABLE},
};
use crate::auth::trick_pin::{SavedPin, TrickPin};
#[cfg(test)]
use crate::manager::cloud_backup_manager::harness::checkpoint;

type Result<T, E = Error> = std::result::Result<T, E>;

/// Open the main database with every trick PIN hashed and no typed copy left in the app's files
///
/// A failure here never keeps the database shut. The PINs keep working in the form they have, and
/// the next launch tries again
pub(crate) fn open_with_hashed_pins(
    root_dir: &Path,
    open: impl Fn() -> Result<(redb::Database, RecordedLen)>,
) -> Result<redb::Database> {
    let reserve = |len| room::reserve(root_dir, len);

    open_after(open, |db, recorded_len| {
        hash_plain_pins(db)?;
        leftovers::clear_main_database(db, recorded_len, reserve)?;
        kept_files::clear(db, root_dir, reserve)
    })
}

/// Open a database and run `prepare` on it, whose failure is logged and leaves the database usable
fn open_after(
    open: impl Fn() -> Result<(redb::Database, RecordedLen)>,
    prepare: impl FnOnce(&redb::Database, &RecordedLen) -> Result<()>,
) -> Result<redb::Database> {
    let (db, recorded_len) = open()?;
    let Err(error) = prepare(&db, &recorded_len) else { return Ok(db) };
    error!("unable to clear the typed PINs, trying again on the next launch: {error}");

    // redb refuses every read and write after one fails, the app PIN's included, until it is
    // opened again
    drop(db);
    open().map(|(db, _)| db)
}

/// Replace each trick PIN an older build saved in the main database as typed with its verifier
pub(crate) fn hash_plain_pins(db: &redb::Database) -> Result<()> {
    replace_plain_pins(db, leftovers::forget_main_database)
}

/// Replace each trick PIN saved as typed with its verifier, together with what `also` writes
///
/// It all commits together, so a stop at any point leaves every value either as it was or
/// replaced. A database with nothing to replace is only read
fn replace_plain_pins(
    db: &redb::Database,
    also: impl FnOnce(&redb::WriteTransaction) -> Result<()>,
) -> Result<()> {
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

    also(&write_txn)?;
    write_txn.commit().map_err_str(Error::DatabaseAccess)?;

    #[cfg(test)]
    checkpoint("PINs saved");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        auth::test_support::with_failing_hashes,
        database::trick_pins::test_support::{DECOY, FaultyStorage, WIPE},
    };

    fn open_hashed(storage: &FaultyStorage) -> Result<redb::Database> {
        open_after(|| storage.open(), |db, _| hash_plain_pins(db))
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

    /// Storage dies at each kind of operation in turn. The same launch must still get a working
    /// database with both PINs in it, and the next one must finish
    #[test]
    fn a_storage_failure_at_any_point_keeps_both_pins_until_a_launch_finishes() {
        let older = FaultyStorage::from_older_build(0);

        let outcomes = older.fail_each_operation(
            |db, _| hash_plain_pins(db),
            |storage, db| {
                let hashed = both_hashed(&db);
                drop(db);
                assert!(both_hashed(&open_hashed(storage).unwrap()));

                hashed
            },
        );

        assert!(outcomes.len() > 5, "only {} operations could fail", outcomes.len());
        assert!(outcomes.contains(&true), "no failure came after the PINs were on disk");
    }

    #[test]
    fn a_hashing_failure_keeps_both_pins_as_they_were() {
        let storage = FaultyStorage::from_older_build(0);

        let db = with_failing_hashes(|| open_hashed(&storage)).unwrap();
        assert!(!both_hashed(&db));
        drop(db);

        assert!(both_hashed(&open_hashed(&storage).unwrap()));
    }

    /// Later launches find nothing to replace or clear, so they write nothing
    #[test]
    fn a_finished_launch_leaves_nothing_for_the_next() {
        let storage = FaultyStorage::from_older_build(0);
        let root_dir = tempfile::tempdir().unwrap();
        drop(open_with_hashed_pins(root_dir.path(), || storage.open()).unwrap());
        assert_eq!(storage.typed_pins(), [0; 3]);

        let (db, recorded_len) = storage.open().unwrap();
        let before = (test_support::rows(&db), storage.bytes());
        hash_plain_pins(&db).unwrap();
        leftovers::clear_main_database(&db, &recorded_len, |_| Ok(())).unwrap();

        assert!((test_support::rows(&db), storage.bytes()) == before);
    }
}
