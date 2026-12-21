use std::{
    fmt,
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
    time::Duration,
};

use cove_device::keychain::{Keychain, KeychainError};
use cove_util::json::JsonDecodeError;
use keyteleport::ReceiverSession;
use parking_lot::{Mutex, MutexGuard};
use rand::RngExt as _;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize as _, Zeroizing};

use crate::{
    database::Database, key_teleport::KeyTeleportReceiverPacket, network::Network,
    wallet::metadata::WalletMode,
};

use super::{KeyTeleportAlert, KeyTeleportReceiveState};
use cove_util::result_ext::ResultExt as _;

const RECEIVE_SESSION_TTL: Duration = Duration::from_secs(24 * 60 * 60);
static RECEIVE_SESSION_STORAGE_LOCK: Mutex<()> = Mutex::new(());

// bumped under the storage lock when a full wipe commits, so a manager created before the wipe
// cannot persist a new session from a receive action that was still queued when the wipe ran
static RECEIVE_SESSION_WIPE_EPOCH: AtomicU64 = AtomicU64::new(0);

// resets that deleted the session but have not committed or failed yet; frontends queue actions
// on their own threads, so an action can reach Rust mid-wipe and must not save a new key then
static RECEIVE_SESSION_RESETS_IN_PROGRESS: AtomicU32 = AtomicU32::new(0);

/// Receive session storage bound to the full-wipe epoch its manager was created in
#[derive(Debug)]
pub(crate) struct ReceiveSessionStore(u64);

/// A receive session reset that blocks session creation until it commits or is dropped
///
/// Committing marks every existing manager stale. Dropping without a commit means the wipe
/// failed, so existing managers can create sessions again
#[must_use = "dropping the reset without commit reopens receive sessions for existing managers"]
#[derive(Debug)]
pub(crate) struct ReceiveSessionReset(());

/// Why the stored receive session could not be loaded
#[derive(Debug)]
pub(crate) enum ReceiveSessionLoadError {
    /// The session could not be read or upgraded right now, for example while the device is
    /// locked, so the stored session may still be valid and must be kept for a later retry
    Unavailable(KeyTeleportAlert),

    /// The stored session is incomplete or cannot be decoded, so it can never be used
    Invalid(KeyTeleportAlert),
}

#[derive(Debug)]
pub(crate) enum LoadedReceiveSession {
    Active(ActiveReceiveSession),
    Expired(ReceiveSessionId),
}

