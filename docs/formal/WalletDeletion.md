# Wallet deletion and restart recovery

[WalletDeletion.tla](WalletDeletion.tla) checks the order in which one wallet
is deleted when a step can fail, the app can be killed at any point, and the
next launch runs startup recovery. The model is finite and separate from the
app. It states the rules. It does not prove that the Rust code follows them.
Rust tests run the shipped deletion and startup code against the same rules.

The model covers what one deletion removes from the device. Cloud backups
have their own lifecycle and are not part of it.

## Rules

| Invariant | Meaning |
|---|---|
| `SuccessMeansGone` | Once a deletion is reported as done, nothing of the wallet is left, and no later launch changes that |
| `LeftoversKeepTheRow` | While anything of the wallet is left, its metadata row is too, so the wallet is still listed and can be deleted again |
| `KeysGoFirst` | The secrets are gone before the store is |
| `NothingComesBack` | Startup recovery never recreates the store of a wallet whose deletion has removed it |
| `OtherWalletUntouched` | A second wallet keeps everything |

The order is keys, encryption backup, store, wallet data, unsigned
transactions, selections, metadata row. A failed or interrupted deletion
stays where it stopped. Nothing resumes it by itself. The wallet stays
listed, and deleting it again removes the rest.

## The encryption backup

The app version that encrypted wallet stores keeps the old, unencrypted
store as `.db.bak` until the next launch. That launch deletes the backup if
the encrypted store opens. If there is only a backup, it makes the backup the
store again, because that is what an interrupted migration looks like.

Deletion used to leave the backup and the unfinished `.db.enc.tmp` file
alone. A wallet deleted before the next launch was reported as deleted, and
that launch then restored its store. The full wipe stopped with an error on
the same files. Deletion now removes both files, and removes the backup
before the store, so an interrupted deletion never looks like an
interrupted migration. The migration, deletion and the wipe take the file
names from one type, `SqliteStoreFile`.

## Reproduce the model checks

Use WarpSpec 0.5.0 from revision
`aae97c11862f563dbc66e7d2477f34aa0a60fef9`. The script needs `jq` and
GNU `timeout` (`brew install coreutils` on macOS). It runs on the CPU with
a new cache and a 90 second limit for each check.

```sh
cargo install --locked --git https://github.com/praveenperera/warpspec \
    --rev aae97c11862f563dbc66e7d2477f34aa0a60fef9 --root ~/warpspec warpspec
WARPSPEC=~/warpspec/bin/warpspec docs/formal/check-wallet-deletion.sh
```

The [workflow](../../.github/workflows/wallet-deletion.yml) runs the script
when the model or the script changes. A change to the app is checked by the
app tests below, which run with the other Rust tests.

`WalletDeletion` must exit 0. Each `Before` configuration breaks one rule of
the model. The script checks every invariant that rule protects by itself
and expects exit 12, then checks all the others together and expects
exit 0. Each `Witness` configuration keeps every rule and claims that some
legitimate case never happens. It must exit 12, which shows that the
model reaches the case.

`BackupBefore` describes the fault above. The other controls show that the
checks can fail and do not describe a fault in the app.

| Configuration | Generated | Distinct | Depth | Result |
|---|---:|---:|---:|---|
| WalletDeletion | 401 | 164 | 18 | Pass |
| WalletDeletionBackupBefore | 79 | 59 | 6 | `NothingComesBack`, `SuccessMeansGone` and `LeftoversKeepTheRow` fail. The backup is left behind |
| WalletDeletionBackupOrderBefore | 76 | 53 | 6 | `NothingComesBack` fails. The backup goes after the store |
| WalletDeletionRowBefore | 7 | 7 | 3 | `LeftoversKeepTheRow` and `SuccessMeansGone` fail. The metadata row goes first |
| WalletDeletionKeysBefore | 16 | 12 | 4 | `KeysGoFirst` fails. The secrets go last |
| WalletDeletionFailureBefore | 8 | 8 | 3 | `SuccessMeansGone` fails. A failed step is reported as done |
| WalletDeletionSweepBefore | 7 | 7 | 3 | `OtherWalletUntouched` fails. A step removes every wallet's data |
| WalletDeletionCrashWitness | 251 | 122 | 12 | A deletion finishes after a kill |
| WalletDeletionFailureWitness | 280 | 132 | 12 | A deletion finishes after a failed step |
| WalletDeletionHalfWitness | 88 | 54 | 7 | The app starts with a wallet that is half deleted |
| WalletDeletionUnreportedWitness | 139 | 76 | 9 | Everything is gone and the user has not been told yet |

Counts are from one run. The search stops at a violation, so parallel
scheduling can change the counts of the failing rows.

## App tests

The [restart tests](../../rust/src/wallet/deletion/restart_tests.rs) call
`delete_wallet_with_tier`, the function behind every wallet deletion in the
app. Each launch is a new process that opens the real database and files and
runs the real `bootstrap`, so migrations and startup recovery run as they do
on a device. The keychain is a fake that writes to a file. Every wallet is
synthetic.

| App behavior | Test |
|---|---|
| A wallet deleted right after the encryption update stays deleted at the next launch | `a_wallet_deleted_after_the_encryption_update_stays_deleted` |
| A full wipe right after that update succeeds | `a_full_wipe_after_the_encryption_update_removes_the_backups` |
| A kill after any of the 16 steps leaves exactly the later steps to do, and deleting the wallet again finishes them | `a_deletion_killed_after_any_step_can_be_finished_after_a_restart` |
| A step that fails names its stage and keeps the wallet listed, and a retry succeeds | `a_failed_deletion_names_its_stage_and_can_be_retried` |
| A retry with an attempt ID from before a restart is refused and deletes nothing | `a_failed_deletion_names_its_stage_and_can_be_retried` |

The kill test ends the process with SIGKILL right after each keychain entry,
file, database change and metadata row is removed. It also records the
steps of a deletion nobody interrupts and compares them with the list of
kill points, so a step that moves or disappears fails the test. Code that
starts to store something new for a wallet needs a step here too. The test
cannot notice that it is missing.

The kill and failure tests also keep three other wallets, one in the same
list, one in decoy mode and one on another network, and compare their keychain
entries, store, wallet data, drafts and metadata before and after.

Run the tests with the command in
[Testing](../testing.md#running-the-rust-tests), filtered to
`wallet::deletion`.

## Limits

* The model has one deleted wallet, one other wallet and one request at a
  time. It checks safety, not that a deletion ever finishes.
* In the model a step is one change. In the app the wallet data directory is
  removed file by file. No test kills the app inside that step. The metadata
  row is still there, and a retry removes the directory.
* SIGKILL ends the process, not the device. The tests do not show what
  survives a power loss.
* Failures are injected for each keychain entry, for the switch, migration
  output and backup files, and for a missing metadata row. No test injects a
  failure into the directory sync, or into a database write for the drafts,
  the selections or a row.
* The tests delete wallets that are closed. Stopping an open wallet first
  belongs to the lifecycle coordinator, which has its own tests.
* Deletion does not look for files left by wallets that an earlier version
  already deleted. A full wipe removes them.
* The iOS Keychain and Android Keystore are replaced by a fake. How the apps
  present a failed deletion is out of scope.
* Kani and Verus are not used. The code is file, database and keychain calls,
  which neither can check as they run in the app.
