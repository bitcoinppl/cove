# Speed Up

Open an unconfirmed payment and tap **Speed Up**, or press and hold its wallet row. Receipts do not show the orange delay warning.

For a send, Cove first tries to replace the transaction at a higher fee (RBF). If you send the full balance to someone else, the extra fee reduces the amount they receive. If you send it to your own address, Cove replaces the transfer. The funds stay in your wallet, minus the fee. Check the amount before signing.

For a receipt, Cove spends a wallet output back to a new change address (CPFP). It can also spend change from a send with several recipients, inputs from another wallet, or no replacement signal. You pay only the new fee. The sender can still replace a receipt. The original payment stays in history. A separate **Speed Up** row shows the fee and the start of the original transaction ID.

Cove checks up to 25 distinct pending transactions that the payment depends on. A shared transaction counts once. The combined size and rate include only the transactions that still need help at your selected rate. For example, if an earlier transaction already pays enough to confirm on its own, its fee does not reduce what you need to pay. If it depends on a low-fee transaction, Cove considers them together.

Node limits vary. A node that counts the new transaction in its limit of 25 can reject a child with 25 pending ancestors. If the node refuses the transaction, Cove shows the broadcast error. Wait for a confirmation and try again.

Cove stops if it cannot verify the fees or if the chain is longer. The displayed size is an upper bound until signing. If the selected output cannot cover the fee and a non-dust return, Cove can include confirmed coins. Check the confirmed amount on the confirmation screen. Tap the fee summary to inspect the inputs and outputs before you sign. Unlock a locked coin or finish a draft before using its funds.

To speed up again, open the original payment. Cove replaces the pending child or later spend instead of adding another child. The replacement must also pay enough to replace the previous transaction.

If a transaction that your payment depends on confirms while you set a custom fee, Cove shows new choices even if the fee stays the same. Cove also checks for changes when you tap **Continue**. Review the fee and continue again. If a parent transaction confirms after you approve the fee, Cove stops the broadcast and tells you which condition changed. Open Speed Up again for the payment that is still pending. A higher fee does not guarantee a confirmation time.
