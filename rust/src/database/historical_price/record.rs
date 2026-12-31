use crate::fiat::historical::HistoricalPrice;

/// A space-efficient version of `HistoricalPrice` where only USD is required
/// and other currencies are optional to save space when they aren't available
#[derive(Debug, Copy, Clone, PartialEq, uniffi::Record)]
pub struct HistoricalPriceRecord {
    pub time: u64,
    pub usd: f32,
    pub eur: Option<f32>,
    pub gbp: Option<f32>,
    pub cad: Option<f32>,
    pub chf: Option<f32>,
    pub aud: Option<f32>,
    pub jpy: Option<f32>,
}

/// Error type for `HistoricalPriceRecord`
#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Error, thiserror::Error)]
#[uniffi::export(Display)]
pub enum HistoricalPriceRecordError {
    #[error("failed to convert bytes to HistoricalPriceRecord: {0}")]
    ConversionError(#[from] ByteReaderError),
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Error, thiserror::Error)]
#[uniffi::export(Display)]
pub enum ByteReaderError {
    #[error("buffer too small")]
    BufferTooSmall,
}

bitflags::bitflags! {
    #[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
    pub struct CurrencyFlag: u8 {
        const EUR = 1 << 0;
        const GBP = 1 << 1;
        const CAD = 1 << 2;
        const CHF = 1 << 3;
        const AUD = 1 << 4;
        const JPY = 1 << 5;
    }
}

pub type Error = HistoricalPriceRecordError;

impl From<HistoricalPrice> for HistoricalPriceRecord {
    fn from(price: HistoricalPrice) -> Self {
        Self {
            time: price.time,
            usd: price.usd,
            eur: positive_or_none(price.eur),
            gbp: positive_or_none(price.gbp),
            cad: positive_or_none(price.cad),
            chf: positive_or_none(price.chf),
            aud: positive_or_none(price.aud),
            jpy: positive_or_none(price.jpy),
        }
    }
}

impl From<HistoricalPriceRecord> for HistoricalPrice {
    fn from(record: HistoricalPriceRecord) -> Self {
        Self {
            time: record.time,
            usd: record.usd,
            eur: record.eur.unwrap_or(-1.0),
            gbp: record.gbp.unwrap_or(-1.0),
            cad: record.cad.unwrap_or(-1.0),
            chf: record.chf.unwrap_or(-1.0),
            aud: record.aud.unwrap_or(-1.0),
            jpy: record.jpy.unwrap_or(-1.0),
        }
    }
}

fn positive_or_none(value: f32) -> Option<f32> {
    if value >= 0.0 { Some(value) } else { None }
}

impl HistoricalPriceRecord {
    /// Convert from bytes
    pub fn try_from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let mut input = bytes;
        let [bits] = read(&mut input)?;
        let flags = CurrencyFlag::from_bits_truncate(bits);
        let time = u64::from_le_bytes(read(&mut input)?);
        let usd = f32::from_le_bytes(read(&mut input)?);
        let mut price = |flag| {
            flags.contains(flag).then(|| read(&mut input).map(f32::from_le_bytes)).transpose()
        };

        Ok(Self {
            time,
            usd,
            eur: price(CurrencyFlag::EUR)?,
            gbp: price(CurrencyFlag::GBP)?,
            cad: price(CurrencyFlag::CAD)?,
            chf: price(CurrencyFlag::CHF)?,
            aud: price(CurrencyFlag::AUD)?,
            jpy: price(CurrencyFlag::JPY)?,
        })
    }

    pub fn as_bytes(&self) -> Vec<u8> {
        let flags = CurrencyFlag::from(*self).bits();
        let mut bytes = Vec::with_capacity(13 + 4 * flags.count_ones() as usize);
        bytes.push(flags);
        bytes.extend_from_slice(&self.time.to_le_bytes());
        bytes.extend_from_slice(&self.usd.to_le_bytes());

        for price in
            [self.eur, self.gbp, self.cad, self.chf, self.aud, self.jpy].into_iter().flatten()
        {
            bytes.extend_from_slice(&price.to_le_bytes());
        }

        bytes
    }
}

fn read<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], ByteReaderError> {
    let (value, rest) = input.split_first_chunk().ok_or(ByteReaderError::BufferTooSmall)?;
    *input = rest;
    Ok(*value)
}

impl From<HistoricalPriceRecord> for CurrencyFlag {
    fn from(record: HistoricalPriceRecord) -> Self {
        let mut f = Self::empty();
        f.set(Self::EUR, record.eur.is_some());
        f.set(Self::GBP, record.gbp.is_some());
        f.set(Self::CAD, record.cad.is_some());
        f.set(Self::CHF, record.chf.is_some());
        f.set(Self::AUD, record.aud.is_some());
        f.set(Self::JPY, record.jpy.is_some());
        f
    }
}

impl redb::Value for HistoricalPriceRecord {
    type SelfType<'a> = Self;
    type AsBytes<'a> = Vec<u8>;

    fn fixed_width() -> Option<usize> {
        None
    }

    fn from_bytes<'a>(data: &'a [u8]) -> Self::SelfType<'a>
    where
        Self: 'a,
    {
        Self::try_from_bytes(data).unwrap()
    }

    fn as_bytes<'a, 'b: 'a>(value: &'a Self::SelfType<'b>) -> Self::AsBytes<'a>
    where
        Self: 'a + 'b,
    {
        value.as_bytes()
    }

    fn type_name() -> redb::TypeName {
        redb::TypeName::new(std::any::type_name::<Self>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_currency_combination_keeps_the_stored_byte_layout() {
        for bits in 0u8..64 {
            let record = HistoricalPriceRecord {
                time: 1745268220,
                usd: 1.0,
                eur: (bits & 1 != 0).then_some(1.1),
                gbp: (bits & 2 != 0).then_some(1.2),
                cad: (bits & 4 != 0).then_some(1.3),
                chf: (bits & 8 != 0).then_some(1.4),
                aud: (bits & 16 != 0).then_some(1.5),
                jpy: (bits & 32 != 0).then_some(1.6),
            };

            let mut legacy = vec![bits];
            legacy.extend(1745268220u64.to_le_bytes());
            legacy.extend(1.0f32.to_le_bytes());

            for (index, price) in [1.1f32, 1.2, 1.3, 1.4, 1.5, 1.6].into_iter().enumerate() {
                if bits & (1 << index) != 0 {
                    legacy.extend(price.to_le_bytes());
                }
            }

            assert_eq!(record.as_bytes(), legacy);
            assert_eq!(HistoricalPriceRecord::try_from_bytes(&legacy), Ok(record));

            for len in 0..legacy.len() {
                assert_eq!(
                    HistoricalPriceRecord::try_from_bytes(&legacy[..len]),
                    Err(ByteReaderError::BufferTooSmall.into())
                );
            }
        }
    }

    #[test]
    fn round_trip_random_records() {
        use rand::RngExt as _;

        let mut rng = rand::rng();

        for _ in 0..100 {
            let time = rng.random();
            let usd = rng.random_range(0.0..500_000.0);
            let mut price = || rng.random_bool(0.5).then(|| rng.random());
            let record = HistoricalPriceRecord {
                time,
                usd,
                eur: price(),
                gbp: price(),
                cad: price(),
                chf: price(),
                aud: price(),
                jpy: price(),
            };

            assert_eq!(HistoricalPriceRecord::try_from_bytes(&record.as_bytes()), Ok(record));
        }
    }
}
