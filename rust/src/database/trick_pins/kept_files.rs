//! Typed trick PINs in the unencrypted main databases the encryption update kept
//!
//! The update keeps the old file when it holds a table it can't move, so the file may be the only
//! copy of that data. Only its PINs and unused space are written to, in place, and nothing here
//! deletes or replaces it

use std::{
    fs::File,
    io::{self, Read as _},
    path::Path,
};

use cove_util::result_ext::ResultExt as _;
use redb::{StorageBackend as _, backends::InMemoryBackend};
use tracing::{error, warn};

use super::{
    Result,
    leftovers::{Progress, holds_filler, overwrite_unused_space, remove_filler},
    replace_plain_pins,
    room::Room,
};
use crate::database::{Error, migration::kept_main_databases};
#[cfg(test)]
use crate::manager::cloud_backup_manager::harness::checkpoint;

/// The launches that may stop while they work on one file before it is left alone
///
/// redb panics on a few kinds of damage it can't read, and the released app aborts on a panic.
/// Without a limit one damaged file could then end every launch
const MAX_STOPPED: u8 = 3;

/// The piece of a kept file that is held besides its copy in memory while it is checked
const COPIED_AT_ONCE: u64 = 1024 * 1024;

/// Clear each kept file once
///
/// A file that can't be cleared is logged and skipped. Fails only when `main` does. `reserve` sets
/// room aside on the disk, see [`Room`]
pub(crate) fn clear<R>(
    main: &redb::Database,
    root_dir: &Path,
    reserve: impl Fn(u64) -> io::Result<R>,
) -> Result<()> {
    let files = match kept_main_databases(root_dir) {
        Ok(files) => files,
        Err(error) => {
            error!("unable to look for kept databases: {error}");
            return Ok(());
        }
    };

    for path in files {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else { continue };
        let progress = Progress::read(main, name)?;
        let stopped = match progress {
            Some(Progress::Cleared) => continue,
            Some(Progress::Unfinished { stopped }) => stopped,

            // once it is started only this code opens the file, so one that is found open later was
            // left so by a stop or failure here, and undoing that unfinished commit loses no data
            None if closed_cleanly(&path) => 0,
            None => {
                warn!("leaving {name} as it is, it was not closed cleanly or can't be read");
                continue;
            }
        };

        if stopped >= MAX_STOPPED {
            warn!("leaving {name} as it is, {stopped} launches stopped while clearing its PINs");
            continue;
        }

        let len = std::fs::metadata(&path).map(|file| file.len());
        let room = match len.and_then(|len| Room::find(len, &reserve)) {
            // only a file an earlier launch started can hold filler to give back
            Ok(Room::GiveBack) if progress.is_none() => {
                warn!("clearing {name} on a later launch, there is too little room");
                continue;
            }
            Ok(room) => room,
            Err(error) => {
                warn!("clearing {name} on a later launch, there may be too little room: {error}");
                continue;
            }
        };

        Progress::Unfinished { stopped: stopped + 1 }.save(main, name)?;

        #[cfg(test)]
        checkpoint("kept file started");

        let progress = match clear_file(&path, &room) {
            Ok(()) => Progress::Cleared,
            Err(error) => {
                error!("unable to clear the PINs in {name}, trying again next launch: {error}");
                Progress::Unfinished { stopped: 0 }
            }
        };

        #[cfg(test)]
        checkpoint("kept file finished");

        progress.save(main, name)?;
    }

    Ok(())
}

/// Whether redb finished with the file, read without having redb open it
///
/// redb may go back a commit when it opens a file that was left open, and then reports it as
/// intact. In a file this code never opened, that would lose data
fn closed_cleanly(path: &Path) -> bool {
    let mut start = Vec::new();
    let read = File::open(path).and_then(|file| file.take(Header::LEN).read_to_end(&mut start));

    read.is_ok() && Header::parse(&start).is_some_and(|header| !header.left_open)
}

fn clear_file<R>(path: &Path, room: &Room<R>) -> Result<()> {
    let copy_holds_filler = {
        let file = File::open(path).map_err_str(Error::DatabaseAccess)?;
        let len = file.metadata().map_err_str(Error::DatabaseAccess)?.len();
        holds_filler(&check_copy(file, len)?)?
    };

    if matches!(room, Room::GiveBack) && !copy_holds_filler {
        return Err(Error::DatabaseAccess("there is too little room".into()));
    }

    let db = redb::Database::open(path).map_err_str(Error::DatabaseAccess)?;
    clear_open_file(&db, || Ok(std::fs::metadata(path)?.len()))
}

