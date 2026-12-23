------------------------- MODULE WalletDeletion -------------------------
EXTENDS Naturals, Sequences
CONSTANTS Order, FailureSays, Removes
VARIABLES left, other, step, running, confirmed, returned, crashed, failed

vars == <<left, other, step, running, confirmed, returned, crashed, failed>>

\* Everything one wallet keeps on the device. "backup" is the copy of the store
\* that the encryption update keeps until the next launch. "row" is the metadata
\* row that lists the wallet, the only thing a user can start a deletion from.
Items == {"keys", "backup", "store", "data", "drafts", "selection", "row"}

Stages ==
  CASE Order = "app" ->
         <<"keys", "backup", "store", "data", "drafts", "selection", "row">>
    [] Order = "backupKept" ->
         <<"keys", "store", "data", "drafts", "selection", "row">>
    [] Order = "backupAfterStore" ->
         <<"keys", "store", "backup", "data", "drafts", "selection", "row">>
    [] Order = "rowFirst" ->
         <<"row", "keys", "backup", "store", "data", "drafts", "selection">>
    [] Order = "keysLast" ->
         <<"backup", "store", "data", "drafts", "selection", "keys", "row">>

ASSUME /\ Order \in {"app", "backupKept", "backupAfterStore", "rowFirst", "keysLast"}
       /\ FailureSays \in {"failed", "deleted"}
       /\ Removes \in {"own", "all"}

\* step is 0 with no deletion running, otherwise the next stage to run. One past the
\* last stage, everything is gone and only the answer to the user is left.
\* confirmed, returned, crashed and failed are history kept for the invariants.
Init == /\ left \in {Items, Items \ {"backup"}}
        /\ other = Items /\ step = 0 /\ running = TRUE
        /\ confirmed = FALSE /\ returned = FALSE
        /\ crashed = FALSE /\ failed = FALSE

\* A wallet with no row is already absent, so the request succeeds at once
Request == /\ running /\ step = 0
           /\ IF "row" \in left THEN step' = 1 /\ UNCHANGED confirmed
                                ELSE confirmed' = TRUE /\ UNCHANGED step
           /\ UNCHANGED <<left, other, running, returned, crashed, failed>>

RunStage == /\ running /\ step \in 1..Len(Stages)
            /\ left' = left \ {Stages[step]}
            /\ other' = IF Removes = "all" THEN other \ {Stages[step]} ELSE other
            /\ step' = step + 1
            /\ UNCHANGED <<running, confirmed, returned, crashed, failed>>

Report == /\ running /\ step = Len(Stages) + 1 /\ step' = 0 /\ confirmed' = TRUE
          /\ UNCHANGED <<left, other, running, returned, crashed, failed>>

\* A stage that cannot finish ends the request and leaves the rest for a retry
FailStage == /\ running /\ step \in 1..Len(Stages) /\ step' = 0 /\ failed' = TRUE
             /\ confirmed' = (confirmed \/ FailureSays = "deleted")
             /\ UNCHANGED <<left, other, running, returned, crashed>>

Crash == /\ running /\ running' = FALSE /\ step' = 0
         /\ crashed' = (crashed \/ step > 0)
         /\ UNCHANGED <<left, other, confirmed, returned, failed>>

\* A launch that finds a backup and no store makes the backup the store again.
\* With both present it drops the backup, or keeps both if it cannot check the store.
Launch == /\ ~running /\ running' = TRUE
          /\ IF "backup" \in left /\ "store" \notin left
               THEN /\ left' = (left \ {"backup"}) \cup {"store"}
                    /\ returned' = TRUE
               ELSE /\ left' \in {left, left \ {"backup"}}
                    /\ UNCHANGED returned
          /\ UNCHANGED <<other, step, confirmed, crashed, failed>>

Next == Request \/ RunStage \/ Report \/ FailStage \/ Crash \/ Launch
Spec == Init /\ [][Next]_vars

TypeOK == /\ left \subseteq Items /\ other \subseteq Items
          /\ step \in 0..(Len(Stages) + 1) /\ running \in BOOLEAN
          /\ confirmed \in BOOLEAN /\ returned \in BOOLEAN
          /\ crashed \in BOOLEAN /\ failed \in BOOLEAN

SuccessMeansGone == confirmed => left = {}
LeftoversKeepTheRow == left # {} => "row" \in left
KeysGoFirst == "store" \notin left => "keys" \notin left
NothingComesBack == ~returned
OtherWalletUntouched == other = Items

\* Each witness configuration must violate one of these, which shows that the
\* model reaches the interrupted cases the invariants are about
NeverFinishesAfterCrash == ~(confirmed /\ crashed)
NeverFinishesAfterFailure == ~(confirmed /\ failed)
NeverGoneUnreported == ~(left = {} /\ ~confirmed)
NeverHalfDeletedAtLaunch == ~(running /\ step = 0 /\ crashed /\ "row" \in left
                              /\ "store" \notin left)
=============================================================================
