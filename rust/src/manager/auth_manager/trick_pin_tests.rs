//! What the saved decoy and wipe data PINs do across app launches
//!
//! Every launch is its own process and starts storage with the production
//! [`bootstrap`](crate::bootstrap::bootstrap). Every PIN is synthetic

use std::{
    path::Path,
    sync::{Arc, LazyLock},
};

use cove_common::consts::ROOT_DATA_DIR;
use cove_device::keychain::Keychain;
use redb::TableHandle as _;

use super::{
    AuthManagerError, DuplicateTrickPin, NewPinError, RustAuthManager, TrickPinError, UnlockPin,
    test_support::{AuthTypeGuard, PinGuard},
};
use crate::{
    app::FfiApp,
    auth::{
        AuthType,
        test_support::{verifications, with_failing_hashes},
        trick_pin::{PinHash, SavedPin, TrickPin},
    },
    database::{
        Database, database_location, encrypted_backend,
        encrypted_backend::test_support::decrypted_file,
        global_config::{
            GlobalConfigKey, TABLE,
            test_support::{hash_plain_pins, live_values, write_raw},
        },
        trick_pins::{
            leftovers::FILLER_TABLE,
            test_support::{EarlyTable, early_file, early_file_rows, table_names, typed_pins},
        },
    },
    manager::cloud_backup_manager::harness::{HarnessKeychain, PhaseEnd, child_root, run_case},
    test_support::shared_mock_keychain,
};

const APP: &str = "111111";
const DECOY: &str = "222222";
const WIPE: &str = "333333";
const OTHER: &str = "444444";

/// Starts the app's storage the way the platforms do and hands over its auth manager
fn launch() -> Arc<RustAuthManager> {
    assert!(child_root().is_some(), "launches run in a child process");
    crate::database::test_support::init_test_database();
    crate::test_support::init_test_keychain();

    start()
}

/// Starts the app's storage as [`launch`] does, with the encryption update of the main database
///
/// The test build starts every process with a fixed key and storage marked as set up, which skips
/// the update. This takes both back and keeps the key in a keychain that outlives the process
fn launch_with_encryption_update() -> Arc<RustAuthManager> {
    encrypted_backend::tests::forget_encryption_key();
    crate::bootstrap::reset_bootstrap_for_restore();
    crate::database::test_support::init_test_database();

    let file = child_root().expect("launches run in a child process").join("keychain.json");
    let keychain = HarnessKeychain::load(shared_mock_keychain().clone(), file);
    let _ = Keychain::new(Box::new(keychain));

    start()
}

fn start() -> Arc<RustAuthManager> {
    crate::test_support::init_test_device();
    crate::test_support::ensure_tokio_runtime();

    let warning =
        cove_tokio::task::block_on(crate::bootstrap::bootstrap()).expect("the app starts");
    assert_eq!(warning, None);

    RustAuthManager::new()
}

/// Saves both trick PINs the way builds before hashing did
fn save_as_older_build() {
    let config = &Database::global().global_config;
    write_raw(config, GlobalConfigKey::DecoyPin, DECOY);
    write_raw(config, GlobalConfigKey::WipeDataPin, WIPE);
}

fn saved(key: GlobalConfigKey) -> String {
    Database::global().global_config.get(key).unwrap().expect("the PIN is still saved")
}

/// Asserts that no live setting holds one of `pins`
fn assert_unreadable(pins: &[&str]) {
    for value in live_values(&Database::global().global_config) {
        for pin in pins {
            assert!(!value.contains(pin), "a live setting holds the PIN {pin}");
        }
    }
}

fn assert_answers(manager: &RustAuthManager, decoy: &str, wipe: &str) {
    for (typed, answer) in [
        (APP, UnlockPin::App),
        (decoy, UnlockPin::Decoy),
        (wipe, UnlockPin::WipeData),
        (OTHER, UnlockPin::Wrong),
        ("", UnlockPin::Wrong),
    ] {
        assert_eq!(manager.resolve_unlock_pin(typed.into()), answer, "typing {typed:?}");
    }
}