fn clear_open_file(db: &redb::Database, recorded_len: impl Fn() -> io::Result<u64>) -> Result<()> {
    replace_plain_pins(db, remove_filler)?;
    overwrite_unused_space(db, recorded_len, |_| Ok(()))
}

/// Open a copy in memory, and refuse a damaged file before redb opens the file itself, since redb
/// may write to it to repair it
fn check_copy(mut file: impl io::Read, len: u64) -> Result<redb::Database> {
    let damaged = |reason: &str| Error::DatabaseAccess(format!("the file is damaged: {reason}"));

    let mut chunk = Vec::new();
    file.by_ref().take(Header::LEN).read_to_end(&mut chunk).map_err_str(Error::DatabaseAccess)?;

    // redb panics on a file that was cut short
    let header = Header::parse(&chunk).ok_or_else(|| damaged("no database header"))?;
    if !header.matches_len(len) {
        return Err(damaged("its length is wrong"));
    }

    let copy = InMemoryBackend::new();
    copy.set_len(len).map_err_str(Error::DatabaseAccess)?;

    // copied piece by piece, so a launch never holds the whole file twice
    let mut offset = 0;
    while !chunk.is_empty() {
        copy.write(offset, &chunk).map_err_str(Error::DatabaseAccess)?;
        offset += chunk.len() as u64;
        chunk.clear();
        file.by_ref()
            .take(COPIED_AT_ONCE)
            .read_to_end(&mut chunk)
            .map_err_str(Error::DatabaseAccess)?;
    }

    if offset != len {
        return Err(damaged("its length changed"));
    }

    // redb would cache most of it once more, though it is in memory already
    let mut db = redb::Database::builder()
        .set_cache_size(COPIED_AT_ONCE as usize)
        .create_with_backend(copy)
        .map_err_str(Error::DatabaseAccess)?;
    let intact = db.check_integrity().map_err_str(Error::DatabaseAccess)?;

    if intact { Ok(db) } else { Err(damaged("its pages don't add up")) }
}

/// The part of redb's file header that gives the length of the file
struct Header {
    /// The file was open when the app stopped, so redb may have grown it since
    left_open: bool,
    page_size: u32,
    region_header_pages: u32,
    region_pages: u32,
    full_regions: u32,
    last_region_pages: u32,
}

impl Header {
    const MAGIC: &[u8] = b"redb\x1A\x0A\xA9\x0D\x0A";
    const LEFT_OPEN: u8 = 2;

    /// More than [`Self::parse`] reads
    const LEN: u64 = 64;

    fn parse(file: &[u8]) -> Option<Self> {
        let rest = file.strip_prefix(Self::MAGIC)?;
        let (flags, rest) = rest.split_first()?;
        let (fields, _) = rest.get(2..)?.as_chunks::<4>();
        let &[page_size, region_header_pages, region_pages, full_regions, last_region_pages, ..] =
            fields
        else {
            return None;
        };

        Some(Self {
            left_open: flags & Self::LEFT_OPEN != 0,
            page_size: u32::from_le_bytes(page_size),
            region_header_pages: u32::from_le_bytes(region_header_pages),
            region_pages: u32::from_le_bytes(region_pages),
            full_regions: u32::from_le_bytes(full_regions),
            last_region_pages: u32::from_le_bytes(last_region_pages),
        })
    }

