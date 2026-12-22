------------------------- MODULE ModeIsolation -------------------------
EXTENDS Naturals
CONSTANTS MaxSession, ClearOnSwitch, HoldWhileLocked, OwnerCheck
VARIABLES session, mode, locked, op, item, shown, applied

vars == <<session, mode, locked, op, item, shown, applied>>

\* A session is one uninterrupted use of one mode. Leaving a mode and coming
\* back starts another session, so equal modes do not imply equal sessions.
Modes == {"main", "decoy"}
None == [session |-> 0, mode |-> "none"]
Owners == [session: 1..MaxSession, mode: Modes]
Current == [session |-> session, mode |-> mode]
Other == IF mode = "main" THEN "decoy" ELSE "main"

ASSUME /\ MaxSession \in Nat /\ MaxSession >= 3
       /\ ClearOnSwitch \in BOOLEAN /\ HoldWhileLocked \in BOOLEAN
       /\ OwnerCheck \in {"session", "mode"}

\* op is work in flight, item is the alert or sheet the app asks for, shown is
\* the one on screen. The model stamps an accepted result with the session that
\* accepts it, so applied keeps the owner that started the work beside it, and
\* whether the result arrived while the app was locked.
Init == /\ session = 1 /\ mode = "main" /\ locked = FALSE
        /\ op = None /\ item = None /\ shown = None
        /\ applied = [from |-> None, into |-> None, held |-> FALSE]

Start == /\ ~locked /\ op = None /\ op' = Current
         /\ UNCHANGED <<session, mode, locked, item, shown, applied>>

\* The app can lock while work runs, so a result can arrive while locked
Accepts(owner) == IF OwnerCheck = "session" THEN owner.session = session
                                            ELSE owner.mode = mode
Finish == /\ op # None /\ op' = None
          /\ IF Accepts(op)
               THEN /\ item' = Current
                    /\ applied' = [from |-> op, into |-> Current, held |-> locked]
               ELSE UNCHANGED <<item, applied>>
          /\ UNCHANGED <<session, mode, locked, shown>>

Show == /\ item # None /\ shown # item
        /\ (HoldWhileLocked => ~locked)
        /\ shown' = item
        /\ UNCHANGED <<session, mode, locked, op, item, applied>>

Dismiss == /\ ~locked /\ shown # None /\ shown' = None /\ item' = None
           /\ UNCHANGED <<session, mode, locked, op, applied>>

\* Locking takes down what is on screen
Lock == /\ ~locked /\ locked' = TRUE /\ shown' = None
        /\ item' = IF shown = None THEN item ELSE None
        /\ UNCHANGED <<session, mode, op, applied>>

UnlockSameMode == /\ locked /\ locked' = FALSE
                  /\ UNCHANGED <<session, mode, op, item, shown, applied>>

\* A mode switch or a wipe commits the new session before the lock opens. Work
\* already running cannot be recalled, so op survives and must be refused later.
Begin(next) == /\ session < MaxSession
               /\ session' = session + 1 /\ mode' = next /\ locked' = FALSE
               /\ IF ClearOnSwitch THEN item' = None /\ shown' = None
                                   ELSE UNCHANGED <<item, shown>>
               /\ UNCHANGED <<op, applied>>
SwitchMode == locked /\ Begin(Other)
Wipe == locked /\ Begin("main")

Next == \/ Start \/ Finish \/ Show \/ Dismiss \/ Lock
        \/ UnlockSameMode \/ SwitchMode \/ Wipe
Spec == Init /\ [][Next]_vars

TypeOK == /\ session \in 1..MaxSession /\ mode \in Modes /\ locked \in BOOLEAN
          /\ op \in Owners \cup {None} /\ item \in Owners \cup {None}
          /\ shown \in Owners \cup {None}
          /\ applied.from \in Owners \cup {None}
          /\ applied.into \in Owners \cup {None} /\ applied.held \in BOOLEAN

LockedShowsNothing == locked => shown = None
CurrentPresentation == /\ item # None => item.session = session
                       /\ shown # None => shown.session = session
CurrentResult == applied.from = applied.into

\* Each witness configuration must violate one of these, which shows that the
\* checked rules still let a session's own work reach the screen
NeverHeld == ~(shown # None /\ applied.held)
NeverInDecoy == ~(shown # None /\ mode = "decoy")
NeverAfterWipe == ~(shown # None /\ session = 2 /\ mode = "main")
NeverAfterReturn == ~(shown # None /\ session = 3 /\ mode = "main")

\* Two wipes also reach the third session in main mode. The return witness uses
\* a specification whose new sessions always change the mode, so its third
\* session can only follow decoy mode.
ReturnSpec == Init /\ [][Next /\ (session' # session => mode' # mode)]_vars
=============================================================================