/// The first launch of this version leaves no readable trick PIN, nor does setting a new one, and
/// each PIN keeps opening what it opened
#[test]
fn trick_pins_are_saved_one_way_from_the_first_launch() {
    const TEST: &str =
        concat!(module_path!(), "::trick_pins_are_saved_one_way_from_the_first_launch");

    run_case(TEST, &[PhaseEnd::Exit; 4], |phase| {
        let manager = launch();
        match phase {
            0 => {
                manager.set_pin(APP.into()).unwrap();
                save_as_older_build();
            }

            1 => {
                assert_unreadable(&[DECOY, WIPE]);
                assert!(manager.is_decoy_pin_enabled() && manager.is_wipe_data_pin_enabled());
                assert_answers(&manager, DECOY, WIPE);
            }

            2 => {
                manager.delete_decoy_pin();
                manager.delete_wipe_data_pin();
                manager.set_decoy_pin("555555".into()).unwrap();
                manager.set_wipe_data_pin("666666".into()).unwrap();
                assert_unreadable(&[DECOY, WIPE, "555555", "666666"]);
                assert_answers(&manager, "555555", "666666");
            }

            _ => {
                assert_unreadable(&[DECOY, WIPE, "555555", "666666"]);
                assert_ne!(saved(GlobalConfigKey::DecoyPin), saved(GlobalConfigKey::WipeDataPin));
                assert_answers(&manager, "555555", "666666");
            }
        }
    });
}

/// Every step the replacement takes, in order
const STEPS: [&str; 5] = ["PINs read", "PINs hashed", "decoy_pin", "wipe_data_pin", "PINs saved"];

/// Whether each trick PIN is hashed on disk, read before the app starts and could change it
fn hashed_on_disk() -> [bool; 2] {
    crate::database::test_support::init_test_database();
    let db = encrypted_backend::open_or_create_database(&database_location()).unwrap();
    let table = db.begin_read().unwrap().open_table(TABLE).unwrap();

    [("decoy_pin", DECOY), ("wipe_data_pin", WIPE)].map(|(key, pin)| {
        let value = table.get(key).unwrap().expect("the PIN is still saved").value();
        let saved = SavedPin::parse(&value).expect("the PIN is still set");
        assert_eq!(saved.matches(pin), Ok(true), "{key} stopped working");

        matches!(saved, SavedPin::Hashed(_))
    })
}

/// The launch that replaces the PINs is killed after each of its steps. What it leaves must be
/// both old values or both new ones, and the next launch must finish with every answer unchanged
#[test]
fn a_kill_at_any_step_loses_no_trick_pin() {
    const TEST: &str = concat!(module_path!(), "::a_kill_at_any_step_loses_no_trick_pin");

    let kills = STEPS.map(|step| [PhaseEnd::KillAt(step), PhaseEnd::Exit]);
    let phases = [&[PhaseEnd::Exit], kills.as_flattened()].concat();

    run_case(TEST, &phases, |phase| {
        if phase == 0 {
            launch().set_pin(APP.into()).unwrap();
            save_as_older_build();
            return;
        }

        if phase % 2 == 1 {
            launch();
            unreachable!("the launch is killed while it replaces the PINs");
        }

        let killed_after = STEPS[phase / 2 - 1];
        assert_eq!(hashed_on_disk(), [killed_after == "PINs saved"; 2], "after {killed_after}");

        let manager = launch();
        assert_unreadable(&[DECOY, WIPE]);
        assert_answers(&manager, DECOY, WIPE);
        save_as_older_build();
    });
}

/// Asserts that no file of the app holds a typed trick PIN, not even in space it no longer uses
fn assert_no_typed_copies() {
    let mut folders = vec![ROOT_DATA_DIR.clone()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
                continue;
            }

            let bytes = std::fs::read(&path).unwrap();
            assert_eq!(typed_pins(&bytes), [0; 3], "{}", path.display());
        }
    }

    assert_eq!(typed_pins(&decrypted_file(&database_location())), [0; 3], "the main database");
}

/// The rows of a kept file, read from a copy so that opening it doesn't repair the file itself
fn kept_rows(path: &Path) -> Vec<EarlyTable> {
    let copy = tempfile::NamedTempFile::new().unwrap();
    std::fs::copy(path, copy.path()).unwrap();

    early_file_rows(copy.path())
}

