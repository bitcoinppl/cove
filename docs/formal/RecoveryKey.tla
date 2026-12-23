-------------------------- MODULE RecoveryKey --------------------------
EXTENDS Naturals
CONSTANTS CheckOwner, CheckRebuild, CheckFirst, StageNewKey, ReadWallets,
          KeepWorkingKey
VARIABLES local, folder, details, wrapper, listable, phase, opened, saved, read,
          result, restored, start

vars == <<local, folder, details, wrapper, listable, phase, opened, saved, read,
          result, restored, start>>

\* A key and the one folder it derives share a number, so a key belongs to a
\* folder when the two are equal. Folder 1 is the first backup, key 2 belongs
\* to a backup that is not here, and 3 is what a reinitialize makes. 0 is none.
Keys == 0..3
Folders == 1..3
Fresh == 3
Phases == {"idle", "verify", "wallets", "reinit", "uploaded", "restore", "refused"}
Results == {"none", "verified", "retry", "replace"}

ASSUME {CheckOwner, CheckRebuild, CheckFirst, StageNewKey, ReadWallets,
        KeepWorkingKey} \subseteq BOOLEAN

\* Every state a device can start in: a working backup, a missing key, the state
\* v1.3.0 could leave, where the local key, the wrapper or both are not the
\* folder's own, and a new phone, which has neither key nor folder.
Init == /\ wrapper \in {[f \in Folders |-> IF f = 1 THEN k ELSE 0] : k \in 0..2}
        /\ \/ folder = 1 /\ local \in 0..2
           \/ folder = 0 /\ local = 0
        /\ details = local /\ listable \in BOOLEAN
        /\ phase = "idle" /\ opened = 0 /\ saved = FALSE /\ read = FALSE
        /\ result = "none" /\ restored = FALSE
        /\ start = [local |-> local, folder |-> folder, details |-> details,
                    wrapper |-> wrapper[1]]

Idle == phase \in {"idle", "refused"}
Fail(next) == /\ phase' = "refused" /\ result' = next
Owned(key) == ~CheckOwner \/ key = folder

BeginVerify == /\ Idle /\ folder # 0
               /\ phase' = "verify" /\ opened' = wrapper[folder]
               /\ saved' = FALSE /\ read' = FALSE /\ result' = "none"
               /\ UNCHANGED <<local, folder, details, wrapper, listable, restored,
                              start>>

\* The wrapper is missing, so it is written again from the local key
Rebuild == /\ phase = "verify" /\ opened = 0
           /\ IF local # 0 /\ (~CheckRebuild \/ local = folder)
                THEN /\ wrapper' = [wrapper EXCEPT ![folder] = local]
                     /\ phase' = "wallets" /\ UNCHANGED result
                ELSE Fail("replace") /\ UNCHANGED wrapper
           /\ UNCHANGED <<local, folder, details, listable, opened, saved, read,
                          restored, start>>

\* First step: the opened key replaces the local one only if it is the folder's.
\* Without ReadWallets the save itself reports the backup verified.
SaveOpened == /\ phase = "verify" /\ opened # 0
              /\ IF Owned(opened)
                   THEN /\ saved' = (local # opened)
                        /\ local' = opened /\ details' = opened
                        /\ phase' = "wallets"
                        /\ result' = IF ReadWallets \/ local = opened
                                       THEN result ELSE "verified"
                   ELSE /\ Fail(IF KeepWorkingKey /\ local = folder
                                  THEN "retry" ELSE "replace")
                        /\ details' = IF CheckFirst THEN details ELSE opened
                        /\ UNCHANGED <<local, saved>>
              /\ UNCHANGED <<folder, wrapper, listable, opened, read, restored,
                             start>>

\* Second step: what the wallets read decides the result
FinishVerify == /\ phase = "wallets"
                /\ read' = listable /\ phase' = "idle"
                /\ result' = IF listable THEN "verified" ELSE "retry"
                /\ UNCHANGED <<local, folder, details, wrapper, listable, opened,
                               saved, restored, start>>

\* A reinitialize, or an enable on a phone with no backup, stages its key and
\* switches key and folder together once the new folder holds its wrapper.
\* Without StageNewKey the key is saved at once.
BeginReinit == /\ Idle /\ folder # Fresh
               /\ phase' = "reinit" /\ result' = "none"
               /\ local' = IF StageNewKey THEN local ELSE Fresh
               /\ UNCHANGED <<folder, details, wrapper, listable, opened, saved,
                              read, restored, start>>
