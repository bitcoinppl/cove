# Coin Control and Send Max

These checks cover a send from the amount screen to the transaction shown
for approval. They check which coins it spends and that its amounts add up.
Signing and broadcast are not covered.

There are three kinds of check. Kani proves the Max arithmetic that Cove
ships. Wallet tests run the shipped send flow, wallet actor and BDK on
synthetic coins. The [CoinMax.tla](CoinMax.tla) model checks the order of
events. The model is separate from the app and does not prove that the Rust
code follows it.

## Rules

| Rule | Invariant | Where the app applies it |
|---|---|---|
| An approved transaction spends no coin that was locked when it was shown | `ApprovedUnlocked` | [`get_confirm_details`](../../rust/src/manager/wallet_manager/actor/transactions.rs) reads the locks again after the coins are chosen |
| Max spends every coin the wallet may use and leaves no change | `MaxIsEverything` | [`Spend::Max`](../../rust/src/manager/send_flow_manager/finalize.rs) builds a drain, never a plain amount |
| The amount approved is the amount the send screen showed | `ShownAmount` | Next compares the drain with the Max on screen. If they differ, it updates the screen and builds again |
| Coin control spends exactly the picked coins | `OnlyPicked` | `build_manual_tx` allows only the picked coins |
| Coin control shows the fee of the picked coins | `ShownFee` | [`set_coin_control_mode`](../../rust/src/manager/send_flow_manager/coin_control.rs) clears an earlier whole-wallet Max |
| Inputs equal the amount, fee and change | `Accounted` | [`max.rs`](../../rust/crates/cove-spend/src/max.rs) and the wallet builder |

A coin can be worth less than the fee for spending it. Max still spends it,
because the user asked to empty the wallet. A plain amount skips it, so
sending Max as a plain amount used to leave coins and change behind.

## Kani checks of the shipped arithmetic

Install Kani 0.68.0 as shown in the
[workflow](../../.github/workflows/coin-max.yml), then run from `rust/`

```sh
cargo kani -p cove-spend --harness max:: --output-format terse
cargo test --locked -p cove-spend
```

Expect 4 successful harnesses. Every `cover properties` line must have equal
counts, 17 in total. Every amount and fee is an arbitrary `u64`.

| Harness | What it proves |
|---|---|
| `max_spends_the_whole_selection` | Max plus the full fee equals the selected coins. One retry is always enough. Coins that cannot pay the fee give no Max |
| `retries_always_lower_the_estimate` | A retry is lower by exactly the shortfall, so the search ends |
| `request_never_exceeds_the_selection` | A request plus the fee never exceeds the selected coins |
| `coin_entry_keeps_worthwhile_change` | A coin control amount leaves at least 600 sats of change or becomes Max. Coins worth 600 sats or less become Max only when all of it is asked for |

The first harness assumes how BDK reports a shortfall. Its `needed` value is
the estimate plus every fee, and `available` is the value of the selected
coins. The wallet tests run the real BDK builder.

Each temporary change below made the named harness fail on an assertion.

| Temporary change | Failing harness |
|---|---|
| Stop a shortfall at zero instead of refusing | `retries_always_lower_the_estimate` |
| Retry when nothing was short | `retries_always_lower_the_estimate` |
| Lower the estimate by one sat too many | `max_spends_the_whole_selection` |
| Treat a fee above the coins' value as a Max of zero | `request_never_exceeds_the_selection` |
| Do not cap a request at the maximum | `request_never_exceeds_the_selection` |
| Allow 599 sats of change | `coin_entry_keeps_worthwhile_change` |

## Wallet tests

The [tests](../../rust/src/manager/send_flow_manager/coin_max_tests.rs) use a
hardware wallet with synthetic coins and no network.

