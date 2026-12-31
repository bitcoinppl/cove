# Cove Architecture

## TL;DR

- The Rust crate in `rust/` is the single source of truth for wallet logic, networking, persistence, and hardware integrations. BDK is the main library powering all things bitcoin-related.
- Model the domain correctly before optimizing for a small patch. Durable fixes should represent state, ownership, and invariants explicitly in Rust data structures and persisted records instead of compensating with temporary UI logic, string flags, or caller-specific conditionals.
- SwiftUI (iOS) and Jetpack Compose (Android) UIs talk to the Rust core through “Managers”, lightweight view-models that own the generated FFI objects, subscribe to reconciliation callbacks, and expose platform-friendly state.
- All cross-platform bindings are generated with UniFFI via custom scripts that live in `scripts/` and Just recipes; `just build-ios` and `just build-android` rebuild the Rust core, regenerate bindings, and drop artifacts into the mobile projects.

---

## Table of Contents

- [Rust Core](#rust-core)
- [UniFFI Bindings](#uniffi-bindings)
- [Mobile Frontends](#mobile-frontends)
- [Extending the Core](#extending-the-core)
- [Quick Pointers](#quick-pointers)

> **Getting Started?** See [CONTRIBUTING.md](CONTRIBUTING.md) for setup instructions and development workflow.

---

## Rust Core

**Layout.** The top-level crate (`rust/src/lib.rs`) re-exports a collection of domain-focused modules (wallets, routing, hardware, fiat, etc.) plus internal crates under `rust/crates/`. Everything compiles into `libcove.{a,so}` and the `coveffi` cdylib specified in `rust/uniffi.toml`.

**Data model first.** Make impossible states impossible. When a feature or bug reveals that the current types do not describe the real domain, fix the model instead of spreading compensating logic through managers or platform code. Prefer typed states, enums, records, and persisted schema that encode valid states directly instead of allowing invalid field combinations. If the model has to change, update the UniFFI API, generated bindings, migrations, and Swift/Kotlin call sites together so every layer shares the same contract.

The `cove` crate denies Clippy's `option_option`, `fn_params_excessive_bools`, `struct_excessive_bools` and `match_same_arms` lints. Model mutually exclusive states with an enum and group cases that take the same action. When a record needs independent flags, scope the lint expectation to that record and explain why.

**Internal crates** (`rust/crates/`):

- `cove-approval` - Rules that tie a signed transaction to the payment a user approved, with [Kani proofs](docs/formal/ApprovedTransaction.md)
- `cove-bdk` - BDK wallet functionality wrappers
- `cove-bip39` - BIP39 mnemonic handling
- `cove-common` - Shared constants and utilities
- `cove-device` - Platform abstraction for keychain and device features
- `cove-http` - Shared HTTP client builder and the `NetworkRoute` every connection takes (direct or through a Tor SOCKS5 proxy)
- `cove-fake-node` - Fake Esplora and Electrum node for tests and UI test runs; a dev-dependency only, never linked into the app
- `cove-macros` - Common Macros used by the other crates
- `cove-nfc` - NFC communication protocols
- `cove-spend` - Wallet arithmetic, backup framing and cloud write policy with [Kani proofs](docs/formal/README.md#kani-checks-of-production-rust)
- `cove-tap-card` - TAPSIGNER/SATSCARD integration
- `cove-tor` - Built-in Tor client (Arti) behind a loopback SOCKS5 server
- `cove-types` - Shared type definitions
- `cove-util` - General utilities (formatting, logging, result extensions)
- `uniffi_cli` - Custom UniFFI CLI wrapper for binding generation

**Async runtime.** The core is async-first: a Tokio runtime is initialised from the host app (`task::init_tokio`) and reused via a global `OnceLock`. Host apps must invoke `FfiApp::init_on_start` once after creating the app object (see the `.task { await app.rust.initOnStart() }` block in `ios/Cove/CoveApp.swift`) before dispatching actions so background tasks and caches spin up correctly.

Spawn, block and start actors only through `cove_tokio::task` (`spawn`, `spawn_blocking`, `block_on`, `spawn_actor`) or `cove_tokio::unblock::run_blocking`. Tokio's own `spawn`, `spawn_blocking`, `block_in_place` and `Handle::current`, and act-zero's `runtimes::tokio::spawn_actor`, use whatever runtime the calling thread is in, and panic with "there is no reactor running" when Swift or Kotlin polls the caller. `rust/clippy.toml` rejects them through `disallowed-methods`, along with the runtime builders and `cove_tokio::handle()`. The exemptions are `cove-tokio` itself, `cfg(test)` builds (tests run on their own runtimes), the `cove-fake-node` fixture, `cove-tor` spawning on the handle Cove passes in (`BuiltInTor::start`, `BoundBridge::serve`), and `tor::start_built_in`, which passes it.

An async UniFFI export without `async_runtime = "tokio"` is polled by Swift or Kotlin on a thread with no Tokio runtime, so anything in it that needs a reactor or timer, such as reqwest, `tokio::time`, `FutureTimeoutExt` or backon retries, panics with "there is no reactor running". With `async_runtime = "tokio"`, UniFFI wraps the future in `async_compat::Compat`, which still polls it on the caller's thread but inside a Tokio context: the current one, or else async-compat's own current-thread runtime, which is the one `bootstrap` installs as the app runtime. That is the usual fix, and it keeps CPU-heavy work such as backup crypto off the single app runtime thread. An export can instead hand its work to `cove_tokio::task::spawn` or `spawn_blocking` inside an async block or closure, which also moves the polling there. `just async-exports-check` (`cargo xtask check-async-exports`, in `just pre-push` and CI) fails on an async export without `async_runtime` that awaits anything other than such a hop or another export of the same impl that passes, or that polls through `select!` or `join!`. When nothing an export awaits needs Tokio, such as platform callbacks or flume sends, put `// runtime-free: <why>` right above it instead. The check reads source: a hop counts only when its path is written in full or imported by a `use` in the same file.

**Actor system.** Long-lived concurrent components use `act-zero` actors spawned onto the shared Tokio runtime. Use `task::spawn_actor()` to create actors.

Key actors include:

- `WalletActor` (`rust/src/manager/wallet_manager/actor.rs`) - Manages wallet state and operations
- `WalletScanner` - Handles blockchain scanning and syncing

Actors are ideal for components that need to process messages sequentially, maintain internal state, and send reconciliation updates back to the UI when work completes.

**Responsive actor handlers.** Act Zero actors process messages sequentially. An actor method that awaits slow network, wallet scan, cloud backup, filesystem, keychain, or persistence-heavy work inline can keep later actor messages waiting even though the awaited work is async. UI-facing manager actors should keep message handling short: validate inputs, snapshot state, update local authoritative state such as pending or scanning flags, emit immediate reconcile messages when useful, delegate slow work, then apply the result from a later typed actor message.

Use `cove_tokio::task::spawn` for narrow stateless one-shot work. When async work belongs to an actor and reports back to that same actor, prefer `AddrLike::send_fut` or `send_fut_with` over spawning a raw task and manually sending back through a captured address. Use `task::spawn_actor()` or an existing child actor pattern for queued, cancellable, stateful, retrying, coalesced, or ordered workflows. Existing examples include `WalletScanner`, `WalletScanWorker`, `TransactionWatcher`, and `CloudBackupSupervisor`.

Workers should report progress or completion through typed messages or an explicitly owned reconcile stream. They should not directly mutate a UI-facing manager's authoritative state or emit that manager's reconcile messages unless they own that state/reconcile path. The manager applies results, persists final state when needed, and emits targeted reconcile messages.

Rust closures are fine for narrow synchronous helpers, local transactions, and test hooks. They become a design smell when a lower-level service accepts a closure that mutates manager state, emits reconcile messages, dispatches actions, or drives a multi-step async workflow. Prefer an owned task or Act Zero actor with typed progress/completion messages so the owning manager remains responsible for state changes and reconciliation.

**Payjoin polling.** After a failed poll, the sender waits two seconds or until the session deadline, whichever comes first. The wait runs outside the actor handler so cancellation can complete immediately. A successful poll with no proposal starts the next poll immediately.

**Singleton pattern.** Many core components use singleton patterns for global access, implemented via `OnceLock`, `LazyLock`, or `ArcSwap`. Creating new instances returns cheap clones (typically `Arc` clones) of the global singleton, similar to how `AppManager.shared` works on iOS or `AppManager.getInstance()` on Android. Key singletons include:

- `Database::global()` (`rust/src/database.rs`) - Database access via `OnceCell<ArcSwap<Database>>`. Calling `Database()` from Kotlin/Swift returns an `Arc` clone of the global instance.
- `App::global()` (`rust/src/app.rs`) - Application state and routing coordinator via `OnceCell<App>`.
- `FfiApp::global()` (`rust/src/app.rs`) - FFI wrapper for app, always returns a new `Arc<Self>` that accesses `App::global()`.
- `AUTH_MANAGER` (`rust/src/manager/auth_manager.rs`) - Authentication manager via `LazyLock<Arc<RustAuthManager>>`.
- `Keychain::global()` (`rust/crates/cove-device/src/keychain.rs`) - Platform keychain access via `OnceCell`, initialized once by the host app.
- `Device::global()` (`rust/crates/cove-device/src/device.rs`) - Device capabilities access via `OnceCell`, initialized once by the host app.
- `FIAT_CLIENT` (`rust/src/fiat/client.rs`) - Price fetching client via `LazyLock<FiatClient>`.
- `FEE_CLIENT` (`rust/src/fee_client.rs`) - Fee estimation client via `LazyLock<FeeClient>`.
- `TorService::global()` (`rust/src/tor.rs`) - Tor mode, the built-in Tor client, and the network route via `LazyLock<TorService>`.
- `PRICES` & `FEES` - Thread-safe cached data via `LazyLock<ArcSwap<Option<T>>>` for lock-free reads with atomic updates.

This pattern is used throughout the codebase for shared resources and is safe to use from any thread. Platform code mirrors this with `AppManager.shared` (iOS) and `AppManager.getInstance()` (Android).

**Concurrency primitives.** The codebase uses `parking_lot::Mutex` and `parking_lot::RwLock` everywhere — use these instead of `std::sync` equivalents to keep things consistent. Prefer scoped blocks to release locks or borrows instead of explicit `drop(...)` unless explicit `drop` is actually needed.

**State reconciliation.** Each manager module owns a `flume` channel pair. Rust emits typed `…ReconcileMessage` enums through the channel, and the generated FFI surface forwards them to the platform reconcilers. Messages from a manager's sender reach the reconciler in the order they were sent: when the bounded channel is full, later messages queue behind the overflow instead of overtaking it, since a stale delta applied last would overwrite newer state. Platform managers should call `listen_for_updates` immediately after instantiating their Rust counterpart (e.g. `AppManager` in `ios/Cove/AppManager.swift`) so no reconciliation messages are missed. Long-lived managers (wallet, send flow, auth) also keep shared state in `Arc<RwLock<_>>` structures so the reconciler can request snapshots. When a manager exposes `state()`, treat it as an initial snapshot/bootstrap read. A manager that can send deltas before its platform listens, such as a process singleton, gives the snapshot and each delta a revision, so the platform skips the queued deltas its snapshot already includes instead of replaying them over it (Cloud Backup's `CloudBackupPublishedScreen`, described in [docs/cloud_backup.md](docs/cloud_backup.md)). Ongoing reconciliation should use typed delta messages for individual fields or events rather than re-sending the whole state after each mutation. If one action updates several fields, compute the changes under the lock, then send the delta messages after releasing the lock.

**Dashboard and sidebar.** The [portfolio manager](docs/portfolio.md) is off by default. When enabled, it reads existing BDK graphs under a revocable authenticated session. It shares a local worker and revisioned presentation across both surfaces. Its encrypted redb rows are disposable. SQLite remains the source of durable wallet state.

**Connectivity.** The connectivity manager publishes the latest `ConnectivityStatus` through a Tokio watch channel. Onboarding and Cloud Backup each subscribe once. A slow subscriber sees the current status when it wakes. Each manager owns its reconnect behavior.

**Onboarding.** `FlowState` owns the current step and its data. A restore attempt accepts events only for its own ID. Dismissing the import alert keeps the restore option available, while skipping restore or starting wallet creation suppresses it for the session. On the terms screen, the wallet source determines which wallet to select and whether to verify its words.

**Wallet display preferences.** The wallet actor is the only writer of a wallet's metadata, through `LiveWalletMetadata` (`rust/src/manager/wallet_manager/live_metadata.rs`), which also publishes the unit, fiat-or-bitcoin mode and sensitive visibility on a `tokio::sync::watch` channel. A flow that renders amounts for the wallet subscribes there instead of copying the metadata or waiting for the platform to forward changes. The send flow subscribes when it is created and keeps the unit and entry field in its own amount entry state, together with the entered text, so a change from any screen rewrites the text in the same critical section and the next keystroke is parsed in the unit the label shows; it reads sensitive visibility live when amounts render. Platforms draw the Send screen's unit label and entry field from the send flow manager (`amountEntryMode()` and `UpdateAmountEntryMode`), and user intents that change them still go to the wallet manager.

**Dispatching from Rust.** When Rust code needs to dispatch `AppAction`, use `DeferredDispatch<T>` (`rust/src/manager/deferred_dispatch.rs`) instead of calling dispatch directly. This queues actions and dispatches them when the struct drops, ensuring dispatch happens after any locks are released and avoiding potential deadlocks. The `ffi_dispatch` method on `FfiApp` is intentionally named to discourage direct Rust usage—iOS/Android see it as `dispatch` via UniFFI renaming.

**Routing & application shell.** `rust/src/app.rs` defines `App`, the singleton that coordinates routing, fees/prices, network selection, and terms acceptance. Its `FfiApp` wrapper implements the UniFFI object exposed to the UI. Route updates use `AppStateReconcileMessage` callbacks to keep Kotlin/Swift state in sync.

**Persistence.** Non-sensitive data is stored with [`redb`](https://crates.io/crates/redb) (`rust/src/database.rs`). Database file defaults to `$ROOT_DATA_DIR/cove.db` where `ROOT_DATA_DIR` is defined in `cove-common/src/consts.rs`.

redb stores typed table metadata for each table and validates the key and value `TypeName` on `open_table`. Treat changes to `TableDefinition`, `Value::type_name()`, persisted database type names, and module paths for persisted types as compatibility-sensitive. `std::any::type_name::<T>()` uses the type's defining module path, not a public re-export path, so moving a persisted type into or out of a nested module can change on-disk expectations even when serialized bytes stay identical. Preserve exact historical type names or add a compatibility/migration path, and test every install path that could have created the table, including short-lived beta/internal builds. See [docs/redb.md](docs/redb.md) for the redb compatibility checklist.

**Wallet construction.** The wallet actor creates the shared metadata, scan status and transaction snapshot. The manager and actor share those values, and the label manager uses the actor’s database. Every persistent manager clone holds the same registration, which carries the lifecycle token. The coordinator owns the discovery scanner and closes the registered actors when the last clone drops. Preview managers have no registration, use in-memory storage and carry no saved drafts.

**Destructive operations.** The process-wide wallet lifecycle coordinator owns persistent wallet construction, writes, actor registration, deletion, and full wipe. Deletion cannot get a prepared capability until current construction and persistence operations drain and all registered actors terminate. A failed or timed-out terminal request is cancelled, resumes the manager when possible, and returns a typed retry authorization; it never permits a force-delete path. Full wipe also requires a drained Cloud Backup reset permit. Inventory covers every network and main or decoy mode, and deletion uses those exact durable locations. Wallet deletion removes secrets first, address-switch and BDK artifacts second, wallet data third, then unsigned transactions and selections, and exact metadata rows last, so an interrupted deletion leaves the wallet listed and can be repeated after a restart. Every SQLite file a BDK store can leave behind is a `SqliteStoreFile`; the encryption backup goes before the live store because startup recovery restores a backup that has no store. Missing artifacts are idempotent, but a missing prepared metadata row is an invariant failure. See [docs/formal/WalletDeletion.md](docs/formal/WalletDeletion.md). The main database resets only after every local secret, artifact, restore marker, lock, and diagnostics log is removed. `delete_main_database_files` removes the copies a migration can leave beside it before the live file, because startup recovery promotes a copy when there is no live database. A successful full wipe returns a `FullWipeCompletion` with the committed post-wipe app and authentication state. Frontends apply it before releasing authentication and clear only the presentation state they own, so no frontend decides on its own what a wiped app looks like. Address-type switches need no journal: the replacement store is published with one atomic rename, every post-publication path moves live state forward, and wallet load heals metadata to match the store it finds.

**Writing another wallet's store.** A wallet's BDK store has no lock of its own, and an open wallet's actor keeps revealed indexes in memory, so code that changes a wallet it does not own, such as handing out a receive address for a send from another wallet, asks the coordinator's `begin_store_write` for the writer. An open wallet's write is a message to its actor. A closed wallet's write runs under a construction permit that keeps a manager from opening the store until the write finishes. Read-only lookups need only a persistence operation.

**Database tables:**

- `GlobalFlagTable` - Feature flags and terms acceptance status
- `GlobalConfigTable` - Network selection, node configuration, color scheme preferences, Tor mode (`tor_settings`)
- `GlobalCacheTable` - Cached data for performance optimization
- `WalletsTable` - Wallet metadata and configuration
- `UnsignedTransactionsTable` - Pending transactions awaiting signature
- `HistoricalPriceTable` - Historical price data for fiat conversions

**Keychain.** Secrets are stored in OS-native keychains via the `KeychainAccess` trait (`rust/crates/cove-device/src/keychain.rs`). This is a UniFFI callback interface that platform code implements - iOS provides the implementation using the iOS Keychain, and Android uses Android KeyStore. Rust code accesses it via `Keychain::global()`, which internally delegates to the platform implementation. The keychain supports encryption/decryption through the `Cryptor` from `cove-util`. `KeychainAccess::get` returns `None` only when the item is missing; any other failure, such as reading while an iOS device is locked, is a `KeychainError::Read`. Rust treats a read error as unknown state, so it never creates, repairs, replaces, or deletes secrets based on it, and bootstrap reports it as `AppInitError::KeychainUnavailable` instead of offering recovery. The iOS and Android startup screens show unlock guidance with a Try Again action that reruns bootstrap, and iOS also retries when protected data becomes available. A `KeychainUnavailable` failure leaves bootstrap not started, so the next `bootstrap()` call, such as one from a recreated Android activity, runs it again instead of returning `AlreadyCalled`. On iOS, saves update an existing item in place and add one only when it is absent, instead of `KeychainSwift.set`'s delete then add, so a failed write keeps the prior value and a concurrent read never sees the item missing.

**Network routing and Tor.** Every outbound connection takes the `NetworkRoute` that `TorService` publishes: build clients with `cove_http::new_client(&route)`, `NodeClient`, or the fee and price clients, never with raw reqwest, electrum, or Esplora constructors, which `rust/clippy.toml` bans. While Tor is on, route resolution never returns a direct route; when Tor can't carry traffic, it fails and the connection doesn't start. The route is part of `NodeConnectionIdentity`, so cached node clients rebuild when the mode changes. See [docs/tor.md](docs/tor.md) for the modes, the traffic Tor covers, and the leak tests.

**Node certificates.** A custom `ssl://` Electrum node can pin a certificate the bundled webpki roots can't verify, such as a self-signed one, through `Node::tls` (`TlsTrust::PinnedCertificate`, `rust/src/node/tls.rs`). Pinning checks the SHA-256 of the leaf certificate and the handshake signature, not the host name or expiry. `NodeSelector` owns the decision: `check_and_save_node` keeps the trust already saved for an unchanged url, and when the node's certificate is rejected it fails with `CertificateNotTrusted { fingerprint }` if nothing is trusted for the url yet, or `CertificateChanged` if a different certificate is, which is never offered for trust. The screens show the fingerprint and, once the user accepts it, call `trust_certificate_and_save_node`. A pinned node connects through `node::client::electrum::transport`, which builds its own TLS session on electrum-client's `RawClient`, negotiates the protocol version, reconnects once after a dropped socket, and opens its socket on the node's route, through the SOCKS proxy on Tor. Esplora nodes refuse pinned trust.

Electrum addresses contain only the host and port, without credentials, a resource path, a query or a fragment. Each fingerprint byte must have two hexadecimal digits. A normal save uses only the stored pin for that endpoint, not a pin supplied by the caller. A rejected certificate on reconnect is reported as a certificate error, not a network outage.

**Electrum connections.** Each open wallet has its own Electrum connection, and `node::client::electrum::transport::Transport` gives it to one request at a time, first come first served, for pinned and other nodes alike. A request keeps its turn through its retry and reconnect, so waiting requests use the new connection. Sharing a connection between requests lets electrum-client strand one of them with nothing left to wake it, so send every request through `Transport` rather than holding a client beside it. Direct sockets time out after 60 seconds without a byte and Tor ones after 90. When a reconnect doesn't bring the connection back, requests already in line fail unsent, and later ones try again. A Payjoin broadcast has its own connection, is sent at most once and never reconnects.

The global configuration tracks the latest node choice for each network across settings screens. A check can save only while it still owns that choice. An immediate preset selection also replaces any pending check. A superseded save returns `SelectionSuperseded` without changing the saved node.

**Wallet & hardware integrations.** BDK powers transaction management (`rust/src/wallet`, `rust/src/transaction`). TAPSIGNER/SATSCARD + NFC flows live in `rust/src/tap_card` and the dedicated crates under `rust/crates/`. The utilities crate (`cove-util`) concentrates helpers such as result extensions, formatting, and logging.

**Error conversions.** Prefer `From` implementations for error conversions whenever possible, and avoid standalone conversion functions when `From` would do. This keeps conversion call sites idiomatic and lets `?` perform the conversion directly.

---

## Animated BBQr exports

`cove-types::BbqrAnimation` owns display order for PSBTs, labels and public descriptors. The `bbqr` crate still owns compression, splitting and headers. The apps ask Rust for a frame and the position within one pass at the same tick. The counter shows display position, not the encoded part index or receiver progress. A new export starts at tick zero. Android closes the export object on replacement or dismissal, not the wallet manager.

One part stays static. Exports with 2–12 parts repeat in order so a clean scan can start anywhere without extra displays. For 13–100 parts, every other pass changes order. Even counts swap neighbors. Odd counts swap pairs within each parity lane and rotate a final triple left. Each part has two coprime repeat gaps. A reader that misses one fixed phase of a repeating pattern cannot miss that part forever. Both passes contain each original string once. No receiver changes are needed.

## UniFFI Bindings

- `rust/uniffi.toml` names the shared library (`coveffi`) and the Kotlin package (`org.bitcoinppl.cove_core`).
- `cargo run -p uniffi_cli` invokes the custom CLI wrapper that ships with this repo (`rust/crates/uniffi_cli`). The CLI understands both Swift and Kotlin targets and emits consistent module names (`cove_core_ffi`, `cove.kt`).
- **Binding generation flow:**
  - First, bindings are generated into `rust/bindings/` (intermediate, temporary location)
  - Swift: Copied from `rust/bindings/*.swift` → `ios/CoveCore/Sources/CoveCore/generated/`
  - Kotlin: Copied from `rust/bindings/kotlin/` → `android/app/src/main/java/org/bitcoinppl/cove_core/`
  - The build scripts (`scripts/build-ios.sh`, `scripts/build-android.sh`) handle this copying automatically

**Android-specific notes:**

- UniFFI automatically transforms Rust error types ending in `Error` to `Exception` when generating Kotlin bindings (e.g., `SendFlowError` becomes `SendFlowException`). This is standard Kotlin convention where exceptions extend `kotlin.Exception`.
- Rust enum variants use **tuple-style** (unnamed fields), which UniFFI translates to generic `v1`, `v2`, `v3` field names in Kotlin (e.g., `RouteUpdated(Vec<Route>)` becomes `data class RouteUpdated(val v1: List<Route>)`). In contrast, struct-style variants with named fields preserve those names (e.g., `WrongNetwork { address: String, validFor: Network, current: Network }` becomes `data class WrongNetwork(val address: String, val validFor: Network, val current: Network)`).
- **Kotlin enum variant name collisions:** Avoid naming an enum variant the same as a type that a method returns. In Kotlin, UniFFI generates enums as sealed classes where variants become nested data classes. If an enum has both a variant named `Foo` and a method `fn foo() -> Option<Foo>` (returning a different `Foo` type), Kotlin resolves `Foo` within the sealed class scope to the variant, not the external type, causing a compile error. Solution: use distinct variant names (e.g., `SignedPsbt` instead of `Psbt` when there's also a `Psbt` type).
- Data structures, UniFFI-derived Rust types, and exported API shapes may change when that directly serves the requested work. Do not avoid those changes just to keep the diff small; when exported Rust APIs change, regenerate the bindings and update all affected Swift and Kotlin call sites.
- When you change any exported API (new method, enum, record), rebuild bindings through the `just` recipes described below so the mobile projects pick up the new code.

---

## Mobile Frontends

> We aim for shared structure and terminology across platforms (same manager names, reconcile shapes, etc.) while still embracing each platform's native idioms for UI, navigation, typography, and interactions. Think "consistent architecture, platform-native experience."

**Platform-specific UI examples:**
- Settings rows: iOS favors inset grouped lists with `NavigationLink` chevrons, while Android uses full-width Material list items with ripple feedback and trailing metadata icons instead of chevrons.
- Toggles: SwiftUI `Toggle` mirrors the iOS switch with a circular thumb and elastic animation; Compose uses `Switch` with a rectangular track, Material colors, and larger touch ripples.
- Typography: iOS leans on SF Pro text styles (Title, Body, Footnote) and tighter letter spacing; Android uses Material 3 `TitleLarge`, `BodyMedium`, etc., aligning baseline grids to 4dp spacing.
- Background treatments: iOS often uses blurred/grouped surfaces floating above a tinted system background; Android prefers flat `colorSurface` backgrounds with tonal elevation for cards or sections so dynamic color and dark theme transitions stay consistent.

### iOS (SwiftUI)

- The Swift Package `ios/CoveCore` wraps the generated bindings. `scripts/build-ios.sh` creates an XCFramework (`cove_core_ffi.xcframework`) and deposits generated Swift sources into the package.
- `AppManager` (`ios/Cove/AppManager.swift`) is a singleton `@Observable` class that owns `FfiApp`, manages routing, and lazily instantiates other managers (wallet, send flow, etc.). Each manager wraps its `Rust…Manager` counterpart, registers itself as a reconciler, and updates SwiftUI-observable state on the main actor.
- UI modules inject managers with `@Environment` or direct initialisers and call `dispatch(...)` for Rust-side actions. Reconcilers run updates on the main actor to keep SwiftUI safe.

### Android (Jetpack Compose)

- Compose screens obtain managers via `remember { ImportWalletManager() }` or DI and interact with them the same way SwiftUI does. The generated bindings (`android/app/src/main/java/org/bitcoinppl/cove_core/cove.kt`) expose suspending functions and listener hooks.
- **Manager injection**: When iOS uses `@Environment` to inject managers, Android should pass managers directly as composable parameters. Derive state from managers and dispatch actions through them—avoid wrapping in state holder data classes. This keeps Android code structurally close to iOS while remaining idiomatic Compose.
- Each Kotlin manager implements the generated `FfiReconcile` interface and creates its own lifecycle-aware coroutine scope (`Dispatchers.Main` + `SupervisorJob`). In `init`, managers create their Rust counterpart, call `listenForUpdates(this)`, and implement `reconcile(...)` to update Compose state or emit side-effects.
- Shared navigation mirrors the Rust router: `RouterManager` listens for `RouteUpdated` events from the core and reconciles Compose navigation stacks.

**State management patterns:**

- **Use callbacks, not MutableState parameters**: While iOS uses `@Binding` extensively for two-way state binding, Android/Compose follows the "state down, events up" pattern with callbacks. Composables should accept value parameters (e.g., `value: String`) and callback parameters (e.g., `onValueChange: (String) -> Unit`), never `MutableState<T>` parameters.
- **Why callbacks?** This follows official Android guidelines, matches standard library components (`TextField`, `Switch`, etc.), maintains unidirectional data flow, and makes previews easier. The codebase uses callbacks in 99% of components.
- **Bidirectional sync**: When a child component needs to both read and write parent state, use `LaunchedEffect(parentValue) { childValue = parentValue }` to sync changes from parent to child, and callbacks to notify parent of child changes. While this creates boilerplate (~8 lines per field), it's the idiomatic Android pattern.
- **Example pattern**:
  ```kotlin
  @Composable
  fun MyComponent(
      value: String,              // state down
      onValueChange: (String) -> Unit,  // events up
  ) {
      var localValue by remember { mutableStateOf(value) }
      LaunchedEffect(value) { localValue = value }  // sync parent → child

      TextField(
          value = localValue,
          onValueChange = {
              localValue = it
              onValueChange(it)  // notify parent
          }
      )
  }
  ```

**Manager ownership and cleanup:** Managers obtained via `app.getWalletManager()` or `app.getSendFlowManager()` are owned by `AppManager`—components should not call `.close()` on them or clear them from route-level `DisposableEffect` cleanup. Compose navigation can keep an outgoing route alive while the incoming route has already reused the same cached manager, so route disposal is not the same thing as the flow ending. App-owned managers should be released by the app/session owner when the full route stack no longer contains the owning flow or wallet. Only close managers created locally (e.g., `CoinControlManager`, `ImportWalletManager`, `TapSignerManager`). For short-lived managers like `LabelManager`, use `.use { }` for single operations or `DisposableEffect` with `.close()` if stored in state. `Database()` returns an Arc clone of a global singleton and doesn't need closing.

**Generated manager handles:** Platform UI should call Kotlin/Swift manager wrapper methods instead of reaching into generated UniFFI objects such as `manager.rust.*`. Android managers should keep generated handles private, keep constructors that receive them internal, and route Rust access through wrapper methods backed by the shared `RustHandleGuard`, so close-after-dispose races become safe no-ops or controlled failures without scattering lifecycle checks through call sites.

**iOS ↔ Android parity patterns:** For detailed guidance on matching behavior across platforms (opacity, text colors, button centering, NFC scanning UI, etc.), see [docs/ios_android_parity.md](docs/ios_android_parity.md).

**Cloud Backup:** Before changing Cloud Backup ownership, the screen contract, the write lane, Turn Off or row deletes, read [docs/cloud_backup.md](docs/cloud_backup.md).

**Payjoin fees:** Before changing what a Payjoin payment offers toward the receiver's fee, the fee help setting, or how the fee paid is shown, read [docs/payjoin_fees.md](docs/payjoin_fees.md).

**iCloud Drive, passkey, and KeyTeleport notes:** Before changing iCloud Drive discovery, file coordination, passkey registration, passkey presence checks, Cloud Backup passkey confirmation, or KeyTeleport secret handling, read [docs/icloud_drive.md](docs/icloud_drive.md), [docs/passkeys.md](docs/passkeys.md), and [docs/keyteleport.md](docs/keyteleport.md).

### Manager Pattern (cross-platform)

1. UI calls `manager.dispatch(action)` or a helper method (e.g. `importWallet`).
2. The Swift/Kotlin manager forwards the call to `Rust…Manager` through the generated bindings.
3. Rust mutates state, enqueues reconciliation messages, and optionally writes to redb or the keychain.
4. The reconcilers on the UI thread receive the message and update observable state, triggering re-render.

This pattern keeps business logic and validation centralized in Rust while giving each platform idiomatic state containers.

---

## Extending the Core

- **New manager / feature flow:** Create a Rust manager module under `rust/src/manager/`, define its state, actions, and reconcile messages, and export it with `#[uniffi::export]`. Implement the matching Swift/Kotlin manager classes that conform to the generated `…Reconciler` protocol/interface.
- **Routing additions:** Extend `rust/src/router.rs` enums, expose necessary helpers on `FfiApp`, and update the `RouterManager` on both platforms to handle the new routes.
- **Database schema changes:** Update the relevant table builders under `rust/src/database/`. Because redb uses typed tables, add migration logic or regenerate tables as needed, and expose read/write helpers through UniFFI.
- **Async work:** Spawn onto the shared Tokio runtime via `cove_tokio::task::spawn`; clippy rejects Tokio's own spawn and runtime APIs (see **Async runtime**). If the work belongs to a long-lived component, consider using an `act-zero` actor so you can push reconciliation messages back to the UI on completion.

---

## Quick Pointers

- Rust exports live in `rust/src/**` and the supporting crates under `rust/crates/`.
- Swift bindings land in `ios/CoveCore/Sources/CoveCore/generated/`; Kotlin bindings live (after copy) under `android/app/src/main/java/org/bitcoinppl/cove_core/`.
- Database file defaults to `$ROOT_DATA_DIR/cove.db` (see `cove_common::consts::ROOT_DATA_DIR`).
- Hardware / NFC helpers: `rust/crates/cove-device`, `rust/src/tap_card/`, and platform shims in `ios/Cove/FFI/` plus Android's `org.bitcoinppl.cove_core` package.

---

## iOS 26 SwiftUI Bugs & Workarounds

### ToolbarItem(placement: .principal) — DO NOT USE

SwiftUI has a bug on iOS 26 where `ToolbarPlacementEnvironment.updateValue()` enters an infinite loop during `_UINavigationParallaxTransition` (back button / swipe back) when a `.principal` toolbar item exists at large accessibility font sizes (specifically `accessibilityExtraExtraLarge`). This causes 100% CPU freeze.

**Workaround:** For screens that need custom title content (icons, context menus, dynamic colors), use `.navigationTitleView { }` from `ios/Cove/Views/NavigationTitleView.swift`. This hosts SwiftUI content inside UIKit's `navigationItem.titleView`, bypassing SwiftUI's toolbar placement system entirely. For screens with plain static text titles, use `.navigationTitle("Title").navigationBarTitleDisplayMode(.inline)` instead.

### Scroll-driven toolbar styling — keep view identity stable

Toolbar modifiers driven by scroll state, such as `adaptiveToolbarStyle(showNavBar:)`, must change modifier values, not choose between `if`/`else` view branches. A branch swap gives the screen a new identity on every flip, rebuilding it and resetting its lazy stacks while the user scrolls. Pass the state into the modifiers instead, for example `.toolbarColorScheme(showNavBar ? nil : .dark, for: .navigationBar)`.

Offset scroll content under the navigation bar with padding on the content inside the `ScrollView`, not a negative `.contentMargins(..., for: .scrollContent)`. On iOS 18 the negative margin makes lazy layout loop at 100% CPU inside `LazyLayoutViewCache` when going back from Send at the largest accessibility sizes, until the watchdog kills the app (#927). `SendFlowBackNavigationTests` reproduced it on an iOS 18 simulator; it now runs on a phone only (#1108), so reproducing the hang on an iOS 18 simulator means removing its simulator skip locally.

Don't read UIKit geometry such as `UIWindow.safeAreaInsets` from an environment default or a view body. SwiftUI evaluates those during graph updates, and the #941 watchdog stack shows that read re-entering the graph through the status bar. Read geometry through SwiftUI instead: the app root's `capturesSafeAreaInsets()` captures the insets with `onGeometryChange` and injects `\.safeAreaInsets`, so a view hosted outside the app root needs the same modifier.
