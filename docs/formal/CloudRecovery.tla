------------------------- MODULE CloudRecovery -------------------------
EXTENDS Naturals
CONSTANTS UploadFirst, RollBack, WaitForUpload, CheckWrapper, RebuildRows,
          MaxCrashes, MaxLosses
VARIABLES files, passkeys, active, record, journal, local, rows, verified,
          deleting, ready, step, todo, crashes, losses

provider == <<files, passkeys>>
device == <<active, record, journal, local, rows, verified, deleting>>
process == <<ready, step, todo>>
counts == <<crashes, losses>>
vars == <<files, passkeys, active, record, journal, local, rows, verified,
          deleting, ready, step, todo, crashes, losses>>

\* A backup is a namespace: one wrapper, which a passkey opens to get the master
\* key, and one record for each wallet, which only that master key opens
Backups == {"old", "new"}
Wallets == {"w1", "w2"}
Files == Wallets \cup {"wrapper"}
None == "none"

ASSUME /\ UploadFirst \in BOOLEAN /\ RollBack \in BOOLEAN
       /\ WaitForUpload \in BOOLEAN /\ CheckWrapper \in BOOLEAN
       /\ RebuildRows \in BOOLEAN
       /\ MaxCrashes \in Nat /\ MaxLosses \in Nat

\* files: a returned upload can be staged on this device only, which is what iOS
\* answers. Only an uploaded file survives the loss of the device.
\* active, record and journal are committed one at a time. The keychain and the
\* database share no transaction, so a crash can fall between any two.
\* rows: the files of the configured backup whose upload is being confirmed.
\* step and todo are the running process and are lost in a crash.
\* A user may have added w2 on another device, so this one can lack it.
Init == /\ files = [b \in Backups |-> [f \in Files |->
                       IF b = "old" THEN "uploaded" ELSE "none"]]
        /\ passkeys = {"old"}
        /\ active = "old" /\ record = "old" /\ journal = None
        /\ local \in {{"w1"}, Wallets}
        /\ rows = {"wrapper"} \cup local /\ verified = TRUE
        /\ deleting = FALSE
        /\ ready = TRUE /\ step = "idle" /\ todo = {}
        /\ crashes = 0 /\ losses = 0

Idle == ready /\ step = "idle"
Wanted == {"wrapper"} \cup local
Put(b, f) == files' = [files EXCEPT ![b][f] = IF @ = "none" THEN "staged" ELSE @]

\* Replacement -----------------------------------------------------------

\* The new key is staged beside the active one, so nothing changes yet
StartReplacement ==
    /\ Idle /\ record = "old" /\ verified /\ journal = None
    /\ \A f \in Files : files["new"][f] = "none"
    /\ journal' = "staged" /\ step' = "register"
    /\ UNCHANGED <<provider, active, record, local, rows, verified, deleting,
                   ready, todo, counts>>

\* The passkey exists before the journal can name it
RegisterPasskey ==
    /\ step = "register" /\ passkeys' = passkeys \cup {"new"}
    /\ step' = "journal"
    /\ UNCHANGED <<files, device, ready, todo, counts>>

JournalPasskey ==
    /\ step = "journal" /\ journal' = "registered"
    /\ step' = "upload" /\ todo' = Wanted
    /\ UNCHANGED <<provider, active, record, local, rows, verified, deleting,
                   ready, counts>>

UploadNew(f) ==
    /\ step = "upload" /\ f \in todo
    /\ f # "wrapper" => "wrapper" \notin todo
    /\ Put("new", f) /\ todo' = todo \ {f}
    /\ UNCHANGED <<passkeys, device, ready, step, counts>>

StartPromotion ==
    /\ step = "upload" /\ (UploadFirst => todo = {})
    /\ journal' = "promoting" /\ step' = "activate" /\ todo' = {}
    /\ UNCHANGED <<provider, active, record, local, rows, verified, deleting,
                   ready, counts>>

ActivateNew ==
    /\ step = "activate" /\ active' = "new" /\ step' = "record"
    /\ UNCHANGED <<provider, record, journal, local, rows, verified, deleting,
                   ready, todo, counts>>

\* The wrapper's row is written with the record, the wallets' rows after it
RecordNew ==
    /\ step = "record" /\ record' = "new"
    /\ verified' = FALSE /\ rows' = {"wrapper"} /\ step' = "rows"
    /\ UNCHANGED <<provider, active, journal, local, deleting, ready, todo,
                   counts>>

RowsNew ==
    /\ step = "rows" /\ rows' = Wanted /\ step' = "finish"
    /\ UNCHANGED <<provider, active, record, journal, local, verified,
                   deleting, ready, todo, counts>>

FinishReplacement ==
    /\ step = "finish" /\ journal' = None /\ step' = "idle"
    /\ UNCHANGED <<provider, active, record, local, rows, verified, deleting,
                   ready, todo, counts>>

