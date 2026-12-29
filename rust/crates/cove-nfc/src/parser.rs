pub mod stream;

use stream::Stream;
use winnow::{
    ModalResult, Parser,
    binary::{
        Endianness, be_u8, be_u16,
        bits::{bits, bool as take_bool, take as take_bits},
    },
    error::{ContextError, ErrMode},
    token::{any, literal, take},
};

use crate::{
    header::NdefHeader,
    message_info::MessageInfo,
    ndef_type::NdefType,
    payload::{NdefPayload, TextPayload, TextPayloadFormat, URI_PREFIXES},
    record::NdefRecord,
};

/// Parses NDEF records from the input stream.
///
/// # Errors
/// Returns an error if the input is incomplete or malformed.
pub fn parse_ndef_records(
    input: &mut Stream<'_>,
    info: &MessageInfo,
) -> ModalResult<Vec<NdefRecord>> {
    let mut records = Vec::new();
    let payload_length = info.payload_length as usize;
    let mut total_parsed_bytes = 0;

    loop {
        let input_start_bytes = input.len();
        let record = parse_ndef_record.parse_next(input)?;
        records.push(record);

        total_parsed_bytes = parsed_total(total_parsed_bytes, input_start_bytes, input.len());

        // parsed all bytes dictated by payload_length
        if total_parsed_bytes >= payload_length && !records.is_empty() {
            break;
        }
    }

    Ok(records)
}

/// Total bytes parsed once a record takes the input from `before` to `after` bytes left
const fn parsed_total(total: usize, before: usize, after: usize) -> usize {
    total + (before - after)
}

/// Parses a single NDEF record from the input stream.
///
/// # Errors
/// Returns an error if the input is incomplete or malformed.
pub fn parse_ndef_record(input: &mut Stream<'_>) -> ModalResult<NdefRecord> {
    let header = parse_header.parse_next(input)?;
    let type_ = parse_type(input, header.type_length)?;
    let id = parse_id(input, header.id_length)?;
    let payload = parse_payload(input, header.payload_length, &type_)?;

    Ok(NdefRecord { header, type_, id, payload })
}

const FIXED_MESSAGE_HEADER: [u8; 9] = [226, 67, 0, 1, 0, 0, 4, 0, 3];

/// Parses the NDEF message info header from the input stream.
///
/// # Errors
/// Returns an error if the input is incomplete or the header is invalid.
pub fn parse_message_info(input: &mut Stream<'_>) -> ModalResult<MessageInfo> {
    let _ = literal(FIXED_MESSAGE_HEADER).parse_next(input)?;

    let length_indicator = be_u8.parse_next(input)?;

    let (total_payload_length, length_indicator_len) = if length_indicator == 255 {
        (be_u16.parse_next(input)?, 3u16)
    } else {
        (u16::from(length_indicator), 1u16)
    };

    let header_length = FIXED_MESSAGE_HEADER.len() as u16 + length_indicator_len;

    MessageInfo::try_new(total_payload_length, header_length)
        .ok_or_else(|| ErrMode::Cut(ContextError::new()))
}

// private
fn parse_header_byte(input: &mut Stream<'_>) -> ModalResult<(bool, bool, bool, bool, bool, u8)> {
    bits::<_, _, ErrMode<ContextError>, _, _>((
        take_bool,
        take_bool,
        take_bool,
        take_bool,
        take_bool,
        take_bits(3_u8),
    ))
    .parse_next(input)
}

fn parse_header(input: &mut Stream<'_>) -> ModalResult<NdefHeader> {
    let (message_begin, message_end, chunked, short_record, has_id_length, type_name_format) =
        parse_header_byte(input)?;

    let type_length = winnow::binary::u8.parse_next(input)?;

    let type_name_format = match type_name_format {
        0 => NdefType::Empty,
        1 => NdefType::WellKnown,
        2 => NdefType::Mime,
        3 => NdefType::AbsoluteUri,
        4 => NdefType::External,
        5 => NdefType::Unknown,
        6 => NdefType::Unchanged,
        7 => NdefType::Reserved,
        _ => panic!("number out of range, impossible, only 3 bits"),
    };

    let payload_length = if short_record {
        any.map(|x: u8| u32::from(x)).parse_next(input)?
    } else {
        winnow::binary::u32(Endianness::Big).parse_next(input)?
    };

    let id_length = if has_id_length { Some(any.parse_next(input)?) } else { None };

    Ok(NdefHeader {
        message_begin,
        message_end,
        chunked,
        short_record,
        has_id_length,
        type_name_format,
        type_length,
        payload_length,
        id_length,
    })
}

fn parse_type(input: &mut Stream<'_>, type_length: u8) -> ModalResult<Vec<u8>> {
    take(type_length as usize).map(|s: &[u8]| s.to_vec()).parse_next(input)
}

