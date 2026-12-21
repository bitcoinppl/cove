//! Cove backup framing, independent of encryption and serialization

use core::cmp::Ordering;

/// Encrypted file prefix
pub const MAGIC: &[u8; 4] = b"COVB";
const FORMAT_VERSION: u8 = 4;
const SALT_START: usize = MAGIC.len() + 1;
const NONCE_START: usize = SALT_START + SALT_SIZE;
const LENGTH_START: usize = NONCE_START + 24;
/// Bytes in the key derivation salt
pub const SALT_SIZE: usize = 16;
/// Fixed prefix, version, salt, nonce and little-endian ciphertext length
pub const HEADER_SIZE: usize = LENGTH_START + 4;
/// Oldest supported wallet payload
pub const BASELINE_PAYLOAD_VERSION: u32 = 1;
/// Payload version with extended private keys
pub const PAYLOAD_VERSION: u32 = 2;

/// Errors before decryption or wallet decoding
#[derive(Debug, PartialEq, Eq)]
pub enum FrameError {
    /// Incomplete header or ciphertext
    Truncated,
    /// Bad magic, trailing bytes or a reserved payload version
    InvalidFormat,
    /// Unknown encrypted file version
    UnsupportedVersion(u8),
    /// Unknown wallet payload version
    UnsupportedPayloadVersion(u32),
}

/// Reject unsupported wallet versions before parsing secrets
pub fn validate_payload_version(version: u32) -> Result<(), FrameError> {
    match version {
        BASELINE_PAYLOAD_VERSION | PAYLOAD_VERSION => Ok(()),
        0 => Err(FrameError::InvalidFormat),
        version => Err(FrameError::UnsupportedPayloadVersion(version)),
    }
}

/// Fixed-width fields of a version 4 file
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct Header {
    /// Key derivation salt
    pub salt: [u8; SALT_SIZE],
    /// Encryption nonce
    pub nonce: [u8; 24],
    /// Ciphertext length in bytes
    pub payload_len: u32,
}

impl Header {
    /// Total encoded length before conversion to the target pointer width
    pub fn frame_len(&self) -> u64 {
        HEADER_SIZE as u64 + u64::from(self.payload_len)
    }

    /// Encode the header without allocating a payload
    pub fn encode(&self) -> [u8; HEADER_SIZE] {
        let mut bytes = [0; HEADER_SIZE];
        *bytes.first_chunk_mut().unwrap() = *MAGIC;
        bytes[MAGIC.len()] = FORMAT_VERSION;
        *bytes[SALT_START..].first_chunk_mut().unwrap() = self.salt;
        *bytes[NONCE_START..].first_chunk_mut().unwrap() = self.nonce;
        *bytes[LENGTH_START..].first_chunk_mut().unwrap() = self.payload_len.to_le_bytes();
        bytes
    }

    /// Decode only the fixed fields, without interpreting the length as an index
    pub fn decode(bytes: &[u8; HEADER_SIZE]) -> Result<Self, FrameError> {
        if bytes.first_chunk() != Some(MAGIC) {
            return Err(FrameError::InvalidFormat);
        }

        let version = bytes[MAGIC.len()];
        if version != FORMAT_VERSION {
            return Err(FrameError::UnsupportedVersion(version));
        }

        let salt = *bytes[SALT_START..].first_chunk().unwrap();
        let nonce = *bytes[NONCE_START..].first_chunk().unwrap();
        let length = *bytes[LENGTH_START..].first_chunk().unwrap();
        Ok(Self { salt, nonce, payload_len: u32::from_le_bytes(length) })
    }
}

fn check_length(declared: u32, actual: u64) -> Result<(), FrameError> {
    match actual.cmp(&u64::from(declared)) {
        Ordering::Equal => Ok(()),
        Ordering::Less => Err(FrameError::Truncated),
        Ordering::Greater => Err(FrameError::InvalidFormat),
    }
}

/// Split off the fixed header and compare the remaining length without adding offsets
pub fn parse(data: &[u8]) -> Result<(Header, &[u8]), FrameError> {
    let bytes = data.first_chunk().ok_or(FrameError::Truncated)?;
    let payload = &data[HEADER_SIZE..];
    let header = Header::decode(bytes)?;
    check_length(header.payload_len, payload.len() as u64)?;
    Ok((header, payload))
}

#[cfg(kani)]
mod proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(50)]
    fn header_round_trip() {
        let header: Header = kani::any();
        let bytes = header.encode();
        let len = header.frame_len();
        assert!(len == 49 + u64::from(header.payload_len));
        assert!(u32::try_from(len).is_ok() == (header.payload_len <= u32::MAX - 49));
        assert!(bytes.first_chunk() == Some(b"COVB\x04"));
        assert!(bytes[5..21] == header.salt);
        assert!(bytes[21..45] == header.nonce);
        assert!(bytes[45..].first_chunk() == Some(&header.payload_len.to_le_bytes()));
        assert!(Header::decode(&bytes) == Ok(header));
        kani::cover!(bytes[45..].first_chunk() == Some(&[255; 4]));
        kani::cover!(bytes[45..].first_chunk() == Some(&[0; 4]));
    }

    #[kani::proof]
    #[kani::unwind(50)]
    fn arbitrary_frame() {
        let bytes: [u8; 65] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= bytes.len());
        let result = parse(&bytes[..len]);
        let declared = u32::from_le_bytes([bytes[45], bytes[46], bytes[47], bytes[48]]);
        let valid =
            bytes.first_chunk() == Some(b"COVB\x04") && len as u64 == 49 + u64::from(declared);
        assert!(result.is_ok() == valid);

        if let Ok((header, payload)) = result {
            assert!(header.salt == bytes[5..21]);
            assert!(header.nonce == bytes[21..45]);
            assert!(header.payload_len == declared);
            assert!(Some(&header.encode()) == bytes.first_chunk());
            assert!(Some(payload) == bytes.get(49..len));
        }

        kani::cover!(valid && len == 65);
        kani::cover!(!valid && len == 48);
        kani::cover!(declared == u32::MAX && len == 49);
    }

    #[kani::proof]
    fn payload_lengths() {
        let actual = kani::any();
        let declared = kani::any();
        let result = check_length(declared, actual);
        assert!(result.is_ok() == (u64::from(declared) == actual));
        assert!((result == Err(FrameError::Truncated)) == (actual < u64::from(declared)));
        assert!((result == Err(FrameError::InvalidFormat)) == (actual > u64::from(declared)));
        kani::cover!(declared == u32::MAX && result.is_ok());
        kani::cover!(actual == u64::MAX && result.is_err());
    }

    #[kani::proof]
    fn payload_versions() {
        let version = kani::any();
        let result = validate_payload_version(version);
        assert!(result.is_ok() == (version == 1 || version == 2));
        assert!((result == Err(FrameError::InvalidFormat)) == (version == 0));
        assert!((result == Err(FrameError::UnsupportedPayloadVersion(version))) == (version > 2));
        kani::cover!(result.is_ok());
        kani::cover!(version == u32::MAX && result.is_err());
    }
}
