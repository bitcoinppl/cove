------------------------------ MODULE Draft ------------------------------
EXTENDS Naturals
CONSTANTS Atomic, MatchLifetime
VARIABLES a, b, owner, index, winners, prune, graph, serial, sameWallet, stale
vars == <<a, b, owner, index, winners, prune, graph, serial, sameWallet, stale>>

\* One txid, two saves and at most two row lifetimes. 3 is an outstanding
\* non-atomic read. 1 and 2 are cached identifiers of successful inserts.
Init == /\ a = 0 /\ b = 0 /\ owner = 0 /\ index = {}
        /\ winners = {} /\ prune = 0 /\ graph = FALSE
        /\ serial = 0 /\ stale = FALSE /\ sameWallet \in {TRUE, FALSE}

Wallet(id) == IF sameWallet THEN 1 ELSE id

Save(pc, other, id) ==
    /\ UNCHANGED <<other, prune, graph, sameWallet, stale>>
    /\ serial < 2
    /\ \/ /\ ~Atomic /\ pc = 0 /\ owner = 0 /\ pc' = 3
          /\ UNCHANGED <<owner, index, winners, serial>>
       \/ /\ IF Atomic THEN (pc = 0 /\ owner = 0) ELSE pc = 3
          /\ serial' = serial + 1 /\ pc' = serial + 1 /\ owner' = id
          /\ index' = index \cup {Wallet(id)} /\ winners' = winners \cup {id}
       \/ /\ pc = 0 /\ owner # 0 /\ pc' = IF Wallet(owner) = Wallet(id) THEN 4 ELSE 5
          /\ UNCHANGED <<owner, index, winners, serial>>

Settle == /\ ~graph /\ graph' = TRUE
          /\ UNCHANGED <<a, b, owner, index, winners, prune, serial, sameWallet, stale>>
Inspect == /\ graph /\ owner # 0 /\ prune = 0 /\ prune' = serial
           /\ UNCHANGED <<a, b, owner, index, winners, graph, serial, sameWallet, stale>>

\* An independent user deletion leaves a session or prune holding its ID.
Delete(id) == /\ owner # 0 /\ id \in {1,2} /\ (~MatchLifetime \/ id = serial)
              /\ owner' = 0 /\ index' = index \ {Wallet(owner)} /\ winners' = {}
              /\ stale' = (stale \/ id # serial)
              /\ UNCHANGED <<a, b, graph, serial, prune, sameWallet>>

Crash == /\ a' = 0 /\ b' = 0 /\ prune' = 0
         /\ UNCHANGED <<owner, index, winners, graph, serial, sameWallet, stale>>

Next == Save(a, b, 1) \/ Save(b, a, 2) \/ Settle \/ Inspect \/ Crash
        \/ Delete(serial) \/ Delete(prune)
        \/ (Wallet(owner) = Wallet(1) /\ Delete(a))
        \/ (Wallet(owner) = Wallet(2) /\ Delete(b))
Unique == winners = (IF owner = 0 THEN {} ELSE {owner})
Indexed == index = (IF owner = 0 THEN {} ELSE {Wallet(owner)})
Lifetime == ~stale
==========================================================================
