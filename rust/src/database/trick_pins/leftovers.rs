//! Typed trick PINs that outlive their replacement in the unused space of a database
//!
//! redb writes every change to a page that is not in use and only then gives up the old one, which
//! keeps its bytes until it is needed again. Replacing or turning off a typed PIN can therefore
//! leave a copy. [`overwrite_unused_space`] writes over all of them

use std::io;

use cove_util::result_ext::ResultExt as _;
use redb::{TableDefinition, TableError, WriteTransaction};
use tracing::warn;

use super::{Result, room::Room};
use crate::database::{Error, encrypted_backend::RecordedLen, migration::ENCRYPTED_MAIN_DB};
#[cfg(test)]
use crate::manager::cloud_backup_manager::harness::checkpoint;

/// How far each file is, by its name, always kept in the main database
///
/// The value is the number of launches that started a file and were stopped, or [`CLEARED`]
pub(crate) const PROGRESS: TableDefinition<&str, u8> =
    TableDefinition::new("trick_pin_leftovers.progress");
const CLEARED: u8 = u8::MAX;

/// Holds the filler, only between the two commits that write it and give its pages back
///
/// While it is there, every page that was not in use when it was written has been overwritten
pub(crate) const FILLER_TABLE: TableDefinition<u64, &[u8]> =
    TableDefinition::new("trick_pin_leftovers.filler");
const PAGE_SIZE: usize = 4096;

/// More than half a page, so no two fit in one
const FILLER: [u8; 3000] = [0; 3000];

/// The commits after which redb can use every page that was given up before them
const COMMITS_UNTIL_REUSE: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Progress {
    /// Not cleared yet, and the number of launches in a row that stopped while they worked on it
    Unfinished {
        stopped: u8,
    },
    Cleared,
}

impl Progress {
    /// How far `file` is, or nothing if no launch ever started it
    pub(crate) fn read(main: &redb::Database, file: &str) -> Result<Option<Self>> {
        let read_txn = main.begin_read().map_err_str(Error::DatabaseAccess)?;
        let table = match read_txn.open_table(PROGRESS) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(error) => return Err(Error::TableAccess(error.to_string())),
        };
        let value = table.get(file).map_err_str(Error::DatabaseAccess)?;

        Ok(value.map(|value| match value.value() {
            CLEARED => Self::Cleared,
            stopped => Self::Unfinished { stopped },
        }))
    }

    pub(crate) fn save(self, main: &redb::Database, file: &str) -> Result<()> {
        commit(main, |write_txn| self.write(write_txn, file))
    }

    fn write(self, write_txn: &WriteTransaction, file: &str) -> Result<()> {
        let value = match self {
            Self::Unfinished { stopped } => stopped,
            Self::Cleared => CLEARED,
        };

        let mut table = write_txn.open_table(PROGRESS).map_err_str(Error::TableAccess)?;
        table.insert(file, value).map_err_str(Error::DatabaseAccess)?;

        Ok(())
    }
}

/// Clear the main database once, and again after it held another typed PIN
///
/// Waits for another launch without enough room, see [`Room`]. `reserve` sets room aside.
/// It runs with no typed PIN saved too, since one that was changed or turned off earlier can still
/// be there. A new database is only recorded as cleared
pub(crate) fn clear_main_database<R>(
    db: &redb::Database,
    recorded_len: &RecordedLen,
    reserve: impl Fn(u64) -> io::Result<R>,
) -> Result<()> {
    if Progress::read(db, ENCRYPTED_MAIN_DB)? == Some(Progress::Cleared) {
        return Ok(());
    }

    // a new install. A database that ever held a typed PIN keeps the table it was in, and replacing
    // one that is saved or copied here later has the database cleared again
    if holds_no_table(db)? {
        return Progress::Cleared.save(db, ENCRYPTED_MAIN_DB);
    }

    // holds the spare room until the end
    let room = match Room::find(recorded_len.get(), reserve) {
        Ok(room) => room,
        Err(error) => {
            warn!("clearing typed PINs on a later launch, there may be too little room: {error}");
            return Ok(());
        }
    };

    if matches!(room, Room::GiveBack) && !holds_filler(db)? {
        warn!("clearing typed PINs on a later launch, there is too little room");
        return Ok(());
    }

    overwrite_unused_space(
        db,
        || Ok(recorded_len.get()),
        |write_txn| Progress::Cleared.write(write_txn, ENCRYPTED_MAIN_DB),
    )
}

