//! Room on the disk for clearing typed PINs
//!
//! A longer database takes up room only as redb writes to it, so a disk that is nearly full lets it
//! grow and then fails the commit, and leaves the app no room for its own data. Clearing can wait
//! for another launch, so it starts only with plenty of room. Giving back what a stopped run filled
//! makes room for the app, so that waits only when there is too little for it to work

use std::{fs::File, io, path::Path};

use rustix::fs::{FallocateFlags, fallocate};

/// Kept for the app while clearing runs, and given back before the database opens again
pub(crate) const SPARE: u64 = 64 * 1024 * 1024;

/// The least room for giving back the filler of a stopped run, which writes a few pages itself
const GIVE_BACK: u64 = 128 * 1024;

/// What there is room for in one database
pub(crate) enum Room<R> {
    /// Overwriting its unused space, with [`SPARE`] held for the app until this is dropped
    Overwrite { _spare: R },

    /// Only giving back the filler of a run that stopped halfway
    ///
    /// The app can't save to the pages the filler holds, so this must not wait for more room
    GiveBack,
}

impl<R> Room<R> {
    /// Look for room to clear a database of `len` bytes, and fail without enough for either
    ///
    /// `reserve` sets room aside until its result is dropped
    pub(crate) fn find(len: u64, reserve: impl Fn(u64) -> io::Result<R>) -> io::Result<Self> {
        if let Ok(spare) = Self::spare(len, &reserve) {
            return Ok(Self::Overwrite { _spare: spare });
        }

        // it took 12 KB in a database of 3 MB and 172 KB in one of 160 MB. With less room than it
        // takes, trying would only use up what the app has left
        drop(reserve(GIVE_BACK + len / 256)?);

        Ok(Self::GiveBack)
    }

    fn spare(len: u64, reserve: impl Fn(u64) -> io::Result<R>) -> io::Result<R> {
        let spare = reserve(SPARE)?;

        // clearing writes at most the unused part of the file and a little more, so this is plenty
        drop(reserve(2 * len)?);

        Ok(spare)
    }
}

/// Set `len` bytes aside on the disk that holds `dir`, until the file is dropped
///
/// Asking how much is free instead would need a declared reason on iOS, and could be wrong
pub(crate) fn reserve(dir: &Path, len: u64) -> io::Result<File> {
    let path = dir.join("room.tmp");
    let file = File::create(&path)?;

    // without a name it also goes away when the app stops
    std::fs::remove_file(path)?;
    fallocate(&file, FallocateFlags::empty(), 0, len)?;

    Ok(file)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt as _;

    use super::*;

    #[test]
    fn room_is_really_set_aside_and_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();

        let file = reserve(dir.path(), 1024 * 1024).unwrap();
        assert!(file.metadata().unwrap().blocks() * 512 >= 1024 * 1024);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

        // more than any disk has
        reserve(dir.path(), 1 << 60).unwrap_err();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn clearing_needs_room_for_itself_and_the_spare() {
        let has = |free: u64| {
            move |len: u64| (len <= free).then_some(len).ok_or(io::ErrorKind::StorageFull.into())
        };

        let overwrite =
            |len, free| matches!(Room::find(len, has(free)), Ok(Room::Overwrite { .. }));

        assert!(overwrite(SPARE, 2 * SPARE));
        assert!(!overwrite(SPARE, 2 * SPARE - 1));
        assert!(!overwrite(0, SPARE - 1));

        assert!(matches!(Room::find(0, has(GIVE_BACK)), Ok(Room::GiveBack)));
        assert!(Room::find(0, has(GIVE_BACK - 1)).is_err());
        assert!(Room::find(SPARE, has(GIVE_BACK)).is_err());
    }
}
