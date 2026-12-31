use std::sync::Arc;

use act_zero::Addr;
use cove_tokio::task::spawn_actor;
use cove_util::result_ext::ResultExt as _;
use tracing::{error, warn};

use crate::{
    database::{Database, global_config::SelectedWalletTarget, wallet_data::WalletDataDb},
    discovery_scanner::WalletDiscoveryScanner,
    label_manager::LabelManager,
    manager::deferred_sender::MessageSender,
    tap_card::tap_signer_reader::DeriveInfo,
    wallet::{
        Wallet,
        metadata::{DiscoveryState, WalletBirthday, WalletId, WalletMetadata},
    },
    wallet_lifecycle::{WalletConstructionPermit, WalletLifecycleCoordinator},
};

use super::{
    Error, Message, ReconcileChannel, RustWalletManager, WalletActor, WalletLedgerState,
    WalletManagerDatabaseCorruptionError, WalletScanStatus, downgrade_and_notify_if_needed,
    payjoin::PayjoinConfig,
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
        let lookup = || {
            Database::global()
                .wallets
                .get(&id, network, mode)
                .map_err_str(Error::GetSelectedWalletError)?
                .ok_or(Error::WalletDoesNotExist)
        };

        lookup()?;
        let mut wallet = Wallet::try_load_persisted(id.clone(), target)?;
        wallet.metadata = downgrade_and_notify_if_needed(wallet.metadata, &mut deferred)?;

        // read after loading, which can heal metadata, and after any watch-only downgrade
        let metadata = lookup()?;

        if wallet.metadata != metadata {
            return Err(Error::UnknownError(
                "Database contains incorrect wallet metadata".to_string(),
            ));
        }

        let actor = WalletActor::open(wallet, &channel, config)?;
        let balance = actor.wallet_snapshot.read().balance.clone();
        deferred.queue(Message::WalletBalanceChanged(balance.into()));
        deferred.queue(Message::LedgerStateChanged(
            WalletLedgerState::from_metadata_and_scan_status(&metadata, &WalletScanStatus::Idle),
        ));

        Ok(Self::start(actor, channel, Some(construction)))
    }

    fn from_import(wallet: Wallet, construction: WalletConstructionPermit) -> Result<Self, Error> {
        let channel = ReconcileChannel::new(100);
        let actor = WalletActor::open(wallet, &channel, PayjoinConfig::for_app())?;
        Ok(Self::start(actor, channel, Some(construction)))
    }

    pub(crate) fn from_preview_wallet(wallet: Wallet) -> Self {
        let channel = ReconcileChannel::new(100);
        let db = WalletDataDb::new_in_memory(wallet.id.clone())
            .expect("failed to open in-memory wallet data database for preview wallet");

        let actor =
            WalletActor::new(wallet, channel.sender().clone(), db, PayjoinConfig::for_app());
        Self::start(actor, channel, None)
    }

    fn start(
        actor: WalletActor,
        reconciler: ReconcileChannel<Message>,
        construction: Option<WalletConstructionPermit>,
    ) -> Self {
        let id = actor.wallet.id.clone();
        let metadata = actor.metadata.clone();
        let scan_status = actor.scan_status.clone();
        let wallet_snapshot = actor.wallet_snapshot.clone();
        let labels = LabelManager::new_with_db(actor.db.clone());
        let initial = actor.wallet.metadata.clone();
        let actor = spawn_actor(actor);
        let labels = labels.with_wallet_actor(actor.downgrade());

        let (registration, labels) = match construction {
            Some(permit) => {
                let target = initial.target();
                let scanner =
                    start_discovery_scanner(initial, actor.clone(), reconciler.sender().clone());
                let registration = permit.register(id.clone(), actor.clone(), scanner);
                crate::manager::portfolio_manager::wallets_changed(target, false);
                let labels = labels.with_lifecycle(registration.lifecycle.clone());
                (Some(registration), labels)
            }

            None => (None, labels),
        };

        Self {
            id,
            actor,
            metadata,
            reconciler,
            scan_status,
            wallet_snapshot,
            label_manager: Arc::new(labels),
            registration,
        }
    }
}

impl WalletActor {
    fn open(
        wallet: Wallet,
        channel: &ReconcileChannel<Message>,
        config: PayjoinConfig,
    ) -> Result<Self, Error> {
        let db = WalletDataDb::new_or_existing(wallet.id.clone()).map_err(|source| {
            WalletManagerDatabaseCorruptionError::new(wallet.id.clone(), source)
        })?;

        Ok(Self::new(wallet, channel.sender().clone(), db, config))
    }
}

#[uniffi::export]
impl RustWalletManager {
    #[uniffi::constructor]
    pub fn try_new_from_xpub(xpub: String) -> Result<Self, Error> {
        let construction = WalletLifecycleCoordinator::global().begin_unscoped_construction()?;
        let wallet = Wallet::try_new_persisted_from_xpub(xpub)?;
        Self::from_import(wallet, construction)
    }

    #[uniffi::constructor(default(backup = None, birthday = None))]
    pub fn try_new_from_tap_signer(
        tap_signer: Arc<cove_tap_card::TapSigner>,
        derive_info: DeriveInfo,
        backup: Option<Vec<u8>>,
        birthday: Option<WalletBirthday>,
    ) -> Result<Self, Error> {
        let construction = WalletLifecycleCoordinator::global().begin_unscoped_construction()?;
        let wallet =
            Wallet::try_new_persisted_from_tap_signer(tap_signer, derive_info, backup, birthday)
                .inspect_err(|error| error!("failed to create TAPSIGNER wallet: {error}"))?;

        Self::from_import(wallet, construction)
            .inspect_err(|error| error!("failed to open new TAPSIGNER wallet data: {error}"))
    }
}