    fn matches_len(&self, len: u64) -> bool {
        let region = |pages: u32| u128::from(self.region_header_pages) + u128::from(pages);
        let last_region =
            if self.last_region_pages == 0 { 0 } else { region(self.last_region_pages) };

        // one page for the header, then the regions
        let pages = 1 + u128::from(self.full_regions) * region(self.region_pages) + last_region;
        let described = pages * u128::from(self.page_size);
        let len = u128::from(len);

        len == described || (self.left_open && len > described)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{
        auth::trick_pin::SavedPin,
        database::encrypted_backend::RecordedLen,
        database::trick_pins::{
            leftovers::FILLER_TABLE,
            room,
            test_support::{
                DECOY, FaultyStorage, WIPE, early_file, early_file_rows, early_rows, table_names,
                typed_pins, use_older_build,
            },
        },
    };
    use redb::TableHandle as _;

    const KEPT: &str = "cove.db.preserved";

    fn clear_with_room(main: &redb::Database, root_dir: &Path) -> Result<()> {
        clear(main, root_dir, |_| Ok(()))
    }

    fn check_bytes(file: &[u8]) -> Result<()> {
        check_copy(file, file.len() as u64).map(drop)
    }

    fn main_database() -> redb::Database {
        redb::Database::builder().create_with_backend(InMemoryBackend::new()).unwrap()
    }

    fn progress(main: &redb::Database, file: &str) -> Option<Progress> {
        Progress::read(main, file).unwrap()
    }

    /// Asserts that the file holds both PINs as verifiers and no typed PIN anywhere
    fn assert_cleared(path: &Path) {
        assert_eq!(typed_pins(&std::fs::read(path).unwrap()), [0; 3], "{}", path.display());
        assert_hashed(&redb::Database::open(path).unwrap());
    }

    fn assert_hashed(db: &redb::Database) {
        assert!(!table_names(db).contains(&FILLER_TABLE.name().to_string()));

        let table =
            db.begin_read().unwrap().open_table(crate::database::global_config::TABLE).unwrap();
        for (key, pin) in [("decoy_pin", DECOY), ("wipe_data_pin", WIPE)] {
            let saved = SavedPin::parse(&table.get(key).unwrap().unwrap().value()).unwrap();
            assert!(matches!(saved, SavedPin::Hashed(_)));
            assert_eq!(saved.matches(pin), Ok(true));
        }
    }

    /// A kept file as it is on disk right after a commit, while redb still has it open
    ///
    /// The file at `path` itself is closed again
    fn left_open_file(path: &Path) -> Vec<u8> {
        early_file(path, 1);

        let db = redb::Database::open(path).unwrap();
        let write_txn = db.begin_write().unwrap();
        write_txn
            .open_table(crate::database::global_config::TABLE)
            .unwrap()
            .insert("color_scheme", "the newest row".to_string())
            .unwrap();
        write_txn.commit().unwrap();

        let bytes = std::fs::read(path).unwrap();
        assert!(Header::parse(&bytes).unwrap().left_open);
        bytes
    }

    /// Every kept main database loses its typed PINs and keeps every other row of every table,
    /// whether or not the app still knows the table. No other file is touched
    #[test]
    fn every_kept_file_is_cleared_and_keeps_all_other_data() {
        let dir = tempfile::tempdir().unwrap();
        let main = main_database();
        let kept = ["cove.db.preserved", "cove.db.preserved.1", "cove.db.preserved.12"];
        let others = [
            "cove.encrypted.db.corrupt",
            "cove.db.corrupt",
            "cove.db.preserved.bak",
            "cove.db.preserved.",
            "wallet_data.json.preserved",
        ];
        for (uses, name) in kept.into_iter().chain(others).enumerate() {
            early_file(&dir.path().join(name), uses);
        }
        let read = |name: &str| std::fs::read(dir.path().join(name)).unwrap();
        let other_bytes = others.map(read);
        let rows = kept.map(|name| early_file_rows(&dir.path().join(name)));
        for name in kept {
            assert!(typed_pins(&read(name)).iter().any(|copies| *copies > 0));
        }

        clear_with_room(&main, dir.path()).unwrap();

        for (name, rows) in kept.into_iter().zip(rows) {
            assert_cleared(&dir.path().join(name));
            assert_eq!(early_file_rows(&dir.path().join(name)), rows, "{name}");
            assert_eq!(progress(&main, name), Some(Progress::Cleared));
        }
        assert!(others.map(read) == other_bytes, "a file that isn't a kept database changed");

        // a cleared file is not opened again
        let cleared = kept.map(read);
        clear_with_room(&main, dir.path()).unwrap();
        assert!(kept.map(read) == cleared);
    }

    /// Storage dies at each operation in turn, and the next launch finishes with every row intact
    #[test]
    fn a_storage_failure_at_any_point_changes_no_other_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(KEPT);
        early_file(&path, 1);

        // a small file, since every operation gets a launch of its own
        {
            let mut db = redb::Database::open(&path).unwrap();
            while db.compact().unwrap() {}
            use_older_build(&db, 1);
        }
        assert_ne!(typed_pins(&std::fs::read(&path).unwrap()), [0; 3]);
        let before = early_file_rows(&path);
        let clear = |db: &redb::Database, recorded_len: &RecordedLen| {
            clear_open_file(db, || Ok(recorded_len.get()))
        };

        let failed = FaultyStorage::holding(std::fs::read(&path).unwrap()).fail_each_operation(
            clear,
            |storage, db| {
                assert!(early_rows(&db) == before);
                drop(db);

                // the next launch must not take the file this one left for a damaged one
                check_bytes(&storage.bytes()).unwrap();
                let (db, recorded_len) = storage.open().unwrap();
                clear(&db, &recorded_len).unwrap();
                assert_eq!(storage.typed_pins(), [0; 3]);
                assert_hashed(&db);
                assert!(early_rows(&db) == before);
            },
        );

        assert!(failed.len() > 50, "only {} operations could fail", failed.len());
    }

