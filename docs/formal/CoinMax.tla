------------------------------ MODULE CoinMax ------------------------------
EXTENDS Naturals
CONSTANTS DrainMax, MatchShown, RecheckLocks, ClearMax
VARIABLES locked, screen, tx, stage, refreshed, refused

vars == <<locked, screen, tx, stage, refreshed, refused>>

\* Each input costs 2, so the small coin is worth less than it costs to spend
Coins == {"large", "medium", "small"}
Value(S) == (IF "large" \in S THEN 6 ELSE 0) + (IF "medium" \in S THEN 5 ELSE 0)
            + (IF "small" \in S THEN 1 ELSE 0)
Fee(S) == (IF "large" \in S THEN 2 ELSE 0) + (IF "medium" \in S THEN 2 ELSE 0)
          + (IF "small" \in S THEN 2 ELSE 0)
Pays(S) == Value(S) > Fee(S)
Rest(S) == Value(S) - Fee(S)
Available == Coins \ locked

ASSUME /\ DrainMax \in BOOLEAN /\ MatchShown \in BOOLEAN
       /\ RecheckLocks \in BOOLEAN /\ ClearMax \in BOOLEAN

\* screen is what the user sees before Next. A plain amount shows no fee here,
\* because its coins are not known until the transaction is built. tx is the
\* transaction under construction and then the one shown for approval. saw is
\* what the wallet could spend when it was built, and late the locks at approval.
Blank == [kind |-> "none", coins |-> {}, amount |-> 0, fee |-> 0]
NoTx == [inputs |-> {}, amount |-> 0, fee |-> 0, change |-> 0, saw |-> {}, late |-> {}]

Init == /\ locked = {} /\ screen = Blank /\ tx = NoTx /\ stage = "edit"
        /\ refreshed = FALSE /\ refused = FALSE

\* Locks are written outside the sender, so one can change between any two steps
ToggleLock(c) == /\ locked' = IF c \in locked THEN locked \ {c} ELSE locked \cup {c}
                 /\ UNCHANGED <<screen, tx, stage, refreshed, refused>>

Show(kind, coins, amount, fee) ==
    /\ stage = "edit"
    /\ screen' = [kind |-> kind, coins |-> coins, amount |-> amount, fee |-> fee]
    /\ UNCHANGED <<locked, tx, stage, refreshed, refused>>

EnterAmount(n) == Show("amount", {}, n, 0)
ChooseMax == Pays(Available) /\ Show("max", {}, Rest(Available), Fee(Available))

\* Picking coins after Max must drop the fee of the whole-wallet Max
PickCoins(S, n) ==
    /\ S # {} /\ S \subseteq Available /\ Pays(S) /\ n <= Rest(S)
    /\ Show("coins", S, n, IF ~ClearMax /\ screen.kind = "max" THEN screen.fee ELSE Fee(S))

Build(S, n) == /\ tx' = [inputs |-> S, amount |-> n, fee |-> Fee(S),
                         change |-> Rest(S) - n, saw |-> Available, late |-> {}]
               /\ stage' = "built"
               /\ UNCHANGED <<locked, screen, refreshed, refused>>

\* Automatic selection skips a coin that costs more than it adds
BuildAmount == \E S \in SUBSET {c \in Available : Pays({c})} :
                   /\ S # {} /\ Rest(S) >= screen.amount /\ Build(S, screen.amount)
Construct == /\ stage = "edit"
         /\ \/ screen.kind = "amount" /\ BuildAmount
            \/ screen.kind = "max" /\ ~DrainMax /\ BuildAmount
            \/ /\ screen.kind = "max" /\ DrainMax /\ Pays(Available)
               /\ Build(Available, Rest(Available))
            \/ /\ screen.kind = "coins" /\ screen.coins \subseteq Available
               /\ Build(screen.coins, screen.amount)

LockedInput == tx.inputs \cap locked # {}
Outdated == screen.kind = "max" /\ tx.amount # screen.amount

Refuse == /\ stage = "built" /\ RecheckLocks /\ LockedInput
          /\ stage' = "edit" /\ tx' = NoTx /\ refused' = TRUE
          /\ UNCHANGED <<locked, screen, refreshed>>

\* A Max that no longer matches the screen is drained again before it can be approved
Refresh == /\ stage = "built" /\ ~(RecheckLocks /\ LockedInput) /\ MatchShown /\ Outdated
           /\ stage' = "edit" /\ tx' = NoTx /\ refreshed' = TRUE
           /\ screen' = IF Pays(Available)
                            THEN [kind |-> "max", coins |-> {}, amount |-> Rest(Available),
                                  fee |-> Fee(Available)]
                            ELSE Blank
           /\ UNCHANGED <<locked, refused>>

Approve == /\ stage = "built"
           /\ ~(RecheckLocks /\ LockedInput) /\ ~(MatchShown /\ Outdated)
           /\ stage' = "approval" /\ tx' = [tx EXCEPT !.late = locked]
           /\ UNCHANGED <<locked, screen, refreshed, refused>>

Back == /\ stage = "approval" /\ stage' = "edit" /\ tx' = NoTx
        /\ UNCHANGED <<locked, screen, refreshed, refused>>

Next == \/ \E c \in Coins : ToggleLock(c)
        \/ \E n \in 1..7 : EnterAmount(n)
        \/ ChooseMax
        \/ \E S \in SUBSET Coins : \E n \in 1..7 : PickCoins(S, n)
        \/ Construct \/ Refuse \/ Refresh \/ Approve \/ Back
Spec == Init /\ [][Next]_vars

TypeOK == /\ locked \subseteq Coins /\ stage \in {"edit", "built", "approval"}
          /\ screen.kind \in {"none", "amount", "max", "coins"}
          /\ screen.coins \subseteq Coins /\ screen.amount \in 0..7 /\ screen.fee \in 0..6
          /\ tx.inputs \subseteq Coins /\ tx.saw \subseteq Coins /\ tx.late \subseteq Coins
          /\ tx.amount \in 0..7 /\ tx.fee \in 0..6 /\ tx.change \in 0..7
          /\ refreshed \in BOOLEAN /\ refused \in BOOLEAN

Approved == stage = "approval"
Accounted == Approved => Value(tx.inputs) = tx.amount + tx.fee + tx.change
ApprovedUnlocked == Approved => tx.inputs \cap tx.late = {}
MaxIsEverything == Approved /\ screen.kind = "max" => tx.inputs = tx.saw /\ tx.change = 0
ShownAmount == Approved => tx.amount = screen.amount
OnlyPicked == Approved /\ screen.kind = "coins" => tx.inputs = screen.coins
ShownFee == Approved /\ screen.kind = "coins" => tx.fee = screen.fee

\* Each witness configuration must violate one of these, which shows that the
\* checked rules still let the payment through
NeverMaxWithSmall == ~(Approved /\ screen.kind = "max" /\ "small" \in tx.inputs)
NeverPickedWithChange == ~(Approved /\ screen.kind = "coins" /\ tx.change > 0)
NeverAfterRefresh == ~(Approved /\ refreshed /\ screen.kind = "max")
NeverAfterRefusal == ~(Approved /\ refused /\ locked # {})
=============================================================================
