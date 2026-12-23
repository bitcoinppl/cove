# Recovery key ownership

[RecoveryKey.tla](RecoveryKey.tla) checks that the recovery key on this
device belongs to the active Cloud Backup. The model is finite and separate
from the app. It states the rules. It does not prove that the Rust code
follows them. Rust tests check examples of the same rules in the shipped
code.

## Keys and folders

A backup is a folder in the user's cloud. Its id is derived from the master
key, so each key belongs to one folder. The folder holds a wrapper, which is
the key locked by a passkey. In the model a key and its folder share a
number, and a key belongs to a folder when the two are equal.

Cove v1.3.0 could leave a folder whose wrapper, wallet backups and local key
were all under a key that derives another folder. Such a folder can be read
only with that key. So the model starts from every mix of a missing, matching
or other local key and wrapper, and from a new phone with neither.

## Rules

| Invariant | Meaning |
|---|---|
| `NoNewMismatch` | A local key that isn't the folder's own is the one the device started with |
| `DetailsFollowKey` | A refused key leaves the saved passkey details alone too |
| `FolderKeys` | A folder is only ever given its own key |
| `FolderKept` | The first folder keeps the wrapper it had |
| `VerifiedMatches` | A verified backup has a matching key, folder and wrapper |
| `VerifiedWasRead` | A verified backup had its wallets read. Saving a repaired key isn't enough |
| `WorkingKeyKept` | The user isn't told to replace a backup its local key still opens |

Verify is two steps. The first saves the opened key, if it belongs to the
folder. The second reads the wallets and decides the result. The app can stop
between them. The key then stays repaired and the backup isn't verified.

## Reproduce the model checks

Use WarpSpec 0.5.0 from revision
`aae97c11862f563dbc66e7d2477f34aa0a60fef9`. The script needs `jq` and
GNU `timeout` (`brew install coreutils` on macOS). It runs on the CPU with
a new cache and a 90 second limit for each check.

```sh
cargo install --locked --git https://github.com/praveenperera/warpspec \
    --rev aae97c11862f563dbc66e7d2477f34aa0a60fef9 --root ~/warpspec warpspec
WARPSPEC=~/warpspec/bin/warpspec docs/formal/check-recovery-key.sh
```

The [workflow](../../.github/workflows/recovery-key.yml) runs the script
when the model or the script changes. A change to the app is checked by the
app tests below.

`RecoveryKey` must exit 0. Each `Before` configuration removes one rule and
must exit 12 on the invariant below, which shows that the check can fail.
Each `Witness` configuration keeps every rule and claims that something
legitimate never happens. It must exit 12, which shows that it can.

| Configuration | Generated | Distinct | Depth | Result |
|---|---:|---:|---:|---|
| RecoveryKey | 2136 | 758 | 12 | Pass |
| RecoveryKeyOwnerBefore | 185 | 109 | 3 | `NoNewMismatch` failed. Any opened key is saved |
| RecoveryKeyRebuildBefore | 119 | 79 | 3 | `FolderKeys` failed. A wrapper is rebuilt from any local key |
| RecoveryKeyDetailsBefore | 185 | 109 | 3 | `DetailsFollowKey` failed. Passkey details are saved before the key is checked |
| RecoveryKeyStageBefore | 26 | 26 | 2 | `NoNewMismatch` failed. A reinitialize saves its key before the new folder is ready |
| RecoveryKeyReadBefore | 137 | 85 | 3 | `VerifiedWasRead` failed. A saved repair counts as verified |
| RecoveryKeyAdviceBefore | 197 | 115 | 3 | `WorkingKeyKept` failed. Every mismatch offers a replacement |
| RecoveryKeyRepairedWitness | 284 | 158 | 4 | A key is repaired and the backup verified |
| RecoveryKeyRepairedOnlyWitness | 275 | 153 | 4 | A key is repaired and the wallets can't be read |
| RecoveryKeyStoppedAfterSaveWitness | 276 | 154 | 4 | The app stops after the repair is saved |
| RecoveryKeyRebuiltWitness | 251 | 141 | 4 | A missing wrapper is rebuilt from the folder's own key |
| RecoveryKeyReplacedMismatchWitness | 260 | 145 | 4 | A reinitialize leaves a mismatch for a matching key and folder |
| RecoveryKeyRestoredOwnedWitness | 176 | 104 | 3 | A new phone restores and takes the folder over |
| RecoveryKeyRestoredOnlyWitness | 224 | 128 | 3 | A new phone restores a mismatched folder and stays off |
| RecoveryKeyEnabledAfterRestoreWitness | 978 | 465 | 6 | A new phone restores a mismatched folder, then turns Cloud Backup on in a new one |
| RecoveryKeyRefusedWorkingWitness | 197 | 115 | 3 | A refused key leaves a working local key and a retry |

Counts are from one run. The search stops at a violation, so parallel
scheduling can change the counts of the failing rows.

## App code and tests