#[derive(Debug)]
pub(crate) struct ActiveReceiveSession {
    pub(crate) id: ReceiveSessionId,
    receiver: ReceiverSession,
    pub(crate) created_at_secs: u64,
    pub(crate) network: Network,
    pub(crate) wallet_mode: WalletMode,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ReceiveSessionId(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReceiveScope {
    pub(crate) network: Network,
    pub(crate) wallet_mode: WalletMode,
}

pub(crate) struct AuthoritativeReceiveSession {
    session_id: ReceiveSessionId,
    _storage_guard: MutexGuard<'static, ()>,
}

#[derive(Serialize, Deserialize)]
struct PersistedReceiveSession {
    #[serde(default)]
    session_id: Option<String>,
    private_key_hex: String,
    created_at_secs: u64,
    network: Network,
    wallet_mode: WalletMode,
}

impl ReceiveSessionStore {
    pub(crate) fn current() -> Self {
        Self(RECEIVE_SESSION_WIPE_EPOCH.load(Ordering::Acquire))
    }

    /// Takes the storage lock for a store whose manager predates no committed wipe
    ///
    /// A manager from before the wipe can still have actions queued; letting them load or delete
    /// would touch the session a newer manager created, so every storage access checks the epoch
    fn lock_current(&self) -> Result<MutexGuard<'static, ()>, KeyTeleportAlert> {
        let storage_guard = RECEIVE_SESSION_STORAGE_LOCK.lock();
        if self.0 != RECEIVE_SESSION_WIPE_EPOCH.load(Ordering::Acquire) {
            return Err(receive_session_unavailable());
        }

        Ok(storage_guard)
    }

    pub(crate) fn create(&self) -> Result<ActiveReceiveSession, KeyTeleportAlert> {
        // check the reset state, generate, and save under one lock so a full wipe cannot land
        // between them and leave a private key in the keychain
        let _storage_guard = self.lock_current()?;
        if RECEIVE_SESSION_RESETS_IN_PROGRESS.load(Ordering::Acquire) > 0 {
            return Err(receive_session_unavailable());
        }

        let session = ActiveReceiveSession::new()?;
        Self::save_unlocked(&session)?;

        Ok(session)
    }

    pub(crate) fn load(&self) -> Result<Option<LoadedReceiveSession>, ReceiveSessionLoadError> {
        let _storage_guard = self.lock_current().map_err(ReceiveSessionLoadError::Unavailable)?;
        let Some(persisted) = load_receive_session_unlocked()? else {
            return Ok(None);
        };

        let session_id = persisted.session_id().map_err(ReceiveSessionLoadError::Invalid)?;
        if persisted.is_expired() {
            return Ok(Some(LoadedReceiveSession::Expired(session_id)));
        }

        ActiveReceiveSession::restore(&persisted)
            .map(LoadedReceiveSession::Active)
            .map(Some)
            .map_err(ReceiveSessionLoadError::Invalid)
    }

    fn save_unlocked(session: &ActiveReceiveSession) -> Result<(), KeyTeleportAlert> {
        let mut private_key = session.receiver.private_key_bytes();
        let persisted = PersistedReceiveSession {
            session_id: Some(session.id.0.clone()),
            private_key_hex: hex::encode(private_key),
            created_at_secs: session.created_at_secs,
            network: session.network,
            wallet_mode: session.wallet_mode,
        };

        private_key.zeroize();
        persisted.save_unlocked()
    }

    pub(crate) fn authoritative(
        &self,
        session: &ActiveReceiveSession,
    ) -> Result<AuthoritativeReceiveSession, KeyTeleportAlert> {
        let storage_guard = self.lock_current()?;
        ensure_authoritative_receive_session_unlocked(session)?;

        Ok(AuthoritativeReceiveSession {
            session_id: session.id.clone(),
            _storage_guard: storage_guard,
        })
    }

    pub(crate) fn delete(&self) -> Result<(), KeyTeleportAlert> {
        let _storage_guard = self.lock_current()?;

        delete_receive_session_unlocked()
    }

    pub(crate) fn delete_if_matches(
        &self,
        session_id: &ReceiveSessionId,
    ) -> Result<(), KeyTeleportAlert> {
        let _storage_guard = self.lock_current()?;

        delete_receive_session_if_matches_unlocked(session_id)
    }
}

impl From<ReceiveSessionLoadError> for KeyTeleportAlert {
    fn from(error: ReceiveSessionLoadError) -> Self {
        match error {
            ReceiveSessionLoadError::Unavailable(alert)
            | ReceiveSessionLoadError::Invalid(alert) => alert,
        }
    }
}

impl From<KeychainError> for ReceiveSessionLoadError {
    // only a failed decrypt, which also covers a half-written pair, proves the stored session is
    // unusable; any other keychain failure leaves it possibly valid
    fn from(error: KeychainError) -> Self {
        match error {
            KeychainError::Decrypt(_) => Self::Invalid(error.into()),
            _ => Self::Unavailable(error.into()),
        }
    }
}

impl ReceiveSessionReset {
    /// Deletes the persisted receive session and its private key under the session store lock
    ///
    /// Deleting outside the lock would let a concurrent load that upgrades a legacy session write
    /// the old private key back after the delete. No manager can create a session until the
    /// returned reset commits or is dropped, and committing keeps managers created before the wipe
    /// from ever creating one, so a receive action still queued during the wipe cannot save a new
    /// key
    pub(crate) fn begin() -> Result<Self, KeyTeleportAlert> {
        let _storage_guard = RECEIVE_SESSION_STORAGE_LOCK.lock();
        delete_receive_session_unlocked()?;

        // the reset's Drop takes the storage lock, so it must only be built once nothing can fail
        RECEIVE_SESSION_RESETS_IN_PROGRESS.fetch_add(1, Ordering::AcqRel);
        Ok(Self(()))
    }

