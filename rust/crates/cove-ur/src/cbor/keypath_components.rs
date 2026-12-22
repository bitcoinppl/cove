//! Encode/decode BIP32 derivation path components.
//!
//! BCR-2020-007 allows two formats for path components:
//! 1. Plain integers with hardened bit: `[0x80000054, 0x80000000, ...]`
//! 2. Index/hardened pairs: `[84, true, 0, true, ...]`
//!
//! We always encode in format 1 (plain integers) but decode both formats.

use crate::keypath::HARDENED_FLAG;
use minicbor::data::Type;
use minicbor::decode::{Decoder, Error as DecodeError};
use minicbor::encode::{Encoder, Error as EncodeError, Write};

/// Encode path components as plain integers (format 1)
///
/// # Errors
///
/// Returns an error if encoding fails
pub fn encode<C, W: Write>(
    components: &[u32],
    encoder: &mut Encoder<W>,
    _ctx: &mut C,
) -> Result<(), EncodeError<W::Error>> {
    encoder.array(components.len() as u64)?;
    for &component in components {
        encoder.u32(component)?;
    }
    Ok(())
}

/// Cap initial capacity so untrusted CBOR headers cannot trigger huge preallocations
const MAX_PREALLOC_COMPONENTS: usize = 256;

/// Array element count that the input after the array header is long enough to hold
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ElementCount(usize);

impl ElementCount {
    /// Accept a declared count only if the remaining input bytes could hold that many elements
    fn new(declared: u64, remaining: usize) -> Option<Self> {
        // each CBOR element takes at least one byte, so a valid array cannot exceed remaining input
        usize::try_from(declared).ok().filter(|&count| count <= remaining).map(Self)
    }

    /// Number of components to reserve before decoding, longer arrays grow as elements decode
    fn initial_capacity(self) -> usize {
        self.0.min(MAX_PREALLOC_COMPONENTS)
    }
}

/// Decode path components, supporting both formats
///
/// # Errors
///
/// Returns an error if decoding fails or the array format is invalid
pub fn decode<C>(decoder: &mut Decoder<'_>, _ctx: &mut C) -> Result<Vec<u32>, DecodeError> {
    let array_length =
        decoder.array()?.ok_or_else(|| DecodeError::message("expected definite-length array"))?;

    let remaining = decoder.input().len().saturating_sub(decoder.position());
    let element_count = ElementCount::new(array_length, remaining)
        .ok_or_else(|| DecodeError::message("array length exceeds remaining input"))?;

    let mut components = Vec::with_capacity(element_count.initial_capacity());
    let mut element_index = 0;

    while element_index < element_count.0 {
        let path_index = decoder.u32()?;
        element_index += 1;

        // last element in array, nothing more to check
        if element_index >= element_count.0 {
            components.push(path_index);
            continue;
        }

        // next element isn't a bool, so this is format 1 (plain integer with hardened bit)
        let next_type = decoder.datatype()?;
        if next_type != Type::Bool {
            components.push(path_index);
            continue;
        }

        // format 2: [index, hardened] pair
        let hardened = decoder.bool()?;
        let component = if hardened { path_index | HARDENED_FLAG } else { path_index };
        components.push(component);
        element_index += 1;
    }

    Ok(components)
}

#[cfg(kani)]
mod proofs {
    use super::*;

    // forget a decode error, because its drop could run the destructor of any boxed error type and
    // exploring all of them exhausts memory
    fn decoded(decoder: &mut Decoder<'_>) -> Option<Vec<u32>> {
        match decode(decoder, &mut ()) {
            Ok(components) => Some(components),
            Err(error) => {
                std::mem::forget(error);
                None
            }
        }
    }

    #[kani::proof]
    fn element_count_bounds() {
        let declared: u64 = kani::any();
        let remaining: usize = kani::any();
        let fits = u128::from(declared) <= remaining as u128;
        let count = ElementCount::new(declared, remaining);
        assert!(count.is_some() == fits);

        if let Some(count) = count {
            assert!(count.0 as u128 == u128::from(declared));

            let capacity = count.initial_capacity();
            assert!(capacity <= remaining);
            assert!(capacity <= 256);
            assert!(capacity == count.0 || (count.0 > 256 && capacity == 256));
            kani::cover!(count.0 == 0);
            kani::cover!(count.0 == remaining && capacity == remaining && remaining > 0);
            kani::cover!(count.0 == 256 && capacity == 256);
            kani::cover!(count.0 == 257 && capacity == 256);
            kani::cover!(declared == u64::MAX);
        }

        kani::cover!(!fits && remaining == 0);
        kani::cover!(!fits && declared - 1 == remaining as u64);
        kani::cover!(!fits && declared == u64::MAX);
    }

