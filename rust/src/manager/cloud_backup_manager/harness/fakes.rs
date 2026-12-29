//! Provider fakes controlled by call identity
//!
//! Every provider call gets a [`CallId`]: its kind and its 1-based position among calls of that
//! kind in this process. Tests script a fault for an exact `CallId`, and a [`Hold`] reports when
//! the call entered, waits for the test to release it, and reports when it finished. Nothing in
//! the harness waits by sleeping or yielding

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use cove_cspp::backup_data::wallet_filename_from_record_id;
use cove_device::cloud_storage::{
    CloudAccessPolicy, CloudBackupUploadStatus, CloudStorageAccess, CloudStorageError,
    CloudStorageInventorySnapshot, CloudSyncHealth, RemoteBackupLocation,
};
use cove_device::keychain::{KeychainAccess, KeychainError};
use cove_device::passkey::{
    DiscoveredPasskeyResult, PasskeyCredentialPresence, PasskeyError, PasskeyFailureReason,
    PasskeyOperation, PasskeyProvider, PasskeyRegistrationResult, PasskeyRegistrationUser,
};
use parking_lot::Mutex;
use sha2::Digest as _;
use tokio::sync::watch;

use super::deadline::Deadline;
use super::durable_writes::before_durable_write;
use super::process::{checkpoint, child_root, on_checkpoint};
use super::runtime::WaitingThread;
use crate::manager::cloud_backup_manager::keychain::CSPP_NAMESPACE_ID_KEY;
use crate::manager::cloud_backup_manager::ops::test_support::{
    MockCloudDurableContents, MockCloudStorage, MockPasskeyProviderImpl,
};
use crate::manager::cloud_backup_manager::wallets::{
    authority_test_support, passkey_request_may_present,
};
use crate::test_support::MockKeychain;

/// Where each fake keeps its state in a case root
pub(crate) const CLOUD_FILE: &str = "cloud.json";
pub(crate) const KEYCHAIN_FILE: &str = "keychain.json";
pub(crate) const PASSKEYS_FILE: &str = "passkeys.json";

/// A provider call's stable identity within one process
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct CallId<Kind> {
    pub(crate) kind: Kind,
    /// 1-based position among calls of this kind
    pub(crate) nth: usize,
}

impl<Kind> CallId<Kind> {
    pub(crate) fn new(kind: Kind, nth: usize) -> Self {
        Self { kind, nth }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoldStage {
    Armed,
    Entered,
    Released,
    Finished,
}

/// Holds one provider call and acknowledges each step of it
///
/// Every wait on a hold is bounded by the harness [`Deadline`], so a call that never starts, or a
/// hold the test never releases, fails the phase with the held call's name
#[derive(Debug, Clone)]
pub(crate) struct Hold(Arc<HoldInner>);

#[derive(Debug)]
struct HoldInner {
    stage: watch::Sender<HoldStage>,
    call: Mutex<String>,
    /// The held call's place among the calls waiting for the test, from the moment it enters
    /// until the test releases it
    held: Mutex<Option<HeldCall>>,
}

impl Default for Hold {
    fn default() -> Self {
        Self(Arc::new(HoldInner {
            stage: watch::Sender::new(HoldStage::Armed),
            call: Mutex::new("an unscripted held call".into()),
            held: Mutex::new(None),
        }))
    }
}

/// One fake call waiting for the test to release it
///
/// Until this drops the call is listed in [`HELD_CALLS`], and when the fake waits on a
/// blocking-pool thread, that thread counts as waiting for the test
#[derive(Debug)]
struct HeldCall {
    /// The hold the listing names, weak so a hold never keeps its own listing alive
    hold: Weak<HoldInner>,
    _thread: WaitingThread,
}

impl HeldCall {
    /// Lists the call that starts waiting on this thread
    fn enter(hold: &Hold) -> Self {
        HELD_CALLS.send_modify(|held| held.push(hold.clone()));
        Self { hold: Arc::downgrade(&hold.0), _thread: WaitingThread::enter() }
    }
}

impl Drop for HeldCall {
    fn drop(&mut self) {
        HELD_CALLS.send_modify(|held| {
            let position = held
                .iter()
                .position(|other| std::ptr::eq(Arc::as_ptr(&other.0), self.hold.as_ptr()));
            if let Some(position) = position {
                held.remove(position);
            }
        });
    }
}

/// Ends a held call's listing once its caller stops waiting, released or not
///
/// A caller can abandon a held call, as an evidence stage does past its deadline, and a call
/// left listed would make every later settle return early
struct StopsWaiting<'a>(&'a Hold);

impl Drop for StopsWaiting<'_> {
    fn drop(&mut self) {
        self.0.0.held.lock().take();
    }
}

impl Hold {
    /// Whether no call reached this hold and the test hasn't released it
    fn is_armed(&self) -> bool {
        *self.0.stage.borrow() == HoldStage::Armed
    }

    /// Resolves once the held call has started and is waiting for [`Hold::release`]
    pub(crate) async fn entered(&self) {
        self.wait_for(HoldStage::Entered, "to start").await;
    }

    pub(crate) fn release(&self) {
        self.0.stage.send_modify(|stage| {
            // the call stops waiting for the test here, on the releasing thread: its own thread
            // or task takes a moment to notice the release, and settling must not count it as
            // held in that moment
            self.0.held.lock().take();
            *stage = HoldStage::Released;
        });
    }

    /// Resolves once the released call has returned to its caller
    pub(crate) async fn finished(&self) {
        self.wait_for(HoldStage::Finished, "to return after release").await;
    }