/// The first launch after an unencrypted build encrypts the database, keeps the old file for a
/// table it can't move, and leaves a typed PIN in neither
#[test]
fn the_encryption_update_leaves_no_typed_pin_in_any_file() {
    const TEST: &str =
        concat!(module_path!(), "::the_encryption_update_leaves_no_typed_pin_in_any_file");

    run_case(TEST, &[PhaseEnd::Exit; 2], |phase| {
        let old = ROOT_DATA_DIR.join("cove.db");
        let kept = ROOT_DATA_DIR.join("cove.db.preserved");
        let finished = ROOT_DATA_DIR.join("finished");

        if phase == 0 {
            early_file(&old, 9);
            assert_ne!(typed_pins(&std::fs::read(&old).unwrap()), [0; 3]);
            let before = kept_rows(&old);

            let manager = launch_with_encryption_update();
            assert_no_typed_copies();
            assert!(!old.exists());
            assert_eq!(kept_rows(&kept), before);
            assert_eq!(manager.resolve_unlock_pin(DECOY.into()), UnlockPin::Decoy);
            assert_eq!(manager.resolve_unlock_pin(WIPE.into()), UnlockPin::WipeData);

            std::fs::copy(&kept, finished).unwrap();
            return;
        }

        let manager = launch_with_encryption_update();
        assert!(std::fs::read(&kept).unwrap() == std::fs::read(finished).unwrap());
        assert_eq!(manager.resolve_unlock_pin(DECOY.into()), UnlockPin::Decoy);
    });
}

/// The launch that clears the main database is killed after each of its two commits. The next one
/// must finish with every answer unchanged
#[test]
fn a_kill_while_the_main_database_is_cleared_changes_nothing_else() {
    const TEST: &str =
        concat!(module_path!(), "::a_kill_while_the_main_database_is_cleared_changes_nothing_else");
    const STEPS: [&str; 2] = ["unused space overwritten", "unused space given back"];

    let kills = STEPS.map(|step| [PhaseEnd::KillAt(step), PhaseEnd::Exit]);
    let phases = [&[PhaseEnd::Exit], kills.as_flattened()].concat();

    run_case(TEST, &phases, |phase| {
        if phase > 0 && phase % 2 == 0 {
            assert_eq!(hashed_on_disk(), [true; 2]);
        }

        let manager = launch();
        assert!(phase % 2 == 0, "the launch is killed while it clears the database");
        if phase == 0 {
            manager.set_pin(APP.into()).unwrap();
        } else {
            assert_answers(&manager, DECOY, WIPE);
            assert_no_typed_copies();
        }

        save_as_older_build();
    });
}

/// The launch that clears a kept file is killed at each step. The file keeps all other data, and
/// the next launch finishes
#[test]
fn a_kill_while_a_kept_file_is_cleared_changes_nothing_else() {
    const TEST: &str =
        concat!(module_path!(), "::a_kill_while_a_kept_file_is_cleared_changes_nothing_else");
    const STEPS: [&str; 5] = [
        "kept file started",
        "PINs saved",
        "unused space overwritten",
        "unused space given back",
        "kept file finished",
    ];

    let kills = STEPS.map(|step| [PhaseEnd::KillAt(step), PhaseEnd::Exit]);
    let phases = [&[PhaseEnd::Exit], kills.as_flattened()].concat();

    run_case(TEST, &phases, |phase| {
        // the first launch clears the main database, so every kill hits the kept file
        if phase == 0 {
            launch();
            return;
        }

        let step = (phase - 1) / 2;
        let kept = ROOT_DATA_DIR.join(format!("cove.db.preserved.{step}"));
        if phase % 2 == 1 {
            early_file(&kept, step);
            launch();
            unreachable!("the launch is killed while it clears the kept file");
        }

        let original = tempfile::NamedTempFile::new().unwrap();
        std::fs::remove_file(original.path()).unwrap();
        early_file(original.path(), step);
        let before = early_file_rows(original.path());
        assert_eq!(kept_rows(&kept), before, "killed at {}", STEPS[step]);

        launch();
        assert_eq!(kept_rows(&kept), before, "after {}", STEPS[step]);
        assert_no_typed_copies();

        let tables = table_names(&redb::Database::open(&kept).unwrap());
        assert!(!tables.contains(&FILLER_TABLE.name().to_string()), "after {}", STEPS[step]);
    });
}

