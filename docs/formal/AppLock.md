# App lock requests

A link, file, QR code or NFC tag may change wallets, the wallet selection,
labels, coin locks, backups or navigation only while Cove is unlocked. What
happens to a request that reaches a locked app depends on what it is.

| Request | After the unlock |
|---|---|
| `bitcoin:` or `cove:` payment link | Opens Send with its address, amount and other details. The user still reviews and signs |
| Wallet file, label file or KeyTeleport request | Asks first, and acts only if the user agrees |
| Any other file | Dropped |
| QR code or NFC tag | Dropped while locked |

A request waits only in memory, and only for the next PIN or Face ID unlock
into the same mode. Another lock, a cancelled Face ID prompt, a switch between
main and decoy mode and a wipe each end the wait. Leaving the app at the lock
screen counts as another lock. The lock screen doesn't mention the request.
This page covers the iOS app.

[AppLock.tla](AppLock.tla) checks the rule on a small model. The iOS tests
below check the shipped code. The model is written by hand and is not
generated from the Swift code, so it proves the rule and not the app.

## The rule in the model

Arrival, permission and effect are separate steps.

1. **Arrive.** A request can arrive at any time, locked or not. Its arrival
   is recorded in the same step. It takes one slot, where a newer request
   replaces it.
2. **Decide.** Once the app is in the foreground, the request is admitted if
   the app is unlocked, no credential came after it and its session has not
   ended. If the app is still locked, a request that may wait keeps its place
   and a scan is dropped.
3. **Resume.** After a credential unlock that nothing else came before, a
   payment goes ahead, an import becomes a question, and any other file is
   dropped.
4. **Answer.** The user can agree or decline at any time. Agreeing does
   nothing once the session that asked has ended.
5. **Finish.** Admitted work takes effect in a later step. If the app has
   locked since, the work is dropped, even when the lock has opened again.

Leaving the app, a repeated credential request, a quick return, an unlock in
either mode, a cancelled unlock and a wipe can fall between any two steps. An
unlock can come before the app is active, because the Face ID prompt keeps the
app inactive. The four kinds of request are `scan`, `payment`, `import` and
`other`, and `import` includes KeyTeleport.

The app counts the events that end a session or a wait, and compares counts.
The model keeps that count and a second one that never misses an event, so a
control can leave an event out of the first and still be caught.

Every configuration except `AppLockModeBefore` checks the same five
invariants. That one checks only the invariant it is about.

* `NoLockedEffect`. No effect runs while the app is locked.
* `SameSession`. Each effect runs in the unlocked session its request came in,
  or in the one opened by the unlock it waited for.
* `SameMode`. Each effect runs in the mode its request came in.
* `AsksFirst`. An import that waited never runs without a yes.
* `ActsOnce`. No request takes effect twice.

`AppLock` also checks four liveness properties under weak fairness of the
decision, the finish and the step that takes a dead question away. `Settles`
says that admitted work always ends. `Decided` says that a new request is
decided, and `Resumes` that one that waited is taken up or dropped after the
unlock, unless the app leaves the foreground or both work slots are busy.
`Expires` says that a question from an ended session goes away.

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
| UncheckedBefore | Every check | 12 | `NoLockedEffect` | 207 | 4 |
| AdmitBefore | The lock check when deciding | 12 | `SameSession` | 639 | 5 |
| ArrivalBefore | The credential check when deciding | 12 | `SameSession` | 500 | 5 |
| LateArrivalBefore | Recording the arrival in the same step | 12 | `SameSession` | 1,001 | 6 |
| AppLockReturnBefore | The session check when deciding | 12 | `SameSession` | 1,289 | 6 |
| FinishBefore | Both checks when finishing | 12 | `NoLockedEffect` | 595 | 6 |
| SessionBefore | The session check when finishing | 12 | `SameSession` | 1,468 | 7 |
| AppLockRelockBefore | Counting another lock | 12 | `SameSession` | 1,641 | 6 |
| AppLockModeBefore | Counting a mode switch | 12 | `SameMode` | 552 | 5 |
| AppLockWipeBefore | Counting a wipe | 12 | `SameSession` | 638 | 5 |
| AppLockCancelBefore | Counting a cancelled unlock | 12 | `SameSession` | 1,825 | 6 |
| AppLockAskBefore | The question before an import | 12 | `AsksFirst` | 563 | 5 |
| AppLockAnswerBefore | The session check on the answer | 12 | `NoLockedEffect` | 1,455 | 6 |
| AppLockReplayBefore | Using the request up | 12 | `ActsOnce` | 657 | 6 |
| AppLock | None | 0 | None | 321,776 | 16 |
| AppLockProgress | None | 12 | `SomeWayUnused` | 31,835 | 22 |
| AppLockReject | None | 12 | `NeverDropped` | 37 | 3 |

