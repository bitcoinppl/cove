----------------------------- MODULE Payjoin -----------------------------
EXTENDS Naturals
CONSTANT Serialize
VARIABLES actor, row, offered, sent, writer, marker, node, disk, done, event, choice, reused
vars == <<actor, row, offered, sent, writer, marker, node, disk, done, event, choice, reused>>

\* Two requests offer the same coin. One wallet actor handles setup. The
\* event log mutex serializes late POST replies, fallback and proposal.
Init == /\ actor = 0 /\ row = 0 /\ offered = FALSE /\ sent = FALSE
        /\ writer = 0 /\ marker = 0 /\ node = 0 /\ disk = 0
        /\ done = FALSE /\ choice = 0 /\ event = FALSE /\ reused = FALSE

Check(id) == /\ actor = 0 /\ row = 0 /\ ~done /\ actor' = id
             /\ UNCHANGED <<row, offered, sent, writer, marker, node, disk, done, event, choice, reused>>
Create == /\ actor \in {1, 2} /\ row' = actor /\ actor' = 3
          /\ UNCHANGED <<offered, sent, writer, marker, node, disk, done, event, choice, reused>>
ReadHistory == /\ actor = 3 /\ actor' = IF offered THEN 6 ELSE 4
               /\ UNCHANGED <<row, offered, sent, writer, marker, node, disk, done, event, choice, reused>>
Reserve == /\ actor = 4 /\ actor' = 5 /\ offered' = TRUE /\ reused' = offered
           /\ UNCHANGED <<row, sent, writer, marker, node, disk, done, event, choice>>
Post == /\ actor = 5 /\ actor' = 7 /\ sent' = TRUE
        /\ UNCHANGED <<row, offered, writer, marker, node, disk, done, event, choice, reused>>

\* 1 is the signed Original, 2 is one exact proposal. A build failure
\* or restart before a recoverable POST can only choose the Original.
\* An event writer retains a snapshot taken before a terminal decision.
EventRead == /\ actor = 7 /\ marker = 0 /\ ~event /\ (~Serialize \/ writer = 0)
             /\ event' = TRUE
             /\ UNCHANGED <<actor, row, offered, sent, writer, marker, node, disk, done, choice, reused>>
EventWrite == /\ event /\ event' = FALSE /\ marker' = 0
              /\ UNCHANGED <<actor, row, offered, sent, writer, node, disk, done, choice, reused>>

ReadIntent(k) == /\ (~Serialize \/ ~event)
    /\ actor \in {6, 7} /\ writer = 0 /\ marker = 0
    /\ (k = 1 \/ sent) /\ writer' = k
    /\ UNCHANGED <<actor, row, offered, sent, marker, node, disk, done, event, choice, reused>>
Commit == /\ writer # 0 /\ marker' = writer /\ writer' = 0
          /\ choice' = IF choice = 0 THEN writer ELSE choice
          /\ UNCHANGED <<actor, row, offered, sent, node, disk, done, event, reused>>
Accept == /\ marker # 0 /\ node' = marker
          /\ UNCHANGED <<actor, row, offered, sent, writer, marker, disk, done, event, choice, reused>>
Persist == /\ node # 0 /\ ~done /\ disk' = node
           /\ UNCHANGED <<actor, row, offered, sent, writer, marker, node, done, event, choice, reused>>
Clear == /\ disk # 0 /\ ~done /\ row' = 0 /\ marker' = 0 /\ done' = TRUE /\ actor' = 0
         /\ UNCHANGED <<offered, sent, writer, node, disk, event, choice, reused>>

Crash == /\ actor' = IF row = 0 THEN 0 ELSE IF sent THEN 7 ELSE 6
         /\ writer' = 0 /\ event' = FALSE
         /\ UNCHANGED <<row, offered, sent, marker, node, disk, done, choice, reused>>

\* After settlement a reorg can make the coin selectable again. Its
\* history still prevents another offer even if a new session is created.
Disconnect == /\ done /\ disk' = 0 /\ node' = 0 /\ done' = FALSE
              /\ sent' = FALSE /\ choice' = 0 /\ event' = FALSE
              /\ UNCHANGED <<actor, row, offered, writer, marker, reused>>

Next == EventRead \/ EventWrite \/ Disconnect \/ Check(1) \/ Check(2) \/ Create \/ ReadHistory \/ Reserve \/ Post
        \/ ReadIntent(1) \/ ReadIntent(2) \/ Commit \/ Accept \/ Persist \/ Clear \/ Crash
Reserved == ~reused /\ (sent => offered)
Stable == /\ (choice # 0 /\ ~done) => (row # 0 /\ marker = choice)
          /\ (node # 0 => node = choice)
Saved == done => (row = 0 /\ disk = node /\ node # 0)
==========================================================================
