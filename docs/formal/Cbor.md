# CBOR keypath reservation

A CBOR array states its element count before its elements. The
[keypath decoder](../../rust/crates/cove-ur/src/cbor/keypath_components.rs)
reads that count from a scanned UR and reserves space for the path
components. `ElementCount` holds the two rules it applies first.

* A count larger than the number of input bytes after the array header is
  rejected before anything is reserved. Every element takes at least one byte.
* The initial reservation is the count or 256 components, whichever is
  smaller. A longer array still decodes and the vector grows as it does.

Kani checks these functions and the decoder that calls them, not a copy.
The harnesses compile only with `cfg(kani)`.

## Run the checks

Use Kani 0.68.0 on x86-64 Linux with its default solver. The setup is in the
[workflow](../../.github/workflows/kani.yml), where the `cove-ur` job runs the
same proofs. From `rust/`, run

```sh
cargo kani -p cove-ur
cargo test --locked -p cove-ur
```

Expect 4 successful harnesses, no failed checks and all 18 cover properties
satisfied. Each harness took under 90 seconds and 4 GB on a 32-thread machine.
Kani also reports some unreachable checks in library code. Loops have an
unwind bound of 3 with unwinding assertions enabled, so a loop that could run
longer fails the proof.

## What is proved

| Harness | Inputs | Result |
|---|---|---|
| `element_count_bounds` | Every `u64` count and every `usize` number of remaining bytes | The count is accepted exactly when it fits. The reservation equals the smaller of the count and 256, so it never exceeds the remaining bytes |
| `decoder_reservation` | The decoder on every `u64` count in a 9-byte header, followed by two 1-byte elements | Counts 0 to 2 decode with a capacity of at most 2. Every larger count returns an error without a panic |
| `integer_round_trip` | Every `u32` component | A one-component path written by the production encoder decodes to the same component and consumes all its input |
| `pair_format` | Every 31-bit index and both hardened flags | One `[index, hardened]` pair decodes to the expected component |

The cover properties check that the harnesses reach accepted and rejected
counts, counts of 256 and 257, and every integer width that the encoder uses
for a component.

The regression tests run the decoder on concrete arrays. Arrays of 0, 1, 255,
256, 257 and 600 one-byte elements decode, and each nonempty one is rejected
with one byte missing. A path of 300 pairs decodes past the cap.

## Negative checks

Each temporary change was made in a separate copy and made the named harness
fail. Kani explores the changed rule symbolically and performs no reservation.

| Temporary change | Failing harness | Failed check |
|---|---|---|
| Restore the rule from before #1307, with neither limit | `element_count_bounds` | `count.is_some() == fits` and `capacity <= 256` |
| Restore the same rule | `decoder_reservation` | The standard library's capacity overflow panic is reachable |
| Drop only the remaining byte limit | `element_count_bounds` | `count.is_some() == fits` |
| Drop only the 256 cap | `element_count_bounds` | `capacity <= 256` |
| Compare with `<` in place of `<=` | `element_count_bounds` | `count.is_some() == fits` |

## Limits

* The proofs bound the initial reservation, not total memory use. Later
  growth follows the standard library's policy. Decoding adds at most one
  component per element and the accepted count is at most the number of
  remaining bytes, so growth depends on input that was received. The size of
  the UR itself is not limited here.
* The full-width result covers the count rule. The decoder proofs use at most
  two elements and one component. The regression tests cover longer paths.
* Kani uses a 64-bit `usize`. Android also ships a 32-bit build, where a count
  that does not fit in `usize` is rejected by the conversion. No proof covers
  that build.
* `decoder_reservation` uses the widest header, which is 9 bytes. The
  regression tests use headers of 1, 2 and 3 bytes. Neither uses the 5-byte
  header.
* The decoder harnesses skip the destructor of a returned error, which would
  otherwise exhaust memory. They assume that allocation succeeds.
* Tags, map keys, fingerprints, fountain parts and other UR types are outside
  the proofs.
