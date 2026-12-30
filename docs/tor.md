# Tor

Cove can send its network traffic through Tor so the servers it talks to never see the user's IP address, and so it can reach `.onion` nodes. This note covers the modes, the routing invariant that keeps traffic from leaving Tor, what traffic is covered, and how the pieces fit together.

## Modes

The user picks one mode on the Tor screen. `TorSettings` (`rust/src/tor/settings.rs`) is the saved value and `TorMode` is its UniFFI shape.

## Where the Tor screen is

Most users never need Tor, so Settings doesn't list it until it has been on. The node screen is the way in:

- While Tor is off, the node screen ends with a **Hide your IP with Tor** link to the Tor screen.
- While Tor is on, the node screen shows a Tor row with the mode instead.
- Picking a clearnet node leaves Tor on. While Tor is on, the confirmation after switching or saving a node says it connected through Tor.
- A `.onion` URL with Tor off offers **Connect through Tor**, which turns on built-in Tor, and a **Use Orbot or another proxy instead** link to the Tor screen with Advanced open, so the proxy option shows. The form is kept while the Tor screen is open, and leaving for it doesn't save the form, so picking a proxy and coming back saves the node through that proxy. Leaving the node screen any other way doesn't save a `.onion` URL that would turn on Tor either, so only a tap on **Connect through Tor** turns it on.

From the first time Tor is on, in any mode, Settings lists Tor and keeps listing it after Tor is off again. `TorService` saves that as the `TorHasBeenOn` global flag and publishes it in `TorState::has_been_on`. `TorState::shows_in_settings` also lists Tor while it's on or while its saved setting can't be read, so the user can always reach the screen that fixes or turns it off. `RustTorManager` passes it to the apps as `TorManagerState::shows_in_settings`. A full wipe clears the flag.

While Tor is on, the bottom of the sidebar shows one line with its status: Connected via Tor, Connecting to Tor with the percentage, Using your Tor proxy, or Tor isn't connected. Tapping it opens the Tor screen, and it hides while Tor is off. In Settings, the Tor row carries a badge beside its title while built-in Tor runs: Connected, Connecting with the percentage, or Not connected. A proxy gets no badge, since its health shows only when a connection runs through it.