\* The user confirms or discards the saved passkey a crash left waiting
ConfirmPasskey ==
    /\ Idle /\ journal = "registered" /\ step' = "upload" /\ todo' = Wanted
    /\ UNCHANGED <<provider, device, ready, counts>>

DiscardPasskey ==
    /\ Idle /\ journal = "registered" /\ journal' = None
    /\ UNCHANGED <<provider, active, record, local, rows, verified, deleting,
                   process, counts>>

\* Merge -----------------------------------------------------------------

\* Recover Other Backups brings back a wallet only the old backup holds
FetchWallet(w) ==
    /\ Idle /\ record = "new" /\ journal = None /\ verified
    /\ w \notin local /\ files["old"][w] = "uploaded"
    /\ files["old"]["wrapper"] = "uploaded"
    /\ local' = local \cup {w} /\ verified' = FALSE
    /\ UNCHANGED <<provider, active, record, journal, rows, deleting, process,
                   counts>>

\* A wallet on this device that the configured backup lacks is uploaded, by the
\* merge itself or by a later sync
UploadMissing(f) ==
    /\ Idle /\ record # None /\ journal = None
    /\ f \in Wanted /\ files[record][f] = "none"
    /\ Put(record, f) /\ rows' = rows \cup {f}
    /\ UNCHANGED <<passkeys, active, record, journal, local, verified,
                   deleting, process, counts>>

\* The new backup was read back and holds everything the old one does
RecordDelete ==
    /\ Idle /\ record = "new" /\ journal = None /\ ~deleting
    /\ files["old"]["wrapper"] # "none"
    /\ \A f \in Files : files["new"][f] # "none"
    /\ deleting' = TRUE
    /\ UNCHANGED <<provider, active, record, journal, local, rows, verified,
                   process, counts>>

\* A provider can stop partway through a namespace, so files go one at a time
MayDelete == \A f \in (IF CheckWrapper THEN Files ELSE Wallets) :
                 files["new"][f] = "uploaded" \/ ~WaitForUpload
DeleteOld(f) ==
    /\ Idle /\ deleting /\ record = "new" /\ MayDelete
    /\ files["old"][f] # "none"
    /\ files' = [files EXCEPT !["old"][f] = "none"]
    /\ UNCHANGED <<passkeys, device, process, counts>>

\* Restore ---------------------------------------------------------------

\* Only a backup whose wrapper the provider serves and a passkey opens
StartRestore(b) ==
    /\ Idle /\ record = None /\ journal = None
    /\ b \in passkeys /\ files[b]["wrapper"] = "uploaded"
    /\ step' = IF b = "old" THEN "restore-old" ELSE "restore-new"
    /\ UNCHANGED <<provider, device, ready, todo, counts>>

Restoring == IF step \in {"restore-old", "activate-old"} THEN "old" ELSE "new"

RestoreWallet(w) ==
    /\ step \in {"restore-old", "restore-new"}
    /\ files[Restoring][w] = "uploaded" /\ w \notin local
    /\ local' = local \cup {w}
    /\ UNCHANGED <<provider, active, record, journal, rows, verified, deleting,
                   process, counts>>

\* The wrapper written back in place replaces a file that is already uploaded
ActivateRestored ==
    /\ step \in {"restore-old", "restore-new"}
    /\ \A w \in Wallets : files[Restoring][w] = "uploaded" => w \in local
    /\ active' = Restoring
    /\ step' = IF Restoring = "old" THEN "activate-old" ELSE "activate-new"
    /\ UNCHANGED <<provider, record, journal, local, rows, verified, deleting,
                   ready, todo, counts>>

RecordRestored ==
    /\ step \in {"activate-old", "activate-new"}
    /\ record' = Restoring /\ rows' = Wanted /\ verified' = FALSE
    /\ step' = "idle"
    /\ UNCHANGED <<provider, active, journal, local, deleting, ready, todo,
                   counts>>

\* Confirmation ----------------------------------------------------------

\* The provider alone decides when a staged file reaches the cloud
ProviderUploads(b, f) ==
    /\ files[b][f] = "staged"
    /\ files' = [files EXCEPT ![b][f] = "uploaded"]
    /\ UNCHANGED <<passkeys, device, process, counts>>

\* The record names every upload it waits for, so a missing row can be rebuilt
RebuildMissingRows ==
    /\ RebuildRows /\ Idle /\ record # None /\ journal = None /\ ~verified
    /\ \E f \in Wanted \ rows : files[record][f] # "none"
    /\ rows' = rows \cup {f \in Wanted : files[record][f] # "none"}
    /\ UNCHANGED <<provider, active, record, journal, local, verified,
                   deleting, process, counts>>

Verify ==
    /\ Idle /\ record # None /\ journal = None /\ ~verified
    /\ Wanted \subseteq rows
    /\ \A f \in Wanted : files[record][f] = "uploaded"
    /\ verified' = TRUE
    /\ UNCHANGED <<provider, active, record, journal, local, rows, deleting,
                   process, counts>>

