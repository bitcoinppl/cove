pub(crate) mod trick_pin;

use argon2::{
    Algorithm, Argon2, Params,
    password_hash::{
        self, PasswordHash, PasswordHasher, PasswordVerifier, SaltString, rand_core::OsRng,
    },
};
use cove_util::ResultExt as _;
use derive_more::{Display, FromStr};
use serde::{Deserialize, Serialize};
use tracing::{error, warn};

use crate::database;

use self::database::Database;

#[derive(
    Debug,
    Copy,
    Clone,
    Hash,
    Eq,
    PartialEq,
    uniffi::Enum,
    Serialize,
    Deserialize,
    Default,
    Display,
    FromStr,
)]
pub enum AuthType {
    Pin,
    Biometric,
    Both,

    #[default]
    None,
}

type Result<T, E = AuthError> = std::result::Result<T, E>;

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Error, thiserror::Error)]
#[uniffi::export(Display)]
pub enum AuthError {
    #[error("Unable to save PIN to database: {0}")]
    DatabaseSaveError(database::Error),

    #[error("Unable to get PIN from database: {0}")]
    DatabaseGetError(database::Error),

    #[error("Unable to hash pin {0}")]
    HashError(String),

    #[error("Unable to parse hashed pin {0}")]
    ParseHashedPinError(String),

    #[error("Verification failed {0}")]
    VerificationFailed(String),
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, uniffi::Object)]
pub struct AuthPin;

impl AuthPin {
    pub fn set(&self, pin: String) -> Result<()> {
        let hashed = self.hash(pin)?;

        Database::global()
            .global_config
            .set_hashed_pin_code(hashed)
            .map_err(AuthError::DatabaseSaveError)
    }

    pub fn hash(&self, pin: String) -> Result<String> {
        #[cfg(test)]
        test_support::fail_hash_when_asked()?;

        let salt = SaltString::generate(&mut OsRng);
        let argon2 = Argon2::default();

        let pin_hash = argon2
            .hash_password(pin.as_bytes(), &salt)
            .map_err_prefix("unable to hash pin", AuthError::HashError)?
            .to_string();

        Ok(pin_hash)
    }

    pub fn delete(&self) -> Result<()> {
        Database::global()
            .global_config
            .delete_hashed_pin_code()
            .map_err(AuthError::DatabaseSaveError)
    }

    /// Return whether `pin` matches the stored hash
    ///
    /// Logs never include the PIN, its hash or its salt
    pub fn check(&self, pin: &str) -> bool {
        // a read failure or missing hash must not look like a wrong PIN in the logs
        self.matches(pin).unwrap_or_else(|error| {
            error!("PIN check failed before comparing the PIN: {error}");
            false
        })
    }

    /// Whether `pin` is the app PIN, an error when that can't be told
    ///
    /// No PIN matches while none is saved
    pub(crate) fn matches(&self, pin: &str) -> Result<bool> {
        let hashed_pin = Database::global()
            .global_config
            .hashed_pin_code()
            .map_err(AuthError::DatabaseGetError)?;

        if hashed_pin.is_empty() {
            warn!("PIN check ran with no stored PIN hash");
            return Ok(false);
        }

        self.matches_hash(pin, &hashed_pin)
    }

    pub(crate) fn matches_hash(&self, pin: &str, hashed_pin: &str) -> Result<bool> {
        match self.verify(pin, hashed_pin) {
            Ok(()) => Ok(true),
            Err(AuthError::VerificationFailed(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn verify(&self, pin: &str, hashed_pin: &str) -> Result<()> {
        #[cfg(test)]
        test_support::count_verification();

        let argon2 = Argon2::default();

        let parsed_hash = parse_hash(hashed_pin)?;

        argon2.verify_password(pin.as_bytes(), &parsed_hash).map_err(|error| match error {
            password_hash::Error::Password => AuthError::VerificationFailed(error.to_string()),
            error => AuthError::HashError(format!("to check it: {error}")),
        })
    }
}

/// Parses a saved hash, refusing one that isn't the complete Argon2id hash [`AuthPin::hash`] makes
///
/// A hash cut short can still parse, but no PIN verifies against it, so it would pass for the hash
/// of some other PIN
pub(crate) fn parse_hash(hashed_pin: &str) -> Result<PasswordHash<'_>> {
    let hash = PasswordHash::new(hashed_pin).map_err(|error| {
        AuthError::ParseHashedPinError(format!("unable to parse hashed pin: {error}"))
    })?;

    let has_output = hash.hash.is_some_and(|output| output.len() == Params::DEFAULT_OUTPUT_LEN);
    if hash.algorithm != Algorithm::Argon2id.ident() || hash.salt.is_none() || !has_output {
        return Err(AuthError::ParseHashedPinError("the hashed pin is incomplete".into()));
    }

    Ok(hash)
}

#[uniffi::export]
impl AuthPin {
    #[uniffi::constructor]
    pub const fn new() -> Self {
        Self {}
    }

    #[uniffi::method(name = "check")]
    pub fn _check(&self, pin: String) -> bool {
        self.check(&pin)
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::cell::Cell;

    use super::{AuthError, Result};

    thread_local! {
        static VERIFICATIONS: Cell<usize> = const { Cell::new(0) };
        static HASHES_FAIL: Cell<bool> = const { Cell::new(false) };
    }

    pub(crate) fn count_verification() {
        VERIFICATIONS.set(VERIFICATIONS.get() + 1);
    }

    /// How many PIN hashes `check` verifies on this thread
    pub(crate) fn verifications(check: impl FnOnce()) -> usize {
        VERIFICATIONS.set(0);
        check();
        VERIFICATIONS.get()
    }

    pub(crate) fn fail_hash_when_asked() -> Result<()> {
        if HASHES_FAIL.get() { Err(AuthError::HashError("injected".into())) } else { Ok(()) }
    }

    /// Runs `body` with every new PIN hash on this thread failing
    pub(crate) fn with_failing_hashes<T>(body: impl FnOnce() -> T) -> T {
        HASHES_FAIL.set(true);
        let result = body();
        HASHES_FAIL.set(false);

        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hash_pin() {
        let auth = AuthPin::new();
        let hashed = auth.hash("123456".to_string()).unwrap();
        assert!(hashed.starts_with("$argon2id"));
    }

    #[test]
    fn test_verify_pin() {
        let auth = AuthPin::new();
        let hashed = auth.hash("123456".to_string()).unwrap();
        let result = auth.verify("123456", &hashed);
        assert!(result.is_ok());
    }
}
