pub mod amount;
pub mod client;
pub mod historical;

use serde::{Deserialize, Serialize};
use strum::IntoEnumIterator as _;

pub type FiatAmount = amount::FiatAmount;

#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    uniffi::Enum,
    Serialize,
    Deserialize,
    strum::EnumIter,
    strum::Display,
    strum::IntoStaticStr,
    strum::EnumString,
)]
#[strum(serialize_all = "UPPERCASE", parse_err_ty = String, parse_err_fn = unknown_currency)]
#[serde(rename_all = "UPPERCASE")]
#[uniffi::export(Display)]
pub enum FiatCurrency {
    #[default]
    Usd,
    Cad,
    Aud,
    Eur,
    Gbp,
    Chf,
    Jpy,
}

impl FiatCurrency {
    pub const fn all_symbols() -> &'static [&'static str] {
        &["$", "€", "£", "¥"]
    }

    pub fn is_symbol(symbol: &str) -> bool {
        Self::all_symbols().contains(&symbol)
    }

    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Usd | Self::Cad | Self::Aud => "$",
            Self::Eur => "€",
            Self::Gbp => "£",
            Self::Jpy => "¥",
            Self::Chf => "",
        }
    }

    pub const fn emoji(self) -> &'static str {
        match self {
            Self::Usd => "🇺🇸",
            Self::Cad => "🇨🇦",
            Self::Aud => "🇦🇺",
            Self::Eur => "🇪🇺",
            Self::Gbp => "🇬🇧",
            Self::Chf => "🇨🇭",
            Self::Jpy => "🇯🇵",
        }
    }

    pub const fn suffix(self) -> &'static str {
        match self {
            Self::Cad => "CAD",
            Self::Aud => "AUD",
            Self::Chf => "CHF",
            Self::Usd | Self::Eur | Self::Gbp | Self::Jpy => "",
        }
    }
}

fn unknown_currency(s: &str) -> String {
    format!("unknown fiat currency: {s}")
}

impl TryFrom<String> for FiatCurrency {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.to_ascii_uppercase().parse()
    }
}

#[uniffi::export]
impl FiatCurrency {
    #[uniffi::method(name = "emojiString")]
    fn ffi_emoji_string(&self) -> String {
        self.emoji().to_string()
    }
}

#[uniffi::export]
fn all_fiat_currencies() -> Vec<FiatCurrency> {
    FiatCurrency::iter().collect()
}
