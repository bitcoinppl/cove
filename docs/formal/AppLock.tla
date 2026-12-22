------------------------------ MODULE AppLock ------------------------------
EXTENDS Naturals
CONSTANTS CheckOnAdmit, MatchArrival, MatchCount, RecordOnArrival,
          CheckOnFinish, MatchSession, CountLocks, CountModes, CountWipes, CountCancels,
          AskFirst, MatchAnswer, Consume, MaxEnds, Slots, TrackWays
VARIABLES active, locked, mode, count, ends, pending, ask, work, seen, applied,
          dropped
vars == <<active, locked, mode, count, ends, pending, ask, work, seen, applied,
          dropped>>

\* Scans never wait. A payment link resumes alone, an import or a KeyTeleport
\* packet asks first, and any other file is dropped at the unlock.
Kinds == {"scan", "payment", "import", "other"}

\* count is the app's session count, which each request, question and piece of
\* work keeps. ends counts the same events without fail, so a control that
\* leaves one out of count still has the truth to be checked against.
Stamp == [count |-> count, ends |-> ends, mode |-> mode]
NoStamp == [count |-> 0, ends |-> 0, mode |-> "none"]

\* passed is whether a credential opened the lock while the request waited, and
\* noticed is whether the app can tell, which needs the arrival on record. taken
\* is whether the request has been acted on.
None == [kind |-> "none", stage |-> "none", from |-> NoStamp,
         recorded |-> FALSE, passed |-> FALSE, noticed |-> FALSE,
         taken |-> FALSE]
Idle == [kind |-> "none", way |-> "none", in |-> NoStamp, legit |-> FALSE,
         again |-> FALSE]
Unseen == [underLock |-> FALSE, stale |-> FALSE, crossed |-> FALSE,
           unasked |-> FALSE, again |-> FALSE]

\* A cold start is locked before any request arrives.
Init == /\ active = TRUE /\ locked = TRUE /\ mode = "main"
        /\ count = 0 /\ ends = 0 /\ pending = None /\ ask = Idle
        /\ work = [s \in Slots |-> Idle] /\ seen = Unseen
        /\ applied = {} /\ dropped = FALSE

End(counted) == /\ ends < MaxEnds /\ ends' = ends + 1
                /\ count' = IF counted THEN count + 1 ELSE count
Results == <<ask, work, seen, applied, dropped>>

\* Leaving the foreground locks, at the lock screen too. Reauthentication can
\* lock in the foreground.
Leave == /\ active' = FALSE /\ locked' = TRUE /\ End(CountLocks)
         /\ UNCHANGED <<mode, pending, Results>>
Relock == /\ active /\ ~locked /\ locked' = TRUE /\ End(CountLocks)
          /\ UNCHANGED <<active, mode, pending, Results>>

\* A quick return can open the lock in the same step as the app activates.
Return == /\ ~active /\ active' = TRUE /\ locked' \in {FALSE, locked}
          /\ UNCHANGED <<mode, count, ends, pending, Results>>

\* A credential opens the lock. Face ID can do so before the app is active.
\* A request that was there by then has passed through a credential unlock.
Pass == pending' = IF pending = None THEN None
                   ELSE [pending EXCEPT !.passed = TRUE,
                                        !.noticed = pending.recorded]
Unlock == /\ locked /\ locked' = FALSE /\ Pass
          /\ UNCHANGED <<active, mode, count, ends, Results>>
Switch == /\ locked /\ locked' = FALSE /\ Pass /\ End(CountModes)
          /\ mode' = IF mode = "main" THEN "decoy" ELSE "main"
          /\ UNCHANGED <<active, Results>>
Wipe == /\ locked /\ locked' = FALSE /\ Pass /\ End(CountWipes)
        /\ mode' = "main" /\ UNCHANGED <<active, Results>>
Cancel == /\ locked /\ End(CountCancels)
          /\ UNCHANGED <<active, locked, mode, pending, Results>>

\* Arrival grants nothing. The newest request replaces the one before it, and a
\* question that one raised.
Arrive(k) == /\ pending' = [None EXCEPT !.kind = k, !.stage = "arrived",
                                        !.from = Stamp,
                                        !.recorded = RecordOnArrival]
             /\ ask' = Idle
             /\ UNCHANGED <<active, locked, mode, count, ends, work, seen,
                            applied, dropped>>

\* Without RecordOnArrival a later step records it, as a view update would.
Record == /\ pending # None /\ ~pending.recorded
          /\ pending' = [pending EXCEPT !.recorded = TRUE,
                                        !.from.count = count]
          /\ UNCHANGED <<active, locked, mode, count, ends, Results>>

\* What the app decides from its own state
Opened == ~CheckOnAdmit \/ ~locked
Passed == MatchArrival /\ pending.noticed
SameCount == pending.from.count = count
Admissible == Opened /\ ~Passed /\ (MatchCount => SameCount)
CanWait == pending.kind # "scan" /\ ~Opened /\ SameCount
Resumable == pending.kind \in {"payment", "import"}
             /\ Opened /\ Passed /\ SameCount

\* What should hold, which only the invariants use
MayAct == ~locked /\ ~pending.passed /\ pending.from.ends = ends
MayResume == ~locked /\ pending.passed /\ pending.from.ends = ends
             /\ pending.from.mode = mode /\ Resumable

\* A task starts a session of its own but keeps the mode its request came in.
Task(way, legit) == [kind |-> pending.kind, way |-> way,
                     in |-> [Stamp EXCEPT !.mode = pending.from.mode],
                     legit |-> legit, again |-> pending.taken]
