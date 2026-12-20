# Wallet safety checks

The four TLA+ models check event order. Five configurations keep a
counterexample to the earlier implementation. Each changes one decision in
the corresponding model. The Rust tests exercise the same boundaries and
check coin selection and encodings on concrete data.

These are finite safety checks. Lean 4 was unavailable on Forge. Neither
`lean` nor `lake` was on PATH. No theorem prover or new toolchain was installed.

## Reproduce the model checks

Use WarpSpec 0.5.0 from revision
`aae97c11862f563dbc66e7d2477f34aa0a60fef9`. From this directory, set
`WARPSPEC` to the release binary. Run each row with a new cache. The
`Before` cases should exit 12 and name the invariant shown below. All other
cases should exit 0. A timeout or any other exit code needs investigation.

```sh
export CUDA_VISIBLE_DEVICES=""
check_model() {
    TMP_CACHE=$(mktemp -d)
    timeout 90s "$WARPSPEC" check --cpu --threads 2 --cache-dir "$TMP_CACHE" \
        "$1.tla" "$2.cfg" --json
}
check_model Locks ToggleBefore
check_model Locks LabelBefore
check_model Locks SpendBefore
check_model Locks Locks
check_model Draft DraftBefore
check_model Draft Draft
check_model Payjoin Payjoin
check_model Chain ReplacementBefore
check_model Chain Chain
```

One run gave the following JSON statistics. Depth includes the initial state.
Failure counts cover the search up to the first violation. Parallel scheduling
can change these counts. Times are search and total wall time in milliseconds.

| Module | Configuration | Generated | Distinct | Depth | Backend | Search / total ms | Result |
|---|---|---:|---:|---:|---|---:|---|
| Locks | ToggleBefore | 77 | 39 | 5 | CPU interp | 0.351 / 3.034 | Preserved failed |
| Locks | LabelBefore | 33 | 21 | 4 | CPU interp | 0.197 / 2.177 | Preserved failed |
| Locks | SpendBefore | 51 | 26 | 4 | CPU interp | 0.209 / 2.147 | Admitted failed |
| Locks | Locks | 135 | 45 | 7 | CPU interp | 0.266 / 3.577 | Pass |
| Draft | DraftBefore | 42 | 24 | 5 | CPU interp | 0.332 / 2.445 | Unique failed |
| Draft | Draft | 130 | 50 | 8 | CPU interp | 0.438 / 2.741 | Pass |
| Payjoin | Payjoin | 143 | 56 | 14 | CPU interp | 0.337 / 2.690 | Pass |
| Chain | ReplacementBefore | 30 | 19 | 4 | CPU interp | 0.409 / 3.388 | SafeRecovery failed |
| Chain | Chain | 1251 | 340 | 18 | CPU interp | 1.741 / 4.743 | Pass |

## What is atomic

A wallet has a BDK graph in memory, a SQLite wallet store, a wallet redb
database for labels and Payjoin, and a separate app redb database for drafts.
There is no transaction across these stores. The checks assume a successful
commit survives process exit and an interrupted transaction exposes either
the previous or the committed state. They assume one app process, one live
wallet actor per wallet and redb's single writer per database. A read
transaction sees its own snapshot. A lifecycle permit protects against
deletion. It does not serialize ordinary reads and writes.

