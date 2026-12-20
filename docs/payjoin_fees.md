# Payjoin Fees

A Payjoin receiver adds one of its own coins to the payment, which makes the
transaction larger. Keeping the payment's fee rate then costs more. BIP 78 lets
the sender let the receiver take that extra fee from the sender's change, up to
a maximum the sender names (`maxadditionalfeecontribution`). Cove decides that
maximum in Rust before the user confirms, so the confirm screen can show the
most the payment can cost and no second approval is needed.

## The Setting

`PayjoinFeeHelp` is a global setting (`GlobalConfigKey::PayjoinFeeHelp`,
stored as `up_to_one_input` or `dont_help`) chosen in Settings > Payjoin:

- `UpToOneInput`, the default: offer up to the fee of one more input of the
  sending wallet's type at the payment's fee rate, the amount BIP 78 and most
  wallets offer
- `DontHelp`: offer nothing; the payment pays exactly the fee shown, and a
  receiver that will not pay for its own coin declines, so the original is sent

A missing choice uses the default. If the wallet cannot read or parse the
saved choice, it offers nothing.

Frontends read it with `Database().globalConfig().payjoinFeeHelp()`, change it
with `AppAction::ChangePayjoinFeeHelp`, and follow
`AppStateReconcileMessage::PayjoinFeeHelpChanged`.

A manual backup carries the choice as `payjoin_fee_help` in its settings once
the user has picked one, and restoring it sets that choice. A backup without
one, made before the user picked or before the setting existed, or one naming
a choice this version doesn't know, leaves the current choice alone.

## The Offer

The fee limit and the 5% and 20% warnings use the maximum fee, including
the approved contribution. The network fee shown separately stays the fee of
the original transaction. A change to the request, amount, or fee invalidates
the pending Payjoin warning. The sender must select Next again. A change to
the maximum during a rebuild also clears the previous acknowledgement.
A warning, a fee limit, or a changed request releases the unused change
address for that build. The transaction shown for confirmation keeps its
change address reserved.

`PayjoinFeeContribution` exists only for a payment that offers something: fee
help is on, the recipient is outside the sending wallet, the payment has
exactly one change output, and that change can give
more than nothing while staying spendable. The send flow builds it when it
finalizes a hot-wallet Payjoin payment and carries it in `PayjoinIntent`, so
the figures the confirm screen shows are the ones the payment sends.
The wallet rejects an offer if the unsigned transaction or its fee changed
after confirmation. Without an offer, the original total is the limit.

Turning Payjoin off skips a new negotiation. If the wallet already saved a
broadcast for this confirmation, a retry keeps the same session and reports
the result of that broadcast. A different payment stays blocked during recovery.

The maximum is `min(fee_rate × input_weight, change − dust_limit)`:

| Wallet type    | Input weight     | At 10 sat/vB |
| -------------- | ---------------- | ------------ |
| Native SegWit  | 272 wu (68 vB)   | 680 sats     |
| Wrapped SegWit | 364 wu (91 vB)   | 910 sats     |
| Legacy         | 592 wu (148 vB)  | 1,480 sats   |

The fee rate is the one the user picked, and fractional results round up. The
dust cap exists because the receiver lowers the change by what it takes
without checking dust.

The sender is built with `build_with_additional_fee(max, Some(change_index),
fee_rate, false)`. With no offer it uses `build_with_additional_fee(0, None,
fee_rate, true)`: rust-payjoin drops a zero contribution, so the request names
no maximum and no change output, with or without change. rust-payjoin rejects
a proposal that takes more than the maximum, and a rejected or failed proposal
broadcasts the original transaction.

## What the Confirm Screen Shows

When the payment is a Payjoin, the confirm screen has a per-payment Payjoin
switch, on by default, placed above the network fee and total rows it
changes. Turning it off sends the payment as a normal transaction. While it is
on and the payment has an offer, the network fee row adds "+ up to N with Payjoin" (`PayjoinFeeContribution::max`), and the total
reads "up to" `max_spending_amount`.

## The Fee Actually Paid

When a Payjoin payment completes, `PayjoinStatus::Completed` carries
`PayjoinFeePaid`: `total` is what the wallet spent beyond the payment itself,
and `fee_help` is the part the receiver took for its coin. The success alert
shows both. If extra change covers more than the original fee, the wallet
records zero fee and zero contribution. Missing original inputs still require
recovery.

## Payment Amount and Wallet Debit

Transaction details show the amount requested in the original payment. The
wallet balance reflects the actual debit. For example, if the original pays
40,000 sats and the receiver returns 1,000 sats against a cost of 417 sats,
the wallet spends 39,417 sats. The payment still shows 40,000 sats sent and
a sender fee of zero.

The proposal alone cannot identify the requested amount or separate the
sender's fee from the receiver's share. After verifying the original and the
committed proposal, the wallet saves the requested amount and sender fee
together in local wallet data under `payjoin_fees`, keyed by proposal txid.
It clears the session only after the write succeeds. If calculation or storage
fails, the wallet keeps the session for retry. Recovery and the next send
retry the write without broadcasting again when the wallet already has the
transaction.

If the saved original transaction is unreadable after the wallet commits to
a proposal, the wallet recovers the original from the session log to verify
the amounts and recognize an original confirmed by the receiver. The sender
can broadcast only the committed proposal. If neither copy
is readable, the wallet keeps the session and blocks new payments.

If the wallet cannot read the stored amounts, transaction details report an
error. The full network fee can include a share paid by the receiver.

Fallbacks and ordinary payments use BDK's transaction amounts and fees.
The [label backup](label-accounting.md) includes the wallet's fee share and
actual balance change, even when the transaction has no text label. The
verified original request stays local. After a restore, a missing share on
a shared payment means the wallet fee is unknown, not the full network fee.
