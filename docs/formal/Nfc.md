# NFC length checks

[Kani](https://model-checking.github.io/kani/) checks the length arithmetic
that reads NDEF messages from ISO 15693 tags. The proofs call the functions
that Cove ships in [cove-nfc](../../rust/crates/cove-nfc/src/lib.rs). They
compute each expected length separately in 128 bits. A length that does not
fit must be rejected, and a short read must ask for more bytes.

## Run the checks

Install Kani 0.68.0 as shown in the
[workflow](../../.github/workflows/nfc-lengths.yml), then run from `rust/`

```sh
cargo kani -p cove-nfc -Z stubbing --output-format terse
cargo test --locked -p cove-nfc
```

Expect 19 successful harnesses. Four of them check that an old rule still
fails, so Kani reports their panic as expected. Every `cover properties`
line must have equal counts, such as `3 of 3`. Kani does not fail on an
unreachable cover property, so the workflow checks those lines itself.
The full run takes about three minutes and 2.6 GB of memory. Adding `-j 2`
runs two proofs at once and needs up to twice the memory.

## What is checked

| Rule | Harness | Inputs |
|---|---|---|
| Message total is payload plus header | `message_total` | Every pair of `u16` lengths |
| Bytes left after the header | `message_remainder` | Every `u16` message and header length |
| Message grows by the bytes a record still needs | `message_extension` | Every `u16` message and 64-bit missing length |
| URI length excludes the prefix code | `uri_length` | Every `u32` payload length |
| Text length excludes the status byte and language code | `text_length` | Every `u32` payload length and `u8` language length |
| Running total across records | `record_total` | Every 64-bit position in the input |
| Message header of 10 or 12 bytes | `message_header` | Every input of 0 to 12 bytes |
| Record header of 3, 4, 6 or 7 bytes | `record_header`, `partial_record_header` | Every input of 0 to 7 bytes |
| Payload uses exactly its declared length | `uri_payload`, `text_payload`, `data_payload` | Every `u32` length with every input of 0 to 4 bytes |
| Record uses its header, type, ID and payload lengths | `whole_record` | Every 9-byte input |
| Records stop at the declared message payload | `message_records` | Every `u16` payload with up to 4 records in 4 bytes |
| Reader waits, extends, completes or rejects | `reader_lengths` | Every pair of `u16` message lengths, `u16` needed length and 64-bit missing length |

The message header may use the long form for any payload, including one that
would fit the short form. The largest valid message is 65,535 bytes with its
header. The reader parses records only once it holds more bytes than the
declared payload. A rejected length leaves the reader's message unchanged.

## Negative checks

The rules before [#1307](https://github.com/bitcoinppl/cove/pull/1307)
wrapped in release builds. Four harnesses named `wrapping_*_is_rejected` run
those rules through the same assertions as the current ones. They pass only
while the assertion fails. The arithmetic in them wraps explicitly, so an
overflow check cannot stand in for the assertion.

Each temporary change below was also made to the production code on its own.
Every listed harness failed on a length assertion. All were removed.

| Temporary change | Failing harnesses |
|---|---|
| Wrap the message total | `message_total`, `message_header` |
| Infer the header size from the payload length | `message_header` |
| Wrap the bytes left after the header | `message_remainder` |
| Truncate the missing length to 16 bits | `message_extension`, `reader_lengths` |
| Wrap the URI length | `uri_length`, `uri_payload` |
| Leave the status byte in the text length | `text_length`, `text_payload` |
| Forget earlier records in the running total | `record_total`, `message_records` |
| Parse with exactly the declared payload read | `reader_lengths` |
| Read the record length in the wrong byte order | `record_header` |
| Skip all but one byte of a record ID | `whole_record` |

## Limits

* The proofs run for a 64-bit host. On a 32-bit phone `usize` still holds
  every `u32` length, but that build is not checked.
* Parser inputs have the sizes in the table. Longer inputs depend on the
  full-width checks of the same arithmetic and on winnow taking the number
  of bytes it is asked for.
* Later stages are checked in layers. `whole_record` replaces the payload
  parser with one that takes the declared length, which the payload proofs
  establish. `message_records` replaces the record parser with one that takes
  1 to 255 bytes. `reader_lengths` replaces the parser with one that succeeds
  with no records, reports malformed input or asks for any number of bytes.
* Text decoding, error text and logging are left out of the proofs that would
  reach them. Resuming a scan and the first call to the reader, which joins the
  message header to these rules, are covered by the crate's tests.
* The proofs do not cover the Swift and Kotlin readers or a real tag.