/// Whether nothing was ever saved in `db`
fn holds_no_table(db: &redb::Database) -> Result<bool> {
    let read_txn = db.begin_read().map_err_str(Error::DatabaseAccess)?;
    let mut tables = read_txn.list_tables().map_err_str(Error::DatabaseAccess)?;

    Ok(tables.next().is_none())
}

/// Have the main database cleared again, for the commit that replaces a typed PIN in it
pub(crate) fn forget_main_database(write_txn: &WriteTransaction) -> Result<()> {
    remove_filler(write_txn)?;
    Progress::Unfinished { stopped: 0 }.write(write_txn, ENCRYPTED_MAIN_DB)
}

/// Remove the filler of a run that stopped halfway, which must be part of any commit that replaces
/// a typed PIN, since the filler was written before that PIN's page was given up
pub(crate) fn remove_filler(write_txn: &WriteTransaction) -> Result<()> {
    write_txn.delete_table(FILLER_TABLE).map(drop).map_err_str(Error::TableAccess)
}

/// Whether a run stopped halfway, which leaves only its pages to give back
pub(crate) fn holds_filler(db: &redb::Database) -> Result<bool> {
    let read_txn = db.begin_read().map_err_str(Error::DatabaseAccess)?;

    match read_txn.open_table(FILLER_TABLE) {
        Ok(_) => Ok(true),
        Err(TableError::TableDoesNotExist(_)) => Ok(false),
        Err(error) => Err(Error::TableAccess(error.to_string())),
    }
}

/// Write over every page of `db` that is not in use
///
/// One commit takes every unused page and the next gives them back, together with what `record`
/// writes. Neither touches a page in use, so a stop or failure at any point leaves the data as it
/// was, and running this again finishes the job. `recorded_len` is the length redb gave the
/// database, which grows once no unused page is left
pub(crate) fn overwrite_unused_space(
    db: &redb::Database,
    recorded_len: impl Fn() -> io::Result<u64>,
    record: impl FnOnce(&WriteTransaction) -> Result<()>,
) -> Result<()> {
    // a run that stopped halfway only has its pages left to give back, and overwriting the space
    // again would double the file each time
    if !holds_filler(db)? {
        write_filler(db, recorded_len)?;

        #[cfg(test)]
        checkpoint("unused space overwritten");
    }

    commit(db, |write_txn| {
        remove_filler(write_txn)?;
        record(write_txn)
    })?;

    #[cfg(test)]
    checkpoint("unused space given back");

    Ok(())
}

fn write_filler(db: &redb::Database, recorded_len: impl Fn() -> io::Result<u64>) -> Result<()> {
    let recorded_len = || recorded_len().map_err_str(Error::DatabaseAccess);
    for _ in 0..COMMITS_UNTIL_REUSE {
        commit(db, |_| Ok(()))?;
    }

    commit(db, |write_txn| {
        let mut table = write_txn.open_table(FILLER_TABLE).map_err_str(Error::TableAccess)?;
        let len = recorded_len()?;
        let pages = len / PAGE_SIZE as u64;

        // a page more than the file has can't fit without growing it
        for page in 0..=pages {
            table.insert(page, FILLER.as_slice()).map_err_str(Error::DatabaseAccess)?;
            if recorded_len()? > len {
                break;
            }
        }

        Ok(())
    })
}

fn commit(db: &redb::Database, write: impl FnOnce(&WriteTransaction) -> Result<()>) -> Result<()> {
    let write_txn = db.begin_write().map_err_str(Error::DatabaseAccess)?;
    write(&write_txn)?;

    write_txn.commit().map_err_str(Error::DatabaseAccess)
}

#[cfg(test)]
mod tests {
    use redb::TableHandle as _;