[Wallet construction](../../rust/src/wallet_lifecycle.rs#L460) rejects
another active owner. The actor processes one message at a time. A sequence
of calls from a manager can interleave with other messages.
[SQLite setup](../../rust/src/bdk_store.rs#L412) selects WAL and FULL
synchronization. [Wallet persistence](../../rust/src/wallet.rs#L330) calls
BDK 3.0.0. In the dependency, `src/wallet/persisted.rs:193` clears staged
changes after a successful persist, and `:294` writes the change set in one
rusqlite transaction. redb table names, type names and row layouts are
unchanged. See [redb compatibility](../redb.md).

### Locks

[Locks.tla](Locks.tla) follows one unspent output, two toggles, one label
operation and one payment. The reference bit changes once per committed
toggle. A label operation has no authority to change that bit.

* **Lost toggle.** Both callers read unlocked. Both choose locked and both
  commit. The old manager also asked for unspent outputs in a second actor
  call. A scan could change that set. The [manager](../../rust/src/manager/wallet_manager/transaction_locks.rs#L26)
  now sends one [actor message](../../rust/src/manager/wallet_manager/actor.rs#L1100).
  The actor obtains the current unspent outputs and the
  [redb writer](../../rust/src/database/wallet_data/label.rs#L490) makes the
  decision and updates the whole batch. Coin control can write outside the
  actor, so an actor message alone would be insufficient. All locked means
  unlock. Mixed means lock all. An empty set returns None.
* **Lost lock.** A label edit reads an unlocked record. The user locks it.
  The prepared label overwrites the lock. [Generated labels](../../rust/src/database/wallet_data/label.rs#L441)
  now take spendability from the row inside the writer. [Deletion](../../rust/src/database/wallet_data/label.rs#L598)
  keeps a current lock and skips a changed output label.
  [BIP329 import](../../rust/src/database/wallet_data/label.rs#L296) also
  merges inside the writer. An explicit imported spendability is an intended
  update. [Label edits](../../rust/src/label_manager.rs#L442) can still span
  several commits for transaction, address, input and output text.
* **Stale payment.** Build a PSBT, lock its coin, then request payment.
  The old path reached the keychain. [Payment admission](../../rust/src/manager/wallet_manager/actor/transactions.rs#L1241)
  checks the current locks before signing a new payment or submitting an
  external signature. The read is the decision point. A later lock cannot
  recall an admitted network request or a signed Payjoin Original.
  [Fee bumps](../../rust/src/manager/wallet_manager/actor/fee_bump.rs#L173)
  retain already spent original inputs. Added unspent inputs must pass
  the lock check.

The model keeps the coin present. The [two-caller test](../../rust/src/manager/wallet_manager/transaction_locks.rs#L119)
uses real actor requests. Adjacent tests cover mixed and spent outputs.
The [label test](../../rust/src/label_manager.rs#L775) interposes a real
redb commit. The [payment test](../../rust/src/manager/wallet_manager/actor.rs#L3458)
checks rejection before either route can contact a node.

### Draft ownership

[Draft.tla](Draft.tla) uses one unsigned transaction ID and two competing
saves with separate owner identities. Both used to observe absence. Each
then inserted its own record and claimed ownership. The second overwrote
the first. With different wallet IDs both indexes could point at the last
row. The [regression](../../rust/src/database/unsigned_transactions.rs#L384)
replays the two reads followed by the two writes.

[Save](../../rust/src/database/unsigned_transactions.rs#L80) now checks the
primary key and writes the record and wallet index in one writer. Only the
inserting caller gets New. [Listing](../../rust/src/database/unsigned_transactions.rs#L153)
reads one snapshot. [Delete](../../rust/src/database/unsigned_transactions.rs#L116)
removes the row and index together. [The manager](../../rust/src/manager/wallet_manager/unsigned_transactions.rs#L27)
reports the result to the [send flow](../../rust/src/manager/send_flow_manager/finalize.rs#L417).
The send flow mutex covers one flow only.

A draft reserves change. Different drafts may spend the same inputs.
[Reopening](../../rust/src/manager/wallet_manager/actor/transactions.rs#L211)
checks both current unspent outputs and locks. [Pruning](../../rust/src/manager/wallet_manager/actor/transactions.rs#L370)
reads drafts, [checks settlement](../../rust/src/manager/wallet_manager/actor/transactions.rs#L2092),
persists the graph and deletes each settled record separately. A crash or a
concurrent save can leave a stale draft for a later scan. A matching unsigned
ID, a confirmed conflict or the current broadcast can settle a draft.
An unrelated unconfirmed conflict alone cannot. The model checks ownership
within a row lifetime and index consistency. It does not track UI references
across deletion and recreation, or require that pruning restore a draft
after a reorg.

### Payjoin

[Payjoin.tla](Payjoin.tla) checks two contenders for a single wallet slot,
one outpoint, the Original and one proposal. It separates the following
operations.

1. The [send gate](../../rust/src/manager/wallet_manager/actor/transactions.rs#L850)
   and [setup handler](../../rust/src/manager/wallet_manager/actor/transactions.rs#L951)
   exclude another setup. [Session creation](../../rust/src/manager/wallet_manager/payjoin.rs#L392)
   reads and then saves in separate transactions. The actor remains occupied
   across those calls. The database alone cannot enforce that exclusion.
2. [Sender construction](../../rust/src/manager/wallet_manager/payjoin.rs#L782)
   checks [input history](../../rust/src/manager/wallet_manager/payjoin.rs#L414),
   builds the sender and [records all outpoints](../../rust/src/manager/wallet_manager/payjoin.rs#L450)
   in one separate redb write before the first offer. The actor owns this
   interval too. A crash before recording leaves no offer. A crash after
   recording can consume an unused opportunity. History survives cleanup
   and a reorg. It prevents another Payjoin offer of that coin, while a
   standard fallback remains possible.
3. The [event log](../../rust/src/manager/wallet_manager/payjoin.rs#L486),
   [fallback](../../rust/src/manager/wallet_manager/payjoin.rs#L309) and
   [proposal](../../rust/src/manager/wallet_manager/payjoin.rs#L356) share
   the session mutex across each read and write. The [wallet redb operations](../../rust/src/database/wallet_data.rs#L463)
   commit [saves](../../rust/src/database/wallet_data.rs#L567) and
   [deletes](../../rust/src/database/wallet_data.rs#L590) independently.
   A late response cannot overwrite a committed choice.
4. [Broadcast](../../rust/src/manager/wallet_manager/actor/payjoin_broadcast.rs#L28)
   shares a request by wallet ID and txid within a process.
   [Recovery](../../rust/src/manager/wallet_manager/payjoin.rs#L1425)
   can resend identical bytes. The node may have accepted them before a
   crash. [Success](../../rust/src/manager/wallet_manager/actor/transactions.rs#L1630)
   saves the SQLite graph before [accounting and cleanup](../../rust/src/manager/wallet_manager/actor/transactions.rs#L1060).
   A crash between stores leaves the marker for recovery.

The model checks retained authorization and matching transaction identity,
including restart while a terminal writer holds the mutex. It combines
recoverable POST events and relay choice into one bit, and treats each
transaction kind as one immutable byte string. The crash before a recoverable
POST goes to fallback. The model omits failed session creation, storage
errors, expiration, damaged records, hostile replies, receiver broadcasts
and confirmed conflicts. It checks neither eventual delivery nor a single
network request. [Local crash tests](../../rust/src/manager/wallet_manager/payjoin_e2e_tests/crash.rs#L60)
interrupt actual writes and node acceptance. See [test coverage](../testing.md).

### Sync and replacement

[Chain.tla](Chain.tla) starts with one listed transaction with locked change.
A conflicting transaction can replace it. Status 1 means pending and 2 means
confirmed. A new fork can take 2 back to 1. The scan has one pending reply
and a generation validity bit. Old generations cannot change the graph.
A crash drops the reply and restores the last SQLite graph. A competing
fee bump draft can be pruned after the confirmation is durable.

**Lost replacement lock.** Broadcast applied the replacement, persisted
the graph, then copied the lock. A crash after the second step left the old
transaction unlisted. A scan of the same replacement skipped the copy.
[Broadcast persistence](../../rust/src/manager/wallet_manager/actor/transactions.rs#L1349)
now uses the [same handover](../../rust/src/manager/wallet_manager/actor/fee_bump.rs#L297)
as a scan before the SQLite commit. A crash after the redb copy can leave
a lock on a future outpoint, which is safe to set again. Once the old
transaction is unlisted, replay does not undo a later user unlock.
The [regression](../../rust/src/manager/wallet_manager/actor.rs#L3404)
checks the state at the commit boundary, then confirms and disconnects
the replacement with real BDK updates.

[Progressive scan](../../rust/crates/cove-bdk-progressive-scan/src/core.rs#L160)
records evictions, sightings and confirmation anchors.
[Scan generation checks](../../rust/src/manager/wallet_manager/actor/scan.rs#L378)
and the [wallet event check](../../rust/src/manager/wallet_manager/actor.rs#L1493)
discard obsolete work. [Targeted confirmation](../../rust/src/manager/wallet_manager/actor/transaction_confirmation.rs#L253)
also checks the active transaction and generation. All use the
[wallet graph update](../../rust/src/manager/wallet_manager/actor.rs#L1559)
before pruning. Progress and scan timestamps are separate from spendability.

The [lock transfer](../../rust/src/manager/wallet_manager/actor/fee_bump.rs#L324)
reads the old locks separately from writing new locks. Coin control can edit
the old outpoint in between. The transfer covers the lock observed at the
read. Later edits address the old key only. The model records this obligation
in `sampled` for checking recovery. It omits edits to the replacement itself,
multiple replacements in one batch,
same-generation server responses in conflict and an eviction with no
replacement. It assumes the node reports the modeled fork and BDK selects
the modeled canonical transaction. The checks cover process stops between
successful commits. They exclude disk faults, including a failed lock copy
which Cove logs, corruption, power loss and partial filesystem writes.

## Rust checks

From `rust/` with cached dependencies and an isolated test home, run

```sh
export CUDA_VISIBLE_DEVICES="" CARGO_NET_OFFLINE=true
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --locked --offline -p cove-bdk -p cove-types
cargo test --locked --offline -p cove --lib -- \
    formal_ database::key::outpoint::tests:: \
    wallet_manager::transaction_locks::tests:: wallet_manager::payjoin::tests:: \
    wallet_manager::actor::transactions::tests:: wallet_manager::actor::scan::tests:: \
    wallet_manager::actor::transaction_confirmation::tests:: \
    database::unsigned_transactions::tests:: database::wallet_data::label::tests:: \
    label_manager::tests:: send_flow_manager::coin_control_lock_tests:: \
    wallet_manager::fake_node_tests::fee_bump:: \
    next_reselects_inputs_when_a_draft_coin_was_locked \
    a_send_reuses_another_sends_max_draft_without_owning_it \
    a_rebuilt_hardware_send_leaves_no_draft_once_broadcast \
    a_watched_confirmation_settles_drafts_of_its_coins \
    pending_transaction_refreshes_to_confirmed_when_the_node_confirms_it \
    a_crash_at_any_step_of_a_payjoin_sends_one_transaction \
    a_crash_at_any_step_of_a_rejected_payjoin_sends_the_original_once
```

* [Selection tests](../../rust/crates/cove-bdk/src/coin_selection/tests.rs#L29)
  enumerate 64 assignments of three coins worth 1,000, 2,000 and 4,000
  sats to neither list, either list or both. They use one or two copies,
  nine targets, four integer fee rates and four seeds for each of
  [branch and bound](../../rust/crates/cove-bdk/src/coin_selection/cove_default.rs#L27)
  and [random draw](../../rust/crates/cove-bdk/src/coin_selection/deterministic_random_draw.rs#L17).
  That gives 36,864 calls. Both used to select one optional outpoint twice.
  The [candidate lists](../../rust/crates/cove-bdk/src/coin_selection.rs#L12)
  now keep the first occurrence with required coins first. Tests check
  uniqueness, mandatory inclusion, insufficient funds, input fees and
  [change or dropped dust](../../rust/crates/cove-bdk/src/util.rs#L66).
  At 1 sat/vB a 1,000 sat coin leaves exactly 294 sats after a 607 sat
  target, a 68 sat input fee and a 31 sat change fee.
* [Coin control](../../rust/src/manager/send_flow_manager/coin_control.rs#L130)
  used to count a repeated 15,000 sat coin twice in a 35,000 sat list.
  [The list](../../rust/crates/cove-types/src/utxo.rs#L141) now counts each
  outpoint once. [Manual Max](../../rust/src/manager/wallet_manager/actor/transactions.rs#L287)
  uses the same distinct inputs for estimation and BDK. Previously a
  repeated 80,000 sat coin produced an unfunded 80,110 sat request.
  The [PSBT builder](../../rust/src/manager/send_flow_manager/psbt_builder.rs#L33)
  delegates amount, drain and manual selection to the actor.
* [Wallet tests](../../rust/src/manager/wallet_manager/actor.rs#L3334)
  check one known 80,000 sat input against the output sum plus
  [PSBT fee](../../rust/crates/cove-types/src/psbt.rs#L76) in widened
  arithmetic. They cover change, one extra sat added to the fee and drain
  at 1, 1.004, 2.5, 25 and 100 sat/vB. The manual test repeats the input
  one, two and three times. These are bounded checks with valid Bitcoin
  values, consistent prevouts and a standard script. They make no claim
  for contradictory metadata, arbitrary weights or overflowing fee rates.
* [Draft and encoding tests](../../rust/src/database/unsigned_transactions.rs#L311)
  compare complete records, including optional fee bump data, through
  [JSON](../../rust/crates/cove-types/src/redb.rs#L10), [CBOR](../../rust/src/database/cbor.rs#L11)
  and the real redb table. They also check [PSBT bytes](../../rust/crates/cove-types/src/psbt.rs#L49),
  Bitcoin transaction bytes, [txid keys](../../rust/crates/cove-types/src/transaction/tx_id.rs#L103)
  and [outpoint keys](../../rust/src/database/key/outpoint.rs#L40).
  Five txid patterns and seven output indexes through the maximum u32
  give 35 keys. Three spendability states and two label states give 210
  output records. The tests cover valid data. They do not check arbitrary
  malformed bytes or migrations from unknown versions.
