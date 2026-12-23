# Wallet safety checks

Four TLA+ models check event order. Eleven configurations expose unsafe
protocols. Ten correspond to earlier behavior. PayjoinBefore is a negative
control that removes the existing session mutex. The Rust tests exercise
these boundaries and check coin selection and encodings on concrete data.

[Cloud backup recovery](CloudRecovery.md) has its own model and script.

[Recovery key ownership](RecoveryKey.md) has its own model and script.

[Coin Control and Send Max](CoinMax.md) has its own model, proofs and tests.

The TLA+ checks use finite state spaces. Verus checks the Rust models
below for arbitrary finite input sizes.

## Kani checks of production Rust

The [cove-spend crate](../../rust/crates/cove-spend/src/lib.rs) contains the
functions that Cove calls. It uses `no_std` and has no dependencies. Kani
compiles the inline proof harnesses only with `cfg(kani)`. The
[Linux workflow](../../.github/workflows/kani.yml) runs separately from the
stable Rust and mobile builds.

Use Kani 0.68.0 on x86-64 Linux. For a new installation, follow the Kani
setup step in the workflow. From `rust/`, run the [solver setup](../../rust/crates/cove-spend/setup-cvc5.sh)
once to download cvc5 1.5.0 and check its SHA-256 digest. The setup writes
only to `target/kani-solvers`. Repeat it after cleaning that directory.

```sh
bash crates/cove-spend/setup-cvc5.sh
```

From `rust/` with the workspace dependencies in the Cargo cache, run

```sh
export CUDA_VISIBLE_DEVICES="" CARGO_NET_OFFLINE=true
export PATH="$PWD/target/kani-solvers:$PATH"
cargo kani --version
cargo kani -p cove-spend
cargo test --offline --locked -p cove-spend
cargo fmt --all -- --check
cargo clippy --offline --locked --workspace --all-targets -- -D warnings
```

Expect 26 successful harnesses, no failed or unreachable checks and all
84 cover properties satisfied. The cover properties check that the inputs
can reach both sides of important decisions. To print a counterexample
after a change, use the following command.

```sh
cargo kani -p cove-spend --harness spend_and_shortfall \
    -Z concrete-playback --concrete-playback print
```

For the rounding error in the negative checks below, use CaDiCaL to
print a concrete input without translating the full trace to integers.

```sh
cargo kani -p cove-spend --harness wide_minimum_fee --solver cadical \
    -Z concrete-playback --concrete-playback print
```

