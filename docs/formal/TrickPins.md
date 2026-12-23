# Decoy and wipe data PINs

The database holds a one-way verifier for the decoy PIN and for the wipe
data PIN, made with the same Argon2id settings as the app PIN and a new salt
each time. Older builds saved both PINs as typed. The first launch replaces
those values.

[TrickPins.tla](TrickPins.tla) checks that replacement and the PIN a lock
screen answer comes from. The model is finite and separate from the app. It
states the rules. It does not prove that the Rust code follows them, or
anything about Argon2id or redb. Rust tests check the same rules in the
shipped code.

## The replacement

1. A launch reads both saved values. With nothing to replace, it stops here
   and writes nothing.
2. It hashes each PIN that is still as typed. No transaction is open yet.
3. One transaction writes every verifier over its old value and commits.

A stop before the commit leaves both PINs as they were, and the next launch
starts again. If a read, a hash or a write fails, the app opens the database
again and goes on. The PINs keep working as typed until a launch finishes.
Opening it again matters because redb refuses every read after one failure,
and the app PIN is read from the same database.

A saved value is a verifier, a PIN of digits only, or damaged. A verifier
cut short is damaged too, and so is a cut short app PIN hash. A damaged
value matches no PIN. Its setting still shows as on, so it can be turned
off, and no new PIN is saved while one is there, because it could be the
same PIN.

An unlock always checks the app PIN, the decoy PIN and the wipe data PIN,
whichever matches, so every answer costs the same number of hashes.

## Rules

| Invariant | Meaning |
|---|---|
| `PinsKept` | A PIN that was set stays set, through every stop and failure |
| `OwnPin` | Each saved value belongs to the PIN chosen for that kind |
| `TidyMeansHashed` | After a launch that finished, no PIN is saved as typed |
| `NeverShut` | A failed replacement never keeps the app from opening |
| `SameAnswer` | A typed PIN gets the decoy, wipe or wrong answer it got when the PINs were saved as typed. A damaged PIN matches nothing |
| `SameCost` | Every answer costs one hash for the app PIN and one for each hashed PIN |
| `NoBlindPin` | No new PIN is accepted while a saved one can't be read |

## Reproduce the model checks

Use WarpSpec 0.5.0 from revision
`aae97c11862f563dbc66e7d2477f34aa0a60fef9`. The script needs `jq` and
GNU `timeout` (`brew install coreutils` on macOS). It runs on the CPU with
a new cache and a 90 second limit for each check.

```sh
cargo install --locked --git https://github.com/praveenperera/warpspec \
    --rev aae97c11862f563dbc66e7d2477f34aa0a60fef9 --root ~/warpspec warpspec
WARPSPEC=~/warpspec/bin/warpspec docs/formal/check-trick-pins.sh
```

The [workflow](../../.github/workflows/trick-pins.yml) runs the script when
the model or the script changes. A change to the app is checked by the app
tests below.

`TrickPins` must exit 0. It generates 128,101 states, 15,891 of them
distinct, to depth 19. Each `Before` configuration breaks one rule and must
exit 12 on every invariant below. The script then checks the same
configuration without those invariants and expects exit 0, so the control
breaks nothing else.

| Configuration | Broken rule | Fails |
|---|---|---|
| TrickPinsPlainBefore | PINs saved as typed are never replaced | `TidyMeansHashed` |
| TrickPinsRemoveBefore | The old values are removed in a transaction of their own | `PinsKept` |
| TrickPinsSwapBefore | Each verifier is written under the other key | `OwnPin`, `SameAnswer` |
| TrickPinsDropBefore | A failure clears the PINs | `PinsKept` |
| TrickPinsShutBefore | A failure keeps the database closed | `NeverShut` |
| TrickPinsDamageBefore | A damaged PIN counts as unset | `NoBlindPin` |
| TrickPinsTimeBefore | An unlock stops at the first PIN that matches | `SameCost` |
| TrickPinsTextBefore | A verifier is compared as text | `SameAnswer` |

Each `Witness` configuration keeps every rule and claims that some case
never happens. It must exit 12, which shows that the case can happen.

