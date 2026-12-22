------------------------------ MODULE AppLock ------------------------------
EXTENDS Naturals
CONSTANTS CheckOnAdmit, MatchArrival, RecordOnArrival, CheckOnFinish,
          MatchSession, Kinds, MaxLocks, Slots, TrackKinds
VARIABLES active, locked, locks, pending, work, underLock, stale, applied,
          rejected
vars == <<active, locked, locks, pending, work, underLock, stale, applied,
          rejected>>
observed == <<underLock, stale, applied>>

\* passed is whether a credential opened the lock while the request waited, and
\* noticed is whether the app can tell, which needs the arrival on record.
None == [kind |-> "none", recorded |-> FALSE, passed |-> FALSE,
         noticed |-> FALSE]
Idle == [kind |-> "none", session |-> 0, open |-> FALSE]

\* A cold start is locked before any request arrives. The lock count names
\* the session that follows each lock.
Init == /\ active = TRUE /\ locked = TRUE /\ locks = 0
        /\ pending = None /\ work = [s \in Slots |-> Idle]
        /\ underLock = FALSE /\ stale = FALSE
        /\ applied = {} /\ rejected = FALSE

\* Leaving the foreground locks. Reauthentication can lock in the foreground.
Leave == /\ active /\ locks < MaxLocks /\ active' = FALSE
         /\ locked' = TRUE /\ locks' = locks + 1
         /\ UNCHANGED <<pending, work, observed, rejected>>
Relock == /\ active /\ ~locked /\ locks < MaxLocks
          /\ locked' = TRUE /\ locks' = locks + 1
          /\ UNCHANGED <<active, pending, work, observed, rejected>>

\* A quick return can open the lock in the same step as the app activates.
Return == /\ ~active /\ active' = TRUE /\ locked' \in {FALSE, locked}
          /\ UNCHANGED <<locks, pending, work, observed, rejected>>

\* A credential opens the lock. Face ID can do so before the app is active.
\* A request that was waiting then has passed through a credential unlock.
Unlock == /\ locked /\ locked' = FALSE
          /\ pending' = IF pending = None THEN None
                        ELSE [pending EXCEPT !.passed = TRUE,
                                        !.noticed = pending.recorded]
          /\ UNCHANGED <<active, locks, work, observed, rejected>>

\* Arrival grants nothing. The newest request replaces one not yet decided.
Arrive(k) == /\ pending' = [kind |-> k, recorded |-> RecordOnArrival,
                            passed |-> FALSE, noticed |-> FALSE]
             /\ UNCHANGED <<active, locked, locks, work, observed, rejected>>

\* Without RecordOnArrival a later step records it, as a view update would.
Record == /\ pending # None /\ ~pending.recorded
          /\ pending' = [pending EXCEPT !.recorded = TRUE]
          /\ UNCHANGED <<active, locked, locks, work, observed, rejected>>

\* The decision waits for the foreground and consumes the request either way.
Admissible == /\ (~CheckOnAdmit \/ ~locked)
              /\ (~MatchArrival \/ ~pending.noticed)
Admit(s) == /\ active /\ pending.recorded /\ work[s] = Idle
            /\ Admissible
            /\ pending' = None
            /\ work' = [work EXCEPT ![s] =
                   [kind |-> pending.kind, session |-> locks,
                    open |-> ~locked /\ ~pending.passed]]
            /\ UNCHANGED <<active, locked, locks, observed, rejected>>
Reject == /\ active /\ pending.recorded /\ ~Admissible
          /\ pending' = None /\ rejected' = TRUE
          /\ UNCHANGED <<active, locked, locks, work, observed>>

\* An admitted request takes effect later, so the lock can close in between.
Current(s) == /\ (~CheckOnFinish \/ ~locked)
              /\ (~MatchSession \/ work[s].session = locks)
Apply(s) == /\ work[s] # Idle /\ Current(s)
            /\ underLock' = (underLock \/ locked)
            /\ stale' = (stale \/ ~work[s].open \/ work[s].session # locks)
            /\ applied' = IF TrackKinds THEN applied \union {work[s].kind} ELSE {}
            /\ work' = [work EXCEPT ![s] = Idle]
            /\ UNCHANGED <<active, locked, locks, pending, rejected>>
Drop(s) == /\ work[s] # Idle /\ ~Current(s)
           /\ work' = [work EXCEPT ![s] = Idle] /\ rejected' = TRUE
           /\ UNCHANGED <<active, locked, locks, pending, observed>>

Finish(s) == Apply(s) \/ Drop(s)
Decide == Reject \/ \E s \in Slots : Admit(s)
Next == \/ Leave \/ Relock \/ Return \/ Unlock \/ Record \/ Decide
        \/ \E k \in Kinds : Arrive(k)
        \/ \E s \in Slots : Finish(s)
        \/ UNCHANGED vars
Spec == /\ Init /\ [][Next]_vars /\ WF_vars(Decide)
        /\ \A s \in Slots : WF_vars(Finish(s))

\* The rule: no effect runs while locked, and each runs in the unlocked session
\* that admitted its request. A request decided behind the lock, or one that
\* waited there until a credential opened it, has no session.
NoLockedEffect == ~underLock
SameSession == ~stale

\* These two are expected to fail. Their traces show that the checked rule
\* still lets every kind of effect run and that it does reject requests.
SomeKindUnused == applied # Kinds
NeverRejected == ~rejected

\* Admitted work always settles, and a request decided in the foreground
\* never stays pending.
Settles == \A s \in Slots : work[s] # Idle ~> work[s] = Idle
Decided == (pending # None) ~> (pending = None \/ ~active \/ \A s \in Slots : work[s] # Idle)
=============================================================================
