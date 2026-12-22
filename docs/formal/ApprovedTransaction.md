# Approved transaction checks

A payment starts as a draft that the confirm screen shows. A hot wallet signs
that draft itself. A hardware signer returns a signed PSBT or a raw
transaction. These checks make sure that the transaction sent to the node is
the payment on that screen, with nothing added but signatures.

[Kani](https://model-checking.github.io/kani/) checks the two comparison
rules in [cove-approval](../../rust/crates/cove-approval/src/lib.rs). Cove
ships and calls these same functions, on the same `bitcoin` types. Rust tests
check that each send path calls them and what the user gets when one fails.

## The contract

Before anything is signed or accepted from a signer, the draft must match
what the confirm screen showed.

* One output pays the address shown exactly the amount shown.
* Every other output pays a script of this wallet.
* Every input spends a coin of this wallet. The inputs less the outputs equal
  the fee shown, with input values from the wallet's own record. A previous
  output in the draft must match that record, and a full previous transaction
  must have the ID that the input spends.
* The amount and the fee add up to the total shown.

A transaction returned by a signer must then match the draft.

* The version, lock time and outputs are equal. The inputs spend the same
  coins in the same order with the same sequence numbers. Equal values here
  also mean an equal unsigned transaction ID.
* Only script signatures and witnesses may differ. A signed PSBT may also
  drop or add metadata, as signers do.
* Every input is signed. Each signature is valid for the coin it spends and
  covers all inputs and outputs, with signature type `ALL`, or `DEFAULT` for
  Taproot. Other types would let someone change the payment after signing.

The [approval types](../../rust/src/wallet/approved_payment.rs) enforce the
order. Only a matching draft gives an `ApprovedPayment`, and only a matching
signed transaction gives a `SignedPayment`. The ordinary broadcast accepts
nothing else. A raw transaction and a finalized PSBT are both checked again
when the user sends, because the app holds them in between.

## Which payments are covered

| Payment | What is checked |
|---|---|
| Hot wallet send, Max send or consolidation | The draft against the screen, then the full signer check on the transaction Cove signed |
| Signed PSBT from a file, QR code, NFC or TAPSIGNER | The same draft check, then the full signer check when it is finalized and again when it is sent |
| Raw signed transaction | The same draft check, then the full signer check when it is sent |
| Fee bump | The replacement is a new draft with its own confirm screen, so every rule applies to it. Choosing its inputs and its fee is checked elsewhere |
| Payjoin original | An ordinary hot wallet send. It is what Cove falls back to |
| Payjoin proposal | Not this contract. See below |

A Payjoin receiver returns a different transaction on purpose. It adds the
receiver's coins and may take the extra fee that the user offered. The
payjoin crate compares it with the signed original. Cove turns off output
substitution and caps the extra fee. This change adds one rule: signing a
proposal must not change it. A proposal cannot become a `SignedPayment`.

## Run the checks

Install Kani 0.68.0 as shown in the
[workflow](../../.github/workflows/approved-transaction.yml), then run from
`rust/`

```sh
cargo kani -p cove-approval --output-format terse \
    -Z unstable-options --cbmc-args --unwindset memcmp.0:34
cargo test --locked -p cove --lib approved_payment
cargo test --locked -p cove --lib hardware_signing_tests
```

The last option lets Kani compare all 32 bytes of a transaction ID. Kani
does not fail on an unreachable cover property, so every `cover properties`
line must have equal counts. The workflow checks those lines.

| Harness | Rule | Inputs |
|---|---|---|
| `signing_only_is_exact` | A signed transaction is accepted exactly when every field listed above is equal | Two unrelated transactions, each with up to 2 inputs and 2 outputs. Every version, lock time, coin, sequence number and amount. Scripts of up to 2 bytes. Any script signature of up to 2 bytes, and no witness or one of a single byte |
| `review_is_exact` | A draft is accepted exactly when it makes the payment shown, with totals computed separately in 128 bits | Up to 2 inputs and 3 outputs with every 64-bit value. Every shown amount, fee and total. One-byte scripts, half of them owned by the wallet |

## Negative checks

[check-approved-transaction.sh](check-approved-transaction.sh) copies the
crate, breaks one rule at a time and runs the proof for that rule. The proof
must fail, and its named assertion must be the only failure. A timeout or a
compile error does not count. The workflow runs all of them, three at a time.
Pass a name from `--list` to run one.

| Broken rule | Failing harness |
|---|---|
| Ignore the version, lock time, coins, sequence numbers or input count | `signing_only_is_exact` |
| Compare only the number of outputs | `signing_only_is_exact` |
| Ignore the amount, recipient, other outputs, fee or total | `review_is_exact` |

Each check was also turned off on its own in a copy of Cove. Every listed
Rust test failed, and all of them pass with the checks on.

| Check turned off | Failing test |
|---|---|
| The draft against the screen | `a_confirmation_that_does_not_match_its_transaction_is_never_signed` |
| Input coins belong to this wallet | `a_confirmation_that_does_not_match_its_transaction_is_never_signed` |
| Previous outputs in the draft against the wallet's record | `a_confirmation_that_does_not_match_its_transaction_is_never_signed` |
| A signed PSBT against the draft | `signed_psbts_that_match_no_saved_draft_are_rejected`, `signed_psbts_that_cannot_finalize_say_why` |
| A raw transaction against the draft | `a_signer_cannot_change_the_reviewed_payment` |
| Every signature check | `signed_psbts_that_cannot_finalize_say_why`, `a_raw_transaction_needs_valid_signatures_over_the_whole_payment`, `a_hot_wallet_never_sends_a_signature_its_draft_already_had` |
| The signer check on a hot wallet payment | `a_hot_wallet_never_sends_a_signature_its_draft_already_had` |
| Missing signatures | `a_raw_transaction_needs_valid_signatures_over_the_whole_payment` |
| Signatures cover the whole payment | `a_raw_transaction_needs_valid_signatures_over_the_whole_payment` |

## Limits

* The proofs have the sizes in the table. Longer lists go through the same
  loops, but Kani does not check them. The Rust tests use real scripts.
* The proof takes ownership as given. In Cove, BDK decides which scripts
  belong to the wallet.
* Kani does not check signatures. The miniscript interpreter and libsecp256k1
  verify them, and Rust tests cover missing, invalid and partial ones.
* The confirm screen builds its values and the draft together in Rust. The
  checks do not cover how Swift or Kotlin draw those values, or what a
  hardware signer shows on its own screen.
* The check that signing leaves a Payjoin proposal unchanged has no test that
  makes it fail, since Cove's own signer never changes a transaction.
* A draft that lists one coin twice, or no coins, is not refused here. BDK
  never builds one and a node rejects it.
* Two outputs may pay the address shown only when the wallet owns it.
* No model of event order is included. Each check and the step it guards run
  in one message to the wallet actor, so no other event can come between
  them. [Payjoin.tla](Payjoin.tla) covers Payjoin broadcasts and recovery.
* A saved draft must still pass when it is resumed. An address that the
  wallet has since found to be its own does not change the result.