| Test | What it checks |
|---|---|
| `max_spends_coins_worth_less_than_their_own_input_fee` | Max spends all 14 coins at 100 sat/vB, 12 of them worth less than their fee, with no change |
| `next_after_a_lock_change_sends_the_max_of_the_unlocked_coins` | A coin locked or unlocked after Max changes the amount on screen and in the transaction |
| `next_with_every_coin_of_max_locked_shows_no_transaction` | Next shows an error when no coin is left |
| `a_coin_locked_while_a_send_is_built_never_reaches_approval` | A lock written during construction stops an amount, a Max and a coin control send, and releases the change address |
| `picking_coins_after_max_prices_only_those_coins` | Coin control after Max shows the fee of the picked coins, even if a Max refresh finishes later |
| `coin_control_accounts_for_every_sat_of_each_selection` | All 15 selections of 4 coins at 4 fee rates, with amounts at the edges of dust, change and Max. Max of every coin matches the whole-wallet Max, which rounding can make 1 sat lower |
| `max_stops_exactly_at_the_recipient_dust_limit` | Max at the dust limit is allowed and one sat less is refused |
| `a_request_for_more_bitcoin_than_exists_leaves_the_wallet_working` | A payment link can no longer stop the wallet with an impossible amount |

```sh
cargo nextest run --locked -p cove --lib -- coin_max_tests
```

A payment link that asks for more than 21 million BTC keeps its address and
drops the amount, so the user enters one.

## Reproduce the model checks

Use WarpSpec 0.5.0 from revision
`aae97c11862f563dbc66e7d2477f34aa0a60fef9`. The script needs `jq` and
GNU `timeout`. It runs on the CPU with a new cache and a 90 second limit for
each check.

```sh
cargo install --locked --git https://github.com/praveenperera/warpspec \
    --rev aae97c11862f563dbc66e7d2477f34aa0a60fef9 --root ~/warpspec warpspec
WARPSPEC=~/warpspec/bin/warpspec docs/formal/check-coin-max.sh
```

`CoinMax` must exit 0. Each `Before` configuration removes one rule, which
is how the app behaved before, and must exit 12 on the invariant below. The
script then checks the same configuration without that invariant and expects
exit 0, so the removed rule breaks nothing else. Each `Witness`
configuration keeps every rule and claims that some valid payment never
happens. It must exit 12, which shows that the payment can happen.

| Configuration | Generated | Distinct | Depth | Result |
|---|---:|---:|---:|---|
| CoinMax | 81841 | 16040 | 17 | Pass |
| CoinMaxPlainBefore | 2561 | 374 | 4 | `MaxIsEverything` failed. Max is sent as a plain amount |
| CoinMaxShownBefore | 5155 | 895 | 5 | `ShownAmount` failed. The amount on screen is not compared |
| CoinMaxLockBefore | 4906 | 773 | 5 | `ApprovedUnlocked` failed. Locks are not read again |
| CoinMaxPickBefore | 6793 | 1136 | 5 | `ShownFee` failed. Coin control keeps the Max fee |
| CoinMaxSmallWitness | 2563 | 376 | 4 | Max spends a coin worth less than its fee |
| CoinMaxChangeWitness | 2583 | 380 | 4 | Coin control pays an amount and keeps change |
| CoinMaxRefreshWitness | 14287 | 3159 | 7 | Max is approved after its amount changed |
| CoinMaxRefusalWitness | 13039 | 2980 | 7 | A send is approved after a lock refused one |

Counts are from one run. The search stops at a violation, so parallel
scheduling can change the counts of the failing rows.

## Limits

* The model has three coins with fixed values and a fixed fee for each. It
  checks safety, not that a send finishes. New coins, fee rate changes and
  edits made while a transaction is being built are not in the model.
* A coin can be locked after its transaction is shown. Signing and broadcast
  read the locks again, but a hardware wallet can already have the exported
  transaction.
* Next can reopen a saved hardware draft when nothing on the send screen
  changed. A coin received or unlocked since then is not added to its Max.
* Coin control does not refuse a mining reward that is too young to spend.
  The network would reject that payment.
* BDK multiplies the fee rate by the transaction weight without an overflow
  check. The send screen limits the fee rate far below that point.
* Payjoin and fee bumps have their own checks in the [README](README.md).