    /// Marks every manager created before the reset stale, then reopens session creation
    pub(crate) fn commit(self) {
        let _storage_guard = RECEIVE_SESSION_STORAGE_LOCK.lock();
        RECEIVE_SESSION_WIPE_EPOCH.fetch_add(1, Ordering::AcqRel);
    }
}

impl Drop for ReceiveSessionReset {
    fn drop(&mut self) {
        let _storage_guard = RECEIVE_SESSION_STORAGE_LOCK.lock();
        RECEIVE_SESSION_RESETS_IN_PROGRESS.fetch_sub(1, Ordering::AcqRel);
    }
}

impl AuthoritativeReceiveSession {
    pub(crate) fn delete(&self) -> Result<(), KeyTeleportAlert> {
        delete_receive_session_if_matches_unlocked(&self.session_id)
    }
}

impl ActiveReceiveSession {
    fn new() -> Result<Self, KeyTeleportAlert> {
        let scope = ReceiveScope::current()?;

        Ok(Self {
            id: ReceiveSessionId::new(),
            receiver: ReceiverSession::new(),
            created_at_secs: cove_util::time::unix_timestamp_secs_or_zero(),
            network: scope.network,
            wallet_mode: scope.wallet_mode,
        })
    }

    fn restore(persisted: &PersistedReceiveSession) -> Result<Self, KeyTeleportAlert> {
        let receiver = persisted.receiver_session()?;

        Ok(Self {
            id: persisted.session_id()?,
            receiver,
            created_at_secs: persisted.created_at_secs,
            network: persisted.network,
            wallet_mode: persisted.wallet_mode,
        })
    }

    pub(crate) fn try_clone(&self) -> Result<Self, KeyTeleportAlert> {
        let receiver = ReceiverSession::from_private_key_bytes(self.receiver.private_key_bytes())
            .map_err_str(KeyTeleportAlert::Protocol)?;

        Ok(Self {
            id: self.id.clone(),
            receiver,
            created_at_secs: self.created_at_secs,
            network: self.network,
            wallet_mode: self.wallet_mode,
        })
    }

    pub(crate) fn receiver_session(&self) -> &ReceiverSession {
        &self.receiver
    }

    pub(crate) fn is_expired(&self) -> bool {
        cove_util::time::unix_timestamp_secs_or_zero().saturating_sub(self.created_at_secs)
            >= RECEIVE_SESSION_TTL.as_secs()
    }

    pub(crate) fn ensure_current_scope(&self) -> Result<(), KeyTeleportAlert> {
        self.scope().ensure_current()
    }

    pub(crate) fn receive_state(&self) -> Result<KeyTeleportReceiveState, KeyTeleportAlert> {
        let request = self.receiver_session().request().map_err_str(KeyTeleportAlert::Protocol)?;

        Ok(KeyTeleportReceiveState {
            packet: std::sync::Arc::new(KeyTeleportReceiverPacket::from(request.packet)),
            numeric_code: request.numeric_code.as_str().to_string(),
            grouped_numeric_code: request.numeric_code.grouped(),
            created_at_secs: self.created_at_secs,
            network: self.network,
            wallet_mode: self.wallet_mode,
        })
    }

    pub(crate) fn into_id(self) -> ReceiveSessionId {
        self.id
    }

    fn scope(&self) -> ReceiveScope {
        ReceiveScope { network: self.network, wallet_mode: self.wallet_mode }
    }
}

impl fmt::Debug for ReceiveSessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ReceiveSessionId(****)")
    }
}

impl ReceiveSessionId {
    fn new() -> Self {
        Self(hex::encode(rand::rng().random::<[u8; 16]>()))
    }

    fn parse(value: String) -> Result<Self, KeyTeleportAlert> {
        let bytes =
            hex::decode(&value).map_err_prefix("invalid session id", KeyTeleportAlert::Keychain)?;

        if bytes.len() != 16 {
            return Err(KeyTeleportAlert::Keychain("invalid receive session id length".into()));
        }

        Ok(Self(value))
    }
}

impl ReceiveScope {
    pub(crate) fn current() -> Result<Self, KeyTeleportAlert> {
        let target = Database::global().global_config.wallet_target()?;
        Ok(Self { network: target.network, wallet_mode: target.mode })
    }

    fn ensure_current(self) -> Result<(), KeyTeleportAlert> {
        if self == Self::current()? {
            return Ok(());
        }

        Err(KeyTeleportAlert::ReceiveSessionScopeChanged)
    }
}

impl fmt::Debug for PersistedReceiveSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PersistedReceiveSession")
            .field("session_id", &self.session_id.as_ref().map(|_| "****"))
            .field("private_key_hex", &"****")
            .field("created_at_secs", &self.created_at_secs)
            .field("network", &self.network)
            .field("wallet_mode", &self.wallet_mode)
            .finish()
    }
}

