# redb Compatibility

This project stores non-sensitive app state in redb typed tables. redb table metadata is part of the durable schema, not an implementation detail.

## Why This Matters

redb records the key and value `TypeName` for every table when the table is created. Later `open_table` calls compare the stored metadata with the current `TableDefinition` key and value types. If either name changes, `open_table` returns `TableTypeMismatch`; startup code may panic if table creation uses `expect`.

The common trap is `std::any::type_name::<T>()`: it returns the module path where `T` is defined. A public re-export does not hide that path. Moving a persisted type from `database::foo` to `database::foo::state` can change the redb type name even if the Rust API still imports it as `database::foo::Type`.

## Compatibility Checklist

Before changing any redb table or persisted database type:

- Inspect the previous committed `TableDefinition` and any wrapper `Value::type_name()` implementation
- Write down the old and new key/value type names, including module path changes
- Check whether any released, beta, TestFlight, internal, or PR build could have opened or created the table
- Preserve the exact historical type name when possible with a custom `Value` wrapper
- If multiple builds could have written different metadata, add a compatibility path for every known metadata shape
- Add a regression test that opens a database/table written with each historical metadata shape

Local app startup is not enough evidence unless the same app container went through the relevant historical build chain without wiping data.

## Safe Patterns

Stable wrapper types are preferable for durable redb tables. If a persisted value type might move modules, implement a table-specific `Value` wrapper with an explicit, pinned `TypeName` instead of relying on `std::any::type_name::<T>()`.

When preserving compatibility after a refactor, keep the serialized bytes unchanged and only pin or bridge the redb metadata. If the serialized data shape changes too, handle that separately with explicit versioned serde compatibility.

## Regression Tests

For a table metadata change, prefer tests that:

- create a temp redb database with the old table definition
- insert at least one representative row
- reopen it through the current production table API
- repeat for every known historical metadata shape
- cover a fresh database so new installs still create the intended metadata

Manual device tests should install builds over the same app data in the same order users could have experienced. Testing a fresh install of only the current build does not cover redb metadata compatibility.

## Transaction accounting

The existing `wallet_data.json` table retains its `&str` key and
`SerdeJson<cove::database::wallet_data::WalletData>` value. The new
`transaction_accounting.cbor` table uses the pinned key `cove::transaction::TxId`
and value `Cbor<cove::database::wallet_data::label::accounting::Accounting>`.
Creation copies shares from both historical `payjoin_fees` encodings
(satoshis or a requested amount and sender fee) into the new table.
Verified local amounts remain available for transaction details. New writes
save both records in one transaction. Existing label tables do not change.

## Portfolio

The new `portfolio.cbor` table has no previous definition. Its redb key is
`(&str, &str, &str)` for network, wallet mode and wallet ID. The value is
`&[u8]`. Existing table names, types and encodings are unchanged. The first enabled
projection write or invalidation creates the table. Disabled builds leave it untouched.

The bytes contain a SHA-256 checksum followed by CBOR for the schema version,
the fingerprint of the scoped BDK SQLite change set, and the projection.
A missing row, decode failure, checksum error, schema change or fingerprint
mismatch triggers reconstruction from SQLite. The cache cannot advance
sync or supply a checkpoint. Deleting wallet metadata or changing address
type removes the corresponding row in the same redb transaction. A full
wipe replaces the entire database. See [portfolio semantics](portfolio.md).

## Decoy and wipe data PINs

`decoy_pin` and `wipe_data_pin` keep their keys in the `global_config` table,
whose `&str` key and `String` value are unchanged, so no table metadata changes.
Only the text differs. Older builds saved the PIN as typed. This build saves an
Argon2id verifier, and `open_with_hashed_pins` replaces both old values in one
transaction when it opens the database. `SavedPin::parse` is the only place that
tells the two forms apart, and anything else it reads is damaged, not unset.

An older build that opens the new values compares them as text. It shows both
PINs as on, but neither matches until it is set again. The next launch of a
current build hashes a PIN an older build saved. See
[decoy and wipe data PINs](formal/TrickPins.md).
