# Dashboard and sidebar balances

The Rust portfolio reads the results of existing wallet sync. A refresh does
not start discovery, update the chain, open a node connection, request prices,
or start transaction watchers. It cannot make an old wallet current.

## Release switch

The only release switch is `UNIFIED_DASHBOARD_ENABLED` in
[`rust/src/feature_flags.rs`](../rust/src/feature_flags.rs). It is `false` for
v1.5. Set that one constant to `true` for v1.6. The UniFFI function
`unified_dashboard_enabled()` exposes the same value as
`unifiedDashboardEnabled()` in Swift and Kotlin. Check it before adding the
screens. Do not add platform flags.

When disabled, auth returns no portfolio manager. Wallet and app hooks skip
portfolio work. There is no portfolio worker, closed-wallet read or cache
access, even if another build left rows in the database. Scope checks and
fallible mode reads remain in effect.

Both mobile clients call `RustAuthManager.enter_wallet_mode(mode)` for every
Main or Decoy PIN unlock and for Main biometric authentication. On error,
keep the app locked. A successful result tells the client whether to reset
its screens before unlocking. If the saved mode is malformed, Rust restores
only the authenticated mode's saved selection and discards the live selection.
An unreadable database cannot authorize an unlock.

## Session and presentation

After authentication, call `RustAuthManager.portfolio_manager()`. It returns
no manager while the app is locked, a scope change or wipe is in progress, or
the selected network and mode cannot be read. Each manager belongs to one
network, mode and unlock generation. Dashboard and sidebar share one worker.

1. Subscribe with `listen_for_updates`, retain the returned
   `PortfolioSubscription` and take the initial `state()`. Show no amounts
   for `Loading`, `Unavailable` or `Cleared`. Call `cancel()` when the screen
   detaches and release the handle. Dropping the handle also cancels delivery.
2. Deliver notifications on the UI thread. Use the original manager for
   `changes_since(last_applied_revision)`. Apply all changed fields together.
   A missed revision returns a replacement. Skip `Unchanged`. A notification
   carries no wallet data. Never queue a resolved view across an unlock.
3. Clear both surfaces on lock, send confirmation lock, mode change, network
   change or wipe. Release the old manager and subscription. Acquire a new
   manager after the next unlock or selection. Ignore callbacks from a manager
   the screen has released. Revisions are local to the manager's generation.
4. Dispatch `Refresh` when the surface becomes visible or returns to the
   foreground. Persisted wallet and metadata changes request a refresh
   automatically. Concurrent requests coalesce. A refresh recalculates ages.
   A request during a scan allows the current snapshot to publish before the
   next scan. A wallet change invalidates the in-flight snapshot.

Lock records the time and revokes the active generation immediately. It clears
the view and cancels actor waits without waiting for local reads. A new
generation can start only after the reads finish. Mode and network changes
and wipe wait for the reads before changing storage. A delayed actor message
must acquire its own current read permit.
An unreadable or malformed scope invalidates the generation. Opening a
different wallet with its old manager cannot recover any data.

## Display contract

All amounts are integer satoshis. The visible total includes confirmed,
trusted pending, untrusted pending and immature outputs of visible wallets.
The wallet type distinguishes hot, cold, watch-only and xpub-only holdings.
This is a holdings view. Use the send flow for coin locks and spendability.

The sidebar follows wallet order. Each wallet shows its own coins. The total
counts each outpoint once even with overlapping descriptors. A known spend
removes the old coin from every copy, including when only the receiving
wallet has seen the transfer. Change absent from all local graphs cannot be
counted until a wallet discovers it. Pending activity appears first. Each
transaction ID has one row with visible input owners, visible output owners,
and the totals of the known owned inputs and outputs. Change can put the same
wallet on both sides. Those totals do not establish a fee or net amount sent
to an external recipient.

When wallet graphs disagree on a spend, a confirmed transaction wins over a
pending one. Earlier confirmation heights win between confirmed spends.
The portfolio compares competing spends across all wallets before it
counts outputs. This includes change that one wallet omitted from its
local transaction list. The latest direct observation wins between
pending spends. An eviction cancels observations at or before that time
in every wallet. A pending child cannot make its parent more recent.
A payment with no current observation can enter the portfolio only
with a winning descendant. If two such parents spend the same input,
the portfolio compares their observed descendants. It checks that all
required ancestors can spend their inputs together before it accepts
any of them.
A confirmed child establishes its parent only if the child wins.
Ties use a deterministic transaction ID order. The view excludes replaced
transactions and all their descendants, including when a hidden wallet
observed the replacement.

Hidden wallets carry no amounts. Their coins and wallet associations are
excluded from the visible total and activity. Their known spends can still
retire old coins. Show the hidden count and both coverage counts next to the
total, including when the visible total is zero.

- A wallet is synced if initial discovery finished and the last completed
  sync is less than one hour old.
- A wallet with completed discovery is stale after one hour or if its sync
  time is missing or in the future.
- The unsynced count includes partial discovery, never synced wallets and
  unavailable stores. Partial discovery has a completed scan or activity
  without a completed full scan. An unavailable wallet contributes no
  amount. A legacy wallet needs a normal wallet open to migrate its store.

## Persistence and lifecycle

Open wallets project the live BDK graph on the wallet actor. The actor must
match the inventory metadata and the descriptor must match the address type.
A closing or busy wallet and an actor timeout produce an unavailable row.
One timer retries while the session is active, starting at 250 milliseconds
and doubling the delay up to eight seconds. Closed wallets
hold construction and persistence permits for one wallet at a time. They
read a single SQLite transaction with a read-only handle. The worker checks
the descriptor type and network, hashes the BDK change set, and reuses only
a matching, intact cache row. A failed cache write leaves the valid SQLite
projection visible if its session remains current. Legacy metadata or a
remaining file store blocks closed reads during migration.
See [redb compatibility](redb.md). A changed
store after an interrupted address switch is unavailable until a normal
wallet open repairs its metadata. The portfolio never repairs a wallet.

## Mobile follow-up

The checked-in Swift and Kotlin bindings include this API. Build both apps
on their mobile build hosts. Wire one session owner to SwiftUI and Compose, render the
summary, sidebar and activity, and clear platform-owned views on lock.
Test foreground return, rapid Main and Decoy switches, hiding balances,
deletion, address changes and wipe on both platforms. Keep existing device
keychain access requirements and sync policies.
