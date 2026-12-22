# Mode and session isolation

[ModeIsolation.tla](ModeIsolation.tla) checks what may be on screen when the
app locks, switches between main and decoy mode, or wipes its data. The
model is finite and separate from the app. iOS tests check the same rules
in the shipped code.

## Sessions and modes

A mode is main or decoy. A session is one uninterrupted use of one mode.
Every mode switch and every wipe starts another session. Main, then decoy,
then main again is two modes and three sessions. An unlock into the same
mode continues the session that was open.

Work must be matched to the session that started it. Matching it to the
mode is not enough, because work from the first main session would be
accepted in the second.

## Rules

| Invariant | Meaning |
|---|---|
| `LockedShowsNothing` | No sheet is on screen while the app is locked |
| `CurrentPresentation` | A sheet on screen or waiting to show belongs to the current session |
| `CurrentResult` | An accepted result was started by the session that accepts it |

A result can arrive while the app is locked. If its session is still
current, its sheet waits and shows after an unlock into the same mode.
A mode switch or a wipe drops it. Locking closes an open sheet for good.

## In the app

* [`AppManager.walletSession`](../../ios/Cove/AppManager.swift) names the
  session. The reset for a mode switch and the reset after a wipe both
  replace it and clear the app-wide alert and sheet before the lock opens.
* [`presentingSheet` and `presentingSheetAndAlert`](../../ios/Cove/TaggedPresentation.swift)
  present a sheet only while the app is unlocked.
* Corrupted wallet deletion, wallet loading and the TAPSIGNER screens
  capture the session when they start and drop a result that ends in
  another one.

## Reproduce the model checks

Use WarpSpec 0.5.0 from revision
`aae97c11862f563dbc66e7d2477f34aa0a60fef9`. The script needs `jq` and runs
on the CPU with a new cache and a 90 second limit for each check.

```sh
cargo install --locked --git https://github.com/praveenperera/warpspec \
    --rev aae97c11862f563dbc66e7d2477f34aa0a60fef9 --root ~/warpspec warpspec
WARPSPEC=~/warpspec/bin/warpspec docs/formal/check-mode-isolation.sh
```

The [workflow](../../.github/workflows/mode-isolation.yml) runs the script
when the model, the presentation code or either manager changes.

`ModeIsolation` must exit 0. Each `Before` configuration removes one rule
and must exit 12 on the invariant below. The script then checks the same
configuration without that invariant and expects exit 0, so the control
breaks nothing else. Each `Witness` configuration keeps every rule and
claims that some legitimate activity never happens. It must exit 12, which
shows that the activity can happen.

| Configuration | Generated | Distinct | Depth | Result |
|---|---:|---:|---:|---|
| ModeIsolation | 1104 | 452 | 14 | Pass |
| ModeIsolationClearBefore | 27 | 22 | 5 | `CurrentPresentation` failed. A switch keeps the waiting sheet |
| ModeIsolationLockBefore | 26 | 22 | 5 | `LockedShowsNothing` failed. A sheet ignores the lock |
| ModeIsolationOwnerBefore | 34 | 28 | 5 | `CurrentResult` failed. Results are matched by mode |
| ModeIsolationHeldWitness | 63 | 44 | 6 | A result that arrived while locked shows after the unlock |
| ModeIsolationInDecoyWitness | 78 | 52 | 6 | Decoy mode shows its own sheet |
| ModeIsolationAfterWipeWitness | 87 | 59 | 6 | A sheet shows after a wipe |
| ModeIsolationAfterReturnWitness | 251 | 141 | 8 | A sheet shows after main, decoy, main |

Counts are from one run. The search stops at a violation, so parallel
scheduling can change the counts of the failing rows.

## App tests

[AppAlertLockTests](../../ios/CoveTests/AppAlertLockTests.swift) uses the
real managers and presentation host with synthetic PINs, sheets and alerts.
It covers a sheet asked for while locked, a sheet open when the lock
engages, switches in both directions, a return to main, an unlock into the
same mode, a wipe's reset and a failure that arrives after a switch.
[ModeIsolationFullLaunchUITests](../../ios/CoveUITests/ModeIsolationFullLaunchUITests.swift)
opens the scanner in the running app and switches modes with the PINs.

## Limits

* The model has at most four sessions, one operation at a time, one waiting
  sheet and one sheet on screen. It checks safety, not that work finishes.
* The model does not prove the Swift code. The tests cover examples.
* A lock, a mode switch and a wipe are single steps in the model. In the
  app, UIKit can still be animating a sheet away when the PIN screen shows.
* The TAPSIGNER and wallet loading checks have no test of their own that
  delivers a late result. The deletion test exercises the shared check.
* Screens that use SwiftUI's own `.sheet` and `.fullScreenCover` do not go
  through the shared modifiers. Leaving the app still dismisses them.
* The wipe test applies the reset that follows a wipe. It erases nothing.
* External scan, file and link requests, and Android, are out of scope.