    use super::*;
    use crate::database::{
        encrypted_backend,
        global_config::TABLE,
        trick_pins::{
            hash_plain_pins, open_after, room,
            test_support::{
                DECOY, FaultyStorage, SmallDisk, rows, save_other_data, table_names, typed_pins,
                use_older_build,
            },
        },
    };

    /// Storage an older build used, with its PINs hashed and copies of the typed ones left
    fn hashed_older_build(uses: usize) -> FaultyStorage {
        let storage = FaultyStorage::from_older_build(uses);
        let (db, _) = storage.open().unwrap();
        hash_plain_pins(&db).unwrap();
        storage.kill(db);

        storage
    }

    fn clear_with_room(db: &redb::Database, recorded_len: &RecordedLen) -> Result<()> {
        clear_main_database(db, recorded_len, |_| Ok(()))
    }

    /// Look for typed PINs before closing the database, since redb can write over some by closing it
    fn clear(storage: &FaultyStorage) -> Result<redb::Database> {
        open_after(|| storage.open(), clear_with_room)
    }

    /// Hashing alone leaves typed PINs behind, one that was turned off earlier included. Clearing
    /// removes all of them whatever the file looks like, and changes nothing else
    #[test]
    fn no_typed_pin_is_left_in_the_unused_space() {
        let mut left_by_hashing = [0; 3];

        for uses in 0..30 {
            let storage = hashed_older_build(uses);
            let left = storage.typed_pins();
            for (total, left) in left_by_hashing.iter_mut().zip(left) {
                *total += left;
            }

            // closing it properly gives the file another layout. A kept file is always closed so
            let (db, _) = storage.open().unwrap();
            let before = rows(&db);
            if uses % 10 == 0 {
                drop(db);
            } else {
                storage.kill(db);
            }

            let db = clear(&storage).unwrap();
            assert_eq!(storage.typed_pins(), [0; 3], "after {uses} uses, {left:?} before");
            assert!(rows(&db) == before, "other data changed after {uses} uses");
            assert_eq!(Progress::read(&db, ENCRYPTED_MAIN_DB), Ok(Some(Progress::Cleared)));
            assert_eq!(table_names(&db), ["global_config", "other_data", PROGRESS.name()]);
            storage.kill(db);
        }

        assert!(left_by_hashing.iter().all(|left| *left > 0), "{left_by_hashing:?}");
    }

    /// Storage dies at each kind of operation in turn. The same launch must still get a database with
    /// all its data, and the next one must finish
    #[test]
    fn a_storage_failure_at_any_point_changes_no_data() {
        let killed = hashed_older_build(1);
        let closed = FaultyStorage::holding(killed.bytes());
        let before = rows(&closed.open().unwrap().0);

        // redb grows and shrinks a file it closed properly in more steps
        a_storage_failure_changes_no_data(&killed, &before);
        a_storage_failure_changes_no_data(&closed, &before);
    }

    fn a_storage_failure_changes_no_data(older: &FaultyStorage, before: &[(String, Vec<u8>)]) {
        assert_ne!(older.typed_pins(), [0; 3], "the typed PINs are gone before clearing");

        let cleared = older.fail_each_operation(clear_with_room, |storage, db| {
            assert!(rows(&db) == before, "a failure changed other data");
            let cleared =
                Progress::read(&db, ENCRYPTED_MAIN_DB).unwrap() == Some(Progress::Cleared);
            if cleared {
                assert_eq!(storage.typed_pins(), [0; 3], "recorded as cleared too early");
            }
            storage.kill(db);

            let db = clear(storage).unwrap();
            assert!(rows(&db) == before);
            assert_eq!(storage.typed_pins(), [0; 3]);
            storage.kill(db);
            assert!(storage.len() <= older.len() * 3, "the file grew to {}", storage.len());

            cleared
        });

        assert!(cleared.len() > 20, "only {} operations could fail", cleared.len());
        assert!(cleared.contains(&true), "no failure came after the last commit");
    }

