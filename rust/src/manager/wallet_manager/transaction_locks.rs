use std::sync::Arc;

use crate::database::wallet_data::label::SpendabilityChange;
use crate::transaction::TxId;
use act_zero::call;

use super::{Error, RustWalletManager, TransactionLockState};

#[uniffi::export(async_runtime = "tokio")]
impl RustWalletManager {
    #[uniffi::method]
    pub async fn transaction_lock_state(
        &self,
        tx_id: Arc<TxId>,
    ) -> Result<TransactionLockState, Error> {
        self.ensure_active()?;
        let tx_id = Arc::unwrap_or_clone(tx_id);
        let state = call!(self.actor.transaction_lock_state(tx_id))
            .await
            .map_err(|_| Error::ActorNotFound)??;

        Ok(state)
    }

    #[uniffi::method]
    pub async fn toggle_transaction_lock_state(
        &self,
        tx_id: Arc<TxId>,
    ) -> Result<TransactionLockState, Error> {
        self.ensure_active()?;
        let tx_id = Arc::unwrap_or_clone(tx_id);
        call!(self.actor.change_transaction_lock(tx_id, SpendabilityChange::Toggle))
            .await
            .map_err(|_| Error::ActorNotFound)?
    }

    #[uniffi::method]
    pub async fn unlock_transaction_outputs(
        &self,
        tx_id: Arc<TxId>,
    ) -> Result<TransactionLockState, Error> {
        self.ensure_active()?;
        let tx_id = Arc::unwrap_or_clone(tx_id);
        call!(self.actor.change_transaction_lock(tx_id, SpendabilityChange::Set(true)))
            .await
            .map_err(|_| Error::ActorNotFound)?
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, sync::Arc};

    use act_zero::call;
    use bitcoin::{OutPoint, Txid};

    use super::TransactionLockState;
    use crate::{
        manager::{
            coin_control_manager::CoinControlManagerAction,
            wallet_manager::{RustWalletManager, WalletManagerError},
        },
        test_support::{
            hardware_signing::external_recipient,
            utxo_locks::{LockTestWallet, OfflineChain},
        },
        transaction::{Amount, FeeRate, TxId},
    };

    impl crate::manager::wallet_manager::actor::WalletActor {
        async fn hold_toggle_queue(
            &mut self,
            ready: tokio::sync::oneshot::Sender<()>,
            release: tokio::sync::oneshot::Receiver<()>,
        ) {
            ready.send(()).unwrap();
            release.await.unwrap();
        }
    }

    fn fee_rate() -> FeeRate {
        FeeRate::from_sat_per_vb(2.0)
    }

    fn psbt_inputs(psbt: &bitcoin::Psbt) -> HashSet<OutPoint> {
        psbt.unsigned_tx.input.iter().map(|input| input.previous_output).collect()
    }

    async fn lock_state(manager: &RustWalletManager, txid: Txid) -> TransactionLockState {
        manager.transaction_lock_state(Arc::new(TxId::from(txid))).await.expect("lock state reads")
    }

    async fn toggle(manager: &RustWalletManager, txid: Txid) -> TransactionLockState {
        manager
            .toggle_transaction_lock_state(Arc::new(TxId::from(txid)))
            .await
            .expect("lock toggles")
    }

    /// A transaction with four outputs to the wallet, the first and last of them since spent,
    /// plus a separate coin
    struct MixedTransaction {
        wallet: LockTestWallet,
        spent: [OutPoint; 2],
        unspent: [OutPoint; 2],
        separate: OutPoint,
    }

    impl MixedTransaction {
        fn txid(&self) -> Txid {
            self.unspent[0].txid
        }
    }