    // run the decoder with every count that its widest header can declare. The standard library's
    // own capacity checks stay enabled, so an unchecked reservation fails here too
    #[kani::proof]
    #[kani::unwind(3)]
    fn decoder_reservation() {
        const REMAINING: usize = 2;

        let declared: u64 = kani::any();
        let mut bytes = [0; 9 + REMAINING];
        bytes[0] = 0x9b;
        bytes[1..9].copy_from_slice(&declared.to_be_bytes());

        let mut decoder = Decoder::new(&bytes);
        let components = decoded(&mut decoder);
        assert!(components.is_some() == (declared <= REMAINING as u64));

        if let Some(components) = &components {
            assert!(components.len() as u64 == declared);
            assert!(components.capacity() <= REMAINING);
        }

        kani::cover!(declared == 0);
        kani::cover!(declared == REMAINING as u64);
        kani::cover!(declared == REMAINING as u64 + 1);
        kani::cover!(declared == u64::MAX);
    }

    // encode any component with the production encoder and decode it again
    #[kani::proof]
    #[kani::unwind(3)]
    fn integer_round_trip() {
        let component: u32 = kani::any();
        let mut bytes = [0; 6];
        let mut encoder = Encoder::new(&mut bytes[..]);
        assert!(encode(&[component], &mut encoder, &mut ()).is_ok());

        let written = 6 - encoder.writer().len();
        let mut decoder = Decoder::new(&bytes[..written]);
        let components = decoded(&mut decoder);
        assert!(components.is_some_and(|c| c.len() == 1 && c[0] == component));
        assert!(decoder.position() == written);
        kani::cover!(written == 2);
        kani::cover!(written == 3);
        kani::cover!(written == 4);
        kani::cover!(written == 6);
    }

    // the encoder never writes pairs, so lay out one [index, hardened] pair with a 4-byte index
    #[kani::proof]
    #[kani::unwind(3)]
    fn pair_format() {
        let index = kani::any::<u32>() & !HARDENED_FLAG;
        let hardened: bool = kani::any();
        let [a, b, c, d] = index.to_be_bytes();
        let flag = if hardened { 0xf5 } else { 0xf4 };
        let bytes = [0x82, 0x1a, a, b, c, d, flag];

        let mut decoder = Decoder::new(&bytes);
        let components = decoded(&mut decoder);
        let expected = if hardened { index + HARDENED_FLAG } else { index };
        assert!(components.is_some_and(|c| c.len() == 1 && c[0] == expected));
        assert!(decoder.position() == bytes.len());
        kani::cover!(hardened);
        kani::cover!(!hardened);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(cbor: &[u8]) -> Result<Vec<u32>, DecodeError> {
        let mut decoder = Decoder::new(cbor);
        let components = decode(&mut decoder, &mut ())?;
        assert_eq!(decoder.position(), cbor.len());
        Ok(components)
    }

    /// One byte per element is the tightest valid array, so the declared count equals the
    /// remaining input on both sides of the reservation cap
    #[test]
    fn decodes_tightest_arrays_around_reservation_cap() {
        for count in [0, 1, 255, 256, 257, 600] {
            let mut cbor = Vec::new();
            Encoder::new(&mut cbor).array(count as u64).unwrap();
            cbor.extend(std::iter::repeat_n(7, count));

            assert_eq!(decode_all(&cbor).unwrap(), vec![7; count], "{count} elements");

            cbor.pop();
            if count > 0 {
                let error = decode_all(&cbor).unwrap_err().to_string();
                assert!(error.contains("array length exceeds remaining input"), "{error}");
            }
        }
    }

    #[test]
    fn grows_pair_format_beyond_reservation_cap() {
        let mut cbor = Vec::new();
        let mut encoder = Encoder::new(&mut cbor);
        encoder.array(600).unwrap();
        for index in 0..300 {
            encoder.u32(index).unwrap().bool(index % 2 == 0).unwrap();
        }

        let expected: Vec<u32> = (0..300)
            .map(|index| if index % 2 == 0 { index | HARDENED_FLAG } else { index })
            .collect();
        assert_eq!(decode_all(&cbor).unwrap(), expected);
    }
}