fn parse_id(input: &mut Stream<'_>, id_length: Option<u8>) -> ModalResult<Option<Vec<u8>>> {
    if let Some(id_len) = id_length {
        take(id_len as usize).map(|s: &[u8]| Some(s.to_vec())).parse_next(input)
    } else {
        Ok(None)
    }
}

/// Length of the URI after its one-byte prefix code, `None` if the payload has no prefix code
fn uri_data_length(payload_length: u32) -> Option<usize> {
    usize::try_from(payload_length.checked_sub(1)?).ok()
}

/// Length of the text after its status byte and language code, `None` if the payload ends before
/// the language code does
fn text_data_length(payload_length: u32, language_code_length: u8) -> Option<usize> {
    let prefix_length = u32::from(language_code_length) + 1;
    usize::try_from(payload_length.checked_sub(prefix_length)?).ok()
}

/// Decodes UTF-16 text, which is big-endian unless it starts with a byte order mark
fn decode_utf16_text(text: &[u8]) -> String {
    let (text, little_endian) = match text {
        [0xFF, 0xFE, rest @ ..] => (rest, true),
        [0xFE, 0xFF, rest @ ..] => (rest, false),
        _ => (text, false),
    };

    let from_bytes: fn([u8; 2]) -> u16 =
        if little_endian { u16::from_le_bytes } else { u16::from_be_bytes };

    let units =
        text.as_chunks::<2>().0.iter().map(|&chunk| from_bytes(chunk)).collect::<Vec<u16>>();
    String::from_utf16_lossy(&units)
}

fn parse_payload(
    input: &mut Stream<'_>,
    payload_length: u32,
    type_: &[u8],
) -> ModalResult<NdefPayload> {
    // URI record (type "U") - used by ColdCard PushTx
    if type_ == b"U" {
        let uri_length =
            uri_data_length(payload_length).ok_or_else(|| ErrMode::Cut(ContextError::new()))?;

        let prefix_code = be_u8.parse_next(input)?;
        let uri_data = take(uri_length).parse_next(input)?;

        let prefix = URI_PREFIXES.get(prefix_code as usize).unwrap_or(&"");
        let uri_suffix = String::from_utf8_lossy(uri_data);
        let full_uri = format!("{prefix}{uri_suffix}");

        return Ok(NdefPayload::Uri(full_uri));
    }

    // text record (type "T")
    if type_ == b"T" {
        if payload_length == 0 {
            return Err(ErrMode::Cut(ContextError::new()));
        }

        let (is_utf16, language_code_length): (bool, u8) =
            bits::<_, _, ErrMode<ContextError>, _, _>((take_bool, take_bits(7_u8)))
                .parse_next(input)?;

        let remaining_length = text_data_length(payload_length, language_code_length)
            .ok_or_else(|| ErrMode::Cut(ContextError::new()))?;

        let language_code = take(usize::from(language_code_length)).parse_next(input)?;
        let text = take(remaining_length).parse_next(input)?;

        let parsed_text = if is_utf16 {
            decode_utf16_text(text)
        } else {
            String::from_utf8_lossy(text).to_string()
        };

        let parsed_text = TextPayload {
            format: if is_utf16 { TextPayloadFormat::Utf16 } else { TextPayloadFormat::Utf8 },
            language: String::from_utf8_lossy(language_code).to_string(),
            text: parsed_text,
        };

        Ok(NdefPayload::Text(parsed_text))
    } else {
        let payload_length =
            usize::try_from(payload_length).map_err(|_| ErrMode::Cut(ContextError::new()))?;

        take(payload_length).map(|s: &[u8]| NdefPayload::Data(s.to_vec())).parse_next(input)
    }
}

#[cfg(kani)]
mod proofs {
    use std::borrow::Cow;

    use winnow::error::Needed;

    use super::*;

    /// What the format requires for an input, computed apart from the parser
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Expected {
        /// Bytes consumed on success
        Parsed(u128),

        /// Bytes still missing for the field being read
        Missing(u128),

        /// More bytes are needed, without a count
        Incomplete,

        /// Malformed whatever bytes follow
        Rejected,

        /// Not this format
        Unrecognized,
    }

    fn outcome<T>(result: &ModalResult<T>, before: usize, after: usize) -> Expected {
        match result {
            Ok(_) => Expected::Parsed((before - after) as u128),
            Err(ErrMode::Incomplete(Needed::Size(size))) => Expected::Missing(size.get() as u128),
            Err(ErrMode::Incomplete(Needed::Unknown)) => Expected::Incomplete,
            Err(ErrMode::Cut(_)) => Expected::Rejected,
            Err(ErrMode::Backtrack(_)) => Expected::Unrecognized,
        }
    }

    fn any_prefix(bytes: &[u8]) -> &[u8] {
        let len: usize = kani::any();
        kani::assume(len <= bytes.len());
        &bytes[..len]
    }

