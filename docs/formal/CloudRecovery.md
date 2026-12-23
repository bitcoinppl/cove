# Cloud backup recovery

[CloudRecovery.tla](CloudRecovery.tla) checks that a user keeps a backup they
can restore while Cove replaces, merges or restores one, when the app stops at
any point and when the device is lost. The model is finite and separate from
the app. It states the rules. It does not prove that the Rust code follows
them. The tests below stop the real app instead.

## Commit points

A replacement or a restore writes to stores that share no transaction: each
keychain item, each database commit, each cloud file and each passkey is
saved on its own. The app can stop between any two of them. A write that has
returned is kept.

A cloud file has three states in the model. It does not exist, it is staged
on this device, or it is uploaded. iOS answers an upload once the file is
staged, so only an uploaded file survives the loss of the device.

## Rules

| Invariant | Meaning |
|---|---|
| `BackupInCloud` | One backup has its wrapper and every wallet uploaded, and a passkey in the user's account opens it |
| `KeyOpensBackup` | At rest, the key on this device is the key of the backup it is configured for |
| `BackupIsWritten` | At rest, the configured backup has its wrapper, staged or uploaded |
| `VerifiedIsUploaded` | A backup shown as verified has every file uploaded |
| `ConfirmationCanFinish` | Once the provider has every file, the app has a step left that confirms the backup |

The checker also reports any state that nothing can leave. A verified backup
is the only state the app may stay in.

## Reproduce the model checks

Use WarpSpec 0.5.0 from revision
`aae97c11862f563dbc66e7d2477f34aa0a60fef9`. The script needs `jq` and
GNU `timeout` (`brew install coreutils` on macOS). It runs on the CPU with
a new cache and a 90 second limit for each check.

```sh
cargo install --locked --git https://github.com/praveenperera/warpspec \
    --rev aae97c11862f563dbc66e7d2477f34aa0a60fef9 --root ~/warpspec warpspec
WARPSPEC=~/warpspec/bin/warpspec docs/formal/check-cloud-recovery.sh
```

The [workflow](../../.github/workflows/cloud-recovery.yml) runs the script
when the model or the script changes. A change to the app is checked by the
app tests below, which run with the other Rust tests.

`CloudRecovery` must exit 0. Each `Before` configuration removes one rule and
must exit 12 on the invariant below. The script then checks it again without
that invariant and expects exit 0, so the control breaks nothing else.
`RowsBefore` is the exception. Without its invariant it must exit 11, a
deadlock, because the backup can never be confirmed. Each `Witness`
configuration keeps every rule and claims that some legitimate work never
finishes. It must exit 12, which shows that the work can finish.

| Configuration | Generated | Distinct | Depth | Result |
|---|---:|---:|---:|---|
| CloudRecovery | 7655 | 2748 | 30 | Pass |
| CloudRecoveryPromoteBefore | 558 | 287 | 9 | `BackupIsWritten` failed. The new key becomes active before its files are written |
| CloudRecoveryRollbackBefore | 606 | 302 | 10 | `KeyOpensBackup` failed. A relaunch drops an unfinished promotion instead of rolling it back |
| CloudRecoveryDeleteBefore | 2762 | 1055 | 14 | `BackupInCloud` failed. The old backup is deleted while the new one is only staged |
| CloudRecoveryWrapperBefore | 3872 | 1422 | 16 | `BackupInCloud` failed. The delete waits for the wallets but not for the wrapper |
| CloudRecoveryRowsBefore | 2027 | 797 | 13 | `ConfirmationCanFinish` failed. Upload rows lost in a crash are not rebuilt |
| CloudRecoveryReplacedWitness | 2583 | 978 | 14 | A replacement is verified |
| CloudRecoveryResumedWitness | 2101 | 825 | 13 | A replacement is verified after two crashes |
| CloudRecoveryMergedWitness | 5726 | 2033 | 20 | The old backup is merged and deleted |
| CloudRecoveryRestoredWitness | 468 | 241 | 9 | A lost device's wallets are restored and verified after a crash |

Counts are from one run. The search stops at a violation, so parallel
scheduling can change the counts of the failing rows.

`RowsBefore` describes a fault the app had. The other controls do not.

## App tests

[`interrupted_recovery_tests`](../../rust/src/manager/cloud_backup_manager/harness/interrupted_recovery_tests.rs)
runs the production Cloud Backup manager on a fake provider, keychain and
passkey account kept in files, and on real encrypted databases. Each test
runs a flow, kills its process just before the first durable write, starts a
new process on what is left, and repeats for the second write and so on until
the flow finishes.

| Flow | Test |
|---|---|
| Replacement that registers a passkey | `a_replacement_killed_at_any_write_keeps_the_replaced_backup` |
| Replacement that reuses the passkey | `a_replacement_reusing_the_passkey_killed_at_any_write_keeps_the_replaced_backup` |
| Merge of another backup, which then deletes it | `a_merge_killed_at_any_write_keeps_every_wallet_recoverable` |
| Restore on a new device, restored again | `a_restore_killed_at_any_write_can_be_restored_again` |
| Restore after a reinstall that kept the keychain | `a_restore_on_a_reinstalled_app_killed_at_any_write_can_be_restored_again` |
| Restore on a new device, then Enable | `enable_after_a_restore_killed_at_any_write_keeps_the_backup` |

After each kill the test opens the provider's files itself, with the user's
passkeys and no app code that judges backups, and requires one backup that
holds every seed. `a_backup_missing_any_part_is_not_whole` shows that this
check fails without the wrapper, either wallet or the passkey. The app then
relaunches without asking for a passkey. In every flow but the Enable, the
user finishes, and the active key, the journals, the seeds on the device and
Verify must all agree on one backup. Each test also names the
writes it must have been killed around, in order.

The tests found two faults, both fixed with them:

* An app stopped between saving a replacement and recording its wallet
  uploads could not confirm them. The confirmation stayed pending until it
  expired a day later, and Verify waited for it. The backup itself was whole.
* An app stopped while it created a wallet's database left a file that no
  later launch could open, so the restored wallet could not be backed up.

The staged state is not in these tests, because the fake provider uploads at
once. [`source_delete`](../../rust/src/manager/cloud_backup_manager/ops/tests/source_delete.rs)
checks with staged uploads that a merge keeps the old backup.

## Limits

* The model has two backups, two wallets, two crashes and one lost device. It
  has no other device writing at the same time and no provider error.
* The provider is assumed to replace a file whole, to keep what it reports as
  uploaded, and to report it truthfully. The passkey is assumed to stay in the
  user's account.
* The tests kill a process, which keeps what the system has cached. They do
  not cut power, so they do not check that a write reached the disk.
* A kill lands before a write, never inside one. The files beside the
  databases, such as restore markers and the BDK store, are real but are not
  kill points. The kill that covers a database is before each commit.
* Turning Cloud Backup off, switching Google Drive accounts and deleting a
  local wallet are out of scope.
* The database fix covers files created from now on. A file that an earlier
  version left half-created is still refused, and Cove does not delete it.
* On Android, a wallet that a merge restored but had not uploaded when the app
  stopped waits for Sync Now. iOS uploads it at the next launch. The old
  backup stays until then.
* The provider, keychain and passkey are fakes. No test uses iCloud, Google
  Drive or a platform passkey.