    /// Without room to grow every launch still gets its data, and the first one with room finishes
    #[test]
    fn a_full_disk_only_puts_clearing_off() {
        let storage = hashed_older_build(1);
        let before = rows(&storage.open().unwrap().0);
        let len = storage.len();
        storage.allow_growth(false);

        for _ in 0..4 {
            let db = clear(&storage).unwrap();
            assert!(rows(&db) == before);
            assert_eq!(
                Progress::read(&db, ENCRYPTED_MAIN_DB),
                Ok(Some(Progress::Unfinished { stopped: 0 }))
            );

            let write_txn = db.begin_write().unwrap();
            write_txn
                .open_table(TABLE)
                .unwrap()
                .insert("color_scheme", "dark".to_string())
                .unwrap();
            write_txn.open_table(TABLE).unwrap().remove("color_scheme").unwrap();
            write_txn.commit().expect("the app can still save");
            assert!(storage.len() <= len);
        }

        storage.allow_growth(true);
        let db = clear(&storage).unwrap();
        assert!(rows(&db) == before);
        assert_eq!(storage.typed_pins(), [0; 3]);
    }

    /// Launches that stop between the two commits don't grow the file further each time
    #[test]
    fn stopping_between_the_commits_does_not_add_up() {
        let storage = hashed_older_build(1);
        let len = storage.len();
        let before = rows(&storage.open().unwrap().0);
        let mut lens = Vec::new();

        for _ in 0..6 {
            let (db, recorded_len) = storage.open().unwrap();
            let stopped = overwrite_unused_space(
                &db,
                || Ok(recorded_len.get()),
                |_| Err(Error::DatabaseAccess("stopped".into())),
            );
            assert!(stopped.is_err());
            assert!(table_names(&db).contains(&FILLER_TABLE.name().to_string()));
            assert!(rows(&db) == before);
            assert_eq!(storage.typed_pins(), [0; 3], "the first commit overwrites them");
            lens.push(storage.len());
            storage.kill(db);
        }

        // giving the pages back can need room of its own once, since the filler took all there was
        assert!(lens[1..].iter().all(|len| *len == lens[1]), "the file grew each time: {lens:?}");
        assert!(lens[1] <= len * 3, "{len} grew to {}", lens[1]);

        let db = clear(&storage).unwrap();
        assert!(rows(&db) == before);
        assert_eq!(storage.typed_pins(), [0; 3]);
        assert_eq!(table_names(&db), ["global_config", "other_data", PROGRESS.name()]);
    }

    /// Launches that stop at the same operation again and again don't grow the file each time either
    #[test]
    fn repeated_failures_do_not_add_up() {
        let older = hashed_older_build(1);
        let before = rows(&older.open().unwrap().0);

        // a prime step meets every phase of the run
        for operations in (0..).step_by(13) {
            let storage = FaultyStorage::holding(older.bytes());
            let mut finished = false;
            for _ in 0..6 {
                let (db, recorded_len) = storage.open().unwrap();
                storage.fail_after(operations);
                finished |= clear_with_room(&db, &recorded_len).is_ok();
            }

            let len = storage.len();
            assert!(len <= older.len() * 3, "{operations} operations grew the file to {len}");
            let (db, _) = storage.open().unwrap();
            assert!(rows(&db) == before);
            storage.kill(db);
            if finished && operations > 0 {
                return;
            }
        }
    }

    /// A PIN typed on an older build between the two commits is cleared too, although the filler of
    /// the stopped run is still there
    #[test]
    fn a_pin_typed_while_the_filler_is_there_is_cleared() {
        let older = hashed_older_build(1).bytes();
        let mut left_by_hashing = 0;

        for uses in 0..10 {
            let storage = FaultyStorage::holding(older.clone());
            {
                let (db, recorded_len) = storage.open().unwrap();
                write_filler(&db, || Ok(recorded_len.get())).unwrap();
                use_older_build(&db, uses);
                hash_plain_pins(&db).unwrap();
                storage.kill(db);
            }
            left_by_hashing += storage.typed_pins().iter().sum::<usize>();

            let _db = clear(&storage).unwrap();
            assert_eq!(storage.typed_pins(), [0; 3], "after {uses} uses");
        }

        assert!(left_by_hashing > 0, "there was nothing to clear");
    }

