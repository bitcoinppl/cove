------------------------------ MODULE CoinMax ------------------------------
EXTENDS Naturals
CONSTANTS DrainMax, MatchShown, RecheckFee, RecheckLocks, ClearMax
VARIABLES locked, screen, tx, stage, rechecked, refused

vars == <<locked, screen, tx, stage, rechecked, refused>>

\* Each input costs 2. The small coin is worth exactly that, so spending it
\* raises the fee of Max and leaves its amount alone.
Coins == {"large", "medium", "small"}
Value(S) == (IF "large" \in S THEN 6 ELSE 0) + (IF "medium" \in S THEN 5 ELSE 0)
            + (IF "small" \in S THEN 2 ELSE 0)
Fee(S) == (IF "large" \in S THEN 2 ELSE 0) + (IF "medium" \in S THEN 2 ELSE 0)
          + (IF "small" \in S THEN 2 ELSE 0)
Pays(S) == Value(S) > Fee(S)
Rest(S) == Value(S) - Fee(S)
Available == Coins \ locked

ASSUME /\ DrainMax \in BOOLEAN /\ MatchShown \in BOOLEAN /\ RecheckFee \in BOOLEAN
       /\ RecheckLocks \in BOOLEAN /\ ClearMax \in BOOLEAN

\* screen is what the user sees before Next, with the fee the warnings were
\* about. tx is the transaction under construction and then the one shown for
\* approval. saw is what the wallet could spend when it was built, and late the
\* locks at approval.
Blank == [kind |-> "none", coins |-> {}, amount |-> 0, fee |-> 0]
NoTx == [inputs |-> {}, amount |-> 0, fee |-> 0, change |-> 0, saw |-> {}, late |-> {}]

Init == /\ locked = {} /\ screen = Blank /\ tx = NoTx /\ stage = "edit"
        /\ rechecked = "no" /\ refused = FALSE

\* Locks are written outside the sender, so one can change between any two steps
ToggleLock(c) == /\ locked' = IF c \in locked THEN locked \ {c} ELSE locked \cup {c}
                 /\ UNCHANGED <<screen, tx, stage, rechecked, refused>>

Show(kind, coins, amount, fee) ==
    /\ stage = "edit"
    /\ screen' = [kind |-> kind, coins |-> coins, amount |-> amount, fee |-> fee]
    /\ rechecked' = "no"
    /\ UNCHANGED <<locked, tx, stage, refused>>

\* Automatic selection skips a coin that costs as much as it adds
Automatic(S, n) == /\ S # {} /\ S \subseteq {c \in Available : Pays({c})}
                   /\ Rest(S) >= n

EnterAmount(n) == \E S \in SUBSET Coins : Automatic(S, n) /\ Show("amount", {}, n, Fee(S))
ChooseMax == Pays(Available) /\ Show("max", {}, Rest(Available), Fee(Available))

\* Picking coins after Max must drop the fee of the whole-wallet Max
PickCoins(S, n) ==
    /\ S # {} /\ S \subseteq Available /\ Pays(S) /\ n <= Rest(S)
    /\ Show("coins", S, n, IF ~ClearMax /\ screen.kind = "max" THEN screen.fee ELSE Fee(S))

Build(S, n) == /\ tx' = [inputs |-> S, amount |-> n, fee |-> Fee(S),
                         change |-> Rest(S) - n, saw |-> Available, late |-> {}]
               /\ stage' = "built"
               /\ UNCHANGED <<locked, screen, rechecked, refused>>

BuildAmount == \E S \in SUBSET Coins :
                   Automatic(S, screen.amount) /\ Build(S, screen.amount)
Construct == /\ stage = "edit"
             /\ \/ screen.kind = "amount" /\ BuildAmount
                \/ screen.kind = "max" /\ ~DrainMax /\ BuildAmount
                \/ /\ screen.kind = "max" /\ DrainMax /\ Pays(Available)
                   /\ Build(Available, Rest(Available))
                \/ /\ screen.kind = "coins" /\ screen.coins \subseteq Available
                   /\ Build(screen.coins, screen.amount)

