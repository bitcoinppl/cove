use cove_types::{ConfirmDetails, WalletId};

use crate::database::unsigned_transactions::UnsignedTransactionRecord;

use super::{Amount, TxId, fee_bump::FeeBumpConfirmContext};

#[derive(
    Debug, Clone, Hash, Eq, PartialEq, serde::Serialize, serde::Deserialize, uniffi::Object,
)]
pub struct UnsignedTransaction {
    pub wallet_id: WalletId,
    pub tx_id: TxId,
    pub confirm_details: ConfirmDetails,
    pub created_at: u64,
    #[serde(default)]
    pub fee_bump: Option<FeeBumpConfirmContext>,
}

#[uniffi::export]
impl UnsignedTransaction {
    pub const fn id(&self) -> TxId {
        self.tx_id
    }

    pub fn label(&self) -> String {
        "Sending".to_string()
    }

    pub fn details(&self) -> ConfirmDetails {
        self.confirm_details.clone()
    }

    pub const fn spending_amount(&self) -> Amount {
        self.confirm_details.spending_amount()
    }

    pub const fn sending_amount(&self) -> Amount {
        self.confirm_details.sending_amount()
    }
}

impl From<UnsignedTransactionRecord> for UnsignedTransaction {
    fn from(record: UnsignedTransactionRecord) -> Self {
        Self {
            wallet_id: record.wallet_id,
            tx_id: record.tx_id,
            confirm_details: record.confirm_details,
            created_at: record.created_at,
            fee_bump: record.fee_bump,
        }
    }
}

impl From<UnsignedTransaction> for UnsignedTransactionRecord {
    fn from(txn: UnsignedTransaction) -> Self {
        Self {
            draft_id: None,
            wallet_id: txn.wallet_id,
            tx_id: txn.tx_id,
            confirm_details: txn.confirm_details,
            created_at: txn.created_at,
            fee_bump: txn.fee_bump,
        }
    }
}

// MARK: previews
#[uniffi::export]
impl UnsignedTransaction {
    #[uniffi::constructor]
    pub fn preview_new() -> Self {
        Self {
            wallet_id: WalletId::preview_new(),
            tx_id: TxId::preview_new(),
            confirm_details: cove_types::confirm::confirm_details_preview_new(),
            created_at: jiff::Timestamp::now().as_second() as u64,
            fee_bump: None,
        }
    }
}
