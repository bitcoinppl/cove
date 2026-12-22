//! Decoy and wipe data PINs as the database saves them
//!
//! A saved value is read into a [`SavedPin`] once, at the settings table, so nothing downstream
//! compares raw text or can take a verifier for a PIN

use argon2::{Algorithm, password_hash::PasswordHash};

use super::{AuthError, AuthPin, Result};

/// A PIN that does something other than open the main wallets
#[derive(Debug, Clone, Copy, PartialEq, Eq, derive_more::Display)]
pub(crate) enum TrickPin {
    #[display("decoy")]
    Decoy,
    #[display("wipe data")]
    WipeData,
}

impl TrickPin {
    pub(crate) const ALL: [Self; 2] = [Self::Decoy, Self::WipeData];
}

/// A one-way verifier of a PIN, the only form a trick PIN is written in
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PinHash(String);

impl PinHash {
    /// Hashes `pin` under a fresh salt, the same way as the app PIN
    pub(crate) fn new(pin: &str) -> Result<Self> {
        if pin.is_empty() {
            return Err(AuthError::HashError("a PIN can't be empty".into()));
        }

        AuthPin::new().hash(pin.to_string()).map(Self)
    }

    fn parse(value: &str) -> Option<Self> {
        let hash = PasswordHash::new(value).ok()?;
        let is_complete = hash.algorithm == Algorithm::Argon2id.ident()
            && hash.salt.is_some()
            && hash.hash.is_some();

        is_complete.then(|| Self(value.to_string()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// A PIN an older build saved as typed
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PlainPin(String);

impl PlainPin {
    fn parse(value: &str) -> Option<Self> {
        // the PIN pads only ever had digit keys
        let is_pin = !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());

        is_pin.then(|| Self(value.to_string()))
    }

    pub(crate) fn hash(&self) -> Result<PinHash> {
        PinHash::new(&self.0)
    }
}

/// A trick PIN that is set, in the form the database holds it
///
/// It has no `Debug`, so a PIN or its verifier can't reach a log
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum SavedPin {
    Hashed(PinHash),
    /// Saved by an older build and not replaced by a verifier yet
    Plain(PlainPin),
    /// Neither a verifier nor a PIN. The setting still counts as on, but no PIN matches it
    Damaged,
}

impl SavedPin {
    /// Reads a saved value, none when no PIN is set
    pub(crate) fn parse(value: &str) -> Option<Self> {
        if value.is_empty() {
            return None;
        }

        let saved = PinHash::parse(value)
            .map(Self::Hashed)
            .or_else(|| PlainPin::parse(value).map(Self::Plain))
            .unwrap_or(Self::Damaged);

        Some(saved)
    }

    /// Whether `pin` is this PIN, an error when that can't be told
    pub(crate) fn matches(&self, pin: &str) -> Result<bool> {
        match self {
            Self::Hashed(hash) => AuthPin::new().matches_hash(pin, hash.as_str()),
            Self::Plain(plain) => Ok(plain.0 == pin),
            Self::Damaged => {
                Err(AuthError::ParseHashedPinError("the saved value is damaged".into()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hash_verifies_only_its_pin_and_is_never_a_pin_itself() {
        let hash = PinHash::new("123456").unwrap();
        let saved = SavedPin::parse(hash.as_str()).expect("a PIN is set");

        assert!(matches!(&saved, SavedPin::Hashed(parsed) if *parsed == hash));
        assert_eq!(saved.matches("123456"), Ok(true));
        for wrong in ["123457", "12345", "", hash.as_str()] {
            assert_eq!(saved.matches(wrong), Ok(false));
        }

        assert!(PinHash::new("123456").unwrap() != hash, "each PIN gets its own salt");
        assert!(PinHash::new("").is_err());
    }

    #[test]
    fn an_older_builds_pin_is_plain_and_hashes_to_the_same_answers() {
        let Some(SavedPin::Plain(plain)) = SavedPin::parse("012345") else {
            panic!("digits are a PIN an older build saved");
        };
        let hashed = SavedPin::Hashed(plain.hash().unwrap());

        for (typed, matches) in [("012345", true), ("12345", false), ("543210", false)] {
            assert_eq!(SavedPin::Plain(plain.clone()).matches(typed), Ok(matches));
            assert_eq!(hashed.matches(typed), Ok(matches));
        }
    }

    #[test]
    fn anything_else_is_damaged_unless_it_is_empty() {
        assert!(SavedPin::parse("").is_none());

        let hash = PinHash::new("123456").unwrap();
        let hash = hash.as_str();
        let without_output = &hash[..hash.rfind('$').unwrap()];
        let without_salt = &without_output[..without_output.rfind('$').unwrap()];
        let another_algorithm = hash.replace("argon2id", "argon2i");

        for value in [
            without_output,
            without_salt,
            &another_algorithm,
            &hash[1..],
            "$argon2id$",
            "12 456",
            "12345a",
            "１２３４５６",
        ] {
            let saved = SavedPin::parse(value).expect("a damaged PIN is still set");
            assert!(matches!(saved, SavedPin::Damaged), "{value}");
            for typed in ["123456", value, ""] {
                assert!(saved.matches(typed).is_err(), "{value} answered {typed:?}");
            }
        }
    }
}