    #[kani::proof]
    #[kani::unwind(13)]
    fn message_header() {
        let bytes: [u8; 12] = kani::any();
        let data = any_prefix(&bytes);
        let available = data.len();
        let mut input = stream::new(data);
        let result = parse_message_info(&mut input);
        let consumed = available - input.len();

        let recognized = (0..available.min(9)).all(|i| data[i] == FIXED_MESSAGE_HEADER[i]);
        let long = bytes[9] == 255;
        let payload = if long {
            u128::from(bytes[10]) * 256 + u128::from(bytes[11])
        } else {
            u128::from(bytes[9])
        };

        let header = if long { 12 } else { 10 };
        let total = payload + header;

        let expected = if !recognized {
            Expected::Unrecognized
        } else if available < 9 {
            Expected::Incomplete
        } else if available == 9 {
            Expected::Missing(1)
        } else if (available as u128) < header {
            Expected::Missing(header - available as u128)
        } else if total > u128::from(u16::MAX) {
            Expected::Rejected
        } else {
            Expected::Parsed(header)
        };

        assert!(outcome(&result, available, input.len()) == expected);

        if let Ok(info) = result {
            assert!(u128::from(info.payload_length) == payload);
            assert!(u128::from(info.full_message_length) == total);
            assert!(info.remaining_after(consumed as u16) == Some(info.payload_length));
            kani::cover!(payload == 254 && !long);
            kani::cover!(payload == 0 && long);
            kani::cover!(total == u128::from(u16::MAX));
        }

        kani::cover!(expected == Expected::Rejected && payload == 65524);
        kani::cover!(expected == Expected::Missing(2));
    }