Take == pending' = IF Consume THEN None ELSE [pending EXCEPT !.taken = TRUE]
Environment == <<active, locked, mode, count, ends>>

\* The decision waits for the foreground. A request that needs the unlock keeps
\* its place, and every other outcome uses it up.
Ready == active /\ pending.recorded
Arrived == Ready /\ pending.stage = "arrived"
Waiting == Ready /\ pending.stage = "waiting"
Admit(s) == /\ Arrived /\ Admissible /\ work[s] = Idle /\ Take
            /\ work' = [work EXCEPT ![s] = Task("open", MayAct)]
            /\ UNCHANGED <<Environment, ask, seen, applied, dropped>>
Hold == /\ Arrived /\ CanWait
        /\ pending' = [pending EXCEPT !.stage = "waiting"]
        /\ UNCHANGED <<Environment, Results>>
Resume(s) == /\ Arrived \/ Waiting
             /\ Resumable /\ work[s] = Idle /\ Take
             /\ IF pending.kind = "import" /\ AskFirst
                  THEN /\ ask' = Task("confirmed", MayResume)
                       /\ UNCHANGED work
                  ELSE /\ work' = [work EXCEPT ![s] = Task("resumed", MayResume)]
                       /\ UNCHANGED ask
             /\ UNCHANGED <<Environment, seen, applied, dropped>>
Reject == /\ \/ Arrived /\ ~Admissible /\ ~CanWait /\ ~Resumable
             \/ Waiting /\ ~CanWait /\ ~Resumable
          /\ pending' = None /\ dropped' = TRUE
          /\ UNCHANGED <<Environment, ask, work, seen, applied>>

\* Every effect goes through here, so the invariants see each one.
Effect(task) ==
    /\ seen' = [underLock |-> seen.underLock \/ locked,
                stale |-> seen.stale \/ ~task.legit \/ task.in.ends # ends,
                crossed |-> seen.crossed \/ task.in.mode # mode,
                unasked |-> seen.unasked \/ (task.kind = "import"
                                             /\ task.way = "resumed"),
                again |-> seen.again \/ task.again]
    /\ applied' = IF TrackWays THEN applied \union {<<task.kind, task.way>>}
                  ELSE {}

\* The answer can come at any time, also after the session it was asked in.
Current(task) == /\ ~locked /\ task.in.count = count
Accept == /\ ask # Idle /\ (MatchAnswer => Current(ask)) /\ ask' = Idle
          /\ Effect(ask) /\ UNCHANGED <<Environment, pending, work, dropped>>
Decline == /\ ask # Idle /\ ask' = Idle
           /\ UNCHANGED <<Environment, pending, work, seen, applied, dropped>>
Expire == /\ ask # Idle /\ ~Current(ask) /\ ask' = Idle /\ dropped' = TRUE
          /\ UNCHANGED <<Environment, pending, work, seen, applied>>

\* An admitted request takes effect later, so the lock can close in between.
Holds(s) == /\ (~CheckOnFinish \/ ~locked)
            /\ (~MatchSession \/ work[s].in.count = count)
Apply(s) == /\ work[s] # Idle /\ Holds(s) /\ Effect(work[s])
            /\ work' = [work EXCEPT ![s] = Idle]
            /\ UNCHANGED <<Environment, pending, ask, dropped>>
Drop(s) == /\ work[s] # Idle /\ ~Holds(s)
           /\ work' = [work EXCEPT ![s] = Idle] /\ dropped' = TRUE
           /\ UNCHANGED <<Environment, pending, ask, seen, applied>>

Finish(s) == Apply(s) \/ Drop(s)
Decide == Hold \/ Reject \/ \E s \in Slots : Admit(s) \/ Resume(s)
Next == \/ Leave \/ Relock \/ Return \/ Unlock \/ Switch \/ Wipe \/ Cancel
        \/ Record \/ Decide \/ Accept \/ Decline \/ Expire
        \/ \E k \in Kinds : Arrive(k)
        \/ \E s \in Slots : Finish(s)
        \/ UNCHANGED vars
Spec == /\ Init /\ [][Next]_vars /\ WF_vars(Decide) /\ WF_vars(Expire)
        /\ \A s \in Slots : WF_vars(Finish(s))

\* The rule. No effect runs while locked. Each runs in the unlocked session its
\* request came in, or that the unlock it waited for opened, and in the same
\* mode. A resumed import runs only once the user agreed, and nothing runs twice.
NoLockedEffect == ~seen.underLock
SameSession == ~seen.stale
SameMode == ~seen.crossed
AsksFirst == ~seen.unasked
ActsOnce == ~seen.again

\* These two are expected to fail. Their traces show that the checked rule still
\* lets every request act in every way it should, and that it does drop some.
Ways == {<<k, "open">> : k \in Kinds}
        \union {<<"payment", "resumed">>, <<"import", "confirmed">>}
SomeWayUnused == applied # Ways
NeverDropped == ~dropped

\* Admitted work always settles. In the foreground a new request is decided, one
\* that waited is taken up or dropped once the app is unlocked, and a question
\* from an ended session goes away.
Busy == \A s \in Slots : work[s] # Idle
Settles == \A s \in Slots : work[s] # Idle ~> work[s] = Idle
Decided == (pending.stage = "arrived") ~>
           (pending.stage # "arrived" \/ ~active \/ Busy)
Resumes == (pending.stage = "waiting" /\ ~locked) ~>
           (pending.stage # "waiting" \/ locked \/ ~active \/ Busy)
Expires == (ask # Idle /\ ~Current(ask)) ~> (ask = Idle \/ Current(ask))
=============================================================================