`MasterKey::for_namespace` in
[`cove-cspp`](../../rust/crates/cove-cspp/src/master_key.rs) turns an opened
key into a `NamespaceKey` or a `ReadOnlyKey`. A `NamespaceKey` gets its folder
id from the key itself, so no code can pair it with another folder. Key saves
and the restore's activation in
[`keychain.rs`](../../rust/src/manager/cloud_backup_manager/keychain.rs) take
only a `NamespaceKey`, and a save is refused if the keychain holds another
folder. A `ReadOnlyKey` gives out nothing but a `WalletReadKey`, which decrypts
wallet backups and can't encrypt. The app reads with it only through
`FolderReader`, which the write and delete paths don't accept, so using such a
key there doesn't compile.

| App behavior | Test |
|---|---|
| Verify and key recovery save nothing from a key of another backup | `verify_keeps_the_local_key_when_the_cloud_key_belongs_to_another_backup`, `key_recovery_keeps_the_local_key_when_the_cloud_key_belongs_to_another_backup` |
| With neither key the folder's own, none is trusted or uploaded | `verify_trusts_neither_key_when_both_belong_to_other_backups`, `passkey_repair_writes_no_wrapper_for_another_backups_key` |
| A missing or outdated key is repaired, from a wrapper without metadata too | `a_missing_or_stale_local_key_is_repaired_from_the_backups_own_wrapper` |
| A saved repair isn't a verified backup | `a_saved_repair_is_not_a_verified_backup` |
| The write lane refuses another folder's key | `the_write_lane_saves_nothing_with_another_folders_key` |
| In the v1.3.0 state no status claims a backup | `a_new_wallet_does_not_look_backed_up_beside_another_backups_key`, `a_wallet_under_another_backups_key_does_not_look_backed_up`, `an_upload_under_another_backups_key_is_not_confirmed`, `the_launch_check_withdraws_a_verification_made_with_another_backups_key`, `a_pending_confirmation_is_not_verified_with_another_backups_key` |
| Restore brings back the wallets of a mismatched folder and never activates it | `a_new_phone_restores_a_mismatched_folder_and_leaves_backup_off`, `a_restore_activates_only_a_folder_with_its_own_key`, `cloud_only_wallets_of_a_mismatched_folder_restore_without_saving_a_key`, `a_wallet_no_key_opens_reports_why_the_wrapper_was_not_read` |
| A wallet no key here opens can be restored from its row, also after Verify refused the key in the wrapper | `a_wallet_restores_from_its_row_without_a_local_key`, `a_wallet_restores_from_its_row_beside_a_key_that_opens_nothing` in [`recovery_key_tests`](../../rust/src/manager/cloud_backup_manager/harness/recovery_key_tests.rs) |
| The restore report says when the wallets have no Cloud Backup, also when some couldn't be read | `a_new_phone_restores_a_mismatched_folder_and_leaves_backup_off`, `a_partial_restore_of_a_mismatched_folder_still_reports_backup_off` |
| Enable merges the wallets of a mismatched folder and never deletes it | `a_restore_activates_only_a_folder_with_its_own_key` |
| Restore, then Enable killed at each stage and finished, then a restore on another phone, all end with a matching folder | [`recovery_key_tests`](../../rust/src/manager/cloud_backup_manager/harness/recovery_key_tests.rs) |
| Once Verify finds another backup's key in the wrapper, no wallet counts as backed up | `no_wallet_looks_backed_up_beside_another_backups_wrapper` |
| Turning Cloud Backup off and on leaves that state with every wallet | `turning_off_and_on_leaves_a_folder_with_another_backups_wrapper` in [`recovery_key_tests`](../../rust/src/manager/cloud_backup_manager/harness/recovery_key_tests.rs) |
| Reinitialize leaves the mismatched folder, and a failed upload or a killed app makes no mismatch | [`recovery_key_tests`](../../rust/src/manager/cloud_backup_manager/harness/recovery_key_tests.rs) |

Tests without a link are in
[`ops/tests/recovery_key.rs`](../../rust/src/manager/cloud_backup_manager/ops/tests/recovery_key.rs).
They run the real manager, write lane, database and encryption with
synthetic keys and in-memory cloud, keychain and passkey fakes. The v1.3.0
state is a fixture, `leave_folder_with_another_key`, that makes the writes
v1.3.0 made, because current code refuses to. The killed cases stop a real
process and start another on the same data.

## Limits

* The model has one device, two folders, one operation at a time and one
  wrapper per folder. It checks safety, not that work finishes.
* Encryption, key derivation and passkeys are assumed to work. A wrapper
  opens to the key that was put in it.
* Saving the key and its passkey details is one step in the model. In the app
  they are several keychain writes. A failed activation is undone. A repair
  that saves the passkey details and then fails to save the key leaves details
  that open the same folder. No test stops the app between two of these writes.
* Neither the model nor the app decides whether a wallet backup in the right
  folder is older than expected.
* A device whose local key is the folder's own but whose wrapper isn't keeps
  its key, and Verify asks to try again. Cove doesn't rebuild the wrapper. Only
  opening the wrapper with the passkey shows the wrong key, so until a Verify
  does, the wallets still count as backed up. The way out is Turn Off and then
  Enable. Turn Off deletes the folder with its wrapper and every wallet backup in
  it, including those of wallets that aren't on the device. The model doesn't
  cover Turn Off.