/// redb ends the released app on a few kinds of damage, so a file whose launches keep stopping is
/// left as it is instead of ending every launch
#[test]
fn a_kept_file_that_ends_launches_is_left_alone() {
    const TEST: &str = concat!(module_path!(), "::a_kept_file_that_ends_launches_is_left_alone");

    let killed = PhaseEnd::KillAt("kept file started");
    run_case(TEST, &[killed, killed, killed, PhaseEnd::Exit], |phase| {
        let kept = ROOT_DATA_DIR.join("cove.db.preserved");
        if phase == 0 {
            early_file(&kept, 1);
        }

        let before = std::fs::read(&kept).unwrap();
        let manager = launch();
        assert_eq!(phase, 3, "the launch is killed when it starts on the kept file");
        assert!(std::fs::read(&kept).unwrap() == before);

        manager.set_pin(APP.into()).unwrap();
        assert_eq!(manager.resolve_unlock_pin(APP.into()), UnlockPin::App);
    });
}

/// A wipe data PIN an older build saved still wipes, and leaves no PIN behind
#[test]
fn a_replaced_wipe_data_pin_still_wipes() {
    const TEST: &str = concat!(module_path!(), "::a_replaced_wipe_data_pin_still_wipes");

    run_case(TEST, &[PhaseEnd::Exit; 3], |phase| {
        let manager = launch();
        match phase {
            0 => {
                manager.set_pin(APP.into()).unwrap();
                save_as_older_build();
            }

            1 => {
                assert_unreadable(&[DECOY, WIPE]);
                assert_eq!(manager.resolve_unlock_pin(WIPE.into()), UnlockPin::WipeData);

                let wiped = FfiApp::global().dangerous_wipe_all_data().expect("the wipe finishes");
                assert_eq!(wiped.auth.auth_type, AuthType::None);
                assert!(!wiped.auth.is_decoy_pin_enabled && !wiped.auth.is_wipe_data_pin_enabled);
            }

            _ => {
                assert_eq!(manager.auth_type(), AuthType::None);
                assert!(!manager.is_decoy_pin_enabled() && !manager.is_wipe_data_pin_enabled());
                for pin in [APP, DECOY, WIPE] {
                    assert_eq!(manager.resolve_unlock_pin(pin.into()), UnlockPin::Wrong);
                }
            }
        }
    });
}

/// How the trick PINs are saved
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// By an older build, with their replacement still to come
    AsTyped,
    /// Replaced by the production code
    Replaced,
}

/// The PINs that are set, and what builds that compared trick PINs as text did with them
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pins {
    app: Option<&'static str>,
    decoy: Option<&'static str>,
    wipe: Option<&'static str>,
}

impl Pins {
    /// Every way three PINs can be set or equal, up to swapping digits
    fn every_combination() -> impl Iterator<Item = Self> {
        [None, Some(APP)].into_iter().flat_map(|app| {
            [None, Some(APP), Some(DECOY)].into_iter().flat_map(move |decoy| {
                [None, Some(APP), Some(DECOY), Some(WIPE)].into_iter().map(move |wipe| Self {
                    app,
                    decoy,
                    wipe,
                })
            })
        })
    }

    fn save(self, form: Form) {
        static APP_HASH: LazyLock<PinHash> = LazyLock::new(|| PinHash::new(APP).unwrap());

        let config = &Database::global().global_config;
        config.set_trick_pin_notice(None).unwrap();
        config.set_auth_type(AuthType::Pin).unwrap();

        match self.app {
            Some(APP) => config.set_hashed_pin_code(APP_HASH.as_str().into()).unwrap(),
            Some(other) => panic!("no combination has the app PIN {other}"),
            None => config.delete_hashed_pin_code().unwrap(),
        }

        for (key, pin) in
            [(GlobalConfigKey::DecoyPin, self.decoy), (GlobalConfigKey::WipeDataPin, self.wipe)]
        {
            match pin {
                Some(pin) => write_raw(config, key, pin),
                None => config.delete(key).unwrap(),
            }
        }

        if form == Form::Replaced {
            hash_plain_pins(config);
            for key in [GlobalConfigKey::DecoyPin, GlobalConfigKey::WipeDataPin] {
                let value = config.get(key).unwrap();
                assert!(value.is_none_or(|value| value.starts_with("$argon2id$")));
            }
        }
    }

