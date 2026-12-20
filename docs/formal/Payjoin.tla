----------------------------- MODULE Payjoin -----------------------------
EXTENDS Naturals
VARIABLES actor, row, offered, sent, writer, marker, node, disk, done, reused
vars == <<actor, row, offered, sent, writer, marker, node, disk, done, reused>>

\* Two requests offer the same coin. One wallet actor handles setup. The
\* event log mutex serializes late POST replies, fallback and proposal.
Init == /\ actor = 0 /\ row = 0 /\ offered = FALSE /\ sent = FALSE
        /\ writer = 0 /\ marker = 0 /\ node = 0 /\ disk = 0
        /\ done = FALSE /\ reused = FALSE

Check(id) == /\ actor = 0 /\ row = 0 /\ ~done /\ actor' = id
             /\ UNCHANGED <<row, offered, sent, writer, marker, node, disk, done, reused>>
Create == /\ actor \in {1, 2} /\ row' = actor /\ actor' = 3
          /\ UNCHANGED <<offered, sent, writer, marker, node, disk, done, reused>>
ReadHistory == /\ actor = 3 /\ actor' = IF offered THEN 6 ELSE 4
               /\ UNCHANGED <<row, offered, sent, writer, marker, node, disk, done, reused>>
Reserve == /\ actor = 4 /\ actor' = 5 /\ offered' = TRUE /\ reused' = offered
           /\ UNCHANGED <<row, sent, writer, marker, node, disk, done>>
Post == /\ actor = 5 /\ actor' = 7 /\ sent' = TRUE
        /\ UNCHANGED <<row, offered, writer, marker, node, disk, done, reused>>

\* 1 is the signed Original, 2 is one exact proposal. A build failure
\* or restart before a recoverable POST can only choose the Original.
ReadIntent(k) ==
    /\ actor \in {6, 7} /\ writer = 0 /\ marker = 0
    /\ (k = 1 \/ sent) /\ writer' = k
    /\ UNCHANGED <<actor, row, offered, sent, marker, node, disk, done, reused>>
Commit == /\ writer # 0 /\ marker' = writer /\ writer' = 0
          /\ UNCHANGED <<actor, row, offered, sent, node, disk, done, reused>>
Accept == /\ marker # 0 /\ node' = marker
          /\ UNCHANGED <<actor, row, offered, sent, writer, marker, disk, done, reused>>
Persist == /\ node # 0 /\ ~done /\ disk' = node
           /\ UNCHANGED <<actor, row, offered, sent, writer, marker, node, done, reused>>
Clear == /\ disk # 0 /\ ~done /\ row' = 0 /\ marker' = 0 /\ done' = TRUE /\ actor' = 0
         /\ UNCHANGED <<offered, sent, writer, node, disk, reused>>

Crash == /\ actor' = IF row = 0 THEN 0 ELSE IF sent THEN 7 ELSE 6
         /\ writer' = 0
         /\ UNCHANGED <<row, offered, sent, marker, node, disk, done, reused>>

\* After settlement a reorg can make the coin selectable again. Its
\* history still prevents another offer even if a new session is created.
Disconnect == /\ done /\ disk' = 0 /\ node' = 0 /\ done' = FALSE
              /\ sent' = FALSE
              /\ UNCHANGED <<actor, row, offered, writer, marker, reused>>

Next == Disconnect \/ Check(1) \/ Check(2) \/ Create \/ ReadHistory \/ Reserve \/ Post
        \/ ReadIntent(1) \/ ReadIntent(2) \/ Commit \/ Accept \/ Persist \/ Clear \/ Crash
Reserved == ~reused /\ (sent => offered)
Stable == (node # 0 /\ ~done) => (row # 0 /\ marker = node)
Saved == done => (row = 0 /\ disk = node /\ node # 0)
==========================================================================