    /// The encrypted file grows on disk only as it is written to, so its size on disk says too late
    /// that no unused page is left
    #[test]
    fn an_encrypted_file_grows_by_little() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(ENCRYPTED_MAIN_DB);
        let (db, recorded_len) =
            encrypted_backend::open_or_create_measured_database(&path).unwrap();
        use_older_build(&db, 30);
        hash_plain_pins(&db).unwrap();
        let size = || std::fs::metadata(&path).unwrap().len();
        let before = recorded_len.get();
        let mut with_filler = (0, 0);

        overwrite_unused_space(
            &db,
            || Ok(recorded_len.get()),
            |_| {
                with_filler = (recorded_len.get(), size());
                Ok(())
            },
        )
        .unwrap();

        // redb doubles a small file whenever it needs more room
        let (recorded, on_disk) = with_filler;
        assert!(recorded > before, "the unused space was not used up");
        assert!(recorded <= before * 2 + 64 * 1024, "{before} grew to {recorded}");
        assert!(on_disk <= before + 256 * 1024, "{before} takes {on_disk} on disk");
    }

    /// An older build can save a typed PIN again after a downgrade, so replacing that one clears
    /// the file once more
    #[test]
    fn a_pin_typed_after_a_downgrade_is_cleared_too() {
        let storage = hashed_older_build(1);
        drop(clear(&storage).unwrap());

        let (db, _) = storage.open().unwrap();
        use_older_build(&db, 1);
        hash_plain_pins(&db).unwrap();
        storage.kill(db);
        assert_ne!(storage.typed_pins(), [0; 3]);

        let _db = clear(&storage).unwrap();
        assert_eq!(storage.typed_pins(), [0; 3]);
    }

    /// A new install has nothing to clear, so its first launch needs no room and only records that
    #[test]
    fn a_new_database_is_only_recorded_as_cleared() {
        let storage = FaultyStorage::holding(Vec::new());
        let (db, recorded_len) = storage.open().unwrap();
        let len = storage.len();

        clear_main_database(&db, &recorded_len, |len| -> io::Result<()> {
            panic!("set {len} bytes aside")
        })
        .unwrap();

        assert_eq!(Progress::read(&db, ENCRYPTED_MAIN_DB), Ok(Some(Progress::Cleared)));
        assert_eq!(table_names(&db), [PROGRESS.name()]);
        assert_eq!(storage.len(), len, "the file grew");
    }

    type Create<'a> = &'a dyn Fn(&WriteTransaction) -> Result<()>;

    /// One table is enough for a full clearing, even without a row in it
    #[test]
    fn a_database_with_any_table_is_cleared() {
        let other_table = TableDefinition::<&str, &[u8]>::new("other_data");
        let empty_table = |write_txn: &WriteTransaction| {
            write_txn.open_table(other_table).map(drop).map_err_str(Error::TableAccess)
        };
        let progress = |write_txn: &WriteTransaction| {
            Progress::Unfinished { stopped: 0 }.write(write_txn, ENCRYPTED_MAIN_DB)
        };

        let cases: [(&str, Create); 2] =
            [("other_data", &empty_table), (PROGRESS.name(), &progress)];
        for (table, create) in cases {
            let storage = FaultyStorage::holding(Vec::new());
            let (db, recorded_len) = storage.open().unwrap();
            save_other_data(&db, (0..40).map(|row| (row.to_string(), DECOY.repeat(400).into())));
            commit(&db, |write_txn| {
                write_txn.delete_table(other_table).map_err_str(Error::TableAccess)?;
                create(write_txn)
            })
            .unwrap();
            assert_eq!(table_names(&db), [table]);
            assert_ne!(storage.typed_pins(), [0; 3], "{table}: there was nothing to clear");

            clear_with_room(&db, &recorded_len).unwrap();
            assert_eq!(storage.typed_pins(), [0; 3], "{table}");
            assert_eq!(Progress::read(&db, ENCRYPTED_MAIN_DB), Ok(Some(Progress::Cleared)));
        }

        // the filler of a stopped run is given back
        let storage = FaultyStorage::holding(Vec::new());
        let (db, recorded_len) = storage.open().unwrap();
        write_filler(&db, || Ok(recorded_len.get())).unwrap();
        assert_eq!(table_names(&db), [FILLER_TABLE.name()]);

        clear_with_room(&db, &recorded_len).unwrap();
        assert_eq!(table_names(&db), [PROGRESS.name()]);
        assert_eq!(Progress::read(&db, ENCRYPTED_MAIN_DB), Ok(Some(Progress::Cleared)));
    }

    /// Recording a new database as cleared doesn't keep a PIN an older build types later
    #[test]
    fn a_pin_typed_into_a_new_database_is_cleared_too() {
        let mut left_by_hashing = 0;

        for uses in 0..10 {
            let storage = FaultyStorage::holding(Vec::new());
            let db = clear(&storage).unwrap();
            assert_eq!(table_names(&db), [PROGRESS.name()]);
            use_older_build(&db, uses);
            storage.kill(db);

            let db = open_after(
                || storage.open(),
                |db, recorded_len| {
                    hash_plain_pins(db)?;
                    left_by_hashing += storage.typed_pins().iter().sum::<usize>();
                    clear_with_room(db, recorded_len)
                },
            )
            .unwrap();

            assert_eq!(storage.typed_pins(), [0; 3], "after {uses} uses");
            assert_eq!(Progress::read(&db, ENCRYPTED_MAIN_DB), Ok(Some(Progress::Cleared)));
            let hashed =
                rows(&db).iter().filter(|(_, value)| value.starts_with(b"$argon2")).count();
            assert_eq!(hashed, 2, "after {uses} uses");
            storage.kill(db);
        }

        assert!(left_by_hashing > 0, "there was nothing to clear");
    }

    /// What the app does with the database right after it opened
    fn use_app(db: &redb::Database) -> Result<()> {
        for theme in ["dark", "light", "system"] {
            commit(db, |write_txn| {
                let mut table = write_txn.open_table(TABLE).map_err_str(Error::TableAccess)?;
                table
                    .insert("color_scheme", theme.to_string())
                    .map_err_str(Error::DatabaseAccess)?;
                Ok(())
            })?;
        }

        Ok(())
    }

    /// The free blocks of a disk with more than enough room
    const PLENTY: usize = 4 * (room::SPARE as usize / 4096);

    /// A main database an older build used, with its PINs hashed
    ///
    /// It has grown recently, so many of its blocks were never written and take up no room yet
    fn grown_older_build() -> Vec<u8> {
        let disk = SmallDisk::holding(Vec::new(), PLENTY);
        let (db, recorded_len) = disk.open().unwrap();
        use_older_build(&db, 30);
        hash_plain_pins(&db).unwrap();

        for save in 0..50 {
            save_other_data(&db, (0..40).map(|row| (format!("{save} {row}"), vec![b'x'; 3000])));

            // redb gives up unused blocks at the end over a few commits
            for _ in 0..4 {
                commit(&db, |_| Ok(())).unwrap();
            }

            let blocks = recorded_len.get() as usize / PAGE_SIZE;
            let written = disk.used_blocks();
            if written > 600 && written < blocks * 3 / 4 {
                drop(db);
                return disk.bytes();
            }
        }

        panic!("the file never had many unwritten blocks");
    }

    type Clear<'a> = &'a dyn Fn(&SmallDisk, &redb::Database, &RecordedLen) -> Result<()>;

    /// However little room is left, a launch that works without clearing also works with it
    #[test]
    fn a_nearly_full_disk_never_keeps_the_app_from_working() {
        let older = grown_older_build();
        let launch = |free_blocks, clear: Clear| {
            let disk = SmallDisk::holding(older.clone(), free_blocks);
            let db = open_after(|| disk.open(), |db, recorded_len| clear(&disk, db, recorded_len))?;

            use_app(&db)
        };

        let mut broken_by_clearing = 0;
        for free_blocks in [2, 8, 32, 128] {
            if launch(free_blocks, &|_, _, _| Ok(())).is_err() {
                continue;
            }

            let launched = launch(free_blocks, &|disk, db, recorded_len| {
                clear_main_database(db, recorded_len, |len| disk.hold(len))
            });
            assert_eq!(launched, Ok(()), "with {free_blocks} free blocks");

            // clearing without looking takes the room the app needs
            if launch(free_blocks, &|_, db, recorded_len| clear_with_room(db, recorded_len))
                .is_err()
            {
                broken_by_clearing += 1;
            }
        }

        assert!(broken_by_clearing > 0, "there was always room for clearing");
    }

    /// Something else can fill the disk after there was enough room. The clearing fails, and the
    /// app still opens, saves and keeps its data. The first launch with room finishes
    #[test]
    fn a_disk_that_fills_up_while_clearing_leaves_the_app_working() {
        let older = grown_older_build();

        for left in [0, 2, 64] {
            let disk = SmallDisk::holding(older.clone(), PLENTY);
            let before = rows(&disk.open().unwrap().0);
            let used = disk.used_blocks();
            let fill_up = |len| {
                let held = disk.hold(len)?;
                if len == room::SPARE {
                    return Ok(Some(held));
                }

                drop(held);
                disk.set_free_blocks(left);
                Ok(None)
            };

            let mut failed = false;
            let db = open_after(
                || disk.open(),
                |db, recorded_len| {
                    let result = clear_main_database(db, recorded_len, fill_up);
                    failed = result.is_err();
                    result
                },
            )
            .unwrap();
            assert!(failed, "{left} blocks were enough, {used} used before");
            assert!(rows(&db) == before);
            use_app(&db).expect("the app has the spare room");
            drop(db);
            assert!(disk.used_blocks() < 2 * used, "{used} blocks became {}", disk.used_blocks());

            disk.set_free_blocks(PLENTY);
            let (db, recorded_len) = disk.open().unwrap();
            clear_main_database(&db, &recorded_len, |len| disk.hold(len)).unwrap();
            assert_eq!(Progress::read(&db, ENCRYPTED_MAIN_DB), Ok(Some(Progress::Cleared)));
            assert_eq!(typed_pins(&disk.bytes()), [0; 3]);
        }
    }

    /// A launch that stops between the two commits leaves the filler in the space the app would
    /// save to. The next one gives it back even with little room left, and with too little even for
    /// that it takes nothing from the app
    #[test]
    fn a_nearly_full_disk_does_not_keep_the_filler() {
        const ENOUGH_SAVES: usize = 150;

        let (stopped, before) = {
            let disk = SmallDisk::holding(grown_older_build(), PLENTY);
            let (db, recorded_len) = disk.open().unwrap();
            write_filler(&db, || Ok(recorded_len.get())).unwrap();

            // copied while it is open, as a stop leaves it
            (disk.bytes(), rows(&db))
        };

        let launch = |free_blocks, clear: Clear| {
            let disk = SmallDisk::holding(stopped.clone(), free_blocks);
            let db = open_after(|| disk.open(), |db, len| clear(&disk, db, len)).unwrap();
            assert!(rows(&db) == before);
            let filler = holds_filler(&db).unwrap();

            let save = |row: &usize| {
                commit(&db, |write_txn| {
                    let mut table = write_txn.open_table(TABLE).map_err_str(Error::TableAccess)?;
                    table
                        .insert(row.to_string().as_str(), "x".repeat(3000))
                        .map_err_str(Error::DatabaseAccess)?;
                    Ok(())
                })
                .is_ok()
            };

            (filler, (0..ENOUGH_SAVES).take_while(save).count())
        };

        for (free_blocks, given_back) in [(2, false), (4, false), (64, true), (128, true)] {
            let (_, without) = launch(free_blocks, &|_, _, _| Ok(()));
            let (filler, saves) = launch(free_blocks, &|disk, db, recorded_len| {
                clear_main_database(db, recorded_len, |len| disk.hold(len))
            });

            assert_eq!(filler, !given_back, "with {free_blocks} free blocks");
            assert!(saves >= without, "{free_blocks} free blocks: {saves} saves, not {without}");
            if given_back {
                assert!(without < ENOUGH_SAVES, "the filler never kept the app from saving");
                assert_eq!(saves, ENOUGH_SAVES, "with {free_blocks} free blocks");
            }
        }
    }
}
