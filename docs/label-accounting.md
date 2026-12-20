# Transaction accounting in label backups

Cove includes transaction details in normal label exports and wallet backups, even when a transaction has no text label. Editing or deleting the text does not delete these details.

```json
{"type":"tx","ref":"f91d0a8a78462bc59398f2c5d7a84fcff491c26ba54c4833478b202796c8aafd","label":"Coffee","value":-100200,"fee":300,"fee_share":200,"protocol":"payjoin"}
```

Amounts are in satoshis. The wallet spent 100,200 sats in this example. The payment was 100,000 sats. This wallet paid 200 sats of the 300 sat network fee.

- `value` is the signed change in the wallet balance.
- `fee` is the total network fee.
- `fee_share` is the part this wallet paid. Zero means it paid nothing. A missing field means the share is unknown.
- `protocol` identifies how the transaction was made. A Payjoin fallback is an ordinary payment, not a Payjoin.

An explicit import can correct a previously imported share. It cannot replace a locally verified payment or the network fee of a transaction funded entirely by this wallet. For payments with other inputs, the network fee can include another person's share. If the share is unknown, Cove does not show the full fee as yours. This also applies when you restore from recovery words without labels.

For a shared payment, the balance change and fee share do not tell you the requested amount. The receiver can return extra change. Cove shows the total spent and any known fee share, but shows the recipient amount only if the wallet kept the original request.

The last two fields are optional extensions, not part of BIP 329. Each can appear without the other. Other wallets may discard these fields or reject the record. Share label files only with trusted recipients. They can reveal the payment method and the change in your wallet balance.
