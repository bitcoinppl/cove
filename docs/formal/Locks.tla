------------------------------- MODULE Locks -------------------------------
EXTENDS Naturals
CONSTANTS AtomicToggle, MergeLabel, Recheck
VARIABLES locked, first, second, edit, payment, expected, violation
vars == <<locked, first, second, edit, payment, expected, violation>>

Init == /\ locked = FALSE /\ expected = FALSE
        /\ first = 0 /\ second = 0 /\ edit = 0 /\ payment = 0
        /\ violation = FALSE

\* The two callers can each have a read outstanding. 1 means set the lock,
\* 2 means clear it. With one writer the decision moves into the commit.
Toggle(pc, other) ==
    /\ UNCHANGED <<other, edit, payment, violation>>
    /\ \/ /\ ~AtomicToggle /\ pc = 0
          /\ pc' = IF locked THEN 2 ELSE 1
          /\ UNCHANGED <<locked, expected>>
       \/ /\ IF AtomicToggle THEN pc = 0 ELSE pc \in {1, 2}
          /\ pc' = 3
          /\ locked' = IF AtomicToggle THEN ~locked ELSE pc = 1
          /\ expected' = ~expected

\* A generated label edit or deletion does not request a lock change.
Edit ==
    /\ UNCHANGED <<first, second, payment, expected, violation>>
    /\ \/ /\ edit = 0 /\ edit' = IF locked THEN 2 ELSE 1
          /\ UNCHANGED locked
       \/ /\ edit \in {1, 2} /\ edit' = 3
          /\ locked' = IF MergeLabel THEN locked ELSE edit = 2

\* The admission point is the last lock read before signing or dispatch.
Pay ==
    /\ UNCHANGED <<first, second, edit, locked, expected>>
    /\ \/ /\ payment = 0 /\ ~locked /\ payment' = 1 /\ UNCHANGED violation
       \/ /\ payment = 1 /\ (~Recheck \/ ~locked)
          /\ payment' = 2 /\ violation' = locked

Next == Toggle(first, second) \/ Toggle(second, first) \/ Edit \/ Pay \/ UNCHANGED vars
Preserved == locked = expected
Admitted == ~violation
=============================================================================
