//! Display order for standard BBQr exports
use bbqr::{
    encode::Encoding,
    file_type::FileType,
    qr::Version,
    split::{Split, SplitError, SplitOptions},
};

use crate::confirm::QrDensity;

/// Immutable BBQr parts indexed by display tick, not receiver progress
#[derive(Debug, uniffi::Object)]
pub struct BbqrAnimation {
    order: Order,
}

#[derive(Debug)]
enum Order {
    Static(String),
    Fixed(Vec<String>),
    Alternating { parts: Vec<String>, second_pass: Vec<u8> },
}

impl BbqrAnimation {
    /// Encode a serialized PSBT at the selected density
    pub fn from_psbt(bytes: &[u8], density: &QrDensity) -> Result<Self, SplitError> {
        Self::split(bytes, FileType::Psbt, density)
    }

    /// Encode UTF-8 labels or public descriptors at the selected density
    pub fn from_text(text: &str, density: &QrDensity) -> Result<Self, SplitError> {
        Self::split(text.as_bytes(), FileType::UnicodeText, density)
    }

    fn split(bytes: &[u8], file_type: FileType, density: &QrDensity) -> Result<Self, SplitError> {
        let options = SplitOptions {
            encoding: Encoding::Zlib,
            min_split_number: 1,
            max_split_number: 100,
            min_version: Version::V01,
            max_version: Version::try_from(density.bbqr_max_version())
                .map_err(|_| SplitError::InvalidVersionRange)?,
        };

        Self::from_parts(Split::try_from_data(bytes, file_type, options)?.parts)
    }

    fn from_parts(mut parts: Vec<String>) -> Result<Self, SplitError> {
        let order = match parts.len() {
            0 => return Err(SplitError::Empty),
            1 => Order::Static(parts.pop().ok_or(SplitError::Empty)?),
            2..=10 => Order::Fixed(parts),
            11..=100 => Order::Alternating { second_pass: second_pass(parts.len() as u8), parts },

            _ => return Err(SplitError::CannotFit),
        };

        Ok(Self { order })
    }
}

// moving each part by one (even counts) or two or four (odd counts) gives
// coprime repeat gaps, so one periodic miss cannot hide it indefinitely
fn second_pass(count: u8) -> Vec<u8> {
    if count.is_multiple_of(2) {
        return (0..count).map(|i| i ^ 1).collect();
    }

    let mut order: Vec<_> = (0..count).collect();

    for lane in 0..2 {
        let mut i = lane;
        while i + 2 < order.len() {
            order.swap(i, i + 2);

            // rotate the last triple instead of leaving a fixed point
            if i + 4 < order.len() && i + 6 >= order.len() {
                order.swap(i + 2, i + 4);
                break;
            }

            i += 4;
        }
    }

    order
}

#[uniffi::export]
impl BbqrAnimation {
    /// Number of distinct parts in each pass
    pub fn sequence_count(&self) -> u32 {
        match &self.order {
            Order::Static(_) => 1,
            Order::Fixed(parts) | Order::Alternating { parts, .. } => parts.len() as u32,
        }
    }

    /// Original BBQr string to display at the given zero-based tick
    pub fn frame(&self, index: u32) -> String {
        let slot = self.pass_position(index) as usize;

        match &self.order {
            Order::Static(part) => part.clone(),
            Order::Fixed(parts) => parts[slot].clone(),
            Order::Alternating { parts, second_pass } => {
                let part = if (index / self.sequence_count()) % 2 == 1 {
                    usize::from(second_pass[slot])
                } else {
                    slot
                };

                parts[part].clone()
            }
        }
    }

    /// Zero-based display position within a pass, independent of the header index
    pub fn pass_position(&self, index: u32) -> u32 {
        index % self.sequence_count()
    }
}

#[cfg(test)]
mod tests;
