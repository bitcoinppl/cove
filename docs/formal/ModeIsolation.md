# Mode and session isolation

[ModeIsolation.tla](ModeIsolation.tla) checks what may be on screen when the
app locks, switches between main and decoy mode, or wipes its data. The
model is finite and separate from the app. It states the rules. It does not
prove that the Swift code follows them. iOS tests check examples of the
same rules in the shipped code.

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
| `LockedShowsNothing` | No alert or sheet is on screen while the app is locked |
| `CurrentPresentation` | An alert or sheet on screen or waiting belongs to the current session |
| `CurrentResult` | An accepted result was started by the session that accepts it |

In the model, a result can arrive while the app is locked. If its session
is still current, it waits and shows after an unlock into the same mode. A
mode switch or a wipe drops it. Locking takes down what is on screen.

## Reproduce the model checks

Use WarpSpec 0.5.0 from revision
`aae97c11862f563dbc66e7d2477f34aa0a60fef9`. The script needs `jq` and
GNU `timeout` (`brew install coreutils` on macOS). It runs on the CPU with
a new cache and a 90 second limit for each check.

```sh
cargo install --locked --git https://github.com/praveenperera/warpspec \
    --rev aae97c11862f563dbc66e7d2477f34aa0a60fef9 --root ~/warpspec warpspec
WARPSPEC=~/warpspec/bin/warpspec docs/formal/check-mode-isolation.sh
```

The [workflow](../../.github/workflows/mode-isolation.yml) runs the script
when the model or the script changes. A change to the app is checked by the
app tests below.

`ModeIsolation` must exit 0. Each `Before` configuration removes one rule
from the model and must exit 12 on the invariant below. The script then
checks the same configuration without that invariant and expects exit 0, so
the control breaks nothing else. The controls show that the checks can
fail. They do not describe a fault in the app. Each `Witness` configuration
keeps every rule and claims that some legitimate activity never happens. It
must exit 12, which shows that the activity can happen. Two wipes also
reach a third session in main mode, so the return witness uses `ReturnSpec`,
where every new session changes the mode.

| Configuration | Generated | Distinct | Depth | Result |
|---|---:|---:|---:|---|
| ModeIsolation | 1104 | 452 | 14 | Pass |
| ModeIsolationClearBefore | 27 | 22 | 5 | `CurrentPresentation` failed. A switch keeps what was waiting |
| ModeIsolationLockBefore | 26 | 22 | 5 | `LockedShowsNothing` failed. The lock is ignored |
| ModeIsolationOwnerBefore | 34 | 28 | 5 | `CurrentResult` failed. Results are matched by mode |
| ModeIsolationHeldWitness | 63 | 44 | 6 | A result that arrived while locked shows after the unlock |
| ModeIsolationInDecoyWitness | 78 | 52 | 6 | Decoy mode shows its own result |
| ModeIsolationAfterWipeWitness | 87 | 59 | 6 | A result shows after a wipe |
| ModeIsolationAfterReturnWitness | 158 | 85 | 8 | A result shows after main, decoy, main |

Counts are from one run. The search stops at a violation, so parallel
scheduling can change the counts of the failing rows.

## App tests

The app has no session value of its own. It keeps the rules with three
separate mechanisms, and each test covers the one named beside it.

| App behavior | Test |
|---|---|
| Leaving the app closes an open sheet before it locks, and no unlock brings it back | [`testAnOpenSheetNeverCrossesTheLockOrAModeSwitch`](../../ios/CoveUITests/ModeIsolationFullLaunchUITests.swift) |
| An alert raised while locked waits for the unlock | [`testAnAlertWaitsBehindTheLockUntilThePinOpensTheApp`](../../ios/CoveTests/AppAlertLockTests.swift) |
| A mode switch clears the app-wide alert, and an unlock into the same mode keeps it | `testTheDecoyPinOpensTheAppWithoutTheMainModeAlert`, `testAReturnToMainModeDropsEarlierAlerts` |
| A mode switch ends a wallet load that was running, and an unlock into the same mode does not | `testAModeSwitchDropsAWalletLoadTheEarlierSessionStarted` |
| A wipe clears the alert and sheet and ends a running load | `testAWipeDropsWhatTheEarlierSessionPresented` |

The first test drives the running app with the scanner sheet and both PINs.
It covers main to main, main to decoy and decoy to main, and checks that
each session can open a scanner and wallet of its own. The main wallet has
its own name, so the test can tell which mode opened. The others are in
`AppAlertLockTests` and use the real managers with synthetic PINs.

## Limits

* The model has at most four sessions, one operation at a time, one waiting
  item and one on screen. It checks safety, not that work finishes.
* A lock, a mode switch and a wipe are single steps in the model. In the
  app, UIKit can still be animating a sheet away when the PIN screen shows.
* The UI test covers a sheet that is open when the user leaves the app. No
  test covers a sheet requested while the app is already locked. External
  scan, file and link requests are out of scope.
* The late work covered is wallet loading. TAPSIGNER, wallet deletion and
  other async work have no late-result test.
* The load test checks the token that decides whether a load may finish. It
  does not run a slow load.
* The wipe test applies the reset that follows a wipe. It erases nothing.
* Android is out of scope.