LockedInput == tx.inputs \cap locked # {}
Outdated == /\ screen.kind = "max"
            /\ \/ MatchShown /\ tx.amount # screen.amount
               \/ RecheckFee /\ tx.fee # screen.fee
Costlier == RecheckFee /\ screen.kind # "max" /\ tx.fee > screen.fee

Refuse == /\ stage = "built" /\ RecheckLocks /\ LockedInput
          /\ stage' = "edit" /\ tx' = NoTx /\ refused' = TRUE
          /\ UNCHANGED <<locked, screen, rechecked>>

\* A Max that no longer matches the screen is drained again before approval
Refresh == /\ stage = "built" /\ ~(RecheckLocks /\ LockedInput) /\ Outdated
           /\ stage' = "edit" /\ tx' = NoTx /\ rechecked' = "max"
           /\ screen' = IF Pays(Available)
                            THEN [kind |-> "max", coins |-> {}, amount |-> Rest(Available),
                                  fee |-> Fee(Available)]
                            ELSE Blank
           /\ UNCHANGED <<locked, refused>>

\* Any other send that costs more is checked again at the fee it pays
Requote == /\ stage = "built" /\ ~(RecheckLocks /\ LockedInput) /\ Costlier
           /\ stage' = "edit" /\ tx' = NoTx /\ rechecked' = "fee"
           /\ screen' = [screen EXCEPT !.fee = tx.fee]
           /\ UNCHANGED <<locked, refused>>

Approve == /\ stage = "built"
           /\ ~(RecheckLocks /\ LockedInput) /\ ~Outdated /\ ~Costlier
           /\ stage' = "approval" /\ tx' = [tx EXCEPT !.late = locked]
           /\ UNCHANGED <<locked, screen, rechecked, refused>>

Back == /\ stage = "approval" /\ stage' = "edit" /\ tx' = NoTx
        /\ UNCHANGED <<locked, screen, rechecked, refused>>

Next == \/ \E c \in Coins : ToggleLock(c)
        \/ \E n \in 1..7 : EnterAmount(n)
        \/ ChooseMax
        \/ \E S \in SUBSET Coins : \E n \in 1..7 : PickCoins(S, n)
        \/ Construct \/ Refuse \/ Refresh \/ Requote \/ Approve \/ Back
Spec == Init /\ [][Next]_vars

TypeOK == /\ locked \subseteq Coins /\ stage \in {"edit", "built", "approval"}
          /\ screen.kind \in {"none", "amount", "max", "coins"}
          /\ screen.coins \subseteq Coins /\ screen.amount \in 0..7 /\ screen.fee \in 0..6
          /\ tx.inputs \subseteq Coins /\ tx.saw \subseteq Coins /\ tx.late \subseteq Coins
          /\ tx.amount \in 0..7 /\ tx.fee \in 0..6 /\ tx.change \in 0..7
          /\ rechecked \in {"no", "max", "fee"} /\ refused \in BOOLEAN

Approved == stage = "approval"
Accounted == Approved => Value(tx.inputs) = tx.amount + tx.fee + tx.change
ApprovedUnlocked == Approved => tx.inputs \cap tx.late = {}
MaxIsEverything == Approved /\ screen.kind = "max" => tx.inputs = tx.saw /\ tx.change = 0
ShownAmount == Approved => tx.amount = screen.amount
OnlyPicked == Approved /\ screen.kind = "coins" => tx.inputs = screen.coins
CheckedFee == Approved => tx.fee <= screen.fee
ShownFee == Approved /\ screen.kind = "coins" => tx.fee = screen.fee

\* Each witness configuration must violate one of these, which shows that the
\* checked rules still let the payment through
NeverMaxWithSmall == ~(Approved /\ screen.kind = "max" /\ "small" \in tx.inputs)
NeverPickedWithChange == ~(Approved /\ screen.kind = "coins" /\ tx.change > 0)
NeverAfterRefresh == ~(Approved /\ rechecked = "max")
NeverAfterRequote == ~(Approved /\ rechecked = "fee")
NeverAfterRefusal == ~(Approved /\ refused /\ locked # {})
=============================================================================