    fn mixed_transaction() -> MixedTransaction {
        let mut chain = OfflineChain::new();
        let outputs = chain.receive(&[10_000, 25_000, 15_000, 5_000]);
        chain.spend_to_external(&[outputs[0], outputs[3]]);
        let separate = chain.receive(&[39_000])[0];

        MixedTransaction {
            wallet: chain.open(),
            spent: [outputs[0], outputs[3]],
            unspent: [outputs[1], outputs[2]],
            separate,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn formal_two_pending_toggles_cancel_each_other() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let mut chain = OfflineChain::new();
        let coins = chain.receive(&[20_000, 30_000]);
        let wallet = chain.open();
        let manager = &wallet.manager;
        let txid = coins[0].txid;

        let (ready, held) = tokio::sync::oneshot::channel();
        let (release, resume) = tokio::sync::oneshot::channel();
        act_zero::send!(manager.actor.hold_toggle_queue(ready, resume));
        held.await.unwrap();

        // the actor cannot reply before both requests have entered its mailbox
        let mut first = std::pin::pin!(toggle(manager, txid));
        let mut second = std::pin::pin!(toggle(manager, txid));
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        release.send(()).unwrap();

        assert_eq!(first.await, TransactionLockState::Locked);
        assert_eq!(second.await, TransactionLockState::Unlocked);
        assert!(coins.iter().all(|coin| !wallet.is_locked(*coin)));

        wallet.lock(&coins[..1]);
        let unlocked = manager.unlock_transaction_outputs(Arc::new(txid.into())).await.unwrap();
        assert_eq!(unlocked, TransactionLockState::Unlocked);
        assert!(coins.iter().all(|coin| !wallet.is_locked(*coin)));

        let missing = Arc::new(TxId::preview_new());
        assert_eq!(
            manager.unlock_transaction_outputs(missing.clone()).await.unwrap(),
            TransactionLockState::None
        );
        assert_eq!(
            manager.toggle_transaction_lock_state(missing).await.unwrap(),
            TransactionLockState::None
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn locking_a_received_transaction_marks_it_locked_and_keeps_its_outputs_out_of_sends() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let mut chain = OfflineChain::new();
        let received = chain.receive(&[30_000, 20_000]);
        let other = chain.receive(&[70_000])[0];
        let wallet = chain.open();
        let manager = &wallet.manager;
        let txid = received[0].txid;

        assert_eq!(lock_state(manager, txid).await, TransactionLockState::Unlocked);
        assert_eq!(toggle(manager, txid).await, TransactionLockState::Locked);

        // the transaction list row and the details screen both read this state
        assert_eq!(lock_state(manager, txid).await, TransactionLockState::Locked);
        assert!(received.iter().all(|outpoint| wallet.is_locked(*outpoint)));
        assert!(!wallet.is_locked(other));

        let unlocked_balance =
            manager.unlocked_spendable_balance().await.expect("unlocked balance reads");

        assert_eq!(unlocked_balance.as_sats(), 70_000);

        // a normal send funds itself from the other coin only
        let recipient = Arc::new(external_recipient());
        let details = manager
            .confirm_txn(Amount::from_sat(40_000), recipient.clone(), fee_rate())
            .await
            .expect("the unlocked coin funds the send");

        assert_eq!(psbt_inputs(&details.psbt.0), HashSet::from([other]));

        // a send only the locked outputs could complete fails instead of spending them
        let error = manager
            .confirm_txn(Amount::from_sat(90_000), recipient.clone(), fee_rate())
            .await
            .expect_err("locked outputs cannot top up a send");

        assert!(matches!(error, WalletManagerError::InsufficientFunds(_)), "{error:?}");

        // Max drains only the other coin
        let max =
            call!(manager.actor.build_ephemeral_drain_tx(recipient.as_ref().clone(), fee_rate()))
                .await
                .expect("wallet actor responds")
                .expect("max send builds");

        assert_eq!(psbt_inputs(&max), HashSet::from([other]));

        // coin control shows both outputs locked, Select All skips them, and naming them in a
        // manual send is rejected
        let coin_control =
            manager.new_coin_control_manager().await.expect("coin control manager opens");

        let locked_rows = coin_control
            .utxos()
            .into_iter()
            .filter(|utxo| received.contains(&bitcoin::OutPoint::from(utxo.outpoint.as_ref())))
            .collect::<Vec<_>>();

        assert_eq!(locked_rows.len(), received.len());
        assert!(locked_rows.iter().all(|utxo| !utxo.spendable));

        coin_control.clone().dispatch(CoinControlManagerAction::ToggleSelectAll);
        let selected = coin_control
            .selected_utxos()
            .iter()
            .map(|utxo| bitcoin::OutPoint::from(utxo.outpoint.as_ref()))
            .collect::<Vec<_>>();

        assert_eq!(selected, vec![other]);

        let error = manager
            .confirm_manual_txn(received.clone(), Amount::from_sat(45_000), recipient, fee_rate())
            .await
            .expect_err("locked outputs cannot be selected by hand");

        assert!(matches!(error, WalletManagerError::LockedOutputsSelected), "{error:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn toggling_a_mixed_transaction_locks_then_unlocks_every_unspent_output() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = mixed_transaction();
        let wallet = &fixture.wallet;
        let manager = &wallet.manager;
        let [first, second] = fixture.unspent;

        // one output locked from coin control, and an unrelated lock elsewhere in the wallet
        let coin_control =
            manager.new_coin_control_manager().await.expect("coin control manager opens");

        coin_control
            .set_utxo_spendability(Arc::new(first.into()), false)
            .await
            .expect("coin control locks the output");

        wallet.lock(&[fixture.separate]);

        assert_eq!(lock_state(manager, fixture.txid()).await, TransactionLockState::Mixed);

        assert_eq!(toggle(manager, fixture.txid()).await, TransactionLockState::Locked);
        assert!(wallet.is_locked(first) && wallet.is_locked(second));

        assert_eq!(toggle(manager, fixture.txid()).await, TransactionLockState::Unlocked);
        assert!(!wallet.is_locked(first) && !wallet.is_locked(second));

        assert!(wallet.is_locked(fixture.separate), "toggling one transaction kept another lock");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn toggling_a_transaction_lock_leaves_its_spent_outputs_labels_and_locks_alone() {
        let _guard = crate::test_support::global_state_test_lock().lock().await;
        let fixture = mixed_transaction();
        let wallet = &fixture.wallet;
        let manager = &wallet.manager;
        let [spent_spendable, spent_locked] = fixture.spent;
        let [first, second] = fixture.unspent;

        // one spent output recorded as spendable and one as locked, so a toggle that reached
        // spent outputs would flip one of them whichever way it went
        let labels = format!(
            "{}\n{}\n{}",
            format_args!(
                r#"{{"type":"output","ref":"{spent_spendable}","label":"spent spendable","spendable":true}}"#
            ),
            format_args!(
                r#"{{"type":"output","ref":"{spent_locked}","label":"spent locked","spendable":false}}"#
            ),
            format_args!(r#"{{"type":"output","ref":"{first}","label":"unspent label"}}"#),
        );

        manager.label_manager().import(&labels).expect("labels import");

        let spent_records = || fixture.spent.map(|outpoint| wallet.output_record(outpoint));
        let before = spent_records();
        assert!(before.iter().all(Option::is_some), "spent outputs have label records");

        wallet.lock(&[first]);
        assert_eq!(lock_state(manager, fixture.txid()).await, TransactionLockState::Mixed);

        assert_eq!(toggle(manager, fixture.txid()).await, TransactionLockState::Locked);
        assert_eq!(spent_records(), before, "locking changed a spent output's record");

        assert_eq!(toggle(manager, fixture.txid()).await, TransactionLockState::Unlocked);
        assert_eq!(spent_records(), before, "unlocking changed a spent output's record");

        // the unspent outputs went through a full round trip and keep their labels
        let first_record = wallet.output_record(first).expect("labeled output keeps its record");
        assert_eq!(first_record.label.as_deref(), Some("unspent label"));
        assert!(!wallet.is_locked(first) && !wallet.is_locked(second));
    }
}
