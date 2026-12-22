//! The full wipe and the main database copies that migrations can leave beside it

use super::*;
use crate::{
    app::FfiApp,
    manager::cloud_backup_manager::catastrophic_recovery::reset_local_data_for_catastrophic_recovery,
};

const LIVE: &str = "cove.encrypted.db";

/// Every copy the wipe has to find, in the order it removes them
const COPIES: [&str; 10] = [
    // not a name the app uses today, but one it would make by adding to a database name
    "cove.encrypted.db.tmp.1",
    "cove.encrypted.db.tmp",
    "cove.encrypted.db.corrupt.1",
    "cove.encrypted.db.corrupt",
    "cove.db.preserved.1",
    "cove.db.preserved",
    "cove.db.enc.tmp",
    "cove.db.corrupt",
    "cove.db.bak",
    "cove.db",
];

/// A file that only looks similar and belongs to nobody the wipe knows
const UNRELATED: &str = "cove.dbx";

async fn wipe() -> Result<(), AppError> {
    // the platforms call the wipe from their own threads, never from the runtime's
    let wipe = std::thread::spawn(|| FfiApp::global().dangerous_wipe_all_data().map(drop));
    tokio::task::spawn_blocking(|| wipe.join().unwrap()).await.unwrap()
}

/// A main database that still lists a wallet, saved under a name nothing looks for
fn old_database() -> PathBuf {
    ROOT_DATA_DIR.join("old-main-database")
}

/// Puts the old database, wallet row included, under every name a copy can have
fn plant_old_copies() {
    for name in COPIES {
        std::fs::copy(old_database(), ROOT_DATA_DIR.join(name)).unwrap();
    }
}

fn main_database_files() -> Vec<String> {
    let mut names = std::fs::read_dir(&*ROOT_DATA_DIR)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with("cove."))
        .collect::<Vec<_>>();
    names.sort_unstable();
    names
}

fn assert_only_a_fresh_database() {
    assert_eq!(main_database_files(), [UNRELATED, LIVE]);
    assert_eq!(signet_wallet_ids(), []);
}

/// First two launches of a case: a wallet is imported, then its database is saved while closed
fn save_old_database(phase: usize) {
    if phase == 0 {
        return launched(async {
            import_on_signet(1);
            std::fs::write(ROOT_DATA_DIR.join(UNRELATED), "").unwrap();
        });
    }

    std::fs::copy(ROOT_DATA_DIR.join(LIVE), old_database()).unwrap();
}

/// A full wipe right after the encryption update must accept the store backups it finds
#[test]
fn a_full_wipe_after_the_encryption_update_removes_the_backups() {
    const TEST: &str =
        concat!(module_path!(), "::a_full_wipe_after_the_encryption_update_removes_the_backups");

    run_case(TEST, &[PhaseEnd::Exit, PhaseEnd::Exit], |phase| {
        launched(async move {
            if phase == 0 {
                write_store_before_encryption(&import_on_signet(1));
                return;
            }

            let [wallet] = signet_wallet_ids().try_into().unwrap();
            assert!(migration_backup(&wallet).exists(), "the update keeps a backup");

            wipe().await.expect("the wipe succeeds");
            assert_eq!(files_of(&wallet), BTreeSet::new());
        });
    });
}

/// The encryption update keeps the unencrypted main database for good when it holds a table the
/// app does not know, so only a wipe ever removes it
#[test]
fn a_full_wipe_removes_the_database_the_encryption_update_preserved() {
    const TEST: &str = concat!(
        module_path!(),
        "::a_full_wipe_removes_the_database_the_encryption_update_preserved"
    );

    run_case(TEST, &[PhaseEnd::Exit], |_| {
        with_platform(async {
            let unknown = redb::TableDefinition::<&str, &str>::new("future_table");
            let old = redb::Database::create(ROOT_DATA_DIR.join("cove.db")).unwrap();
            let write = old.begin_write().unwrap();
            write.open_table(unknown).unwrap().insert("key", "value").unwrap();
            write.commit().unwrap();
            drop(old);

            launch().await;
            assert_eq!(main_database_files(), ["cove.db.preserved", LIVE]);

            wipe().await.expect("the wipe succeeds");
            assert_eq!(main_database_files(), [LIVE]);
        });
    });
}