    /// A file that is damaged, or can't be read at all, stays exactly as it is, and neither keeps
    /// the main database shut nor the next file from being cleared
    #[test]
    fn a_damaged_kept_file_is_left_exactly_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(KEPT);
        early_file(&path, 1);
        let intact = std::fs::read(&path).unwrap();
        // a value of a table only early builds had, and its page
        let value = memchr::memmem::find(&intact, b"an early row").unwrap();
        let page = value / 4096 * 4096;
        let changed = |change: &dyn Fn(&mut Vec<u8>)| {
            let mut bytes = intact.clone();
            change(&mut bytes);
            bytes
        };

        let damaged = [
            Vec::new(),
            b"not a database".to_vec(),
            vec![0; intact.len()],
            intact[..200].to_vec(),
            intact[..4096].to_vec(),
            intact[..intact.len() / 2].to_vec(),
            intact[..intact.len() - 4096].to_vec(),
            intact[..intact.len() - 1].to_vec(),
            changed(&|bytes| bytes.extend([0; 4096])),
            changed(&|bytes| bytes[page..page + 4096].fill(0)),
            changed(&|bytes| bytes[value] ^= 1),
        ];
        for (index, bytes) in damaged.into_iter().enumerate() {
            let main = main_database();
            std::fs::write(&path, &bytes).unwrap();
            let next = dir.path().join("cove.db.preserved.1");
            std::fs::write(&next, &intact).unwrap();

            for _ in 0..=MAX_STOPPED {
                clear_with_room(&main, dir.path()).expect("the main database still works");
                assert!(
                    matches!(
                        progress(&main, KEPT),
                        None | Some(Progress::Unfinished { stopped: 0 })
                    ),
                    "damaged file {index}"
                );
            }

            assert!(std::fs::read(&path).unwrap() == bytes, "damaged file {index} changed");
            assert_cleared(&next);
        }

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        clear_with_room(&main_database(), dir.path()).unwrap();
        assert!(path.is_dir());
    }

    /// redb goes back to the last commit but one when it opens a file that was left open and whose
    /// newest commit is damaged, and reports the file as intact. That would lose the newest rows, so
    /// a file that was already open when it was found is never written to
    #[test]
    fn a_file_something_else_left_open_is_never_written_to() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(KEPT);
        let left_open = left_open_file(&path);
        let mut damaged = left_open.clone();
        let newest = memchr::memmem::find(&damaged, b"the newest row").unwrap();
        damaged[newest] ^= 1;
        assert_eq!(check_bytes(&damaged), Ok(()), "redb notices the damage by itself now");

        for bytes in [damaged, left_open] {
            let main = main_database();
            std::fs::write(&path, &bytes).unwrap();
            let next = dir.path().join("cove.db.preserved.1");
            early_file(&next, 1);

            for _ in 0..=MAX_STOPPED {
                clear_with_room(&main, dir.path()).unwrap();
            }

            assert!(std::fs::read(&path).unwrap() == bytes, "the file was written to");
            assert_cleared(&next);
            std::fs::remove_file(next).unwrap();
        }
    }

    /// A failed attempt can leave the file open too, and the next launch must still finish it
    #[test]
    fn a_file_a_failed_attempt_left_open_is_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(KEPT);
        let bytes = left_open_file(&path);
        let before = early_file_rows(&path);
        std::fs::write(&path, bytes).unwrap();

        let main = main_database();
        Progress::Unfinished { stopped: 0 }.save(&main, KEPT).unwrap();
        clear_with_room(&main, dir.path()).unwrap();

        assert_cleared(&path);
        assert_eq!(early_file_rows(&path), before);
    }

    /// A kept file on a disk that is nearly full is not started, and the first launch with room
    /// clears it
    #[test]
    fn a_kept_file_waits_for_room() {
        let dir = tempfile::tempdir().unwrap();
        let main = main_database();
        let path = dir.path().join(KEPT);
        early_file(&path, 1);
        let bytes = std::fs::read(&path).unwrap();

        for free in [0, room::SPARE, room::SPARE + bytes.len() as u64] {
            let left = std::cell::Cell::new(free);
            let reserve = |len| {
                left.set(left.get().checked_sub(len).ok_or(io::ErrorKind::StorageFull)?);
                Ok(())
            };
            clear(&main, dir.path(), reserve).unwrap();

            assert!(std::fs::read(&path).unwrap() == bytes);
            assert_eq!(progress(&main, KEPT), None);
        }

        clear_with_room(&main, dir.path()).unwrap();
        assert_cleared(&path);
    }

    /// The filler of a launch that stopped halfway goes with little room left, and a started file
    /// without any is still left alone until there is room to overwrite it
    #[test]
    fn a_stopped_kept_file_gives_the_filler_back_with_little_room() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(KEPT);
        let little =
            |len| (len <= 1024 * 1024).then_some(()).ok_or(io::ErrorKind::StorageFull.into());
        early_file(&path, 1);
        let before = early_file_rows(&path);
        let bytes = std::fs::read(&path).unwrap();

        let main = main_database();
        Progress::Unfinished { stopped: 0 }.save(&main, KEPT).unwrap();
        clear(&main, dir.path(), little).unwrap();
        assert!(std::fs::read(&path).unwrap() == bytes);
        assert_eq!(progress(&main, KEPT), Some(Progress::Unfinished { stopped: 0 }));

        {
            let db = redb::Database::open(&path).unwrap();
            replace_plain_pins(&db, remove_filler).unwrap();
            let len = || Ok(std::fs::metadata(&path)?.len());
            overwrite_unused_space(&db, len, |_| Err(Error::DatabaseAccess("stopped".into())))
                .unwrap_err();
        }

        let full = |_| Err::<(), _>(io::ErrorKind::StorageFull.into());
        let stopped = std::fs::read(&path).unwrap();
        clear(&main, dir.path(), full).unwrap();
        assert!(std::fs::read(&path).unwrap() == stopped);

        clear(&main, dir.path(), little).unwrap();
        assert_eq!(progress(&main, KEPT), Some(Progress::Cleared));
        assert_cleared(&path);
        assert_eq!(early_file_rows(&path), before);
    }

    #[test]
    fn a_missing_folder_or_file_is_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let main = main_database();

        clear_with_room(&main, dir.path()).unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

        let missing: PathBuf = dir.path().join("missing");
        clear_with_room(&main, &missing).unwrap();
        assert!(!missing.exists());
    }

    /// The header is read here before redb opens the file, so a redb whose files start differently
    /// must fail this
    #[test]
    fn the_header_gives_the_length_of_a_file_redb_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(KEPT);
        for uses in [0, 5, 40] {
            early_file(&path, uses);
            let bytes = std::fs::read(&path).unwrap();
            let header = Header::parse(&bytes).unwrap();

            assert!(!header.left_open);
            assert!(header.matches_len(bytes.len() as u64));
            assert!(!header.matches_len(bytes.len() as u64 + 4096));
            assert!(!header.matches_len(bytes.len() as u64 - 4096));

            let db = redb::Database::open(&path).unwrap();
            assert!(Header::parse(&std::fs::read(&path).unwrap()).unwrap().left_open);
            drop(db);
            std::fs::remove_file(&path).unwrap();
        }
    }
}
