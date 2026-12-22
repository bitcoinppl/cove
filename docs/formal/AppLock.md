# App lock requests

A link, file, QR code or NFC tag may change wallets, the wallet selection,
labels, coin locks, backups or navigation only while Cove is unlocked. A
request that reaches a locked app is dropped. It does not run after the
unlock. This page covers the iOS app.

[AppLock.tla](AppLock.tla) checks the rule on a small model. The iOS tests
below check the shipped code. The model is written by hand and is not
generated from the Swift code, so it proves the rule and not the app.

## The rule in the model

Arrival and permission are separate steps.

1. **Arrive.** A request can arrive at any time, locked or not. It waits in
   one slot, where a newer request replaces it.
2. **Decide.** Once the app is in the foreground, the request is admitted if
   the app is unlocked and dropped if it is locked. Both empty the slot.
3. **Finish.** Admitted work takes effect in a later step. If the app has
   locked since, the work is dropped, even when the lock has opened again.

Leaving the app, a repeated credential request, a quick return and an unlock
can fall between any two steps. The kind of effect is one of `wallet`,
`selection`, `label`, `spendability`, `backup` and `navigation`.

Every configuration checks the same two invariants.

* `NoLockedEffect`. No effect runs while the app is locked.
* `SameSession`. Each effect runs in the unlocked session that admitted its
  request. A request admitted while locked has no session.

`AppLock` also checks two liveness properties under weak fairness of the
decision and the finish steps. `Settles` says that admitted work always ends.
`Decided` says that a waiting request is decided unless the app is in the
background or both work slots are busy.

## Reproduce

Use WarpSpec 0.5.0 from the revision in the [README](README.md#reproduce-the-model-checks),
set `WARPSPEC` to the binary, and run

```sh
docs/formal/app-lock-check.sh
```

The script gives each configuration 90 seconds, two CPU threads and a new
cache. It fails unless the exit code and the violated invariant both match
this table. The [workflow](../../.github/workflows/app-lock-model.yml) runs it
when the model, a configuration or the script changes.

| Configuration | Rule left out | Exit | Violated | Distinct states | Depth |
|---|---|---:|---|---:|---:|
| UncheckedBefore | Every check | 12 | `NoLockedEffect` | 70 | 4 |
| AdmitBefore | The lock check when deciding | 12 | `SameSession` | 307 | 5 |
| FinishBefore | Both checks when finishing | 12 | `NoLockedEffect` | 311 | 6 |
| SessionBefore | The session check when finishing | 12 | `SameSession` | 750 | 7 |
| AppLock | None | 0 | None | 14,224 | 13 |
| AppLockProgress | None | 12 | `SomeKindUnused` | 25,227 | 20 |
| AppLockReject | None | 12 | `NeverRejected` | 24 | 3 |

The last two show that the checked rule is not satisfied by doing nothing.
Each adds one invariant that must fail. The `AppLockProgress` trace unlocks
the app and runs all six kinds of effect. The `AppLockReject` trace drops a
request. The counts before a violation can vary with thread scheduling.

With `MatchSession` on, `CheckOnFinish` is redundant in the model, because
every lock starts a new session. The app keeps both checks.

## Where the app applies it

| Step | Code |
|---|---|
| Arrive | `CoveApplicationRoot` stores an opened link in memory. [ExternalRequestHandoff](../../ios/Cove/ExternalRequest.swift) waits for the active scene |
| Decide | Each [ScanManager](../../ios/Cove/ScanManager.swift) entry point needs an `UnlockedSession`, which cannot be made while locked |
| Finish | A payment link's address lookup checks `UnlockedSession.isCurrent` before it shows its alert |

[ExternalRequestLockTests](../../ios/CoveTests/ExternalRequestLockTests.swift)
and [ExternalRequestLockFullLaunchUITests](../../ios/CoveUITests/ExternalRequestLockFullLaunchUITests.swift)
check these steps in the app. See [testing](../testing.md#external-requests-and-the-app-lock).

## Limits

* The model is bounded to two locks, two pieces of admitted work at a time and
  one waiting request. The two witness configurations use one lock and one
  piece of work.
* A user must open the link or file again after unlocking. Cove shows no
  notice that it dropped the request.
* A hardware wallet import writes the wallet and then sets its type in a
  second step. If the app locks between the two, the second step still
  runs, so the import is not left half done. The model treats an import as
  one effect.
* With no app lock set up there is no locked state. Leaving the app then does
  not end a session.
* The tests observe backups through the wallets and the pending backup state.
  No external request starts a backup except by changing a wallet.
* Presentation, decoy mode and wipe behavior are outside this model, and so
  is Android.
