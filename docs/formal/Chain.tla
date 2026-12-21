------------------------------ MODULE Chain ------------------------------
EXTENDS Naturals
CONSTANTS LockFirst, AbortOnFailure, CheckGeneration, FollowFork
VARIABLES graph, disk, oldLock, sampled, copied, phase, draft, pending, stale, bad
vars == <<graph, disk, oldLock, sampled, copied, phase, draft, pending, stale, bad>>

\* The old spend (0) has locked change. Its replacement can be pending (1)
\* or confirmed (2). A scan may disconnect its block.
\* 0 is a pending predecessor, 3 a confirmed one displaced on a fork.
Init == /\ graph \in {0,3} /\ disk = graph /\ phase = "idle"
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
        /\ phase' = IF disk \in {0,3} THEN "commit" ELSE "idle"
        /\ UNCHANGED <<graph, disk, oldLock, sampled, draft, pending, stale, bad>>

\* A failed lock transfer discards the preview. Continuing to commit
\* instead leaves the newly selected output spendable after restart.
CopyFailed == /\ phase = "copy" /\ sampled /\ disk \in {0,3}
              /\ phase' = IF AbortOnFailure THEN "idle" ELSE "commit"
              /\ graph' = IF AbortOnFailure THEN disk ELSE graph
              /\ UNCHANGED <<disk, oldLock, sampled, copied, draft, pending, stale, bad>>

Persist == /\ phase = "commit" /\ disk' = graph /\ phase' = "idle"
           /\ UNCHANGED <<graph, oldLock, sampled, copied, draft, pending, stale, bad>>

\* One response may be in flight across broadcast. A scan that only
\* changes confirmations has no listed predecessor to copy from.
Start == /\ phase = "idle" /\ pending = 0 /\ pending' \in {1, 2}
         /\ UNCHANGED <<graph, disk, oldLock, sampled, copied, phase, draft, stale, bad>>
Invalidate == /\ phase = "idle" /\ pending # 0 /\ stale' = TRUE
              /\ UNCHANGED <<graph, disk, oldLock, sampled, copied, phase, draft, pending, bad>>
Apply == /\ phase = "idle" /\ pending # 0 /\ pending' = 0 /\ stale' = FALSE
         /\ graph' = IF stale /\ CheckGeneration THEN graph ELSE pending
         /\ bad' = (bad \/ (stale /\ ~CheckGeneration /\ graph # pending))
         /\ phase' = IF stale /\ CheckGeneration THEN "idle"
                     ELSE IF graph = 0 \/ (graph = 3 /\ FollowFork) THEN "read"
                     ELSE "commit"
         /\ sampled' = IF graph = 3 /\ ~FollowFork /\ ~stale THEN oldLock ELSE sampled
         /\ UNCHANGED <<disk, oldLock, copied, draft>>

\* A conflicting fee bump can stay until the spend confirms.
Prune == /\ phase = "idle" /\ graph = 2 /\ draft /\ draft' = FALSE
         /\ bad' = (bad \/ disk # 2)
         /\ UNCHANGED <<graph, disk, oldLock, sampled, copied, phase, pending, stale>>

Crash == /\ phase' = "idle" /\ graph' = disk /\ pending' = 0 /\ stale' = FALSE
         /\ bad' = (bad \/ (disk \in {1,2} /\ sampled /\ ~copied))
         /\ UNCHANGED <<disk, oldLock, sampled, copied, draft>>

Next == Broadcast \/ EditOld \/ EarlyCommit \/ Read \/ Copy \/ CopyFailed \/ Persist
        \/ Start \/ Invalidate \/ Apply \/ Prune \/ Crash
SafeRecovery == ~bad
ConsistentView == phase # "idle" \/ graph = disk
==========================================================================