    fn unlock(&mut self, typed: &str) -> (UnlockPin, Option<DuplicateTrickPin>) {
        let is = |pin: Option<&str>| pin == Some(typed);
        if is(self.app) {
            let turned_off = DuplicateTrickPin::from_flags(is(self.decoy), is(self.wipe));
            self.decoy = self.decoy.filter(|pin| *pin != typed);
            self.wipe = self.wipe.filter(|pin| *pin != typed);
            return (UnlockPin::App, turned_off);
        }

        let answer = if is(self.decoy) {
            UnlockPin::Decoy
        } else if is(self.wipe) {
            UnlockPin::WipeData
        } else {
            UnlockPin::Wrong
        };

        (answer, None)
    }

    fn trick_pin_refusal(self, typed: &str) -> Option<TrickPinError> {
        if self.app == Some(typed) {
            return Some(TrickPinError::SameAsCurrentPin);
        }

        [self.decoy, self.wipe].contains(&Some(typed)).then_some(TrickPinError::SameAsAnotherPin)
    }

    fn set_decoy(&mut self, typed: &'static str) -> Result<(), AuthManagerError> {
        self.trick_pin_refusal(typed)
            .map_or(Ok(()), |error| Err(AuthManagerError::DecoySet(error)))?;
        self.decoy = Some(typed);
        Ok(())
    }

    fn set_wipe(&mut self, typed: &'static str) -> Result<(), AuthManagerError> {
        self.trick_pin_refusal(typed)
            .map_or(Ok(()), |error| Err(AuthManagerError::WipeDataSet(error)))?;
        self.wipe = Some(typed);
        Ok(())
    }

    fn set_app(&mut self, typed: &'static str) -> Result<(), AuthManagerError> {
        if self.wipe == Some(typed) {
            return Err(AuthManagerError::PinSet(NewPinError::SameAsWipeDataPin));
        }

        if self.decoy == Some(typed) {
            return Err(AuthManagerError::PinSet(NewPinError::SameAsDecoyPin));
        }

        self.app = Some(typed);
        Ok(())
    }

    /// Types `typed` at the lock and compares everything the user can tell afterward
    fn assert_unlocks_alike(mut self, manager: &RustAuthManager, typed: &str, case: &str) {
        let (answer, notice) = self.unlock(typed);

        assert_eq!(manager.resolve_unlock_pin(typed.into()), answer, "{case}");
        assert_eq!(manager.trick_pin_notice(), notice, "{case}");
        assert_eq!(manager.is_decoy_pin_enabled(), self.decoy.is_some(), "{case}");
        assert_eq!(manager.is_wipe_data_pin_enabled(), self.wipe.is_some(), "{case}");
    }
}

/// The settings a combination was saved as, to start every PIN typed into it from the same state
struct Snapshot([(GlobalConfigKey, Option<String>); 3]);

impl Snapshot {
    fn save(pins: Pins, form: Form) -> Self {
        pins.save(form);
        let config = &Database::global().global_config;

        Self(
            [
                GlobalConfigKey::HashedPinCode,
                GlobalConfigKey::DecoyPin,
                GlobalConfigKey::WipeDataPin,
            ]
            .map(|key| (key, config.get(key).unwrap())),
        )
    }

    fn restore(&self) {
        let config = &Database::global().global_config;
        config.set_trick_pin_notice(None).unwrap();
        for (key, value) in &self.0 {
            match value {
                Some(value) => write_raw(config, *key, value),
                None => config.delete(*key).unwrap(),
            }
        }
    }
}

/// An auth manager in this process, and guards that put the PIN settings back for the next test
fn local_manager() -> (Arc<RustAuthManager>, (AuthTypeGuard, PinGuard)) {
    crate::database::test_support::init_test_database();
    crate::test_support::init_test_keychain();
    let saved = (AuthTypeGuard::set(AuthType::Pin), PinGuard::capture());

    (RustAuthManager::new(), saved)
}

