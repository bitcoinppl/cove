use std::sync::Arc;

use crate::database::global_config::SelectedWalletTarget;
use act_zero::Addr;
use cove_tokio::task::{self, spawn_actor};
use cove_util::result_ext::ResultExt as _;
use parking_lot::RwLock;
use tracing::{error, warn};

use crate::{
    database::Database,
    discovery_scanner::WalletDiscoveryScanner,
    label_manager::LabelManager,
    manager::deferred_sender::MessageSender,
    tap_card::tap_signer_reader::DeriveInfo,
    transaction::Transaction,
    wallet::{
        Wallet,
        balance::Balance,
        metadata::{DiscoveryState, WalletBirthday, WalletId, WalletMetadata},
    },
    wallet_lifecycle::WalletLifecycleCoordinator,
};

use super::{
    Error, LiveWalletMetadata, Message, ReconcileChannel, RustWalletManager, WalletActor,
    WalletBootstrapUnsignedTransactions, WalletLedgerState, WalletManagerDatabaseCorruptionError,
    WalletScanStatus, WalletSnapshot, downgrade_and_notify_if_needed, payjoin::PayjoinConfig,
};

fn start_discovery_scanner(
    metadata: WalletMetadata,
    wallet_actor: Addr<WalletActor>,
    sender: MessageSender<Message>,
) -> Option<Addr<WalletDiscoveryScanner>> {
    if !matches!(
        &metadata.discovery_state,
        DiscoveryState::StartedJson(_)
            | DiscoveryState::StartedMnemonic
            | DiscoveryState::StartedXprv
    ) {
        return None;
    }

    let id = metadata.id.clone();
    match WalletDiscoveryScanner::try_new(metadata, wallet_actor, sender.clone()) {
        Ok(scanner) => Some(spawn_actor(scanner)),
        Err(error) => {
            warn!("unable to start wallet discovery scanner for {id}: {error}");

            let message = Message::from(error);

            if let Err(send_error) = sender.send_checked(message) {
                warn!("unable to reconcile discovery scanner setup failure: {send_error}");
            }

            None
        }
    }
}

#[uniffi::export]
impl RustWalletManager {
    #[uniffi::constructor(name = "new")]
    pub fn try_new(id: WalletId) -> Result<Self, Error> {
        Self::try_new_with_payjoin_config(id, PayjoinConfig::for_app())
    }
}

impl RustWalletManager {
    /// Opens a wallet with the same relay policy for startup recovery and new payments
    pub(crate) fn try_new_with_payjoin_config(
        id: WalletId,
        config: PayjoinConfig,
    ) -> Result<Self, Error> {
        let construction = WalletLifecycleCoordinator::global().begin_construction(id.clone())?;
        let channel = ReconcileChannel::new(10);

        let target @ SelectedWalletTarget { network, mode } = Database::global()
            .global_config
            .wallet_target()
            .map_err_str(Error::GetSelectedWalletError)?;

        let mut deferred = channel.deferred_sender();

        // a stale id from another network or mode must report as missing before any store opens
        let exists_on_target = Database::global()
            .wallets
            .get(&id, network, mode)
            .map_err_str(Error::GetSelectedWalletError)?
            .is_some();

        if !exists_on_target {
            return Err(Error::WalletDoesNotExist);
        }

        let mut wallet = Wallet::try_load_persisted(id.clone(), target)?;
        wallet.metadata = downgrade_and_notify_if_needed(wallet.metadata, &mut deferred)?;

        // read after loading, which can heal metadata, and after any watch-only downgrade
        let metadata = Database::global()
            .wallets
            .get(&id, network, mode)
            .map_err_str(Error::GetSelectedWalletError)?
            .ok_or(Error::WalletDoesNotExist)?;

        // sanity check to make sure the wallet metadata is correct
        if wallet.metadata != metadata {
            return Err(Error::UnknownError(
                "Database contains incorrect wallet metadata".to_string(),
            ));
        }

        let id = metadata.id.clone();
        let shared_metadata = Arc::new(LiveWalletMetadata::new(metadata.clone()));

        // read cached and send to UI immediately
        let cached_balance: Balance = wallet.balance();
        let cached_transactions: Vec<Transaction> = wallet.transactions();
        deferred.queue(Message::WalletBalanceChanged(cached_balance.clone().into()));
        deferred.queue(Message::LedgerStateChanged(
            WalletLedgerState::from_metadata_and_scan_status(&metadata, &WalletScanStatus::Idle),
        ));

        let scan_status = Arc::new(RwLock::new(WalletScanStatus::Idle));
        let wallet_snapshot = Arc::new(RwLock::new(WalletSnapshot {
            balance: cached_balance,
            transactions: cached_transactions,
        }));
        let unsigned_transactions = WalletBootstrapUnsignedTransactions::database(id.clone());
        let wallet_actor = WalletActor::new_with_metadata(
            wallet,
            channel.sender().clone(),
            scan_status.clone(),
            wallet_snapshot.clone(),
            shared_metadata.clone(),
            config,
        )
        .map_err(|source| WalletManagerDatabaseCorruptionError::new(id.clone(), source))?;
        let label_manager = LabelManager::try_new(id.clone())
            .map_err(|source| WalletManagerDatabaseCorruptionError::new(id.clone(), source))?;

        let actor = task::spawn_actor(wallet_actor);

        let discovery_scanner =
            start_discovery_scanner(metadata, actor.clone(), channel.sender().clone());

        let (actor_registration, lifecycle) =
            construction.register(id.clone(), actor.clone(), discovery_scanner.clone());
        crate::manager::portfolio_manager::wallets_changed(target, false);
        let label_manager = label_manager
            .with_lifecycle(lifecycle.clone())
            .with_wallet_actor(actor.downgrade())
            .into();

        Ok(Self {
            id,
            actor,
            metadata: shared_metadata,
            reconciler: channel,
            scan_status,
            wallet_snapshot,
            unsigned_transactions,
            label_manager,
            discovery_scanner,
            lifecycle: Some(lifecycle),
            _actor_registration: Some(actor_registration),
        })
    }
}

