----------------------------- MODULE TrickPins -----------------------------
EXTENDS Naturals, FiniteSets
CONSTANTS Replace, OnFailure, Unreadable, Checks, Compare
VARIABLES step, form, pin, chosen, app, staged, answer, accepted, killed, failed, tidy

vars == <<step, form, pin, chosen, app, staged, answer, accepted, killed, failed, tidy>>

\* A PIN is a number. 0 stands for no PIN. 4 is never saved, so typing it is wrong.
Kinds == {"decoy", "wipe"}
Pins == 1..3
Typed == 1..4

ASSUME /\ Replace \in {"together", "never", "removeFirst", "swapped"}
       /\ OnFailure \in {"keepOld", "dropOld", "staysShut"}
       /\ Unreadable \in {"refuses", "looksUnset"}
       /\ Checks \in {"all", "untilMatch"}
       /\ Compare \in {"verify", "asText"}

\* form and pin are what the database holds for each kind. chosen is the PIN the
\* user set, kept only for the invariants. staged is the transaction being built.
\* step is "off", then the steps of a launch, then "open". "shut" is an app that
\* cannot open its database. tidy says the last launch or change left no PIN as
\* typed. killed and failed are history for the witnesses.
None == [given |-> "none", typed |-> 0, cost |-> 0]

Init == /\ step = "off" /\ app = 1 /\ staged = {} /\ answer = None
        /\ form \in [Kinds -> {"unset", "plain"}] /\ pin \in [Kinds -> 0..3]
        /\ \A k \in Kinds : (form[k] = "unset") <=> (pin[k] = 0)
        /\ chosen = pin /\ accepted = "none"
        /\ killed = FALSE /\ failed = FALSE /\ tidy = FALSE

Plain == {k \in Kinds : form[k] = "plain"}
Other(k) == IF k = "decoy" THEN "wipe" ELSE "decoy"
Quiet == answer' = None /\ accepted' = "none"

\* A launch with nothing to replace only reads
Launch == /\ step = "off" /\ Quiet
          /\ IF Plain = {} \/ Replace = "never" THEN step' = "open" /\ tidy' = TRUE
                           ELSE step' = "read" /\ tidy' = FALSE
          /\ UNCHANGED <<form, pin, chosen, app, staged, killed, failed>>

Hash == /\ step = "read" /\ step' = "hashed" /\ Quiet
        /\ UNCHANGED <<form, pin, chosen, app, staged, killed, failed, tidy>>

\* Removing the old values in a transaction of their own is the broken order
Remove == /\ step = "hashed" /\ Replace = "removeFirst" /\ staged = {} /\ Quiet
          /\ staged' = Plain /\ step' = "removed"
          /\ form' = [k \in Kinds |-> IF k \in Plain THEN "unset" ELSE form[k]]
          /\ UNCHANGED <<pin, chosen, app, killed, failed, tidy>>

Stage == /\ step = "hashed" /\ Replace # "removeFirst" /\ Quiet
         /\ \E k \in Plain \ staged :
              staged' = staged \cup {k}
         /\ UNCHANGED <<step, form, pin, chosen, app, killed, failed, tidy>>

Commit == /\ \/ step = "removed"
             \/ step = "hashed" /\ Replace # "removeFirst" /\ staged = Plain
          /\ form' = [k \in Kinds |-> IF k \in staged THEN "hash" ELSE form[k]]
          /\ pin' = IF Replace = "swapped" /\ staged = Kinds
                      THEN [k \in Kinds |-> pin[Other(k)]] ELSE pin
          /\ staged' = {} /\ step' = "open" /\ tidy' = TRUE /\ Quiet
          /\ UNCHANGED <<chosen, app, killed, failed>>

Launching == step \in {"read", "hashed", "removed"}

\* The transaction dies with the process. What was committed stays.
Kill == /\ step # "off" /\ step' = "off" /\ staged' = {} /\ Quiet
        /\ killed' = (killed \/ Launching) /\ tidy' = FALSE
        /\ UNCHANGED <<form, pin, chosen, app, failed>>

\* A read, hash or write fails. The app opens the database again and goes on.
Fail == /\ Launching /\ staged' = {} /\ failed' = TRUE /\ Quiet
        /\ step' = IF OnFailure = "staysShut" THEN "shut" ELSE "open"
        /\ form' = IF OnFailure = "dropOld"
                     THEN [k \in Kinds |-> IF k \in Plain THEN "unset" ELSE form[k]]
                     ELSE form
        /\ UNCHANGED <<pin, chosen, app, killed, tidy>>

\* A saved value turns into something that is neither a PIN nor a verifier
Damage == /\ step = "open" /\ Quiet
          /\ \E k \in Kinds : form[k] = "hash" /\ form' = [form EXCEPT ![k] = "damaged"]
          /\ UNCHANGED <<step, pin, chosen, app, staged, killed, failed, tidy>>

\* An older app version saves a PIN as typed
OlderSave == /\ step = "off" /\ Quiet
             /\ \E k \in Kinds, p \in Pins :
                  /\ form' = [form EXCEPT ![k] = "plain"]
                  /\ pin' = [pin EXCEPT ![k] = p] /\ chosen' = [chosen EXCEPT ![k] = p]
             /\ UNCHANGED <<step, app, staged, killed, failed, tidy>>

Works(k, t) == \/ form[k] = "plain" /\ pin[k] = t
               \/ form[k] = "hash" /\ Compare = "verify" /\ pin[k] = t

