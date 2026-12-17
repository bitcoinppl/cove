use message_info::MessageInfo;
use parser::parse_message_info;
use record::NdefRecord;
use resume::ResumeError;
use sha2::{Digest, Sha256};
use tracing::warn;
use winnow::error::Needed;

uniffi::setup_scaffolding!();

pub mod ffi;
pub mod header;
pub mod message;
pub mod message_info;
pub mod ndef_type;
pub mod parser;
pub mod payload;
pub mod record;
pub mod resume;

/// Number of blocks read at a time from the NFC chip
pub const NUMBER_OF_BLOCKS_PER_CHUNK: u16 = 32;

/// Number of bytes per block read from the NFC chip
pub const BYTES_PER_BLOCK: u16 = 4;

#[derive(Debug, PartialEq, Eq, thiserror::Error, uniffi::Error)]
#[uniffi::export(Display)]
pub enum NfcReaderError {
    #[error("Error parsing the NDEF message: {0}")]
    ParsingError(String),

    #[error("Not enough data to parse, need at least enough to parse the message info")]
    NotEnoughData,

    #[error("Trying to parse a message that has already been parsed")]
    AlreadyParsed,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ParseResult {
    /// Completed The message is a NDEF message
    Complete(MessageInfo, Vec<NdefRecord>),

    /// Incomplete, need more data to parse the message
    Incomplete(ParsingMessage),
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ParsingMessage {
    pub message_info: MessageInfo,
    pub left_over_bytes: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, uniffi::Enum)]
pub enum ParserState {
    #[default]
    NotStarted,
    Parsing(ParsingContext),
    Complete,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ParsingContext {
    pub message_info: MessageInfo,
    pub needed: u16,
    first_block_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NfcReader {
    state: ParserState,
}

impl Default for NfcReader {
    fn default() -> Self {
        Self::new()
    }
}

impl NfcReader {
    #[must_use]
    pub fn new() -> Self {
        Self { state: ParserState::default() }
    }

    /// Parses the entire message if possible, if not return the unused data and the message info.
    ///
    /// # Errors
    /// Returns an error if parsing fails or if trying to parse an already-parsed message.
    pub fn parse(&mut self, data: Vec<u8>) -> Result<ParseResult, NfcReaderError> {
        match &mut self.state {
            ParserState::NotStarted => {
                let mut stream = parser::stream::new(&data);

                // only a short read is NotEnoughData, a wrong header is a parse failure the
                // caller cannot fix by reading more blocks
                let message_info =
                    parse_message_info(&mut stream).map_err(|error| match error {
                        winnow::error::ErrMode::Incomplete(_) => NfcReaderError::NotEnoughData,
                        error => {
                            tracing::warn!(
                                data_len = data.len(),
                                "NFC message header is not a supported NDEF header: {error}"
                            );
                            NfcReaderError::ParsingError(format!("invalid message header: {error}"))
                        }
                    })?;

                let parsed =
                    u16::try_from(data.len().saturating_sub(stream.len())).map_err(|_| {
                        NfcReaderError::ParsingError("message header length overflow".to_string())
                    })?;

                let needed =
                    message_info.full_message_length.checked_sub(parsed).ok_or_else(|| {
                        NfcReaderError::ParsingError(
                            "message length shorter than header".to_string(),
                        )
                    })?;

                self.state = ParserState::Parsing(ParsingContext {
                    message_info,
                    needed,
                    first_block_hash: get_first_block_hash(&data),
                });

                self.parse_incomplete(stream.as_ref().to_vec())
            }

            ParserState::Parsing(_) => self.parse_incomplete(data),

            ParserState::Complete => Err(NfcReaderError::AlreadyParsed),
        }
    }

    fn parse_incomplete(&mut self, data: Vec<u8>) -> Result<ParseResult, NfcReaderError> {
        let ParserState::Parsing(parsing) = &mut self.state else { panic!("not in parsing state") };

        // need more data to parse the message
        if (parsing.needed as usize) >= data.len() {
            tracing::debug!("not enough data to parse message, continuing");

            let result = ParseResult::Incomplete(ParsingMessage {
                message_info: parsing.message_info,
                left_over_bytes: data,
            });

            return Ok(result);
        }

        // have enough data to parse the message
        tracing::debug!("enough data to parse message, trying to parse");

        let mut stream = parser::stream::new(&data);
        match parser::parse_ndef_records(&mut stream, &parsing.message_info) {
            Ok(result) => {
                let result = ParseResult::Complete(parsing.message_info, result);
                self.state = ParserState::Complete;
                Ok(result)
            }

            Err(winnow::error::ErrMode::Incomplete(Needed::Size(need_more))) => {
                tracing::warn!("incomplete, need more data, incorrect payload length was provided");

                // add the number of missing bytes to the full message length
                let need_more = u16::try_from(need_more.get()).map_err(|_| {
                    NfcReaderError::ParsingError("message length exceeds maximum size".to_string())
                })?;

                parsing.message_info.full_message_length =
                    parsing.message_info.full_message_length.checked_add(need_more).ok_or_else(
                        || {
                            NfcReaderError::ParsingError(
                                "message length exceeds maximum size".to_string(),
                            )
                        },
                    )?;

                let result = ParseResult::Incomplete(ParsingMessage {
                    message_info: parsing.message_info,
                    left_over_bytes: data.clone(),
                });

                Ok(result)
            }

            Err(error) => {
                Err(NfcReaderError::ParsingError(format!("error parsing message: {error}")))
            }
        }
    }

    /// Tries resuming on a partially parsed message.
    ///
    /// # Errors
    /// Returns an error if the data does not match the expected state for resuming.
    pub fn is_resumeable(&mut self, data: &[u8]) -> Result<(), ResumeError> {
        let expected_bytes = BYTES_PER_BLOCK * NUMBER_OF_BLOCKS_PER_CHUNK;

        if data.len() < usize::from(expected_bytes) {
            return Err(ResumeError::BlockSizeMismatch {
                expected: expected_bytes,
                actual: u16::try_from(data.len()).unwrap_or(u16::MAX),
            });
        }

        let parsing_state = match &mut self.state {
            ParserState::Parsing(parsing_state) => parsing_state,
            ParserState::Complete => return Err(ResumeError::AlreadyParsed),
            ParserState::NotStarted => {
                warn!(
                    "resuming on a message that has not been parsed, starting from the beginning"
                );

                return Ok(());
            }
        };

        let Some(first_block_hash) = &get_first_block_hash(data) else {
            return Err(ResumeError::UnableToGetFirstBlockHash);
        };

        let Some(existing_first_block_hash) = &parsing_state.first_block_hash else {
            return Err(ResumeError::UnableToGetFirstBlockHash);
        };

        // scanning a different message
        if first_block_hash != existing_first_block_hash {
            return Err(ResumeError::BlocksDoNotMatch);
        }

        // scanning the same message
        Ok(())
    }

    /// Check if the reader is started
    #[must_use]
    pub const fn is_started(&self) -> bool {
        matches!(self.state, ParserState::Parsing(_))
    }

    /// Get the message info, if we have that info
    #[must_use]
    pub const fn message_info(&self) -> Option<&MessageInfo> {
        match &self.state {
            ParserState::Parsing(parsing_state) => Some(&parsing_state.message_info),
            ParserState::Complete | ParserState::NotStarted => None,
        }
    }
}

fn get_first_block_hash(data: &[u8]) -> Option<String> {
    let hash_bytes_length = (BYTES_PER_BLOCK * NUMBER_OF_BLOCKS_PER_CHUNK) as usize;
    if data.len() < hash_bytes_length {
        return None;
    }

    let data = &data[..hash_bytes_length];

    let mut sha256 = Sha256::new();
    sha256.update(data);
    let hash = sha256.finalize();

    let hash = hex::encode(hash);
    Some(hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn export_bytes() -> Vec<u8> {
        let file_contents = include_bytes!("../test/data/export_bytes.txt");
        let file_string = String::from_utf8(file_contents.to_vec()).unwrap();

        let bytes: Vec<u8> =
            file_string.split(',').map(str::trim).map(|s| s.parse::<u8>().unwrap()).collect();

        bytes
    }

    #[test]
    fn header_errors_tell_a_short_read_from_a_wrong_header() {
        let short = NfcReader::new().parse(vec![226, 67, 0]);
        assert_eq!(short, Err(NfcReaderError::NotEnoughData));

        let wrong = NfcReader::new().parse(vec![0; 16]);
        assert!(matches!(wrong, Err(NfcReaderError::ParsingError(_))), "{wrong:?}");
    }

    #[test]
    fn test_parsing_in_chunks() {
        let mut data = Vec::new();
        let mut reader = NfcReader::new();

        let mut chunks_processed = 0;

        let export_bytes = export_bytes();

        for chunk in export_bytes.chunks(100) {
            let mut chunk_data = std::mem::take(&mut data);
            chunk_data.extend_from_slice(chunk);

            let result = reader.parse(chunk_data.to_vec()).unwrap();

            match result {
                ParseResult::Complete(info, records) => {
                    assert_eq!(info.full_message_length, 3043);
                    assert_eq!(records.len(), 1);
                    break;
                }
                ParseResult::Incomplete(incomplete) => {
                    data = incomplete.left_over_bytes;
                    chunks_processed += 1;
                }
            }
        }

        assert_eq!(chunks_processed, 30);
    }

    #[test]
    fn rejects_overflowing_message_header_and_record_lengths() {
        // message info payload_length 65524 overflows full_message_length
        let mut overflowing_header = vec![226, 67, 0, 1, 0, 0, 4, 0, 3, 255];
        overflowing_header.extend_from_slice(&65524u16.to_be_bytes());
        let err = NfcReader::new().parse(overflowing_header);
        assert!(matches!(err, Err(NfcReaderError::ParsingError(_))), "{err:?}");

        // non-canonical 3-byte length for 0 does not underflow full_message_length - parsed
        let non_canonical = vec![226, 67, 0, 1, 0, 0, 4, 0, 3, 255, 0, 0];
        let result = NfcReader::new().parse(non_canonical).unwrap();
        assert!(matches!(result, ParseResult::Incomplete(_)), "{result:?}");

        // non-short NDEF record declaring u32::MAX payload bytes fails cleanly instead of wrapping
        let mut huge_record = vec![226, 67, 0, 1, 0, 0, 4, 0, 3, 8];
        huge_record.extend_from_slice(&[0xC2, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, b'X', 0x00, 0x00]);
        let err = NfcReader::new().parse(huge_record);
        assert!(matches!(err, Err(NfcReaderError::ParsingError(_))), "{err:?}");

        // malformed URI record with payload_length == 0 fails cleanly through NfcReader
        let mut empty_uri = vec![226, 67, 0, 1, 0, 0, 4, 0, 3, 4];
        empty_uri.extend_from_slice(&[0xD1, 0x01, 0x00, b'U', 0x00]);
        let err = NfcReader::new().parse(empty_uri);
        assert!(matches!(err, Err(NfcReaderError::ParsingError(_))), "{err:?}");
    }
}
