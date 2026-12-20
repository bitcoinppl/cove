------------------------------ MODULE Draft ------------------------------
EXTENDS Naturals
CONSTANT Atomic
VARIABLES a, b, owner, index, winners, prune, graph
vars == <<a, b, owner, index, winners, prune, graph>>

\* Two hardware send flows for the same transaction ID. A deletion ends
\* the current row's lifetime. The index is a set of wallet owners.
Init == /\ a = 0 /\ b = 0 /\ owner = 0 /\ index = {}
        /\ winners = {} /\ prune = 0 /\ graph = FALSE

Save(pc, other, id) ==
    /\ UNCHANGED <<other, prune, graph>>
    /\ \/ /\ ~Atomic /\ pc = 0 /\ owner = 0 /\ pc' = 1
          /\ UNCHANGED <<owner, index, winners>>
       \/ /\ IF Atomic THEN (pc = 0 /\ owner = 0) ELSE pc = 1
          /\ pc' = 2 /\ owner' = id
          /\ index' = index \cup {id} /\ winners' = winners \cup {id}
       \/ /\ pc = 0 /\ owner # 0 /\ pc' = 3
          /\ UNCHANGED <<owner, index, winners>>

Settle == /\ ~graph /\ graph' = TRUE
          /\ UNCHANGED <<a, b, owner, index, winners, prune>>

Inspect == /\ graph /\ owner # 0 /\ prune = 0 /\ prune' = owner
           /\ UNCHANGED <<a, b, owner, index, winners, graph>>

Delete == /\ prune # 0 /\ prune' = 0
          /\ owner' = 0 /\ index' = index \ {owner} /\ winners' = {}
          /\ UNCHANGED <<a, b, graph>>

Crash == /\ a' = 0 /\ b' = 0 /\ prune' = 0
         /\ UNCHANGED <<owner, index, winners, graph>>

Next == Save(a, b, 1) \/ Save(b, a, 2) \/ Settle \/ Inspect \/ Delete \/ Crash
Unique == winners = (IF owner = 0 THEN {} ELSE {owner})
Indexed == index = winners
==========================================================================
