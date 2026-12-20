------------------------------ MODULE Chain ------------------------------
EXTENDS Naturals
CONSTANT LockFirst
VARIABLES graph, disk, oldLock, sampled, copied, phase, draft, pending, stale, bad
vars == <<graph, disk, oldLock, sampled, copied, phase, draft, pending, stale, bad>>

\* The old spend (0) has locked change. Its replacement can be pending (1)
\* or confirmed (2). A scan may disconnect its block.
Init == /\ graph = 0 /\ disk = 0 /\ phase = "idle"
        /\ oldLock = TRUE /\ sampled = FALSE /\ copied = FALSE
        /\ draft = TRUE /\ pending = 0 /\ stale = FALSE /\ bad = FALSE

\* Coin control can still edit the old key outside the wallet actor.
EditOld == /\ oldLock' = ~oldLock
           /\ UNCHANGED <<graph, disk, sampled, copied, phase, draft, pending, stale, bad>>

Broadcast == /\ phase = "idle" /\ graph = 0 /\ graph' = 1
             /\ phase' = IF LockFirst THEN "read" ELSE "early"
             /\ UNCHANGED <<disk, oldLock, sampled, copied, draft, pending, stale, bad>>

\* In the old broadcast order SQLite could already list the new spend
\* before the first redb read. Record the obligation at that boundary.
EarlyCommit == /\ phase = "early" /\ disk' = graph /\ phase' = "read"
               /\ sampled' = oldLock
               /\ UNCHANGED <<graph, oldLock, copied, draft, pending, stale, bad>>

Read == /\ phase = "read" /\ sampled' = oldLock /\ phase' = "copy"
        /\ UNCHANGED <<graph, disk, oldLock, copied, draft, pending, stale, bad>>

Copy == /\ phase = "copy" /\ copied' = (copied \/ sampled)
        /\ phase' = IF disk = 0 THEN "commit" ELSE "idle"
        /\ UNCHANGED <<graph, disk, oldLock, sampled, draft, pending, stale, bad>>

Persist == /\ phase = "commit" /\ disk' = graph /\ phase' = "idle"
           /\ UNCHANGED <<graph, oldLock, sampled, copied, draft, pending, stale, bad>>

\* One response may be in flight across broadcast. A scan that only
\* changes confirmations has no listed predecessor to copy from.
Start == /\ phase = "idle" /\ pending = 0 /\ pending' \in {1, 2}
         /\ UNCHANGED <<graph, disk, oldLock, sampled, copied, phase, draft, stale, bad>>
Invalidate == /\ phase = "idle" /\ pending # 0 /\ stale' = TRUE
              /\ UNCHANGED <<graph, disk, oldLock, sampled, copied, phase, draft, pending, bad>>
Apply == /\ phase = "idle" /\ pending # 0 /\ pending' = 0 /\ stale' = FALSE
         /\ graph' = IF stale THEN graph ELSE pending
         /\ phase' = IF stale THEN "idle" ELSE IF graph = 0 THEN "read" ELSE "commit"
         /\ UNCHANGED <<disk, oldLock, sampled, copied, draft, bad>>

\* A conflicting fee bump can stay until the spend confirms.
Prune == /\ phase = "idle" /\ graph = 2 /\ draft /\ draft' = FALSE
         /\ bad' = (bad \/ disk # 2)
         /\ UNCHANGED <<graph, disk, oldLock, sampled, copied, phase, pending, stale>>

Crash == /\ phase' = "idle" /\ graph' = disk /\ pending' = 0 /\ stale' = FALSE
         /\ bad' = (bad \/ (disk # 0 /\ sampled /\ ~copied))
         /\ UNCHANGED <<disk, oldLock, sampled, copied, draft>>

Next == Broadcast \/ EditOld \/ EarlyCommit \/ Read \/ Copy \/ Persist
        \/ Start \/ Invalidate \/ Apply \/ Prune \/ Crash
SafeRecovery == ~bad
ConsistentView == phase # "idle" \/ graph = disk
==========================================================================