| Configuration | Case |
|---|---|
| TrickPinsKillWitness | Both PINs are replaced after an earlier launch was stopped |
| TrickPinsFailureWitness | Both PINs are replaced after an earlier launch failed |
| TrickPinsPlainWitness | A PIN still saved as typed answers after a failure |
| TrickPinsDecoyWitness | A replaced decoy PIN opens the decoy wallets |
| TrickPinsWipeWitness | A replaced wipe data PIN wipes |
| TrickPinsDamageWitness | A new PIN is refused while a saved one is damaged |

## App tests

| App behavior | Test |
|---|---|
| The first launch replaces both PINs, and set and change save only verifiers | `trick_pins_are_saved_one_way_from_the_first_launch` |
| A process killed at any step loses no PIN, and the next launch finishes | `a_kill_at_any_step_loses_no_trick_pin` |
| A storage failure at any operation loses no PIN and leaves the database readable | `a_storage_failure_at_any_point_keeps_both_pins_until_a_launch_finishes` |
| A hashing failure loses no PIN | `a_hashing_failure_keeps_both_pins_as_they_were` |
| Every unlock answer and notice matches the ones for PINs saved as typed | `every_unlock_answers_as_it_did_for_plain_pins` |
| Every new PIN is refused or saved as before | `every_new_pin_is_refused_or_saved_as_it_was_for_plain_pins` |
| Every answer checks as many hashes | `every_answer_checks_as_many_hashes` |
| A damaged value never acts and never passes for unset | `a_damaged_trick_pin_never_acts_and_never_passes_for_unset` |
| A replaced wipe data PIN still wipes | `a_replaced_wipe_data_pin_still_wipes` |
| The text of a verifier is not a PIN | `a_verifier_is_never_a_pin` |
| No typed PIN stays in unused space, one turned off earlier included | `no_typed_pin_is_left_in_the_unused_space` |
| Only a new database skips clearing, and a PIN typed into it later is still cleared | `a_new_database_is_only_recorded_as_cleared`, `a_database_with_any_table_is_cleared`, `a_pin_typed_into_a_new_database_is_cleared_too` |
| The encryption update leaves no typed PIN in any file | `the_encryption_update_leaves_no_typed_pin_in_any_file` |
| A process killed while a file is cleared changes no other data, and the next launch finishes | `a_kill_while_the_main_database_is_cleared_changes_nothing_else`, `a_kill_while_a_kept_file_is_cleared_changes_nothing_else` |
| A storage failure or a full disk while clearing changes no data | `a_storage_failure_at_any_point_changes_no_data`, `a_storage_failure_at_any_point_changes_no_other_data`, `a_full_disk_only_puts_clearing_off` |
| Clearing never takes the disk room the app needs | `a_nearly_full_disk_never_keeps_the_app_from_working`, `a_disk_that_fills_up_while_clearing_leaves_the_app_working`, `a_kept_file_waits_for_room` |
| A run that stopped halfway doesn't keep the room it filled | `a_nearly_full_disk_does_not_keep_the_filler`, `a_stopped_kept_file_gives_the_filler_back_with_little_room` |
| A kept file loses only its typed PINs, and a damaged one is left as it is | `every_kept_file_is_cleared_and_keeps_all_other_data`, `a_damaged_kept_file_is_left_exactly_as_it_is`, `a_file_something_else_left_open_is_never_written_to` |

They are in [`trick_pin_tests`](../../rust/src/manager/auth_manager/trick_pin_tests.rs)
and [`trick_pins`](../../rust/src/database/trick_pins.rs). Run
them with `cargo nextest run -p cove --lib -E 'test(trick_pin)'` from
`rust/`.

## Limits

* The rules cover live values. The app also clears the copies redb leaves in
  unused pages, which the model does not cover. See
  [copies in unused space](../redb.md#copies-in-unused-space).
* Clearing overwrites what redb can address. Flash storage can keep the old
  contents of a block, and a device backup made earlier keeps its own copy.
* If someone goes back to an older build, changes or turns off a trick PIN
  there, and updates again with no typed PIN saved, a copy can stay in unused
  space until redb reuses the page.
* The database also records the wallet mode, so an opened database still
  shows that decoy mode was used.
* A PIN has six digits, so a verifier slows a search for the PIN and does not
  rule one out. The same holds for the app PIN.
* A verifier whose characters changed but which is still complete can't be
  told from the verifier of another PIN.
* `SameCost` counts hashes. It does not measure time, and opening the decoy
  wallets or wiping does work of its own after the answer.
* The kill test stops the process, not the phone. The storage failure test
  uses a backend in memory.