/// Typing any PIN answers, turns off and tells what it did when trick PINs were text, whether or
/// not they are replaced yet
#[test]
fn every_unlock_answers_as_it_did_for_plain_pins() {
    let _lock = crate::test_support::global_state_test_lock().blocking_lock();
    let (manager, _saved) = local_manager();
    let mut answers = Vec::new();

    for form in [Form::AsTyped, Form::Replaced] {
        for pins in Pins::every_combination() {
            let snapshot = Snapshot::save(pins, form);
            for typed in [APP, DECOY, WIPE, OTHER, ""] {
                snapshot.restore();
                pins.assert_unlocks_alike(&manager, typed, &format!("{form:?} {pins:?} {typed:?}"));
                answers.push(Pins::unlock(&mut { pins }, typed));
            }
        }
    }

    assert_eq!(answers.len(), 240);
    for answer in [UnlockPin::App, UnlockPin::Decoy, UnlockPin::WipeData, UnlockPin::Wrong] {
        assert!(answers.iter().any(|(given, _)| *given == answer), "{answer:?} never came up");
    }
}

/// Setting any PIN is allowed or refused for the same reason as when trick PINs were text, and the
/// new PIN then unlocks alike
#[test]
fn every_new_pin_is_refused_or_saved_as_it_was_for_plain_pins() {
    type SetPin = fn(&RustAuthManager, String) -> Result<(), AuthManagerError>;
    type SetPlain = fn(&mut Pins, &'static str) -> Result<(), AuthManagerError>;
    const SETTERS: [(SetPin, SetPlain); 3] = [
        (RustAuthManager::set_decoy_pin, Pins::set_decoy),
        (RustAuthManager::set_wipe_data_pin, Pins::set_wipe),
        (RustAuthManager::set_pin, Pins::set_app),
    ];

    let _lock = crate::test_support::global_state_test_lock().blocking_lock();
    let (manager, _saved) = local_manager();
    let mut refused = 0;

    for pins in Pins::every_combination().filter(|pins| pins.app.is_some()) {
        let snapshot = Snapshot::save(pins, Form::Replaced);
        for typed in [APP, DECOY, WIPE, OTHER] {
            for (index, (set, set_plain)) in SETTERS.into_iter().enumerate() {
                let case = format!("{pins:?} setter {index} {typed:?}");
                let mut expected = pins;
                let outcome = set_plain(&mut expected, typed);
                refused += usize::from(outcome.is_err());

                snapshot.restore();
                assert_eq!(set(&manager, typed.into()), outcome, "{case}");
                expected.assert_unlocks_alike(&manager, typed, &case);
            }
        }
    }

    assert!((1..144).contains(&refused), "{refused} of 144 refused");
}

/// A trick PIN's check costs a hash, so an answer that skipped one would come back sooner
#[test]
fn every_answer_checks_as_many_hashes() {
    let _lock = crate::test_support::global_state_test_lock().blocking_lock();
    let (manager, _saved) = local_manager();
    Pins { app: Some(APP), decoy: Some(DECOY), wipe: Some(WIPE) }.save(Form::Replaced);

    for typed in [APP, DECOY, WIPE, OTHER] {
        let checked = verifications(|| {
            manager.resolve_unlock_pin(typed.into());
        });
        assert_eq!(checked, 3, "typing {typed}");
    }
}

/// The verifier of `pin` cut short inside its output, before it, before its salt and after its name
fn cut_short(pin: &str) -> [String; 4] {
    let hash = PinHash::new(pin).unwrap();
    let hash = hash.as_str();
    let output = hash.rfind('$').unwrap();
    let salt = hash[..output].rfind('$').unwrap();

    [&hash[..hash.len() - 3], &hash[..output], &hash[..salt], "$argon2id$"].map(String::from)
}

/// A saved value that is no PIN stays on and opens nothing, blocks every PIN that might equal it,
/// and goes away when the user turns the PIN off
#[test]
fn a_damaged_trick_pin_never_acts_and_never_passes_for_unset() {
    let _lock = crate::test_support::global_state_test_lock().blocking_lock();
    let (manager, _saved) = local_manager();
    let config = &Database::global().global_config;

    for damage in cut_short(DECOY).iter().map(String::as_str).chain(["22222x"]) {
        for trick_pin in TrickPin::ALL {
            let pins = match trick_pin {
                TrickPin::Decoy => Pins { app: Some(APP), decoy: None, wipe: Some(WIPE) },
                TrickPin::WipeData => Pins { app: Some(APP), decoy: Some(WIPE), wipe: None },
            };
            pins.save(Form::Replaced);
            write_raw(config, trick_pin.into(), damage);
            hash_plain_pins(config);
            assert_eq!(config.get(trick_pin.into()).unwrap().as_deref(), Some(damage));

            let is_set = || match trick_pin {
                TrickPin::Decoy => manager.is_decoy_pin_enabled(),
                TrickPin::WipeData => manager.is_wipe_data_pin_enabled(),
            };
            assert!(is_set());
            for typed in [DECOY, damage, OTHER, ""] {
                assert_eq!(manager.resolve_unlock_pin(typed.into()), UnlockPin::Wrong);
            }
            assert_eq!(manager.resolve_unlock_pin(APP.into()), UnlockPin::App);
            assert!(is_set(), "unlocking turned a damaged PIN off");

            for refused in [
                manager.set_pin(OTHER.into()),
                manager.set_decoy_pin(OTHER.into()),
                manager.set_wipe_data_pin(OTHER.into()),
            ] {
                assert!(matches!(refused, Err(AuthManagerError::PinSave(_))), "{refused:?}");
            }

            config.delete_trick_pin(trick_pin).unwrap();
            assert!(!is_set());
            manager.set_pin(OTHER.into()).unwrap();
        }
    }
}

/// An app PIN that can't be compared could equal the new trick PIN
#[test]
fn a_damaged_app_pin_refuses_new_trick_pins() {
    let _lock = crate::test_support::global_state_test_lock().blocking_lock();
    let (manager, _saved) = local_manager();
    Pins { app: Some(APP), decoy: None, wipe: None }.save(Form::Replaced);
    let config = &Database::global().global_config;

    for damage in cut_short(APP) {
        write_raw(config, GlobalConfigKey::HashedPinCode, &damage);

        for refused in [manager.set_decoy_pin(APP.into()), manager.set_wipe_data_pin(APP.into())] {
            assert!(matches!(refused, Err(AuthManagerError::PinSave(_))), "{damage}: {refused:?}");
        }
        assert!(!manager.is_decoy_pin_enabled() && !manager.is_wipe_data_pin_enabled());
    }
}

/// The verifier is what the database holds, so typing it must not work as the PIN
#[test]
fn a_verifier_is_never_a_pin() {
    let _lock = crate::test_support::global_state_test_lock().blocking_lock();
    let (manager, _saved) = local_manager();
    Pins { app: Some(APP), decoy: Some(DECOY), wipe: Some(WIPE) }.save(Form::Replaced);

    for verifier in [saved(GlobalConfigKey::DecoyPin), saved(GlobalConfigKey::WipeDataPin)] {
        assert_eq!(manager.resolve_unlock_pin(verifier), UnlockPin::Wrong);
    }

    // nor can a PIN be written as text through the general setter
    let config = &Database::global().global_config;
    for key in [GlobalConfigKey::DecoyPin, GlobalConfigKey::WipeDataPin] {
        assert!(config.set(key, OTHER.into()).is_err());
    }
}

#[test]
fn a_new_pin_that_cannot_be_hashed_keeps_the_old_one() {
    let _lock = crate::test_support::global_state_test_lock().blocking_lock();
    let (manager, _saved) = local_manager();
    Pins { app: Some(APP), decoy: Some(DECOY), wipe: Some(WIPE) }.save(Form::Replaced);

    with_failing_hashes(|| {
        assert!(manager.set_decoy_pin(OTHER.into()).is_err());
        assert!(manager.set_wipe_data_pin(OTHER.into()).is_err());
    });

    assert_answers(&manager, DECOY, WIPE);
}