    fn check_record_header(available: usize) -> (bool, usize, u128) {
        let bytes: [u8; 7] = kani::any();
        let mut input = stream::new(&bytes[..available]);
        let result = parse_header(&mut input);
        let parsed = result.is_ok();

        let short = bytes[0] & 0x10 != 0;
        let has_id = bytes[0] & 0x08 != 0;
        let id_at = if short { 3 } else { 6 };
        let size = id_at + usize::from(has_id);
        let payload = if short {
            u128::from(bytes[2])
        } else {
            u128::from(bytes[2]) << 24
                | u128::from(bytes[3]) << 16
                | u128::from(bytes[4]) << 8
                | u128::from(bytes[5])
        };

        match result {
            Ok(header) => {
                assert!(available - input.len() == size);
                assert!(header.short_record == short && header.has_id_length == has_id);
                assert!(header.type_length == bytes[1]);
                assert!(u128::from(header.payload_length) == payload);
                assert!(header.id_length == has_id.then_some(bytes[id_at]));
            }

            Err(ErrMode::Incomplete(Needed::Size(missing))) => {
                assert!(available < size && missing.get() <= size - available);
            }

            Err(_) => panic!("a record header is either complete or missing a known length"),
        }

        (parsed, size, payload)
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn record_header() {
        let (parsed, size, payload) = check_record_header(7);
        assert!(parsed);
        kani::cover!(size == 3);
        kani::cover!(size == 4);
        kani::cover!(size == 6);
        kani::cover!(size == 7 && payload == u128::from(u32::MAX));
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn partial_record_header() {
        let available: usize = kani::any();
        kani::assume(available < 7);
        let (parsed, size, _) = check_record_header(available);
        kani::cover!(parsed && size == 6 && available == 6);
        kani::cover!(!parsed && size == 7 && available == 6);
        kani::cover!(!parsed && available == 0);
    }

    // payload text is decoded after its length is settled, so these proofs leave decoding out

    fn no_utf8(_: &[u8]) -> Cow<'_, str> {
        Cow::Borrowed("")
    }

    fn no_utf16(_: &[u16]) -> String {
        String::new()
    }

    fn no_format(_: std::fmt::Arguments<'_>) -> String {
        String::new()
    }

    fn check_payload(type_: &[u8], prefix: fn(&[u8]) -> u128) {
        let bytes: [u8; 4] = kani::any();
        let data = any_prefix(&bytes);
        let available = data.len() as u128;
        let payload_length: u32 = kani::any();
        let declared = u128::from(payload_length);
        let mut input = stream::new(data);
        let result = parse_payload(&mut input, payload_length, type_);

        let expected = if type_ != b"X" && declared == 0 {
            Expected::Rejected
        } else if type_ != b"X" && available == 0 {
            Expected::Missing(1)
        } else if declared < prefix(data) {
            Expected::Rejected
        } else if available < prefix(data) {
            Expected::Missing(prefix(data) - available)
        } else if available < declared {
            Expected::Missing(declared - available)
        } else {
            Expected::Parsed(declared)
        };

        assert!(outcome(&result, data.len(), input.len()) == expected);
        kani::cover!(expected == Expected::Parsed(4));
        kani::cover!(expected == Expected::Missing(u128::from(u32::MAX) - 4));
    }

    #[kani::proof]
    #[kani::unwind(6)]
    #[kani::stub(std::string::String::from_utf8_lossy, no_utf8)]
    #[kani::stub(std::fmt::format, no_format)]
    fn uri_payload() {
        check_payload(b"U", |_| 1);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    #[kani::stub(std::string::String::from_utf8_lossy, no_utf8)]
    #[kani::stub(std::string::String::from_utf16_lossy, no_utf16)]
    fn text_payload() {
        check_payload(b"T", |data| 1 + u128::from(data[0] & 0x7F));
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn data_payload() {
        check_payload(b"X", |_| 0);
    }

    // the payload proofs show it takes exactly its declared length
    fn declared_payload(
        input: &mut Stream<'_>,
        payload_length: u32,
        _: &[u8],
    ) -> ModalResult<NdefPayload> {
        take(payload_length as usize).map(|_: &[u8]| NdefPayload::Data(vec![])).parse_next(input)
    }

    #[kani::proof]
    #[kani::unwind(5)]
    #[kani::stub(parse_payload, declared_payload)]
    fn whole_record() {
        let bytes: [u8; 9] = kani::any();
        let mut input = stream::new(&bytes);
        let result = parse_ndef_record(&mut input);

        if let Err(error) = &result {
            assert!(matches!(error, ErrMode::Incomplete(Needed::Size(_))));
            kani::cover!(true);
        }

        if let Ok(record) = result {
            let header = &record.header;
            let size = if header.short_record { 3 } else { 6 } + u128::from(header.has_id_length);
            let id_length = u128::from(header.id_length.unwrap_or(0));
            let fields = u128::from(header.type_length) + id_length;
            let total = size + fields + u128::from(header.payload_length);

            assert!((bytes.len() - input.len()) as u128 == total);
            assert!(record.type_.len() == usize::from(header.type_length));
            assert!(record.id.map(|id| id.len() as u128) == header.id_length.map(u128::from));
            kani::cover!(size == 3 && total == 3);
            kani::cover!(size == 7 && total == 9 && id_length == 1);
        }
    }

    // a record whose first byte is its size
    fn sized_record(input: &mut Stream<'_>) -> ModalResult<NdefRecord> {
        let size = input.first().copied().unwrap_or(1).max(1);
        take(size).parse_next(input)?;

        let header = NdefHeader {
            message_begin: false,
            message_end: false,
            chunked: false,
            short_record: false,
            has_id_length: false,
            type_name_format: NdefType::Empty,
            type_length: 0,
            payload_length: 0,
            id_length: None,
        };

        Ok(NdefRecord { header, type_: vec![], id: None, payload: NdefPayload::Data(vec![]) })
    }

    #[kani::proof]
    #[kani::unwind(6)]
    #[kani::stub(parse_ndef_record, sized_record)]
    fn message_records() {
        let sizes: [u8; 4] = kani::any();
        let info = MessageInfo { full_message_length: kani::any(), payload_length: kani::any() };
        let mut input = stream::new(&sizes);
        let result = parse_ndef_records(&mut input, &info);

        // records follow each other until they fill the declared payload
        let mut end = 0;
        let mut count = 0;
        while end < 4 && (count == 0 || end < u128::from(info.payload_length)) {
            end += u128::from(sizes[end as usize].max(1));
            count += 1;
        }

        let complete = end <= 4 && end >= u128::from(info.payload_length);
        assert!(result.is_ok() == complete);

        if let Ok(records) = result {
            assert!(records.len() == count);
            assert!((sizes.len() - input.len()) as u128 == end);
            kani::cover!(count == 1 && info.payload_length == 0);
            kani::cover!(count == 4);
        }

        kani::cover!(!complete && info.payload_length == u16::MAX);
    }

    fn check_length(length: Option<usize>, payload_length: u32, prefix: u128) {
        let expected = i128::from(payload_length) - prefix as i128;
        kani::cover!(expected == 0);
        kani::cover!(expected == -1);

        match length {
            Some(length) => assert!(length as i128 == expected),
            None => assert!(expected < 0),
        }
    }

    fn check_uri(rule: fn(u32) -> Option<usize>) {
        let payload_length = kani::any();
        check_length(rule(payload_length), payload_length, 1);
    }

    fn check_text(rule: fn(u32, u8) -> Option<usize>) {
        let payload_length = kani::any();
        let language_length: u8 = kani::any();
        let prefix = 1 + u128::from(language_length);
        check_length(rule(payload_length, language_length), payload_length, prefix);
    }

    #[kani::proof]
    fn uri_length() {
        check_uri(uri_data_length);
    }

    #[kani::proof]
    fn text_length() {
        check_text(text_data_length);
    }

    // one step of the record loop from any state in which the total matches the bytes consumed
    #[kani::proof]
    fn record_total() {
        let start: usize = kani::any();
        let before: usize = kani::any();
        let after: usize = kani::any();
        kani::assume(after <= before && before <= start);
        let total = parsed_total(start - before, before, after);
        assert!(total as u128 + after as u128 == start as u128);
        kani::cover!(total == usize::MAX);
        kani::cover!(after < before && before < start);
    }

    // the rules before checked lengths wrapped in release builds. each must keep failing the
    // assertion its replacement passes

    #[kani::proof]
    #[kani::should_panic]
    fn wrapping_uri_length_is_rejected() {
        check_uri(|payload_length| Some((payload_length as usize).wrapping_sub(1)));
    }

    #[kani::proof]
    #[kani::should_panic]
    fn wrapping_text_length_is_rejected() {
        check_text(|payload_length, language_length| {
            Some(payload_length.wrapping_sub(u32::from(language_length)).wrapping_sub(1) as usize)
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use winnow::{
        Bytes,
        error::{ErrMode, Needed},
    };

    use super::*;

    use crate::{header::NdefHeader, ndef_type::NdefType, payload::NdefPayload};

    fn owned_stream(bytes: Vec<u8>) -> Stream<'static> {
        let bytes = Box::leak(bytes.into_boxed_slice());
        Stream::new(Bytes::new(bytes))
    }

    fn parse_ndef_message(input: &mut Stream<'_>) -> ModalResult<Vec<NdefRecord>> {
        let info = parse_message_info.parse_next(input)?;
        parse_ndef_records(input, &info)
    }

    static EXPORT: LazyLock<Stream<'static>> = LazyLock::new(|| {
        let file_contents = include_bytes!("../test/data/export_bytes.txt");
        let file_string = String::from_utf8(file_contents.to_vec()).unwrap();

        let bytes: Vec<u8> =
            file_string.split(',').map(str::trim).map(|s| s.parse::<u8>().unwrap()).collect();

        owned_stream(bytes)
    });

    static DESCRIPTOR: LazyLock<Stream<'static>> = LazyLock::new(|| {
        let file_contents = include_bytes!("../test/data/descriptor_bytes.txt");
        let file_string = String::from_utf8(file_contents.to_vec()).unwrap();

        let bytes: Vec<u8> =
            file_string.split(',').map(str::trim).map(|s| s.parse::<u8>().unwrap()).collect();

        owned_stream(bytes)
    });

    static SEED_WORDS_BYTES: LazyLock<Stream<'static>> = LazyLock::new(|| {
        let file_contents = include_bytes!("../test/data/seed_words_bytes.txt");
        let file_string = String::from_utf8(file_contents.to_vec()).unwrap();

        let bytes: Vec<u8> =
            file_string.split(',').map(str::trim).map(|s| s.parse::<u8>().unwrap()).collect();

        owned_stream(bytes)
    });

    fn export_bytes() -> Stream<'static> {
        let mut data = *EXPORT;
        let _payload_length = parse_message_info(&mut data).unwrap();
        data
    }

    fn descriptor_bytes() -> Stream<'static> {
        let mut data = *DESCRIPTOR;
        let _payload_length = parse_message_info(&mut data).unwrap();
        data
    }

    #[test]
    fn known_header_parse() {
        let mut header_bytes = owned_stream(vec![0xD1, 0x01, 0x0D, 0x55, 0x02]);
        let header: NdefHeader = parse_header(&mut header_bytes).unwrap();

        assert!(header.message_begin);
        assert!(header.message_end);
        assert!(!header.chunked);
        assert!(header.short_record);
        assert!(!header.has_id_length);
        assert_eq!(header.type_name_format, NdefType::WellKnown);
        assert_eq!(header.type_length, 1);
        assert_eq!(header.payload_length, 13);
    }

    #[test]
    fn test_header_parsing_with_complete_data() {
        // export
        let export = &EXPORT[0..3043];
        let mut data = super::stream::new(export);

        let message_info = parse_message_info(&mut data).unwrap();
        assert_eq!(message_info.full_message_length, 3043);

        assert_eq!(export.len(), message_info.full_message_length as usize);

        let header = parse_header(&mut data).unwrap();
        assert!(header.message_begin);
        assert!(header.message_end);
        assert!(!header.chunked);
        assert!(!header.short_record);
        assert!(!header.has_id_length);
        assert_eq!(header.type_name_format, NdefType::Mime);
        assert_eq!(header.type_length, 16);
        assert_eq!(header.payload_length, 3009);

        // descriptor
        let mut data = *DESCRIPTOR;
        let message_info = parse_message_info(&mut data).unwrap();
        assert_eq!(message_info.full_message_length, 171);

        let header = parse_header(&mut data).unwrap();
        assert!(header.message_begin);
        assert!(header.message_end);
        assert!(!header.chunked);
        assert!(header.short_record);
        assert!(!header.has_id_length);
        assert_eq!(header.type_name_format, NdefType::WellKnown);
        assert_eq!(header.type_length, 1);
        assert_eq!(header.payload_length, 157)
    }

    #[test]
    fn test_header_parsing_with_incomplete_data() {
        let data = descriptor_bytes();
        let header = parse_header(&mut super::stream::new(&data[0..6])).unwrap();

        assert!(header.message_end);
        assert!(header.message_begin);
        assert!(header.message_end);
        assert!(!header.chunked);
        assert!(header.short_record);
        assert!(!header.has_id_length);
        assert_eq!(header.type_name_format, NdefType::WellKnown);
        assert_eq!(header.type_length, 1);
        assert_eq!(header.payload_length, 157)
    }

    #[test]
    fn parse_type_with_complete_data() {
        // export
        let mut data = export_bytes();
        let header = parse_header(&mut data).unwrap();
        let type_ = parse_type(&mut data, header.type_length).unwrap();
        let type_string = String::from_utf8(type_).unwrap();
        assert_eq!(type_string, "application/json");

        // descriptor
        let mut data = descriptor_bytes();
        let header = parse_header(&mut data).unwrap();
        let type_ = parse_type(&mut data, header.type_length).unwrap();
        let type_string = String::from_utf8(type_).unwrap();
        assert_eq!(type_string, "T");
    }
    //
    #[test]
    fn parse_payload_with_complete_data_descriptor() {
        // let record_1
        let mut data = descriptor_bytes();
        let data = &mut data;

        let header = parse_header(data).unwrap();
        let type_ = parse_type(data, header.type_length).unwrap();
        let id = parse_id(data, header.id_length).unwrap();
        let payload = parse_payload(data, header.payload_length, &type_).unwrap();

        let type_string = String::from_utf8(type_).unwrap();
        assert_eq!(type_string, "T".to_string());
        assert_eq!(id, None);

        let NdefPayload::Text(payload_string) = payload else { panic!("payload is not text") };

        let descriptor_string =
            std::fs::read_to_string("test/data/descriptor.txt").unwrap().trim().to_string();

        assert_eq!(payload_string.text, descriptor_string);
    }

    #[test]
    fn parse_payload_with_complete_data_export() {
        let mut data = export_bytes();
        let data = &mut data;

        let header = parse_header(data).unwrap();
        let type_ = parse_type(data, header.type_length).unwrap();
        let _id = parse_id(data, header.id_length).unwrap();
        let payload = parse_payload(data, header.payload_length, &type_).unwrap();

        let NdefPayload::Data(payload) = payload else { panic!("payload is not data") };

        let payload_string = String::from_utf8(payload).unwrap();
        let export_string = std::fs::read_to_string("test/data/export.json").unwrap();

        let payload_json = serde_json::from_str::<serde_json::Value>(&payload_string).unwrap();
        let export_json = serde_json::from_str::<serde_json::Value>(&export_string).unwrap();

        assert_eq!(payload_json, export_json);
    }

    #[test]
    fn verify_parsing_keeps_track_of_bytes_left_over() {
        let mut export = *EXPORT;
        let export_len = export.len();
        let _message = parse_ndef_message(&mut export).unwrap();

        assert_ne!(export.len(), export_len);
        assert!(export_len > export.len());
    }

    #[test]
    fn test_getting_entire_ndef_message_export() {
        let mut export = *EXPORT;
        let message = parse_ndef_message(&mut export).unwrap();
        assert_eq!(message.len(), 1);

        let record = &message[0];
        assert_eq!(record.type_, b"application/json");

        let NdefPayload::Data(payload) = &record.payload else { panic!("payload is not data") };

        let export_string = std::fs::read_to_string("test/data/export.json").unwrap();
        let export_json = serde_json::from_str::<serde_json::Value>(&export_string).unwrap();

        assert_eq!(serde_json::from_slice::<serde_json::Value>(payload).unwrap(), export_json);
    }

    #[test]
    fn test_getting_entire_ndef_message_descriptor() {
        let mut descriptor = *DESCRIPTOR;
        let message = parse_ndef_message(&mut descriptor).unwrap();

        assert_eq!(message.len(), 1);

        let record = &message[0];
        assert_eq!(record.type_, b"T");

        let known_descriptor_string =
            std::fs::read_to_string("test/data/descriptor.txt").unwrap().trim().to_string();

        let NdefPayload::Text(payload_string) = &record.payload else {
            panic!("payload is not text")
        };

        assert_eq!(payload_string.text, known_descriptor_string);
    }

    #[test]
    fn test_partial_parsing() {
        let original_length = EXPORT.len();
        let mut export = owned_stream((*EXPORT)[..100].to_vec());
        let message = parse_ndef_message(&mut export);

        assert!(message.is_err());
        assert!(matches!(message, Err(ErrMode::Incomplete(Needed::Size(_)))));

        if let Err(ErrMode::Incomplete(needed)) = message {
            assert_eq!(needed, Needed::new(original_length - 101));
        }
    }

    #[test]
    fn test_parse_partial_in_chunks() {
        let mut data = Vec::new();
        let mut chunks_processed = 0;

        EXPORT.chunks(100).for_each(|chunk| {
            let mut chunk_data = std::mem::take(&mut data);
            chunk_data.extend_from_slice(chunk);

            let mut stream = Stream::new(Bytes::new(&chunk_data));

            match parse_ndef_message(&mut stream) {
                Ok(message) => {
                    assert_eq!(message.len(), 1)
                }

                Err(e) if e.is_incomplete() => {
                    chunks_processed += 1;
                    data = chunk_data;
                }

                Err(e) => panic!("unexpected error: {e}"),
            };
        });

        assert_eq!(chunks_processed, 30);
    }

    #[test]
    fn test_message_info_payload_length_accuracy() {
        // seed
        let mut data = *SEED_WORDS_BYTES;
        let info = parse_message_info(&mut data).unwrap();
        let payload_length = info.full_message_length as usize;

        let export_vec = SEED_WORDS_BYTES.to_vec();
        let mut data_trunc = stream::new(&export_vec[..payload_length]);
        let info = parse_message_info(&mut data_trunc).unwrap();
        let parsed = parse_ndef_records(&mut data_trunc, &info);
        assert!(parsed.is_ok());

        // export
        let mut data = *EXPORT;
        let info = parse_message_info(&mut data).unwrap();
        let payload_length = info.full_message_length as usize;

        let export_vec = EXPORT.to_vec();
        let mut data_trunc = stream::new(&export_vec[..payload_length]);
        let info = parse_message_info(&mut data_trunc).unwrap();
        let parsed = parse_ndef_records(&mut data_trunc, &info);
        assert!(parsed.is_ok());

        // descriptor
        let mut data = *DESCRIPTOR;
        let info = parse_message_info(&mut data).unwrap();
        let payload_length = info.full_message_length as usize;

        let export_vec = DESCRIPTOR.to_vec();
        let mut data_trunc = stream::new(&export_vec[..payload_length]);
        let info = parse_message_info(&mut data_trunc).unwrap();
        let parsed = parse_ndef_records(&mut data_trunc, &info);
        assert!(parsed.is_ok());
    }

    #[test]
    fn rejects_empty_uri_payload_and_allows_prefix_only_uri() {
        // short well-known URI record ("U") with payload_length == 0
        let mut empty_uri = owned_stream(vec![0xD1, 0x01, 0x00, b'U', 0x01]);
        assert!(matches!(parse_ndef_record(&mut empty_uri), Err(ErrMode::Cut(_))));

        // minimal valid URI record with payload_length == 1 (prefix code 0x04 = "https://")
        let mut prefix_only = owned_stream(vec![0xD1, 0x01, 0x01, b'U', 0x04]);
        let record = parse_ndef_record(&mut prefix_only).unwrap();
        assert_eq!(record.payload, NdefPayload::Uri("https://".to_string()));
    }

    #[test]
    fn rejects_truncated_text_payload_and_allows_empty_text() {
        // short well-known Text record ("T") with payload_length == 0
        let mut empty_payload = owned_stream(vec![0xD1, 0x01, 0x00, b'T', 0x00]);
        assert!(matches!(parse_ndef_record(&mut empty_payload), Err(ErrMode::Cut(_))));

        // status byte claims 5-byte language code, but payload_length is only 2
        let mut short_payload =
            owned_stream(vec![0xD1, 0x01, 0x02, b'T', 0x05, b'e', b'n', b'-', b'U', b'S']);
        assert!(matches!(parse_ndef_record(&mut short_payload), Err(ErrMode::Cut(_))));

        // valid boundary: payload_length == language_code_length + 1 (empty text)
        let mut empty_text = owned_stream(vec![0xD1, 0x01, 0x03, b'T', 0x02, b'e', b'n']);
        let record = parse_ndef_record(&mut empty_text).unwrap();
        assert_eq!(
            record.payload,
            NdefPayload::Text(TextPayload {
                format: TextPayloadFormat::Utf8,
                language: "en".to_string(),
                text: String::new(),
            })
        );
    }

    #[test]
    fn rejects_overflowing_message_info_and_accepts_u16_max_boundary() {
        // 65524 + 12 overflows u16
        let mut overflow = vec![226, 67, 0, 1, 0, 0, 4, 0, 3, 255];
        overflow.extend_from_slice(&65524u16.to_be_bytes());
        assert!(matches!(parse_message_info(&mut stream::new(&overflow)), Err(ErrMode::Cut(_))));

        // 65523 + 12 == u16::MAX fits
        let mut max_valid = vec![226, 67, 0, 1, 0, 0, 4, 0, 3, 255];
        max_valid.extend_from_slice(&65523u16.to_be_bytes());
        let info = parse_message_info(&mut stream::new(&max_valid)).unwrap();
        assert_eq!(info.payload_length, 65523);
        assert_eq!(info.full_message_length, u16::MAX);

        // non-canonical 3-byte encoding for 0 still accounts for the 12-byte header
        let non_canonical = vec![226, 67, 0, 1, 0, 0, 4, 0, 3, 255, 0, 0];
        let info = parse_message_info(&mut stream::new(&non_canonical)).unwrap();
        assert_eq!(info.payload_length, 0);
        assert_eq!(info.full_message_length, 12);
    }

    #[test]
    fn parses_every_record_header_size() {
        let payload = [1, 2, 3];
        let cases: [(&[u8], &[u8], usize); 4] = [
            (&[0xD2, 1, 3], b"X", 3),
            (&[0xDA, 1, 3, 2], b"Xid", 4),
            (&[0xC2, 1, 0, 0, 0, 3], b"X", 6),
            (&[0xCA, 1, 0, 0, 0, 3, 2], b"Xid", 7),
        ];

        for (header, fields, header_size) in cases {
            assert_eq!(header.len(), header_size);
            let bytes = [header, fields, &payload, &[0xFE]].concat();
            let mut input = stream::new(&bytes);
            let record = parse_ndef_record(&mut input).unwrap();

            assert_eq!(input.len(), 1, "header of {header_size}");
            assert_eq!(record.type_, b"X");
            assert_eq!(record.id.as_deref(), (fields.len() == 3).then_some(b"id".as_slice()));
            assert_eq!(record.payload, NdefPayload::Data(payload.to_vec()));
        }
    }

    #[test]
    fn stops_at_the_record_that_fills_the_message() {
        let record = [0xD2, 1, 1, b'X', 7];
        let bytes = record.repeat(3);

        for (payload_length, count) in [(1, 1), (5, 1), (6, 2), (10, 2), (11, 3), (15, 3)] {
            let info = MessageInfo::try_new(payload_length, 10).unwrap();
            let mut input = stream::new(&bytes);
            let records = parse_ndef_records(&mut input, &info).unwrap();

            assert_eq!(records.len(), count, "payload of {payload_length}");
            assert_eq!(input.len(), bytes.len() - count * record.len());
        }

        let info = MessageInfo::try_new(16, 10).unwrap();
        let result = parse_ndef_records(&mut stream::new(&bytes), &info);
        assert!(matches!(result, Err(ErrMode::Incomplete(Needed::Size(_)))), "{result:?}");
    }

    #[test]
    fn counts_the_missing_payload_bytes_at_the_largest_lengths() {
        // the declared payload minus the bytes present
        let cases: [(&[u8], usize); 3] = [
            (&[0xC1, 1, 0xFF, 0xFF, 0xFF, 0xFF, b'U', 4], u32::MAX as usize - 1),
            (&[0xC1, 1, 0xFF, 0xFF, 0xFF, 0xFF, b'T', 2, b'e', b'n'], u32::MAX as usize - 3),
            (&[0xC2, 1, 0xFF, 0xFF, 0xFF, 0xFF, b'X', 0], u32::MAX as usize - 1),
        ];

        for (bytes, missing) in cases {
            let error = parse_ndef_record(&mut stream::new(bytes)).unwrap_err();
            assert_eq!(error, ErrMode::Incomplete(Needed::new(missing)));
        }
    }

    #[test]
    fn utf16_text_follows_its_byte_order_mark() {
        // short well-known text record: UTF-16 flag, language "en", then the text bytes
        let text_record = |text: &[u8]| {
            let mut bytes = vec![0xD1, 1, 3 + text.len() as u8, b'T', 0x82, b'e', b'n'];
            bytes.extend_from_slice(text);
            bytes
        };

        let cases: [(&[u8], &str); 3] = [
            (&[0xFF, 0xFE, b'h', 0, b'i', 0], "hi"),
            (&[0xFE, 0xFF, 0, b'h', 0, b'i'], "hi"),
            (&[0, b'h', 0, b'i'], "hi"),
        ];

        for (text, expected) in cases {
            let bytes = text_record(text);
            let record = parse_ndef_record(&mut stream::new(&bytes)).unwrap();
            let NdefPayload::Text(payload) = record.payload else { panic!("payload is not text") };

            assert_eq!(payload.format, TextPayloadFormat::Utf16);
            assert_eq!(payload.language, "en");
            assert_eq!(payload.text, expected, "text bytes {text:02x?}");
        }
    }
}