The last two show that the checked rule is not satisfied by doing nothing.
Each adds one invariant that must fail. The `AppLockProgress` trace runs every
kind of request in the unlocked app, resumes a payment and confirms an import.
The `AppLockReject` trace drops a request. The counts before a violation can
vary with thread scheduling.

With `MatchSession` on, `CheckOnFinish` is redundant in the model, because
every lock starts a new session. The app keeps both checks.

`LateArrivalBefore` keeps the credential check but records the arrival in a
later step, as a view update would. A credential can open the lock between the
two, and the check then has nothing to compare.

`AppLockReturnBefore` lets a quick return, which needs no credential, admit a
request that a cancelled unlock, a mode switch or another lock already ended.

## Where the app applies it

| Step | Code |
|---|---|
| Arrive | The link, QR code and NFC callbacks make an [ExternalRequest](../../ios/Cove/ExternalRequest.swift), which records the credential unlocks and ended sessions so far. `ExternalRequestInbox` is the one slot for a link or file |
| Decide | `RequestAdmission` compares the arrival with [AuthManager](../../ios/Cove/AuthManager.swift). A scan needs an `UnlockedSession`, which cannot be made while locked, after a later credential unlock or once the request's session has ended |
| Resume | `ExternalRequestInbox` passes a `ResumedSession` to [ScanManager](../../ios/Cove/ScanManager.swift), which opens Send for a payment and returns an [UnconfirmedImport](../../ios/Cove/UnconfirmedImport.swift) for an import |
| Answer | `ScanManager.confirm` is the only code that acts on an `UnconfirmedImport`, and checks its session first |
| Finish | A payment link's address lookup and the second step of a hardware wallet import check `UnlockedSession.isCurrent` before they open Send or show an alert. If the user has navigated since the lookup began, Back and the swipe back included, the lookup shows its alert instead of opening Send over their screen |

[ExternalRequestLockTests](../../ios/CoveTests/ExternalRequestLockTests.swift),
[ExternalRequestResumeTests](../../ios/CoveTests/ExternalRequestResumeTests.swift),
[ExternalRequestLockFullLaunchUITests](../../ios/CoveUITests/ExternalRequestLockFullLaunchUITests.swift)
and [BiometricLockFullLaunchUITests](../../ios/CoveUITests/BiometricLockFullLaunchUITests.swift)
check these steps in the app. See [testing](../testing.md#external-requests-and-the-app-lock).

## Limits

* The model is bounded to four events that end a session, two pieces of
  admitted work at a time and one waiting request. The controls use two such
  events, and the two witness configurations use one and one piece of work.
* The model lets a quick return open any lock. The app's grace only opens the
  lock that leaving the foreground took, so the model covers more than the app
  allows.
* The app rule covers requests that go through `ScanManager`. A scanner that a
  screen owns and handles itself, such as those for wallet labels, recovery
  words and KeyTeleport, is not covered.
* A user whose request was dropped must open the link or file again. Cove shows
  no notice. This includes someone who cancels Face ID to type the PIN instead.
* An address that one of the user's own wallets owns still shows the alert that
  names the wallet, so that payment does not go straight to Send.
* A file is read only after the unlock, so a file that changed while it waited
  is read as it is then. The question and the import use the same reading.
* A hardware wallet import writes the wallet and then sets its type in a
  second step. If the app locks between the two, the second step still
  runs, so the import is not left half done, but its message is dropped. The
  model treats an import as one effect.
* With no app lock set up there is no locked state. Leaving the app then does
  not end a session. The model has an app lock throughout, so it does not cover
  turning one on or off. The unit tests check that a session a lock ended stays
  over after the PIN is turned off.
* The unit tests open the lock through the binding the lock screen sets when
  Face ID succeeds. Only `BiometricLockFullLaunchUITests` drives the system's
  Face ID prompt.
* The tests observe backups through the wallets and the pending backup state.
  No external request starts a backup except by changing a wallet.
* What the screen shows is outside this model, and so is Android.
  [ModeIsolation](ModeIsolation.md) covers alerts and sheets across modes.
* The unit tests end a wait with a wipe that fails, which erases nothing. No
  test opens a link and then finishes a real wipe.