#[uniffi::export]
impl RustWalletManager {
    #[uniffi::constructor]
    pub fn try_new_from_xpub(xpub: String) -> Result<Self, Error> {
        let construction = WalletLifecycleCoordinator::global().begin_unscoped_construction()?;
        let channel = ReconcileChannel::new(100);

        let wallet = Wallet::try_new_persisted_from_xpub(xpub)?;
        let id = wallet.id.clone();
        let metadata = wallet.metadata.clone();
        let target = metadata.target();
        let shared_metadata = Arc::new(LiveWalletMetadata::new(metadata.clone()));
        let wallet_snapshot = Arc::new(RwLock::new(WalletSnapshot::from_wallet(&wallet)));
        let unsigned_transactions = WalletBootstrapUnsignedTransactions::database(id.clone());

        let scan_status = Arc::new(RwLock::new(WalletScanStatus::Idle));
        let wallet_actor = WalletActor::new_with_metadata(
            wallet,
            channel.sender().clone(),
            scan_status.clone(),
            wallet_snapshot.clone(),
            shared_metadata.clone(),
            PayjoinConfig::for_app(),
        )
        .map_err(|source| WalletManagerDatabaseCorruptionError::new(id.clone(), source))?;
        let label_manager = LabelManager::try_new(id.clone())
            .map_err(|source| WalletManagerDatabaseCorruptionError::new(id.clone(), source))?;
        let actor = task::spawn_actor(wallet_actor);
        let discovery_scanner =
            start_discovery_scanner(metadata, actor.clone(), channel.sender().clone());
        let (actor_registration, lifecycle) =
            construction.register(id.clone(), actor.clone(), discovery_scanner.clone());
        crate::manager::portfolio_manager::wallets_changed(target, false);
        let label_manager = label_manager
            .with_lifecycle(lifecycle.clone())
            .with_wallet_actor(actor.downgrade())
            .into();

        Ok(Self {
            id,
            actor,
            metadata: shared_metadata,
            reconciler: channel,
            scan_status,
            wallet_snapshot,
            unsigned_transactions,
            label_manager,
            discovery_scanner,
            lifecycle: Some(lifecycle),
            _actor_registration: Some(actor_registration),
        })
    }

    #[uniffi::constructor(default(backup = None, birthday = None))]
    pub fn try_new_from_tap_signer(
        tap_signer: Arc<cove_tap_card::TapSigner>,
        derive_info: DeriveInfo,
        backup: Option<Vec<u8>>,
        birthday: Option<WalletBirthday>,
    ) -> Result<Self, Error> {
        let construction = WalletLifecycleCoordinator::global().begin_unscoped_construction()?;
        let channel = ReconcileChannel::new(100);

        let wallet =
            Wallet::try_new_persisted_from_tap_signer(tap_signer, derive_info, backup, birthday)
                .inspect_err(|error| error!("failed to create TAPSIGNER wallet: {error}"))?;

        let id = wallet.id.clone();
        let metadata = wallet.metadata.clone();
        let target = metadata.target();
        let shared_metadata = Arc::new(LiveWalletMetadata::new(metadata));
        let wallet_snapshot = Arc::new(RwLock::new(WalletSnapshot::from_wallet(&wallet)));
        let unsigned_transactions = WalletBootstrapUnsignedTransactions::database(id.clone());

        let scan_status = Arc::new(RwLock::new(WalletScanStatus::Idle));
        let wallet_actor = WalletActor::new_with_metadata(
            wallet,
            channel.sender().clone(),
            scan_status.clone(),
            wallet_snapshot.clone(),
            shared_metadata.clone(),
            PayjoinConfig::for_app(),
        )
        .map_err(|source| WalletManagerDatabaseCorruptionError::new(id.clone(), source))
        .inspect_err(|error| error!("failed to open new TAPSIGNER wallet data: {error}"))?;

        let label_manager = LabelManager::try_new(id.clone())
            .map_err(|source| WalletManagerDatabaseCorruptionError::new(id.clone(), source))
            .inspect_err(|error| error!("failed to open new TAPSIGNER wallet labels: {error}"))?;

        let actor = task::spawn_actor(wallet_actor);
        let (actor_registration, lifecycle) =
            construction.register(id.clone(), actor.clone(), None);
        crate::manager::portfolio_manager::wallets_changed(target, false);
        let label_manager = label_manager
            .with_lifecycle(lifecycle.clone())
            .with_wallet_actor(actor.downgrade())
            .into();

        Ok(Self {
            id,
            actor,
            metadata: shared_metadata,
            reconciler: channel,
            scan_status,
            wallet_snapshot,
            unsigned_transactions,
            label_manager,
            discovery_scanner: None,
            lifecycle: Some(lifecycle),
            _actor_registration: Some(actor_registration),
        })
    }
}