    /// Name the held call in deadline failures and pending boundaries
    fn label(&self, call: String) {
        *self.0.call.lock() = call;
    }

    fn name(&self) -> String {
        self.0.call.lock().clone()
    }

    async fn wait_for(&self, stage: HoldStage, step: &str) {
        let _deadline = Deadline::arm(format!("{} {step}", self.0.call.lock()));
        let rank = |stage: &HoldStage| *stage as u8;
        let mut receiver = self.0.stage.subscribe();
        receiver.wait_for(|current| rank(current) >= rank(&stage)).await.expect("hold dropped");
    }

    /// Starts waiting for the test, unless the test already released this hold
    fn enter(&self) {
        // a hold the test released before its call started lets that call through: overwriting
        // the release would strand the call with nothing left to release it
        self.0.stage.send_if_modified(|stage| {
            let armed = *stage == HoldStage::Armed;
            if armed {
                *self.0.held.lock() = Some(HeldCall::enter(self));
                *stage = HoldStage::Entered;
            }
            armed
        });
    }

    async fn enter_and_wait(&self) {
        self.enter();
        let _stops_waiting = StopsWaiting(self);
        self.wait_for(HoldStage::Released, "to be released by the test").await;
    }

    /// Waits for the release on the thread a fake's call blocks
    ///
    /// On a blocking-pool thread, the thread counts as waiting for the test exactly as long as
    /// the call counts as held, so settling sees every other moment of the call as a blocking
    /// job in flight
    fn block_until_released(&self) {
        self.enter();
        futures::executor::block_on(
            self.wait_for(HoldStage::Released, "to be released by the test"),
        );
    }

    fn finish(&self) {
        self.0.stage.send_modify(|stage| *stage = HoldStage::Finished);
    }
}

/// Fake calls of any kind waiting on a [`Hold`], oldest first
static HELD_CALLS: LazyLock<watch::Sender<Vec<Hold>>> =
    LazyLock::new(|| watch::Sender::new(Vec::new()));

/// The fake calls waiting for the test to release them, by name, oldest first
pub(crate) fn held_calls() -> Vec<String> {
    HELD_CALLS.borrow().iter().map(Hold::name).collect()
}

/// Releases every fake call waiting on a hold now, the way quiescence delivers what is held
pub(crate) fn release_held_calls() {
    // a released call removes itself from the list, so the list is copied before releasing
    let held = HELD_CALLS.borrow().clone();
    for hold in held {
        hold.release();
    }
}

/// Resolves once some fake call is waiting for the test to release it
pub(crate) async fn until_a_call_is_held() {
    let mut held = HELD_CALLS.subscribe();
    let _ = held.wait_for(|held| !held.is_empty()).await;
}

fn write_json(path: &PathBuf, value: &impl serde::Serialize) {
    // rename makes the write atomic, so a SIGKILL never leaves a torn file
    let temp = path.with_extension("tmp");
    std::fs::write(&temp, serde_json::to_vec(value).expect("encode fake state"))
        .expect("write fake state");
    std::fs::rename(&temp, path).expect("commit fake state");
}