Hashes(ks) == Cardinality({k \in ks : form[k] = "hash"})

Cost(t) == 1 + CASE Checks = "all" -> Hashes(Kinds)
                 [] Checks = "untilMatch" /\ app = t -> 0
                 [] Checks = "untilMatch" /\ app # t /\ Works("decoy", t) -> Hashes({"decoy"})
                 [] OTHER -> Hashes(Kinds)

\* An app PIN equal to a trick PIN wins, and turns that trick PIN off
Type == /\ step = "open" /\ accepted' = "none"
        /\ \E t \in Typed :
             LET same == IF app = t THEN {k \in Kinds : Works(k, t)} ELSE {}
             IN /\ answer' = [typed |-> t, cost |-> Cost(t),
                              given |-> CASE app = t -> "app"
                                          [] app # t /\ Works("decoy", t) -> "decoy"
                                          [] app # t /\ ~Works("decoy", t)
                                             /\ Works("wipe", t) -> "wipe"
                                          [] OTHER -> "wrong"]
                /\ form' = [k \in Kinds |-> IF k \in same THEN "unset" ELSE form[k]]
                /\ chosen' = [k \in Kinds |-> IF k \in same THEN 0 ELSE chosen[k]]
        /\ UNCHANGED <<step, pin, app, staged, killed, failed, tidy>>

Refused(p) == \E k \in Kinds : Works(k, p)
                               \/ (form[k] = "damaged" /\ Unreadable = "refuses")

SetTrick == /\ step = "open" /\ answer' = None
            /\ \E k \in Kinds, p \in Pins :
                 /\ p # app /\ ~Refused(p) /\ form' = [form EXCEPT ![k] = "hash"]
                 /\ accepted' = IF \E o \in Kinds : form[o] = "damaged" THEN "blind" ELSE "clear"
                 /\ pin' = [pin EXCEPT ![k] = p] /\ chosen' = [chosen EXCEPT ![k] = p]
            /\ UNCHANGED <<step, app, staged, killed, failed, tidy>>

SetApp == /\ step = "open" /\ answer' = None
          /\ \E p \in Pins :
               /\ ~Refused(p) /\ app' = p
               /\ accepted' = IF \E o \in Kinds : form[o] = "damaged" THEN "blind" ELSE "clear"
          /\ UNCHANGED <<step, form, pin, chosen, staged, killed, failed, tidy>>

TurnOff == /\ step = "open" /\ Quiet
           /\ \E k \in Kinds : /\ form[k] # "unset"
                               /\ form' = [form EXCEPT ![k] = "unset"]
                               /\ chosen' = [chosen EXCEPT ![k] = 0]
           /\ UNCHANGED <<step, pin, app, staged, killed, failed, tidy>>

Next == \/ Launch \/ Hash \/ Remove \/ Stage \/ Commit \/ Kill \/ Fail \/ Damage
        \/ OlderSave \/ Type \/ SetTrick \/ SetApp \/ TurnOff
Spec == Init /\ [][Next]_vars

TypeOK == /\ step \in {"off", "read", "hashed", "removed", "open", "shut"}
          /\ form \in [Kinds -> {"unset", "plain", "hash", "damaged"}]
          /\ pin \in [Kinds -> 0..3] /\ chosen \in [Kinds -> 0..3] /\ app \in Pins
          /\ staged \subseteq Kinds /\ accepted \in {"none", "clear", "blind"}
          /\ killed \in BOOLEAN /\ failed \in BOOLEAN /\ tidy \in BOOLEAN

\* A set PIN stays set, and stays the PIN the user chose for that kind
PinsKept == \A k \in Kinds : (chosen[k] = 0) <=> (form[k] = "unset")
OwnPin == \A k \in Kinds : form[k] \in {"plain", "hash"} /\ chosen[k] # 0 => pin[k] = chosen[k]

\* Nothing readable is left once a launch finished its replacement
TidyMeansHashed == step = "open" /\ tidy => Plain = {}

NeverShut == step # "shut"

\* The answer builds before hashing gave, with a damaged PIN matching nothing
Acts(k, t) == form[k] \in {"plain", "hash"} /\ chosen[k] = t
SameAnswer ==
  LET t == answer.typed
  IN answer.given \in {"decoy", "wipe", "wrong"} =>
       answer.given = CASE Acts("decoy", t) -> "decoy"
                        [] ~Acts("decoy", t) /\ Acts("wipe", t) -> "wipe"
                        [] OTHER -> "wrong"

\* Every answer costs a hash for the app PIN and one for each hashed trick PIN. A PIN
\* the unlock itself turned off is not counted, so this bounds the app answer from below.
SameCost == answer.given # "none" => answer.cost >= 1 + Hashes(Kinds)

NoBlindPin == accepted # "blind"

\* Each witness configuration must violate one of these, which shows that the model
\* reaches the case
NeverReplacedAfterKill == ~(killed /\ tidy /\ step = "open" /\ Hashes(Kinds) = 2)
NeverReplacedAfterFailure == ~(failed /\ tidy /\ step = "open" /\ Hashes(Kinds) = 2)
NeverPlainAnswer == ~(answer.given = "wipe" /\ failed /\ form["wipe"] = "plain")
NeverDecoyFromHash == ~(answer.given = "decoy" /\ form["decoy"] = "hash")
NeverWipeFromHash == ~(answer.given = "wipe" /\ form["wipe"] = "hash")
NeverRefusesDamaged == ~(step = "open" /\ form["decoy"] = "damaged" /\ Refused(4))
=============================================================================