UploadReinit == /\ phase = "reinit" /\ phase' = "uploaded"
                /\ wrapper' = [wrapper EXCEPT ![Fresh] = Fresh]
                /\ UNCHANGED <<local, folder, details, listable, opened, saved,
                               read, result, restored, start>>
SwitchReinit == /\ phase = "uploaded" /\ phase' = "idle"
                /\ local' = Fresh /\ folder' = Fresh /\ details' = Fresh
                /\ UNCHANGED <<wrapper, listable, opened, saved, read, result,
                               restored, start>>

\* A new phone restores with whatever key opened the folder and takes the folder
\* over only with the folder's own key
BeginRestore == /\ Idle /\ folder = 0 /\ wrapper[1] # 0
                /\ phase' = "restore" /\ opened' = wrapper[1] /\ result' = "none"
                /\ UNCHANGED <<local, folder, details, wrapper, listable, saved,
                               read, restored, start>>
FinishRestore == /\ phase = "restore" /\ phase' = "idle" /\ restored' = TRUE
                 /\ IF ~CheckOwner \/ opened = 1
                      THEN local' = opened /\ folder' = 1 /\ details' = opened
                      ELSE UNCHANGED <<local, folder, details>>
                 /\ UNCHANGED <<wrapper, listable, opened, saved, read, result,
                                start>>

\* The app can stop, or a call fail, between any two steps
Stop == /\ ~Idle /\ phase' = "idle"
        /\ UNCHANGED <<local, folder, details, wrapper, listable, opened, saved,
                       read, result, restored, start>>
ListingChanges == /\ listable' = ~listable
                  /\ UNCHANGED <<local, folder, details, wrapper, phase, opened,
                                 saved, read, result, restored, start>>

Next == \/ BeginVerify \/ Rebuild \/ SaveOpened \/ FinishVerify
        \/ BeginReinit \/ UploadReinit \/ SwitchReinit
        \/ BeginRestore \/ FinishRestore \/ Stop \/ ListingChanges
Spec == Init /\ [][Next]_vars

TypeOK == /\ local \in Keys /\ folder \in Keys /\ details \in Keys
          /\ wrapper \in [Folders -> Keys] /\ listable \in BOOLEAN
          /\ phase \in Phases /\ opened \in Keys /\ saved \in BOOLEAN
          /\ read \in BOOLEAN /\ result \in Results /\ restored \in BOOLEAN

Mismatched == local # 0 /\ local # folder

\* A key that is not the folder's own can only be the one the device started with
NoNewMismatch == Mismatched => local = start.local /\ folder = start.folder
\* The passkey details saved here go with the local key, unless both are as they were
DetailsFollowKey == details = local \/ (details = start.details /\ local = start.local)
\* No folder gets another folder's key, and the first one keeps its wrapper
FolderKeys == \A f \in Folders : wrapper[f] \in {0, f, IF f = 1 THEN start.wrapper ELSE f}
FolderKept == start.wrapper # 0 => wrapper[1] = start.wrapper
\* Verified means the key, folder and wrapper match and the wallets were read
VerifiedMatches == result = "verified" => local = folder /\ wrapper[folder] = folder
VerifiedWasRead == result = "verified" => read
\* A key that still opens this folder's backups is never offered up for a new one
WorkingKeyKept == phase = "refused" /\ result = "replace" => local # folder

\* Each witness configuration must violate one of these
NeverRepaired == ~(saved /\ result = "verified")
NeverRepairedOnly == ~(saved /\ phase = "idle" /\ result = "retry")
NeverStoppedAfterSave == ~(saved /\ phase = "idle" /\ result = "none")
NeverRebuilt == ~(start.wrapper = 0 /\ folder = 1 /\ result = "verified")
NeverReplacedMismatch == ~(start.local = 2 /\ local = Fresh /\ folder = Fresh)
NeverRestoredOwned == ~(start.folder = 0 /\ restored /\ folder = 1)
NeverRestoredOnly == ~(restored /\ folder = 0 /\ phase = "idle")
NeverEnabledAfterRestore == ~(start.wrapper = 2 /\ start.folder = 0 /\ restored
                              /\ local = Fresh /\ folder = Fresh)
NeverRefusedWorking == ~(phase = "refused" /\ result = "retry")
=============================================================================
