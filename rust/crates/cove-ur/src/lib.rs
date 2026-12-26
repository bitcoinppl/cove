pub mod cbor;
pub mod coin_info;
pub mod crypto_account;
pub mod crypto_hdkey;
pub mod crypto_output;
pub mod crypto_psbt;
pub mod crypto_seed;
pub mod error;
pub mod fountain;
pub mod keypath;
pub mod registry;
pub mod ur;

pub use coin_info::CryptoCoinInfo;
pub use crypto_account::{CryptoAccount, OutputDescriptor};
pub use crypto_hdkey::CryptoHdkey;
pub use crypto_output::CryptoOutput;
pub use crypto_psbt::CryptoPsbt;
pub use crypto_seed::CryptoSeed;
pub use error::{Result, UrError};
pub use fountain::UrFountain;
pub use keypath::CryptoKeypath;
pub use ur::Ur;

// UniFFI scaffolding
uniffi::setup_scaffolding!();
