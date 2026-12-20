------------------------------- MODULE Locks -------------------------------
EXTENDS Naturals
CONSTANTS AtomicToggle, MergeLabel, Recheck, IgnoreSpent
VARIABLES locked, first, second, edit, payment, expected, spent, violation
vars == <<locked, first, second, edit, payment, expected, spent, violation>>

Init == /\ locked = FALSE /\ expected = FALSE
        /\ first = 0 /\ second = 0 /\ edit = 0 /\ payment = 0
        /\ violation = FALSE /\ spent = FALSE

\* The two callers can each have a read outstanding. 1 means set the lock,
\* 2 means clear it. With one writer the decision moves into the commit.
Toggle(pc, other) ==
    /\ UNCHANGED <<other, edit, payment, spent, violation>>
    /\ \/ /\ ~AtomicToggle /\ pc = 0
          /\ pc' = IF locked THEN 2 ELSE 1
          /\ UNCHANGED <<locked, expected>>
       \/ /\ IF AtomicToggle THEN pc = 0 ELSE pc \in {1, 2}
          /\ pc' = 3
          /\ locked' = IF AtomicToggle THEN ~locked ELSE pc = 1
          /\ expected' = ~expected

\* A generated label edit or deletion does not request a lock change.
Edit ==
    /\ UNCHANGED <<first, second, payment, expected, spent, violation>>
    /\ \/ /\ edit = 0 /\ edit' = IF locked THEN 2 ELSE 1
          /\ UNCHANGED locked
       \/ /\ edit \in {1, 2} /\ edit' = 3
          /\ locked' = IF MergeLabel THEN locked ELSE edit = 2

\* The admission point is the last lock read before signing or dispatch.
Pay ==
    /\ UNCHANGED <<first, second, edit, locked, expected, spent>>
    /\ \/ /\ payment = 0 /\ ~locked /\ payment' = 1 /\ UNCHANGED violation
       \/ /\ payment = 1 /\ (~Recheck \/ ~locked \/ (IgnoreSpent /\ spent))
          /\ payment' = 2 /\ violation' = locked

\* A different pending payment can remove the coin from the unspent set.
Conflict == /\ payment = 1 /\ ~spent /\ spent' = TRUE
            /\ UNCHANGED <<locked, first, second, edit, payment, expected, violation>>

Next == Conflict \/ Toggle(first, second) \/ Toggle(second, first) \/ Edit \/ Pay \/ UNCHANGED vars
Preserved == locked = expected
Admitted == ~violation
=============================================================================
