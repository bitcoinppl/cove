//! A QR frame fits at most 4,296 alphanumeric characters and its two base-36 digits
//! name at most 1,295 frames, so even the largest scan retains less than 6 MiB of input

use std::collections::BTreeMap;

use bbqr::{consts::HEADER_LENGTH, encode::Encoding, header::Header};
use cove_util::ResultExt as _;
use data_encoding::{BASE32_NOPAD, HEXUPPER};
use flate2::{Decompress, FlushDecompress, Status};
use zeroize::Zeroizing;

use super::{HapticFeedback, MultiQrError, ScanProgress, ScanResult, parse_bbqr_data};

const MAX_FRAME: usize = 4296;
const MAX_OUTPUT: usize = foundation_ur::fountain::decoder::DEFAULT_MAX_MESSAGE_LEN;

pub(crate) struct BbqrFrame<'a> {
    header: Header,
    index: usize,
    payload: &'a [u8],
}

impl<'a> BbqrFrame<'a> {
    pub(crate) fn parse(qr: &'a str) -> Result<Self, &'static str> {
        if qr.len() > MAX_FRAME || qr.len() <= HEADER_LENGTH || !qr.is_ascii() {
            return Err("Invalid BBQr frame size or encoding");
        }

        if !qr[4..HEADER_LENGTH].bytes().all(|b| b.is_ascii_digit() || b.is_ascii_uppercase()) {
            return Err("Invalid BBQr part count or index");
        }

        let header = Header::try_from_str(qr).map_err(|_| "Invalid BBQr header")?;
        let index =
            usize::from_str_radix(&qr[6..HEADER_LENGTH], 36).map_err(|_| "Invalid BBQr index")?;

        if index >= header.num_parts {
            return Err("BBQr index out of range");
        }

        Ok(Self { header, index, payload: &qr.as_bytes()[HEADER_LENGTH..] })
    }
}

struct Part(Zeroizing<Vec<u8>>);

pub(crate) struct BbqrInProgress {
    header: Header,
    parts: BTreeMap<usize, Part>,
}

impl BbqrInProgress {
    pub(crate) fn new(frame: &BbqrFrame<'_>) -> Self {
        Self { header: frame.header, parts: BTreeMap::new() }
    }

    pub(crate) fn scanned(&self) -> usize {
        self.parts.len()
    }

    pub(crate) fn scan(&mut self, frame: BbqrFrame<'_>) -> Result<ScanResult, MultiQrError> {
        if frame.header != self.header {
            return Err(MultiQrError::RecoverableFrame("BBQr headers differ".into()));
        }

        let encoding = match self.header.encoding {
            Encoding::Hex => HEXUPPER,
            Encoding::Base32 | Encoding::Zlib => BASE32_NOPAD,
        };
        let bytes = Zeroizing::new(
            encoding.decode(frame.payload).map_err_str(MultiQrError::RecoverableFrame)?,
        );
        let haptic = match self.parts.entry(frame.index) {
            std::collections::btree_map::Entry::Occupied(previous) => {
                if previous.get().0 != bytes {
                    return Err(MultiQrError::RecoverableFrame("BBQr parts differ".into()));
                }

                HapticFeedback::None
            }

            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(Part(bytes));
                HapticFeedback::Progress
            }
        };

        if self.scanned() < self.header.num_parts {
            let progress = ScanProgress::Bbqr {
                scanned: self.scanned() as u32,
                total: self.header.num_parts as u32,
            };

            return Ok(ScanResult::InProgress { progress, haptic });
        }

        // a bad final frame can be scanned again without replaying or cloning prior frames
        let result = self.finish();
        if result.is_err() {
            self.parts.remove(&frame.index);
        }

        result
    }

    fn finish(&self) -> Result<ScanResult, MultiQrError> {
        let mut bytes = Vec::with_capacity(self.parts.values().map(|part| part.0.len()).sum());
        for part in self.parts.values() {
            bytes.extend_from_slice(&part.0);
        }

        let payload = match self.header.encoding {
            Encoding::Zlib => inflate(&Zeroizing::new(bytes), MAX_OUTPUT)?,
            Encoding::Hex | Encoding::Base32 => bytes,
        };

        let data = parse_bbqr_data(payload, self.header.file_type)?;
        Ok(ScanResult::Complete { data, haptic: HapticFeedback::Success })
    }
}

fn inflate(input: &[u8], limit: usize) -> Result<Vec<u8>, MultiQrError> {
    // BBQr uses raw DEFLATE even though the encoding is named Zlib
    let mut decoder = Decompress::new(false);
    let mut output = Zeroizing::new(Vec::new());
    let mut chunk = Zeroizing::new([0_u8; 8192]);

    loop {
        let start = decoder.total_in() as usize;
        let status = decoder
            .decompress(&input[start..], &mut chunk[..], FlushDecompress::None)
            .map_err_str(MultiQrError::RecoverableFrame)?;
        let produced = decoder.total_out() as usize - output.len();

        if produced > limit - output.len() {
            return Err(MultiQrError::ParseError("BBQr payload too large".into()));
        }

        output.extend_from_slice(&chunk[..produced]);

        if status == Status::StreamEnd {
            return Ok(std::mem::take(&mut *output));
        }

        if produced == 0 && start == decoder.total_in() as usize {
            return Err(MultiQrError::RecoverableFrame("Incomplete BBQr payload".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use flate2::{Compression, write::DeflateEncoder};

    use super::*;

    #[test]
    fn output_limit_includes_the_last_byte() {
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(b"wallet").unwrap();
        let input = encoder.finish().unwrap();
        assert_eq!(inflate(&input, 6).unwrap(), b"wallet");
        assert!(matches!(inflate(&input, 5), Err(MultiQrError::ParseError(_))));
    }

    #[test]
    fn oversized_frames_do_not_advance_the_scan() {
        let frame = BbqrFrame::parse("B$HU020061").unwrap();
        let mut scan = BbqrInProgress::new(&frame);
        scan.scan(frame).unwrap();
        let oversized = format!("B$HU0201{}", "A".repeat(MAX_FRAME - HEADER_LENGTH + 1));
        assert!(BbqrFrame::parse(&oversized).is_err());
        assert_eq!(scan.scanned(), 1);
    }
}