impl Drop for PersistedReceiveSession {
    fn drop(&mut self) {
        self.private_key_hex.zeroize();
    }
}

impl PersistedReceiveSession {
    fn save_unlocked(&self) -> Result<(), KeyTeleportAlert> {
        let value =
            Zeroizing::new(serde_json::to_string(self).map_err_str(KeyTeleportAlert::Keychain)?);

        Keychain::global()
            .save_key_teleport_receive_session(&value)
            .map_err_str(KeyTeleportAlert::Keychain)
    }

    fn session_id(&self) -> Result<ReceiveSessionId, KeyTeleportAlert> {
        let value = self
            .session_id
            .clone()
            .ok_or_else(|| KeyTeleportAlert::Keychain("receive session id is missing".into()))?;

        ReceiveSessionId::parse(value)
    }

    fn receiver_session(&self) -> Result<ReceiverSession, KeyTeleportAlert> {
        // hex's error names the offending character, which here is private key material
        let bytes = Zeroizing::new(hex::decode(&self.private_key_hex).map_err(|_| {
            KeyTeleportAlert::Keychain("receive private key is not valid hex".into())
        })?);
        let mut private_key: [u8; 32] = bytes
            .as_slice()
            .try_into()
            .map_err(|_| KeyTeleportAlert::Keychain("invalid receive private key length".into()))?;

        let session = ReceiverSession::from_private_key_bytes(private_key)
            .map_err_str(KeyTeleportAlert::Protocol);
        private_key.zeroize();

        session
    }

    fn is_expired(&self) -> bool {
        cove_util::time::unix_timestamp_secs_or_zero().saturating_sub(self.created_at_secs)
            >= RECEIVE_SESSION_TTL.as_secs()
    }

    fn scope(&self) -> ReceiveScope {
        ReceiveScope { network: self.network, wallet_mode: self.wallet_mode }
    }
}

fn load_receive_session_unlocked()
-> Result<Option<PersistedReceiveSession>, ReceiveSessionLoadError> {
    let Some(value) = Keychain::global().get_key_teleport_receive_session()? else {
        return Ok(None);
    };

    // the session holds the receive private key, so a parse failure keeps only its position
    let mut session: PersistedReceiveSession = serde_json::from_str(&value).map_err(|error| {
        ReceiveSessionLoadError::Invalid(KeyTeleportAlert::Keychain(format!(
            "unable to parse receive session: {}",
            JsonDecodeError::from(error)
        )))
    })?;

    if session.session_id.is_none() {
        // a failed upgrade save leaves the readable legacy session in place, so it is retryable
        session.session_id = Some(ReceiveSessionId::new().0);
        session.save_unlocked().map_err(ReceiveSessionLoadError::Unavailable)?;
    } else {
        session.session_id().map_err(ReceiveSessionLoadError::Invalid)?;
    }

    Ok(Some(session))
}

fn ensure_authoritative_receive_session_unlocked(
    session: &ActiveReceiveSession,
) -> Result<(), KeyTeleportAlert> {
    session.ensure_current_scope()?;
    let persisted =
        load_receive_session_unlocked()?.ok_or(KeyTeleportAlert::NoActiveReceiveSession)?;
    persisted.scope().ensure_current()?;

    if persisted.session_id()? != session.id {
        return Err(KeyTeleportAlert::NoActiveReceiveSession);
    }

    Ok(())
}

// the wipe PIN can be entered under duress and a queued action can surface this alert, so it reads
// like any other keychain failure instead of revealing that a wipe ran
fn receive_session_unavailable() -> KeyTeleportAlert {
    KeyTeleportAlert::Keychain("unable to save KeyTeleport receive session".into())
}

fn delete_receive_session_unlocked() -> Result<(), KeyTeleportAlert> {
    if Keychain::global().delete_key_teleport_receive_session() {
        return Ok(());
    }

    Err(KeyTeleportAlert::Keychain("unable to delete KeyTeleport receive session".into()))
}

fn delete_receive_session_if_matches_unlocked(
    session_id: &ReceiveSessionId,
) -> Result<(), KeyTeleportAlert> {
    let Some(persisted) = load_receive_session_unlocked()? else {
        return Ok(());
    };

    if persisted.session_id()? != *session_id {
        return Err(KeyTeleportAlert::NoActiveReceiveSession);
    }

    delete_receive_session_unlocked()
}