/// Startup restores a store from its backup when the live store is gone, for a store without a
/// wallet too, so the wipe must remove each backup before its live store
#[test]
fn a_full_wipe_killed_between_store_files_never_brings_a_store_back() {
    const TEST: &str = concat!(
        module_path!(),
        "::a_full_wipe_killed_between_store_files_never_brings_a_store_back"
    );
    // a directory lists files in an order of its own, often by creation, so the stores are
    // created in both orders and there are several of them
    const ORPHANS: usize = 8;

    let saved = ROOT_DATA_DIR.join("saved-store");
    let live = |orphan: usize| sqlite_data_path(&WalletId::from(format!("orphan-{orphan}")));
    let files = |orphan| {
        [SqliteStoreFile::MigrationBackup, SqliteStoreFile::Live]
            .map(|file| file.beside(&live(orphan)))
    };
    let plant = || {
        for orphan in 0..ORPHANS {
            let mut files = files(orphan);
            if orphan % 2 == 0 {
                files.reverse();
            }

            for file in files {
                std::fs::copy(&saved, file).unwrap();
            }
        }
    };
    let name = |path: &Path| path.file_name().unwrap().to_str().unwrap().to_string();

    let phases =
        [PhaseEnd::Exit, PhaseEnd::KillAt("bdk_wallet_sqlite_orphan-0.db"), PhaseEnd::Exit];
    run_case(TEST, &phases, |phase| {
        launched(async {
            match phase {
                0 => export_plaintext_store(&import_on_signet(1), &saved),

                1 => {
                    plant();
                    watch_steps();
                    wipe().await.expect("the wipe succeeds");
                    panic!("this launch is killed in its wipe");
                }

                _ => {
                    assert_eq!(files_of(&WalletId::from("orphan-0".to_string())), BTreeSet::new());

                    plant();
                    watch_steps();
                    wipe().await.expect("the wipe succeeds");

                    let steps = take_steps();
                    for orphan in 0..ORPHANS {
                        let removed = files(orphan).map(|file| {
                            assert!(!file.exists());
                            steps.iter().position(|step| *step == name(&file)).unwrap()
                        });
                        assert!(removed.is_sorted(), "a backup goes before its live store");
                    }
                }
            }
        });
    });
}

#[test]
fn a_full_wipe_leaves_no_copy_of_the_main_database() {
    const TEST: &str = concat!(module_path!(), "::a_full_wipe_leaves_no_copy_of_the_main_database");

    run_case(TEST, &[PhaseEnd::Exit; 4], |phase| match phase {
        0 | 1 => save_old_database(phase),

        2 => launched(async {
            plant_old_copies();
            watch_steps();
            wipe().await.expect("the wipe succeeds");

            let mut steps = take_steps();
            steps.retain(|step| step.starts_with("cove."));
            assert_eq!(steps, [COPIES.as_slice(), &[LIVE]].concat());
            assert_only_a_fresh_database();
        }),

        _ => launched(async { assert_only_a_fresh_database() }),
    });
}

/// Startup makes an old copy the main database when there is no live one, and turns some copies
/// back into `cove.db` when that is gone, so a wipe that stops between two files must leave
/// nothing startup would use to undo it
#[test]
fn a_full_wipe_killed_after_any_database_file_never_brings_the_old_one_back() {
    const TEST: &str = concat!(
        module_path!(),
        "::a_full_wipe_killed_after_any_database_file_never_brings_the_old_one_back"
    );

    // the live file comes first here because losing it is what lets a copy back in
    let kills = [&[LIVE], COPIES.as_slice()].concat();
    let kills = kills.into_iter().map(PhaseEnd::KillAt).collect::<Vec<_>>();
    let phases = [&[PhaseEnd::Exit; 2], kills.as_slice(), &[PhaseEnd::Exit]].concat();
    let last = phases.len() - 1;

    run_case(TEST, &phases, |phase| {
        if phase < 2 {
            return save_old_database(phase);
        }

        launched(async move {
            if phase > 2 {
                assert_eq!(signet_wallet_ids(), [], "the old database must not come back");

                // phase 2 was killed after the live file, so it had removed every copy
                let removed = if phase == 3 { &COPIES } else { &COPIES[..phase - 3] };
                let files = main_database_files();
                let back = removed.iter().filter(|name| files.iter().any(|file| file == *name));
                assert_eq!(back.collect::<Vec<_>>(), [&""; 0], "a removed copy must stay removed");
            }

            plant_old_copies();
            if phase < last {
                watch_steps();
            }

            wipe().await.expect("the wipe succeeds");
            assert_eq!(phase, last, "every earlier launch is killed in its wipe");
            assert_only_a_fresh_database();
        });
    });
}

/// The reset offered when the database key is lost deletes the same files before startup runs
#[test]
fn a_reset_after_a_lost_key_does_not_bring_an_old_database_back() {
    const TEST: &str =
        concat!(module_path!(), "::a_reset_after_a_lost_key_does_not_bring_an_old_database_back");

    run_case(TEST, &[PhaseEnd::Exit; 3], |phase| {
        if phase < 2 {
            return save_old_database(phase);
        }

        with_platform(async {
            plant_old_copies();
            let reset = std::thread::spawn(reset_local_data_for_catastrophic_recovery);
            tokio::task::spawn_blocking(|| reset.join().unwrap()).await.unwrap().unwrap();
            assert_eq!(main_database_files(), [UNRELATED]);

            launch().await;
            assert_only_a_fresh_database();
        });
    });
}