- **Off**: connections go directly to their servers.
- **Built-in**: Cove runs [Arti](https://gitlab.torproject.org/tpo/core/arti), the Rust Tor client, in process. Arti only starts in this mode, so Off and Proxy pay no startup or memory cost for it.
- **Proxy**: Cove sends traffic to a Tor SOCKS5 proxy the user runs, such as Orbot. The address defaults to `127.0.0.1:9050`. Cove doesn't detect Orbot or talk to it beyond SOCKS.

## The routing invariant

`TorService` (`rust/src/tor.rs`) is the process-wide owner. It loads the saved mode at bootstrap, runs the built-in client when that mode is on, and publishes the `NetworkRoute` (`rust/crates/cove-http/src/route.rs`) that every connection uses:

- `NetworkRoute::Direct`, while the saved mode is Off, or for a node on the local network
- `NetworkRoute::Tor(SocksProxy)`, the SOCKS5 proxy to use

Every client builder asks for the route when it builds a client, through `tor::current_route()` for fixed hosts or `Node::route()` / `TorService::route_for(HostKind)` for node hosts. While Tor is saved as on, route resolution never returns `Direct` for a host off the local network. When Tor can't carry traffic, resolution fails with `RouteError::TorUnavailable` and the connection never starts:

- the built-in client failed to start
- the saved Tor setting can't be read, which blocks every connection instead of falling back to Off
- a full wipe is in progress (`TorService::stop_for_wipe` blocks connections until `restart` reads the wiped database)

A `.onion` host on a direct route fails with `RouteError::OnionNeedsTor`, so the system resolver never sees an onion name. Turning Tor off is refused while any network's selected node is a `.onion` node.

The user doesn't have to turn Tor on before adding a `.onion` node. While Tor is off, `NodeSelector::custom_node_save` tells the node screen that saving a `.onion` URL turns on Tor (`CustomNodeSave::TurnOnTor`), so the screen shows **Connect through Tor** and says why. `NodeSelector::check_and_save_node` then turns on built-in Tor, waits up to 2 minutes for it to connect, checks the node, and saves it. If the node isn't saved, Tor goes back to Off, unless the user picked another mode meanwhile. The save runs as its own task, so closing the screen mid-check also turns Tor back off. With Tor already on, in either mode, a `.onion` node saves like any other node.

Host names are resolved by the proxy, never on the device: reqwest and Esplora use `socks5h://` URLs, and electrum-client sends the host name in the SOCKS request. TLS runs inside the SOCKS stream, so certificate checks still use the real host name. A custom Electrum node with a pinned certificate connects through Cove's own transport (`rust/src/node/client/electrum/transport.rs`), which opens the SOCKS stream the same way, sending the host name, and so does reading a node's certificate before the user trusts it.

### Enforcement

- `rust/clippy.toml` bans the raw constructors (`reqwest::Client::new`/`builder`, `electrum_client::Client::new`/`from_config`, `esplora_client::Builder::build_async`, and `TcpStream::connect` in std and tokio). The one builder per client type that applies the route carries an `#[allow]`, as does the pinned Electrum transport's `open_socket`, so a new client that skips the route fails `just clippy`.
- `rust/src/tor/tests.rs` drives the app's real node clients against the fake node, with a recording SOCKS5 proxy (`rust/src/test_support/socks_proxy.rs`) standing in for Tor. That proxy is the built-in bridge with a connector that dials loopback instead of Tor, so the node tests run both without auth, as proxy mode does, and with the credentials built-in mode uses. The tests check that node traffic reaches the proxy with names unresolved, that a down proxy fails connections instead of going direct, that unreadable settings block connections, and that onion nodes need Tor. `rust/src/fee_client.rs` has the same checks for fee requests. `rust/src/node/client/electrum/transport/tests.rs` checks that a pinned Electrum connection and a certificate read go through the proxy with the name unresolved.

### Switching modes

`RustTorManager` applies the user's changes on one thread, in the order they were dispatched. Each change saves the new mode and publishes its route under one lock, so two quick changes can't save in one order and apply in the other. A change that turns Tor on blocks new connections before it's saved, so none starts on the old direct route while built-in Tor starts. Choosing the mode that's already applied changes nothing, so the screens send every pick and leave that decision to Rust. Changing the mode stops the old built-in client before publishing the new route, so no stream outlives its mode.

Clients built on the old route stop using it:

- Cached node clients notice the change because the route is part of `NodeConnectionIdentity` (`rust/src/node.rs`): the wallet actor and the transaction watcher drop a client whose identity no longer matches and build one on the new route.
- A `NodeClient` checks before every request that its route is still current, and fails with `RouteError::Changed` when it isn't, including when no route is available, so a client someone still holds can't send more requests on the old route.
- A read that is still running when the route changes, such as a scan, a sync, or a transaction lookup that sends a second request, is dropped and fails with `RouteError::Changed`, so it sends none of its remaining requests on the old route. A broadcast isn't dropped midway, since it may already have reached the node.
- Work stopped this way runs again once a route is available, on a node client built for the new route: the node check before a wallet scan checks again, a wallet scan runs again, a receive address's payment sync is made up by a scan, and wallet discovery checks the same address again.
- The fee and price clients cache one reqwest client per route through `cove_http::RoutedClient`.

### Known limits

- Electrum work runs on a blocking thread that dropping it can't stop. A running Electrum scan stops before its next request, but an Electrum request already in flight, or a running Electrum sync, which covers a handful of addresses, finishes on the connection it already has to the same server, and so does a request that was already waiting its turn on that connection. If that connection drops meanwhile, electrum-client, or the pinned-certificate transport for a node with a pinned certificate, reconnects once on its original route. The results are discarded.
- The wallet's connection check limits the node check to 60 seconds over Tor, but an Electrum connection that stalls while it's being opened waits for Electrum's own 90-second SOCKS timeout.
- With Tor off, an Esplora server that redirects to a `.onion` address makes the HTTP client look that name up with the system resolver, as it would any redirect target.

## What goes through Tor

While Tor is on, these go through it:

- Electrum and Esplora node connections, including node checks in Settings
- fee estimates
- current and historical fiat prices
- Payjoin (OHTTP relay requests and the fallback broadcast)
- diagnostics report uploads
- the Tor check on the Tor screen, which asks `check.torproject.org` whether traffic leaves through a Tor exit

These stay on the regular connection, and the Tor screen says so:

- **iCloud backups** (iOS) and **Google Drive backups** (Android). The OS runs iCloud, and Drive's sign-in runs in Google Play services, so Cove can't route either through Tor.
- **Passkeys**, which the OS handles.
- **Links opened in the browser**, such as block explorer links.

Nodes on the local network connect directly while Tor is on, since a Tor exit can't reach a private address and Arti refuses to connect to one. An Esplora client for one of those nodes follows a redirect only to another local host while Tor is on. It decides that when the redirect arrives, so a client built before Tor was turned on does not then fetch a public host on the direct connection. `HostKind::of` (`rust/crates/cove-http/src/route.rs`) treats a host as local when it's a private, loopback, or link-local IP address (IPv4 or IPv6), `localhost`, or a `.local` name, which multicast DNS resolves on the local network. Any other name still goes through Tor, even one that resolves to a private address, since looking it up outside Tor would hand it to the DNS server; use the node's IP address or `.local` name instead. Carrier-grade NAT addresses (`100.64.0.0/10`, which Tailscale also uses) aren't treated as local. `NodeSelector::connects_through_tor` answers whether a node goes through Tor, so the node screen's Tor footer says when the selected node connects directly and its save confirmations say "through Tor" only for a node that does.

## Built-in Tor

The `cove-tor` crate (`rust/crates/cove-tor`) wraps Arti. `BuiltInTor::start` creates an unbootstrapped `TorClient` with on-demand bootstrap, then starts a SOCKS5 server on `127.0.0.1` at a random port that requires a random username and password, so other apps on the device can't use it. Arti's `tor-socksproto` crate parses the SOCKS handshake, and the bridge checks the credentials once the request arrives. A client that doesn't finish the handshake within 10 seconds is disconnected. Cove's clients reach the built-in client through that server, so built-in and proxy modes share one client code path. iOS can take back a suspended app's listening sockets, which leaves every connection to that port refused while Arti still reports ready. When the app returns to the foreground it calls `reopen_if_closed` before refreshing fees and prices: a loopback probe checks the port, and if nothing accepts, built-in Tor restarts on a new port, as turning it off and on does.

- Each target host gets its own `IsolationToken`, so streams to different servers never share a circuit.
- Node connection checks, in Settings and before a wallet scan, wait up to 60 seconds over Tor instead of the direct route's limit, since the first request can include joining the network.
- Built-in Tor's proxy takes connections before Tor has joined the network, and node clients give up on them sooner. A wallet whose node fails while built-in Tor is connecting doesn't show Node Connection Failed then: `WalletActor::report_node_connection_failed` waits up to 2 minutes for Tor, scans again once it's up, and shows the failure only if that scan fails too, or if Tor fails or doesn't connect in time.
- Bootstrap runs in the background and retries after 5, 15, 30, then 60 seconds. `TorStatus` reports `Starting { percent }`, `Ready`, or `Failed { message }`; connections made before bootstrap finishes wait for it.
- Arti keeps its state and directory cache in `ROOT_DATA_DIR/tor/{state,cache}` (about 10 MB of cache), and a full wipe removes that directory.

## Settings screen

`TorService` publishes its settings, route, and status together as a `TorState` on one `watch` channel. `RustTorManager` (`rust/src/manager/tor_manager.rs`) is a process singleton that forwards each mode or status change from that channel, so a change the service makes on its own, such as turning Tor off after a full wipe, reaches the screen too. `state()` is the initial snapshot. User intents go through `dispatch(.selectMode(mode))` and `dispatch(.restart)`, and saving runs off the caller's thread. Reconcile messages carry full values (`Mode`, `Status`, and `ModeRejected` for a refused change), so a reconciler that applies them in order converges on the current state without a revision counter.

The mode picker lists Off and Built-in Tor, with Tor proxy under a collapsed Advanced row, since most people never run their own Tor. Advanced stays open while the proxy is picked or saved, so its checkmark never hides, and the node screen's proxy link opens the screen with it open.

The mode picker can run ahead of the saved mode: picking Tor proxy only opens the address form, and a pick Rust is still applying hasn't been saved yet. The status describes the saved mode, so the screen shows it only while the pick matches. With an unsaved proxy, including a saved proxy whose address the user has edited, it hides Status and Check Connection and says what stays in use until Use Proxy. While a pick is being applied, Status reads Switching, and a mode saved for an earlier pick leaves an open proxy form alone. A new pick, or a route that stops carrying traffic, such as during the restart after iOS closes the local proxy, clears the last Check Connection result.

The saved mode is the `tor_settings` key in `GlobalConfigTable`, stored as JSON with explicit names, such as `{"mode":"proxy","address":"127.0.0.1:9050"}`. The table is a string table, so its redb metadata doesn't change.