\* Faults ----------------------------------------------------------------

Crash ==
    /\ crashes < MaxCrashes /\ crashes' = crashes + 1
    /\ ready' = FALSE /\ step' = "idle" /\ todo' = {}
    /\ UNCHANGED <<provider, device, losses>>

\* The first thing a launch does. The record decides whether a promotion that
\* was cut short is finished or rolled back.
Relaunch ==
    /\ ~ready /\ ready' = TRUE
    /\ CASE journal = "staged" ->
              /\ journal' = None /\ UNCHANGED active
         [] journal = "promoting" /\ record = "new" ->
              /\ journal' = None /\ active' = "new"
         [] journal = "promoting" /\ record # "new" ->
              /\ journal' = IF RollBack THEN "registered" ELSE None
              /\ active' = IF RollBack THEN record ELSE active
         [] OTHER -> UNCHANGED <<journal, active>>
    /\ UNCHANGED <<provider, record, local, rows, verified, deleting, step,
                   todo, counts>>

\* Everything on the device goes, staged files included. The passkeys are in
\* the user's account.
LoseDevice ==
    /\ losses < MaxLosses /\ losses' = losses + 1
    /\ files' = [b \in Backups |-> [f \in Files |->
                    IF files[b][f] = "staged" THEN "none" ELSE files[b][f]]]
    /\ active' = None /\ record' = None /\ journal' = None
    /\ local' = {} /\ rows' = {} /\ verified' = FALSE /\ deleting' = FALSE
    /\ ready' = TRUE /\ step' = "idle" /\ todo' = {}
    /\ UNCHANGED <<passkeys, crashes>>

\* A new device could restore every wallet from one backup, right now
BackupInCloud == \E b \in Backups : /\ b \in passkeys
                                    /\ \A f \in Files : files[b][f] = "uploaded"

\* The only places the app may come to rest: a verified backup, or a new device
\* once a control has lost the backup. The checker reports any other state that
\* nothing leaves as a deadlock.
Rest == /\ (Idle /\ verified) \/ (record = None /\ ~BackupInCloud)
        /\ UNCHANGED vars

Next == \/ StartReplacement \/ RegisterPasskey \/ JournalPasskey
        \/ \E f \in Files : UploadNew(f)
        \/ StartPromotion \/ ActivateNew \/ RecordNew \/ RowsNew
        \/ FinishReplacement \/ ConfirmPasskey \/ DiscardPasskey
        \/ \E w \in Wallets : FetchWallet(w) \/ RestoreWallet(w)
        \/ \E f \in Files : UploadMissing(f) \/ DeleteOld(f)
        \/ RecordDelete
        \/ \E b \in Backups : StartRestore(b)
        \/ ActivateRestored \/ RecordRestored
        \/ \E b \in Backups, f \in Files : ProviderUploads(b, f)
        \/ RebuildMissingRows \/ Verify
        \/ Crash \/ Relaunch \/ LoseDevice \/ Rest
Spec == Init /\ [][Next]_vars

TypeOK == /\ files \in [Backups -> [Files -> {"none", "staged", "uploaded"}]]
          /\ passkeys \subseteq Backups
          /\ active \in Backups \cup {None} /\ record \in Backups \cup {None}
          /\ journal \in {None, "staged", "registered", "promoting"}
          /\ local \subseteq Wallets /\ rows \subseteq Files
          /\ verified \in BOOLEAN /\ deleting \in BOOLEAN /\ ready \in BOOLEAN
          /\ todo \subseteq Files
          /\ crashes \in 0..MaxCrashes /\ losses \in 0..MaxLosses

Configured == Idle /\ journal = None /\ record # None
KeyOpensBackup == Configured => active = record
BackupIsWritten == Configured => files[record]["wrapper"] # "none"
VerifiedIsUploaded == verified => \A f \in Wanted : files[record][f] = "uploaded"

\* Once the provider has every file the record waits for, the app can always
\* confirm it, or first rebuild the rows it needs to
ConfirmationCanFinish ==
    (Configured /\ ~verified /\ \A f \in Wanted : files[record][f] = "uploaded")
        => ENABLED Verify \/ ENABLED RebuildMissingRows

\* Each witness configuration must violate one of these, which shows that the
\* checked rules still let the work finish
NeverReplaced == ~(Configured /\ record = "new" /\ verified /\ losses = 0)
NeverResumed == ~(Configured /\ record = "new" /\ verified /\ crashes = 2)
NeverMerged == ~(verified /\ local = Wallets /\ record = "new"
                 /\ \A f \in Files : files["old"][f] = "none")
NeverRestored == ~(verified /\ losses = 1 /\ local = Wallets /\ crashes = 1)
=============================================================================