fn read_json<T: serde::de::DeserializeOwned + Default>(path: &PathBuf) -> T {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).expect("decode fake state"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => T::default(),
        Err(error) => panic!("read fake state {path:?}: {error}"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CloudCall {
    UploadMasterKey,
    UploadWallet,
    DownloadMasterKey,
    DownloadWallet,
    DeleteWallet,
    DeleteNamespace,
    ListNamespaces,
    ListWalletFiles,
    ListWalletFilesSnapshot,
    IsBackupUploaded,
    SyncHealth,
}

impl CloudCall {
    /// Whether the call may change what the provider holds
    fn changes_contents(self) -> bool {
        matches!(
            self,
            Self::UploadMasterKey | Self::UploadWallet | Self::DeleteWallet | Self::DeleteNamespace
        )
    }
}

/// What a scripted fault no call reached yet does to the call that reaches it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScriptEffect {
    /// The call waits for the test to release it
    Holds,
    /// The call answers otherwise than the provider contents would, such as with a failure
    Answers,
}

/// What a scripted cloud call does instead of, or after, the provider contents
#[derive(Debug, Clone)]
pub(crate) enum CloudFault {
    /// Fail without touching the provider
    Fail(CloudStorageError),
    /// Wait for the test to release the call, then run it
    Hold(Hold),
    /// Run the call, then lose the response
    SucceedThenFail(CloudStorageError),
    /// Delete these wallet records from the namespace, then fail
    PartialDeleteThenFail { removed: Vec<String>, error: CloudStorageError },
    /// Answer a listing with these wallet file names instead of the provider contents
    Listing(Vec<String>),
    /// Reach this crash checkpoint before running the call
    KillBefore(&'static str),
    /// Run the call, persist the result, then reach this crash checkpoint
    KillAfter(&'static str),
}

#[derive(Debug, Default)]
struct CloudCalls {
    counts: HashMap<CloudCall, usize>,
    log: Vec<(CallId<CloudCall>, Option<String>)>,
    policies: HashMap<CallId<CloudCall>, CloudAccessPolicy>,
    scripts: HashMap<CallId<CloudCall>, CloudFault>,
    in_flight: usize,
    authorization: ProviderAuthorization,
    consent_sheets: usize,
}

/// Whether the provider lets Cove in without asking, as Google Drive's app authorization does
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ProviderAuthorization {
    #[default]
    Granted,
    /// The user removed Cove's access: a silent call fails with `AuthorizationRequired`, and a
    /// call that may ask for consent shows the provider's sheet, which the user accepts
    Revoked,
    /// The user removed the bound account from the device: every call fails with
    /// `AccountUnavailable` at once, consent or not, as Google's authorization does when asked
    /// for an account the device no longer has
    AccountRemoved,
}

fn label_hold(id: CallId<CloudCall>, fault: &CloudFault) {
    if let CloudFault::Hold(hold) = fault {
        hold.label(format!("held cloud call {:?} #{}", id.kind, id.nth));
    }
}

/// An upload in the device container has its own bytes until the provider takes that revision
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct StagedWallet {
    namespace: String,
    record: String,
    bytes: Vec<u8>,
    previous: Option<Vec<u8>>,
}

#[derive(Debug, Default)]
enum Delivery {
    #[default]
    Immediate,
    StageNext,
    Pending(StagedWallet),
}

/// File-backed fake cloud that survives process death
#[derive(Debug, Clone)]
pub(crate) struct HarnessCloud {
    pub(crate) inner: MockCloudStorage,
    file: Arc<PathBuf>,
    calls: Arc<Mutex<CloudCalls>>,
    delivery: Arc<Mutex<Delivery>>,
    /// Whether listings show what uploads stored, as a provider's do, rather than only the files a
    /// test listed
    lists_uploads: Arc<AtomicBool>,
}

impl HarnessCloud {
    pub(crate) fn load(inner: MockCloudStorage, file: PathBuf) -> Self {
        inner.restore_durable_contents(read_json::<MockCloudDurableContents>(&file));
        let staged = read_json::<Option<StagedWallet>>(&file.with_file_name("staged.json"));
        let delivery = if let Some(wallet) = staged {
            inner.set_wallet_backup(
                wallet.namespace.clone(),
                wallet.record.clone(),
                wallet.bytes.clone(),
            );
            Delivery::Pending(wallet)
        } else {
            Delivery::Immediate
        };

        let cloud = Self {
            delivery: Arc::new(Mutex::new(delivery)),
            inner,
            file: Arc::new(file),
            calls: Arc::default(),
            lists_uploads: Arc::default(),
        };
        let flushed = cloud.clone();
        on_checkpoint(move || flushed.persist());
        cloud
    }

    pub(crate) fn persist(&self) {
        let mut uploaded = self.inner.durable_contents();

        if let Delivery::Pending(wallet) = &*self.delivery.lock() {
            let key = (wallet.namespace.clone(), wallet.record.clone());
            uploaded.wallet_backups.retain(|(id, _)| id != &key);

            if let Some(previous) = &wallet.previous {
                uploaded.wallet_backups.push((key, previous.clone()));
            } else if let Some(files) = uploaded.wallet_files.get_mut(&wallet.namespace) {
                let name = wallet_filename_from_record_id(&wallet.record);
                files.retain(|file| file != &name);
            }
        }

        write_json(&self.file, &uploaded);
    }

    pub(crate) fn stage_next_wallet(&self) {
        let mut delivery = self.delivery.lock();
        assert!(matches!(*delivery, Delivery::Immediate));
        *delivery = Delivery::StageNext;
    }

    pub(crate) fn staged_wallet(&self) -> Option<StagedWallet> {
        match &*self.delivery.lock() {
            Delivery::Pending(wallet) => Some(wallet.clone()),
            _ => None,
        }
    }

    pub(crate) fn promote(&self, expected: &StagedWallet) {
        before_durable_write("cloud promote wallet");

        {
            let mut delivery = self.delivery.lock();
            assert!(matches!(&*delivery, Delivery::Pending(wallet) if wallet == expected));
            *delivery = Delivery::Immediate;
        }

        self.persist();
        std::fs::remove_file(self.file.with_file_name("staged.json")).unwrap();
    }

    /// What the provider holds on disk now, read without the app or any fake in memory
    pub(crate) fn stored_contents() -> MockCloudDurableContents {
        read_json(&child_root().expect("a harness phase").join(CLOUD_FILE))
    }

    /// From here on every stored wallet backup is listed, whichever process uploaded it
    pub(crate) fn list_uploads(&self) {
        self.lists_uploads.store(true, Ordering::SeqCst);
        self.list_stored_records();
    }

    fn list_stored_records(&self) {
        let mut files = HashMap::<String, Vec<String>>::new();
        for ((namespace, record), _) in self.inner.durable_contents().wallet_backups {
            files.entry(namespace).or_default().push(wallet_filename_from_record_id(&record));
        }

        for (namespace, files) in files {
            self.inner.set_wallet_files(namespace, files);
        }
    }

    /// Script the call with this identity
    pub(crate) fn script(&self, id: CallId<CloudCall>, fault: CloudFault) {
        label_hold(id, &fault);
        self.calls.lock().scripts.insert(id, fault);
    }

    /// Script the next call of `kind`, counted from now
    pub(crate) fn script_next(&self, kind: CloudCall, fault: CloudFault) -> CallId<CloudCall> {
        let mut calls = self.calls.lock();
        let id = CallId::new(kind, calls.counts.get(&kind).copied().unwrap_or_default() + 1);
        label_hold(id, &fault);
        calls.scripts.insert(id, fault);
        id
    }

    /// Drops every script no call reached yet, so the provider cooperates from here on
    pub(crate) fn clear_scripts(&self) {
        self.calls.lock().scripts.clear();
    }

    /// The scripted faults no call has reached yet, by kind and what each does to its call
    ///
    /// A hold the test released before its call started lets that call through, so it is left out
    pub(crate) fn pending_scripts(&self) -> Vec<(CloudCall, ScriptEffect)> {
        let calls = self.calls.lock();
        let effect = |fault: &CloudFault| match fault {
            CloudFault::Hold(hold) if hold.is_armed() => Some(ScriptEffect::Holds),
            CloudFault::Hold(_) => None,
            _ => Some(ScriptEffect::Answers),
        };

        calls
            .scripts
            .iter()
            .filter_map(|(id, fault)| effect(fault).map(|effect| (id.kind, effect)))
            .collect()
    }

    /// Every call so far with the namespace it targeted
    pub(crate) fn calls(&self) -> Vec<(CallId<CloudCall>, Option<String>)> {
        self.calls.lock().log.clone()
    }

    pub(crate) fn count(&self, kind: CloudCall) -> usize {
        self.calls.lock().counts.get(&kind).copied().unwrap_or_default()
    }

    /// Calls that started and have not returned, excluding ones waiting on a [`Hold`]
    pub(crate) fn running_calls(&self) -> usize {
        self.calls.lock().in_flight
    }

    /// The access policy the call with this identity asked for
    pub(crate) fn policy_of(&self, id: CallId<CloudCall>) -> Option<CloudAccessPolicy> {
        self.calls.lock().policies.get(&id).copied()
    }

    /// The user removes Cove's provider access, until a call that may ask for consent gets it
    pub(crate) fn revoke_authorization(&self) {
        self.calls.lock().authorization = ProviderAuthorization::Revoked;
    }

    /// The user removes the bound account from the device, so no call reaches the provider
    pub(crate) fn remove_account(&self) {
        self.calls.lock().authorization = ProviderAuthorization::AccountRemoved;
    }

    /// How many times the provider asked the user for consent
    pub(crate) fn consent_sheets(&self) -> usize {
        self.calls.lock().consent_sheets
    }

    async fn begin(
        &self,
        kind: CloudCall,
        namespace: Option<&str>,
        policy: CloudAccessPolicy,
    ) -> Result<Option<CloudFault>, CloudStorageError> {
        let fault = {
            let mut calls = self.calls.lock();
            let nth = calls.counts.entry(kind).or_default();
            *nth += 1;
            let id = CallId::new(kind, *nth);
            calls.log.push((id, namespace.map(str::to_string)));
            calls.policies.insert(id, policy);

            if calls.authorization == ProviderAuthorization::AccountRemoved {
                return Err(CloudStorageError::AccountUnavailable(
                    "the bound account is no longer on this device".into(),
                ));
            }

            if calls.authorization == ProviderAuthorization::Revoked {
                match policy {
                    CloudAccessPolicy::Silent => {
                        return Err(CloudStorageError::AuthorizationRequired(
                            "the provider needs the user's consent".into(),
                        ));
                    }
                    CloudAccessPolicy::ConsentAllowed => {
                        calls.consent_sheets += 1;
                        calls.authorization = ProviderAuthorization::Granted;
                    }
                }
            }

            calls.scripts.remove(&id)
        };

        match &fault {
            Some(CloudFault::Fail(error)) => return Err(error.clone()),
            Some(CloudFault::KillBefore(name)) => checkpoint(name),
            Some(CloudFault::Hold(hold)) => hold.enter_and_wait().await,
            _ => {}
        }

        if kind.changes_contents() {
            before_durable_write(&format!("cloud {kind:?}"));
        }

        // a held call counts as running only once released, so settling can wait on a hold
        self.calls.lock().in_flight += 1;
        Ok(fault)
    }

    /// Ends a call that may have changed the provider contents, saving them first
    fn finish<T>(
        &self,
        fault: Option<CloudFault>,
        result: Result<T, CloudStorageError>,
    ) -> Result<T, CloudStorageError> {
        self.persist();
        self.answer(fault, result)
    }

    /// Ends a call that only read the provider contents
    ///
    /// Rewriting the whole file after every download made a refresh of a large account slow
    /// enough to trip the wait limit under a loaded test run; a kill checkpoint still saves
    fn answer<T>(
        &self,
        fault: Option<CloudFault>,
        result: Result<T, CloudStorageError>,
    ) -> Result<T, CloudStorageError> {
        self.calls.lock().in_flight -= 1;

        match fault {
            Some(CloudFault::SucceedThenFail(error)) if result.is_ok() => Err(error),
            Some(CloudFault::KillAfter(name)) => {
                checkpoint(name);
                result
            }

            Some(CloudFault::Hold(hold)) => {
                hold.finish();
                result
            }

            _ => result,
        }
    }

    fn remove_records(&self, namespace: &str, record_ids: &[String]) {
        let mut contents = self.inner.durable_contents();
        contents.wallet_backups.retain(|((ns, record), _)| {
            !(ns == namespace && record_ids.iter().any(|id| id == record))
        });

        if let Some(files) = contents.wallet_files.get_mut(namespace) {
            files.retain(|file| {
                cove_cspp::backup_data::wallet_record_id_from_filename(file)
                    .is_none_or(|record| !record_ids.iter().any(|id| id == record))
            });
        }

        self.inner.restore_durable_contents(contents);
    }

    fn listing_override(fault: &Option<CloudFault>) -> Option<Vec<String>> {
        match fault {
            Some(CloudFault::Listing(names)) => Some(names.clone()),
            _ => None,
        }
    }
}

#[async_trait::async_trait]
impl CloudStorageAccess for HarnessCloud {
    async fn upload_master_key_backup(
        &self,
        namespace: String,
        location: RemoteBackupLocation,
        data: Vec<u8>,
        policy: CloudAccessPolicy,
    ) -> Result<(), CloudStorageError> {
        let fault = self.begin(CloudCall::UploadMasterKey, Some(&namespace), policy).await?;
        let result = self.inner.upload_master_key_backup(namespace, location, data, policy).await;
        self.finish(fault, result)
    }

    async fn upload_wallet_backup(
        &self,
        namespace: String,
        record_id: String,
        location: RemoteBackupLocation,
        data: Vec<u8>,
        policy: CloudAccessPolicy,
    ) -> Result<(), CloudStorageError> {
        let fault = self.begin(CloudCall::UploadWallet, Some(&namespace), policy).await?;
        let staged = match &*self.delivery.lock() {
            Delivery::Immediate => None,
            Delivery::StageNext => Some(StagedWallet {
                previous: self.inner.wallet_backup_bytes(&namespace, &record_id),
                namespace: namespace.clone(),
                record: record_id.clone(),
                bytes: data.clone(),
            }),
            Delivery::Pending(_) => panic!("another wallet upload before promotion"),
        };

        let result =
            self.inner.upload_wallet_backup(namespace, record_id, location, data, policy).await;

        if let Some(wallet) = staged
            && result.is_ok()
        {
            write_json(&self.file.with_file_name("staged.json"), &Some(&wallet));
            *self.delivery.lock() = Delivery::Pending(wallet);
        }

        if self.lists_uploads.load(Ordering::SeqCst) {
            self.list_stored_records();
        }

        self.finish(fault, result)
    }

    async fn download_master_key_backup(
        &self,
        namespace: String,
        locations: Vec<RemoteBackupLocation>,
        policy: CloudAccessPolicy,
    ) -> Result<Vec<u8>, CloudStorageError> {
        let fault = self.begin(CloudCall::DownloadMasterKey, Some(&namespace), policy).await?;
        let result = self.inner.download_master_key_backup(namespace, locations, policy).await;
        self.answer(fault, result)
    }

    async fn download_wallet_backup(
        &self,
        namespace: String,
        record_id: String,
        locations: Vec<RemoteBackupLocation>,
        policy: CloudAccessPolicy,
    ) -> Result<Vec<u8>, CloudStorageError> {
        let fault = self.begin(CloudCall::DownloadWallet, Some(&namespace), policy).await?;
        let result =
            self.inner.download_wallet_backup(namespace, record_id, locations, policy).await;
        self.answer(fault, result)
    }

    async fn delete_wallet_backup(
        &self,
        namespace: String,
        record_id: String,
        locations: Vec<RemoteBackupLocation>,
        policy: CloudAccessPolicy,
    ) -> Result<(), CloudStorageError> {
        let fault = self.begin(CloudCall::DeleteWallet, Some(&namespace), policy).await?;
        let result = self.inner.delete_wallet_backup(namespace, record_id, locations, policy).await;
        self.finish(fault, result)
    }

    async fn delete_namespace(
        &self,
        namespace: String,
        policy: CloudAccessPolicy,
    ) -> Result<(), CloudStorageError> {
        let fault = self.begin(CloudCall::DeleteNamespace, Some(&namespace), policy).await?;
        if let Some(CloudFault::PartialDeleteThenFail { removed, error }) = &fault {
            self.remove_records(&namespace, removed);
            return self.finish(None, Err(error.clone()));
        }

        let result = self.inner.delete_namespace(namespace, policy).await;
        self.finish(fault, result)
    }

    async fn list_namespaces(
        &self,
        policy: CloudAccessPolicy,
    ) -> Result<Vec<String>, CloudStorageError> {
        let fault = self.begin(CloudCall::ListNamespaces, None, policy).await?;
        let result = self.inner.list_namespaces(policy).await;
        self.answer(fault, result)
    }

    async fn list_wallet_files(
        &self,
        namespace: String,
        policy: CloudAccessPolicy,
    ) -> Result<Vec<String>, CloudStorageError> {
        let fault = self.begin(CloudCall::ListWalletFiles, Some(&namespace), policy).await?;
        let result = match Self::listing_override(&fault) {
            Some(names) => Ok(names),
            None => self.inner.list_wallet_files(namespace, policy).await,
        };

        self.answer(fault, result)
    }

    async fn list_wallet_files_snapshot(
        &self,
        namespace: String,
        policy: CloudAccessPolicy,
    ) -> Result<CloudStorageInventorySnapshot, CloudStorageError> {
        let fault =
            self.begin(CloudCall::ListWalletFilesSnapshot, Some(&namespace), policy).await?;
        let result = match Self::listing_override(&fault) {
            Some(names) => Ok(CloudStorageInventorySnapshot { names, is_complete: true }),
            None => self.inner.list_wallet_files_snapshot(namespace, policy).await,
        };

        self.answer(fault, result)
    }

    async fn is_backup_uploaded(
        &self,
        namespace: String,
        record_id: String,
        locations: Vec<RemoteBackupLocation>,
        policy: CloudAccessPolicy,
    ) -> Result<CloudBackupUploadStatus, CloudStorageError> {
        let fault = self.begin(CloudCall::IsBackupUploaded, Some(&namespace), policy).await?;
        let pending = matches!(&*self.delivery.lock(), Delivery::Pending(wallet)
            if wallet.namespace == namespace && wallet.record == record_id);
        let result = if pending {
            Ok(CloudBackupUploadStatus::Pending)
        } else {
            self.inner.is_backup_uploaded(namespace, record_id, locations, policy).await
        };

        self.answer(fault, result)
    }

    async fn overall_sync_health(&self, policy: CloudAccessPolicy) -> CloudSyncHealth {
        match self.begin(CloudCall::SyncHealth, None, policy).await {
            Ok(fault) => {
                let health = self.inner.overall_sync_health(policy).await;
                self.answer(fault, Ok(health)).expect("sync health has no error path")
            }

            Err(CloudStorageError::AuthorizationRequired(message)) => {
                CloudSyncHealth::AuthorizationRequired(message)
            }

            // a scripted failure has no error channel here, so report the provider unavailable
            Err(error) => CloudSyncHealth::Failed(error.to_string()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PasskeyCall {
    Create,
    Authenticate,
    Discover,
}

/// How the platform passkey provider answers interactive requests
#[derive(Debug, Clone, Default)]
pub(crate) enum PasskeyMode {
    /// Answer with the scripted mock results
    #[default]
    Succeeds,
    /// The user dismissed the sheet; its error is `NotCompleted`
    NotCompleted,
    /// The provider failed after presenting
    ProviderFailure,
    /// Discovery succeeds but the platform cannot present a follow-up request
    TargetedPresentationFailure,
    /// The sheet is on screen until the test releases the request, which then answers with the
    /// mock results
    Slow(Hold),
    /// No presenter is ready until the test releases the request; the request then asks whether
    /// it may still present, as the platforms do, and answers with the mock results if so
    AwaitingPresenter(Hold),
    /// Never answer
    #[expect(dead_code, reason = "reserved for bounded passkey request tests")]
    NeverCompletes,
    /// Any interactive request is a test failure, reported by [`HarnessPasskey::interactive_calls`]
    FailOnAnyInteractiveCall,
}

#[derive(Debug, Default)]
struct PasskeyCalls {
    counts: HashMap<PasskeyCall, usize>,
    log: Vec<CallId<PasskeyCall>>,
    forbidden: Vec<CallId<PasskeyCall>>,
    /// Requests whose operation ended before the presenter was ready, so they showed nothing
    withdrawn: Vec<CallId<PasskeyCall>>,
}

/// The passkeys the user's account holds, answering the way an authenticator does
///
/// A passkey's PRF output depends on the credential and the salt, so a wrapper opens only with the
/// passkey and salt it was made with. The account outlives the app, so its file is separate from
/// what the app stores
#[derive(Debug)]
pub(crate) struct UserPasskeys {
    file: PathBuf,
    credentials: Vec<Vec<u8>>,
    /// The passkey the user picks when any would do, if they pick one
    picks: Option<Vec<u8>>,
}

impl UserPasskeys {
    /// The passkeys earlier phases of this case left in the user's account
    pub(crate) fn load() -> Self {
        let file = child_root().expect("a harness phase").join(PASSKEYS_FILE);
        Self { credentials: read_json(&file), file, picks: None }
    }

    pub(crate) fn register(&mut self) -> Vec<u8> {
        let nth = u8::try_from(self.credentials.len() + 1).expect("a few passkeys");
        let credential = vec![nth; 16];
        self.credentials.push(credential.clone());
        write_json(&self.file, &self.credentials);
        credential
    }

    /// The user picks this passkey from now on, or dismisses the choice with `None`
    pub(crate) fn pick(&mut self, credential: Option<Vec<u8>>) {
        self.picks = credential;
    }

    pub(crate) fn credentials(&self) -> &[Vec<u8>] {
        &self.credentials
    }

    pub(crate) fn prf(credential: &[u8], salt: &[u8]) -> [u8; 32] {
        sha2::Sha256::new().chain_update(credential).chain_update(salt).finalize().into()
    }

    fn authenticate(&self, credential: &[u8], salt: &[u8]) -> Result<Vec<u8>, PasskeyError> {
        if !self.credentials.iter().any(|held| held == credential) {
            return Err(PasskeyError::NoCredentialFound);
        }

        Ok(Self::prf(credential, salt).to_vec())
    }

    fn discover(&self, salt: &[u8]) -> Result<DiscoveredPasskeyResult, PasskeyError> {
        let credential_id = self.picks.clone().ok_or(PasskeyError::NoCredentialFound)?;
        let prf_output = self.authenticate(&credential_id, salt)?;
        Ok(DiscoveredPasskeyResult { prf_output, credential_id })
    }
}

/// Passkey provider fake; the mock's results answer `Succeeds` and `Slow` requests
#[derive(Debug, Clone)]
pub(crate) struct HarnessPasskey {
    pub(crate) inner: MockPasskeyProviderImpl,
    mode: Arc<Mutex<PasskeyMode>>,
    calls: Arc<Mutex<PasskeyCalls>>,
    /// Requests that reached the platform with no live permit holding the gate
    unpermitted: Arc<Mutex<Vec<String>>>,
    /// Answers in place of the mock's scripted results once a test gives the user an account
    user: Arc<Mutex<Option<UserPasskeys>>>,
}

impl HarnessPasskey {
    pub(crate) fn new(inner: MockPasskeyProviderImpl) -> Self {
        Self {
            inner,
            mode: Arc::default(),
            calls: Arc::default(),
            unpermitted: Arc::default(),
            user: Arc::default(),
        }
    }

    /// From here on the user's own passkeys answer, in place of the mock's results
    pub(crate) fn use_account(&self, user: UserPasskeys) {
        *self.user.lock() = Some(user);
    }

    /// Changes or reads the user's passkeys, given by [`Self::use_account`]
    pub(crate) fn account<T>(&self, with: impl FnOnce(&mut UserPasskeys) -> T) -> T {
        with(self.user.lock().as_mut().expect("the case gave the user an account"))
    }

    /// Requests that reached the platform without a live permit or outside the gate, since the
    /// last call
    pub(crate) fn take_unpermitted_calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.unpermitted.lock())
    }

    // sampled as the request reaches the platform, before any hold, so a request that passed
    // its live check counts as permitted even if a reset revokes the permit while it is held
    fn sample_permit(&self, id: CallId<PasskeyCall>) {
        let holder_live = authority_test_support::passkey_gate_holder_live();
        if holder_live != Some(true) {
            self.unpermitted.lock().push(format!("{id:?} gate holder live: {holder_live:?}"));
        }
    }

    pub(crate) fn set_mode(&self, mode: PasskeyMode) {
        *self.mode.lock() = mode;
    }

    pub(crate) fn interactive_calls(&self) -> Vec<CallId<PasskeyCall>> {
        self.calls.lock().log.clone()
    }

    /// Requests that showed nothing because their operation ended while they waited for a
    /// presenter
    pub(crate) fn withdrawn_calls(&self) -> Vec<CallId<PasskeyCall>> {
        self.calls.lock().withdrawn.clone()
    }

    /// Interactive calls made while the mode was `FailOnAnyInteractiveCall`
    pub(crate) fn forbidden_calls(&self) -> Vec<CallId<PasskeyCall>> {
        self.calls.lock().forbidden.clone()
    }

    fn interactive<T>(
        &self,
        kind: PasskeyCall,
        operation: PasskeyOperation,
        answer: impl FnOnce() -> Result<T, PasskeyError>,
    ) -> Result<T, PasskeyError> {
        let id = {
            let mut calls = self.calls.lock();
            let nth = calls.counts.entry(kind).or_default();
            *nth += 1;
            let id = CallId::new(kind, *nth);
            calls.log.push(id);
            id
        };

        self.sample_permit(id);

        let mode = self.mode.lock().clone();

        // passkey requests run on blocking-pool threads, so waiting here never stalls the
        // runtime; a held or never-answered request counts as settled, like a held cloud call.
        // Settling waits for every other moment of the request as a job in the runtime's pool
        if let PasskeyMode::AwaitingPresenter(hold) = &mode {
            hold.label(format!("passkey call {:?} #{} awaiting a presenter", id.kind, id.nth));
            hold.block_until_released();
        }

        // the platforms ask once the presenter is ready, right before showing the sheet
        if !passkey_request_may_present() {
            self.calls.lock().withdrawn.push(id);
            if let PasskeyMode::AwaitingPresenter(hold) = &mode {
                hold.finish();
            }

            return Err(PasskeyError::NotCompleted);
        }

        match &mode {
            PasskeyMode::Slow(hold) => {
                hold.label(format!("held passkey call {:?} #{}", id.kind, id.nth));
                hold.block_until_released();
            }

            PasskeyMode::NeverCompletes => {
                let _waiting = WaitingThread::enter();
                loop {
                    std::thread::park();
                }
            }

            _ => {}
        }

        match mode {
            PasskeyMode::Succeeds => answer(),
            PasskeyMode::TargetedPresentationFailure if kind == PasskeyCall::Authenticate => {
                Err(PasskeyError::RequestFailed {
                    operation,
                    reason: PasskeyFailureReason::PlatformAuthorizationFailed,
                })
            }

            PasskeyMode::TargetedPresentationFailure => answer(),
            PasskeyMode::NotCompleted => Err(PasskeyError::NotCompleted),
            PasskeyMode::ProviderFailure => Err(PasskeyError::RequestFailed {
                operation,
                reason: PasskeyFailureReason::PlatformAuthorizationFailedAfterPresentation,
            }),

            PasskeyMode::Slow(hold) | PasskeyMode::AwaitingPresenter(hold) => {
                let result = answer();
                hold.finish();
                result
            }

            PasskeyMode::NeverCompletes => unreachable!("never-answered requests park above"),
            PasskeyMode::FailOnAnyInteractiveCall => {
                self.calls.lock().forbidden.push(id);
                Err(PasskeyError::NotCompleted)
            }
        }
    }
}

impl PasskeyProvider for HarnessPasskey {
    fn create_passkey(
        &self,
        rp_id: String,
        challenge: Vec<u8>,
        user: PasskeyRegistrationUser,
    ) -> Result<PasskeyRegistrationResult, PasskeyError> {
        self.interactive(PasskeyCall::Create, PasskeyOperation::Registration, || {
            if let Some(account) = self.user.lock().as_mut() {
                before_durable_write("passkey registration");
                self.inner.set_create_result(Ok(account.register()));
            }

            self.inner.create_passkey(rp_id, challenge, user)
        })
    }

    fn authenticate_with_prf(
        &self,
        rp_id: String,
        credential_id: Vec<u8>,
        prf_salt: Vec<u8>,
        challenge: Vec<u8>,
    ) -> Result<Vec<u8>, PasskeyError> {
        self.interactive(PasskeyCall::Authenticate, PasskeyOperation::AuthenticateAssertion, || {
            if let Some(account) = self.user.lock().as_ref() {
                return account.authenticate(&credential_id, &prf_salt);
            }

            self.inner.authenticate_with_prf(rp_id, credential_id, prf_salt, challenge)
        })
    }

    fn discover_and_authenticate_with_prf(
        &self,
        rp_id: String,
        prf_salt: Vec<u8>,
        challenge: Vec<u8>,
    ) -> Result<DiscoveredPasskeyResult, PasskeyError> {
        self.interactive(PasskeyCall::Discover, PasskeyOperation::DiscoverAssertion, || {
            if let Some(account) = self.user.lock().as_ref() {
                return account.discover(&prf_salt);
            }

            self.inner.discover_and_authenticate_with_prf(rp_id, prf_salt, challenge)
        })
    }

    fn is_prf_supported(&self) -> bool {
        self.inner.is_prf_supported()
    }

    fn check_passkey_presence(
        &self,
        rp_id: String,
        credential_id: Vec<u8>,
    ) -> PasskeyCredentialPresence {
        self.inner.check_passkey_presence(rp_id, credential_id)
    }
}

/// A keychain key without the wallet id it starts with, so an item reads the same in every run
fn item_kind(key: &str) -> &str {
    if key.starts_with("cspp") { key } else { key.split_once("::").map_or(key, |(_, kind)| kind) }
}

/// A hold on the next keychain read of a key the predicate names
type ReadHold = (fn(&str) -> bool, Hold);

/// File-backed keychain that survives process death
#[derive(Debug, Clone)]
pub(crate) struct HarnessKeychain {
    pub(crate) inner: MockKeychain,
    file: Arc<PathBuf>,
    /// How long each delete takes, like a platform keychain under load
    slow_deletes: Arc<Mutex<Option<Duration>>>,
    /// Holds the next delete of the namespace item until the test releases it
    namespace_delete_hold: Arc<Mutex<Option<Hold>>>,
    /// Holds the next read of a key the predicate names until the test releases it
    read_hold: Arc<Mutex<Option<ReadHold>>>,
    /// Fails the next delete of this key, as a platform keychain that refuses it once
    failing_delete: Arc<Mutex<Option<&'static str>>>,
    /// Fails every save of this key until cleared, as a platform keychain that keeps refusing it
    failing_save: Arc<Mutex<Option<&'static str>>>,
}

impl HarnessKeychain {
    pub(crate) fn load(inner: MockKeychain, file: PathBuf) -> Self {
        inner.restore_entries(read_json(&file));
        let keychain = Self {
            inner,
            file: Arc::new(file),
            slow_deletes: Arc::default(),
            namespace_delete_hold: Arc::default(),
            read_hold: Arc::default(),
            failing_delete: Arc::default(),
            failing_save: Arc::default(),
        };
        let flushed = keychain.clone();
        on_checkpoint(move || flushed.persist());
        keychain
    }

    pub(crate) fn persist(&self) {
        write_json(&self.file, &self.inner.entries_snapshot());
    }

    /// Makes every later delete take `duration` on its own thread, without a hold the test
    /// releases, so settling waits for it as a blocking job in the runtime's pool
    pub(crate) fn slow_deletes(&self, duration: Duration) {
        *self.slow_deletes.lock() = Some(duration);
    }

    /// Holds the next delete of the namespace item, which only clearing local state makes
    pub(crate) fn hold_namespace_delete(&self, hold: Hold) {
        hold.label("held keychain namespace delete".into());
        *self.namespace_delete_hold.lock() = Some(hold);
    }

    /// Holds the next read of a key `matches` names, on the thread that reads it
    pub(crate) fn hold_next_read_where(&self, matches: fn(&str) -> bool, hold: Hold) {
        hold.label("held keychain read".into());
        *self.read_hold.lock() = Some((matches, hold));
    }

    /// Fails the next delete of `key`, leaving the item in place; later deletes work again
    pub(crate) fn fail_next_delete_of(&self, key: &'static str) {
        *self.failing_delete.lock() = Some(key);
    }

    /// Fails every save of `key`, leaving the stored value as it was, until
    /// [`Self::clear_save_failures`]
    pub(crate) fn fail_saves_of(&self, key: &'static str) {
        *self.failing_save.lock() = Some(key);
    }

    pub(crate) fn clear_save_failures(&self) {
        *self.failing_save.lock() = None;
    }
}

impl KeychainAccess for HarnessKeychain {
    fn save(&self, key: String, value: String) -> Result<(), KeychainError> {
        if *self.failing_save.lock() == Some(key.as_str()) {
            return Err(KeychainError::Save);
        }

        before_durable_write(&format!("keychain save {}", item_kind(&key)));
        let result = self.inner.save(key, value);
        self.persist();
        result
    }

    fn get(&self, key: String) -> Result<Option<String>, KeychainError> {
        let hold =
            self.read_hold.lock().take_if(|(matches, _)| matches(&key)).map(|(_, hold)| hold);
        let Some(hold) = hold else { return self.inner.get(key) };

        hold.block_until_released();
        let value = self.inner.get(key);
        hold.finish();
        value
    }

    fn delete(&self, key: String) -> bool {
        if let Some(duration) = *self.slow_deletes.lock() {
            std::thread::sleep(duration);
        }

        if self.failing_delete.lock().take_if(|failing| *failing == key).is_some() {
            return false;
        }

        before_durable_write(&format!("keychain delete {}", item_kind(&key)));
        let hold = (key == CSPP_NAMESPACE_ID_KEY)
            .then(|| self.namespace_delete_hold.lock().take())
            .flatten();
        if let Some(hold) = hold {
            hold.block_until_released();
            let deleted = self.inner.delete(key);
            self.persist();
            hold.finish();
            return deleted;
        }

        let deleted = self.inner.delete(key);
        self.persist();
        deleted
    }

    fn delete_all_wallet_items(&self) -> Result<(), KeychainError> {
        before_durable_write("keychain delete of all wallet items");
        let result = self.inner.delete_all_wallet_items();
        self.persist();
        result
    }
}