Run the affected Cove tests in separate processes, as described in
[Testing](../testing.md#running-the-rust-tests). Some tests replace the
process-wide wallet database and keychain.

```sh
cargo nextest run --offline --locked -p cove --lib -- \
    send_flow_manager fee_bump backup cloud_backup_manager wallet_manager
```

### Properties and limits

* [Balance](../../rust/crates/cove-spend/src/balance.rs) compares the
  65-bit total with the unlocked balance for every pair of `u64` amounts.
  A missing fee leaves the result pending only if the amount fits. A zero
  entry shows no warning. The deficit stays exact through subtraction.
  Only the existing 64-bit display field caps an unrepresentable deficit.
* [Outputs](../../rust/crates/cove-spend/src/output.rs) count the confirmation
  block as the first of 100 for all `u32` heights. A stale tip or a missing
  confirmation cannot mature a reward. Locks exclude even mature rewards
  and trusted change. BDK still selects coins and checks maturity at build time.
* [Replacement fees](../../rust/crates/cove-spend/src/fee_bump.rs) use
  satoshis and weight units. The starting rate adds 250 sat/kwu. The
  replacement must also cover the original fee plus its own relay fee,
  keeping the intermediate fee in `u128` before computing the covering rate.
  Rates round up to a 25 sat/kwu step. Only final values saturate. A result
  above `u64::MAX` cannot guarantee coverage or step alignment. A zero
  weight uses one unit for rate calculation and pays zero relay fee.
* [Cloud Backup](../../rust/crates/cove-spend/src/backup_policy.rs) checks
  the [write table](../cloud_backup.md) for every body, command, writer,
  generation, lookup key (`Option<u64>`), and claim match. The proof uses
  arbitrary identities and both outcomes of namespace membership. A stale
  generation cannot write or clean up a source. Closed policies run nothing.
  While off, only a matching Enable, Restore or Discard claim can run its
  permitted command. Row consent, inventory checks, generation allocation
  and remote I/O stay in Cove.
* [Backup framing](../../rust/crates/cove-spend/src/backup.rs) checks all
  salt, nonce and length fields, exact v4 header wire offsets for salt and
  nonce, little-endian encoding, file version 4 and payload versions 1 and 2.
  The parser receives arbitrary files of 0 to 65 bytes. The byte comparison
  loops have an unwind bound of 50 with unwinding assertions enabled.
  Separate checks cover all `u32` declared lengths and `u64` remaining
  lengths, including the 32-bit size limit on a 64-bit host. Decoding never
  adds an untrusted offset. Encryption, compression and JSON parsing are
  outside the proofs.

The fee proof uses the quotient and remainder laws of unsigned Rust division.
For numerator `q*d + r` with `0 <= r < d`, the production rounding function
must return a quote such that `0 <= (quote - q)*d - r < d` when representable.
This checks every `u128` quotient and every positive `u64` divisor. For a
requested fee scaled by 1,000, the difference is the excess in thousandths
of a satoshi. Rounding the covered amount back to satoshis cannot reduce the
fee. Separate full-width proofs check monotonicity for ordered quotients and
remainders, floor composition (`rate_floors`), display-step rounding
(`display_step`) and arithmetic safety (`replacement_bounds`).

For every pair of `u64` fees and replacement weights, `wide_minimum_fee`
checks that `minimum_fee_wide` returns the original fee plus one satoshi
per four weight units or fraction thereof. The proof computes this sum
independently in `u128`. `relay_fee_bounds` checks that `minimum_fee`
returns the same sum capped at `u64::MAX`.

`heavier_replacement` and `lighter_replacement` check `minimum_fee_rate`
for every `u64` fee with original and replacement weights of (440, 564)
and (564, 440) respectively. Each representable rate is a multiple of
25 sat/kwu. Cross-products in `u128` check that it exceeds the original
rate by at least 250 sat/kwu and covers the full replacement fee. The
previous step fails at least one floor. When the result is `u64::MAX`,
even the largest multiple of 25 that fits in `u64` fails a floor.

These four harnesses use cvc5 with `--solve-bv-as-int=sum` to solve
constant-divisor arithmetic as integer constraints. With both weights
symbolic, the divisors and both factors in the cross-products can vary.
To limit solver time, `replacement_floors_exact` checks both floors for
all combinations of fees and weights from 0 through 15. `rate_covers_fee`
checks fees 0–255 and weights 1–255. The
[regression tests](../../rust/crates/cove-spend/tests/regressions.rs) also
run the conversions together at large values.

### Negative checks

Each temporary change made the named harness fail. All changes were removed
before the full run. Here `MAX` means `u64::MAX`.

| Temporary change | Failing harness | Counterexample |
|---|---|---|
| Saturate before comparing and subtracting | `spend_and_shortfall` | Amount `MAX - 2`, fee `MAX`, balance `MAX` incorrectly fits |
| Saturate the fee times 1,000 before division | `wide_rate` | Fee and weight both `MAX` give 1 instead of 1,000 sat/kwu |
| Replace relay product overflow with the maximum fee | `relay_fee_bounds` | Original fee 0 and weight `MAX` give `MAX` instead of 2⁶² sats |
| Omit the remainder round-up in `fee_for_rate_wide` | `wide_minimum_fee` | Original fee 2 sats and weight 1 give 2 instead of 3 sats |
| Add one to the age in 32 bits | `output_spendability` | Confirmation at height 0 and tip `u32::MAX` overflow |
| Reverse the generation comparison | `write_authorization` | An ordinary write for generation 0 runs under generation 2⁶³ |
| Accept trailing bytes | `payload_lengths` | A declaration of 4,294,966,779 bytes accepts 4,294,967,291 bytes |

## Verus unbounded proofs

The [standalone crate](../../rust/verus/) verifies executable Rust models by
induction. The proofs have no fixed loop or graph depth limit. They apply to
finite inputs that fit in memory under the arithmetic conditions below.
The [workspace](../../rust/Cargo.toml#L10) excludes this crate. It has its
[own lockfile](../../rust/verus/Cargo.lock). Cove and its mobile builds do
not depend on Verus or vstd.

Use Rust 1.100.1 and Verus 0.2026.12.20.7c69201 on x86-64 Linux. The
[Verus workflow](../../.github/workflows/verus.yml) checks the release
archive checksum and runs only for proof crate or workflow changes, or on
manual request. With both Verus binaries on PATH, run from `rust/verus/`.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo verus verify --locked
```

### Coin selection

The [selection model](../../rust/verus/src/coin_selection.rs) assigns an
index to each distinct outpoint. The [candidate filter](../../rust/crates/cove-bdk/src/coin_selection.rs#L17)
keeps the first full record in encounter order. Required coins take priority.
No outpoint occurs twice across the two results. For any bounded random
draws, the [shuffle](../../rust/crates/cove-bdk/src/coin_selection/deterministic_random_draw.rs#L47)
preserves length, the exact multiset and any initial outpoint uniqueness.
It makes zero swaps on an empty list and exactly `n - 1` otherwise.

The [draw](../../rust/crates/cove-bdk/src/coin_selection/deterministic_random_draw.rs#L26)
puts all required coins first. A funded [scan](../../rust/crates/cove-bdk/src/util.rs#L15)
stops at the first optional input. A later required coin would be lost.
The model encodes this order with the length of the required prefix.
It proves inclusion of that prefix, the first sufficient stopping point,
and preservation of distinctness. On failure the shortfall includes all
input fees and the available amount includes every coin.

Input weights include base and satisfaction weight. Fees use satoshis per
1,000 weight units and round up separately for each input. Each weight
times rate plus 999, the sum of input values, and target plus all input
fees must fit in `u64`. The [change decision](../../rust/crates/cove-bdk/src/util.rs#L66)
takes the computed output fee and a positive dust threshold. The selected
value equals the target plus input fees plus either the change and its fee
or the entire remainder. Change meets the threshold. A dropped remainder
is less than the threshold plus the change fee. The
[fixture tests](../../rust/verus/tests/selection.rs) include the
[Cove boundary](../../rust/crates/cove-bdk/src/coin_selection/tests.rs#L29)
where a 1,000 sat input gives 294 sats of change at a target of 607 sats.

### Portfolio balances

The [balance model](../../rust/verus/src/portfolio_balance.rs) starts with
[canonical outputs and their categories](../../rust/src/manager/portfolio_manager/projection.rs#L357),
wallet freshness and a common [spent set](../../rust/src/manager/portfolio_manager/projection.rs#L453).
A dense index gives each outpoint one slot in the
[ownership map](../../rust/src/manager/portfolio_manager/projection.rs#L447).
The [category maximum](../../rust/src/manager/portfolio_manager/projection.rs#L130)
is commutative, associative and idempotent. Each occupied slot has a visible
owner and holds the most restrictive reported category. If owners agree
on the value of each shared output, any wallet permutation preserves the
entire map and every balance bucket.

[Individual balances](../../rust/src/manager/portfolio_manager/projection.rs#L476)
count unspent entries in each visible row. Hidden and unavailable rows have
zero contribution. A hidden wallet can still supply evidence for the spent
set before this step. The [portfolio sum](../../rust/src/manager/portfolio_manager/projection.rs#L545)
counts each unspent slot once. The proof equates each of the
[four buckets](../../rust/src/manager/portfolio_manager/projection.rs#L26)
and their total to mathematical sums. Each row total and each possible
deduplicated total must fit in `u64`. The exact hidden, stale and unsynced
counts must each fit in `u32`. Unavailable rows count as unsynced even
when hidden.

### Transaction packages

The [graph model](../../rust/verus/src/portfolio_graph.rs) proves the three
join laws for [observations](../../rust/src/manager/portfolio_manager/projection.rs#L315).
Lower confirmation height wins, then later confirmation time. A confirmation
overrides pending or evicted evidence. Transaction IDs index an immutable
list of input lists. Each input identifies a parent and an output number.
Parents outside the list are unobserved.

For [package collection](../../rust/src/manager/portfolio_manager/projection.rs#L260),
the termination measure compares undiscovered vertices, stack depth and
inputs left in the top frame, in that order. This covers cycles and
self-spends. The model reserves inputs when each frame finishes and commits
the tentative state only on success. Cove checks inputs as it visits them.
Both checks require disjoint claims within the package and against prior
winners. Failure leaves every prior decision and claim intact.

The model takes [confirmed candidates](../../rust/src/manager/portfolio_manager/projection.rs#L201)
first, then any supplied [pending order](../../rust/src/manager/portfolio_manager/projection/pending.rs#L16).
The accepted order places each observed parent strictly before its child,
excluding cycles and rejected parents. Claimed inputs equal the union of
accepted inputs, with no repetitions or double spends. Pending acceptance
can only append to the confirmed transactions and claims.
[Portfolio tests](../../rust/verus/tests/portfolio.rs) cover shared outputs,
wallet reversal, eviction and six-transaction graphs with cycles, conflicts
and a shared ancestor.

### Proof boundaries and negative checks

These are separate implementations. The proofs do not establish equivalence
to the production source. They omit BDK extraction, key and script decoding,
weight construction, random number generation, branch and bound, freshness
and maturity calculations, SQLite persistence and concurrent actor scheduling.
The graph proof checks safety for any supplied order. It does not select
that order or verify the [pending queues](../../rust/src/manager/portfolio_manager/projection/pending.rs#L224),
[conflict cache](../../rust/src/manager/portfolio_manager/projection/pending/conflicts.rs#L27)
or the exact set of winners chosen by those optimizations. Rust callers
must meet the proof preconditions. Ordinary builds erase the proof code.

Each temporary fault failed verification. All three were removed.

| Fault | Failed property |
|---|---|
| Allow required outpoints back into the optional list | Required precedence and optional provenance |
| Replace the shared category with a less restrictive one | Maximum category across visible reports |
| Skip the first input when checking existing claims | No duplicates in the growing claim list |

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
check_model Locks ConflictBefore
check_model Locks Locks
check_model Draft DraftBefore
check_model Draft LifetimeBefore
check_model Draft Draft
check_model Payjoin PayjoinBefore
check_model Payjoin Payjoin
check_model Chain ReplacementBefore
check_model Chain CopyBefore
check_model Chain ReceiveBefore
check_model Chain ForkBefore
check_model Chain Chain
```

One run gave the following JSON statistics. Depth includes the initial state.
Failure counts cover the search up to the first violation. Parallel scheduling
can change these counts. Times are search and total wall time in milliseconds.

| Module | Configuration | Generated | Distinct | Depth | Backend | Search / total ms | Result |
|---|---|---:|---:|---:|---|---:|---|
| Locks | ToggleBefore | 86 | 44 | 5 | CPU interp | 0.31 / 2.633 | Preserved failed |
| Locks | LabelBefore | 34 | 22 | 4 | CPU interp | 0.218 / 2.294 | Preserved failed |
| Locks | SpendBefore | 60 | 31 | 4 | CPU interp | 0.251 / 2.402 | Admitted failed |
| Locks | ConflictBefore | 106 | 49 | 5 | CPU interp | 0.32 / 2.509 | Admitted failed |
| Locks | Locks | 237 | 75 | 8 | CPU interp | 0.381 / 2.522 | Pass |
| Draft | DraftBefore | 90 | 50 | 5 | CPU interp | 0.694 / 3.354 | Unique failed |
| Draft | LifetimeBefore | 259 | 101 | 5 | CPU interp | 1.046 / 3.516 | Lifetime failed |
| Draft | Draft | 758 | 263 | 9 | CPU interp | 1.689 / 3.973 | Pass |
| Payjoin | PayjoinBefore | 123 | 53 | 10 | CPU interp | 0.563 / 3.885 | Stable failed |
| Payjoin | Payjoin | 149 | 58 | 14 | CPU interp | 0.423 / 3.675 | Pass |
| Chain | ReplacementBefore | 47 | 29 | 4 | CPU interp | 0.536 / 3.249 | SafeRecovery failed |
| Chain | CopyBefore | 206 | 97 | 6 | CPU interp | 0.978 / 3.876 | SafeRecovery failed |
| Chain | ReceiveBefore | 65 | 36 | 4 | CPU interp | 0.53 / 3.067 | SafeRecovery failed |
| Chain | ForkBefore | 172 | 78 | 5 | CPU interp | 0.651 / 3.218 | SafeRecovery failed |
| Chain | Chain | 1576 | 424 | 18 | CPU interp | 1.875 / 4.406 | Pass |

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
rusqlite transaction. The redb table names and type names are unchanged.
The draft JSON gained one optional field. See [redb compatibility](../redb.md).

### Locks

[Locks.tla](Locks.tla) follows one unspent output, two toggles, one label
operation and one payment. The reference bit changes once per committed
toggle. A label operation has no authority to change that bit.

* **Lost toggle.** Both callers read unlocked. Both choose locked and both
  commit. The old manager also asked for unspent outputs in a second actor
  call. A scan could change that set. The [manager](../../rust/src/manager/wallet_manager/transaction_locks.rs#L26)
  now sends one [actor message](../../rust/src/manager/wallet_manager/actor.rs#L1104).
  The actor obtains the current unspent outputs and the
  [redb writer](../../rust/src/database/wallet_data/label.rs#L515) makes the
  decision and updates the whole batch. Coin control can write outside the
  actor, so an actor message alone would be insufficient. All locked means
  unlock. Mixed means lock all. An empty set returns None.
* **Lost lock.** A label edit reads an unlocked record. The user locks it.
  The prepared label overwrites the lock. [Generated labels](../../rust/src/database/wallet_data/label.rs#L408)
  now read the previous transaction text, merge the current lock and
  write the transaction, address, input and output labels in one writer.
  An independent input, address or output label keeps its text.
  [Deletion](../../rust/src/database/wallet_data/label.rs#L479) compares
  the current transaction and each generated item with the prepared
  values. It retains locks. [BIP329 import](../../rust/src/database/wallet_data/label.rs#L296)
  merges omitted spendability inside the writer. An explicit value
  requests a change. [Tests](../../rust/src/label_manager.rs#L578)
  interpose independent edits before applying a batch or a deletion.
* **Stale payment.** Build a PSBT, lock its coin, then request payment.
  The old path reached the keychain. [Payment admission](../../rust/src/manager/wallet_manager/actor/transactions.rs#L1310)
  checks the current locks before signing a new payment or submitting an
  external signature. The read is the decision point. A later lock cannot
  recall an admitted network request or a signed Payjoin Original.
* **Pending conflict.** A synced spend can remove a locked input from
  BDK's unspent set. This used to admit a stale payment. The
  [exception](../../rust/src/manager/wallet_manager/actor/fee_bump.rs#L310)
  requires a canonical replaceable wallet payment, all its inputs, a
  sufficient fee increase and matching recipients. A single-output Max
  bump must keep the script and input set. Only the original's inputs
  qualify. [A fake node test](../../rust/src/manager/wallet_manager/fake_node_tests/fee_bump.rs#L707)
  exercises the permitted case.

The model checks admission of a new payment. A competing pending spend
can hide its input. Fee bump eligibility and independent text are checked
in Rust. The [two-caller test](../../rust/src/manager/wallet_manager/transaction_locks.rs#L119)
holds the actor at a barrier until both toggles are queued. Adjacent tests
cover mixed and spent outputs. The [conflict test](../../rust/src/manager/wallet_manager/actor.rs#L3604)
and [payment test](../../rust/src/manager/wallet_manager/actor.rs#L3704)
check rejection before a node request.

### Draft ownership

[Draft.tla](Draft.tla) uses one unsigned transaction ID and two competing
saves with separate owner identities. Both used to observe absence. Each
then inserted its own record and claimed ownership. The second overwrote
the first. With different wallet IDs both indexes could point at the last
row. The [regression](../../rust/src/database/unsigned_transactions.rs#L490)
replays the two reads followed by the two writes.

[Save](../../rust/src/database/unsigned_transactions.rs#L117) checks the
primary key and writes the record and wallet index in one writer. Only the
inserting caller gets New. An existing row can be shared within the same
wallet. A different wallet gets a conflict. A [failed save](../../rust/src/manager/send_flow_manager/finalize.rs#L359)
stops export and keeps the earlier draft. [Listing](../../rust/src/database/unsigned_transactions.rs#L231)
reads one snapshot. [Wallet deletion](../../rust/src/database/unsigned_transactions.rs#L260)
drops a stale index entry without deleting a primary row owned elsewhere.
[Both save paths](../../rust/src/manager/wallet_manager/unsigned_transactions.rs#L29)
take a [persistence permit](../../rust/src/wallet_lifecycle.rs#L557) before
checking the manager and keep it through commit. Deletion waits for those
permits. A store writer lookup alone can return the open actor's address.

**Recreated draft.** Flow A builds Max. A user deletes the draft. Flow B
recreates the same transaction. A's next build could delete B's row.
[Session ownership](../../rust/src/manager/send_flow_manager/finalize.rs#L522)
now includes a random 128-bit insertion ID. The [delete writer](../../rust/src/database/unsigned_transactions.rs#L165)
compares wallet, txid and insertion ID before removing either row. Pruning
uses the same comparison. An older record without an ID can be opened
and explicitly deleted, but a new flow cannot claim it as its own.
[Fake node tests](../../rust/src/manager/wallet_manager/fake_node_tests.rs#L1199)
exercise failed export and recreation. The model explores both same-wallet
and separate-wallet flows and up to two consecutive insertions. States 4
and 5 mean reuse and ownership conflict. It assumes unique insertion IDs.

**Change reservation.** A draft reserves change. Different drafts may
spend the same inputs. The [build](../../rust/src/manager/wallet_manager/send_transactions.rs#L31)
and registration are separate. A [scan reload](../../rust/src/manager/wallet_manager/actor.rs#L1724)
between them used to release the new change address. It now
[retains live reservations](../../rust/src/wallet/addressing.rs#L467)
on the same internal scripts. A restart restores saved drafts only. The
[regression](../../rust/src/manager/wallet_manager/actor.rs#L3431)
builds, persists and reloads before asking for the next change address.

[Reopening](../../rust/src/manager/wallet_manager/actor/transactions.rs#L222)
checks both current unspent outputs and locks. [Pruning](../../rust/src/manager/wallet_manager/actor/transactions.rs#L381)
reads drafts, [checks settlement](../../rust/src/manager/wallet_manager/actor/transactions.rs#L2151),
persists the graph and deletes each settled record separately. A crash or a
concurrent save can leave a stale draft for a later scan. A matching unsigned
ID, a confirmed conflict or the current broadcast can settle a draft.
An unrelated unconfirmed conflict alone cannot. The model checks insertion ownership, cached deletes and the index.
It does not restore a pruned draft after a reorg or model address indexes.

### Payjoin

[Payjoin.tla](Payjoin.tla) checks two contenders for a single wallet slot,
one outpoint, the Original and one proposal. It separates the following
operations.

1. The [send gate](../../rust/src/manager/wallet_manager/actor/transactions.rs#L880)
   and [setup handler](../../rust/src/manager/wallet_manager/actor/transactions.rs#L981)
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
   A late response cannot overwrite a committed choice. EventRead saves
   a snapshot before any marker exists. EventWrite can replay that snapshot.
   With serialization disabled, a fallback commits between them. The late
   event then erases the marker before the node accepts anything. Stable
   compares the marker and node against the first committed choice until
   cleanup. This counterexample tests the need for the existing mutex.
4. [Broadcast](../../rust/src/manager/wallet_manager/actor/payjoin_broadcast.rs#L28)
   shares a request by wallet ID and txid within a process.
   [Recovery](../../rust/src/manager/wallet_manager/payjoin.rs#L1425)
   can resend identical bytes. The node may have accepted them before a
   crash. [Success](../../rust/src/manager/wallet_manager/actor/transactions.rs#L1707)
   saves the SQLite graph before [accounting and cleanup](../../rust/src/manager/wallet_manager/actor/transactions.rs#L1092).
   A crash between stores leaves the marker for recovery.

The model checks retained authorization and matching transaction identity,
including restart while a terminal writer holds the mutex. It combines
recoverable POST events and relay choice into one bit, and treats each
transaction kind as one immutable byte string. A crash before a recoverable
POST goes to fallback. The model omits failed session creation, storage
errors, expiration, damaged records, hostile replies, receiver broadcasts
and confirmed conflicts. It checks neither eventual delivery nor a single
network request. [Local crash tests](../../rust/src/manager/wallet_manager/payjoin_e2e_tests/crash.rs#L60)
interrupt actual writes and node acceptance. See [test coverage](../testing.md).

### Sync and replacement

[Chain.tla](Chain.tla) starts with one listed transaction with locked change.
The predecessor can be pending (0) or confirmed (3). The replacement can
be pending (1) or confirmed (2). A fork can replace the confirmed predecessor
or disconnect the replacement's confirmation. A crash drops one pending
reply and restores the last SQLite graph. ReceiveBefore lets a superseded
receive request mutate the graph. ForkBefore skips lock transfer when a
fork displaces a confirmed predecessor. Both break SafeRecovery.
A conflicting draft can be pruned after durable confirmation.

**Lost replacement lock.** Broadcast used to commit SQLite before copying
the lock. A crash made the old transaction unlisted, so replay missed its
lock. Checking only the new transaction bodies also missed a previously
known conflict promoted on a fork. Choosing the latest predecessor missed
locks when a replacement combined two payments.

[Scans](../../rust/src/manager/wallet_manager/actor.rs#L1563),
[receive sync](../../rust/src/manager/wallet_manager/actor/receive_address.rs#L661),
[regular broadcasts](../../rust/src/manager/wallet_manager/actor/transactions.rs#L1432)
and [Payjoin](../../rust/src/manager/wallet_manager/actor/transactions.rs#L1707)
use the [same commit path](../../rust/src/manager/wallet_manager/actor/graph.rs#L74).
The actor tracks competing spenders, their descendants and the heights
of their anchors. A descendant can select its ancestors. Even a tip
extension can bring a known anchor into the chain. The actor checks new
inputs against BDK and the rest of the batch. It skips the preview only
when the update leaves all conflicts and their selection unchanged.
Repeated anchors and observations can skip the preview. A new anchor,
a later sighting or eviction, or a change at a tracked block height still
requires a comparison.

Otherwise the actor [previews the update](../../rust/src/manager/wallet_manager/actor/fee_bump.rs#L352)
on copies of the BDK graph and chain. It compares the newly selected
transactions with the previous canonical wallet list. For each direct
conflict, matching scripts inherit locks. Locked internal change can
move to a new internal script. The [batch](../../rust/src/manager/wallet_manager/actor/fee_bump.rs#L405)
includes every listed predecessor. An unlisted historical version cannot
undo a subsequent unlock.

**Change beyond the lookahead.** Revealing only the last active indices
missed change when a targeted sync supplied no indices. The first output
could extend the range of known scripts to include a second output.
The preview now follows BDK's `Wallet::apply_update` and
`IndexedTxGraph::apply_update`. After revealing the reported indices, it
indexes the graph's added transactions, then its added individual outputs.
The [lookahead test](../../rust/src/manager/wallet_manager/actor.rs#L3717)
checks that both change outputs inherit the lock.

**Lost label after restart.** A stop after SQLite committed used to skip
the label copy. On restart the replacement was already listed, so a retry
did not copy the label. The actor now applies the update in memory to get
the transaction details, copies the label, then persists the graph.
The [redb writer](../../rust/src/database/wallet_data/label.rs#L408)
preserves the lock when it generates output labels. Label errors are
logged and allow the graph commit. Chain models lock transfer only.
The Rust tests check script discovery and label text.

**Failed transfer.** Logging a lock error and continuing used to permit
an unlocked commit. CopyBefore demonstrates the crash. A failed redb read
or write now discards the preview before any live BDK mutation. Accepted
broadcasts stay queued, block spending and retry before another graph
update. The unsigned draft or Payjoin marker stays available for recovery.
The queue is in memory. After a process exit a scan or Payjoin replay
must rediscover the transaction. Redb can commit first and leave a lock
on a future outpoint. Reapplying that lock is safe.

[Commit interruption](../../rust/src/manager/wallet_manager/actor.rs#L3454)
stops just after the SQLite commit, closes the actor, clears the redb
connection cache and verifies the lock and label after reopening both
stores. Other tests cover
[ordinary scan batches](../../rust/src/manager/wallet_manager/actor.rs#L3568),
[a child's anchor on a new tip](../../rust/src/manager/wallet_manager/actor.rs#L3604),
[a failed save](../../rust/src/manager/wallet_manager/actor.rs#L3641),
[repeated observations](../../rust/src/manager/wallet_manager/actor.rs#L3673),
[two predecessors](../../rust/src/manager/wallet_manager/actor.rs#L3775),
[a fork without another transaction body](../../rust/src/manager/wallet_manager/actor.rs#L3795)
and [failed transfer with retry](../../rust/src/manager/wallet_manager/actor.rs#L3827).

[Electrum](../../rust/crates/cove-bdk-progressive-scan/src/electrum.rs#L88)
and [Esplora](../../rust/crates/cove-bdk-progressive-scan/src/esplora.rs#L143)
wrap scripts with empty expected txid sets in progressive scans. They
record sightings and confirmation anchors. The [eviction helper](../../rust/crates/cove-bdk-progressive-scan/src/core.rs#L160)
cannot infer missing transactions from these empty sets.
[Scan generation checks](../../rust/src/manager/wallet_manager/actor/scan.rs#L378)
and the [wallet event check](../../rust/src/manager/wallet_manager/actor.rs#L1497)
discard obsolete work. [Targeted confirmation](../../rust/src/manager/wallet_manager/actor/transaction_confirmation.rs#L253)
checks the active transaction and generation. Both [cached address checks](../../rust/src/manager/wallet_manager/actor/receive_address.rs#L180)
and [targeted replies](../../rust/src/manager/wallet_manager/actor/receive_address.rs#L697)
check the wallet generation and current receive request before mutation.

The model's graph is the proposed view until commit. It models a failed
lock copy, one competing edit of the old key at a time and a retry through
a later update. Transfer covers locks observed at the read. Subsequent
edits affect the old key only. It assumes the reported fork and BDK
selection. Multiple predecessors are tested in Rust. The model excludes
edits to the replacement itself, arbitrary conflicting server replies,
eviction without replacement, failed SQLite commits, corruption, power
loss and partial filesystem writes.

## Rust checks

From `rust/` with cached dependencies and an isolated test home, run

```sh
export CUDA_VISIBLE_DEVICES="" CARGO_NET_OFFLINE=true
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --locked --offline -p cove-bdk -p cove-types
cargo test --locked --offline -p cove --lib -- \
    formal_ database::key::outpoint::tests:: \
    deleting_one_of_two_drafts_that_share_change_keeps_it_reserved \
    a_saved_draft_keeps_its_change_address_across_a_relaunch \
    a_saved_draft_resumes_after_relaunch_and_deleting_it_releases_its_change_address \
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
* [Coin control](../../rust/src/manager/send_flow_manager/coin_control.rs#L133)
  used to count a repeated 15,000 sat coin twice in a 35,000 sat list.
  [The list](../../rust/crates/cove-types/src/utxo.rs#L141) now counts each
  outpoint once. [Manual Max](../../rust/src/manager/wallet_manager/actor/transactions.rs#L298)
  uses the same distinct inputs for estimation and BDK. Previously a
  repeated 80,000 sat coin produced an unfunded 80,110 sat request.
  The [PSBT builder](../../rust/src/manager/send_flow_manager/psbt_builder.rs#L33)
  delegates amount, drain and manual selection to the actor.
* [Wallet tests](../../rust/src/manager/wallet_manager/actor.rs#L3347)
  check one known 80,000 sat input against the output sum plus
  [PSBT fee](../../rust/crates/cove-types/src/psbt.rs#L76) in widened
  arithmetic. They cover change, one extra sat added to the fee and drain
  at 1, 1.004, 2.5, 25 and 100 sat/vB. The manual test repeats the input
  one, two and three times. These are bounded checks with valid Bitcoin
  values, consistent prevouts and a standard script. They make no claim
  for contradictory metadata, arbitrary weights or overflowing fee rates.
* [Draft and encoding tests](../../rust/src/database/unsigned_transactions.rs#L417)
  compare complete records, including optional fee bump data, through
  [JSON](../../rust/crates/cove-types/src/redb.rs#L10), [CBOR](../../rust/src/database/cbor.rs#L11)
  and the real redb table. They also check [PSBT bytes](../../rust/crates/cove-types/src/psbt.rs#L49),
  Bitcoin transaction bytes, [txid keys](../../rust/crates/cove-types/src/transaction/tx_id.rs#L103)
  and [outpoint keys](../../rust/src/database/key/outpoint.rs#L40).
  Five txid patterns and seven output indexes through the maximum u32
  give 35 keys. Three spendability states and two label states give 210
  output records. The tests cover valid data. They do not check arbitrary
  malformed bytes or migrations from unknown versions.
